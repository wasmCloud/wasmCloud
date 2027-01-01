package runtime

import (
	"context"
	"errors"
	"testing"
	"time"

	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/api/equality"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

// bumpGenerationOnSpecChange does what the API server does with
// metadata.generation, which the fake client leaves alone.
func bumpGenerationOnSpecChange() interceptor.Funcs {
	return interceptor.Funcs{
		Create: func(ctx context.Context, c client.WithWatch, obj client.Object, opts ...client.CreateOption) error {
			obj.SetGeneration(1)
			return c.Create(ctx, obj, opts...)
		},
		Update: func(ctx context.Context, c client.WithWatch, obj client.Object, opts ...client.UpdateOption) error {
			stored := obj.DeepCopyObject().(client.Object)
			if err := c.Get(ctx, client.ObjectKeyFromObject(obj), stored); err != nil {
				return err
			}
			was, err := runtime.DefaultUnstructuredConverter.ToUnstructured(stored)
			if err != nil {
				return err
			}
			now, err := runtime.DefaultUnstructuredConverter.ToUnstructured(obj)
			if err != nil {
				return err
			}
			generation := stored.GetGeneration()
			if !equality.Semantic.DeepEqual(was["spec"], now["spec"]) {
				generation++
			}
			obj.SetGeneration(generation)
			return c.Update(ctx, obj, opts...)
		},
	}
}

// newPipelineReconciler runs the real condition pipeline on a fake client
// that keeps status writes apart from spec writes, as the API server does.
func newPipelineReconciler(t *testing.T, objs ...client.Object) *WorkloadDeploymentReconciler {
	t.Helper()
	s := newScaleTestScheme(t)
	c := fake.NewClientBuilder().
		WithScheme(s).
		WithObjects(objs...).
		WithStatusSubresource(&runtimev1alpha1.WorkloadDeployment{}, &runtimev1alpha1.WorkloadReplicaSet{}).
		WithIndex(&runtimev1alpha1.WorkloadReplicaSet{}, workloadDeploymentOwnerIndex, replicaSetOwnerIndex(t, s)).
		WithInterceptorFuncs(bumpGenerationOnSpecChange()).
		Build()
	r := &WorkloadDeploymentReconciler{Client: c, Scheme: s}
	r.reconciler = r.newReconciler()
	return r
}

// reconcilePass runs one pass and returns the deployment as stored.
func reconcilePass(t *testing.T, r *WorkloadDeploymentReconciler, key types.NamespacedName) *runtimev1alpha1.WorkloadDeployment {
	t.Helper()
	if _, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: key}); err != nil {
		t.Fatalf("Reconcile: %v", err)
	}
	wd := &runtimev1alpha1.WorkloadDeployment{}
	if err := r.Get(t.Context(), key, wd); err != nil {
		t.Fatal(err)
	}
	return wd
}

func currentReplicaSet(t *testing.T, r *WorkloadDeploymentReconciler, wd *runtimev1alpha1.WorkloadDeployment) *runtimev1alpha1.WorkloadReplicaSet {
	t.Helper()
	if wd.Status.CurrentReplicaSet == nil {
		return nil
	}
	rs := &runtimev1alpha1.WorkloadReplicaSet{}
	key := types.NamespacedName{Namespace: wd.Namespace, Name: wd.Status.CurrentReplicaSet.Name}
	if err := r.Get(t.Context(), key, rs); err != nil {
		t.Fatal(err)
	}
	return rs
}

// markReplicaSetAvailable does what the ReplicaSet controller does once the
// set's workloads run: every condition True for the set's generation.
func markReplicaSetAvailable(t *testing.T, r *WorkloadDeploymentReconciler, wd *runtimev1alpha1.WorkloadDeployment) {
	t.Helper()
	rs := currentReplicaSet(t, r, wd)
	if rs == nil {
		return
	}
	for _, ct := range []condition.ConditionType{
		runtimev1alpha1.WorkloadReplicaSetConditionScaleUp,
		runtimev1alpha1.WorkloadReplicaSetConditionScaleDown,
		condition.TypeReady,
	} {
		c := condition.ReadyCondition(ct)
		c.ObservedGeneration = rs.Generation
		rs.Status.SetConditions(c)
	}
	rs.Status.Replicas = &runtimev1alpha1.ReplicaSetStatus{Expected: testReplicas, Current: testReplicas, Ready: testReplicas}
	if err := r.Status().Update(t.Context(), rs); err != nil {
		t.Fatal(err)
	}
}

// markReplicaSetStarted is the ReplicaSet controller's first pass on a new set:
// it records one condition per pass, ScaleUp first.
func markReplicaSetStarted(t *testing.T, r *WorkloadDeploymentReconciler, wd *runtimev1alpha1.WorkloadDeployment) {
	t.Helper()
	rs := currentReplicaSet(t, r, wd)
	if rs == nil {
		return
	}
	c := condition.ReadyCondition(runtimev1alpha1.WorkloadReplicaSetConditionScaleUp)
	c.ObservedGeneration = rs.Generation
	rs.Status.SetConditions(c)
	if err := r.Status().Update(t.Context(), rs); err != nil {
		t.Fatal(err)
	}
}

// readyGeneration is what `kubectl wait --for=condition=Ready` compares with
// metadata.generation.
func readyGeneration(wd *runtimev1alpha1.WorkloadDeployment) int64 {
	return wd.Status.GetCondition(condition.TypeReady).ObservedGeneration
}

// rolledOut runs a new deployment's first rollout to Ready.
func rolledOut(t *testing.T) (*WorkloadDeploymentReconciler, types.NamespacedName, *runtimev1alpha1.WorkloadDeployment) {
	t.Helper()
	replicas := testReplicas
	wd := &runtimev1alpha1.WorkloadDeployment{
		ObjectMeta: metav1.ObjectMeta{Namespace: testNamespace, Name: testDeploymentName, UID: testDeploymentUID, Generation: 1},
		Spec: runtimev1alpha1.WorkloadDeploymentSpec{
			WorkloadReplicaSetSpec: runtimev1alpha1.WorkloadReplicaSetSpec{Replicas: &replicas},
			DeployPolicy:           runtimev1alpha1.WorkloadDeployPolicyRollingUpdate,
		},
	}
	r := newPipelineReconciler(t, wd)
	key := client.ObjectKeyFromObject(wd)

	var got *runtimev1alpha1.WorkloadDeployment
	for range 8 {
		got = reconcilePass(t, r, key)
		markReplicaSetAvailable(t, r, got)
	}
	if !got.Status.IsAvailable() || readyGeneration(got) != 1 {
		t.Fatalf("after the first rollout: ready=%v generation=%d, want true and 1",
			got.Status.IsAvailable(), readyGeneration(got))
	}
	return r, key, got
}

// Ready carries the generation whose ReplicaSet Scale last verified, so
// `kubectl wait --for=condition=Ready` does not accept a Ready left from
// before a template edit.
func TestDeploymentReadyGenerationFollowsTheVerifiedReplicaSet(t *testing.T) {
	r, key, got := rolledOut(t)
	firstSet := got.Status.CurrentReplicaSet.Name

	got.Spec.Template.Spec.HostSelector = map[string]string{"zone": "b"}
	if err := r.Update(t.Context(), got); err != nil {
		t.Fatal(err)
	}
	// The edited template's set is not available yet, so its generation must
	// not be reported, whatever Ready still says.
	for pass := range 6 {
		got = reconcilePass(t, r, key)
		if readyGeneration(got) == got.Generation {
			t.Fatalf("pass %d: Ready reached generation %d before the edited template's set was available",
				pass, got.Generation)
		}
		if got.Status.CurrentReplicaSet.Name != firstSet {
			markReplicaSetStarted(t, r, got)
		}
	}
	if got.Status.CurrentReplicaSet.Name == firstSet {
		t.Fatal("the edit made no new ReplicaSet")
	}
	for range 6 {
		got = reconcilePass(t, r, key)
		markReplicaSetAvailable(t, r, got)
	}
	if !got.Status.IsAvailable() || readyGeneration(got) != 2 || got.Status.CurrentReplicaSet.Name == firstSet {
		t.Fatalf("after the edit rolled out: ready=%v generation=%d set=%s, want true, 2 and a new set",
			got.Status.IsAvailable(), readyGeneration(got), got.Status.CurrentReplicaSet.Name)
	}

	// A replicas-only edit, as from an autoscaler, keeps Ready True. Its
	// generation is reported once the ReplicaSet has caught up with the count.
	more := testReplicas + 1
	got.Spec.Replicas = &more
	if err := r.Update(t.Context(), got); err != nil {
		t.Fatal(err)
	}
	for pass := range 3 {
		got = reconcilePass(t, r, key)
		if !got.Status.IsAvailable() {
			t.Fatalf("pass %d: a replicas-only edit took Ready from True", pass)
		}
		if readyGeneration(got) == got.Generation {
			t.Fatalf("pass %d: Ready reached generation %d before the ReplicaSet caught up", pass, got.Generation)
		}
	}
	for range 3 {
		got = reconcilePass(t, r, key)
		markReplicaSetAvailable(t, r, got)
	}
	if got.Generation != 3 || readyGeneration(got) != 3 {
		t.Fatalf("generation=%d Ready generation=%d after the ReplicaSet caught up, want 3 and 3",
			got.Generation, readyGeneration(got))
	}
}

// A Ready written before Ready carried a generation takes the current one on
// the next pass that verifies the ReplicaSet, and that is not a transition.
func TestDeploymentReadyFromBeforeTheStampIsStampedInPlace(t *testing.T) {
	r, key, got := rolledOut(t)
	transitioned := metav1.NewTime(time.Now().Add(-time.Hour).Truncate(time.Second))
	for i := range got.Status.Conditions {
		got.Status.Conditions[i].ObservedGeneration = 0
		got.Status.Conditions[i].LastTransitionTime = transitioned
	}
	if err := r.Status().Update(t.Context(), got); err != nil {
		t.Fatal(err)
	}

	got = reconcilePass(t, r, key)
	ready := got.Status.GetCondition(condition.TypeReady)
	if ready.Status != condition.ConditionTrue || ready.ObservedGeneration != got.Generation {
		t.Fatalf("Ready = %s for generation %d, want True for %d", ready.Status, ready.ObservedGeneration, got.Generation)
	}
	if !ready.LastTransitionTime.Equal(&transitioned) {
		t.Errorf("stamping Ready moved LastTransitionTime from %v to %v", transitioned, ready.LastTransitionTime)
	}
}

// A cache that still holds the ReplicaSet from before a write shows a set
// caught up with a spec it no longer has. Scale must not stamp a new
// generation from it; it confirms the set past the cache first.
func TestDeploymentReadyGenerationIgnoresAStaleCachedReplicaSet(t *testing.T) {
	r, key, got := rolledOut(t)
	api := r.Client.(client.WithWatch)
	cached := currentReplicaSet(t, r, got).DeepCopy()

	// Scale wrote 2 replicas on the set for one edit, and the next edit set 1
	// again before the cache saw that write.
	fresh := cached.DeepCopy()
	two, one := testReplicas+1, testReplicas
	fresh.Spec.Replicas = &two
	if err := api.Update(t.Context(), fresh); err != nil {
		t.Fatal(err)
	}
	for _, n := range []*int32{&two, &one} {
		got.Spec.Replicas = n
		if err := api.Update(t.Context(), got); err != nil {
			t.Fatal(err)
		}
	}

	apiReads := 0
	r.APIReader = interceptor.NewClient(api, interceptor.Funcs{
		Get: func(ctx context.Context, c client.WithWatch, k client.ObjectKey, obj client.Object, opts ...client.GetOption) error {
			if _, ok := obj.(*runtimev1alpha1.WorkloadReplicaSet); ok {
				apiReads++
			}
			return c.Get(ctx, k, obj, opts...)
		},
	})
	staleCache := interceptor.NewClient(api, interceptor.Funcs{
		Get: func(ctx context.Context, c client.WithWatch, k client.ObjectKey, obj client.Object, opts ...client.GetOption) error {
			if rs, ok := obj.(*runtimev1alpha1.WorkloadReplicaSet); ok && k.Name == cached.Name {
				cached.DeepCopyInto(rs)
				return nil
			}
			return c.Get(ctx, k, obj, opts...)
		},
	})
	r.Client = staleCache
	got = reconcilePass(t, r, key)
	if !got.Status.IsAvailable() || readyGeneration(got) != 1 {
		t.Fatalf("from a stale cached set: ready=%v generation=%d, want true and still 1",
			got.Status.IsAvailable(), readyGeneration(got))
	}

	// Once the cache has the set, Scale brings it back to 1 replica and stamps
	// the generation when it has caught up.
	r.Client = api
	for range 4 {
		got = reconcilePass(t, r, key)
		markReplicaSetAvailable(t, r, got)
	}
	if readyGeneration(got) != got.Generation {
		t.Fatalf("Ready generation = %d after the set caught up, want %d", readyGeneration(got), got.Generation)
	}

	// A pass that keeps the stamp reads nothing past the cache.
	apiReads = 0
	reconcilePass(t, r, key)
	if apiReads != 0 {
		t.Errorf("a pass with the stamp already current read the ReplicaSet %d times past the cache", apiReads)
	}
}

// A set the API server no longer has, or has as another object under the same
// name, is Unknown; any other read error is the pass's error.
func TestStampVerifiedScaleReadErrors(t *testing.T) {
	_, _, got := rolledOut(t)
	got.Generation++
	cached := &runtimev1alpha1.WorkloadReplicaSet{ObjectMeta: metav1.ObjectMeta{
		Namespace: testNamespace, Name: testReplicaSetName, UID: "recorded", Generation: 1,
	}}
	notFound := apierrors.NewNotFound(runtimev1alpha1.GroupVersion.WithResource("workloadreplicasets").GroupResource(), cached.Name)
	boom := errors.New("boom")
	for _, tc := range []struct {
		name string
		read func(client.Object) error
		want func(error) bool
	}{
		{"set deleted", func(client.Object) error { return notFound }, condition.IsStatusUnknown},
		{"set replaced under its name", func(obj client.Object) error {
			obj.SetUID("replacement")
			obj.SetGeneration(cached.Generation)
			return nil
		}, condition.IsStatusUnknown},
		{"other read error", func(client.Object) error { return boom }, func(err error) bool { return errors.Is(err, boom) }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := &WorkloadDeploymentReconciler{APIReader: interceptor.NewClient(fake.NewClientBuilder().Build(), interceptor.Funcs{
				Get: func(_ context.Context, _ client.WithWatch, _ client.ObjectKey, obj client.Object, _ ...client.GetOption) error {
					return tc.read(obj)
				},
			})}
			if err := r.stampVerifiedScale(t.Context(), got, cached); !tc.want(err) {
				t.Fatalf("err = %v", err)
			}
		})
	}
}

// Retiring PreviousReplicaSet ends the pass before reconcileReady runs. Even
// when the previous set was already deleted (so no delete watch event fires),
// the pass must requeue promptly so Ready picks up Scale's new generation.
func TestRetiringPreviousReplicaSetRequeuesForReadyStamp(t *testing.T) {
	r, key, got := rolledOut(t)
	firstSet := got.Status.CurrentReplicaSet.Name

	got.Spec.Template.Spec.HostSelector = map[string]string{"zone": "c"}
	if err := r.Update(t.Context(), got); err != nil {
		t.Fatal(err)
	}

	// Pass 1: Sync fails on the new template.
	// Pass 2: Deploy creates the new ReplicaSet and records PreviousReplicaSet.
	reconcilePass(t, r, key)
	got = reconcilePass(t, r, key)
	if got.Status.PreviousReplicaSet == nil || got.Status.PreviousReplicaSet.Name != firstSet {
		t.Fatalf("PreviousReplicaSet = %v, want %s", got.Status.PreviousReplicaSet, firstSet)
	}

	// Pass 3: mark the new set started so Sync becomes True while Scale holds
	// its previous generation via ErrNoop.
	markReplicaSetStarted(t, r, got)
	got = reconcilePass(t, r, key)
	if !got.Status.AllTrue(runtimev1alpha1.WorkloadDeploymentConditionSync, runtimev1alpha1.WorkloadDeploymentConditionDeploy) {
		t.Fatalf("Sync and Deploy should be True before retirement")
	}

	// Remove the previous set out-of-band and bring the new set to Available.
	prev := &runtimev1alpha1.WorkloadReplicaSet{}
	if err := r.Get(t.Context(), types.NamespacedName{Namespace: got.Namespace, Name: firstSet}, prev); err != nil {
		t.Fatal(err)
	}
	if err := r.Delete(t.Context(), prev); err != nil {
		t.Fatal(err)
	}
	markReplicaSetAvailable(t, r, got)

	// Pass 4: Scale stamps generation 2, clears PreviousReplicaSet, and cuts
	// the pass short with ErrSkipReconciliation. It must still request an
	// immediate requeue so Ready advances on the next pass.
	res, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: key})
	if err != nil {
		t.Fatalf("Reconcile: %v", err)
	}
	if res.RequeueAfter != time.Second {
		t.Fatalf("RequeueAfter = %v, want %v", res.RequeueAfter, time.Second)
	}

	got = reconcilePass(t, r, key)
	if got.Status.PreviousReplicaSet != nil {
		t.Fatalf("PreviousReplicaSet = %v, want nil", got.Status.PreviousReplicaSet)
	}
	if !got.Status.IsAvailable() || readyGeneration(got) != got.Generation {
		t.Fatalf("Ready = %v for generation %d, want true for %d",
			got.Status.IsAvailable(), readyGeneration(got), got.Generation)
	}
}

// A new Artifact version rolls out under an unchanged spec, so the generation
// never moves. Ready must still leave True in the first pass that sees the new
// version, and return only once the new set is available.
func TestDeploymentReadyLeavesTrueWhenArtifactRollsOut(t *testing.T) {
	replicas := testReplicas
	artifact := &runtimev1alpha1.Artifact{
		ObjectMeta: metav1.ObjectMeta{Namespace: testNamespace, Name: "app-artifact"},
		Status:     runtimev1alpha1.ArtifactStatus{ArtifactURL: "oci://example/app:v1"},
	}
	artifact.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.ArtifactConditionPublished))
	wd := &runtimev1alpha1.WorkloadDeployment{
		ObjectMeta: metav1.ObjectMeta{Namespace: testNamespace, Name: testDeploymentName, UID: testDeploymentUID, Generation: 1},
		Spec: runtimev1alpha1.WorkloadDeploymentSpec{
			WorkloadReplicaSetSpec: runtimev1alpha1.WorkloadReplicaSetSpec{
				Replicas: &replicas,
				Template: runtimev1alpha1.WorkloadReplicaTemplate{Spec: runtimev1alpha1.WorkloadSpec{
					Components: []runtimev1alpha1.WorkloadComponent{{Name: "edge", Image: "artifact://edge"}},
				}},
			},
			DeployPolicy: runtimev1alpha1.WorkloadDeployPolicyRollingUpdate,
			Artifacts: []runtimev1alpha1.WorkloadDeploymentArtifact{{
				Name:         "edge",
				ArtifactFrom: corev1.LocalObjectReference{Name: artifact.Name},
			}},
		},
	}
	r := newPipelineReconciler(t, wd, artifact)
	key := client.ObjectKeyFromObject(wd)

	var got *runtimev1alpha1.WorkloadDeployment
	for range 8 {
		got = reconcilePass(t, r, key)
		markReplicaSetAvailable(t, r, got)
	}
	if !got.Status.IsAvailable() {
		t.Fatalf("after the first rollout: ready=%s, want True", got.Status.GetCondition(condition.TypeReady).Status)
	}
	firstSet := got.Status.CurrentReplicaSet.Name

	if err := r.Get(t.Context(), client.ObjectKeyFromObject(artifact), artifact); err != nil {
		t.Fatal(err)
	}
	artifact.Status.ArtifactURL = "oci://example/app:v2"
	if err := r.Update(t.Context(), artifact); err != nil {
		t.Fatal(err)
	}

	for pass := range 6 {
		got = reconcilePass(t, r, key)
		if ready := got.Status.GetCondition(condition.TypeReady); ready.Status == condition.ConditionTrue {
			t.Fatalf("pass %d: Ready stayed True while the new artifact version rolls out (generation %d)", pass, got.Generation)
		}
		if got.Status.CurrentReplicaSet.Name != firstSet {
			markReplicaSetStarted(t, r, got)
		}
	}
	if got.Status.CurrentReplicaSet.Name == firstSet {
		t.Fatal("the new artifact version made no new ReplicaSet")
	}

	for range 6 {
		got = reconcilePass(t, r, key)
		markReplicaSetAvailable(t, r, got)
	}
	if !got.Status.IsAvailable() {
		t.Fatalf("after the new set became available: ready=%s, want True", got.Status.GetCondition(condition.TypeReady).Status)
	}
}

// When the recorded current set is deleted, its replacement gets a new name.
// Ready must still leave True while the replacement is only partly scaled.
func TestDeploymentReadyLeavesTrueWhenCurrentReplicaSetIsReplaced(t *testing.T) {
	r, key, got := rolledOut(t)
	deleted := currentReplicaSet(t, r, got)
	// The fake client assigns no UID. The deployment records one, as the API
	// server would, so the deleted set is matched by its recorded identity.
	deleted.UID = "deleted-set-uid"
	if err := r.Update(t.Context(), deleted); err != nil {
		t.Fatal(err)
	}
	got.Status.CurrentReplicaSet.UID = deleted.UID
	if err := r.Status().Update(t.Context(), got); err != nil {
		t.Fatal(err)
	}
	if err := r.Delete(t.Context(), deleted); err != nil {
		t.Fatal(err)
	}

	for pass := range 6 {
		got = reconcilePass(t, r, key)
		if ready := got.Status.GetCondition(condition.TypeReady); ready.Status == condition.ConditionTrue {
			t.Fatalf("pass %d: Ready stayed True while the replacement ReplicaSet is starting", pass)
		}
		if got.Status.CurrentReplicaSet.Name != deleted.Name {
			markReplicaSetStarted(t, r, got)
		}
	}
	if got.Status.CurrentReplicaSet.Name == deleted.Name {
		t.Fatal("the deleted ReplicaSet was not replaced")
	}

	for range 6 {
		got = reconcilePass(t, r, key)
		markReplicaSetAvailable(t, r, got)
	}
	if !got.Status.IsAvailable() {
		t.Fatalf("after the replacement became available: ready=%s, want True", got.Status.GetCondition(condition.TypeReady).Status)
	}
}
