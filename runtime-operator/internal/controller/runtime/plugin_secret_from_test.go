package runtime

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"strconv"
	"strings"
	"testing"

	"google.golang.org/protobuf/encoding/protojson"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
)

const (
	testPluginSecretDB       = "billing-db"
	testPluginSecretAPI      = "billing-api"
	testPluginSecretToken    = "token"
	testPluginSecretEndpoint = "endpoint"
)

// pluginSecretWorkload asks for two plugin secrets on one host interface, one
// whole entry and one with a key renamed, beside a plain config value.
func pluginSecretWorkload() *runtimev1alpha1.Workload {
	return &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: "vault-reader", Namespace: "billing"},
		Spec: runtimev1alpha1.WorkloadSpec{
			Components: []runtimev1alpha1.WorkloadComponent{{Name: "plugin-secret-reader", Image: "example.com/app:1"}},
			HostInterfaces: []runtimev1alpha1.HostInterface{{
				ConfigLayer: runtimev1alpha1.ConfigLayer{Config: map[string]string{"region": "eu"}},
				PluginSecretFrom: []runtimev1alpha1.PluginSecretReference{
					{Name: testPluginSecretDB},
					{Name: testPluginSecretAPI, Keys: []runtimev1alpha1.PluginSecretKey{
						{Key: testPluginSecretToken, As: "api-token"},
						{Key: testPluginSecretEndpoint},
					}},
				},
				Namespace:  "wasi",
				Package:    "config",
				Interfaces: []string{"store"},
				Version:    "0.2.0-rc.1",
			}},
		},
		Status: runtimev1alpha1.WorkloadStatus{HostID: testHeartbeatHostID},
	}
}

// advertiseFeature labels host as acting on feature, as its heartbeat would.
func advertiseFeature(host *runtimev1alpha1.Host, feature string) {
	if host.Labels == nil {
		host.Labels = map[string]string{}
	}
	host.Labels[runtimev1alpha1.HostFeatureLabelPrefix+feature] = strconv.FormatBool(true)
}

func hostWithFeatures(id string, features ...string) *runtimev1alpha1.Host {
	host := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: id, Namespace: testNamespace},
		HostID:     id,
	}
	for _, feature := range features {
		advertiseFeature(host, feature)
	}
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	return host
}

// The operator carries a reference to the host as names only: it resolves
// nothing, and no value is in the start request.
func TestPlacementPassesPluginSecretRefsThrough(t *testing.T) {
	bus := &mockBus{reply: startedReply(t)}
	host := hostWithFeatures(testHeartbeatHostID, runtimev1alpha1.HostFeaturePluginSecretRefs)
	r := &WorkloadReconciler{Client: newWorkloadClient(t, host), Bus: bus, OperatorNamespace: testNamespace}

	if err := place(context.Background(), r, pluginSecretWorkload()); !errors.Is(err, condition.ErrSkipReconciliation()) {
		t.Fatalf("reconcilePlacement: %v", err)
	}

	var req runtimev2.WorkloadStartRequest
	if err := protojson.Unmarshal(bus.gotData, &req); err != nil {
		t.Fatalf("unmarshal start request: %v", err)
	}
	interfaces := req.GetWorkload().GetWitWorld().GetHostInterfaces()
	if len(interfaces) != 1 {
		t.Fatalf("got %d host interfaces, want 1", len(interfaces))
	}
	iface := interfaces[0]
	if want := map[string]string{"region": "eu"}; !maps.Equal(iface.GetConfig(), want) {
		t.Errorf("config = %v, want %v and nothing a secret supplies", iface.GetConfig(), want)
	}
	refs := iface.GetPluginSecrets()
	if len(refs) != 2 {
		t.Fatalf("got %d plugin secret refs, want 2", len(refs))
	}
	if refs[0].GetName() != testPluginSecretDB || len(refs[0].GetKeys()) != 0 {
		t.Errorf("whole-entry ref = %v, want billing-db with no keys", refs[0])
	}
	wantKeys := map[string]string{"api-token": testPluginSecretToken, testPluginSecretEndpoint: testPluginSecretEndpoint}
	if refs[1].GetName() != testPluginSecretAPI || !maps.Equal(refs[1].GetKeys(), wantKeys) {
		t.Errorf("selected ref = %v, want billing-api with keys %v", refs[1], wantKeys)
	}
}

// An older host ignores the references and would start the Workload without
// its secrets, so it is sent no start. A pinned host is kept.
func TestPlacementRefusesPinnedHostWithoutPluginSecretRefs(t *testing.T) {
	bus := &mockBus{reply: startedReply(t)}
	host := hostWithFeatures(testHeartbeatHostID)
	r := &WorkloadReconciler{Client: newWorkloadClient(t, host), Bus: bus, OperatorNamespace: testNamespace}
	workload := pluginSecretWorkload()
	workload.Spec.HostID = testHeartbeatHostID

	err := r.reconcilePlacement(context.Background(), workload)
	if err == nil || !strings.Contains(err.Error(), runtimev1alpha1.HostFeaturePluginSecretRefs) {
		t.Fatalf("reconcilePlacement = %v, want a refusal naming the missing feature", err)
	}
	if bus.gotSubject != "" {
		t.Errorf("sent %q to a host without the feature", bus.gotSubject)
	}
	if workload.Status.HostID != testHeartbeatHostID {
		t.Errorf("HostID = %q, want the pinned host", workload.Status.HostID)
	}
}

// A chosen host without the feature may still run a start whose reply was
// lost, so it is stopped there before another host is selected.
func TestPlacementReselectsChosenHostWithoutPluginSecretRefs(t *testing.T) {
	for _, state := range []runtimev2.WorkloadState{
		runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING,
		runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND,
	} {
		t.Run(state.String(), func(t *testing.T) {
			host := hostWithFeatures(testHeartbeatHostID)
			workload := pluginSecretWorkload()
			workload.UID = testWorkloadUID
			bus := &mockBus{reply: &wasmbus.Message{Data: []byte(fmt.Sprintf(
				`{"workloadStatus":{"workloadId":%q,"workloadState":%q}}`, workload.UID, state.String()))}}
			r := &WorkloadReconciler{Client: newWorkloadClient(t, host), Bus: bus, OperatorNamespace: testNamespace}

			err := r.reconcilePlacement(context.Background(), workload)
			if err == nil || !strings.Contains(err.Error(), runtimev1alpha1.HostFeaturePluginSecretRefs) {
				t.Fatalf("reconcilePlacement = %v, want a wait naming the missing feature", err)
			}
			if len(bus.requests) != 1 || !strings.HasSuffix(bus.requests[0].Subject, ".workload.stop") {
				t.Fatalf("requests = %d, want one stop on the chosen host", len(bus.requests))
			}
			absent := state == runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND
			if cleared := workload.Status.HostID == ""; cleared != absent {
				t.Errorf("state %s: assignment cleared = %t", state, cleared)
			}
		})
	}
}

// A pinned host that has not registered has reported no features yet.
func TestPlacementWaitsForPinnedHostFeatures(t *testing.T) {
	bus := &mockBus{reply: startedReply(t)}
	r := &WorkloadReconciler{Client: newWorkloadClient(t), Bus: bus, OperatorNamespace: testNamespace}
	workload := pluginSecretWorkload()
	workload.Spec.HostID = testHeartbeatHostID

	if err := r.reconcilePlacement(context.Background(), workload); err == nil {
		t.Fatalf("reconcilePlacement placed on a host that reported no features")
	}
	if bus.gotSubject != "" {
		t.Errorf("sent %q before the pinned host reported its features", bus.gotSubject)
	}
}

func TestFindFreeHostRequiresPluginSecretRefs(t *testing.T) {
	s := runtime.NewScheme()
	if err := runtimev1alpha1.AddToScheme(s); err != nil {
		t.Fatalf("add runtime v1alpha1: %v", err)
	}
	reconciler := func(hosts ...*runtimev1alpha1.Host) *WorkloadReconciler {
		builder := fake.NewClientBuilder().
			WithScheme(s).
			WithIndex(&runtimev1alpha1.Host{}, workloadSchedulableHostsIndex, schedulableHostIndexValue)
		for _, host := range hosts {
			builder = builder.WithObjects(host)
		}
		return &WorkloadReconciler{Client: builder.Build(), OperatorNamespace: testNamespace, AllowSharedHosts: true}
	}
	older := hostWithFeatures("older")
	newer := hostWithFeatures("newer", runtimev1alpha1.HostFeaturePluginSecretRefs)

	r := reconciler(older, newer)
	// findFreeHost shuffles its candidates, so one pick could miss the bug.
	for range 20 {
		host, err := r.findFreeHost(context.Background(), pluginSecretWorkload())
		if err != nil {
			t.Fatalf("findFreeHost: %v", err)
		}
		if host.HostID != newer.HostID {
			t.Fatalf("placed on host %q, want %q", host.HostID, newer.HostID)
		}
	}

	_, err := reconciler(older).findFreeHost(context.Background(), pluginSecretWorkload())
	if err == nil || !strings.Contains(err.Error(), runtimev1alpha1.HostFeaturePluginSecretRefs) {
		t.Errorf("findFreeHost = %v, want a refusal naming the missing feature", err)
	}

	plain := pluginSecretWorkload()
	plain.Spec.HostInterfaces[0].PluginSecretFrom = nil
	if _, err := reconciler(older).findFreeHost(context.Background(), plain); err != nil {
		t.Errorf("a Workload without plugin secrets was refused an older host: %v", err)
	}
}

func TestPluginSecretRefsRefuseDuplicateConfigKey(t *testing.T) {
	hi := runtimev1alpha1.HostInterface{
		PluginSecretFrom: []runtimev1alpha1.PluginSecretReference{{
			Name: testPluginSecretAPI,
			Keys: []runtimev1alpha1.PluginSecretKey{{Key: testPluginSecretToken}, {Key: "alternate-token", As: testPluginSecretToken}},
		}},
	}
	if _, err := pluginSecretRefs(hi); err == nil {
		t.Fatalf("pluginSecretRefs accepted two keys delivered as `token`")
	}
}
