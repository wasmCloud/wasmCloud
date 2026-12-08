package runtime

import (
	"context"
	"fmt"
	"sync"
	"time"

	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

// HostScheduling chooses among the hosts an unpinned Workload may be placed on.
type HostScheduling string

const (
	// HostSchedulingRandom picks any eligible host with equal chance.
	HostSchedulingRandom HostScheduling = "random"
	// HostSchedulingLeastSiblings picks the eligible host running the fewest
	// replicas of the Workload's ReplicaSet, at random among ties. Workloads
	// outside a ReplicaSet are placed at random.
	HostSchedulingLeastSiblings HostScheduling = "leastSiblings"
)

// ParseHostScheduling reads a strategy name; "" means random.
func ParseHostScheduling(name string) (HostScheduling, error) {
	switch s := HostScheduling(name); s {
	case "", HostSchedulingRandom:
		return HostSchedulingRandom, nil
	case HostSchedulingLeastSiblings:
		return s, nil
	default:
		return "", fmt.Errorf("unknown scheduling strategy %q: want %q or %q",
			name, HostSchedulingRandom, HostSchedulingLeastSiblings)
	}
}

// workloadSiblingIndex indexes Workloads by the UID of the ReplicaSet that
// made them.
const workloadSiblingIndex = "metadata.labels.replicaSetUID"

func workloadSiblingIndexValue(rawObj client.Object) []string {
	if owner := rawObj.GetLabels()[workloadReplicaSetUIDLabel]; owner != "" {
		return []string{owner}
	}
	return nil
}

// assumedPlacementTTL bounds how long a pick is remembered. The cache shows
// a placement within moments; the TTL only clears picks whose status write
// never landed.
const assumedPlacementTTL = 2 * time.Minute

type assumedPlacement struct {
	hostID string
	at     time.Time
}

// siblingPlacements remembers the hosts this process picked for ReplicaSet
// replicas. Replicas are placed concurrently from the cache, which can lag
// a sibling's status write, so a pick counts until the cache shows one.
type siblingPlacements struct {
	mu        sync.Mutex
	byOwner   map[string]map[types.UID]assumedPlacement
	lastSweep time.Time
}

// pick returns the candidate with the fewest siblings and records it for
// workload. candidates are already shuffled, so the first minimum is a
// random one among ties.
func (p *siblingPlacements) pick(
	owner string,
	workload types.UID,
	siblings []runtimev1alpha1.Workload,
	candidates []*runtimev1alpha1.Host,
	now time.Time,
) *runtimev1alpha1.Host {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.sweep(now)

	hostOf := make(map[types.UID]string, len(siblings))
	for uid, assumed := range p.byOwner[owner] {
		if now.Sub(assumed.at) < assumedPlacementTTL {
			hostOf[uid] = assumed.hostID
		}
	}
	for i := range siblings {
		sibling := &siblings[i]
		switch {
		case !sibling.DeletionTimestamp.IsZero():
			delete(hostOf, sibling.UID)
		case sibling.Status.HostID != "":
			hostOf[sibling.UID] = sibling.Status.HostID
		}
	}
	delete(hostOf, workload)

	counts := make(map[string]int, len(candidates))
	for _, hostID := range hostOf {
		counts[hostID]++
	}
	best := candidates[0]
	for _, host := range candidates[1:] {
		if counts[host.HostID] < counts[best.HostID] {
			best = host
		}
	}

	if p.byOwner == nil {
		p.byOwner = make(map[string]map[types.UID]assumedPlacement)
	}
	if p.byOwner[owner] == nil {
		p.byOwner[owner] = make(map[types.UID]assumedPlacement)
	}
	p.byOwner[owner][workload] = assumedPlacement{hostID: best.HostID, at: now}
	return best
}

// sweep drops expired picks, at most once per TTL.
func (p *siblingPlacements) sweep(now time.Time) {
	if now.Sub(p.lastSweep) < assumedPlacementTTL {
		return
	}
	p.lastSweep = now
	for owner, picks := range p.byOwner {
		for uid, assumed := range picks {
			if now.Sub(assumed.at) >= assumedPlacementTTL {
				delete(picks, uid)
			}
		}
		if len(picks) == 0 {
			delete(p.byOwner, owner)
		}
	}
}

// chooseHost applies the configured strategy to the eligible candidates,
// which are already shuffled.
func (r *WorkloadReconciler) chooseHost(
	ctx context.Context,
	workload *runtimev1alpha1.Workload,
	candidates []*runtimev1alpha1.Host,
) (*runtimev1alpha1.Host, error) {
	owner := workload.Labels[workloadReplicaSetUIDLabel]
	if r.Scheduling != HostSchedulingLeastSiblings || owner == "" || len(candidates) == 1 {
		return candidates[0], nil
	}

	siblings := &runtimev1alpha1.WorkloadList{}
	if err := r.List(ctx, siblings,
		client.InNamespace(workload.Namespace),
		client.MatchingFields{workloadSiblingIndex: owner},
	); err != nil {
		return nil, err
	}
	return r.siblingPlacements.pick(owner, workload.UID, siblings.Items, candidates, time.Now()), nil
}
