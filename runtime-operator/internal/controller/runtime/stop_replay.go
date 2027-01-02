package runtime

import (
	"context"
	"crypto/sha256"
	"fmt"
	"time"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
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
	// pendingStopGoneHostInterval paces stop probes for missing hosts. They
	// may reconnect without being allowed to register a Host object again.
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
	record := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name: pendingStopName(workload.Status.HostID, string(workload.UID)), Namespace: r.OperatorNamespace,
			Labels: map[string]string{pendingStopLabel: pendingStopValue},
		},
		Immutable: new(true),
		Data: map[string]string{
			"hostID": workload.Status.HostID, "workloadID": string(workload.UID),
			// Where to wake a placement waiting for this stop.
			"namespace": workload.Namespace, "name": workload.Name,
		},
	}
	err := r.Create(ctx, record)
	if !apierrors.IsAlreadyExists(err) {
		return err
	}
	// A retry after the record was persisted must also work before the cache
	// sees it. Refuse a conflicting record rather than lose the stop intent.
	existing := &corev1.ConfigMap{}
	if err := r.pendingStopReader().Get(ctx, client.ObjectKeyFromObject(record), existing); err != nil {
		return err
	}
	if !pendingStopMatches(existing, workload) || !existing.DeletionTimestamp.IsZero() {
		return fmt.Errorf("pending stop record %s conflicts with workload cleanup", record.Name)
	}
	return nil
}

// pendingStopName names the record for workloadID's stop on hostID.
func pendingStopName(hostID, workloadID string) string {
	id := sha256.Sum256([]byte(hostID + "/" + workloadID))
	return fmt.Sprintf("workload-stop-%x", id[:20])
}

// pendingStopReader bypasses informer lag for decisions that coordinate a
// start with the durable completion of an old stop.
func (r *WorkloadReconciler) pendingStopReader() client.Reader {
	if r.APIReader != nil {
		return r.APIReader
	}
	return r.Client
}

func pendingStopMatches(record *corev1.ConfigMap, workload *runtimev1alpha1.Workload) bool {
	return record.Labels[pendingStopLabel] == pendingStopValue &&
		record.Data["hostID"] == workload.Status.HostID && record.Data["workloadID"] == string(workload.UID)
}

// waitForPendingStop gates reuse of a workload ID on this host until the old
// stop is confirmed. The caller holds the record's stopLocks entry.
func (r *WorkloadReconciler) waitForPendingStop(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	record := &corev1.ConfigMap{}
	key := client.ObjectKey{Namespace: r.OperatorNamespace, Name: pendingStopName(workload.Status.HostID, string(workload.UID))}
	if err := r.pendingStopReader().Get(ctx, key, record); err != nil {
		return client.IgnoreNotFound(err)
	}
	if !pendingStopMatches(record, workload) {
		return fmt.Errorf("pending stop record %s conflicts with workload placement", record.Name)
	}
	return condition.ErrStatusUnknown(fmt.Errorf("waiting for the pending stop on host %s before starting again", workload.Status.HostID))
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
	// A start and a replay of this record cannot overlap.
	releaseLock, ok := r.stopLocks.acquire(req.Name, 1)
	if !ok {
		r.busyWaits.done(key)
		return reconcile.Result{RequeueAfter: jittered(busyRetry)}, nil
	}
	defer releaseLock()

	// The cache is enough to tell which host a replay waits on, since waiting
	// sends nothing. Every record of an unreachable host wakes each time its
	// stall ends, so reading them uncached here costs a request per record.
	record, confirmed := &corev1.ConfigMap{}, false
	if r.Get(ctx, req.NamespacedName, record) != nil || len(pendingStopIndexValue(record)) == 0 {
		var err error
		if record, err = r.currentPendingStop(ctx, req.NamespacedName); record == nil {
			r.busyWaits.done(key)
			return reconcile.Result{}, err
		}
		confirmed = true
	}
	hostID := record.Data["hostID"]
	host, err := r.lookupHostByID(ctx, hostID)
	if err != nil {
		return reconcile.Result{}, err
	}
	if host != nil && hostUnavailable(host) && host.DeletionTimestamp.IsZero() && !r.RetiredHosts.contains(hostID) {
		r.busyWaits.done(key)
		return reconcile.Result{RequeueAfter: workloadReconcileInterval}, nil
	}
	// Neither a missing Host nor retirement proves that its process ended.
	// Probe retired hosts too: their returning heartbeats cannot register
	// them for placement, but they can still acknowledge pending stops.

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
	if !confirmed {
		// Read uncached under the lock: a deleted record must never stop a
		// newly started UID.
		if record, err = r.currentPendingStop(ctx, req.NamespacedName); record == nil {
			return reconcile.Result{}, err
		}
		if record.Data["hostID"] != hostID {
			return reconcile.Result{RequeueAfter: jittered(busyRetry)}, nil
		}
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
		if hostUnavailable(host) {
			interval := workloadReconcileInterval
			if host == nil {
				interval = pendingStopGoneHostInterval
			}
			ctrl.LoggerFrom(ctx).V(1).Info("pending stop is unconfirmed; retaining its record",
				"hostID", hostID, "workloadID", record.Data["workloadID"], "error", err)
			return reconcile.Result{RequeueAfter: interval}, nil
		}
		return reconcile.Result{}, err
	}
	// A crash before this delete safely repeats the stop for the same UID.
	return reconcile.Result{}, r.deletePendingStop(ctx, record)
}

// currentPendingStop reads a record past the cache. It returns nil when the
// record is gone or is not a pending stop.
func (r *WorkloadReconciler) currentPendingStop(ctx context.Context, key client.ObjectKey) (*corev1.ConfigMap, error) {
	record := &corev1.ConfigMap{}
	if err := r.pendingStopReader().Get(ctx, key, record); err != nil {
		return nil, client.IgnoreNotFound(err)
	}
	if len(pendingStopIndexValue(record)) == 0 {
		return nil, nil
	}
	return record, nil
}

func (r *WorkloadReconciler) deletePendingStop(ctx context.Context, record *corev1.ConfigMap) error {
	err := r.Delete(ctx, record, client.Preconditions{UID: &record.UID, ResourceVersion: &record.ResourceVersion})
	if err := client.IgnoreNotFound(err); err != nil {
		return err
	}
	// A placement waiting to reuse this host/UID can now try its start. A
	// dropped wake falls back to the Workload's periodic reconciliation.
	if name, namespace := record.Data["name"], record.Data["namespace"]; name != "" && namespace != "" {
		req := reconcile.Request{NamespacedName: client.ObjectKey{Name: name, Namespace: namespace}}
		r.sendWake(r.startWakeChannel(), req, &runtimev1alpha1.Workload{})
	}
	return nil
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
