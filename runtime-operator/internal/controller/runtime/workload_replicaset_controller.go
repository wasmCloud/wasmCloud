package runtime

import (
	"cmp"
	"context"
	"errors"
	"fmt"
	"slices"
	"strings"
	"sync/atomic"
	"time"

	"golang.org/x/sync/errgroup"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/handler"

	apiequality "k8s.io/apimachinery/pkg/api/equality"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/labels"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/client-go/tools/events"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller/controllerutil"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

const (
	workloadReplicaSetReconcileInterval    = 1 * time.Minute
	workloadReplicaSetReplicaGracePeriod   = 1 * time.Minute
	workloadReplicaSetOwnerIndex           = "workload.replicaset.owner"
	workloadReplicaSetRevisionIndex        = "workload.replicaset.revision"
	workloadReplicaSetGenerationAnnotation = "runtime.wasmcloud.dev/workload-replica-set-generation"
	workloadReplicaSetNameAnnotation       = "runtime.wasmcloud.dev/workload-replicaset-name"
	workloadDeploymentNameAnnotation       = "runtime.wasmcloud.dev/workload-deployment"
	// workloadReplicaSetNameLabel is stamped onto the Workloads a ReplicaSet
	// owns and exposed via its /scale subresource's selector. Its value is
	// ownerLabelValue(name), since an RS name can exceed 63 characters.
	workloadReplicaSetNameLabel = "runtime.wasmcloud.dev/workload-replicaset"
	// workloadReplicaSetUIDLabel narrows that selector to this ReplicaSet, since
	// a deleted one's Workloads keep the same name label until they are gone.
	workloadReplicaSetUIDLabel = "runtime.wasmcloud.dev/workload-replicaset-uid"
)

// WorkloadReplicaSetReconciler reconciles a WorkloadReplicaSet object
type WorkloadReplicaSetReconciler struct {
	client.Client
	ReadyRequeueInterval time.Duration
	BatchSize            int
	Concurrency          int
	APIReader            client.Reader
	Scheme               *runtime.Scheme
	Recorder             events.EventRecorder
	reconciler           condition.AnyConditionedReconciler
}

// recordRefusedCreate records a Workload create that the API server refused
// on the ReplicaSet and on the WorkloadDeployment that owns it, where the
// user is looking.
func (r *WorkloadReplicaSetReconciler) recordRefusedCreate(replicaSet *runtimev1alpha1.WorkloadReplicaSet, err error) {
	recordRefused(r.Recorder, replicaSet, nil, "Create", "Workload create refused", err)
	if owner := metav1.GetControllerOf(replicaSet); owner != nil &&
		owner.APIVersion == runtimev1alpha1.GroupVersion.String() && owner.Kind == "WorkloadDeployment" {
		deployment := &runtimev1alpha1.WorkloadDeployment{ObjectMeta: metav1.ObjectMeta{
			Name:      owner.Name,
			Namespace: replicaSet.Namespace,
			UID:       owner.UID,
		}}
		recordRefused(r.Recorder, deployment, replicaSet, "Create",
			fmt.Sprintf("WorkloadReplicaSet %s: Workload create refused", replicaSet.Name), err)
	}
}

func (r *WorkloadReplicaSetReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	return r.reconciler.Reconcile(context.WithValue(ctx, scaleConfirmationKey{}, &scaleConfirmation{}), req)
}

func (r *WorkloadReplicaSetReconciler) reconcileScaleUp(ctx context.Context, replicaSet *runtimev1alpha1.WorkloadReplicaSet) error {
	// The garbage collector is removing or orphaning this ReplicaSet's Workloads.
	if !replicaSet.DeletionTimestamp.IsZero() {
		return condition.ErrNoop()
	}

	if replicaSet.Spec.Replicas == nil {
		return nil
	}

	templateHash := replicaSet.Spec.Template.Hash()
	workloads := &runtimev1alpha1.WorkloadList{}
	if err := r.List(
		ctx,
		workloads,
		client.InNamespace(replicaSet.Namespace),
		client.MatchingFields{
			workloadReplicaSetRevisionIndex: replicaSetRevisionKey(string(replicaSet.UID), templateHash),
		},
	); err != nil {
		return err
	}

	expectedReplicas := max(0, int(*replicaSet.Spec.Replicas))

	// Terminating children keep their names reserved but no longer count as
	// replicas, as in scale-down. Cleanup is throttled per host, so counting
	// them would hold the set short until finalization ends. Readiness still
	// reports them as unavailable until they are gone.
	names := make(map[string]bool, len(workloads.Items))
	live := 0
	for _, workload := range workloads.Items {
		names[workload.Name] = true
		if workload.DeletionTimestamp.IsZero() {
			live++
		}
	}
	missing := expectedReplicas - live
	if missing <= 0 {
		return nil
	}
	if err := r.confirmScale(ctx, replicaSet); err != nil {
		return err
	}
	count := min(missing, r.batchSize())
	if missing > count {
		condition.ForceRequeue(ctx)
	}
	defer invalidateScaleConfirmation(ctx)
	createCtx, cancelCreates := context.WithCancel(ctx)
	defer cancelCreates()
	creates, createCtx := errgroup.WithContext(createCtx)
	creates.SetLimit(r.concurrency())
	created := make([]string, 0, count)
	for slot, added := 0, 0; added < count; slot++ {
		name := rolloutChildName(replicaSet.Name, fmt.Sprintf("%s:%s:%d",
			replicaSet.UID, templateHash, slot))
		if names[name] {
			continue
		}
		added++
		created = append(created, name)
		annotations := make(map[string]string, len(replicaSet.Spec.Template.Annotations)+3)
		for k, v := range replicaSet.Spec.Template.Annotations {
			if k == workloadReplicaSetGenerationAnnotation ||
				k == workloadReplicaSetNameAnnotation ||
				k == workloadDeploymentNameAnnotation {
				continue
			}
			annotations[k] = v
		}
		annotations[workloadReplicaSetGenerationAnnotation] = templateHash
		annotations[workloadReplicaSetNameAnnotation] = replicaSet.Name
		if replicaSet.Labels != nil && replicaSet.Labels[workloadDeploymentNameLabel] != "" {
			annotations[workloadDeploymentNameAnnotation] = replicaSet.Labels[workloadDeploymentNameLabel]
		}

		workloadLabels := make(map[string]string, len(replicaSet.Spec.Template.Labels)+2)
		for k, v := range replicaSet.Spec.Template.Labels {
			workloadLabels[k] = v
		}
		workloadLabels[workloadReplicaSetNameLabel] = ownerLabelValue(replicaSet.Name)
		workloadLabels[workloadReplicaSetUIDLabel] = string(replicaSet.UID)

		workload := &runtimev1alpha1.Workload{
			ObjectMeta: metav1.ObjectMeta{
				Finalizers:  []string{workloadFinalizerName},
				Name:        name,
				Namespace:   replicaSet.Namespace,
				Labels:      workloadLabels,
				Annotations: annotations,
			},
			// Creates run concurrently and each decodes the response into its
			// object, so replicas must not share the template's maps and slices.
			Spec: *replicaSet.Spec.Template.Spec.DeepCopy(),
		}

		if err := controllerutil.SetControllerReference(replicaSet, workload, r.Scheme); err != nil {
			cancelCreates()
			return errors.Join(err, creates.Wait())
		}

		creates.Go(func() error { return r.createReplica(createCtx, replicaSet, workload, templateHash) })
	}
	if err := creates.Wait(); err != nil {
		return err
	}
	if memo, _ := ctx.Value(scaleConfirmationKey{}).(*scaleConfirmation); memo != nil {
		memo.created = append(memo.created, created...)
	}
	if missing > count {
		// Not True until every replica exists: cleanup of previous revisions
		// waits on ScaleUp, and must not run while new replicas are missing.
		return condition.ErrStatusUnknown(fmt.Errorf("created %d of %d missing replicas; continuing", count, missing))
	}
	return nil
}

func (r *WorkloadReplicaSetReconciler) createReplica(ctx context.Context, replicaSet *runtimev1alpha1.WorkloadReplicaSet, workload *runtimev1alpha1.Workload, templateHash string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := r.Create(ctx, workload); err != nil {
		if apierrors.IsAlreadyExists(err) {
			reader := r.APIReader
			if reader == nil {
				reader = r.Client
			}
			existing := &runtimev1alpha1.Workload{}
			if err := reader.Get(ctx, client.ObjectKeyFromObject(workload), existing); err != nil {
				return err
			}
			if !existing.DeletionTimestamp.IsZero() || !metav1.IsControlledBy(existing, replicaSet) ||
				existing.Annotations[workloadReplicaSetGenerationAnnotation] != templateHash ||
				!apiequality.Semantic.DeepDerivative(workload.Spec, existing.Spec) {
				return fmt.Errorf("workload %s exists with different ownership, revision, or spec, or is terminating", workload.Name)
			}
			return nil
		}
		// A refusal may mention the Workload
		// name: the API server quotes it, a webhook may use it anywhere.
		// Left in, the ScaleUp message would change every pass, and a
		// changed condition is requeued a second later: the create, and its
		// events, would repeat each second.
		refused := isRefused(err)
		msg := strings.ReplaceAll(err.Error(), fmt.Sprintf(" %q", workload.Name), "")
		err = errors.New(strings.ReplaceAll(msg, workload.Name, "<new Workload>"))
		if refused {
			r.recordRefusedCreate(replicaSet, err)
		}
		return fmt.Errorf("creating Workload: %w", err)
	}
	return nil
}

func (r *WorkloadReplicaSetReconciler) reconcileScaleDown(ctx context.Context, replicaSet *runtimev1alpha1.WorkloadReplicaSet) error {
	if !replicaSet.DeletionTimestamp.IsZero() {
		return condition.ErrNoop()
	}

	expectedReplicas := 0
	if replicaSet.Spec.Replicas != nil {
		expectedReplicas = max(0, int(*replicaSet.Spec.Replicas))
	}

	workloads := &runtimev1alpha1.WorkloadList{}
	if err := r.List(
		ctx,
		workloads,
		client.InNamespace(replicaSet.Namespace),
		client.MatchingFields{
			workloadReplicaSetRevisionIndex: replicaSetRevisionKey(string(replicaSet.UID), replicaSet.Spec.Template.Hash()),
		},
	); err != nil {
		return err
	}

	// Terminating replicas already satisfy earlier deletion decisions. Keep
	// replicas a rollout has not released for published ports first, then
	// available ones, then the lexicographic prefix, so the excess taken
	// from the end removes released replicas first and unavailable ones
	// before healthy ones, independent of list order.
	live := make([]runtimev1alpha1.Workload, 0, len(workloads.Items))
	for _, w := range workloads.Items {
		if w.DeletionTimestamp.IsZero() {
			live = append(live, w)
		}
	}
	slices.SortFunc(live, func(a, b runtimev1alpha1.Workload) int {
		if aGone, bGone := releasedForPublishedPorts(&a), releasedForPublishedPorts(&b); aGone != bGone {
			if aGone {
				return 1
			}
			return -1
		}
		if aUp, bUp := a.Status.IsAvailable(), b.Status.IsAvailable(); aUp != bUp {
			if aUp {
				return -1
			}
			return 1
		}
		return cmp.Compare(a.Name, b.Name)
	})
	excess := len(live) - expectedReplicas
	if excess <= 0 {
		return nil
	}
	if err := r.deleteReplicaBatch(ctx, replicaSet, live[len(live)-excess:]); err != nil {
		return err
	}
	if excess > r.batchSize() {
		// As in scale-up, the condition stays open until the batches finish.
		return condition.ErrStatusUnknown(fmt.Errorf("deleted %d of %d excess replicas; continuing", r.batchSize(), excess))
	}
	return nil
}

func (r *WorkloadReplicaSetReconciler) reconcileReady(ctx context.Context, replicaSet *runtimev1alpha1.WorkloadReplicaSet) error {
	deleting := !replicaSet.DeletionTimestamp.IsZero()
	if !deleting {
		if failed, ok := firstFailed(&replicaSet.Status.ConditionedStatus,
			runtimev1alpha1.WorkloadReplicaSetConditionScaleUp, runtimev1alpha1.WorkloadReplicaSetConditionScaleDown); ok {
			return fmt.Errorf("%s: %s", failed.Type, failed.Message)
		}
	}
	if !deleting && !replicaSet.Status.AllTrue(runtimev1alpha1.WorkloadReplicaSetConditionScaleUp, runtimev1alpha1.WorkloadReplicaSetConditionScaleDown) {
		return fmt.Errorf("scaling in progress")
	}

	expectedReplicas := int32(0)
	if replicaSet.Spec.Replicas != nil {
		expectedReplicas = max(0, *replicaSet.Spec.Replicas)
	}

	workloads := &runtimev1alpha1.WorkloadList{}
	if err := r.List(
		ctx,
		workloads,
		client.InNamespace(replicaSet.Namespace),
		client.MatchingFields{
			workloadReplicaSetRevisionIndex: replicaSetRevisionKey(string(replicaSet.UID), replicaSet.Spec.Template.Hash()),
		},
	); err != nil {
		return err
	}
	currentReplicas := int32(len(workloads.Items))

	unavailableCount := int32(0)
	readyCount := int32(0)
	listed := make(map[string]bool, len(workloads.Items))
	for _, workload := range workloads.Items {
		listed[workload.Name] = true
		if workload.DeletionTimestamp.IsZero() && workload.Status.IsAvailable() {
			readyCount++
		} else {
			unavailableCount++
		}
	}
	// The cache rarely shows the replicas this pass created. Left out, the
	// status would say none exist, and be written again once the cache has them.
	if memo, _ := ctx.Value(scaleConfirmationKey{}).(*scaleConfirmation); memo != nil {
		for _, name := range memo.created {
			if !listed[name] {
				currentReplicas++
				unavailableCount++
			}
		}
	}

	condition.ForceStatusUpdate(ctx)

	replicaStatus := &runtimev1alpha1.ReplicaSetStatus{
		Expected:    expectedReplicas,
		Current:     currentReplicas,
		Ready:       readyCount,
		Unavailable: unavailableCount,
	}

	replicaSet.Status.Replicas = replicaStatus
	replicaSet.Status.CurrentReplicas = currentReplicas
	replicaSet.Status.Selector = labels.Set{
		workloadReplicaSetNameLabel: ownerLabelValue(replicaSet.Name),
		workloadReplicaSetUIDLabel:  string(replicaSet.UID),
	}.String()

	if deleting {
		return condition.ErrStatusUnknown(fmt.Errorf("replicaset is being deleted"))
	}

	if unavailableCount > 0 {
		return fmt.Errorf("%d workloads are not available", unavailableCount)
	}

	if currentReplicas != expectedReplicas {
		return fmt.Errorf("expected %d workloads, got %d", expectedReplicas, currentReplicas)
	}

	return nil
}

func (r *WorkloadReplicaSetReconciler) reconcileCleanup(ctx context.Context, replicaSet *runtimev1alpha1.WorkloadReplicaSet) error {
	if !replicaSet.DeletionTimestamp.IsZero() {
		return nil
	}

	if !replicaSet.Status.AllTrue(runtimev1alpha1.WorkloadReplicaSetConditionScaleUp, runtimev1alpha1.WorkloadReplicaSetConditionScaleDown) {
		// wait until scaling is done
		return nil
	}

	more, err := r.cleanupPreviousRevisionsWorkloads(ctx, replicaSet)
	if err == nil && !more {
		// Unhealthy cleanup waits while previous revisions still need more
		// than this pass's batch, so a pass deletes at most one batch.
		err = r.cleanupUnhealthyWorkloads(ctx, replicaSet)
	}
	if condition.IsStatusUnknown(err) {
		// The ReplicaSet changed between batches. confirmScale has already
		// requested a requeue; as a post-hook, this is not a failure.
		return nil
	}
	return err
}

// cleanupPreviousRevisionsWorkloads deletes one batch of Workloads from
// earlier template revisions and reports whether more remain.
func (r *WorkloadReplicaSetReconciler) cleanupPreviousRevisionsWorkloads(ctx context.Context, replicaSet *runtimev1alpha1.WorkloadReplicaSet) (bool, error) {
	workloads := &runtimev1alpha1.WorkloadList{}
	if err := r.List(
		ctx,
		workloads,
		client.InNamespace(replicaSet.Namespace),
		client.MatchingFields{
			workloadReplicaSetOwnerIndex: string(replicaSet.UID),
		},
	); err != nil {
		return false, err
	}

	currentGeneration := replicaSet.Spec.Template.Hash()
	victims := make([]runtimev1alpha1.Workload, 0)
	for _, workload := range workloads.Items {
		if workload.DeletionTimestamp != nil {
			continue
		}
		if generation, ok := workload.Annotations[workloadReplicaSetGenerationAnnotation]; ok && generation != currentGeneration {
			victims = append(victims, workload)
		}
	}
	if err := r.deleteReplicaBatch(ctx, replicaSet, victims); err != nil {
		return false, err
	}
	return len(victims) > r.batchSize(), nil
}

func (r *WorkloadReplicaSetReconciler) cleanupUnhealthyWorkloads(ctx context.Context, replicaSet *runtimev1alpha1.WorkloadReplicaSet) error {
	workloads := &runtimev1alpha1.WorkloadList{}
	if err := r.List(
		ctx,
		workloads,
		client.InNamespace(replicaSet.Namespace),
		client.MatchingFields{
			workloadReplicaSetRevisionIndex: replicaSetRevisionKey(string(replicaSet.UID), replicaSet.Spec.Template.Hash()),
		},
	); err != nil {
		return err
	}

	victims := make([]runtimev1alpha1.Workload, 0)
	for _, workload := range workloads.Items {
		if isFailedPastGracePeriod(&workload, time.Time{}) {
			victims = append(victims, workload)
		}
	}
	return r.deleteReplicaBatch(ctx, replicaSet, victims)
}

// deleteReplicaBatch deletes up to one batch of victims, unavailable ones
// first and then lowest names, so every pass chooses the same ones, and
// requeues while more remain. Scale-down, previous-revision and unhealthy
// cleanup all delete through it.
func (r *WorkloadReplicaSetReconciler) deleteReplicaBatch(ctx context.Context, rs *runtimev1alpha1.WorkloadReplicaSet, victims []runtimev1alpha1.Workload) error {
	if len(victims) == 0 {
		return nil
	}
	if err := r.confirmScale(ctx, rs); err != nil {
		return err
	}
	slices.SortFunc(victims, func(a, b runtimev1alpha1.Workload) int {
		if aUp, bUp := a.Status.IsAvailable(), b.Status.IsAvailable(); aUp != bUp {
			if aUp {
				return 1
			}
			return -1
		}
		return cmp.Compare(a.Name, b.Name)
	})
	count := min(len(victims), r.batchSize())
	if len(victims) > count {
		condition.ForceRequeue(ctx)
	}
	defer invalidateScaleConfirmation(ctx)
	var changed atomic.Bool
	deletes, deleteCtx := errgroup.WithContext(ctx)
	deletes.SetLimit(r.concurrency())
	for i := range count {
		workload := &victims[i]
		deletes.Go(func() error {
			if err := deleteCtx.Err(); err != nil {
				return err
			}
			spared, err := r.deleteReplica(deleteCtx, workload)
			if spared {
				changed.Store(true)
			}
			return err
		})
	}
	if err := deletes.Wait(); err != nil {
		return err
	}
	if changed.Load() {
		condition.ForceRequeue(ctx)
		return condition.ErrStatusUnknown(fmt.Errorf("a replica changed since it was read; retrying"))
	}
	return nil
}

// deleteReplica deletes a victim chosen from the cache, guarded by its UID and
// resource version. A conflict means that snapshot was stale: a victim the API
// shows already deleting, replaced or gone counts as deleted, and one that
// changed while live is spared so the next pass chooses again from fresh data.
func (r *WorkloadReplicaSetReconciler) deleteReplica(ctx context.Context, workload *runtimev1alpha1.Workload) (spared bool, err error) {
	err = deleteObservedObject(ctx, r.Client, workload)
	if !apierrors.IsConflict(err) || r.APIReader == nil {
		return false, err
	}
	current := &runtimev1alpha1.Workload{}
	if err := r.APIReader.Get(ctx, client.ObjectKeyFromObject(workload), current); err != nil {
		return false, client.IgnoreNotFound(err)
	}
	if current.UID != workload.UID || !current.DeletionTimestamp.IsZero() {
		return false, nil
	}
	return true, nil
}

// isFailedPastGracePeriod reports whether workload is not ready, has failed,
// and has not recovered within the grace period, so it should be replaced.
// The grace period starts at the Sync transition or notBefore, whichever is later.
func isFailedPastGracePeriod(workload *runtimev1alpha1.Workload, notBefore time.Time) bool {
	// catches workloads already being deleted
	if workload.DeletionTimestamp != nil {
		return false
	}
	// catches ready workloads
	if workload.Status.IsAvailable() {
		return false
	}

	// catches workloads that are still syncing
	// they might have not been placed or sync failing. in most cases host is down/gone.

	syncStatus := workload.Status.GetCondition(runtimev1alpha1.WorkloadConditionSync)
	if syncStatus.Status == condition.ConditionTrue {
		return false
	}

	// this was the first failure, give it some time to recover
	if syncStatus.LastTransitionTime.IsZero() {
		return false
	}

	// If the workload has failed recently, give it some time to recover
	failedAt := syncStatus.LastTransitionTime.Time
	if notBefore.After(failedAt) {
		failedAt = notBefore
	}
	return !failedAt.Add(workloadReplicaSetReplicaGracePeriod).After(time.Now())
}

// SetupWithManager sets up the controller with the Manager.
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloadreplicasets,verbs=get;list;watch;create;update;patch;delete
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloadreplicasets/status,verbs=get;update;patch
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloadreplicasets/finalizers,verbs=update

func (r *WorkloadReplicaSetReconciler) SetupWithManager(mgr ctrl.Manager) error {
	r.APIReader = mgr.GetAPIReader()
	reconciler := condition.NewConditionedReconciler(
		r.Client,
		r.Scheme,
		&runtimev1alpha1.WorkloadReplicaSet{},
		workloadReplicaSetReconcileInterval)
	reconciler.ReadyRequeueInterval(r.ReadyRequeueInterval)
	reconciler.OptimisticStatusWrites()
	reconciler.BatchStatusUpdates()

	// WorkloadDeployment reads these conditions and must tell a current one
	// from one an earlier spec left behind.
	reconciler.TrackGeneration()
	reconciler.SetCondition(runtimev1alpha1.WorkloadReplicaSetConditionScaleUp, r.reconcileScaleUp)
	reconciler.SetCondition(runtimev1alpha1.WorkloadReplicaSetConditionScaleDown, r.reconcileScaleDown)
	reconciler.SetCondition(condition.TypeReady, r.reconcileReady)
	reconciler.AddPostHook(r.reconcileCleanup)

	r.reconciler = reconciler

	// NOTE(lxf): We only touch Replicas that have been setup via ReplicaSet
	replicaSetGvk, err := gvkForType(&runtimev1alpha1.WorkloadReplicaSet{}, r.Scheme)
	if err != nil {
		return err
	}

	err = mgr.GetFieldIndexer().IndexField(context.Background(), &runtimev1alpha1.Workload{}, workloadReplicaSetOwnerIndex, replicaSetOwnerIndexValue(replicaSetGvk))
	if err != nil {
		return err
	}

	err = mgr.GetFieldIndexer().IndexField(context.Background(), &runtimev1alpha1.Workload{}, workloadReplicaSetRevisionIndex, replicaSetRevisionIndexValue(replicaSetGvk))
	if err != nil {
		return err
	}

	return ctrl.NewControllerManagedBy(mgr).
		For(&runtimev1alpha1.WorkloadReplicaSet{}).
		Watches(&runtimev1alpha1.Workload{}, coalesce(handler.EnqueueRequestForOwner(mgr.GetScheme(), mgr.GetRESTMapper(), &runtimev1alpha1.WorkloadReplicaSet{}, handler.OnlyControllerOwner())), builder.WithPredicates(childChanges())).
		Named("workload-replicaset").
		Complete(r)
}

// replicaSetOwnerIndexValue indexes a Workload by its controlling ReplicaSet UID.
func replicaSetOwnerIndexValue(replicaSetGvk schema.GroupVersionKind) client.IndexerFunc {
	return func(rawObj client.Object) []string {
		if ownerUID, ok := controllerUID(rawObj, replicaSetGvk); ok {
			return []string{ownerUID}
		}

		return []string{}
	}
}

func replicaSetRevisionKey(ownerUID, templateHash string) string {
	return ownerUID + ":" + templateHash
}

// replicaSetRevisionIndexValue combines the owner UID and template hash.
// A cache query with both separate indexes can select the hash first and
// scan every Workload that uses the template, even for a single replica.
func replicaSetRevisionIndexValue(replicaSetGvk schema.GroupVersionKind) client.IndexerFunc {
	return func(rawObj client.Object) []string {
		ownerUID, owned := controllerUID(rawObj, replicaSetGvk)
		if generation, stamped := rawObj.GetAnnotations()[workloadReplicaSetGenerationAnnotation]; owned && stamped {
			return []string{replicaSetRevisionKey(ownerUID, generation)}
		}
		return nil
	}
}

// batchSize and concurrency are the only place the scaling defaults apply, so
// a reconciler built without SetupWithManager behaves as in production.
func (r *WorkloadReplicaSetReconciler) batchSize() int {
	if r.BatchSize > 0 {
		return r.BatchSize
	}
	return DefaultReplicaBatchSize
}

func (r *WorkloadReplicaSetReconciler) concurrency() int {
	if r.Concurrency > 0 {
		return r.Concurrency
	}
	return DefaultReplicaConcurrency
}

type scaleConfirmationKey struct{}

// scaleConfirmation remembers a pass's fresh parent read, so steps that find
// nothing to change, or that all refuse on the same stale read, share one
// uncached GET. Any create or delete invalidates it: the next mutating step
// must read again, since a batch can take long enough for intent to change.
type scaleConfirmation struct {
	done bool
	err  error
	// created names the replicas this pass created.
	created []string
}

func invalidateScaleConfirmation(ctx context.Context) {
	if memo, _ := ctx.Value(scaleConfirmationKey{}).(*scaleConfirmation); memo != nil {
		memo.done, memo.err = false, nil
	}
}

// A fresh parent read bounds the damage from a scale decision made against
// stale cached intent. Child deletes still carry UID and resourceVersion guards.
func (r *WorkloadReplicaSetReconciler) confirmScale(ctx context.Context, observed *runtimev1alpha1.WorkloadReplicaSet) error {
	if r.APIReader == nil {
		return nil
	}
	memo, _ := ctx.Value(scaleConfirmationKey{}).(*scaleConfirmation)
	if memo != nil && memo.done {
		if memo.err != nil {
			condition.ForceRequeue(ctx)
		}
		return memo.err
	}
	err := r.readScaleIntent(ctx, observed)
	// A transport error says nothing about intent, so only a completed read is
	// shared with the rest of the pass.
	if memo != nil && (err == nil || condition.IsStatusUnknown(err)) {
		memo.done, memo.err = true, err
	}
	return err
}

func (r *WorkloadReplicaSetReconciler) readScaleIntent(ctx context.Context, observed *runtimev1alpha1.WorkloadReplicaSet) error {
	current := &runtimev1alpha1.WorkloadReplicaSet{}
	if err := r.APIReader.Get(ctx, client.ObjectKeyFromObject(observed), current); err != nil {
		return err
	}
	if current.UID != observed.UID || current.Generation != observed.Generation ||
		!current.DeletionTimestamp.IsZero() || !apiequality.Semantic.DeepEqual(current.Spec, observed.Spec) {
		condition.ForceRequeue(ctx)
		return condition.ErrStatusUnknown(fmt.Errorf("replicaset changed while planning scale; retrying"))
	}
	return nil
}
