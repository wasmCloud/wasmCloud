package runtime

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"testing"

	corev1 "k8s.io/api/core/v1"
	discoveryv1 "k8s.io/api/discovery/v1"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	clientgoscheme "k8s.io/client-go/kubernetes/scheme"
	"k8s.io/client-go/rest"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/envtest"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

// shared is one API server for the package's envtest-backed tests. Every test
// works in a namespace of its own from createTestNamespace, which empties it
// again, so a manager that watches the whole cluster sees only its own test's
// objects. These tests must not run in parallel with each other.
var shared struct {
	once sync.Once
	env  *envtest.Environment
	cfg  *rest.Config
	c    client.WithWatch
	err  error
}

func TestMain(m *testing.M) {
	code := m.Run()
	if shared.env != nil {
		if err := shared.env.Stop(); err != nil {
			fmt.Fprintf(os.Stderr, "stop envtest: %v\n", err)
			code = 1
		}
	}
	os.Exit(code)
}

// sharedEnvtest starts a real API server with the runtime CRDs installed on
// first use.
func sharedEnvtest(t *testing.T) (*rest.Config, client.WithWatch) {
	t.Helper()
	if os.Getenv("KUBEBUILDER_ASSETS") == "" {
		t.Skip("KUBEBUILDER_ASSETS not set; run via `make test` for envtest")
	}
	shared.once.Do(func() {
		scheme := runtime.NewScheme()
		if shared.err = clientgoscheme.AddToScheme(scheme); shared.err != nil {
			return
		}
		if shared.err = runtimev1alpha1.AddToScheme(scheme); shared.err != nil {
			return
		}
		shared.env = &envtest.Environment{
			CRDDirectoryPaths:     []string{filepath.Join("..", "..", "..", "config", "crd", "bases")},
			ErrorIfCRDPathMissing: true,
		}
		if shared.cfg, shared.err = shared.env.Start(); shared.err != nil {
			return
		}
		shared.c, shared.err = client.NewWithWatch(shared.cfg, client.Options{Scheme: scheme})
	})
	if shared.err != nil {
		t.Fatalf("start envtest: %v", shared.err)
	}
	return shared.cfg, shared.c
}

// createTestNamespace creates a namespace whose name starts with prefix and
// empties it when the test ends. Create it before starting a manager: cleanups
// run last to first, so the manager then stops before its objects go.
func createTestNamespace(t *testing.T, ctx context.Context, c client.Client, prefix string) string {
	t.Helper()
	ns := &corev1.Namespace{ObjectMeta: metav1.ObjectMeta{GenerateName: prefix + "-"}}
	if err := c.Create(ctx, ns); err != nil {
		t.Fatalf("create namespace %q: %v", prefix, err)
	}
	t.Cleanup(func() { emptyNamespace(t, c, ns.Name) })
	return ns.Name
}

// emptyNamespace deletes the objects these tests create. envtest runs neither
// the namespace controller nor the operator, so deleting the namespace would
// leave them, and their finalizers have to be dropped here.
func emptyNamespace(t *testing.T, c client.Client, namespace string) {
	t.Helper()
	// The test's own context is already cancelled when its cleanups run.
	ctx := context.Background()
	for _, list := range []client.ObjectList{
		&runtimev1alpha1.WorkloadDeploymentList{},
		&runtimev1alpha1.WorkloadDaemonSetList{},
		&runtimev1alpha1.WorkloadReplicaSetList{},
		&runtimev1alpha1.WorkloadList{},
		&runtimev1alpha1.ArtifactList{},
		&runtimev1alpha1.HostList{},
		&corev1.PodList{},
		&corev1.ServiceList{},
		&corev1.ConfigMapList{},
		&corev1.SecretList{},
		&discoveryv1.EndpointSliceList{},
	} {
		if err := c.List(ctx, list, client.InNamespace(namespace)); err != nil {
			t.Errorf("list %T in %s: %v", list, namespace, err)
			continue
		}
		if err := apimeta.EachListItem(list, func(item runtime.Object) error {
			obj := item.(client.Object)
			if len(obj.GetFinalizers()) != 0 {
				dropFinalizers := client.RawPatch(types.MergePatchType, []byte(`{"metadata":{"finalizers":null}}`))
				if err := c.Patch(ctx, obj, dropFinalizers); err != nil {
					return client.IgnoreNotFound(err)
				}
			}
			return client.IgnoreNotFound(c.Delete(ctx, obj, client.GracePeriodSeconds(0)))
		}); err != nil {
			t.Errorf("empty %T in %s: %v", list, namespace, err)
		}
	}
}
