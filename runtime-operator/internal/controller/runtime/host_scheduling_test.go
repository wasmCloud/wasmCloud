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

func TestParseHostScheduling(t *testing.T) {
	for name, want := range map[string]HostScheduling{
		"":              HostSchedulingRandom,
		"random":        HostSchedulingRandom,
		"leastSiblings": HostSchedulingLeastSiblings,
	} {
		got, err := ParseHostScheduling(name)
		if err != nil || got != want {
			t.Errorf("ParseHostScheduling(%q) = %q, %v; want %q", name, got, err, want)
		}
	}
	for _, name := range []string{"leastsiblings", "spread", "LeastSiblings"} {
		if _, err := ParseHostScheduling(name); err == nil {
			t.Errorf("ParseHostScheduling(%q) accepted an unknown strategy", name)
		}
	}
}

func replica(index int, hostID string) *runtimev1alpha1.Workload {
	workload := configuredWorkload()
	workload.Name = fmt.Sprintf("replica-%d", index)
	workload.UID = types.UID(workload.Name)
	workload.Labels = map[string]string{workloadReplicaSetUIDLabel: testReplicaSetUID}
	workload.Status.HostID = hostID
	return workload
}

func leastSiblingsReconciler(t *testing.T, objs ...client.Object) *WorkloadReconciler {
	t.Helper()
	return &WorkloadReconciler{
		Client:            schedulingClient(t, interceptor.Funcs{}, objs...),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
		Scheduling:        HostSchedulingLeastSiblings,
	}
}

// Replicas placed before the cache shows any of their siblings' hosts still
// land on different hosts, since each pick is remembered.
func TestLeastSiblingsSpreadsReplicasAcrossHosts(t *testing.T) {
	for range 20 {
		r := leastSiblingsReconciler(t, readyHost("a", ""), readyHost("b", ""), readyHost("c", ""))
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
func TestLeastSiblingsBalancesConcurrentPlacements(t *testing.T) {
	r := leastSiblingsReconciler(t, readyHost("a", ""), readyHost("b", ""), readyHost("c", ""))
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

// Siblings the cache already shows placed count against their hosts, and a
// terminating sibling does not.
func TestLeastSiblingsCountsPlacedSiblings(t *testing.T) {
	leaving := replica(1, "a-id")
	leaving.DeletionTimestamp = &metav1.Time{Time: time.Now()}
	leaving.Finalizers = []string{workloadFinalizerName}
	otherSet := replica(2, "a-id")
	otherSet.Labels[workloadReplicaSetUIDLabel] = "other-replicaset"

	for range 20 {
		r := leastSiblingsReconciler(t,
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
func TestLeastSiblingsIgnoresOwnEarlierPick(t *testing.T) {
	r := leastSiblingsReconciler(t, readyHost("a", ""), readyHost("b", ""))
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

// The default strategy ignores siblings, and keeps no record of its picks.
func TestRandomSchedulingIgnoresSiblings(t *testing.T) {
	r := leastSiblingsReconciler(t, readyHost("a", ""), readyHost("b", ""), replica(0, "a-id"))
	r.Scheduling = HostSchedulingRandom

	seen := map[string]bool{}
	for range 64 {
		host, err := r.findFreeHost(context.Background(), replica(1, ""))
		if err != nil {
			t.Fatalf("findFreeHost: %v", err)
		}
		seen[host.HostID] = true
	}
	if !seen["a-id"] || !seen["b-id"] {
		t.Fatalf("random placement used only %v", seen)
	}
	if len(r.siblingPlacements.byOwner) != 0 {
		t.Error("random placement recorded picks")
	}
}
