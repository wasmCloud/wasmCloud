package runtime

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
	corev1 "k8s.io/api/core/v1"
	apiequality "k8s.io/apimachinery/pkg/api/equality"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"
	"sigs.k8s.io/controller-runtime/pkg/envtest"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

func ownerTestClient(t *testing.T) client.WithWatch {
	t.Helper()
	if os.Getenv("KUBEBUILDER_ASSETS") == "" {
		t.Skip("KUBEBUILDER_ASSETS not set; run via make test for envtest")
	}
	env := &envtest.Environment{
		CRDDirectoryPaths:     []string{filepath.Join("..", "..", "..", "config", "crd", "bases")},
		ErrorIfCRDPathMissing: true,
	}
	cfg, err := env.Start()
	if err != nil {
		t.Fatalf("start envtest: %v", err)
	}
	t.Cleanup(func() {
		if err := env.Stop(); err != nil {
			t.Errorf("stop envtest: %v", err)
		}
	})
	scheme := runtime.NewScheme()
	if err := corev1.AddToScheme(scheme); err != nil {
		t.Fatal(err)
	}
	if err := runtimev1alpha1.AddToScheme(scheme); err != nil {
		t.Fatal(err)
	}
	c, err := client.NewWithWatch(cfg, client.Options{Scheme: scheme})
	if err != nil {
		t.Fatal(err)
	}
	ctx := t.Context()
	if err := c.Create(ctx, &corev1.Namespace{ObjectMeta: metav1.ObjectMeta{Name: testTenant}}); err != nil {
		t.Fatal(err)
	}

	return c
}

// Owner checks compare stored objects with the template the operator holds
// in memory, so the API server must store a template as it was sent: a
// default or a mutation would refuse every replica.
func TestAStoredTemplateIsTheOneSent(t *testing.T) {
	c := ownerTestClient(t)
	ctx := t.Context()
	_, fixture, _ := placementFixture(t)
	template := runtimev1alpha1.WorkloadReplicaTemplate{
		Labels:      map[string]string{"tier": "billing"},
		Annotations: map[string]string{"billing.example/owner": "finance"},
		Spec:        *fixture.Spec.DeepCopy(),
	}
	template.Spec.HostID = ""
	sent := template.DeepCopy()
	set := &runtimev1alpha1.WorkloadReplicaSet{
		ObjectMeta: metav1.ObjectMeta{Name: "billing-set", Namespace: testTenant},
		Spec:       runtimev1alpha1.WorkloadReplicaSetSpec{Template: template},
	}
	if err := c.Create(ctx, set); err != nil {
		t.Fatal(err)
	}
	var stored runtimev1alpha1.WorkloadReplicaSet
	if err := c.Get(ctx, client.ObjectKeyFromObject(set), &stored); err != nil {
		t.Fatal(err)
	}
	if got, want := stored.Spec.Template.Digest(), sent.Digest(); got != want {
		t.Fatalf("stored template digest %s, sent %s:\n%s", got, want, cmp.Diff(*sent, stored.Spec.Template))
	}

	workload := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: "billing-replica", Namespace: testTenant},
		Spec:       *stored.Spec.Template.Spec.DeepCopy(),
	}
	if err := c.Create(ctx, workload); err != nil {
		t.Fatal(err)
	}
	var replica runtimev1alpha1.Workload
	if err := c.Get(ctx, client.ObjectKeyFromObject(workload), &replica); err != nil {
		t.Fatal(err)
	}
	if !apiequality.Semantic.DeepEqual(replica.Spec, stored.Spec.Template.Spec) {
		t.Fatalf("a stored replica's spec is not its set's template:\n%s", cmp.Diff(stored.Spec.Template.Spec, replica.Spec))
	}
}

func TestReplacementSurvivesLostDeploymentStatus(t *testing.T) {
	c := ownerTestClient(t)
	ctx := t.Context()
	d := &runtimev1alpha1.WorkloadDeployment{ObjectMeta: metav1.ObjectMeta{Name: testDeploymentName, Namespace: testTenant}}
	_, workload, _ := placementFixture(t)
	d.Spec.Template.Spec = workload.Spec
	if err := c.Create(ctx, d); err != nil {
		t.Fatal(err)
	}
	d.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact))
	deploy := func(d *runtimev1alpha1.WorkloadDeployment) {
		t.Helper()
		r := &WorkloadDeploymentReconciler{Client: c, APIReader: c, Scheme: c.Scheme()}
		if err := r.reconcileDeploy(ctx, d); !errors.Is(err, condition.ErrSkipReconciliation()) {
			t.Fatalf("deploy = %v", err)
		}
	}
	deploy(d)
	if err := c.Status().Update(ctx, d); err != nil {
		t.Fatal(err)
	}
	original := *d.Status.CurrentReplicaSet
	var set runtimev1alpha1.WorkloadReplicaSet
	if err := c.Get(ctx, client.ObjectKey{Namespace: d.Namespace, Name: original.Name}, &set); err != nil {
		t.Fatal(err)
	}
	if err := c.Delete(ctx, &set); err != nil {
		t.Fatal(err)
	}

	// Losing the earlier receipt write leaves an uncommitted, idle set.
	// A fresh reconcile can discard it without changing the durable pin.
	lost := errors.New("receipt write lost")
	failing := interceptor.NewClient(c, interceptor.Funcs{
		SubResourcePatch: func(context.Context, client.Client, string, client.Object, client.Patch, ...client.SubResourcePatchOption) error {
			return lost
		},
	})
	r := &WorkloadDeploymentReconciler{Client: failing, APIReader: c, Scheme: c.Scheme()}
	if err := r.reconcileDeploy(ctx, d); !errors.Is(err, lost) {
		t.Fatalf("receipt write = %v", err)
	}
	r.Client = c
	if err := r.reconcileDeploy(ctx, d); !errors.Is(err, condition.ErrNoop()) || *d.Status.CurrentReplicaSet != original {
		t.Fatalf("uncertified replacement changed the pin: %+v, %v", d.Status, err)
	}

	stale := d.DeepCopy()
	deploy(stale)
	successor := *stale.Status.CurrentReplicaSet
	d.Annotations = map[string]string{"test": "advance resource version"}
	if err := c.Update(ctx, d); err != nil {
		t.Fatal(err)
	}
	if err := c.Status().Update(ctx, stale); !apierrors.IsConflict(err) {
		t.Fatalf("replacement status write = %v, want conflict", err)
	}

	if err := c.Get(ctx, client.ObjectKeyFromObject(d), d); err != nil {
		t.Fatal(err)
	}
	if *d.Status.CurrentReplicaSet != original {
		t.Fatalf("durable pin changed after conflict: %+v", d.Status.CurrentReplicaSet)
	}
	deploy(d)
	if *d.Status.CurrentReplicaSet != successor || successor.UID == original.UID ||
		successor.TemplateDigest != original.TemplateDigest || d.Status.PreviousReplicaSet != nil {
		t.Fatalf("retry recorded %+v, want successor %+v of %+v", d.Status, successor, original)
	}

	key := client.ObjectKey{Namespace: d.Namespace, Name: successor.Name}
	if err := c.Get(ctx, key, &set); err != nil {
		t.Fatal(err)
	}
	if set.Status.ReplacesReplicaSetUID != original.UID || set.Spec.Replicas == nil || *set.Spec.Replicas != 0 {
		t.Fatalf("uncommitted set must be idle and certified for %s", original.UID)
	}
	if err := c.Status().Update(ctx, d); err != nil {
		t.Fatal(err)
	}
	if err := r.reconcileSync(ctx, d); err != nil {
		t.Fatalf("sync after recovery: %v", err)
	}

	// A same-name object cannot inherit the certificate through Create.
	if err := c.Delete(ctx, &set); err != nil {
		t.Fatal(err)
	}
	set.ObjectMeta = metav1.ObjectMeta{Name: key.Name, Namespace: key.Namespace, OwnerReferences: set.OwnerReferences}
	if err := c.Create(ctx, &set); err != nil {
		t.Fatal(err)
	}
	if set.Status.ReplacesReplicaSetUID != "" {
		t.Fatal("a recreated set inherited the operator's receipt")
	}
	if err := r.reconcileDeploy(ctx, d); err == nil || !strings.Contains(err.Error(), "differs from the set this deployment recorded") {
		t.Fatalf("deployment accepted a changed UID: %v", err)
	}
}

func TestReplacementReceiptRetriesStatusConflict(t *testing.T) {
	c := ownerTestClient(t)
	ctx := t.Context()
	d := &runtimev1alpha1.WorkloadDeployment{ObjectMeta: metav1.ObjectMeta{Name: testDeploymentName, Namespace: testTenant}}
	_, workload, _ := placementFixture(t)
	d.Spec.Template.Spec = workload.Spec
	if err := c.Create(ctx, d); err != nil {
		t.Fatal(err)
	}
	d.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadDeploymentConditionArtifact))
	r := &WorkloadDeploymentReconciler{Client: c, APIReader: c, Scheme: c.Scheme()}
	if err := r.reconcileDeploy(ctx, d); !errors.Is(err, condition.ErrSkipReconciliation()) {
		t.Fatalf("initial deploy = %v", err)
	}
	if err := c.Status().Update(ctx, d); err != nil {
		t.Fatal(err)
	}
	original := *d.Status.CurrentReplicaSet
	var set runtimev1alpha1.WorkloadReplicaSet
	if err := c.Get(ctx, client.ObjectKey{Namespace: d.Namespace, Name: original.Name}, &set); err != nil {
		t.Fatal(err)
	}
	if err := c.Delete(ctx, &set); err != nil {
		t.Fatal(err)
	}

	// Simulate the ReplicaSet controller writing status before the receipt
	// patch lands, advancing ResourceVersion on the same object.
	raced := false
	racing := interceptor.NewClient(c, interceptor.Funcs{
		SubResourcePatch: func(ctx context.Context, inner client.Client, subResource string, obj client.Object, patch client.Patch, opts ...client.SubResourcePatchOption) error {
			if !raced {
				raced = true
				var current runtimev1alpha1.WorkloadReplicaSet
				if err := inner.Get(ctx, client.ObjectKeyFromObject(obj), &current); err != nil {
					return err
				}
				base := current.DeepCopy()
				current.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
				if err := inner.Status().Patch(ctx, &current, client.MergeFrom(base)); err != nil {
					return err
				}
			}
			return inner.Status().Patch(ctx, obj, patch, opts...)
		},
	})
	r.Client = racing
	if err := r.reconcileDeploy(ctx, d); !errors.Is(err, condition.ErrSkipReconciliation()) {
		t.Fatalf("deploy after concurrent status update = %v", err)
	}
	successor := *d.Status.CurrentReplicaSet
	if successor.UID == original.UID || successor.Name == original.Name {
		t.Fatalf("unexpected successor %+v for %+v", successor, original)
	}
	var certified runtimev1alpha1.WorkloadReplicaSet
	if err := c.Get(ctx, client.ObjectKey{Namespace: d.Namespace, Name: successor.Name}, &certified); err != nil {
		t.Fatal(err)
	}
	if certified.Status.ReplacesReplicaSetUID != original.UID {
		t.Fatalf("receipt = %q, want %q", certified.Status.ReplacesReplicaSetUID, original.UID)
	}
	if err := c.Status().Update(ctx, d); err != nil {
		t.Fatal(err)
	}

	// If a same-name object replaces the created candidate before the receipt
	// patch lands, the conflict retry must not certify the replacement UID.
	if err := c.Delete(ctx, &certified); err != nil {
		t.Fatal(err)
	}
	replaced := false
	replacing := interceptor.NewClient(c, interceptor.Funcs{
		SubResourcePatch: func(ctx context.Context, inner client.Client, subResource string, obj client.Object, patch client.Patch, opts ...client.SubResourcePatchOption) error {
			if !replaced {
				replaced = true
				var current runtimev1alpha1.WorkloadReplicaSet
				if err := inner.Get(ctx, client.ObjectKeyFromObject(obj), &current); err != nil {
					return err
				}
				if err := inner.Delete(ctx, &current); err != nil {
					return err
				}
				impostor := &runtimev1alpha1.WorkloadReplicaSet{
					ObjectMeta: metav1.ObjectMeta{
						Name:            current.Name,
						Namespace:       current.Namespace,
						OwnerReferences: current.OwnerReferences,
					},
					Spec: current.Spec,
				}
				if err := inner.Create(ctx, impostor); err != nil {
					return err
				}
			}
			return inner.Status().Patch(ctx, obj, patch, opts...)
		},
	})
	r.Client = replacing
	err := r.reconcileDeploy(ctx, d)
	if !apierrors.IsConflict(err) {
		t.Fatalf("deploy after same-name replacement = %v, want conflict", err)
	}
	var impostor runtimev1alpha1.WorkloadReplicaSet
	nextName := rolloutChildName(d.Name, string(d.UID)+"/replace/"+string(successor.UID))
	if err := c.Get(ctx, client.ObjectKey{Namespace: d.Namespace, Name: nextName}, &impostor); err != nil {
		t.Fatal(err)
	}
	if impostor.Status.ReplacesReplicaSetUID != "" {
		t.Fatalf("impostor received receipt %q", impostor.Status.ReplacesReplicaSetUID)
	}
}
