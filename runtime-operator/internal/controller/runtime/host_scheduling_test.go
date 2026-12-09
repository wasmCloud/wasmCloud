package runtime

import (
	"context"
	"fmt"
	"sync"
	"testing"
	"time"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

func replicaOf(setUID types.UID, index int, hostID string) *runtimev1alpha1.Workload {
	workload := configuredWorkload()
	workload.Name = fmt.Sprintf("replica-%d", index)
	workload.UID = types.UID(workload.Name)
	set := &runtimev1alpha1.WorkloadReplicaSet{ObjectMeta: metav1.ObjectMeta{Name: "set", UID: setUID}}
	workload.OwnerReferences = []metav1.OwnerReference{*metav1.NewControllerRef(set, replicaSetKind)}
	workload.Status.HostID = hostID
	return workload
}

func replica(index int, hostID string) *runtimev1alpha1.Workload {
	return replicaOf(testReplicaSetUID, index, hostID)
}

func spreadReconciler(t *testing.T, objs ...client.Object) *WorkloadReconciler {
	t.Helper()
	return &WorkloadReconciler{
		Client:            schedulingClient(t, interceptor.Funcs{}, objs...),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
}

// Replicas placed before the cache shows any of their siblings' hosts still
// land on different hosts, since each pick is remembered.
func TestSpreadPlacesReplicasOnDifferentHosts(t *testing.T) {
	for range 20 {
		r := spreadReconciler(t, readyHost("a", ""), readyHost("b", ""), readyHost("c", ""))
		seen := map[string]bool{}
		for i := range 3 {
			host, err := r.findFreeHost(context.Background(), replica(i, ""))
			if err != nil {
				t.Fatalf("findFreeHost: %v", err)
			}
			if seen[host.HostID] {
				t.Fatalf("replica %d placed on %q, which already has a sibling", i, host.HostID)
			}
			seen[host.HostID] = true
		}
	}
}

// Replicas placed concurrently share hosts evenly.
func TestSpreadBalancesConcurrentPlacements(t *testing.T) {
	r := spreadReconciler(t, readyHost("a", ""), readyHost("b", ""), readyHost("c", ""))
	const replicas = 12

	var (
		mu     sync.Mutex
		counts = map[string]int{}
		wg     sync.WaitGroup
	)
	for i := range replicas {
		wg.Go(func() {
			host, err := r.findFreeHost(context.Background(), replica(i, ""))
			if err != nil {
				t.Errorf("findFreeHost: %v", err)
				return
			}
			mu.Lock()
			counts[host.HostID]++
			mu.Unlock()
		})
	}
	wg.Wait()

	for _, id := range []string{"a-id", "b-id", "c-id"} {
		if counts[id] != replicas/3 {
			t.Fatalf("placements per host = %v, want %d each", counts, replicas/3)
		}
	}
}

// Siblings the cache already shows placed count against their hosts; a
// terminating sibling and another set's replica do not.
func TestSpreadCountsPlacedSiblings(t *testing.T) {
	leaving := replica(1, "a-id")
	leaving.DeletionTimestamp = &metav1.Time{Time: time.Now()}
	leaving.Finalizers = []string{workloadFinalizerName}
	otherSet := replicaOf("other-replicaset", 2, "a-id")

	for range 20 {
		r := spreadReconciler(t,
			readyHost("a", ""), readyHost("b", ""),
			replica(0, "b-id"), leaving, otherSet,
		)
		host, err := r.findFreeHost(context.Background(), replica(3, ""))
		if err != nil {
			t.Fatalf("findFreeHost: %v", err)
		}
		if host.HostID != "a-id" {
			t.Fatalf("placed on %q, want a-id: its only sibling is terminating", host.HostID)
		}
	}
}

// A replica placed again does not count its own earlier pick.
func TestSpreadIgnoresOwnEarlierPick(t *testing.T) {
	r := spreadReconciler(t, readyHost("a", ""), readyHost("b", ""))
	workload := replica(0, "")

	first, err := r.findFreeHost(context.Background(), workload)
	if err != nil {
		t.Fatalf("findFreeHost: %v", err)
	}
	r.siblingPlacements.pick(testReplicaSetUID, "replica-1", nil,
		[]*runtimev1alpha1.Host{first}, time.Now())

	// first now holds the replica's earlier pick and its sibling's; the
	// other host holds none, so the replica moves there.
	second, err := r.findFreeHost(context.Background(), workload)
	if err != nil {
		t.Fatalf("findFreeHost: %v", err)
	}
	if second.HostID == first.HostID {
		t.Fatalf("placed again on %q, which has its sibling", second.HostID)
	}
}

// A sole candidate's pick is remembered, so a host that becomes schedulable
// before the cache shows that pick is preferred by the next replica.
func TestSpreadRemembersSoleCandidatePick(t *testing.T) {
	r := spreadReconciler(t, readyHost("a", ""))
	if _, err := r.findFreeHost(context.Background(), replica(0, "")); err != nil {
		t.Fatalf("findFreeHost: %v", err)
	}
	if err := r.Create(context.Background(), readyHost("b", "")); err != nil {
		t.Fatalf("create host: %v", err)
	}

	for range 20 {
		host, err := r.findFreeHost(context.Background(), replica(1, ""))
		if err != nil {
			t.Fatalf("findFreeHost: %v", err)
		}
		if host.HostID != "b-id" {
			t.Fatalf("placed on %q, want b-id: a holds the sole candidate's pick", host.HostID)
		}
		r.siblingPlacements.forget(testReplicaSetUID, "replica-1")
	}
}

// Once a replica is deleted or unplaced its pick stops counting, without
// waiting for the TTL.
func TestForgetPlacementDropsPick(t *testing.T) {
	a, b := readyHost("a", ""), readyHost("b", "")
	r := spreadReconciler(t)
	gone := replica(0, "")
	r.siblingPlacements.pick(testReplicaSetUID, gone.UID, nil, []*runtimev1alpha1.Host{a}, time.Now())
	r.forgetPlacement(gone)

	if len(r.siblingPlacements.byOwner) != 0 {
		t.Fatalf("forgotten pick still recorded: %v", r.siblingPlacements.byOwner)
	}
	for range 20 {
		host := r.siblingPlacements.pick(testReplicaSetUID, "replica-1", nil, []*runtimev1alpha1.Host{a, b}, time.Now())
		if host.HostID != a.HostID {
			t.Fatalf("picked %q, want the first candidate once the other pick is forgotten", host.HostID)
		}
		r.siblingPlacements.forget(testReplicaSetUID, "replica-1")
	}
}

// A pick is dropped once the cache shows the same host, and kept while the
// cache shows an older host the replica was moved off.
func TestSpreadPrunesPicksTheCacheShows(t *testing.T) {
	a, b, c := readyHost("a", ""), readyHost("b", ""), readyHost("c", "")
	now := time.Now()
	var p siblingPlacements
	p.pick(testReplicaSetUID, "replica-0", nil, []*runtimev1alpha1.Host{a}, now)
	p.pick(testReplicaSetUID, "replica-1", nil, []*runtimev1alpha1.Host{b}, now)

	// replica-0 is cached on a, as picked. replica-1 is cached on c, the
	// host it held before it was moved and picked b.
	siblings := []runtimev1alpha1.Workload{*replica(0, "a-id"), *replica(1, "c-id")}
	host := p.pick(testReplicaSetUID, "replica-2", siblings, []*runtimev1alpha1.Host{a, b, c}, now)

	if host.HostID != c.HostID {
		t.Fatalf("picked %q, want c-id: a and b each hold a sibling", host.HostID)
	}
	if _, ok := p.byOwner[testReplicaSetUID]["replica-0"]; ok {
		t.Error("pick the cache shows was not pruned")
	}
	if _, ok := p.byOwner[testReplicaSetUID]["replica-1"]; !ok {
		t.Error("pick newer than the cached host was pruned")
	}
}

// Picks older than the TTL no longer count.
func TestSiblingPlacementsForgetExpiredPicks(t *testing.T) {
	a, b := readyHost("a", ""), readyHost("b", "")
	var p siblingPlacements
	start := time.Now()
	p.pick(testReplicaSetUID, "replica-0", nil, []*runtimev1alpha1.Host{a}, start)

	later := start.Add(assumedPlacementTTL)
	for range 20 {
		host := p.pick(testReplicaSetUID, "replica-1", nil, []*runtimev1alpha1.Host{a, b}, later)
		if host.HostID != a.HostID {
			t.Fatalf("picked %q, want the first candidate once the earlier pick expired", host.HostID)
		}
	}
	if _, ok := p.byOwner[testReplicaSetUID]["replica-0"]; ok {
		t.Error("expired pick was not swept")
	}
}

// A Workload outside a ReplicaSet is placed at random, and no pick is kept.
func TestStandaloneWorkloadIgnoresSiblings(t *testing.T) {
	r := spreadReconciler(t, readyHost("a", ""), readyHost("b", ""), replica(0, "a-id"))

	seen := map[string]bool{}
	for range 64 {
		host, err := r.findFreeHost(context.Background(), configuredWorkload())
		if err != nil {
			t.Fatalf("findFreeHost: %v", err)
		}
		seen[host.HostID] = true
	}
	if !seen["a-id"] || !seen["b-id"] {
		t.Fatalf("standalone placement used only %v", seen)
	}
	if len(r.siblingPlacements.byOwner) != 0 {
		t.Error("standalone placement recorded picks")
	}
}
