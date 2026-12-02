package runtime

import (
	"context"
	"errors"
	"fmt"
	"strconv"
	"time"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/workloadidentity"
	"sigs.k8s.io/controller-runtime/pkg/client"
)

const (
	identityLeaseSequence   = "runtime.wasmcloud.dev/identity-lease-seq"
	identityLeaseRenewAfter = "runtime.wasmcloud.dev/identity-lease-renew-after"
)

// mintIdentityLease reserves a sequence durably before publishing. Optimistic
// locking serializes leaders and preserves the counter across restarts. The
// next renewal time prevents the metadata write from triggering a renewal loop.
func (r *WorkloadReconciler) mintIdentityLease(ctx context.Context, workload *runtimev1alpha1.Workload) (*runtimev2.WorkloadIdentity, error) {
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
	var sequence uint64
	if previous := current.Annotations[identityLeaseSequence]; previous != "" {
		var err error
		sequence, err = strconv.ParseUint(previous, 10, 64)
		if err != nil || sequence == ^uint64(0) {
			return nil, errors.New("invalid stored identity lease sequence")
		}
	}
	sequence++
	now := time.Now()
	identity, err := r.IdentityLeases.Mint(workload.Status.HostID, string(workload.UID),
		workload.Namespace, workload.Spec.IdentityRef.Name, sequence, now)
	if err != nil {
		return nil, err
	}
	base := current.DeepCopy()
	if current.Annotations == nil {
		current.Annotations = make(map[string]string)
	}
	current.Annotations[identityLeaseSequence] = strconv.FormatUint(sequence, 10)
	current.Annotations[identityLeaseRenewAfter] = strconv.FormatInt(now.Add(workloadidentity.RenewInterval).Unix(), 10)
	if err := r.Patch(ctx, current, client.MergeFromWithOptions(base, client.MergeFromWithOptimisticLock{})); err != nil {
		return nil, fmt.Errorf("reserve identity lease sequence: %w", err)
	}
	workload.Annotations = current.Annotations
	workload.ResourceVersion = current.ResourceVersion
	return identity, nil
}

func (r *WorkloadReconciler) renewIdentityLease(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	if r.IdentityLeases == nil || workload.Spec.IdentityRef == nil {
		return nil
	}
	if next, err := strconv.ParseInt(workload.Annotations[identityLeaseRenewAfter], 10, 64); err == nil && time.Now().Unix() < next {
		return nil
	}
	identity, err := r.mintIdentityLease(ctx, workload)
	if err != nil {
		return err
	}
	renewCtx, cancel := context.WithTimeout(ctx, workloadStatusTimeout)
	defer cancel()
	return NewWashHostClient(r.Bus, workload.Status.HostID).RenewIdentity(renewCtx, &runtimev2.WorkloadIdentityRenewRequest{
		WorkloadId:               workload.Status.WorkloadID,
		IdentityRef:              identity.IdentityRef,
		SchedulingLease:          identity.SchedulingLease,
		SchedulingLeaseExpiresAt: identity.SchedulingLeaseExpiresAt,
		SignedLease:              identity.SignedLease,
	})
}
