package runtime

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/client-go/tools/events"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

const (
	testNamespace      = "wasmcloud-system"
	testDeploymentName = "messaging-echo"
	testDeploymentUID  = "wd-uid"
	testReplicaSetName = "messaging-echo-current"
	testPrevSetName    = "messaging-echo-prev"
)

func newScaleTestScheme(t *testing.T) *runtime.Scheme {
	t.Helper()
	s := runtime.NewScheme()
	if err := corev1.AddToScheme(s); err != nil {
		t.Fatalf("add corev1: %v", err)
	}
	if err := runtimev1alpha1.AddToScheme(s); err != nil {
		t.Fatalf("add runtime v1alpha1: %v", err)
	}
	return s
}

// readyDeployment returns a WD already past Sync+Deploy so reconcileScale
// will run all the way through to the IsAvailable()..
func readyDeployment(prevSetName string) *runtimev1alpha1.WorkloadDeployment {
	replicas := int32(1)
	wd := &runtimev1alpha1.WorkloadDeployment{
		TypeMeta: metav1.TypeMeta{
			APIVersion: runtimev1alpha1.GroupVersion.String(),
			Kind:       "WorkloadDeployment",
		},
		ObjectMeta: metav1.ObjectMeta{
			Namespace: testNamespace,
			Name:      testDeploymentName,
			UID:       testDeploymentUID,
		},
		Spec: runtimev1alpha1.WorkloadDeploymentSpec{
			WorkloadReplicaSetSpec: runtimev1alpha1.WorkloadReplicaSetSpec{
				Replicas: &replicas,
			},
			DeployPolicy: runtimev1alpha1.WorkloadDeployPolicyRollingUpdate,
		},
		Status: runtimev1alpha1.WorkloadDeploymentStatus{
			CurrentReplicaSet: &runtimev1alpha1.WorkloadReplicaSetReference{Name: testReplicaSetName},
		},
	}
	if prevSetName != "" {
		wd.Status.PreviousReplicaSet = &runtimev1alpha1.WorkloadReplicaSetReference{Name: prevSetName}
	}
	wd.Status.SetConditions(
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionSync),
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionDeploy),
	)
	return wd
}

// All RS fixtures use replicas=1; the gate logic under test doesn't care
// about the count. If a future test needs N>1, add a parallel helper.
const testReplicas = int32(1)

// baseReplicaSet builds the shared scaffolding (TypeMeta, owner ref, Spec)
// that every variant shares; the available/unavailable/uninitialized
// helpers below layer the relevant Status onto it.
func baseReplicaSet(name string) *runtimev1alpha1.WorkloadReplicaSet {
	r := testReplicas
	return &runtimev1alpha1.WorkloadReplicaSet{
		TypeMeta: metav1.TypeMeta{
			APIVersion: runtimev1alpha1.GroupVersion.String(),
			Kind:       "WorkloadReplicaSet",
		},
		ObjectMeta: metav1.ObjectMeta{
			Namespace: testNamespace,
			Name:      name,
			OwnerReferences: []metav1.OwnerReference{{
				APIVersion: runtimev1alpha1.GroupVersion.String(),
				Kind:       "WorkloadDeployment",
				Name:       testDeploymentName,
				Controller: ptrTrue(),
				UID:        testDeploymentUID,
			}},
		},
		Spec: runtimev1alpha1.WorkloadReplicaSetSpec{
			Replicas: &r,
		},
	}
}

// availableReplicaSet returns an RS whose Ready condition is True and whose
// Status.Replicas reports all replicas ready.
func availableReplicaSet(name string) *runtimev1alpha1.WorkloadReplicaSet {
	rs := baseReplicaSet(name)
	rs.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	rs.Status.Replicas = &runtimev1alpha1.ReplicaSetStatus{
		Expected: testReplicas,
		Current:  testReplicas,
		Ready:    testReplicas,
	}
	return rs
}

// unavailableReplicaSet returns an RS that has been reconciled at least once
// but whose workloads are not yet running (Status.Replicas reports
// Unavailable, Ready condition is absent).
func unavailableReplicaSet() *runtimev1alpha1.WorkloadReplicaSet {
	rs := baseReplicaSet(testReplicaSetName)
	rs.Status.Replicas = &runtimev1alpha1.ReplicaSetStatus{
		Expected:    testReplicas,
		Current:     testReplicas,
		Ready:       0,
		Unavailable: testReplicas,
	}
	return rs
}

// uninitializedReplicaSet returns an RS that has been created but never
// reconciled — Status.Replicas is nil and no conditions are set. This is
// the actual state observed in production immediately after the Deploy
// step creates the RS; reconcileScale must treat it as not-yet-available.
func uninitializedReplicaSet(name string) *runtimev1alpha1.WorkloadReplicaSet {
	return baseReplicaSet(name)
}

func ptrTrue() *bool { b := true; return &b }

func newScaleReconciler(t *testing.T, objs ...client.Object) *WorkloadDeploymentReconciler {
	t.Helper()
	return newScaleReconcilerWith(t, interceptor.Funcs{}, objs...)
}

// newScaleReconcilerWith is newScaleReconciler with funcs intercepting its
// client's calls.
func newScaleReconcilerWith(t *testing.T, funcs interceptor.Funcs, objs ...client.Object) *WorkloadDeploymentReconciler {
	t.Helper()
	s := newScaleTestScheme(t)
	c := fake.NewClientBuilder().
		WithScheme(s).
		WithObjects(objs...).
		WithIndex(&runtimev1alpha1.WorkloadReplicaSet{}, workloadDeploymentOwnerIndex, replicaSetOwnerIndex(t, s)).
		WithInterceptorFuncs(funcs).
		Build()

	return &WorkloadDeploymentReconciler{Client: c, Scheme: s}
}

// replicaSetOwnerIndex mirrors SetupWithManager's index; reconcileScale's
// List() call uses it to find sibling ReplicaSets to clean up.
func replicaSetOwnerIndex(t *testing.T, s *runtime.Scheme) client.IndexerFunc {
	t.Helper()
	deploymentGvk, err := gvkForType(&runtimev1alpha1.WorkloadDeployment{}, s)
	if err != nil {
		t.Fatalf("gvk: %v", err)
	}
	return func(obj client.Object) []string {
		if ownerUID, ok := controllerUID(obj, deploymentGvk); ok {
			return []string{ownerUID}
		}
		return nil
	}
}

// Deleting and re-applying a Deployment reuses its name. The old ReplicaSets
// are the garbage collector's to remove, and their replicas aren't this one's.
func TestReconcileScale_PredecessorReplicaSetIsNotCounted(t *testing.T) {
	wd := readyDeployment("")
	old := availableReplicaSet("predecessor-rs")
	old.OwnerReferences[0].UID = "deleted-wd-uid"
	r := newScaleReconciler(t, wd, availableReplicaSet(testReplicaSetName), old)

	if err := r.reconcileScale(context.Background(), wd); err != nil {
		t.Fatalf("reconcileScale: %v", err)
	}
	if wd.Status.Replicas.Current != testReplicas {
		t.Fatalf("expected only this Deployment's replicas counted, got %d", wd.Status.Replicas.Current)
	}
	if err := r.Get(context.Background(), client.ObjectKeyFromObject(old), &runtimev1alpha1.WorkloadReplicaSet{}); err != nil {
		t.Fatalf("expected the old ReplicaSet left for the garbage collector: %v", err)
	}
}

// A Deployment being deleted starts and removes nothing: its ReplicaSets are the
// garbage collector's, and --cascade=orphan means to keep them. Its status still
// follows what is left, and it stops being Ready as the delete starts.
func TestDeployment_DeleteChangesNothing(t *testing.T) {
	wd := readyDeployment("")
	now := metav1.Now()
	wd.DeletionTimestamp = &now
	wd.Finalizers = []string{metav1.FinalizerDeleteDependents}
	// Sync is not True once the current ReplicaSet is gone, which is what makes
	// reconcileDeploy want a new one.
	wd.Status.SetConditions(condition.UnknownCondition(runtimev1alpha1.WorkloadDeploymentConditionSync, "Reconcile", "current ReplicaSet not found"))
	wd.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact))
	other := availableReplicaSet("older-rs")
	r := newScaleReconciler(t, wd, other)
	ctx := context.Background()

	if err := r.reconcileDeploy(ctx, wd); !errors.Is(err, condition.ErrNoop()) {
		t.Fatalf("reconcileDeploy: expected a no-op, got %v", err)
	}
	if err := r.reconcileScale(ctx, wd); !errors.Is(err, condition.ErrNoop()) {
		t.Fatalf("reconcileScale: expected a no-op, got %v", err)
	}

	replicaSets := &runtimev1alpha1.WorkloadReplicaSetList{}
	if err := r.List(ctx, replicaSets); err != nil {
		t.Fatalf("list: %v", err)
	}
	if len(replicaSets.Items) != 1 || replicaSets.Items[0].Name != other.Name {
		t.Fatalf("expected the ReplicaSets unchanged, got %d", len(replicaSets.Items))
	}
	if wd.Status.Replicas == nil || wd.Status.Replicas.Current != testReplicas {
		t.Fatalf("expected the status to follow what is left, got %+v", wd.Status.Replicas)
	}

	// Everything else may still read as fine at the start of a delete.
	wd.Status.SetConditions(
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionSync),
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionDeploy),
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionScale),
	)
	if err := r.reconcileReady(ctx, wd); !condition.IsStatusUnknown(err) {
		t.Fatalf("reconcileReady: expected Unknown, got %v", err)
	}
}

// Regression coverage for reconcileScale used to return nil on a fresh
// deploy regardless of whether the active ReplicaSet had any running
// workloads, which propagated up to Ready=True before the workload had
// been placed on a host. The fix gates Scale on the current RS being
// available; these tests pin that contract.
func TestReconcileScale_FreshDeploy_RSNotAvailable_ReturnsUnknown(t *testing.T) {
	// The bug: a fresh deploy used to return nil here regardless of
	// replica health, so Scale=True propagated to Ready=True even though
	// the underlying Workload was still unplaced. Lock in that an RS
	// with Unavailable=1 keeps reconcileScale in the Unknown path.
	wd := readyDeployment("" /* no previous RS */)
	rs := unavailableReplicaSet()
	r := newScaleReconciler(t, wd, rs)

	err := r.reconcileScale(context.Background(), wd)
	if err == nil {
		t.Fatalf("expected error from reconcileScale, got nil (Scale would be set True)")
	}
	if !condition.IsStatusUnknown(err) {
		t.Fatalf("expected ErrStatusUnknown wrapping, got %v", err)
	}
	// Status.Replicas should still be populated even on the unavailable path,
	// so the WD reflects what the operator observed.
	if wd.Status.Replicas == nil {
		t.Fatalf("expected Status.Replicas to be set")
	}
	if got := wd.Status.Replicas.Unavailable; got != 1 {
		t.Fatalf("expected Unavailable=1 in status, got %d", got)
	}
	// /scale selector must be set even while the RS is unavailable, so HPA
	// never sees a missing selector during a deploy.
	wantSelector := workloadDeploymentNameLabel + "=" + testDeploymentName
	if wd.Status.Selector != wantSelector {
		t.Fatalf("expected Status.Selector=%q on unavailable path, got %q", wantSelector, wd.Status.Selector)
	}
}

// In production an RS exists for several reconcile cycles before
// WorkloadReplicaSet.Status.Replicas is populated — the controller has to
// observe the children, summarize them, and patch status. Until that
// happens IsAvailable() is false (Ready condition absent), and reconcileScale
// must not let Scale=True through. Without this case, a refactor that
// special-cased "Status.Replicas != nil" to skip the gate would pass the
// other tests but ship a regression for newly-created RSes.
func TestReconcileScale_FreshDeploy_RSStatusUninitialized_ReturnsUnknown(t *testing.T) {
	wd := readyDeployment("")
	rs := uninitializedReplicaSet(testReplicaSetName)
	r := newScaleReconciler(t, wd, rs)

	err := r.reconcileScale(context.Background(), wd)
	if err == nil {
		t.Fatalf("expected error from reconcileScale, got nil")
	}
	if !condition.IsStatusUnknown(err) {
		t.Fatalf("expected ErrStatusUnknown wrapping, got %v", err)
	}
}

func TestReconcileScale_FreshDeploy_RSAvailable_ReturnsNil(t *testing.T) {
	// Once the RS is Available the gate must let through, otherwise
	// no deploy ever reaches Ready=True.
	wd := readyDeployment("")
	rs := availableReplicaSet(testReplicaSetName)
	r := newScaleReconciler(t, wd, rs)

	if err := r.reconcileScale(context.Background(), wd); err != nil {
		t.Fatalf("expected nil error from reconcileScale, got %v", err)
	}
	if wd.Status.Replicas == nil || wd.Status.Replicas.Ready != 1 {
		t.Fatalf("expected Status.Replicas.Ready=1, got %+v", wd.Status.Replicas)
	}
	// The /scale subresource fields must be populated for HPA/KEDA: a flat
	// current-replica count and a non-empty, correctly-formatted selector.
	if wd.Status.CurrentReplicas != testReplicas {
		t.Fatalf("expected Status.CurrentReplicas=%d, got %d", testReplicas, wd.Status.CurrentReplicas)
	}
	wantSelector := workloadDeploymentNameLabel + "=" + testDeploymentName
	if wd.Status.Selector != wantSelector {
		t.Fatalf("expected Status.Selector=%q, got %q", wantSelector, wd.Status.Selector)
	}
}

func TestReconcileScale_RollingUpdate_CurrentNotAvailable_ReturnsUnknown(t *testing.T) {
	// Same gate, but with a previous RS still around. Asserts the prev RS
	// is NOT deleted while current is unavailable, otherwise a rolling
	// update would tear down the old workload before the new one is
	// running, causing the downtime that RollingUpdate is supposed to
	// prevent.
	wd := readyDeployment(testPrevSetName)
	current := unavailableReplicaSet()
	prev := availableReplicaSet(testPrevSetName)
	r := newScaleReconciler(t, wd, current, prev)

	err := r.reconcileScale(context.Background(), wd)
	if err == nil {
		t.Fatalf("expected error from reconcileScale, got nil")
	}
	if !condition.IsStatusUnknown(err) {
		t.Fatalf("expected ErrStatusUnknown, got %v", err)
	}

	got := &runtimev1alpha1.WorkloadReplicaSet{}
	if err := r.Get(context.Background(),
		client.ObjectKey{Namespace: testNamespace, Name: testPrevSetName}, got); err != nil {
		t.Fatalf("previous ReplicaSet was unexpectedly deleted: %v", err)
	}
}

// Happy path completion of a rolling update: current is available, the
// previous RS must be deleted and the function must short-circuit via
// ErrSkipReconciliation so the conditioned reconciler sets Scale=True
// without falling through to the post-loop nil-return. Pins the cleanup
// behaviour so a refactor can't accidentally leave a stale RS behind.
func TestReconcileScale_RollingUpdate_CurrentAvailable_DeletesPrev(t *testing.T) {
	wd := readyDeployment(testPrevSetName)
	current := availableReplicaSet(testReplicaSetName)
	prev := availableReplicaSet(testPrevSetName)
	r := newScaleReconciler(t, wd, current, prev)

	err := r.reconcileScale(context.Background(), wd)
	if err == nil {
		t.Fatalf("expected ErrSkipReconciliation from reconcileScale, got nil")
	}
	if !errors.Is(err, condition.ErrSkipReconciliation()) {
		t.Fatalf("expected ErrSkipReconciliation, got %v", err)
	}

	if wd.Status.PreviousReplicaSet != nil {
		t.Fatalf("expected PreviousReplicaSet to be cleared, got %+v", wd.Status.PreviousReplicaSet)
	}
	got := &runtimev1alpha1.WorkloadReplicaSet{}
	getErr := r.Get(context.Background(),
		client.ObjectKey{Namespace: testNamespace, Name: testPrevSetName}, got)
	if !apierrors.IsNotFound(getErr) {
		t.Fatalf("expected previous ReplicaSet to be deleted (NotFound), got err=%v obj=%+v", getErr, got)
	}
}

// A current ReplicaSet that cannot scale up never becomes available, so its
// reason lands on the deployment's Scale and Ready conditions.
func TestDeploymentConditionsCarryReplicaSetFailure(t *testing.T) {
	wd := readyDeployment("")
	rs := unavailableReplicaSet()
	rs.Status.SetConditions(condition.ErrorCondition(runtimev1alpha1.WorkloadReplicaSetConditionScaleUp,
		"Reconcile", errors.New("creating Workload: denied by policy require-team-label")))
	r := newScaleReconciler(t, wd, rs)

	err := r.reconcileScale(context.Background(), wd)
	if err == nil || condition.IsStatusUnknown(err) || !strings.Contains(err.Error(), "require-team-label") {
		t.Fatalf("scale = %v, want a failure carrying the ReplicaSet's ScaleUp message", err)
	}

	wd.Status.SetConditions(
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact),
		condition.ErrorCondition(runtimev1alpha1.WorkloadDeploymentConditionScale, "Reconcile", err),
	)
	// Ready stays Unknown, since a failing Sync is a normal rollout step, but
	// says which condition is holding it and why.
	ready := r.reconcileReady(context.Background(), wd)
	if !condition.IsStatusUnknown(ready) || !strings.Contains(ready.Error(), "require-team-label") {
		t.Fatalf("ready = %v, want Unknown carrying the Scale message", ready)
	}
}

// A refused WorkloadReplicaSet create is recorded on the deployment.
func TestDeployRecordsRefusedReplicaSetCreate(t *testing.T) {
	wd := readyDeployment("")
	wd.Status.CurrentReplicaSet = nil
	wd.Status.SetConditions(
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact),
		condition.UnknownCondition(runtimev1alpha1.WorkloadDeploymentConditionSync, "Reconcile", "no Active Replicas"),
	)
	s := newScaleTestScheme(t)
	recorder := events.NewFakeRecorder(4)
	r := &WorkloadDeploymentReconciler{
		Client:   fake.NewClientBuilder().WithScheme(s).WithObjects(wd).WithInterceptorFuncs(refuseCreates).Build(),
		Scheme:   s,
		Recorder: recorder,
	}

	if err := r.reconcileDeploy(context.Background(), wd); err == nil || !strings.Contains(err.Error(), "require-team-label") {
		t.Fatalf("deploy = %v, want the refusal", err)
	}
	got := drainEvents(recorder)
	if len(got) != 1 || !strings.HasPrefix(got[0], "Warning FailedCreate") || !strings.Contains(got[0], "require-team-label") {
		t.Fatalf("events = %q, want one FailedCreate carrying the refusal", got)
	}
}

// A ReplicaSet's conditions count only when computed for its current spec: a
// failure left by an older one, such as a replica count that a quota refused
// before it was lowered, is not reported, nor is an older Ready trusted. Until
// the ReplicaSet catches up, Scale keeps what it said, so it does not flicker.
func TestDeploymentReadsOnlyCurrentReplicaSetConditions(t *testing.T) {
	at := func(c condition.Condition, generation int64) condition.Condition {
		c.ObservedGeneration = generation
		return c
	}
	scaleUp := func(generation int64) condition.Condition {
		return at(condition.ReadyCondition(runtimev1alpha1.WorkloadReplicaSetConditionScaleUp), generation)
	}
	scaleDown := func(generation int64) condition.Condition {
		return at(condition.ReadyCondition(runtimev1alpha1.WorkloadReplicaSetConditionScaleDown), generation)
	}
	ready := func(generation int64) condition.Condition {
		return at(condition.ReadyCondition(condition.TypeReady), generation)
	}
	for _, tc := range []struct {
		name       string
		conditions []condition.Condition
		wantNoop   bool
		wantFailed string
	}{
		{
			name: "stale ScaleUp failure",
			conditions: []condition.Condition{at(condition.ErrorCondition(runtimev1alpha1.WorkloadReplicaSetConditionScaleUp,
				"Reconcile", errors.New("creating Workload: exceeded quota")), 1), scaleDown(1), ready(1)},
			wantNoop: true,
		},
		{
			name:       "stale Ready",
			conditions: []condition.Condition{scaleUp(1), scaleDown(1), ready(1)},
			wantNoop:   true,
		},
		{
			// A failing ScaleUp ends each ReplicaSet pass, so the conditions
			// after it can stay a generation behind for as long as it fails.
			name: "current ScaleUp failure, stale Ready",
			conditions: []condition.Condition{at(condition.ErrorCondition(runtimev1alpha1.WorkloadReplicaSetConditionScaleUp,
				"Reconcile", errors.New("creating Workload: exceeded quota")), 2), scaleDown(1), ready(1)},
			wantFailed: "exceeded quota",
		},
		{
			name: "current ScaleDown failure",
			conditions: []condition.Condition{scaleUp(2), at(condition.ErrorCondition(runtimev1alpha1.WorkloadReplicaSetConditionScaleDown,
				"Reconcile", errors.New("deleting Workload: denied by policy")), 2), at(condition.UnknownCondition(condition.TypeReady, "Reconcile", "scaling"), 2)},
			wantFailed: "denied by policy",
		},
	} {
		wd := readyDeployment("")
		rs := baseReplicaSet(testReplicaSetName)
		rs.Generation = 2
		rs.Status.SetConditions(tc.conditions...)
		r := newScaleReconciler(t, wd, rs)

		err := r.reconcileScale(context.Background(), wd)
		switch {
		case tc.wantNoop:
			if !errors.Is(err, condition.ErrNoop()) {
				t.Errorf("%s: scale = %v, want it left as it was", tc.name, err)
			}
		default:
			if err == nil || condition.IsStatusUnknown(err) || !strings.Contains(err.Error(), tc.wantFailed) {
				t.Errorf("%s: scale = %v, want a failure carrying %q", tc.name, err, tc.wantFailed)
			}
		}
	}
}

// The current ReplicaSet is written only when the replica count differs, so a
// refusing policy is not asked again, and recorded again, every reconcile.
func TestScaleUpdatesReplicaSetOnlyOnChange(t *testing.T) {
	for _, tc := range []struct {
		name       string
		replicas   int32
		wantUpdate bool
	}{
		{name: "unchanged", replicas: testReplicas},
		{name: "changed", replicas: testReplicas + 1, wantUpdate: true},
	} {
		wd := readyDeployment("")
		wd.Spec.Replicas = &tc.replicas
		updates := 0
		r := newScaleReconcilerWith(t, interceptor.Funcs{
			Update: func(ctx context.Context, c client.WithWatch, obj client.Object, opts ...client.UpdateOption) error {
				updates++
				return c.Update(ctx, obj, opts...)
			},
		}, wd, availableReplicaSet(testReplicaSetName))

		_ = r.reconcileScale(context.Background(), wd)
		if got := updates > 0; got != tc.wantUpdate {
			t.Errorf("%s: updated = %v, want %v", tc.name, got, tc.wantUpdate)
		}
	}
}

func TestSyncConfirmsCacheMissWithAPIReader(t *testing.T) {
	scheme := newScaleTestScheme(t)
	for _, present := range []bool{false, true} {
		t.Run(fmt.Sprintf("exists=%v", present), func(t *testing.T) {
			wd := readyDeployment("")
			wd.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact))
			cached := fake.NewClientBuilder().WithScheme(scheme).Build()
			builder := fake.NewClientBuilder().WithScheme(scheme)
			if present {
				builder = builder.WithObjects(baseReplicaSet(testReplicaSetName))
			}
			r := &WorkloadDeploymentReconciler{Client: cached, APIReader: builder.Build(), Scheme: scheme}
			err := r.reconcileSync(t.Context(), wd)
			if present && err != nil {
				t.Fatalf("existing ReplicaSet lost to cache lag: %v", err)
			}
			if !present && (err == nil || !condition.IsStatusUnknown(err)) {
				t.Fatalf("missing ReplicaSet should still trigger recovery, got %v", err)
			}
		})
	}
}

func TestDeploymentCreateIsIdempotentAcrossStatusWriteRetry(t *testing.T) {
	original := readyDeployment("")
	original.Status.CurrentReplicaSet = nil
	original.Status.SetConditions(
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact),
		condition.UnknownCondition(runtimev1alpha1.WorkloadDeploymentConditionSync, "Pending", "not deployed"),
	)
	r := newScaleReconciler(t)
	for range 3 {
		stale := original.DeepCopy()
		if err := r.reconcileDeploy(t.Context(), stale); !errors.Is(err, condition.ErrSkipReconciliation()) {
			t.Fatalf("retry rollout = %v", err)
		}
	}
	sets := &runtimev1alpha1.WorkloadReplicaSetList{}
	if err := r.List(t.Context(), sets); err != nil {
		t.Fatal(err)
	}
	if len(sets.Items) != 1 {
		t.Fatalf("created %d ReplicaSets for one rollout, want one", len(sets.Items))
	}
	set := &sets.Items[0]
	set.OwnerReferences = nil
	if err := r.Update(t.Context(), set); err != nil {
		t.Fatal(err)
	}
	if err := r.reconcileDeploy(t.Context(), original.DeepCopy()); err == nil ||
		!strings.Contains(err.Error(), "not controlled by this deployment") {
		t.Fatalf("unowned ReplicaSet adopted, got %v", err)
	}
}

func TestDeploymentRecreatesCurrentReplicaSetWithoutRetiringIt(t *testing.T) {
	wd := readyDeployment("")
	wd.Status.SetConditions(
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact),
		condition.UnknownCondition(runtimev1alpha1.WorkloadDeploymentConditionSync, "Pending", "not deployed"),
	)
	r := newScaleReconciler(t)
	if err := r.reconcileDeploy(t.Context(), wd); !errors.Is(err, condition.ErrSkipReconciliation()) {
		t.Fatalf("initial rollout = %v", err)
	}
	wd.Status.PreviousReplicaSet = nil
	name := wd.Status.CurrentReplicaSet.Name
	key := client.ObjectKey{Namespace: wd.Namespace, Name: name}
	set := &runtimev1alpha1.WorkloadReplicaSet{}
	if err := r.Get(t.Context(), key, set); err != nil {
		t.Fatal(err)
	}
	if err := r.Delete(t.Context(), set); err != nil {
		t.Fatal(err)
	}
	if err := r.reconcileDeploy(t.Context(), wd); !errors.Is(err, condition.ErrSkipReconciliation()) {
		t.Fatalf("recreate current set = %v", err)
	}
	if wd.Status.CurrentReplicaSet.Name != name || wd.Status.PreviousReplicaSet != nil {
		t.Fatalf("recreated set should only be current: %+v", wd.Status)
	}
}

func TestDeploymentRetirementPreservesCurrentAndUnownedSets(t *testing.T) {
	for _, previousName := range []string{testReplicaSetName, testPrevSetName} {
		t.Run(previousName, func(t *testing.T) {
			wd := readyDeployment(previousName)
			current := availableReplicaSet(testReplicaSetName)
			unowned := availableReplicaSet(testPrevSetName)
			unowned.OwnerReferences = nil
			r := newScaleReconciler(t, wd, current, unowned)
			if err := r.reconcileScale(t.Context(), wd); !errors.Is(err, condition.ErrSkipReconciliation()) {
				t.Fatalf("scale = %v", err)
			}
			if wd.Status.PreviousReplicaSet != nil {
				t.Fatal("obsolete status reference was kept")
			}
			for _, set := range []*runtimev1alpha1.WorkloadReplicaSet{current, unowned} {
				if err := r.Get(t.Context(), client.ObjectKeyFromObject(set), &runtimev1alpha1.WorkloadReplicaSet{}); err != nil {
					t.Fatalf("protected set %s: %v", set.Name, err)
				}
			}
		})
	}
}

func TestStaleDeploymentCannotRetireNewCurrentReplicaSet(t *testing.T) {
	old := readyDeployment("")
	old.ResourceVersion = "10"
	fresh := old.DeepCopy()
	fresh.ResourceVersion = "11"
	fresh.Status.CurrentReplicaSet.Name = testPrevSetName
	current := availableReplicaSet(testReplicaSetName)
	newSet := availableReplicaSet(testPrevSetName)
	r := newScaleReconciler(t, fresh, current, newSet)
	r.APIReader = r.Client
	if err := r.reconcileScale(t.Context(), old); !errors.Is(err, condition.ErrNoop()) {
		t.Fatalf("stale scale = %v, want a retry", err)
	}
	if err := r.Get(t.Context(), client.ObjectKeyFromObject(newSet), &runtimev1alpha1.WorkloadReplicaSet{}); err != nil {
		t.Fatalf("current set was retired: %v", err)
	}
}

// A deployment records the set it made by UID and template digest, on the
// first create and on a retry that finds the set already made.
func TestDeploymentRecordsItsSetByUIDAndDigest(t *testing.T) {
	original := readyDeployment("")
	original.Status.CurrentReplicaSet = nil
	original.Status.SetConditions(
		condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact),
		condition.UnknownCondition(runtimev1alpha1.WorkloadDeploymentConditionSync, "Pending", "not deployed"),
	)
	r := newScaleReconciler(t)
	r.Client = interceptor.NewClient(r.Client.(client.WithWatch), interceptor.Funcs{
		Create: func(ctx context.Context, c client.WithWatch, obj client.Object, opts ...client.CreateOption) error {
			obj.SetUID("made-set-uid")
			return c.Create(ctx, obj, opts...)
		},
	})
	for range 2 {
		wd := original.DeepCopy()
		if err := r.reconcileDeploy(t.Context(), wd); !errors.Is(err, condition.ErrSkipReconciliation()) {
			t.Fatalf("rollout = %v", err)
		}
		sets := &runtimev1alpha1.WorkloadReplicaSetList{}
		if err := r.List(t.Context(), sets); err != nil || len(sets.Items) != 1 {
			t.Fatalf("sets = %d, %v", len(sets.Items), err)
		}
		set := &sets.Items[0]
		got := wd.Status.CurrentReplicaSet
		if got.Name != set.Name || got.UID != "made-set-uid" || got.TemplateDigest != set.Spec.Template.Digest() {
			t.Fatalf("recorded %+v for set %s", got, set.Name)
		}
	}
}

func TestDeployPreservesRecordedReplicaSetIdentity(t *testing.T) {
	for _, previous := range []bool{false, true} {
		for _, changed := range []string{"UID", "template digest"} {
			t.Run(fmt.Sprintf("previous=%t/%s", previous, changed), func(t *testing.T) {
				wd := readyDeployment("")
				wd.Status.SetConditions(
					condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact),
					condition.UnknownCondition(runtimev1alpha1.WorkloadDeploymentConditionSync, "Pending", "deploying"),
				)
				set := baseReplicaSet(deploymentReplicaSetName(wd, wd.Spec.Template.Digest()))
				set.UID = "existing-set-uid"
				ref := recorded(set)
				if changed == "UID" {
					ref.UID = "recorded-set-uid"
				} else {
					ref.TemplateDigest = "recorded-digest"
				}
				if previous {
					wd.Status.PreviousReplicaSet = ref
				} else {
					wd.Status.CurrentReplicaSet = ref
				}
				before := wd.DeepCopy()
				r := newScaleReconciler(t, set)
				err := r.reconcileDeploy(t.Context(), wd)
				if err == nil || !strings.Contains(err.Error(), "differs from the set this deployment recorded") {
					t.Fatalf("deploy returned %v", err)
				}
				if diff := cmp.Diff(before.Status, wd.Status); diff != "" {
					t.Fatalf("deploy rewrote the recorded set (-before +after): %s", diff)
				}
			})
		}
	}
}

// A status that names its set only is completed only from a set holding the
// deployment's own template.
func TestSyncCompletesASetRecordedByNameOnly(t *testing.T) {
	scheme := newScaleTestScheme(t)
	for _, tc := range []struct {
		name   string
		edit   func(*runtimev1alpha1.WorkloadReplicaSet)
		filled bool
	}{
		{name: "own template", filled: true},
		{name: "edited labels", edit: func(rs *runtimev1alpha1.WorkloadReplicaSet) {
			rs.Spec.Template.Labels = map[string]string{"template": "edited"}
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			wd := readyDeployment("")
			wd.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact))
			rs := baseReplicaSet(testReplicaSetName)
			rs.UID = "current-set-uid"
			if tc.edit != nil {
				tc.edit(rs)
			}
			r := &WorkloadDeploymentReconciler{Client: fake.NewClientBuilder().WithScheme(scheme).WithObjects(rs).Build(), Scheme: scheme}
			err := r.reconcileSync(t.Context(), wd)
			if tc.filled && err != nil {
				t.Fatal(err)
			}
			if !tc.filled && (err == nil || !strings.Contains(err.Error(), "template hash mismatch")) {
				t.Fatalf("sync of an edited set = %v, want a template hash mismatch", err)
			}
			got := wd.Status.CurrentReplicaSet
			if filled := got.UID == "current-set-uid" && got.TemplateDigest == rs.Spec.Template.Digest(); filled != tc.filled {
				t.Fatalf("recorded %+v, want filled %v", got, tc.filled)
			}
			if !tc.filled && (got.UID != "" || got.TemplateDigest != "") {
				t.Fatalf("an edited set was recorded: %+v", got)
			}
		})
	}
}

// A current set that is no longer the one recorded refuses every replica, so
// Sync says so instead of staying healthy.
func TestSyncReportsASetThatIsNoLongerTheOneRecorded(t *testing.T) {
	scheme := newScaleTestScheme(t)
	for _, tc := range []struct {
		name string
		edit func(*runtimev1alpha1.WorkloadReplicaSet)
		want string
	}{
		{name: "recorded"},
		{name: "made again", edit: func(rs *runtimev1alpha1.WorkloadReplicaSet) { rs.UID = "another-set-uid" },
			want: "is not the set this deployment recorded"},
		{name: "edited labels", edit: func(rs *runtimev1alpha1.WorkloadReplicaSet) {
			rs.Spec.Template.Labels = map[string]string{"edited": "by-hand"}
		}, want: "template hash mismatch"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			wd := readyDeployment("")
			wd.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact))
			rs := baseReplicaSet(testReplicaSetName)
			rs.UID = "recorded-set-uid"
			wd.Status.CurrentReplicaSet.UID = rs.UID
			wd.Status.CurrentReplicaSet.TemplateDigest = rs.Spec.Template.Digest()
			if tc.edit != nil {
				tc.edit(rs)
			}
			r := &WorkloadDeploymentReconciler{Client: fake.NewClientBuilder().WithScheme(scheme).WithObjects(rs).Build(), Scheme: scheme}
			err := r.reconcileSync(t.Context(), wd)
			if tc.edit == nil {
				if err != nil {
					t.Fatal(err)
				}
				return
			}
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("sync returned %v", err)
			}
		})
	}
}

func TestScaleRefusesUnrecordedCurrentReplicaSet(t *testing.T) {
	for _, tc := range []struct {
		name string
		edit func(*runtimev1alpha1.WorkloadReplicaSet)
	}{
		{name: "changed UID", edit: func(rs *runtimev1alpha1.WorkloadReplicaSet) { rs.UID = "replaced-uid" }},
		{name: "edited template", edit: func(rs *runtimev1alpha1.WorkloadReplicaSet) {
			rs.Spec.Template.Labels = map[string]string{"tampered": "by-hand"}
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			prev := baseReplicaSet("prev-rs")
			prev.UID = "prev-uid"
			rs := baseReplicaSet(testReplicaSetName)
			rs.UID = "recorded-uid"
			zero := int32(0)
			rs.Spec.Replicas = &zero
			rs.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))

			wd := readyDeployment(prev.Name)
			wd.Status.CurrentReplicaSet = recorded(rs)
			wd.Status.PreviousReplicaSet = recorded(prev)
			tc.edit(rs)

			r := newScaleReconciler(t, rs, prev)
			err := r.reconcileScale(t.Context(), wd)
			if !condition.IsStatusUnknown(err) || !strings.Contains(err.Error(), "differs from the set this deployment recorded") {
				t.Fatalf("scale returned %v", err)
			}
			var gotRS runtimev1alpha1.WorkloadReplicaSet
			if err := r.Get(t.Context(), client.ObjectKeyFromObject(rs), &gotRS); err != nil {
				t.Fatal(err)
			}
			if gotRS.Spec.Replicas == nil || *gotRS.Spec.Replicas != 0 {
				t.Fatalf("unrecorded current ReplicaSet was scaled to %v", gotRS.Spec.Replicas)
			}
			if err := r.Get(t.Context(), client.ObjectKeyFromObject(prev), &runtimev1alpha1.WorkloadReplicaSet{}); err != nil {
				t.Fatalf("previous ReplicaSet was deleted: %v", err)
			}
		})
	}
}
