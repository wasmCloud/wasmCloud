package runtime

import (
	"context"
	"strings"
	"sync"
	"time"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	"k8s.io/apimachinery/pkg/util/wait"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
)

const (
	DefaultWorkloadConcurrency = 8
	DefaultCleanupConcurrency  = 16
	DefaultHostConcurrency     = 2
	DefaultReplicaBatchSize    = 64
	DefaultReplicaConcurrency  = 8
	busyRetry                  = 250 * time.Millisecond
	// busyRetryMax caps the backoff for requests waiting on a host's slots.
	// A released slot wakes the next waiter directly, so this is only the
	// fallback for a wake-up that was dropped, and a deep backlog (a start
	// holds its slot up to a minute) does not spin through the queue.
	busyRetryMax = 30 * time.Second
	// slotWakeBuffer bounds wake-ups not yet taken by the queue. A full buffer
	// drops the wake-up; the waiter's own requeue still runs.
	slotWakeBuffer = 1024
)

// busyBackoff spaces out retries for requests that found no free slot. The
// delay grows with how many requests wait on the same host, not with how long
// one request has waited, so newly queued requests do not outrun old ones.
type busyBackoff struct {
	mu            sync.Mutex
	waiting       map[string]map[string]waiter
	hostOf        map[string]string
	lastNamespace map[string]string
}

type waiter struct {
	req   reconcile.Request
	since time.Time
}

// retry records key as waiting on host, a slot pool, and returns its requeue.
// limit is the pool's slot count; key should be unique per queue.
func (b *busyBackoff) retry(host, key string, req reconcile.Request, limit int) reconcile.Result {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.waiting == nil {
		b.waiting = make(map[string]map[string]waiter)
		b.hostOf = make(map[string]string)
	}
	if previous, ok := b.hostOf[key]; ok && previous != host {
		b.forget(key)
	}
	if b.waiting[host] == nil {
		b.waiting[host] = make(map[string]waiter)
	}
	since := time.Now()
	if w, ok := b.waiting[host][key]; ok {
		since = w.since
	}
	b.waiting[host][key] = waiter{req: req, since: since}
	b.hostOf[key] = host
	// Each round frees about limit slots; spread the waiters over the rounds
	// ahead of them.
	rounds := (len(b.waiting[host]) + limit - 1) / max(1, limit)
	return reconcile.Result{RequeueAfter: jittered(min(busyRetry*time.Duration(rounds), busyRetryMax))}
}

// jittered adds up to 50% so a backlog does not wake in lockstep.
func jittered(delay time.Duration) time.Duration {
	return wait.Jitter(delay, 0.5)
}

// next selects a request to wake when a slot is released. Start waiters stay
// registered until admission; the other pools remove their oldest waiter.
func (b *busyBackoff) next(host string) (string, waiter, bool) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if strings.HasPrefix(host, "start/") {
		// Starts retain their place until admission, so another retry cannot
		// take the released slot before the selected namespace wakes up.
		return b.firstStart(host)
	}
	var (
		oldest string
		found  waiter
	)
	for key, w := range b.waiting[host] {
		if oldest == "" || w.since.Before(found.since) {
			oldest, found = key, w
		}
	}
	if oldest == "" {
		return "", waiter{}, false
	}
	b.forget(oldest)
	return oldest, found, true
}

// firstStart chooses the next namespace in lexical rotation, then its oldest
// request. The caller holds mu. Rotation is independent for every shared host.
func (b *busyBackoff) firstStart(host string) (string, waiter, bool) {
	last := b.lastNamespace[host]
	var key string
	var first waiter
	for candidate, w := range b.waiting[host] {
		ns, chosen := w.req.Namespace, first.req.Namespace
		after, chosenAfter := ns > last, chosen > last
		if key == "" || (after && !chosenAfter) ||
			(after == chosenAfter && ns < chosen) ||
			(ns == chosen && (w.since.Before(first.since) || (w.since.Equal(first.since) && candidate < key))) {
			key, first = candidate, w
		}
	}
	return key, first, key != ""
}

func (r *WorkloadReconciler) acquireStart(host, pool, key string, req reconcile.Request) (func(), reconcile.Result, bool) {
	result := r.busyWaits.retry(pool, key, req, r.hostConcurrency())
	b := &r.busyWaits
	b.mu.Lock()
	defer b.mu.Unlock()
	first, _, _ := b.firstStart(pool)
	if first != key {
		return nil, result, false
	}
	release, ok := r.startSlots.acquire(host, r.hostConcurrency())
	if !ok {
		return nil, result, false
	}
	b.forget(key)
	if b.lastNamespace == nil {
		b.lastNamespace = make(map[string]string)
	}
	b.lastNamespace[pool] = req.Namespace
	return func() {
		release()
		b.mu.Lock()
		if len(b.waiting[pool]) == 0 {
			delete(b.lastNamespace, pool)
		}
		b.mu.Unlock()
	}, reconcile.Result{}, true
}

// restore puts back a waiter next removed but could not wake, keeping when it
// started waiting so it does not lose its place to later arrivals.
func (b *busyBackoff) restore(host, key string, w waiter) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.waiting == nil {
		b.waiting = make(map[string]map[string]waiter)
	}
	if b.hostOf == nil {
		b.hostOf = make(map[string]string)
	}
	if current, ok := b.waiting[host][key]; ok && current.since.Before(w.since) {
		return
	}
	if prev, ok := b.hostOf[key]; ok && prev != host {
		// It has since moved to another host; that wait is the current one.
		return
	}
	if b.waiting[host] == nil {
		b.waiting[host] = make(map[string]waiter)
	}
	b.waiting[host][key] = w
	b.hostOf[key] = host
}

// done removes key from the waiters once it ran or no longer needs a slot.
func (b *busyBackoff) done(key string) {
	b.mu.Lock()
	defer b.mu.Unlock()
	b.forget(key)
}

func (b *busyBackoff) forget(key string) {
	host, ok := b.hostOf[key]
	if !ok {
		return
	}
	delete(b.hostOf, key)
	delete(b.waiting[host], key)
	if len(b.waiting[host]) == 0 {
		delete(b.waiting, host)
		delete(b.lastNamespace, host)
	}
}

// stalledVerdictKey carries withHostBudget's decision on a stalled host to
// finalize, so a cleanup looks the host up once.
type stalledVerdictKey struct{}

func (r *WorkloadReconciler) hostConcurrency() int {
	if r.HostConcurrency > 0 {
		return r.HostConcurrency
	}
	return DefaultHostConcurrency
}

// hostSlots never waits while holding a controller worker. Empty entries are
// removed as soon as their last operation finishes.
type hostSlots struct {
	mu     sync.Mutex
	active map[string]int
}

func (s *hostSlots) acquire(host string, limit int) (func(), bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.active == nil {
		s.active = make(map[string]int)
	}
	if s.active[host] >= limit {
		return nil, false
	}
	s.active[host]++
	return func() {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.active[host]--
		if s.active[host] == 0 {
			delete(s.active, host)
		}
	}, true
}

func (r *WorkloadReconciler) withHostBudget(next reconcile.Reconciler, cleanup bool) reconcile.Reconciler {
	return reconcile.Func(func(ctx context.Context, req reconcile.Request) (reconcile.Result, error) {
		queue := "live/"
		if cleanup {
			queue = "cleanup/"
		} else if ctx.Value(startWorkerKey{}) == true {
			queue = "start/"
		}
		key := queue + req.String()
		// Read the object before taking its slot: a request this queue would
		// drop must not wait behind the other queue's hold on the object.
		workload := &runtimev1alpha1.Workload{}
		if err := r.Get(ctx, req.NamespacedName, workload); err != nil {
			r.busyWaits.done(key)
			return reconcile.Result{}, client.IgnoreNotFound(err)
		}
		if cleanup == workload.DeletionTimestamp.IsZero() {
			r.busyWaits.done(key)
			return reconcile.Result{}, nil
		}
		if !cleanup && r.startWake != nil && needsStart(workload) != (ctx.Value(startWorkerKey{}) == true) {
			r.busyWaits.done(key)
			return reconcile.Result{}, nil
		}
		releaseObject, ok := r.objectSlots.acquire(req.String(), 1)
		if !ok {
			// There is only one holder and no queue of object waiters to spread.
			return reconcile.Result{RequeueAfter: jittered(busyRetry)}, nil
		}
		defer releaseObject()
		host := workload.Status.HostID
		if host == "" {
			r.busyWaits.done(key)
			return next.Reconcile(ctx, req)
		}
		slots, pool := &r.liveSlots, host
		switch {
		case cleanup:
			slots, pool = &r.cleanupSlots, "cleanup/"+host
		case workload.Status.WorkloadID == "" &&
			(r.startWake == nil || ctx.Value(startWorkerKey{}) == true):
			// A pass that may send a Start can hold its slot for the whole
			// start timeout. Starts get their own slots so they cannot keep
			// Sync polling and eviction for the host's other Workloads waiting.
			slots, pool = &r.startSlots, "start/"+host
		}
		var release func()
		var retry reconcile.Result
		if slots == &r.startSlots && r.AllowSharedHosts {
			release, retry, ok = r.acquireStart(host, pool, key, req)
		} else {
			release, ok = slots.acquire(host, r.hostConcurrency())
			if !ok {
				retry = r.busyWaits.retry(pool, key, req, r.hostConcurrency())
			}
		}
		if !ok {
			return retry, nil
		}
		defer func() {
			release()
			r.wakeWaiter(pool, cleanup)
		}()
		r.busyWaits.done(key)
		if slots == &r.startSlots && r.AllowSharedHosts {
			// Several releases can coalesce into one wake for the same waiter.
			// Chain admissions so any other free slots can also be filled.
			r.wakeWaiter(pool, false)
		}
		if cleanup && r.cleanupStalls.stalled(host) {
			// An unavailable host's stops transfer to durable replay records
			// without another timeout. A Ready host retains its finalizers.
			giveUp, err := r.stalledCleanupGivesUp(ctx, workload)
			if err != nil {
				return reconcile.Result{}, err
			}
			if !giveUp {
				return reconcile.Result{RequeueAfter: workloadEvictionStopTimeout}, nil
			}
			ctx = context.WithValue(ctx, stalledVerdictKey{}, true)
		}
		if slots == &r.startSlots {
			ctx = context.WithValue(ctx, startBudgetKey{}, host)
		}
		return next.Reconcile(ctx, req)
	})
}

// wakeWaiter queues the selected waiter now instead of waiting for its backoff.
func (r *WorkloadReconciler) wakeWaiter(pool string, cleanup bool) {
	wake := r.liveWake
	if cleanup {
		wake = r.cleanupWake
	} else if strings.HasPrefix(pool, "start/") && r.startWake != nil {
		wake = r.startWake
	}
	if wake == nil {
		return
	}
	key, waiting, ok := r.busyWaits.next(pool)
	if !ok {
		return
	}
	w := &runtimev1alpha1.Workload{}
	w.Name, w.Namespace = waiting.req.Name, waiting.req.Namespace
	select {
	case wake <- event.GenericEvent{Object: w}:
	default:
		// The wake buffer is full; the waiter falls back to its requeue and
		// keeps its place for the next released slot. Start waiters were not
		// removed; restoring one could resurrect an already admitted request.
		if !strings.HasPrefix(pool, "start/") {
			r.busyWaits.restore(pool, key, waiting)
		}
	}
}
