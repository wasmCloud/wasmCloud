package runtime

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	"google.golang.org/protobuf/encoding/protojson"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/util/wait"
	"sigs.k8s.io/controller-runtime/pkg/client"
)

func TestSaturatedStartWorkersLeaveLiveAndCleanupWorkersAvailable(t *testing.T) {
	c, mgr := newHostRecoveryManager(t)
	ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
	defer cancel()
	ns := createTestNamespace(t, ctx, c, "start-worker-isolation")
	host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Name: "start-pool-host", Namespace: ns}, HostID: testHeartbeatHostID}
	if err := c.Create(ctx, host); err != nil {
		t.Fatal(err)
	}
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	if err := c.Status().Update(ctx, host); err != nil {
		t.Fatal(err)
	}
	started := make(chan struct{}, 2)
	bus := &recoveryHeartbeatBus{heartbeat: func(ctx context.Context, msg *wasmbus.Message) (*wasmbus.Message, error) {
		if strings.HasSuffix(msg.Subject, ".workload.start") {
			started <- struct{}{}
			<-ctx.Done()
			return nil, ctx.Err()
		}
		var req runtimev2.WorkloadStatusRequest
		if err := protojson.Unmarshal(msg.Data, &req); err != nil {
			return nil, err
		}
		if strings.HasSuffix(msg.Subject, ".workload.stop") {
			return stopReplayReply(t, req.WorkloadId, runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING), nil
		}
		return statusReply(t, req.WorkloadId, runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING, ""), nil
	}}
	r := &WorkloadReconciler{Client: mgr.GetClient(), Bus: bus, OperatorNamespace: ns,
		AllowSharedHosts: true, Concurrency: 2, HostConcurrency: 2}
	if err := r.SetupWithManager(mgr); err != nil {
		t.Fatal(err)
	}
	create := func(name string, placed bool) *runtimev1alpha1.Workload {
		t.Helper()
		w := &runtimev1alpha1.Workload{
			ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: ns, Finalizers: []string{workloadFinalizerName}},
			Spec:       runtimev1alpha1.WorkloadSpec{HostID: host.HostID},
		}
		if err := c.Create(ctx, w); err != nil {
			t.Fatal(err)
		}
		if placed {
			w.Status.HostID = host.HostID
			w.Status.WorkloadID = string(w.UID)
			w.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadConditionPlacement))
			if err := c.Status().Update(ctx, w); err != nil {
				t.Fatal(err)
			}
		}
		return w
	}
	monitor := create("monitor", true)
	deleting := create("deleting", true)
	for i := range 2 {
		create(fmt.Sprintf("blocked-%d", i), false)
	}
	startHostRecoveryManager(t, ctx, cancel, mgr)
	for range 2 {
		select {
		case <-started:
		case <-ctx.Done():
			t.Fatal("start workers did not fill")
		}
	}
	waiting := create("waiting", false)
	if err := c.Get(ctx, client.ObjectKeyFromObject(monitor), monitor); err != nil {
		t.Fatal(err)
	}
	monitor.Status.SetConditions(
		condition.UnknownCondition(runtimev1alpha1.WorkloadConditionSync, "Poll", "waiting for a fresh status"),
		condition.UnknownCondition(condition.TypeReady, "Poll", "waiting for a fresh status"),
	)
	if err := c.Status().Update(ctx, monitor); err != nil {
		t.Fatal(err)
	}
	if err := c.Delete(ctx, deleting); err != nil {
		t.Fatal(err)
	}
	if err := wait.PollUntilContextCancel(ctx, 25*time.Millisecond, true, func(ctx context.Context) (bool, error) {
		if err := c.Get(ctx, client.ObjectKeyFromObject(waiting), waiting); err != nil {
			return false, err
		}
		if err := c.Get(ctx, client.ObjectKeyFromObject(monitor), monitor); err != nil {
			return false, err
		}
		err := c.Get(ctx, client.ObjectKeyFromObject(deleting), deleting)
		return waiting.Status.HostID == host.HostID && monitor.Status.IsAvailable() && apierrors.IsNotFound(err), client.IgnoreNotFound(err)
	}); err != nil {
		t.Fatalf("saturated starts blocked host selection, monitoring, or cleanup: %v", err)
	}
}

func TestPinnedStartWakesWhenHostArrives(t *testing.T) {
	c, mgr := newHostRecoveryManager(t)
	ctx, cancel := context.WithTimeout(t.Context(), 20*time.Second)
	defer cancel()
	ns := createTestNamespace(t, ctx, c, "pinned-start-host-arrival")
	w := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: "waiting-for-host", Namespace: ns, Finalizers: []string{workloadFinalizerName}},
		Spec:       runtimev1alpha1.WorkloadSpec{HostID: testHeartbeatHostID},
	}
	if err := c.Create(ctx, w); err != nil {
		t.Fatal(err)
	}
	var present atomic.Bool
	attempts := make(chan struct{}, 32)
	started := make(chan struct{}, 1)
	bus := &recoveryHeartbeatBus{heartbeat: func(_ context.Context, msg *wasmbus.Message) (*wasmbus.Message, error) {
		var req runtimev2.WorkloadStartRequest
		if err := protojson.Unmarshal(msg.Data, &req); err != nil {
			return nil, err
		}
		if strings.HasSuffix(msg.Subject, ".workload.start") {
			if !present.Load() {
				attempts <- struct{}{}
				return nil, errors.New("pinned host not registered")
			}
			select {
			case started <- struct{}{}:
			default:
			}
		}
		return statusReply(t, req.WorkloadId, runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING, ""), nil
	}}
	r := &WorkloadReconciler{Client: mgr.GetClient(), Bus: bus, OperatorNamespace: ns, AllowSharedHosts: true}
	if err := r.SetupWithManager(mgr); err != nil {
		t.Fatal(err)
	}
	startHostRecoveryManager(t, ctx, cancel, mgr)
	select {
	case <-attempts:
	case <-ctx.Done():
		t.Fatal("pinned start was not attempted")
	}
	// Let immediate status events and the one-second retry settle. The next
	// periodic attempt is thirty seconds away, beyond this test's deadline.
	idle := time.NewTimer(1500 * time.Millisecond)
	defer idle.Stop()
settled:
	for {
		select {
		case <-attempts:
			if !idle.Stop() {
				select {
				case <-idle.C:
				default:
				}
			}
			idle.Reset(1500 * time.Millisecond)
		case <-idle.C:
			break settled
		case <-ctx.Done():
			t.Fatal("start retries did not settle")
		}
	}
	host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Name: "arriving-host", Namespace: ns}, HostID: testHeartbeatHostID}
	if err := c.Create(ctx, host); err != nil {
		t.Fatal(err)
	}
	present.Store(true)
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	if err := c.Status().Update(ctx, host); err != nil {
		t.Fatal(err)
	}
	select {
	case <-started:
	case <-ctx.Done():
		t.Fatal("Host arrival did not wake the pinned start")
	}
}
