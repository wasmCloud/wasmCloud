package runtime

import (
	"context"
	"testing"
	"time"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	"google.golang.org/protobuf/encoding/protojson"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/util/wait"
	"sigs.k8s.io/controller-runtime/pkg/client"
)

func TestReturningHostReplaysDurableStopsThroughWatch(t *testing.T) {
	c, mgr := newHostRecoveryManager(t)
	ctx, cancel := context.WithTimeout(t.Context(), 20*time.Second)
	defer cancel()
	ns := createTestNamespace(t, ctx, c, "stop-replay-watch")
	host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Name: "returning-host", Namespace: ns}, HostID: testHeartbeatHostID}
	if err := c.Create(ctx, host); err != nil {
		t.Fatal(err)
	}
	w := placedWorkload()
	previous := &WorkloadReconciler{Client: c, OperatorNamespace: ns}
	if err := previous.recordPendingStop(ctx, w); err != nil {
		t.Fatal(err)
	}
	records := pendingStopRecords(t, previous)
	if len(records) != 1 {
		t.Fatalf("got %d stop records", len(records))
	}
	key := client.ObjectKeyFromObject(&records[0])
	stopped := make(chan string, 1)
	r := &WorkloadReconciler{Client: mgr.GetClient(), OperatorNamespace: ns,
		Bus: &recoveryHeartbeatBus{heartbeat: func(_ context.Context, msg *wasmbus.Message) (*wasmbus.Message, error) {
			var stop runtimev2.WorkloadStopRequest
			if err := protojson.Unmarshal(msg.Data, &stop); err != nil {
				return nil, err
			}
			select {
			case stopped <- stop.WorkloadId:
			default:
			}
			return stopReplayReply(t, stop.WorkloadId, runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING), nil
		}}}
	if err := r.SetupWithManager(mgr); err != nil {
		t.Fatal(err)
	}
	startHostRecoveryManager(t, ctx, cancel, mgr)
	if !mgr.GetCache().WaitForCacheSync(ctx) {
		t.Fatal("cache did not sync")
	}
	// Ready changes must wake a persisted record even though the Workload
	// itself no longer exists and the normal retry is thirty seconds away.
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	if err := c.Status().Update(ctx, host); err != nil {
		t.Fatal(err)
	}
	select {
	case id := <-stopped:
		if id != string(w.UID) {
			t.Fatalf("replayed stop for %s, want %s", id, w.UID)
		}
	case <-ctx.Done():
		t.Fatal("returning host did not wake its pending stop")
	}
	if err := wait.PollUntilContextCancel(ctx, 25*time.Millisecond, true, func(ctx context.Context) (bool, error) {
		err := c.Get(ctx, key, &corev1.ConfigMap{})
		return apierrors.IsNotFound(err), client.IgnoreNotFound(err)
	}); err != nil {
		t.Fatalf("confirmed stop record was not removed: %v", err)
	}
}
