package runtime

import (
	"context"
	"sync"
	"time"

	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

var replicaSetKind = runtimev1alpha1.GroupVersion.WithKind("WorkloadReplicaSet")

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
// a sibling's status write, so a pick counts until the cache shows it.
type siblingPlacements struct {
	mu        sync.Mutex
	byOwner   map[string]map[types.UID]assumedPlacement
	lastSweep time.Time
}

// pick returns the candidate running the fewest siblings and remembers it
// for workload. candidates are already shuffled, so the first of the lowest
// score is a random one among ties.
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

	assumed := p.byOwner[owner]
	hostOf := make(map[types.UID]string, len(siblings)+len(assumed))
	for uid, a := range assumed {
		if now.Sub(a.at) < assumedPlacementTTL {
			hostOf[uid] = a.hostID
		}
	}
	for i := range siblings {
		sibling := &siblings[i]
		a, ok := assumed[sibling.UID]
		ok = ok && now.Sub(a.at) < assumedPlacementTTL
		switch {
		case !sibling.DeletionTimestamp.IsZero():
			delete(assumed, sibling.UID)
			delete(hostOf, sibling.UID)
		case sibling.Status.HostID == "":
			// Not placed yet, or only by a pick the cache has not shown.
		case !ok || a.hostID == sibling.Status.HostID:
			// The cache shows the placement, so the pick is no longer needed.
			delete(assumed, sibling.UID)
			hostOf[sibling.UID] = sibling.Status.HostID
		default:
			// Picked again after the cached host was cleared; the pick is newer.
		}
	}
	delete(hostOf, workload)

	siblingsOn := make(map[string]int, len(candidates))
	for _, hostID := range hostOf {
		siblingsOn[hostID]++
	}
	best := lowestScore(candidates, func(host *runtimev1alpha1.Host) int {
		return siblingsOn[host.HostID]
	})

	if p.byOwner == nil {
		p.byOwner = make(map[string]map[types.UID]assumedPlacement)
	}
	if assumed == nil {
		assumed = make(map[types.UID]assumedPlacement)
		p.byOwner[owner] = assumed
	}
	assumed[workload] = assumedPlacement{hostID: best.HostID, at: now}
	return best
}

// forget drops workload's pick, once it is deleted or unplaced.
func (p *siblingPlacements) forget(owner string, workload types.UID) {
	p.mu.Lock()
	defer p.mu.Unlock()
	delete(p.byOwner[owner], workload)
	if len(p.byOwner[owner]) == 0 {
		delete(p.byOwner, owner)
	}
}

// sweep drops expired picks, at most once per TTL.
func (p *siblingPlacements) sweep(now time.Time) {
	if now.Sub(p.lastSweep) < assumedPlacementTTL {
		return
	}
	p.lastSweep = now
	for owner, picks := range p.byOwner {
		for uid, a := range picks {
			if now.Sub(a.at) >= assumedPlacementTTL {
				delete(picks, uid)
			}
		}
		if len(picks) == 0 {
			delete(p.byOwner, owner)
		}
	}
}

// lowestScore returns the first candidate with the lowest score.
func lowestScore(candidates []*runtimev1alpha1.Host, score func(*runtimev1alpha1.Host) int) *runtimev1alpha1.Host {
	best, bestScore := candidates[0], score(candidates[0])
	for _, host := range candidates[1:] {
		if s := score(host); s < bestScore {
			best, bestScore = host, s
		}
	}
	return best
}

// chooseHost picks among the eligible, shuffled candidates. A ReplicaSet's
// replicas go to the host running the fewest of their siblings; anything
// else takes the first candidate. The owner index is registered by
// WorkloadReplicaSetReconciler.
func (r *WorkloadReconciler) chooseHost(
	ctx context.Context,
	workload *runtimev1alpha1.Workload,
	candidates []*runtimev1alpha1.Host,
) (*runtimev1alpha1.Host, error) {
	owner, ok := controllerUID(workload, replicaSetKind)
	if !ok {
		return candidates[0], nil
	}

	// A sole candidate needs no siblings to score, but its pick is still
	// remembered for the replicas placed after it.
	var siblings runtimev1alpha1.WorkloadList
	if len(candidates) > 1 {
		if err := r.List(ctx, &siblings,
			client.InNamespace(workload.Namespace),
			client.MatchingFields{workloadReplicaSetOwnerIndex: owner},
		); err != nil {
			return nil, err
		}
	}
	return r.siblingPlacements.pick(owner, workload.UID, siblings.Items, candidates, time.Now()), nil
}

// forgetPlacement drops the pick remembered for workload, once it no longer
// holds the host it was given.
func (r *WorkloadReconciler) forgetPlacement(workload *runtimev1alpha1.Workload) {
	if owner, ok := controllerUID(workload, replicaSetKind); ok {
		r.siblingPlacements.forget(owner, workload.UID)
	}
}
