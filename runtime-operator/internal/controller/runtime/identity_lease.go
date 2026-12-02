package runtime

import (
	"context"
	"errors"
	"fmt"
	"math"
	"time"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/workloadidentity"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"
)

// mintIdentityLease reserves a sequence durably before publishing. Optimistic
// locking serializes leaders and preserves the counter across restarts. The
// next renewal time prevents the metadata write from triggering a renewal loop.
func (r *WorkloadReconciler) mintIdentityLease(ctx context.Context, workload *runtimev1alpha1.Workload, owner *runtimev2.WorkloadOwner) (*runtimev2.WorkloadIdentity, error) {
	current := &runtimev1alpha1.Workload{}
	reader := client.Reader(r.Client)
	if r.APIReader != nil {
		reader = r.APIReader
	}
	if err := reader.Get(ctx, client.ObjectKeyFromObject(workload), current); err != nil {
		return nil, err
	}
	if current.UID != workload.UID || current.ResourceVersion != workload.ResourceVersion ||
		!current.DeletionTimestamp.IsZero() || current.Status.HostID != workload.Status.HostID ||
		current.Status.WorkloadID != workload.Status.WorkloadID {
		return nil, errors.New("workload changed before lease signing; retrying")
	}
	now := time.Now()
	// Reservation writes wake unplaced workloads too. Honor the durable retry
	// deadline before minting another start, including after a leader change.
	if lease := current.Status.IdentityLease; lease != nil && lease.Pending && now.Before(lease.RenewAfter.Time) {
		return nil, errors.New("the host has not accepted the latest identity lease; waiting to retry")
	}
	var sequence int64
	if previous := current.Status.IdentityLease; previous != nil {
		sequence = previous.Sequence
		if sequence < 0 || sequence == math.MaxInt64 {
			return nil, errors.New("invalid stored identity lease sequence")
		}
	}
	sequence++
	identity, err := r.IdentityLeases.Mint(workload.Status.HostID, string(workload.UID),
		workload.Namespace, workload.Spec.IdentityRef.Name, owner, uint64(sequence), now)
	if err != nil {
		return nil, err
	}
	base := current.DeepCopy()
	current.Status.IdentityLease = &runtimev1alpha1.IdentityLeaseStatus{
		Sequence: sequence, Pending: true,
		RenewAfter: metav1.NewTime(now.Add(workloadidentity.RenewInterval)),
	}
	if err := r.Status().Patch(ctx, current, client.MergeFromWithOptions(base, client.MergeFromWithOptimisticLock{})); err != nil {
		return nil, fmt.Errorf("reserve identity lease sequence: %w", err)
	}
	workload.Status.IdentityLease = current.Status.IdentityLease.DeepCopy()
	workload.ResourceVersion = current.ResourceVersion
	return identity, nil
}

func (r *WorkloadReconciler) renewIdentityLease(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	if r.IdentityLeases == nil || workload.Spec.IdentityRef == nil {
		return nil
	}
	if workload.Status.WorkloadID != string(workload.UID) {
		return errors.New("placed workload id differs from its signed UID")
	}
	if lease := workload.Status.IdentityLease; lease != nil && time.Now().Before(lease.RenewAfter.Time) {
		if lease.Pending {
			return errors.New("the host has not accepted the latest identity lease; waiting to retry")
		}
		return nil
	}
	if workload.Status.Owner == nil {
		return errors.New("the workload has no recorded owner for its identity lease")
	}
	owner := workload.Status.Owner
	identity, err := r.mintIdentityLease(ctx, workload, &runtimev2.WorkloadOwner{
		Kind: owner.Kind, Name: owner.Name, Uid: string(owner.UID),
	})
	if err != nil {
		return err
	}
	renewCtx, cancel := context.WithTimeout(ctx, workloadStatusTimeout)
	defer cancel()
	if err := NewWashHostClient(r.Bus, workload.Status.HostID).RenewIdentity(renewCtx, &runtimev2.WorkloadIdentityRenewRequest{
		WorkloadId:               workload.Status.WorkloadID,
		IdentityRef:              identity.IdentityRef,
		SchedulingLease:          identity.SchedulingLease,
		SchedulingLeaseExpiresAt: identity.SchedulingLeaseExpiresAt,
		SignedLease:              identity.SignedLease,
	}); err != nil {
		return err
	}
	return r.acknowledgeIdentityLease(ctx, workload)
}

// acknowledgeIdentityLease records host acceptance separately from reservation.
// Keep failed or interrupted attempts visible while their retries are throttled.
func (r *WorkloadReconciler) acknowledgeIdentityLease(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	current := workload.DeepCopy()
	base := current.DeepCopy()
	if current.Status.IdentityLease == nil {
		return errors.New("no reserved identity lease to acknowledge")
	}
	current.Status.IdentityLease.Pending = false
	current.Status.IdentityLease.RenewAfter = metav1.NewTime(time.Now().Add(workloadidentity.RenewInterval))
	if err := r.Status().Patch(ctx, current, client.MergeFromWithOptions(base, client.MergeFromWithOptimisticLock{})); err != nil {
		return fmt.Errorf("record identity lease acceptance: %w", err)
	}
	workload.Status.IdentityLease = current.Status.IdentityLease.DeepCopy()
	workload.ResourceVersion = current.ResourceVersion
	return nil
}

// A replayed start that finds an existing workload did not install its new lease.
func (r *WorkloadReconciler) acknowledgeStartedIdentityLease(ctx context.Context, workload *runtimev1alpha1.Workload,
	workloadID string, identity *runtimev2.WorkloadIdentity, status *runtimev2.WorkloadStatus) error {
	if r.IdentityLeases == nil || identity == nil {
		return nil
	}
	if workloadID != string(workload.UID) {
		return fmt.Errorf("host %s returned workload id %q instead of signed workload id %q", workload.Status.HostID, workloadID, workload.UID)
	}
	if status.GetWorkloadState() == runtimev2.WorkloadState_WORKLOAD_STATE_ERROR {
		return nil
	}
	return r.acknowledgeIdentityLease(ctx, workload)
}
