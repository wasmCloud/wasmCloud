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
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
)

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
			if result, err := r.replayStop(t.Context(), replayReq); err != nil || result.RequeueAfter == 0 || len(replayBus.requests) != 0 {
				t.Fatalf("missing host replay: result=%+v err=%v", result, err)
			}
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
