package runtime

import (
	"context"
	"fmt"
	"strings"
	"time"

	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/handler"

	corev1 "k8s.io/api/core/v1"
	apiequality "k8s.io/apimachinery/pkg/api/equality"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/labels"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/tools/events"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller/controllerutil"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

const (
	workloadDeploymentReconcileInterval = 1 * time.Minute
	workloadDeploymentOwnerIndex        = "workload.deployment.owner"
	// workloadDeploymentNameLabel is stamped onto the ReplicaSets a deployment
	// owns and exposed via the /scale subresource's selector so HPA/KEDA can
	// identify the deployment's workloads.
	workloadDeploymentNameLabel = "runtime.wasmcloud.dev/workload-deployment"
	// replacementReceiptAttempts bounds status-patch conflict retries when
	// certifying a newly created replacement ReplicaSet.
	replacementReceiptAttempts = 3
)

// WorkloadDeploymentReconciler reconciles a WorkloadReplicaSet object
type WorkloadDeploymentReconciler struct {
	client.Client
	ReadyRequeueInterval time.Duration
	APIReader            client.Reader
	Scheme               *runtime.Scheme
	Recorder             events.EventRecorder
	reconciler           condition.AnyConditionedReconciler
}

func (r *WorkloadDeploymentReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	return r.reconciler.Reconcile(ctx, req)
}

func (r *WorkloadDeploymentReconciler) reconcileArtifacts(ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment) error {
	return checkArtifactsPublished(ctx, r.Client, deployment.Namespace, deployment.Spec.Artifacts)
}

// checkArtifactsPublished returns a status-unknown error until every
// referenced Artifact exists and is published.
func checkArtifactsPublished(ctx context.Context, kubeClient client.Client, namespace string, artifactsFrom []runtimev1alpha1.WorkloadDeploymentArtifact) error {
	for _, configArtifact := range artifactsFrom {
		artifact := &runtimev1alpha1.Artifact{}
		if err := kubeClient.Get(ctx, client.ObjectKey{Name: configArtifact.ArtifactFrom.Name, Namespace: namespace}, artifact); err != nil {
			if client.IgnoreNotFound(err) == nil {
				return condition.ErrStatusUnknown(fmt.Errorf("artifact %s not found", configArtifact.ArtifactFrom.Name))
			}
			return err
		}
		if !artifact.Status.AllTrue(runtimev1alpha1.ArtifactConditionPublished) {
			return condition.ErrStatusUnknown(fmt.Errorf("artifact %s not published", configArtifact.ArtifactFrom.Name))
		}
	}

	return nil
}

func (r *WorkloadDeploymentReconciler) reconcileSync(ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment) error {
	if !deployment.Status.AllTrue(runtimev1alpha1.WorkloadDeploymentConditionArtifact) {
		return condition.ErrStatusUnknown(fmt.Errorf("artifacts not ready"))
	}

	if deployment.Status.CurrentReplicaSet == nil {
		return condition.ErrStatusUnknown(fmt.Errorf("no Active Replicas"))
	}

	currentReplica := &runtimev1alpha1.WorkloadReplicaSet{}

	key := client.ObjectKey{Name: deployment.Status.CurrentReplicaSet.Name, Namespace: deployment.Namespace}
	err := r.Get(ctx, key, currentReplica)
	// A newly created ReplicaSet may not have reached the cache. Treating
	// that lag as deletion causes Deploy to create a replacement every pass.
	if apierrors.IsNotFound(err) && r.APIReader != nil {
		err = r.APIReader.Get(ctx, key, currentReplica)
	}
	if err != nil {
		if apierrors.IsNotFound(err) {
			return condition.ErrStatusUnknown(fmt.Errorf("current ReplicaSet not found"))
		}
		return err
	}
	if !metav1.IsControlledBy(currentReplica, deployment) {
		return condition.ErrStatusUnknown(fmt.Errorf("current ReplicaSet %s belongs to another owner", currentReplica.Name))
	}

	templateCopy := deployment.Spec.Template.DeepCopy()
	if err := resolveArtifacts(ctx, r.Client, deployment.Namespace, templateCopy, deployment.Spec.Artifacts); err != nil {
		return err
	}
	if deployment.Spec.Kubernetes != nil {
		templateCopy.Spec.Kubernetes = deployment.Spec.Kubernetes.DeepCopy()
	}

	digest := currentReplica.Spec.Template.Digest()
	if want := templateCopy.Digest(); want != digest {
		return fmt.Errorf("template hash mismatch: want %s, got %s", want, digest)
	}

	current := deployment.Status.CurrentReplicaSet
	if current.UID == "" {
		current.UID = currentReplica.UID
		current.TemplateDigest = digest
		condition.ForceStatusUpdate(ctx)
	} else if current.UID != currentReplica.UID || current.TemplateDigest != digest {
		return fmt.Errorf("WorkloadReplicaSet %s is not the set this deployment recorded, or its template changed since; its replicas are refused placement", currentReplica.Name)
	}

	return nil
}

func (r *WorkloadDeploymentReconciler) reconcileDeploy(ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment) error {
	// The garbage collector is removing or orphaning this Deployment's ReplicaSets.
	if !deployment.DeletionTimestamp.IsZero() {
		return condition.ErrNoop()
	}

	// Nothing to do if deployment is synced
	if deployment.Status.AllTrue(
		runtimev1alpha1.WorkloadDeploymentConditionArtifact,
		runtimev1alpha1.WorkloadDeploymentConditionSync) {
		return nil
	}

	// cant proceed if artifacts are not ready
	if !deployment.Status.AllTrue(runtimev1alpha1.WorkloadDeploymentConditionArtifact) {
		return condition.ErrStatusUnknown(fmt.Errorf("artifacts not ready"))
	}

	replicaSetTemplate := deployment.Spec.WorkloadReplicaSetSpec.DeepCopy()
	if err := resolveArtifacts(ctx, r.Client, deployment.Namespace, &replicaSetTemplate.Template, deployment.Spec.Artifacts); err != nil {
		return err
	}

	// Propagate deployment-level service reference into each workload's spec
	// so the WorkloadRouteReconciler can find it via the field index.
	if deployment.Spec.Kubernetes != nil {
		replicaSetTemplate.Template.Spec.Kubernetes = deployment.Spec.Kubernetes.DeepCopy()
	}

	// One name per template, so the second of two passes on the same template,
	// such as one that read status before the first's write reached the cache,
	// finds the first's ReplicaSet rather than creating another.
	templateHash := replicaSetTemplate.Template.Digest()
	replicaSetName := deploymentReplicaSetName(deployment, templateHash)

	// A replacement may have a different name after the original set
	// disappeared. A rollback must still consult the recorded UID.
	var recorded *runtimev1alpha1.WorkloadReplicaSetReference
	for _, ref := range []*runtimev1alpha1.WorkloadReplicaSetReference{deployment.Status.CurrentReplicaSet, deployment.Status.PreviousReplicaSet} {
		if ref != nil && ref.UID != "" && (ref.Name == replicaSetName || ref.TemplateDigest == templateHash) {
			recorded = ref
			replicaSetName = ref.Name
			break
		}
	}

	// Copy the deployment's labels and stamp the managed selector label so the
	// /scale subresource's selector actually matches this deployment's
	// ReplicaSets. Build a fresh map to avoid mutating deployment.Labels.
	replicaSetLabels := make(map[string]string, len(deployment.Labels)+1)
	for k, v := range deployment.Labels {
		replicaSetLabels[k] = v
	}
	replicaSetLabels[workloadDeploymentNameLabel] = deployment.Name

	newReplicaSet := &runtimev1alpha1.WorkloadReplicaSet{
		ObjectMeta: metav1.ObjectMeta{
			Namespace:   deployment.Namespace,
			Name:        replicaSetName,
			Labels:      replicaSetLabels,
			Annotations: deployment.Annotations,
		},
		Spec: *replicaSetTemplate,
	}
	if err := controllerutil.SetControllerReference(deployment, newReplicaSet, r.Scheme); err != nil {
		return err
	}
	created, err := r.ensureDeploymentReplicaSet(ctx, deployment, recorded, newReplicaSet)
	if err != nil {
		return err
	}

	if current := deployment.Status.CurrentReplicaSet; (current == nil || current.Name != replicaSetName) &&
		deployment.Spec.DeployPolicy != runtimev1alpha1.WorkloadDeployPolicyRecreate {
		// the default policy is rolling
		deployment.Status.PreviousReplicaSet = current
	}
	deployment.Status.CurrentReplicaSet = &runtimev1alpha1.WorkloadReplicaSetReference{
		Name:           created.Name,
		UID:            created.UID,
		TemplateDigest: created.Spec.Template.Digest(),
	}
	// reconcileScale deletes the previous ReplicaSet, so it must never be the
	// current one, as it would be on going back to its template under Recreate.
	if previous := deployment.Status.PreviousReplicaSet; previous != nil && previous.Name == replicaSetName {
		deployment.Status.PreviousReplicaSet = nil
	}

	// Skip remaining reconciliation steps & update API Server because we touched a '.Status' field
	condition.ForceStatusUpdate(ctx)
	return condition.ErrSkipReconciliation()
}

// deploymentReplicaSetName names deployment's ReplicaSet for a template. The UID
// keeps it from colliding with a ReplicaSet orphaned by an earlier Deployment of
// the same name.
func deploymentReplicaSetName(deployment *runtimev1alpha1.WorkloadDeployment, templateHash string) string {
	return rolloutChildName(deployment.Name, string(deployment.UID)+"/"+templateHash)
}

// ensureDeploymentReplicaSet reuses a recorded set only after checking its
// pin. Only a confirmed deletion starts replacement of a recorded set.
func (r *WorkloadDeploymentReconciler) ensureDeploymentReplicaSet(
	ctx context.Context,
	deployment *runtimev1alpha1.WorkloadDeployment,
	recorded *runtimev1alpha1.WorkloadReplicaSetReference,
	desired *runtimev1alpha1.WorkloadReplicaSet,
) (*runtimev1alpha1.WorkloadReplicaSet, error) {
	if recorded != nil {
		set, err := r.checkExistingReplicaSet(ctx, deployment, recorded.Name, &desired.Spec.Template)
		if apierrors.IsNotFound(err) {
			return r.replaceMissingReplicaSet(ctx, deployment, recorded, desired)
		}
		return set, err
	}
	if err := r.createDeploymentReplicaSet(ctx, deployment, desired); !apierrors.IsAlreadyExists(err) {
		return desired, err
	}
	set, err := r.checkExistingReplicaSet(ctx, deployment, desired.Name, &desired.Spec.Template)
	if apierrors.IsNotFound(err) {
		return nil, condition.ErrStatusUnknown(fmt.Errorf("WorkloadReplicaSet %s has not reached the cache", desired.Name))
	}
	return set, err
}

func (r *WorkloadDeploymentReconciler) createDeploymentReplicaSet(ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment, set *runtimev1alpha1.WorkloadReplicaSet) error {
	if err := r.Create(ctx, set); err != nil {
		if isRefused(err) {
			recordRefused(r.Recorder, deployment, nil, "Create", "WorkloadReplicaSet create refused", err)
		}
		return fmt.Errorf("creating WorkloadReplicaSet: %w", err)
	}
	return nil
}

// replaceMissingReplicaSet prepares a zero-replica successor in a separate
// name, leaving the deployment's UID pin intact until status is committed.
// The receipt survives loss of the deployment status write and is written
// with the resource version from Create, so it can only certify that object.
func (r *WorkloadDeploymentReconciler) replaceMissingReplicaSet(
	ctx context.Context,
	deployment *runtimev1alpha1.WorkloadDeployment,
	missing *runtimev1alpha1.WorkloadReplicaSetReference,
	candidate *runtimev1alpha1.WorkloadReplicaSet,
) (*runtimev1alpha1.WorkloadReplicaSet, error) {
	candidate.Name = rolloutChildName(deployment.Name, string(deployment.UID)+"/replace/"+string(missing.UID))
	for _, ref := range []*runtimev1alpha1.WorkloadReplicaSetReference{deployment.Status.CurrentReplicaSet, deployment.Status.PreviousReplicaSet} {
		if ref != nil && ref.Name == candidate.Name {
			return nil, fmt.Errorf("replacement name %s is already recorded by the deployment", candidate.Name)
		}
	}
	candidate.Spec.Replicas = new(int32)
	err := r.createDeploymentReplicaSet(ctx, deployment, candidate)
	if err == nil {
		return r.recordReplacementReceipt(ctx, deployment, candidate, missing.UID)
	}
	if !apierrors.IsAlreadyExists(err) {
		return nil, err
	}
	existing, err := r.checkExistingReplicaSet(ctx, deployment, candidate.Name, &candidate.Spec.Template)
	if apierrors.IsNotFound(err) {
		return nil, condition.ErrStatusUnknown(fmt.Errorf("WorkloadReplicaSet %s has not reached the cache", candidate.Name))
	}
	if err != nil {
		return nil, err
	}
	if existing.Status.ReplacesReplicaSetUID == missing.UID {
		return existing, nil
	}
	// A lost Create response or receipt write leaves an idle, unrecorded
	// candidate. Retire that exact object and retry from a fresh Create.
	if existing.Status.ReplacesReplicaSetUID != "" || existing.Spec.Replicas == nil || *existing.Spec.Replicas != 0 {
		return nil, fmt.Errorf("replacement name %s is occupied by another ReplicaSet", candidate.Name)
	}
	if err := r.confirmDeploymentForChildWrite(ctx, deployment); err != nil {
		return nil, err
	}
	if err := deleteObservedObject(ctx, r.Client, existing); err != nil {
		return nil, err
	}
	condition.ForceRequeue(ctx)
	return nil, condition.ErrNoop()
}

// recordReplacementReceipt stamps missingUID onto the status of the ReplicaSet
// just returned by Create. A concurrent status write from the ReplicaSet
// controller can advance ResourceVersion before the patch lands; retrying
// against a fresh read still certifies only the exact UID and template digest
// that Create returned.
func (r *WorkloadDeploymentReconciler) recordReplacementReceipt(
	ctx context.Context,
	deployment *runtimev1alpha1.WorkloadDeployment,
	created *runtimev1alpha1.WorkloadReplicaSet,
	missingUID types.UID,
) (*runtimev1alpha1.WorkloadReplicaSet, error) {
	reader := r.APIReader
	if reader == nil {
		reader = r.Client
	}
	wantDigest := created.Spec.Template.Digest()
	current := created
	for attempt := range replacementReceiptAttempts {
		base := current.DeepCopy()
		current.Status.ReplacesReplicaSetUID = missingUID
		err := r.Status().Patch(ctx, current, client.MergeFromWithOptions(base, client.MergeFromWithOptimisticLock{}))
		if err == nil {
			return current, nil
		}
		if !apierrors.IsConflict(err) || attempt+1 == replacementReceiptAttempts {
			return current, err
		}
		fresh := &runtimev1alpha1.WorkloadReplicaSet{}
		if getErr := reader.Get(ctx, client.ObjectKeyFromObject(created), fresh); getErr != nil {
			return current, getErr
		}
		if fresh.UID != created.UID || !fresh.DeletionTimestamp.IsZero() ||
			!metav1.IsControlledBy(fresh, deployment) || fresh.Spec.Template.Digest() != wantDigest {
			return current, err
		}
		current = fresh
	}
	return current, nil
}

// checkExistingReplicaSet verifies the set found on a create retry or rollback.
func (r *WorkloadDeploymentReconciler) checkExistingReplicaSet(
	ctx context.Context,
	deployment *runtimev1alpha1.WorkloadDeployment,
	name string,
	template *runtimev1alpha1.WorkloadReplicaTemplate,
) (*runtimev1alpha1.WorkloadReplicaSet, error) {
	reader := r.APIReader
	if reader == nil {
		reader = r.Client
	}
	existing := &runtimev1alpha1.WorkloadReplicaSet{}
	if err := reader.Get(ctx, client.ObjectKey{Namespace: deployment.Namespace, Name: name}, existing); err != nil {
		return nil, fmt.Errorf("reading WorkloadReplicaSet %s: %w", name, err)
	}
	if !metav1.IsControlledBy(existing, deployment) {
		return nil, fmt.Errorf("WorkloadReplicaSet %s exists and is not controlled by this deployment", name)
	}
	digest := existing.Spec.Template.Digest()
	for _, recorded := range []*runtimev1alpha1.WorkloadReplicaSetReference{deployment.Status.CurrentReplicaSet, deployment.Status.PreviousReplicaSet} {
		if recorded != nil && recorded.Name == name && recorded.UID != "" &&
			(recorded.UID != existing.UID || recorded.TemplateDigest != digest) {
			return nil, fmt.Errorf("WorkloadReplicaSet %s differs from the set this deployment recorded", name)
		}
	}
	if digest != template.Digest() ||
		!apiequality.Semantic.DeepDerivative(template.Spec, existing.Spec.Template.Spec) {
		return nil, fmt.Errorf("WorkloadReplicaSet %s exists with a different template", name)
	}
	// Its deletion's watch event requeues this Deployment, which then creates it anew.
	if !existing.DeletionTimestamp.IsZero() {
		return nil, condition.ErrStatusUnknown(fmt.Errorf("WorkloadReplicaSet %s is being deleted", name))
	}
	return existing, nil
}

// currentReplicaSetForScale reads the deployment's current ReplicaSet and
// verifies its controller ownership and recorded pin before scaling or
// retiring previous sets.
func (r *WorkloadDeploymentReconciler) currentReplicaSetForScale(ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment) (*runtimev1alpha1.WorkloadReplicaSet, error) {
	cur := deployment.Status.CurrentReplicaSet
	if cur == nil {
		return nil, fmt.Errorf("current ReplicaSet is nil")
	}
	currentReplica := &runtimev1alpha1.WorkloadReplicaSet{}
	if err := r.Get(ctx, client.ObjectKey{
		Namespace: deployment.Namespace,
		Name:      cur.Name,
	}, currentReplica); err != nil {
		return nil, err
	}
	if !metav1.IsControlledBy(currentReplica, deployment) {
		return nil, condition.ErrStatusUnknown(fmt.Errorf("current ReplicaSet %s belongs to another owner", currentReplica.Name))
	}
	if cur.UID != "" && (currentReplica.UID != cur.UID || currentReplica.Spec.Template.Digest() != cur.TemplateDigest) {
		return nil, condition.ErrStatusUnknown(fmt.Errorf("current ReplicaSet %s differs from the set this deployment recorded", currentReplica.Name))
	}
	return currentReplica, nil
}

func (r *WorkloadDeploymentReconciler) reconcileScale(ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment) error {
	if !deployment.DeletionTimestamp.IsZero() {
		replicaSets, err := r.ownedReplicaSets(ctx, deployment)
		if err != nil {
			return err
		}
		r.setScaleStatus(ctx, deployment, replicaSets)
		return condition.ErrNoop()
	}

	if !deployment.Status.AllTrue(runtimev1alpha1.WorkloadDeploymentConditionSync, runtimev1alpha1.WorkloadDeploymentConditionDeploy) {
		return condition.ErrStatusUnknown(fmt.Errorf("deployment is not synced or not deployed"))
	}

	currentReplica, err := r.currentReplicaSetForScale(ctx, deployment)
	if err != nil {
		return err
	}
	curSetName := currentReplica.Name

	var prevSetName string
	if deployment.Status.PreviousReplicaSet != nil {
		prevSetName = deployment.Status.PreviousReplicaSet.Name
	}

	// If all we touched was the replica-count, update-it
	if deployment.Spec.Replicas != nil &&
		(currentReplica.Spec.Replicas == nil || *currentReplica.Spec.Replicas != *deployment.Spec.Replicas) {
		if err := r.confirmDeploymentForChildWrite(ctx, deployment); err != nil {
			return err
		}
		currentReplica.Spec.Replicas = deployment.Spec.Replicas
		if err := r.Update(ctx, currentReplica); err != nil {
			if isRefused(err) {
				recordRefused(r.Recorder, deployment, currentReplica, "Update", "WorkloadReplicaSet update refused", err)
			}
			return fmt.Errorf("updating WorkloadReplicaSet %s: %w", curSetName, err)
		}
	}

	// Delete any ReplicaSet except current & previous
	replicaSets, err := r.ownedReplicaSets(ctx, deployment)
	if err != nil {
		return err
	}
	for i := range replicaSets {
		rs := &replicaSets[i]
		if rs.Name == curSetName || rs.Name == prevSetName {
			continue
		}
		if err := r.confirmDeploymentForChildWrite(ctx, deployment); err != nil {
			return err
		}
		if err := deleteObservedObject(ctx, r.Client, rs); err != nil {
			return err
		}
	}

	replicas := r.setScaleStatus(ctx, deployment, replicaSets)

	// A ReplicaSet that cannot scale will not become available on its own,
	// so its reason is surfaced here rather than left on a generated name.
	// Only a failure computed for its current spec counts: a refusal of a
	// replica count since lowered describes nothing now. This comes before
	// the wait below, because a failing condition can be what keeps the ones
	// after it from catching up.
	for _, ct := range []condition.ConditionType{
		runtimev1alpha1.WorkloadReplicaSetConditionScaleUp,
		runtimev1alpha1.WorkloadReplicaSetConditionScaleDown,
	} {
		c := currentReplica.Status.GetCondition(ct)
		if c.Status == condition.ConditionFalse && c.ObservedGeneration == currentReplica.Generation {
			return fmt.Errorf("WorkloadReplicaSet %s %s: %s", curSetName, c.Type, c.Message)
		}
	}

	// Until the ReplicaSet has caught up with its spec, which is one
	// reconcile, Scale keeps saying what it said, so a replica change does not
	// flicker it. A ReplicaSet with no conditions yet has never been
	// reconciled, and falls through to the gate below.
	if !replicaSetCaughtUp(currentReplica) {
		return condition.ErrNoop()
	}

	// Gate Scale on the active ReplicaSet actually being available, so
	// WorkloadDeployment.Ready==True implies the underlying Workload is
	// running on a host. Without this, fresh deploys flip Ready=True the
	// moment the RS exists, before any workload has been placed.
	if !currentReplica.Status.IsAvailable() {
		// A host publishes a port for one Workload at a time. When the new
		// revision's replicas can be placed nowhere because the previous
		// revision's replicas hold their published ports, waiting for the
		// new revision to become available would wait forever, so the
		// previous one goes first, as a Kubernetes Deployment using
		// hostPort on one node needs.
		if prevSetName != "" && prevSetName != curSetName {
			blocked, err := r.previousHoldsPublishedPorts(ctx, currentReplica, replicaSets, prevSetName)
			if err != nil {
				return err
			}
			if blocked {
				if err := r.deletePreviousReplicaSet(ctx, deployment, prevSetName); err != nil {
					return err
				}
				if r.Recorder != nil {
					r.Recorder.Eventf(deployment, nil, corev1.EventTypeNormal, "PublishedPortsReleased", "Rollout",
						"Deleted previous WorkloadReplicaSet %s before the new one is available, because its replicas publish ports the new replicas need",
						prevSetName)
				}
				deployment.Status.PreviousReplicaSet = nil
				// As below: ErrSkipReconciliation skips reconcileReady, so requeue.
				condition.ForceRequeue(ctx)
				return condition.ErrSkipReconciliation()
			}
		}
		return condition.ErrStatusUnknown(fmt.Errorf(
			"current ReplicaSet not available yet: ready=%d unavailable=%d expected=%d",
			replicas.Ready, replicas.Unavailable, replicas.Expected))
	}
	// Verified for this spec; an ErrNoop above keeps the generation last verified.
	if err := r.stampVerifiedScale(ctx, deployment, currentReplica); err != nil {
		return err
	}

	if prevSetName != "" {
		if prevSetName != curSetName {
			if err := r.deletePreviousReplicaSet(ctx, deployment, prevSetName); err != nil {
				return err
			}
		}

		deployment.Status.PreviousReplicaSet = nil
		// ErrSkipReconciliation ends the pass before reconcileReady runs;
		// requeue so Ready picks up Scale's new generation even if the
		// previous ReplicaSet was already gone and emits no delete event.
		condition.ForceRequeue(ctx)
		return condition.ErrSkipReconciliation()
	}

	return nil
}

func (r *WorkloadDeploymentReconciler) deletePreviousReplicaSet(
	ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment, name string,
) error {
	reader := r.APIReader
	if reader == nil {
		reader = r.Client
	}
	previous := &runtimev1alpha1.WorkloadReplicaSet{}
	err := reader.Get(ctx, client.ObjectKey{Namespace: deployment.Namespace, Name: name}, previous)
	if client.IgnoreNotFound(err) != nil {
		return err
	}
	if err == nil && metav1.IsControlledBy(previous, deployment) {
		if err := r.confirmDeploymentForChildWrite(ctx, deployment); err != nil {
			return err
		}
		if err := deleteObservedObject(ctx, r.Client, previous); err != nil {
			return err
		}
	}
	return nil
}

// A deployment's status patch is optimistic, but scaling and retiring children
// already have side effects by the time that patch runs. Check the parent
// before those writes, since a stale current/previous pair can retire the new set.
func (r *WorkloadDeploymentReconciler) confirmDeploymentForChildWrite(ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment) error {
	if r.APIReader == nil {
		return nil
	}
	current := &runtimev1alpha1.WorkloadDeployment{}
	err := r.APIReader.Get(ctx, client.ObjectKeyFromObject(deployment), current)
	if client.IgnoreNotFound(err) != nil {
		return err
	}
	if err != nil || current.UID != deployment.UID || current.ResourceVersion != deployment.ResourceVersion {
		condition.ForceRequeue(ctx)
		return condition.ErrNoop()
	}
	return nil
}

// replicaSetCaughtUp reports whether every condition of a reconciled set holds
// for its current spec. A set with no conditions has never been reconciled.
func replicaSetCaughtUp(rs *runtimev1alpha1.WorkloadReplicaSet) bool {
	if len(rs.Status.Conditions) == 0 {
		return true
	}
	for _, ct := range []condition.ConditionType{
		runtimev1alpha1.WorkloadReplicaSetConditionScaleUp,
		runtimev1alpha1.WorkloadReplicaSetConditionScaleDown,
		condition.TypeReady,
	} {
		if rs.Status.GetCondition(ct).ObservedGeneration != rs.Generation {
			return false
		}
	}
	return true
}

// stampVerifiedScale stamps Scale with the deployment's generation. A new stamp
// first reads the set past the cache, where it may be newer, gone or replaced.
func (r *WorkloadDeploymentReconciler) stampVerifiedScale(
	ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment, cached *runtimev1alpha1.WorkloadReplicaSet,
) error {
	scale := deployment.Status.GetCondition(runtimev1alpha1.WorkloadDeploymentConditionScale)
	if scale.ObservedGeneration != deployment.Generation && r.APIReader != nil {
		current := &runtimev1alpha1.WorkloadReplicaSet{}
		err := r.APIReader.Get(ctx, client.ObjectKeyFromObject(cached), current)
		if apierrors.IsNotFound(err) {
			return condition.ErrStatusUnknown(fmt.Errorf("current ReplicaSet not found"))
		}
		if err != nil {
			return err
		}
		if current.UID != cached.UID {
			return condition.ErrStatusUnknown(fmt.Errorf("current ReplicaSet %s differs from the set this deployment recorded", current.Name))
		}
		if current.Generation != cached.Generation {
			condition.ForceRequeue(ctx)
			return condition.ErrNoop()
		}
	}
	condition.StampGeneration(ctx, deployment.Generation)
	return nil
}

func (r *WorkloadDeploymentReconciler) ownedReplicaSets(ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment) ([]runtimev1alpha1.WorkloadReplicaSet, error) {
	replicaSets := &runtimev1alpha1.WorkloadReplicaSetList{}
	if err := r.List(ctx, replicaSets, client.InNamespace(deployment.Namespace), client.MatchingFields{workloadDeploymentOwnerIndex: string(deployment.UID)}); err != nil {
		return nil, err
	}
	return replicaSets.Items, nil
}

// setScaleStatus reports the replicas of replicaSets on the Deployment.
func (r *WorkloadDeploymentReconciler) setScaleStatus(
	ctx context.Context,
	deployment *runtimev1alpha1.WorkloadDeployment,
	replicaSets []runtimev1alpha1.WorkloadReplicaSet,
) *runtimev1alpha1.ReplicaSetStatus {
	replicas := &runtimev1alpha1.ReplicaSetStatus{}
	if deployment.Spec.Replicas != nil {
		replicas.Expected = *deployment.Spec.Replicas
	}
	for i := range replicaSets {
		if rsStatus := replicaSets[i].Status.Replicas; rsStatus != nil {
			replicas.Current += rsStatus.Current
			replicas.Ready += rsStatus.Ready
			replicas.Unavailable += rsStatus.Unavailable
		}
	}

	condition.ForceStatusUpdate(ctx)
	deployment.Status.Replicas = replicas

	// Populate the flat /scale subresource fields (statusReplicasPath +
	// selectorpath) so HPA/KEDA can read the current replica count and a
	// non-empty selector, even while the current ReplicaSet isn't available, so
	// status reflects what the operator observed.
	deployment.Status.CurrentReplicas = replicas.Current
	deployment.Status.Selector = labels.Set{workloadDeploymentNameLabel: deployment.Name}.String()
	return replicas
}

func (r *WorkloadDeploymentReconciler) reconcileReady(ctx context.Context, deployment *runtimev1alpha1.WorkloadDeployment) error {
	if !deployment.DeletionTimestamp.IsZero() {
		return condition.ErrStatusUnknown(fmt.Errorf("deployment is being deleted"))
	}
	conditions := []condition.ConditionType{
		runtimev1alpha1.WorkloadDeploymentConditionArtifact,
		runtimev1alpha1.WorkloadDeploymentConditionSync,
		runtimev1alpha1.WorkloadDeploymentConditionDeploy,
		runtimev1alpha1.WorkloadDeploymentConditionScale,
	}
	// Unknown either way: Sync fails on every rollout until the new
	// ReplicaSet exists, which is progress rather than failure.
	if failed, ok := firstFailed(&deployment.Status.ConditionedStatus, conditions...); ok {
		return condition.ErrStatusUnknown(fmt.Errorf("%s: %s", failed.Type, failed.Message))
	}
	if !deployment.Status.AllTrue(conditions...) {
		return condition.ErrStatusUnknown(fmt.Errorf("deployment is not synced, deployed or scaled"))
	}
	// Ready holds for the generation Scale last verified, so a replicas-only
	// edit keeps Ready True without claiming the new generation.
	scale := deployment.Status.GetCondition(runtimev1alpha1.WorkloadDeploymentConditionScale)
	condition.StampGeneration(ctx, scale.ObservedGeneration)
	return nil
}

// newReconciler builds the condition pipeline Reconcile runs on r.Client. Each
// condition gates the ones after it, so the order is part of the behavior.
func (r *WorkloadDeploymentReconciler) newReconciler() *condition.ConditionedReconciler[*runtimev1alpha1.WorkloadDeployment] {
	reconciler := condition.NewConditionedReconciler(
		r.Client,
		r.Scheme,
		&runtimev1alpha1.WorkloadDeployment{},
		workloadDeploymentReconcileInterval)
	reconciler.ReadyRequeueInterval(r.ReadyRequeueInterval)
	reconciler.OptimisticStatusWrites()
	reconciler.BatchStatusUpdates()

	reconciler.SetCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact, r.reconcileArtifacts)
	reconciler.SetCondition(runtimev1alpha1.WorkloadDeploymentConditionSync, r.reconcileSync)
	reconciler.SetCondition(runtimev1alpha1.WorkloadDeploymentConditionDeploy, r.reconcileDeploy)
	reconciler.SetCondition(runtimev1alpha1.WorkloadDeploymentConditionScale, r.reconcileScale)
	reconciler.SetCondition(condition.TypeReady, r.reconcileReady)
	return reconciler
}

// SetupWithManager sets up the controller with the Manager.
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloaddeployments,verbs=get;list;watch;create;update;patch;delete
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloaddeployments/status,verbs=get;update;patch
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloaddeployments/finalizers,verbs=update

func (r *WorkloadDeploymentReconciler) SetupWithManager(mgr ctrl.Manager) error {
	r.APIReader = mgr.GetAPIReader()
	r.reconciler = r.newReconciler()

	// NOTE(lxf): We only touch Replicas that have been setup via Deployment
	deploymentGvk, err := gvkForType(&runtimev1alpha1.WorkloadDeployment{}, r.Scheme)
	if err != nil {
		return err
	}

	err = mgr.GetFieldIndexer().IndexField(context.Background(), &runtimev1alpha1.WorkloadReplicaSet{}, workloadDeploymentOwnerIndex, func(rawObj client.Object) []string {
		if ownerUID, ok := controllerUID(rawObj, deploymentGvk); ok {
			return []string{ownerUID}
		}

		return []string{}
	})
	if err != nil {
		return err
	}

	return ctrl.NewControllerManagedBy(mgr).
		For(&runtimev1alpha1.WorkloadDeployment{}).
		Watches(&runtimev1alpha1.WorkloadReplicaSet{}, coalesce(handler.EnqueueRequestForOwner(mgr.GetScheme(), mgr.GetRESTMapper(), &runtimev1alpha1.WorkloadDeployment{}, handler.OnlyControllerOwner())), builder.WithPredicates(childChanges())).
		Named("workload-deployment").
		Complete(r)
}

func resolveArtifacts(ctx context.Context, kubeClient client.Reader, namespace string, tpl *runtimev1alpha1.WorkloadReplicaTemplate, artifactsFrom []runtimev1alpha1.WorkloadDeploymentArtifact) error {
	artifactMap := make(map[string]runtimev1alpha1.Artifact)
	for _, a := range artifactsFrom {
		artifact := &runtimev1alpha1.Artifact{}
		if err := kubeClient.Get(ctx, client.ObjectKey{Name: a.ArtifactFrom.Name, Namespace: namespace}, artifact); err != nil {
			if client.IgnoreNotFound(err) == nil {
				return condition.ErrStatusUnknown(fmt.Errorf("artifact %s not found", a.ArtifactFrom.Name))
			}
			return err
		}
		artifactMap[a.Name] = *artifact
	}

	for i, comp := range tpl.Spec.Components {
		if !strings.HasPrefix(comp.Image, "artifact://") {
			continue
		}
		artifactName := strings.TrimPrefix(comp.Image, "artifact://")
		artifact, ok := artifactMap[artifactName]
		if !ok {
			return fmt.Errorf("artifact %s not found in deployment spec", artifactName)
		}
		comp.Image = artifact.Status.ArtifactURL
		tpl.Spec.Components[i] = comp
	}

	if tpl.Spec.Service != nil {
		if strings.HasPrefix(tpl.Spec.Service.Image, "artifact://") {
			artifactName := strings.TrimPrefix(tpl.Spec.Service.Image, "artifact://")
			artifact, ok := artifactMap[artifactName]
			if !ok {
				return fmt.Errorf("artifact %s not found in deployment spec", artifactName)
			}
			tpl.Spec.Service.Image = artifact.Status.ArtifactURL
		}
	}

	return nil
}

// previousHoldsPublishedPorts reports whether the replicas of current are
// stuck unplaced on published ports that the previous revision also
// publishes, so only removing the previous revision can let them place.
func (r *WorkloadDeploymentReconciler) previousHoldsPublishedPorts(
	ctx context.Context,
	current *runtimev1alpha1.WorkloadReplicaSet,
	replicaSets []runtimev1alpha1.WorkloadReplicaSet,
	prevSetName string,
) (bool, error) {
	var previous *runtimev1alpha1.WorkloadReplicaSet
	for i := range replicaSets {
		if replicaSets[i].Name == prevSetName {
			previous = &replicaSets[i]
			break
		}
	}
	if previous == nil || !templatesSharePublishedPort(&current.Spec.Template.Spec, &previous.Spec.Template.Spec) {
		return false, nil
	}
	var workloads runtimev1alpha1.WorkloadList
	if err := r.List(ctx, &workloads,
		client.InNamespace(current.Namespace),
		client.MatchingFields{workloadReplicaSetOwnerIndex: string(current.UID)},
	); err != nil {
		return false, err
	}
	for i := range workloads.Items {
		w := &workloads.Items[i]
		if w.Status.HostID == "" &&
			w.Status.GetCondition(runtimev1alpha1.WorkloadConditionHostSelection).Reason == reasonPublishedPortsInUse {
			return true, nil
		}
	}
	return false, nil
}
