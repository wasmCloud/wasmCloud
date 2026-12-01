package runtime

import (
	"context"
	"crypto/sha256"
	"fmt"
	"maps"
	"time"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/handler"
	"sigs.k8s.io/controller-runtime/pkg/manager"
	"sigs.k8s.io/controller-runtime/pkg/predicate"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
	"sigs.k8s.io/controller-runtime/pkg/source"
)

const (
	pendingStopLabel     = "runtime.wasmcloud.dev/pending-stop"
	pendingStopValue     = "true"
	pendingStopHostIndex = "pendingStop.hostID"
	// replayWaitPrefix marks stop replays among a host's cleanup waiters, so
	// a released cleanup slot wakes them through the replay controller.
	replayWaitPrefix = "replay/"
	// pendingStopRetention bounds how long a record waits for a host whose
	// Host is gone to register again. Hosts take a new ID when their process
	// restarts, so an ID that stays away this long is not coming back.
	pendingStopRetention = 24 * time.Hour
	// pendingStopGoneHostInterval paces checks on records whose Host is gone.
	// A Host registering again wakes its records at once.
	pendingStopGoneHostInterval = 5 * time.Minute
)

// recordPendingStop transfers cleanup responsibility to a durable record before
// the Workload finalizer is released. No owner reference ties its lifetime to a
// Workload, Host, or tenant namespace that can disappear during a partition.
func (r *WorkloadReconciler) recordPendingStop(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	if workload.UID == "" {
		return fmt.Errorf("cannot record a pending stop without a workload UID")
	}
	if r.OperatorNamespace == "" {
		return fmt.Errorf("cannot record a pending stop without an operator namespace")
	}
	if r.RetiredHosts.contains(workload.Status.HostID) {
		// The host's Pod was removed, so its process and workloads are gone.
		return nil
	}
	record := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name: pendingStopName(workload.Status.HostID, string(workload.UID)), Namespace: r.OperatorNamespace,
			Labels: map[string]string{pendingStopLabel: pendingStopValue},
		},
		Immutable: new(true),
		Data: map[string]string{
			"hostID": workload.Status.HostID, "workloadID": string(workload.UID),
			// Where to find the Workload if it is placed on the host again.
			"namespace": workload.Namespace, "name": workload.Name,
		},
	}
	err := r.Create(ctx, record)
	if !apierrors.IsAlreadyExists(err) {
		return err
	}
	// A retry after the record was persisted must also work before the cache
	// sees it. Refuse a conflicting record rather than lose the stop intent.
	reader := r.APIReader
	if reader == nil {
		reader = r.Client
	}
	existing := &corev1.ConfigMap{}
	if err := reader.Get(ctx, client.ObjectKeyFromObject(record), existing); err != nil {
		return err
	}
	if existing.Labels[pendingStopLabel] != pendingStopValue || !maps.Equal(existing.Data, record.Data) || !existing.DeletionTimestamp.IsZero() {
		return fmt.Errorf("pending stop record %s conflicts with workload cleanup", record.Name)
	}
	return nil
}

// pendingStopName names the record for workloadID's stop on hostID.
func pendingStopName(hostID, workloadID string) string {
	id := sha256.Sum256([]byte(hostID + "/" + workloadID))
	return fmt.Sprintf("workload-stop-%x", id[:20])
}

// clearPendingStop drops the record for workload's stop on its current host
// before a start is sent there under the same ID: replaying that stop later
// would stop the new instance. The caller holds the record's stopLocks entry.
// The read is uncached, so a record written just before is not missed.
func (r *WorkloadReconciler) clearPendingStop(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	if r.OperatorNamespace == "" {
		return nil
	}
	reader := r.APIReader
	if reader == nil {
		reader = r.Client
	}
	record := &corev1.ConfigMap{}
	key := client.ObjectKey{Namespace: r.OperatorNamespace, Name: pendingStopName(workload.Status.HostID, string(workload.UID))}
	if err := reader.Get(ctx, key, record); err != nil {
		return client.IgnoreNotFound(err)
	}
	if record.Data["hostID"] != workload.Status.HostID || record.Data["workloadID"] != string(workload.UID) {
		return nil
	}
	return r.deletePendingStop(ctx, record)
}

// replacedOnHost reports whether record's workload has been placed on its
// host again since the record was written, read uncached so a start sent
// just before cannot be missed.
func (r *WorkloadReconciler) replacedOnHost(ctx context.Context, record *corev1.ConfigMap) (bool, error) {
	if record.Data["namespace"] == "" || record.Data["name"] == "" {
		return false, nil
	}
	reader := r.APIReader
	if reader == nil {
		reader = r.Client
	}
	workload := &runtimev1alpha1.Workload{}
	key := client.ObjectKey{Namespace: record.Data["namespace"], Name: record.Data["name"]}
	if err := reader.Get(ctx, key, workload); err != nil {
		return false, client.IgnoreNotFound(err)
	}
	return string(workload.UID) == record.Data["workloadID"] && workload.DeletionTimestamp.IsZero() &&
		workload.Status.HostID == record.Data["hostID"], nil
}

func pendingStopIndexValue(obj client.Object) []string {
	cm, ok := obj.(*corev1.ConfigMap)
	if !ok || cm.Labels[pendingStopLabel] != pendingStopValue || cm.Data["hostID"] == "" || cm.Data["workloadID"] == "" {
		return nil
	}
	return []string{cm.Data["hostID"]}
}

func (r *WorkloadReconciler) replayStop(ctx context.Context, req reconcile.Request) (reconcile.Result, error) {
	if req.Namespace != r.OperatorNamespace {
		return reconcile.Result{}, nil
	}
	key := replayWaitPrefix + req.String()
	record := &corev1.ConfigMap{}
	if err := r.Get(ctx, req.NamespacedName, record); err != nil {
		r.busyWaits.done(key)
		return reconcile.Result{}, client.IgnoreNotFound(err)
	}
	if len(pendingStopIndexValue(record)) == 0 {
		r.busyWaits.done(key)
		return reconcile.Result{}, nil
	}
	hostID := record.Data["hostID"]
	host, err := r.lookupHostByID(ctx, hostID)
	if err != nil {
		return reconcile.Result{}, err
	}
	if host == nil {
		r.busyWaits.done(key)
		// A Host deleted during a partition registers again under the same ID
		// when the host reconnects. One whose Pod was removed, or that stayed
		// away past the retention, has no process left to stop the workload.
		var age time.Duration
		if !record.CreationTimestamp.IsZero() {
			age = time.Since(record.CreationTimestamp.Time)
		}
		if r.RetiredHosts.contains(hostID) || age >= pendingStopRetention {
			ctrl.LoggerFrom(ctx).Info("discarding pending stop for a host that is gone",
				"hostID", hostID, "workloadID", record.Data["workloadID"])
			return reconcile.Result{}, r.deletePendingStop(ctx, record)
		}
		return reconcile.Result{RequeueAfter: min(pendingStopRetention-age, pendingStopGoneHostInterval)}, nil
	}
	if hostUnavailable(host) {
		r.busyWaits.done(key)
		return reconcile.Result{RequeueAfter: workloadReconcileInterval}, nil
	}
	// A host that did not answer a stop, from a deletion or a replay, is left
	// alone until its stall ends, so replays do not hold the cleanup slots
	// deletions need while each spends a stop timeout.
	if wait := r.cleanupStalls.remaining(hostID); wait > 0 {
		r.busyWaits.done(key)
		return reconcile.Result{RequeueAfter: jittered(wait)}, nil
	}
	// Replay shares the deletion pool's per-host bound and its waiter queue
	// but has separate workers, so an unresponsive host cannot hold live
	// placement workers.
	pool := "cleanup/" + hostID
	release, ok := r.cleanupSlots.acquire(hostID, r.hostConcurrency())
	if !ok {
		return r.busyWaits.retry(pool, key, req, r.hostConcurrency()), nil
	}
	r.busyWaits.done(key)
	defer func() {
		release()
		r.wakeWaiter(pool, true)
	}()
	// Placement clears this record before starting the same workload on this
	// host again. The lock keeps that start and this stop from overlapping.
	releaseLock, ok := r.stopLocks.acquire(record.Name, 1)
	if !ok {
		return reconcile.Result{RequeueAfter: jittered(busyRetry)}, nil
	}
	defer releaseLock()
	if replaced, err := r.replacedOnHost(ctx, record); err != nil || replaced {
		if err != nil {
			return reconcile.Result{}, err
		}
		return reconcile.Result{}, r.deletePendingStop(ctx, record)
	}
	stopCtx, cancel := context.WithTimeout(ctx, workloadEvictionStopTimeout)
	defer cancel()
	resp, err := NewWashHostClient(r.Bus, hostID).Stop(stopCtx, &runtimev2.WorkloadStopRequest{WorkloadId: record.Data["workloadID"]})
	if resp != nil {
		r.cleanupStalls.answered(hostID)
	} else if err != nil && ctx.Err() == nil {
		r.cleanupStalls.failed(hostID)
	}
	if err != nil {
		return reconcile.Result{}, err
	}
	// A crash before this delete safely repeats the stop for the same UID.
	return reconcile.Result{}, r.deletePendingStop(ctx, record)
}

func (r *WorkloadReconciler) deletePendingStop(ctx context.Context, record *corev1.ConfigMap) error {
	err := r.Delete(ctx, record, client.Preconditions{UID: &record.UID, ResourceVersion: &record.ResourceVersion})
	return client.IgnoreNotFound(err)
}

// hostAvailabilityChanged passes the Host events that can make its pending
// stops replayable: replay waits on availability, not schedulability.
var hostAvailabilityChanged = predicate.Funcs{
	UpdateFunc: func(e event.UpdateEvent) bool {
		oldHost, okOld := e.ObjectOld.(*runtimev1alpha1.Host)
		newHost, okNew := e.ObjectNew.(*runtimev1alpha1.Host)
		if !okOld || !okNew {
			return true
		}
		return hostUnavailable(oldHost) != hostUnavailable(newHost) || oldHost.HostID != newHost.HostID
	},
	DeleteFunc: func(event.DeleteEvent) bool { return false },
}

func (r *WorkloadReconciler) pendingStopsForHost(ctx context.Context, obj client.Object) []reconcile.Request {
	host, ok := obj.(*runtimev1alpha1.Host)
	if !ok || host.HostID == "" || hostUnavailable(host) {
		return nil
	}
	records := &corev1.ConfigMapList{}
	if err := r.List(ctx, records, client.InNamespace(r.OperatorNamespace), client.MatchingFields{pendingStopHostIndex: host.HostID}); err != nil {
		ctrl.LoggerFrom(ctx).Error(err, "listing pending stops for returning host", "hostID", host.HostID)
		return nil
	}
	requests := make([]reconcile.Request, 0, len(records.Items))
	for _, record := range records.Items {
		requests = append(requests, reconcile.Request{NamespacedName: client.ObjectKeyFromObject(&record)})
	}
	return requests
}

// checkPendingStopCache fails the manager when its cache cannot serve
// ConfigMaps in the operator namespace: stop replay would never see a record.
func (r *WorkloadReconciler) checkPendingStopCache(mgr ctrl.Manager) manager.RunnableFunc {
	return func(ctx context.Context) error {
		if !mgr.GetCache().WaitForCacheSync(ctx) {
			return ctx.Err()
		}
		if err := mgr.GetCache().List(ctx, &corev1.ConfigMapList{}, client.InNamespace(r.OperatorNamespace), client.Limit(1)); err != nil {
			return fmt.Errorf("pending stops need ConfigMaps in namespace %q in the manager cache: %w", r.OperatorNamespace, err)
		}
		return nil
	}
}

func (r *WorkloadReconciler) setupStopReplay(mgr ctrl.Manager) error {
	if err := mgr.Add(r.checkPendingStopCache(mgr)); err != nil {
		return err
	}
	if err := mgr.GetFieldIndexer().IndexField(context.Background(), &corev1.ConfigMap{}, pendingStopHostIndex, pendingStopIndexValue); err != nil {
		return err
	}
	return ctrl.NewControllerManagedBy(mgr).
		For(&corev1.ConfigMap{}, builder.WithPredicates(predicate.NewPredicateFuncs(func(obj client.Object) bool {
			return obj.GetNamespace() == r.OperatorNamespace && len(pendingStopIndexValue(obj)) != 0
		}))).
		Watches(&runtimev1alpha1.Host{}, handler.EnqueueRequestsFromMapFunc(r.pendingStopsForHost), builder.WithPredicates(hostAvailabilityChanged)).
		WatchesRawSource(source.Channel(r.replayWake, &handler.EnqueueRequestForObject{})).
		Named("workload-stop-replay").
		WithOptions(controller.Options{MaxConcurrentReconciles: r.CleanupConcurrency}).
		Complete(reconcile.Func(r.replayStop))
}
