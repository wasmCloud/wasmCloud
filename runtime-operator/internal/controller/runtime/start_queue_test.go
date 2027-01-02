package runtime

import (
	"context"
	"fmt"
	"testing"
	"time"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/util/workqueue"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
)

func startRequest(namespace, name string) reconcile.Request {
	return reconcile.Request{NamespacedName: types.NamespacedName{Namespace: namespace, Name: name}}
}

func TestStartQueueRotatesNamespacesDespiteTenantBacklog(t *testing.T) {
	q := newStartQueue("", workqueue.DefaultTypedControllerRateLimiter[reconcile.Request]())
	defer q.ShutDown()
	for i := range 100 {
		q.Add(startRequest(testTenant, fmt.Sprint(i)))
	}
	q.Add(startRequest(otherTenant, "0"))
	q.Add(startRequest(otherTenant, "1"))
	q.Add(startRequest("tenant-c", "0"))
	for _, want := range []reconcile.Request{
		startRequest(testTenant, "0"), startRequest(otherTenant, "0"), startRequest("tenant-c", "0"),
		startRequest(testTenant, "1"), startRequest(otherTenant, "1"), startRequest(testTenant, "2"),
	} {
		got, shutdown := q.Get()
		if shutdown || got != want {
			t.Fatalf("got %v (shutdown=%v), want %v", got, shutdown, want)
		}
		q.Done(got)
	}
}

func TestSharedHostStartAdmissionRotatesAndPreventsBarging(t *testing.T) {
	r := &WorkloadReconciler{HostConcurrency: 1}
	const host, pool = "shared", "start/shared"
	acquire := func(namespace, name string, want bool) func() {
		t.Helper()
		req := startRequest(namespace, name)
		release, retry, ok := r.acquireStart(host, pool, req.String(), req)
		if ok != want || (!ok && retry.RequeueAfter == 0) {
			t.Fatalf("admission for %s: ok=%v retry=%v, want %v", req, ok, retry, want)
		}
		return release
	}
	release := acquire(testTenant, "running", true)
	acquire(testTenant, "oldest", false)
	acquire(testTenant, "later", false)
	acquire(otherTenant, "first", false)
	acquire(otherTenant, "second", false)
	// Other hosts have independent slots and namespace rotation.
	req := startRequest(testTenant, "elsewhere")
	otherRelease, _, ok := r.acquireStart("other", "start/other", req.String(), req)
	if !ok {
		t.Fatal("one shared host blocked another host")
	}
	otherRelease()
	release()
	// A retry from the tenant that last ran cannot take the released slot.
	acquire(testTenant, "oldest", false)
	key, _, _ := r.busyWaits.next(pool)
	if key != startRequest(otherTenant, "first").String() {
		t.Fatalf("woke %s instead of the next namespace", key)
	}
	acquire(testTenant, "later", false)
	release = acquire(otherTenant, "first", true)
	release()
	acquire(otherTenant, "second", false)
	acquire(testTenant, "later", false)
	release = acquire(testTenant, "oldest", true)
	release()
	// Deleting the selected waiter must unblock the remaining namespace.
	r.busyWaits.done(startRequest(otherTenant, "second").String())
	release = acquire(testTenant, "later", true)
	release()
	if len(r.busyWaits.waiting) != 0 || len(r.busyWaits.hostOf) != 0 {
		t.Fatal("completed start admissions leaked waiters")
	}
	// Rotation survives a short gap between bursts, then is pruned.
	if r.busyWaits.rotation[pool].namespace != testTenant {
		t.Fatal("rotation was reset as soon as the waiters drained")
	}
	r.busyWaits.pruneRotation(time.Now().Add(startRotationTTL))
	if len(r.busyWaits.rotation) != 0 {
		t.Fatal("idle hosts' namespace history was not pruned")
	}
}

func TestLivePassPersistsHostSelectionWithoutSendingStart(t *testing.T) {
	r, workload, bus := unplacedFixture(t)
	workload.Spec.HostID = testHeartbeatHostID
	if err := r.Create(t.Context(), workload); err != nil {
		t.Fatal(err)
	}
	r.startWake = make(chan event.GenericEvent, 1)
	pipeline := r.newReconciler()
	live := r.routeStarts(r.withHostBudget(pipeline, false), false)
	start := r.routeStarts(r.withHostBudget(pipeline, false), true)
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(workload)}
	for range 4 {
		if _, err := live.Reconcile(t.Context(), req); err != nil {
			t.Fatal(err)
		}
	}
	if err := r.Get(t.Context(), req.NamespacedName, workload); err != nil {
		t.Fatal(err)
	}
	if workload.Status.HostID != testHeartbeatHostID || len(bus.requests) != 0 {
		t.Fatalf("live pass did not isolate start: status=%+v RPCs=%d", workload.Status, len(bus.requests))
	}
	if owner := workload.Status.Owner; owner == nil || owner.UID != workload.UID {
		t.Fatalf("live pass must persist the owner with the host: owner=%+v", owner)
	}
	var durable *runtimev1alpha1.WorkloadOwner
	reply := bus.reply
	bus.respond = func(*wasmbus.Message) (*wasmbus.Message, error) {
		stored := &runtimev1alpha1.Workload{}
		if err := r.Get(t.Context(), req.NamespacedName, stored); err != nil {
			return nil, err
		}
		durable = stored.Status.Owner
		return reply, nil
	}
	if _, err := start.Reconcile(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if len(bus.requests) != 1 || bus.requests[0].Subject != startSubject {
		t.Fatalf("the first start pass must send the start: sent %v", bus.requests)
	}
	if durable == nil || durable.UID != workload.UID {
		t.Fatalf("the owner must be stored before the start is sent: owner=%+v", durable)
	}
}

// A Workload that already had a host when its owner was not yet recorded,
// as after an upgrade, is still given one before any start is sent.
func TestStartPassRecordsAMissingOwnerBeforeSendingStart(t *testing.T) {
	r, workload, bus := unplacedFixture(t)
	workload.Spec.HostID = testHeartbeatHostID
	if err := r.Create(t.Context(), workload); err != nil {
		t.Fatal(err)
	}
	r.startWake = make(chan event.GenericEvent, 1)
	pipeline := r.newReconciler()
	live := r.routeStarts(r.withHostBudget(pipeline, false), false)
	start := r.routeStarts(r.withHostBudget(pipeline, false), true)
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(workload)}
	for range 4 {
		if _, err := live.Reconcile(t.Context(), req); err != nil {
			t.Fatal(err)
		}
	}
	if err := r.Get(t.Context(), req.NamespacedName, workload); err != nil {
		t.Fatal(err)
	}
	workload.Status.Owner = nil
	if err := r.Status().Update(t.Context(), workload); err != nil {
		t.Fatal(err)
	}
	if _, err := start.Reconcile(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if err := r.Get(t.Context(), req.NamespacedName, workload); err != nil {
		t.Fatal(err)
	}
	if owner := workload.Status.Owner; owner == nil || owner.UID != workload.UID || len(bus.requests) != 0 {
		t.Fatalf("start worker must persist the owner before sending an RPC: owner=%+v RPCs=%d", owner, len(bus.requests))
	}
	if _, err := start.Reconcile(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if len(bus.requests) != 1 || bus.requests[0].Subject != startSubject {
		t.Fatalf("start worker sent %v", bus.requests)
	}
}

func TestStartAdmissionWakesNextWaiterBeforeItsRPCFinishes(t *testing.T) {
	for _, shared := range []bool{true, false} {
		t.Run(fmt.Sprintf("shared=%t", shared), func(t *testing.T) {
			testStartAdmissionWakesNextWaiter(t, shared)
		})
	}
}

func testStartAdmissionWakesNextWaiter(t *testing.T, shared bool) {
	a, b := placedWorkload(), placedWorkload()
	a.Namespace, b.Namespace = testTenant, otherTenant
	a.Status.WorkloadID, b.Status.WorkloadID = "", ""
	r := &WorkloadReconciler{Client: newWorkloadClient(t, a, b), HostConcurrency: 2,
		AllowSharedHosts: shared, startWake: make(chan event.GenericEvent, 1)}
	pool := "start/" + a.Status.HostID
	for _, w := range []*runtimev1alpha1.Workload{a, b} {
		req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(w)}
		r.busyWaits.retry(pool, "start/"+req.String(), req, 2)
	}
	next := reconcile.Func(func(context.Context, reconcile.Request) (reconcile.Result, error) {
		select {
		case wake := <-r.startWake:
			if wake.Object.GetNamespace() != b.Namespace {
				t.Fatalf("woke namespace %s", wake.Object.GetNamespace())
			}
		default:
			t.Fatal("another free start slot stayed idle until the RPC finished")
		}
		return reconcile.Result{}, nil
	})
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(a)}
	if _, err := r.routeStarts(r.withHostBudget(next, false), true).Reconcile(t.Context(), req); err != nil {
		t.Fatal(err)
	}
}

func TestStartCannotUseAnotherHostsBudgetAfterCacheAdvances(t *testing.T) {
	r, workload, bus := placementFixture(t)
	workload.Spec.HostID = workload.Status.HostID
	recordOwner(t, r, workload)
	workload.Finalizers = []string{workloadFinalizerName}
	if err := r.Create(t.Context(), workload); err != nil {
		t.Fatal(err)
	}
	r.startWake = make(chan event.GenericEvent, 1)
	r.HostConcurrency, r.AllowSharedHosts = 1, true
	base := r.Client.(client.WithWatch)
	r.APIReader = base
	reads := 0
	r.Client = interceptor.NewClient(base, interceptor.Funcs{
		Get: func(ctx context.Context, c client.WithWatch, key client.ObjectKey, obj client.Object, opts ...client.GetOption) error {
			if err := c.Get(ctx, key, obj, opts...); err != nil {
				return err
			}
			if w, ok := obj.(*runtimev1alpha1.Workload); ok {
				reads++
				if reads == 1 {
					w.Status.HostID = "previous-host"
				}
			}
			return nil
		},
	})
	release, ok := r.startSlots.acquire(workload.Status.HostID, 1)
	if !ok {
		t.Fatal("cannot occupy the assigned host's start slot")
	}
	start := r.routeStarts(r.withHostBudget(r.newReconciler(), false), true)
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(workload)}
	if _, err := start.Reconcile(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	release()
	if len(bus.requests) != 0 {
		t.Fatal("sent a start using a slot reserved on the previous host")
	}
	if _, err := start.Reconcile(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if len(bus.requests) != 1 || bus.requests[0].Subject != startSubject {
		t.Fatal("did not retry with the current host's budget")
	}
}

func TestFreeStartSlotIsNotHeldForAnIdleHead(t *testing.T) {
	r := &WorkloadReconciler{HostConcurrency: 1, startWake: make(chan event.GenericEvent, 1)}
	const host, pool = "shared", "start/shared"
	head, other := startRequest(testTenant, "head"), startRequest(testTenant, "other")
	r.busyWaits.retry(pool, head.String(), head, 1)
	time.Sleep(time.Millisecond)
	r.startWake <- event.GenericEvent{} // the head's wake is dropped
	if _, _, ok := r.acquireStart(host, pool, other.String(), other); ok {
		t.Fatal("a later waiter took the slot while the head had no chance to claim it")
	}
	if w := r.busyWaits.waiting[pool][head.String()]; !w.woken.IsZero() {
		t.Fatal("a dropped wake was recorded as sent")
	}
	<-r.startWake
	if _, _, ok := r.acquireStart(host, pool, other.String(), other); ok {
		t.Fatal("a later waiter took the slot before the head was woken")
	}
	select {
	case e := <-r.startWake:
		if e.Object.GetName() != head.Name {
			t.Fatalf("woke %s instead of the head", e.Object.GetName())
		}
	default:
		t.Fatal("a free slot did not wake the idle head")
	}
	if _, _, ok := r.acquireStart(host, pool, other.String(), other); ok {
		t.Fatal("the woken head lost its slot inside the grace period")
	}
	r.busyWaits.markWoken(pool, head.String(), time.Now().Add(-startHeadGrace))
	release, _, ok := r.acquireStart(host, pool, other.String(), other)
	if !ok {
		t.Fatal("a free slot stayed idle after the woken head did not claim it")
	}
	release()
	if r.busyWaits.rotation[pool].namespace != "" {
		t.Fatal("the waiter that took the slot moved the woken head's turn")
	}
	if _, ok := r.busyWaits.waiting[pool][head.String()]; !ok {
		t.Fatal("the head lost its place to the waiter that took the slot")
	}
}

// startPipelines is the live and start controllers' view of one pipeline whose
// status writes are counted, with the Workload's host already selected.
func startPipelines(t *testing.T, r *WorkloadReconciler, workload *runtimev1alpha1.Workload) (live, start reconcile.Reconciler, statusWrites *int) {
	t.Helper()
	workload.Spec.HostID = testHeartbeatHostID
	if err := r.Create(t.Context(), workload); err != nil {
		t.Fatal(err)
	}
	statusWrites = new(int)
	r.Client = interceptor.NewClient(r.Client.(client.WithWatch), interceptor.Funcs{
		SubResourcePatch: func(ctx context.Context, c client.Client, subResource string, obj client.Object, patch client.Patch, opts ...client.SubResourcePatchOption) error {
			*statusWrites++
			return c.SubResource(subResource).Patch(ctx, obj, patch, opts...)
		},
	})
	r.startWake = make(chan event.GenericEvent, 1)
	pipeline := r.newReconciler()
	live = r.routeStarts(r.withHostBudget(pipeline, false), false)
	start = r.routeStarts(r.withHostBudget(pipeline, false), true)
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(workload)}
	for range 4 {
		if _, err := live.Reconcile(t.Context(), req); err != nil {
			t.Fatal(err)
		}
	}
	*statusWrites = 0
	return live, start, statusWrites
}

// The host answers a start with the status Sync would ask it for next, so the
// start pass records the placement and its readiness in one status write.
func TestStartPassRecordsReadinessWithThePlacement(t *testing.T) {
	r, workload, bus := unplacedFixture(t)
	_, start, statusWrites := startPipelines(t, r, workload)
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(workload)}
	if _, err := start.Reconcile(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if err := r.Get(t.Context(), req.NamespacedName, workload); err != nil {
		t.Fatal(err)
	}
	if workload.Status.WorkloadID != fixtureRuntimeID || !workload.Status.IsAvailable() {
		t.Fatalf("the start pass left the Workload unready: %+v", workload.Status)
	}
	if *statusWrites != 1 {
		t.Fatalf("the start pass wrote status %d times, want 1", *statusWrites)
	}
	if len(bus.requests) != 1 || bus.requests[0].Subject != startSubject {
		t.Fatalf("the start pass sent %d requests, want the start alone", len(bus.requests))
	}
}

// A start the host turned down says nothing of the workload it holds under
// that id, so Sync asks the host on the live pass as before.
func TestStartPassLeavesARefusedStartToSync(t *testing.T) {
	r, workload, bus := unplacedFixture(t)
	live, start, _ := startPipelines(t, r, workload)
	bus.respond = func(msg *wasmbus.Message) (*wasmbus.Message, error) {
		if msg.Subject == startSubject {
			return refusedReply(t, testWorkloadUID, "already started"), nil
		}
		return statusReply(t, testWorkloadUID, runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING, ""), nil
	}
	req := reconcile.Request{NamespacedName: client.ObjectKeyFromObject(workload)}
	if _, err := start.Reconcile(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if err := r.Get(t.Context(), req.NamespacedName, workload); err != nil {
		t.Fatal(err)
	}
	if workload.Status.WorkloadID != testWorkloadUID || workload.Status.IsAvailable() {
		t.Fatalf("a refused start was taken as the workload's status: %+v", workload.Status)
	}
	if _, err := live.Reconcile(t.Context(), req); err != nil {
		t.Fatal(err)
	}
	if err := r.Get(t.Context(), req.NamespacedName, workload); err != nil {
		t.Fatal(err)
	}
	if !workload.Status.IsAvailable() {
		t.Fatalf("the live pass did not sync the held workload: %+v", workload.Status)
	}
}
