package runtime

import (
	"errors"
	"testing"
	"testing/synctest"
	"time"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
)

func TestLongPartitionPreservesStopUntilHostAnswers(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		record := legacyPendingStopRecord(placedWorkload())
		record.CreationTimestamp = metav1.NewTime(time.Now().Add(-48 * time.Hour))
		bus := &mockBus{err: errors.New("host still partitioned")}
		r := &WorkloadReconciler{Client: newWorkloadClient(t, record), Bus: bus, OperatorNamespace: testNamespace}
		req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(record)}
		if result, err := r.replayStop(t.Context(), req); err != nil || result.RequeueAfter != pendingStopGoneHostInterval {
			t.Fatalf("partitioned replay: %+v %v", result, err)
		}
		if len(pendingStopRecords(t, r)) != 1 {
			t.Fatal("a long partition discarded the unconfirmed stop")
		}
		// Control can return before the host is allowed to register again.
		time.Sleep(pendingStopGoneHostInterval)
		bus.err = nil
		bus.reply = stopReplayReply(t, testWorkloadUID, runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING)
		if _, err := r.replayStop(t.Context(), req); err != nil {
			t.Fatal(err)
		}
		if len(bus.requests) != 2 || len(pendingStopRecords(t, r)) != 0 {
			t.Fatal("missing host's stop was not retried and confirmed")
		}
	})
}

func TestRetiringRunningPodPreservesStopUntilHostAnswers(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		pod := terminatingPod("10.1.2.3", time.Now(), 30)
		pod.Status.Phase = corev1.PodRunning
		host := hostAt("partitioned-host", pod.Status.PodIP, time.Now().Add(-time.Minute))
		host.HostID = testHeartbeatHostID
		c := hostPodClientBuilder(t, pod, host).Build()
		retired := &RetiredHosts{}
		pods := &HostPodReconciler{Client: c, apiReader: c, OperatorNamespace: testNamespace, RetiredHosts: retired}
		if err := pods.deleteHostForPod(t.Context(), pod); err != nil {
			t.Fatal(err)
		}
		if !retired.contains(host.HostID) {
			t.Fatal("terminating Pod did not retire its host")
		}
		if err := c.Get(t.Context(), client.ObjectKeyFromObject(pod), pod); err != nil || pod.Status.Phase != corev1.PodRunning {
			t.Fatalf("Pod stopped before cleanup could be exercised: %v", err)
		}
		bus := &mockBus{err: errors.New("node has not received pod deletion")}
		r := &WorkloadReconciler{Client: c, Bus: bus, OperatorNamespace: testNamespace, RetiredHosts: retired}
		w := placedWorkload()
		w.Namespace = testTenant
		if err := r.finalize(t.Context(), w); err != nil {
			t.Fatal(err)
		}
		records := pendingStopRecords(t, r)
		if len(records) != 1 {
			t.Fatal("retirement dropped the still-running host's stop")
		}
		req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(&records[0])}
		if result, err := r.replayStop(t.Context(), req); err != nil || (result.RequeueAfter <= 0 || result.RequeueAfter > pendingStopGoneHostInterval) {
			t.Fatalf("unreachable retired host: %+v %v", result, err)
		}
		if len(pendingStopRecords(t, r)) != 1 {
			t.Fatal("replay discarded the retired host's unconfirmed stop")
		}
		time.Sleep(pendingStopGoneHostInterval)
		bus.err = nil
		bus.reply = stopReplayReply(t, string(w.UID), runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND)
		if _, err := r.replayStop(t.Context(), req); err != nil || len(pendingStopRecords(t, r)) != 0 {
			t.Fatalf("retired host's confirmed stop: %v", err)
		}
	})
}

func TestReplacementStartWaitsForEvictionStop(t *testing.T) {
	r, w, bus := placementFixture(t)
	w.Spec.HostID = w.Status.HostID
	w.Status.WorkloadID = string(w.UID)
	w.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadConditionConfig))
	if err := r.Create(t.Context(), w); err != nil {
		t.Fatal(err)
	}
	host, err := r.lookupHostByID(t.Context(), w.Status.HostID)
	if err != nil || host == nil {
		t.Fatalf("host lookup: %v", err)
	}
	host.Environment = otherTenant
	host.Status.SetConditions(condition.ErrorCondition(condition.TypeReady, "Partitioned", errors.New("not reporting")))
	if err := r.Update(t.Context(), host); err != nil {
		t.Fatal(err)
	}
	bus.err = errors.New("host partitioned")
	if err := r.evictOutsideEnvironment(t.Context(), w); !condition.IsStatusUnknown(err) {
		t.Fatalf("eviction: %v", err)
	}
	records := pendingStopRecords(t, r)
	if len(records) != 1 || w.Status.HostID != "" {
		t.Fatal("eviction did not preserve the old stop and clear placement")
	}
	if err := r.Status().Update(t.Context(), w); err != nil {
		t.Fatal(err)
	}

	// Roll back shared-host restrictions while the same host process returns.
	r.AllowSharedHosts = true
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	if err := r.Update(t.Context(), host); err != nil {
		t.Fatal(err)
	}
	if err := r.reconcileHostSelection(t.Context(), w); !errors.Is(err, condition.ErrSkipReconciliation()) {
		t.Fatalf("host selection: %v", err)
	}
	if err := r.Status().Update(t.Context(), w); err != nil {
		t.Fatal(err)
	}
	bus.err = nil
	bus.requests = nil
	var order []string
	bus.respond = func(msg *wasmbus.Message) (*wasmbus.Message, error) {
		order = append(order, msg.Subject)
		if msg.Subject == startSubject {
			return startReply(t, string(w.UID), runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING, ""), nil
		}
		return stopReplayReply(t, string(w.UID), runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING), nil
	}
	if err := r.reconcilePlacement(t.Context(), w); !condition.IsStatusUnknown(err) || len(order) != 0 {
		t.Fatalf("start bypassed its pending stop: %v, RPCs=%v", err, order)
	}
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(&records[0])}
	if _, err := r.replayStop(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if err := r.reconcilePlacement(t.Context(), w); !errors.Is(err, condition.ErrSkipReconciliation()) {
		t.Fatalf("placement after confirmed stop: %v", err)
	}
	if _, err := r.replayStop(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if len(order) != 2 || order[0] != "runtime.host."+host.HostID+".workload.stop" || order[1] != startSubject {
		t.Fatalf("old stop overlapped the new placement: %v", order)
	}
}

func TestPendingStopGateReadsPastCacheMiss(t *testing.T) {
	r, w, bus := placementFixture(t)
	w.Spec.HostID = w.Status.HostID
	if err := r.Create(t.Context(), w); err != nil {
		t.Fatal(err)
	}
	record := legacyPendingStopRecord(w)
	r.APIReader = newWorkloadClient(t, w.DeepCopy(), record)
	if err := r.reconcilePlacement(t.Context(), w); !condition.IsStatusUnknown(err) || len(bus.requests) != 0 {
		t.Fatalf("cache miss allowed a start over a durable stop: %v, RPCs=%d", err, len(bus.requests))
	}
}

func TestStopReplayIgnoresDeletedCachedRecord(t *testing.T) {
	w := placedWorkload()
	host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Name: "recovered", Namespace: testNamespace}, HostID: w.Status.HostID}
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	// Records from earlier versions have no Workload name or namespace.
	record := legacyPendingStopRecord(w)
	bus := &mockBus{reply: stopReplayReply(t, string(w.UID), runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING)}
	r := &WorkloadReconciler{Client: newWorkloadClient(t, w, host, record), APIReader: newWorkloadClient(t, w.DeepCopy()),
		Bus: bus, OperatorNamespace: testNamespace}
	if _, err := r.replayStop(t.Context(), reconcile.Request{NamespacedName: client.ObjectKeyFromObject(record)}); err != nil {
		t.Fatal(err)
	}
	if len(bus.requests) != 0 {
		t.Fatal("stale cached stop was sent after its durable record was deleted")
	}
}

func TestDeletingHostReplaysStopAfterOperatorRestart(t *testing.T) {
	now := metav1.Now()
	host := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: "draining", Namespace: testNamespace, DeletionTimestamp: &now,
			Finalizers: []string{hostFinalizerName}},
		HostID: testHeartbeatHostID,
	}
	bus := &mockBus{reply: stopReplayReply(t, testWorkloadUID, runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND)}
	r := &WorkloadReconciler{Client: newWorkloadClient(t, host), Bus: bus, OperatorNamespace: testNamespace}
	w := placedWorkload()
	if err := r.recordPendingStop(t.Context(), w); err != nil {
		t.Fatal(err)
	}
	records := pendingStopRecords(t, r)
	if len(records) != 1 {
		t.Fatal("missing deletion stop")
	}
	if _, err := r.replayStop(t.Context(), reconcile.Request{NamespacedName: client.ObjectKeyFromObject(&records[0])}); err != nil {
		t.Fatal(err)
	}
	if len(bus.requests) != 1 || len(pendingStopRecords(t, r)) != 0 {
		t.Fatal("draining host could not confirm its stop without retirement memory")
	}
}

func TestPendingStopRecordAcceptsLegacyMetadata(t *testing.T) {
	w := placedWorkload()
	w.Namespace = testTenant
	record := legacyPendingStopRecord(w)
	r := &WorkloadReconciler{Client: newWorkloadClient(t, record), OperatorNamespace: testNamespace}
	if err := r.recordPendingStop(t.Context(), w); err != nil {
		t.Fatalf("legacy stop record blocked retry: %v", err)
	}
	if len(pendingStopRecords(t, r)) != 1 {
		t.Fatal("retry lost or duplicated the legacy stop")
	}
}

func TestConfirmedStopWakesPendingPlacement(t *testing.T) {
	w := placedWorkload()
	w.Namespace = testTenant
	host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Name: "recovered", Namespace: testNamespace}, HostID: w.Status.HostID}
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	r := &WorkloadReconciler{Client: newWorkloadClient(t, host), OperatorNamespace: testNamespace,
		Bus:       &mockBus{reply: stopReplayReply(t, string(w.UID), runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING)},
		startWake: make(chan event.GenericEvent, 1)}
	if err := r.recordPendingStop(t.Context(), w); err != nil {
		t.Fatal(err)
	}
	records := pendingStopRecords(t, r)
	if len(records) != 1 {
		t.Fatal("missing stop record")
	}
	if _, err := r.replayStop(t.Context(), reconcile.Request{NamespacedName: client.ObjectKeyFromObject(&records[0])}); err != nil {
		t.Fatal(err)
	}
	select {
	case wake := <-r.startWake:
		if client.ObjectKeyFromObject(wake.Object) != client.ObjectKeyFromObject(w) {
			t.Fatalf("woke the wrong workload: %s", client.ObjectKeyFromObject(wake.Object))
		}
	default:
		t.Fatal("confirmed stop did not wake its waiting placement")
	}
}
