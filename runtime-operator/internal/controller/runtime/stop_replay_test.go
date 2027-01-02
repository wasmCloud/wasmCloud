package runtime

import (
	"context"
	"errors"
	"fmt"
	"testing"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	"google.golang.org/protobuf/encoding/protojson"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
)

// legacyPendingStopRecord omits the optional Workload name and namespace
// metadata, as records written before placement wake-ups did.
func legacyPendingStopRecord(w *runtimev1alpha1.Workload) *corev1.ConfigMap {
	return pendingStopRecord(pendingStopName(w.Status.HostID, string(w.UID)), w.Status.HostID, string(w.UID))
}

func pendingStopRecords(t *testing.T, r *WorkloadReconciler) []corev1.ConfigMap {
	t.Helper()
	list := &corev1.ConfigMapList{}
	if err := r.List(t.Context(), list, client.InNamespace(r.OperatorNamespace), client.MatchingLabels{pendingStopLabel: "true"}); err != nil {
		t.Fatal(err)
	}
	return list.Items
}

func TestDeletionRecordsUnconfirmedStopsAndReplaysAfterRestart(t *testing.T) {
	for _, suppressed := range []bool{false, true} {
		t.Run(fmt.Sprintf("suppressed=%t", suppressed), func(t *testing.T) {
			w := placedWorkload()
			w.Namespace = testTenant
			w.Finalizers = []string{workloadFinalizerName}
			c := newWorkloadClient(t, w)
			if err := c.Delete(t.Context(), w); err != nil {
				t.Fatal(err)
			}
			bus := &mockBus{err: errors.New("host partitioned")}
			r := &WorkloadReconciler{Client: c, Bus: bus, OperatorNamespace: testNamespace}
			if suppressed {
				r.cleanupStalls.failed(w.Status.HostID)
			}
			cleanup := r.withHostBudget(r.newReconciler().SeparateFinalizer(), true)
			req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(w)}
			if _, err := cleanup.Reconcile(t.Context(), req); err != nil {
				t.Fatal(err)
			}
			if err := c.Get(t.Context(), req.NamespacedName, &runtimev1alpha1.Workload{}); !apierrors.IsNotFound(err) {
				t.Fatalf("workload was not finalized: %v", err)
			}
			if want := 1; !suppressed && len(bus.requests) != want || suppressed && len(bus.requests) != 0 {
				t.Fatalf("unexpected stop attempts: %d", len(bus.requests))
			}
			records := pendingStopRecords(t, r)
			if len(records) != 1 || records[0].Data["workloadID"] != string(w.UID) ||
				records[0].Data["hostID"] != w.Status.HostID || len(records[0].OwnerReferences) != 0 {
				t.Fatalf("cleanup responsibility was not persisted: %+v", records)
			}
			replayReq := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(&records[0])}
			// A new reconciler has no in-memory knowledge of the deletion.
			replayBus := &mockBus{err: errors.New("still partitioned")}
			r = &WorkloadReconciler{Client: c, Bus: replayBus, OperatorNamespace: testNamespace}
			if result, err := r.replayStop(t.Context(), replayReq); err != nil || result.RequeueAfter != pendingStopGoneHostInterval || len(replayBus.requests) != 1 {
				t.Fatalf("missing host replay: result=%+v err=%v", result, err)
			}
			// Advance to the next missing-host retry, after its shared backoff.
			r.cleanupStalls.answered(w.Status.HostID)
			host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Name: "returned", Namespace: testNamespace}, HostID: w.Status.HostID}
			host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
			if err := c.Create(t.Context(), host); err != nil {
				t.Fatal(err)
			}
			requests := r.pendingStopsForHost(t.Context(), host)
			if len(requests) != 1 || requests[0] != replayReq {
				t.Fatalf("returning host did not find its stop: %v", requests)
			}
			if _, err := r.replayStop(t.Context(), replayReq); err == nil || len(pendingStopRecords(t, r)) != 1 {
				t.Fatal("failed replay lost its record")
			}
			r.cleanupStalls.answered(w.Status.HostID)
			replayBus.err = nil
			for _, state := range []runtimev2.WorkloadState{
				runtimev2.WorkloadState_WORKLOAD_STATE_ERROR, runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING,
				runtimev2.WorkloadState_WORKLOAD_STATE_UNSPECIFIED,
			} {
				replayBus.reply = stopReplayReply(t, string(w.UID), state)
				if _, err := r.replayStop(t.Context(), replayReq); err == nil || len(pendingStopRecords(t, r)) != 1 {
					t.Fatalf("unconfirmed state %s lost its record", state)
				}
			}
			replayBus.reply = stopReplayReply(t, "replacement-uid", runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND)
			if _, err := r.replayStop(t.Context(), replayReq); err == nil {
				t.Fatal("accepted a response for a different workload")
			}
			replayBus.reply = stopReplayReply(t, string(w.UID), runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND)
			if _, err := r.replayStop(t.Context(), replayReq); err != nil {
				t.Fatal(err)
			}
			if len(pendingStopRecords(t, r)) != 0 {
				t.Fatal("confirmed stop retained its record")
			}
			var stop runtimev2.WorkloadStopRequest
			if err := protojson.Unmarshal(replayBus.gotData, &stop); err != nil || stop.WorkloadId != string(w.UID) {
				t.Fatalf("replay targeted %s: %v", stop.WorkloadId, err)
			}
		})
	}
}

func stopReplayReply(t *testing.T, id string, state runtimev2.WorkloadState) *wasmbus.Message {
	t.Helper()
	data, err := protojson.Marshal(&runtimev2.WorkloadStopResponse{WorkloadStatus: &runtimev2.WorkloadStatus{WorkloadId: id, WorkloadState: state}})
	if err != nil {
		t.Fatal(err)
	}
	return &wasmbus.Message{Data: data}
}

func TestPendingStopWriteFailureRetainsFinalizer(t *testing.T) {
	for _, suppressed := range []bool{false, true} {
		t.Run(fmt.Sprintf("suppressed=%t", suppressed), func(t *testing.T) {
			w := placedWorkload()
			w.Namespace = testTenant
			w.Finalizers = []string{workloadFinalizerName}
			c := newWorkloadClient(t, w)
			if err := c.Delete(t.Context(), w); err != nil {
				t.Fatal(err)
			}
			writeErr := errors.New("API unavailable")
			r := &WorkloadReconciler{
				Client: interceptor.NewClient(c, interceptor.Funcs{Create: func(context.Context, client.WithWatch, client.Object, ...client.CreateOption) error {
					return writeErr
				}}), Bus: &mockBus{err: errors.New("host partitioned")}, OperatorNamespace: testNamespace,
			}
			if suppressed {
				r.cleanupStalls.failed(w.Status.HostID)
			}
			req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(w)}
			if _, err := r.withHostBudget(r.newReconciler().SeparateFinalizer(), true).Reconcile(t.Context(), req); !errors.Is(err, writeErr) {
				t.Fatalf("failed stop record did not block finalization: %v", err)
			}
			if err := c.Get(t.Context(), req.NamespacedName, w); err != nil || len(w.Finalizers) != 1 {
				t.Fatalf("lost finalizer after a failed stop record: %v", err)
			}
		})
	}
}

func TestPendingStopRecordIsIdempotent(t *testing.T) {
	w := placedWorkload()
	r := &WorkloadReconciler{Client: newWorkloadClient(t), OperatorNamespace: testNamespace}
	for range 2 {
		if err := r.recordPendingStop(t.Context(), w); err != nil {
			t.Fatal(err)
		}
	}
	if len(pendingStopRecords(t, r)) != 1 {
		t.Fatal("retry created duplicate pending stops")
	}
}

func TestDeletionRetainsResponsibilityWhenHostRejectsStop(t *testing.T) {
	for _, available := range []bool{false, true} {
		t.Run(fmt.Sprintf("available=%t", available), func(t *testing.T) {
			w := placedWorkload()
			w.Namespace = testTenant
			w.Finalizers = []string{workloadFinalizerName}
			host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Name: "rejecting-host", Namespace: testNamespace}, HostID: w.Status.HostID}
			if available {
				host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
			}
			c := newWorkloadClient(t, w, host)
			if err := c.Delete(t.Context(), w); err != nil {
				t.Fatal(err)
			}
			bus := &mockBus{reply: stopReplayReply(t, string(w.UID), runtimev2.WorkloadState_WORKLOAD_STATE_ERROR)}
			r := &WorkloadReconciler{Client: c, Bus: bus, OperatorNamespace: testNamespace}
			req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(w)}
			if _, err := r.withHostBudget(r.newReconciler().SeparateFinalizer(), true).Reconcile(t.Context(), req); err == nil {
				t.Fatal("a rejected stop was accepted as successful cleanup")
			}
			if err := c.Get(t.Context(), req.NamespacedName, w); err != nil || len(w.Finalizers) != 1 {
				t.Fatalf("lost the rejected stop's finalizer: %v", err)
			}
			if r.cleanupStalls.stalled(host.HostID) {
				t.Fatal("a host that answered was marked stalled")
			}
		})
	}
}

// replayFixture is an available host and a pending stop for it.
func replayFixture() (*runtimev1alpha1.Host, *corev1.ConfigMap) {
	host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Name: "replay-host", Namespace: testNamespace}, HostID: testHeartbeatHostID}
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	return host, pendingStopRecord("stop", testHeartbeatHostID, string(testWorkloadUID))
}

func pendingStopRecord(name, hostID, workloadID string) *corev1.ConfigMap {
	return &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: testNamespace, Labels: map[string]string{pendingStopLabel: pendingStopValue}},
		Data:       map[string]string{"hostID": hostID, "workloadID": workloadID},
	}
}

func TestStopReplayQueuesWithCleanupWaiters(t *testing.T) {
	host, stop := replayFixture()
	bus := &mockBus{reply: stopReplayReply(t, string(testWorkloadUID), runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND)}
	r := &WorkloadReconciler{Client: newWorkloadClient(t, host, stop), Bus: bus, OperatorNamespace: testNamespace, HostConcurrency: 1,
		cleanupWake: make(chan event.GenericEvent, 1), replayWake: make(chan event.GenericEvent, 1)}
	pool := "cleanup/" + testHeartbeatHostID
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(stop)}

	// A busy host queues the replay; the released slot wakes it.
	release, _ := r.cleanupSlots.acquire(testHeartbeatHostID, 1)
	if result, err := r.replayStop(t.Context(), req); err != nil || result.RequeueAfter == 0 {
		t.Fatalf("busy replay: %+v %v", result, err)
	}
	release()
	r.wakeWaiter(pool, true)
	select {
	case e := <-r.replayWake:
		if e.Object.GetName() != stop.Name {
			t.Fatalf("woke %s", e.Object.GetName())
		}
	default:
		t.Fatal("a released cleanup slot did not wake the queued replay")
	}

	// A finished replay hands its slot to a queued deletion.
	deletion := reconcile.Request{NamespacedName: client.ObjectKey{Namespace: testTenant, Name: "queued-deletion"}}
	r.busyWaits.retry(pool, "cleanup/"+deletion.String(), deletion, 1)
	if _, err := r.replayStop(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	select {
	case e := <-r.cleanupWake:
		if e.Object.GetName() != deletion.Name {
			t.Fatalf("woke %s", e.Object.GetName())
		}
	default:
		t.Fatal("replay released its slot without waking the queued deletion")
	}
}

func TestStopReplayWatchFollowsAvailability(t *testing.T) {
	host := func(ready condition.Condition) *runtimev1alpha1.Host {
		h := &runtimev1alpha1.Host{HostID: testHeartbeatHostID}
		h.Status.SetConditions(ready)
		return h
	}
	down := host(condition.UnknownCondition(condition.TypeReady, "Reconcile", "not reporting"))
	up := host(condition.ReadyCondition(condition.TypeReady))
	if !hostAvailabilityChanged.Update(event.UpdateEvent{ObjectOld: down, ObjectNew: up}) {
		t.Fatal("a host becoming available did not replay its stops")
	}
	if hostAvailabilityChanged.Update(event.UpdateEvent{ObjectOld: up, ObjectNew: up.DeepCopy()}) {
		t.Fatal("a heartbeat with no change replayed stops")
	}
}

func TestStopReplayWaitsForConcurrentStart(t *testing.T) {
	host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Name: "serial-stop-host", Namespace: testNamespace}, HostID: testHeartbeatHostID}
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	w := placedWorkload()
	w.Namespace = testTenant
	c := newWorkloadClient(t, host, w)
	bus := &mockBus{reply: stopReplayReply(t, string(w.UID), runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING)}
	r := &WorkloadReconciler{Client: c, Bus: bus, OperatorNamespace: testNamespace}
	if err := r.recordPendingStop(t.Context(), w); err != nil {
		t.Fatal(err)
	}
	records := pendingStopRecords(t, r)
	if len(records) != 1 {
		t.Fatalf("records: %+v", records)
	}
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(&records[0])}

	release, _ := r.stopLocks.acquire(records[0].Name, 1)
	if result, err := r.replayStop(t.Context(), req); err != nil || result.RequeueAfter == 0 || len(bus.requests) != 0 {
		t.Fatalf("replay overlapped a start: %+v %v", result, err)
	}
	release()

	// An assigned HostID alone does not establish that a new start ran.
	// Placement must still wait for this pending stop to be confirmed.
	if err := r.waitForPendingStop(t.Context(), w); !condition.IsStatusUnknown(err) {
		t.Fatalf("placement bypassed its pending stop: %v", err)
	}
	if _, err := r.replayStop(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if len(bus.requests) != 1 || len(pendingStopRecords(t, r)) != 0 {
		t.Fatal("pending stop was not confirmed")
	}
}

func TestReplayWaitsOutAStalledHost(t *testing.T) {
	host, stop := replayFixture()
	bus := &mockBus{err: errors.New("nats: timeout")}
	r := &WorkloadReconciler{Client: newWorkloadClient(t, host, stop), Bus: bus, OperatorNamespace: testNamespace}
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(stop)}
	if _, err := r.replayStop(t.Context(), req); err == nil || !r.cleanupStalls.stalled(testHeartbeatHostID) {
		t.Fatalf("an unanswered replay did not stall the host: %v", err)
	}
	sent := len(bus.requests)
	if result, err := r.replayStop(t.Context(), req); err != nil || result.RequeueAfter == 0 || len(bus.requests) != sent {
		t.Fatalf("replay on a stalled host: result=%+v err=%v", result, err)
	}
	bus.err, bus.reply = nil, stopReplayReply(t, string(testWorkloadUID), runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND)
	r.cleanupStalls.answered(testHeartbeatHostID)
	if _, err := r.replayStop(t.Context(), req); err != nil || len(pendingStopRecords(t, r)) != 0 {
		t.Fatalf("replay after the stall: %v", err)
	}
}

func TestReplayWaitsWithoutReadingPastTheCache(t *testing.T) {
	host, stop := replayFixture()
	c := newWorkloadClient(t, host, stop)
	api := &countingReader{Reader: c}
	bus := &mockBus{reply: stopReplayReply(t, string(testWorkloadUID), runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND)}
	r := &WorkloadReconciler{Client: c, APIReader: api, Bus: bus, OperatorNamespace: testNamespace, HostConcurrency: 1}
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(stop)}
	waits := func(reason string) reconcile.Result {
		t.Helper()
		result, err := r.replayStop(t.Context(), req)
		if err != nil || result.RequeueAfter == 0 || api.gets != 0 || len(bus.requests) != 0 {
			t.Fatalf("%s: result=%+v err=%v uncached reads=%d stops=%d", reason, result, err, api.gets, len(bus.requests))
		}
		return result
	}

	r.cleanupStalls.failed(testHeartbeatHostID)
	waits("stalled host")
	r.cleanupStalls.answered(testHeartbeatHostID)

	release, _ := r.cleanupSlots.acquire(testHeartbeatHostID, 1)
	waits("busy host")
	release()

	if err := c.Get(t.Context(), client.ObjectKeyFromObject(host), host); err != nil {
		t.Fatal(err)
	}
	host.Status.SetConditions(condition.UnknownCondition(condition.TypeReady, "Reconcile", "not reporting"))
	if err := c.Update(t.Context(), host); err != nil {
		t.Fatal(err)
	}
	if result := waits("host not reporting"); result.RequeueAfter != workloadReconcileInterval {
		t.Fatalf("host not reporting: %+v", result)
	}
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	if err := c.Update(t.Context(), host); err != nil {
		t.Fatal(err)
	}

	// The stop itself still follows a read past the cache.
	if _, err := r.replayStop(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if api.gets != 1 || len(bus.requests) != 1 || len(pendingStopRecords(t, r)) != 0 {
		t.Fatalf("replay: uncached reads=%d stops=%d", api.gets, len(bus.requests))
	}
}

func TestReplayReadsPastACacheMiss(t *testing.T) {
	host, stop := replayFixture()
	bus := &mockBus{reply: stopReplayReply(t, string(testWorkloadUID), runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND)}
	r := &WorkloadReconciler{Client: newWorkloadClient(t, host), APIReader: newWorkloadClient(t, stop),
		Bus: bus, OperatorNamespace: testNamespace}
	if _, err := r.replayStop(t.Context(), reconcile.Request{NamespacedName: client.ObjectKeyFromObject(stop)}); err != nil {
		t.Fatal(err)
	}
	if len(bus.requests) != 1 {
		t.Fatal("a record the cache had not seen was not replayed")
	}
}

func TestReplayRefusesARecordThatChangedHost(t *testing.T) {
	host, stop := replayFixture()
	moved := pendingStopRecord(stop.Name, "another-host", string(testWorkloadUID))
	bus := &mockBus{reply: stopReplayReply(t, string(testWorkloadUID), runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND)}
	r := &WorkloadReconciler{Client: newWorkloadClient(t, host, stop), APIReader: newWorkloadClient(t, moved),
		Bus: bus, OperatorNamespace: testNamespace}
	result, err := r.replayStop(t.Context(), reconcile.Request{NamespacedName: client.ObjectKeyFromObject(stop)})
	if err != nil || result.RequeueAfter == 0 || len(bus.requests) != 0 {
		t.Fatalf("a stop went to the cached host: result=%+v err=%v stops=%d", result, err, len(bus.requests))
	}
}
