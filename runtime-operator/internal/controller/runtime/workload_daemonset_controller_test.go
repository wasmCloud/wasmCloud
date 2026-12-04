package runtime

import (
	"context"
	"errors"
	"testing"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

const (
	testDaemonSetName      = "echo-everywhere"
	testDaemonSetUID       = "ds-uid"
	testDaemonSetNamespace = "default"
	dsHostA                = "ds-host-a"
	dsHostB                = "ds-host-b"
	dsHostC                = "ds-host-c"
	dsOtherGroup           = "other"
)

func daemonSetHostObj(hostID string, ready bool, hostLabels map[string]string) *runtimev1alpha1.Host {
	host := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{
			Name:      hostID,
			Namespace: testNamespace,
			Labels:    hostLabels,
		},
		HostID: hostID,
	}
	if ready {
		host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	}
	return host
}

func defaultGroupHost(hostID string) *runtimev1alpha1.Host {
	return daemonSetHostObj(hostID, true, map[string]string{testHostGroupLabel: testHostGroup})
}

func testDaemonSet(replicas int32) *runtimev1alpha1.WorkloadDaemonSet {
	ds := &runtimev1alpha1.WorkloadDaemonSet{
		ObjectMeta: metav1.ObjectMeta{
			Namespace: testDaemonSetNamespace,
			Name:      testDaemonSetName,
			UID:       testDaemonSetUID,
		},
		Spec: runtimev1alpha1.WorkloadDaemonSetSpec{
			ReplicasPerHost: &replicas,
			Template: runtimev1alpha1.WorkloadReplicaTemplate{
				Spec: runtimev1alpha1.WorkloadSpec{
					HostSelector: map[string]string{testHostGroupLabel: testHostGroup},
					Components: []runtimev1alpha1.WorkloadComponent{
						{Name: "echo", Image: "echo:v1"},
					},
				},
			},
		},
	}
	ds.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDaemonSetConditionArtifact))
	return ds
}

func newDaemonSetReconciler(t *testing.T, objs ...client.Object) *WorkloadDaemonSetReconciler {
	t.Helper()
	s := newScaleTestScheme(t)
	c := daemonSetClientBuilder(t, s, objs...).Build()
	return &WorkloadDaemonSetReconciler{
		Client:            finalizingTestClient{c},
		APIReader:         c,
		Scheme:            s,
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
}

// daemonSetClientBuilder is the fake client the DaemonSet tests share, with
// the owner index the reconciler lists its Workloads by.
func daemonSetClientBuilder(t *testing.T, s *runtime.Scheme, objs ...client.Object) *fake.ClientBuilder {
	t.Helper()
	daemonSetGvk, err := gvkForType(&runtimev1alpha1.WorkloadDaemonSet{}, s)
	if err != nil {
		t.Fatalf("gvk: %v", err)
	}
	return fake.NewClientBuilder().
		WithScheme(s).
		WithObjects(objs...).
		WithStatusSubresource(&runtimev1alpha1.WorkloadDaemonSet{}).
		WithIndex(&runtimev1alpha1.Workload{}, workloadDaemonSetOwnerIndex,
			func(obj client.Object) []string {
				if ownerUID, ok := controllerUID(obj, daemonSetGvk); ok {
					return []string{ownerUID}
				}
				return nil
			})
}

// workloadsByHost lists the DaemonSet's live Workloads keyed by pinned HostID.
func workloadsByHost(t *testing.T, r *WorkloadDaemonSetReconciler) map[string][]runtimev1alpha1.Workload {
	t.Helper()
	workloads := &runtimev1alpha1.WorkloadList{}
	if err := r.List(context.Background(), workloads,
		client.InNamespace(testDaemonSetNamespace),
		client.MatchingFields{workloadDaemonSetOwnerIndex: testDaemonSetUID},
	); err != nil {
		t.Fatalf("list workloads: %v", err)
	}
	byHost := map[string][]runtimev1alpha1.Workload{}
	for _, w := range workloads.Items {
		byHost[w.Spec.HostID] = append(byHost[w.Spec.HostID], w)
	}
	return byHost
}

func schedule(t *testing.T, r *WorkloadDaemonSetReconciler, ds *runtimev1alpha1.WorkloadDaemonSet) {
	t.Helper()
	if err := r.reconcileSchedule(context.Background(), ds); err != nil {
		t.Fatalf("reconcileSchedule: %v", err)
	}
}

// markAllAvailable sets Ready=True on every Workload the DaemonSet owns.
func markAllAvailable(t *testing.T, r *WorkloadDaemonSetReconciler) {
	t.Helper()
	for _, workloads := range workloadsByHost(t, r) {
		for i := range workloads {
			w := &workloads[i]
			w.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
			if err := r.Update(context.Background(), w); err != nil {
				t.Fatalf("update workload status: %v", err)
			}
		}
	}
}

func assertPerHost(t *testing.T, byHost map[string][]runtimev1alpha1.Workload, want map[string]int) {
	t.Helper()
	if len(byHost) != len(want) {
		t.Fatalf("expected workloads on hosts %v, got %d hosts: %v", want, len(byHost), byHost)
	}
	for hostID, n := range want {
		if got := len(byHost[hostID]); got != n {
			t.Fatalf("host %s: expected %d workloads, got %d", hostID, n, got)
		}
	}
}

func TestDaemonSetSchedule_RunsReplicasOnEveryMatchingHost(t *testing.T) {
	ds := testDaemonSet(2)
	other := daemonSetHostObj("host-other", true, map[string]string{testHostGroupLabel: dsOtherGroup})
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), defaultGroupHost(dsHostB), other)

	schedule(t, r, ds)

	byHost := workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 2, dsHostB: 2})
	w := byHost[dsHostA][0]
	if w.Labels[workloadDaemonSetNameLabel] != testDaemonSetName {
		t.Fatalf("expected selector label on workload, got %v", w.Labels)
	}
	if w.Annotations[workloadDaemonSetNameAnnotation] != testDaemonSetName {
		t.Fatalf("expected stable-name annotation on workload, got %v", w.Annotations)
	}

	if ds.Status.Replicas == nil || ds.Status.Replicas.Expected != 4 {
		t.Fatalf("expected Replicas.Expected=4, got %+v", ds.Status.Replicas)
	}
	if ds.Status.DesiredHosts != 2 {
		t.Fatalf("expected DesiredHosts=2, got %d", ds.Status.DesiredHosts)
	}
	// Status reflects this pass's creates.
	if ds.Status.Replicas.Current != 4 {
		t.Fatalf("expected Replicas.Current=4 after the first pass, got %d", ds.Status.Replicas.Current)
	}
}

// staleCacheClient reads like an informer cache that holds no Workloads yet.
type staleCacheClient struct {
	client.Client
}

func (c staleCacheClient) Get(ctx context.Context, key client.ObjectKey, obj client.Object, opts ...client.GetOption) error {
	if _, ok := obj.(*runtimev1alpha1.Workload); ok {
		return apierrors.NewNotFound(schema.GroupResource{Group: "runtime.wasmcloud.dev", Resource: workloadResource}, key.Name)
	}
	return c.Client.Get(ctx, key, obj, opts...)
}

// A reconcile that runs before the cache holds the last pass's creates
// collides with them by name instead of starting a second set, and the
// collision is not an error even though the cache can't find them either.
func TestDaemonSetSchedule_StaleCacheDoesNotDuplicate(t *testing.T) {
	ds := testDaemonSet(2)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA))
	schedule(t, r, ds)
	r.Client = staleCacheClient{Client: r.Client}

	template := ds.Spec.Template.DeepCopy()
	host := &daemonSetHost{}
	if err := r.syncHost(context.Background(), ds, template, template.Hash(), dsHostA, host, 2, map[string]bool{}); err != nil {
		t.Fatalf("syncHost with a stale view: %v", err)
	}

	if len(host.current) != 2 {
		t.Fatalf("expected the 2 existing instances counted, got %d", len(host.current))
	}
	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 2})
}

// orphanedWorkload is what --cascade=orphan leaves: an instance with the
// DaemonSet's label and no controller.
func orphanedWorkload(name, hostID, generation string) *runtimev1alpha1.Workload {
	return &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{
			Namespace: testDaemonSetNamespace,
			Name:      name,
			Labels:    map[string]string{workloadDaemonSetNameLabel: testDaemonSetName},
			Annotations: map[string]string{
				workloadDaemonSetGenerationAnnotation: generation,
				workloadDaemonSetNameAnnotation:       testDaemonSetName,
			},
		},
		Spec: runtimev1alpha1.WorkloadSpec{HostID: hostID},
	}
}

// otherControllerRef makes a Workload belong to something other than the DaemonSet.
func otherControllerRef() metav1.OwnerReference {
	controller := true
	return metav1.OwnerReference{
		APIVersion: runtimev1alpha1.GroupVersion.String(),
		Kind:       "WorkloadReplicaSet",
		Name:       "another-replicaset",
		UID:        "another-uid",
		Controller: &controller,
	}
}

func TestDaemonSetSchedule_AdoptsOrphanInSlot(t *testing.T) {
	ds := testDaemonSet(1)
	hash := ds.Spec.Template.Hash()
	orphan := orphanedWorkload(daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 0), dsHostA, hash)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), orphan)

	schedule(t, r, ds)

	byHost := workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 1})
	if byHost[dsHostA][0].Name != orphan.Name {
		t.Fatalf("expected the orphan adopted, got %s", byHost[dsHostA][0].Name)
	}
}

// An orphan of an older template has a name no create collides with. It
// rolls like any other outdated instance.
func TestDaemonSetSchedule_OrphanOfOldTemplateRolls(t *testing.T) {
	ds := testDaemonSet(1)
	orphan := orphanedWorkload("echo-everywhere-old-0", dsHostA, "old-template")
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), orphan)

	schedule(t, r, ds)
	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 2})

	markAllAvailable(t, r)
	schedule(t, r, ds)

	byHost := workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 1})
	if byHost[dsHostA][0].Name == orphan.Name {
		t.Fatalf("expected the old-template orphan replaced, got %s", orphan.Name)
	}
}

// A re-apply with a lower replicasPerHost leaves orphans in slots it won't fill.
func TestDaemonSetSchedule_ExcessOrphansAreRemoved(t *testing.T) {
	ds := testDaemonSet(1)
	hash := ds.Spec.Template.Hash()
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA),
		orphanedWorkload(daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 0), dsHostA, hash),
		orphanedWorkload(daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 1), dsHostA, hash),
	)

	schedule(t, r, ds)

	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1})
	labelled := &runtimev1alpha1.WorkloadList{}
	if err := r.List(context.Background(), labelled, client.InNamespace(testDaemonSetNamespace)); err != nil {
		t.Fatalf("list workloads: %v", err)
	}
	if len(labelled.Items) != 1 {
		t.Fatalf("expected the excess orphan removed, got %d workloads", len(labelled.Items))
	}
}

func TestDaemonSetSchedule_OrphanOnLeftHostIsRemoved(t *testing.T) {
	ds := testDaemonSet(1)
	orphan := orphanedWorkload("echo-everywhere-gone-0", dsHostB, ds.Spec.Template.Hash())
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), orphan)

	schedule(t, r, ds)

	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1})
	err := r.Get(context.Background(), client.ObjectKeyFromObject(orphan), &runtimev1alpha1.Workload{})
	if !apierrors.IsNotFound(err) {
		t.Fatalf("expected the orphan on a departed host removed, got %v", err)
	}
}

// An orphan already being deleted isn't adopted, and its name stays taken.
func TestDaemonSetSchedule_TerminatingOrphanHoldsItsSlot(t *testing.T) {
	ds := testDaemonSet(1)
	hash := ds.Spec.Template.Hash()
	orphan := orphanedWorkload(daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 0), dsHostA, hash)
	now := metav1.Now()
	orphan.DeletionTimestamp = &now
	orphan.Finalizers = []string{"example.com/hold"}
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), orphan)

	schedule(t, r, ds)

	byHost := workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 1})
	if byHost[dsHostA][0].Name != daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 1) {
		t.Fatalf("expected the next slot used, got %s", byHost[dsHostA][0].Name)
	}

	// With nothing left to do, a stuck orphan costs no API read on later passes.
	r.APIReader = failingReader{}
	schedule(t, r, ds)
}

// errUncachedRead is what failingReader returns, so tests can tell its reads
// from other failures.
var errUncachedRead = errors.New("unexpected uncached read")

// failingReader rejects every read past the cache.
type failingReader struct{}

func (failingReader) Get(context.Context, client.ObjectKey, client.Object, ...client.GetOption) error {
	return errUncachedRead
}

func (failingReader) List(context.Context, client.ObjectList, ...client.ListOption) error {
	return errUncachedRead
}

// predecessorInstance is what a deleted DaemonSet of the same name leaves until
// the garbage collector reaches it: running, and still pointing at the old UID.
func predecessorInstance(name, hostID, generation string) *runtimev1alpha1.Workload {
	workload := orphanedWorkload(name, hostID, generation)
	controller := true
	workload.OwnerReferences = []metav1.OwnerReference{{
		APIVersion: runtimev1alpha1.GroupVersion.String(),
		Kind:       workloadDaemonSetKind,
		Name:       testDaemonSetName,
		UID:        "deleted-ds-uid",
		Controller: &controller,
	}}
	workload.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	return workload
}

// Deleting and re-applying a DaemonSet reuses its name. The old Workloads are
// on their way out, so the new one starts its own without waiting and isn't
// Ready on the strength of theirs.
func TestDaemonSetSchedule_PredecessorInstancesDoNotCount(t *testing.T) {
	ds := testDaemonSet(1)
	hash := ds.Spec.Template.Hash()
	old := predecessorInstance(daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 0), dsHostA, hash)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), old)

	schedule(t, r, ds)

	byHost := workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 1})
	if byHost[dsHostA][0].Name != daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 1) {
		t.Fatalf("expected the next slot used, got %s", byHost[dsHostA][0].Name)
	}
	if ds.Status.ReadyHosts != 0 {
		t.Fatalf("expected the old instance not counted as ready, got %d ready hosts", ds.Status.ReadyHosts)
	}

	got := &runtimev1alpha1.Workload{}
	if err := r.Get(context.Background(), client.ObjectKeyFromObject(old), got); err != nil {
		t.Fatalf("expected the garbage collector left to remove the old instance: %v", err)
	}
	if owner := metav1.GetControllerOf(got); owner == nil || owner.UID != "deleted-ds-uid" {
		t.Fatalf("expected the old owner kept, got %v", owner)
	}

	ds.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDaemonSetConditionSchedule))
	if err := r.reconcileReady(context.Background(), ds); !condition.IsStatusUnknown(err) {
		t.Fatalf("expected Ready to wait for the new instance, got %v", err)
	}
}

// An instance the cache hasn't shown yet is one the next pass handles, so the
// collision with it is a retry rather than an error, and starts nothing.
func TestDaemonSetSchedule_CollisionWithUnseenInstanceRetries(t *testing.T) {
	ds := testDaemonSet(1)
	template := ds.Spec.Template.DeepCopy()
	hash := template.Hash()
	name := daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 0)
	for _, tc := range []struct {
		name     string
		existing *runtimev1alpha1.Workload
	}{
		{name: "orphan", existing: orphanedWorkload(name, dsHostA, hash)},
		{name: "predecessor", existing: predecessorInstance(name, dsHostA, hash)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), tc.existing)

			err := r.syncHost(context.Background(), ds, template, hash, dsHostA, &daemonSetHost{}, 1, map[string]bool{})
			if !errors.Is(err, condition.ErrNoop()) {
				t.Fatalf("expected a no-op, got %v", err)
			}
			assertPerHost(t, workloadsByHost(t, r), map[string]int{})
		})
	}
}

// hiddenWorkloadsClient reads like a cache that hasn't seen any Workloads yet.
type hiddenWorkloadsClient struct {
	client.Client
}

func (c hiddenWorkloadsClient) List(ctx context.Context, list client.ObjectList, opts ...client.ListOption) error {
	if _, ok := list.(*runtimev1alpha1.WorkloadList); ok {
		return nil
	}
	return c.Client.List(ctx, list, opts...)
}

// A pass that stops to wait for the cache has to come back soon, not on the
// next interval. Only the Schedule condition runs, so no other condition's
// change can cause the requeue.
func TestDaemonSetReconcile_RetriesRequeue(t *testing.T) {
	const interval = time.Hour
	for _, tc := range []struct {
		name string
		stub func(client.Client) client.Client
	}{
		{name: "create collides with an unseen orphan", stub: func(c client.Client) client.Client { return hiddenWorkloadsClient{Client: c} }},
		{name: "adoption conflicts", stub: func(c client.Client) client.Client { return conflictingPatchClient{Client: c} }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ds := testDaemonSet(1)
			hash := ds.Spec.Template.Hash()
			orphan := orphanedWorkload(daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 0), dsHostA, hash)
			r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), orphan)
			r.Client = tc.stub(r.Client)

			reconciler := condition.NewConditionedReconciler(r.Client, r.Scheme, &runtimev1alpha1.WorkloadDaemonSet{}, interval)
			reconciler.SetCondition(runtimev1alpha1.WorkloadDaemonSetConditionSchedule, r.reconcileSchedule)
			result, err := reconciler.Reconcile(context.Background(), reconcile.Request{NamespacedName: client.ObjectKeyFromObject(ds)})
			if err != nil {
				t.Fatalf("reconcile: %v", err)
			}
			if result.RequeueAfter >= interval {
				t.Fatalf("expected an early requeue, got %s", result.RequeueAfter)
			}
		})
	}
}

// During a delete the counts follow the Workloads as they go, Ready drops, and
// nothing is cleaned up on the garbage collector's behalf.
func TestDaemonSetSchedule_StatusFollowsADelete(t *testing.T) {
	ds := testDaemonSet(1)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), defaultGroupHost(dsHostB))
	schedule(t, r, ds)
	markAllAvailable(t, r)
	schedule(t, r, ds)
	ds.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDaemonSetConditionSchedule))
	if err := r.reconcileReady(context.Background(), ds); err != nil {
		t.Fatalf("expected Ready before the delete, got %v", err)
	}
	if ds.Status.ReadyHosts != 2 {
		t.Fatalf("expected 2 ready hosts before the delete, got %d", ds.Status.ReadyHosts)
	}

	now := metav1.Now()
	ds.DeletionTimestamp = &now
	ds.Finalizers = []string{metav1.FinalizerDeleteDependents}
	if err := r.reconcileReady(context.Background(), ds); !condition.IsStatusUnknown(err) {
		t.Fatalf("expected Ready to drop as the delete starts, got %v", err)
	}

	onA := workloadsByHost(t, r)[dsHostA][0]
	if err := r.Delete(context.Background(), &onA); err != nil {
		t.Fatalf("delete workload: %v", err)
	}
	departed := &runtimev1alpha1.Host{}
	if err := r.Get(context.Background(), client.ObjectKey{Namespace: testNamespace, Name: dsHostB}, departed); err != nil {
		t.Fatalf("get host: %v", err)
	}
	if err := r.Delete(context.Background(), departed); err != nil {
		t.Fatalf("delete host: %v", err)
	}

	if err := r.reconcileSchedule(context.Background(), ds); !errors.Is(err, condition.ErrNoop()) {
		t.Fatalf("expected a no-op, got %v", err)
	}
	if ds.Status.ReadyHosts != 0 || ds.Status.Replicas.Current != 0 {
		t.Fatalf("expected the counts to follow the delete, got %d ready hosts, %d current",
			ds.Status.ReadyHosts, ds.Status.Replicas.Current)
	}
	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostB: 1})
}

// A chart uninstall can remove the Artifacts along with the DaemonSet. The
// counts still follow the Workloads, which are no longer compared to a template.
func TestDaemonSetSchedule_DeleteReportsWithoutArtifacts(t *testing.T) {
	ds := testDaemonSet(1)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA))
	schedule(t, r, ds)
	markAllAvailable(t, r)

	now := metav1.Now()
	ds.DeletionTimestamp = &now
	ds.Finalizers = []string{metav1.FinalizerDeleteDependents}
	ds.Spec.Artifacts = []runtimev1alpha1.WorkloadDeploymentArtifact{{
		Name:         "gone",
		ArtifactFrom: corev1.LocalObjectReference{Name: "gone"},
	}}
	ds.Status.SetConditions(condition.UnknownCondition(runtimev1alpha1.WorkloadDaemonSetConditionArtifact, "Reconcile", "artifact gone not found"))

	if err := r.reconcileSchedule(context.Background(), ds); !errors.Is(err, condition.ErrNoop()) {
		t.Fatalf("expected a no-op, got %v", err)
	}
	if ds.Status.ReadyHosts != 1 || ds.Status.UpdatedHosts != 1 || ds.Status.Replicas.Current != 1 {
		t.Fatalf("expected the instance counted, got %d ready hosts, %d updated, %d current",
			ds.Status.ReadyHosts, ds.Status.UpdatedHosts, ds.Status.Replicas.Current)
	}
}

// Deleting with --cascade=orphan orphans the Workloads while the DaemonSet is
// still there, and the cached copy may not show the delete yet. Adopting them
// back, or starting more, would undo what the delete asked for.
func TestDaemonSetSchedule_DeletingDaemonSetLeavesOrphans(t *testing.T) {
	for _, tc := range []struct {
		name        string
		staleCached bool
		terminating bool
	}{
		{name: "cached copy shows the delete"},
		{name: "cached copy predates the delete", staleCached: true},
		{name: "cached copy predates the delete, orphan terminating", staleCached: true, terminating: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ds := testDaemonSet(1)
			now := metav1.Now()
			ds.DeletionTimestamp = &now
			ds.Finalizers = []string{metav1.FinalizerOrphanDependents}
			hash := ds.Spec.Template.Hash()
			orphan := orphanedWorkload(daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 0), dsHostA, hash)
			if tc.terminating {
				orphan.DeletionTimestamp = &now
				orphan.Finalizers = []string{"example.com/hold"}
			}
			r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), orphan)

			seen := ds.DeepCopy()
			if tc.staleCached {
				seen.DeletionTimestamp = nil
			}
			if err := r.reconcileSchedule(context.Background(), seen); !errors.Is(err, condition.ErrNoop()) {
				t.Fatalf("expected a no-op, got %v", err)
			}

			got := &runtimev1alpha1.Workload{}
			if err := r.Get(context.Background(), client.ObjectKeyFromObject(orphan), got); err != nil {
				t.Fatalf("get orphan: %v", err)
			}
			if owner := metav1.GetControllerOf(got); owner != nil {
				t.Fatalf("expected the orphan left alone, got owner %s", owner.Name)
			}
			assertPerHost(t, workloadsByHost(t, r), map[string]int{})
		})
	}
}

// conflictingPatchClient rejects every patch as coming from a stale read.
type conflictingPatchClient struct {
	client.Client
}

func (c conflictingPatchClient) Patch(_ context.Context, obj client.Object, _ client.Patch, _ ...client.PatchOption) error {
	return apierrors.NewConflict(schema.GroupResource{Group: "runtime.wasmcloud.dev", Resource: workloadResource}, obj.GetName(), errors.New("stale"))
}

// An orphan that changed since the cached read may have a new owner, so the
// pass stops without an error or a new instance and tries again.
func TestDaemonSetSchedule_AdoptionConflictRetries(t *testing.T) {
	ds := testDaemonSet(1)
	hash := ds.Spec.Template.Hash()
	orphan := orphanedWorkload(daemonSetWorkloadName(testDaemonSetName, dsHostA, hash, 0), dsHostA, hash)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), orphan)
	r.Client = conflictingPatchClient{Client: r.Client}

	if err := r.reconcileSchedule(context.Background(), ds); !errors.Is(err, condition.ErrNoop()) {
		t.Fatalf("expected a no-op, got %v", err)
	}
	assertPerHost(t, workloadsByHost(t, r), map[string]int{})
}

// The label value of a long name can equal another DaemonSet's whole name, and
// a copied manifest can carry the label. Neither makes a Workload an orphan of
// this DaemonSet, so it is left running.
func TestDaemonSetSchedule_LabelAloneIsNotAdopted(t *testing.T) {
	for _, tc := range []struct {
		name        string
		annotations map[string]string
	}{
		{name: "another DaemonSet's instance", annotations: map[string]string{workloadDaemonSetNameAnnotation: "a-longer-name"}},
		{name: "no DaemonSet annotation"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ds := testDaemonSet(1)
			other := orphanedWorkload("echo-everywhere-other-0", dsHostB, "other-template")
			other.Annotations = tc.annotations
			r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), other)

			schedule(t, r, ds)

			got := &runtimev1alpha1.Workload{}
			if err := r.Get(context.Background(), client.ObjectKeyFromObject(other), got); err != nil {
				t.Fatalf("expected the Workload left running: %v", err)
			}
			if owner := metav1.GetControllerOf(got); owner != nil {
				t.Fatalf("expected no owner, got %s", owner.Name)
			}
			assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1})
		})
	}
}

// A foreground delete is waiting on these Workloads to go, so none may start.
func TestDaemonSetSchedule_DeletingDaemonSetStartsNothing(t *testing.T) {
	ds := testDaemonSet(1)
	now := metav1.Now()
	ds.DeletionTimestamp = &now
	ds.Finalizers = []string{metav1.FinalizerDeleteDependents}
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA))

	if err := r.reconcileSchedule(context.Background(), ds); !errors.Is(err, condition.ErrNoop()) {
		t.Fatalf("expected a no-op, got %v", err)
	}
	assertPerHost(t, workloadsByHost(t, r), map[string]int{})
}

// Without the DaemonSet's label a Workload isn't an orphan of it, so one that
// happens to hold a slot's name is an error rather than taken over. A retry
// wouldn't help, since the label is how a later pass would find it.
func TestDaemonSetSchedule_UnlabelledSlotHolderFails(t *testing.T) {
	for _, tc := range []struct {
		name        string
		annotations map[string]string
	}{
		{name: "no annotation"},
		{name: "DaemonSet annotation", annotations: map[string]string{workloadDaemonSetNameAnnotation: testDaemonSetName}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ds := testDaemonSet(1)
			holder := &runtimev1alpha1.Workload{
				ObjectMeta: metav1.ObjectMeta{
					Namespace:   testDaemonSetNamespace,
					Name:        daemonSetWorkloadName(testDaemonSetName, dsHostA, ds.Spec.Template.Hash(), 0),
					Annotations: tc.annotations,
				},
				Spec: runtimev1alpha1.WorkloadSpec{HostID: dsHostA},
			}
			r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), holder)

			err := r.reconcileSchedule(context.Background(), ds)
			if err == nil || errors.Is(err, condition.ErrNoop()) {
				t.Fatalf("expected an error for a slot held by an unlabelled Workload, got %v", err)
			}
			got := &runtimev1alpha1.Workload{}
			if err := r.Get(context.Background(), client.ObjectKeyFromObject(holder), got); err != nil {
				t.Fatalf("get holder: %v", err)
			}
			if metav1.GetControllerOf(got) != nil {
				t.Fatal("expected the unlabelled Workload left alone")
			}
		})
	}
}

// A Workload another controller owns is not an orphan, even with the label.
func TestDaemonSetSchedule_LeavesLabelledWorkloadOfAnotherController(t *testing.T) {
	ds := testDaemonSet(1)
	other := orphanedWorkload("echo-everywhere-other-0", dsHostA, ds.Spec.Template.Hash())
	other.OwnerReferences = []metav1.OwnerReference{otherControllerRef()}
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), other)

	schedule(t, r, ds)

	got := &runtimev1alpha1.Workload{}
	if err := r.Get(context.Background(), client.ObjectKeyFromObject(other), got); err != nil {
		t.Fatalf("get workload: %v", err)
	}
	if owner := metav1.GetControllerOf(got); owner == nil || owner.Name != otherControllerRef().Name {
		t.Fatalf("expected its owner kept, got %v", owner)
	}
	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1})
}

func TestDaemonSetSchedule_SlotOwnedByAnotherControllerFails(t *testing.T) {
	ds := testDaemonSet(1)
	foreign := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{
			Namespace:       testDaemonSetNamespace,
			Name:            daemonSetWorkloadName(testDaemonSetName, dsHostA, ds.Spec.Template.Hash(), 0),
			OwnerReferences: []metav1.OwnerReference{otherControllerRef()},
		},
	}
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), foreign)

	err := r.reconcileSchedule(context.Background(), ds)
	if err == nil || errors.Is(err, condition.ErrNoop()) {
		t.Fatalf("expected an error for a slot another controller owns, got %v", err)
	}
}

// The ReplicaSet and Deployment annotations name the workload on the host,
// so a template copied from another manifest must not carry them through.
func TestDaemonSetSchedule_StripsReservedAnnotations(t *testing.T) {
	ds := testDaemonSet(1)
	ds.Spec.Template.Annotations = map[string]string{
		workloadDeploymentNameAnnotation: "someone-else",
		workloadReplicaSetNameAnnotation: "someone-else-abc",
		"example.com/keep":               "yes",
	}
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA))
	schedule(t, r, ds)

	annotations := workloadsByHost(t, r)[dsHostA][0].Annotations
	if _, ok := annotations[workloadDeploymentNameAnnotation]; ok {
		t.Fatalf("workload-deployment annotation leaked onto the instance: %v", annotations)
	}
	if _, ok := annotations[workloadReplicaSetNameAnnotation]; ok {
		t.Fatalf("workload-replicaset-name annotation leaked onto the instance: %v", annotations)
	}
	if annotations["example.com/keep"] != "yes" || annotations[workloadDaemonSetNameAnnotation] != testDaemonSetName {
		t.Fatalf("expected user and daemonset annotations kept, got %v", annotations)
	}
}

// An instance whose Sync went False while its host was down is not failed
// until it stays down for the grace period after the host is Ready again.
func TestDaemonSetSchedule_HostBlipKeepsInstances(t *testing.T) {
	for _, tc := range []struct {
		name        string
		hostReadyAt time.Time
		wantKept    bool
	}{
		{name: "host just came back", hostReadyAt: time.Now(), wantKept: true},
		{name: "host back past the grace period", hostReadyAt: time.Now().Add(-10 * time.Minute), wantKept: false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ds := testDaemonSet(1)
			hostA := defaultGroupHost(dsHostA)
			hostA.Status.Conditions[0].LastTransitionTime = metav1.NewTime(tc.hostReadyAt)
			r := newDaemonSetReconciler(t, ds, hostA)
			schedule(t, r, ds)

			w := workloadsByHost(t, r)[dsHostA][0]
			sync := condition.ErrorCondition(runtimev1alpha1.WorkloadConditionSync, "Reconcile", errors.New("host unreachable"))
			sync.LastTransitionTime = metav1.NewTime(time.Now().Add(-5 * time.Minute))
			w.Status.Conditions = []condition.Condition{sync}
			if err := r.Update(context.Background(), &w); err != nil {
				t.Fatalf("update workload status: %v", err)
			}

			schedule(t, r, ds)

			kept := false
			for _, got := range workloadsByHost(t, r)[dsHostA] {
				if got.Name == w.Name {
					kept = true
				}
			}
			if kept != tc.wantKept {
				t.Fatalf("expected kept=%v for %s", tc.wantKept, w.Name)
			}
		})
	}
}

func TestDaemonSetsForHost_OnlyMatchingDaemonSets(t *testing.T) {
	matching := testDaemonSet(1)
	other := testDaemonSet(1)
	other.Name = "elsewhere"
	other.UID = "other-uid"
	other.Spec.Template.Spec.HostSelector = map[string]string{testHostGroupLabel: dsOtherGroup}
	isolated := testDaemonSet(1)
	isolated.Name = "isolated"
	isolated.UID = "isolated-uid"
	isolated.Spec.Template.Spec.Environment = testDaemonSetNamespace
	r := newDaemonSetReconciler(t, matching, other, isolated)

	host := defaultGroupHost(dsHostA)
	host.Environment = "tenant-b"
	requests := r.daemonSetsForHost(context.Background(), host)

	if len(requests) != 1 || requests[0].Name != testDaemonSetName {
		t.Fatalf("expected only %s enqueued, got %v", testDaemonSetName, requests)
	}
}

// A host that does not advertise a feature the template uses gets no
// instances until a heartbeat advertises it, and that heartbeat requeues.
func TestDaemonSetSchedule_SkipsHostLackingRequiredFeature(t *testing.T) {
	ds := testDaemonSet(1)
	ds.Spec.Template.Spec.HostInterfaces = []runtimev1alpha1.HostInterface{{
		PluginSecretFrom: []runtimev1alpha1.PluginSecretReference{{Name: testPluginSecretDB}},
		Namespace:        "wasi",
		Package:          "config",
		Interfaces:       []string{"store"},
	}}
	upgraded := defaultGroupHost(dsHostA)
	advertiseFeature(upgraded, runtimev1alpha1.HostFeaturePluginSecretRefs)
	older := defaultGroupHost(dsHostB)
	r := newDaemonSetReconciler(t, ds, upgraded, older)
	schedule(t, r, ds)

	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1})
	if ds.Status.DesiredHosts != 1 {
		t.Fatalf("expected DesiredHosts=1 with one capable host, got %d", ds.Status.DesiredHosts)
	}

	before := older.DeepCopy()
	advertiseFeature(older, runtimev1alpha1.HostFeaturePluginSecretRefs)
	if !hostPlacementChanged.Update(event.UpdateEvent{ObjectOld: before, ObjectNew: older}) {
		t.Fatal("a host newly advertising a feature must requeue its DaemonSets")
	}
	if err := r.Update(context.Background(), older); err != nil {
		t.Fatalf("update host status: %v", err)
	}
	schedule(t, r, ds)

	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1, dsHostB: 1})
}

func TestDaemonSetSchedule_NewHostGetsInstances(t *testing.T) {
	ds := testDaemonSet(2)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA))
	schedule(t, r, ds)
	before := workloadsByHost(t, r)[dsHostA]

	if err := r.Create(context.Background(), defaultGroupHost(dsHostB)); err != nil {
		t.Fatalf("create host: %v", err)
	}
	schedule(t, r, ds)

	byHost := workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 2, dsHostB: 2})
	for i, w := range byHost[dsHostA] {
		if w.Name != before[i].Name {
			t.Fatalf("existing host's workloads were replaced: %s -> %s", before[i].Name, w.Name)
		}
	}
}

func TestDaemonSetSchedule_RemovedHostIsNotRescheduled(t *testing.T) {
	ds := testDaemonSet(2)
	hostB := defaultGroupHost(dsHostB)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), hostB)
	schedule(t, r, ds)

	if err := r.Delete(context.Background(), hostB); err != nil {
		t.Fatalf("delete host: %v", err)
	}
	schedule(t, r, ds)

	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 2})
}

func TestDaemonSetSchedule_HostNoLongerMatchingLosesInstances(t *testing.T) {
	ds := testDaemonSet(1)
	hostB := defaultGroupHost(dsHostB)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), hostB)
	schedule(t, r, ds)

	hostB.Labels = map[string]string{testHostGroupLabel: dsOtherGroup}
	if err := r.Update(context.Background(), hostB); err != nil {
		t.Fatalf("relabel host: %v", err)
	}
	schedule(t, r, ds)

	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1})
}

// An unready host gets nothing new, and keeps what it runs: the host
// controller deletes it, and with it those instances, if it stays down.
func TestDaemonSetSchedule_UnreadyHost(t *testing.T) {
	ds := testDaemonSet(1)
	hostB := defaultGroupHost(dsHostB)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), hostB,
		daemonSetHostObj(dsHostC, false, map[string]string{testHostGroupLabel: testHostGroup}))
	schedule(t, r, ds)
	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1, dsHostB: 1})

	hostB.Status.SetConditions(condition.UnknownCondition(condition.TypeReady, "Reconcile", "heartbeat missed"))
	if err := r.Update(context.Background(), hostB); err != nil {
		t.Fatalf("update host status: %v", err)
	}
	schedule(t, r, ds)

	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1, dsHostB: 1})
	if ds.Status.DesiredHosts != 1 {
		t.Fatalf("expected DesiredHosts=1 with one ready host, got %d", ds.Status.DesiredHosts)
	}
}

func TestDaemonSetSchedule_ScaleDownPerHost(t *testing.T) {
	ds := testDaemonSet(3)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), defaultGroupHost(dsHostB))
	schedule(t, r, ds)

	one := int32(1)
	ds.Spec.ReplicasPerHost = &one
	schedule(t, r, ds)

	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 1, dsHostB: 1})
}

func TestDaemonSetSchedule_RollingUpdateOneHostAtATime(t *testing.T) {
	ds := testDaemonSet(1)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), defaultGroupHost(dsHostB))
	schedule(t, r, ds)
	markAllAvailable(t, r)

	ds.Spec.Template.Spec.Components[0].Image = "echo:v2"
	newHash := ds.Spec.Template.Hash()
	countNew := func(workloads []runtimev1alpha1.Workload) int {
		n := 0
		for _, w := range workloads {
			if w.Annotations[workloadDaemonSetGenerationAnnotation] == newHash {
				n++
			}
		}
		return n
	}

	// First pass: only ds-host-a starts the new template; nothing old stops yet.
	schedule(t, r, ds)
	byHost := workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 2, dsHostB: 1})
	if countNew(byHost[dsHostA]) != 1 || countNew(byHost[dsHostB]) != 0 {
		t.Fatalf("expected the new template on ds-host-a only, got %v", byHost)
	}

	// Still not available: ds-host-b keeps waiting, ds-host-a keeps its old instance.
	schedule(t, r, ds)
	assertPerHost(t, workloadsByHost(t, r), map[string]int{dsHostA: 2, dsHostB: 1})

	// The new instance is up: ds-host-a retires its old one, ds-host-b starts.
	markAllAvailable(t, r)
	schedule(t, r, ds)
	byHost = workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 1, dsHostB: 2})
	if countNew(byHost[dsHostA]) != 1 || countNew(byHost[dsHostB]) != 1 {
		t.Fatalf("expected ds-host-a updated and ds-host-b updating, got %v", byHost)
	}
	// The pass that retired ds-host-a's old instance already reports it
	// done, so only ds-host-b is listed as needing attention.
	if len(ds.Status.Hosts) != 1 || ds.Status.Hosts[0].HostID != dsHostB {
		t.Fatalf("expected only ds-host-b in status.hosts, got %+v", ds.Status.Hosts)
	}

	markAllAvailable(t, r)
	schedule(t, r, ds)
	schedule(t, r, ds)
	byHost = workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 1, dsHostB: 1})
	if ds.Status.UpdatedHosts != 2 || ds.Status.ReadyHosts != 2 {
		t.Fatalf("expected both hosts updated and ready, got %+v", ds.Status)
	}
	if len(ds.Status.Hosts) != 0 {
		t.Fatalf("expected no hosts needing attention, got %+v", ds.Status.Hosts)
	}
	ds.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDaemonSetConditionSchedule))
	if err := r.reconcileReady(context.Background(), ds); err != nil {
		t.Fatalf("expected Ready after rollout, got %v", err)
	}
}

func TestDaemonSetSchedule_Recreate(t *testing.T) {
	ds := testDaemonSet(1)
	ds.Spec.DeployPolicy = runtimev1alpha1.WorkloadDeployPolicyRecreate
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), defaultGroupHost(dsHostB))
	schedule(t, r, ds)
	markAllAvailable(t, r)

	ds.Spec.Template.Spec.Components[0].Image = "echo:v2"
	schedule(t, r, ds)

	byHost := workloadsByHost(t, r)
	assertPerHost(t, byHost, map[string]int{dsHostA: 1, dsHostB: 1})
	newHash := ds.Spec.Template.Hash()
	for hostID, workloads := range byHost {
		if workloads[0].Annotations[workloadDaemonSetGenerationAnnotation] != newHash {
			t.Fatalf("host %s still runs the old template", hostID)
		}
	}
}

func TestDaemonSetReady_WaitsForEveryHost(t *testing.T) {
	ds := testDaemonSet(2)
	r := newDaemonSetReconciler(t, ds, defaultGroupHost(dsHostA), defaultGroupHost(dsHostB))
	schedule(t, r, ds)
	ds.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDaemonSetConditionSchedule))

	if err := r.reconcileReady(context.Background(), ds); !condition.IsStatusUnknown(err) {
		t.Fatalf("expected Ready to wait for workloads, got %v", err)
	}

	markAllAvailable(t, r)
	schedule(t, r, ds)
	if err := r.reconcileReady(context.Background(), ds); err != nil {
		t.Fatalf("expected Ready, got %v", err)
	}
	if ds.Status.Replicas.Ready != 4 {
		t.Fatalf("expected Replicas.Ready=4, got %d", ds.Status.Replicas.Ready)
	}
}
