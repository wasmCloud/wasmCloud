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
	if r.RetiredHosts.contains(workload.Status.HostID) {
		// The host's Pod was removed, so its process and workloads are gone.
		return nil
	}
	id := sha256.Sum256([]byte(workload.Status.HostID + "/" + string(workload.UID)))
	record := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name: fmt.Sprintf("workload-stop-%x", id[:20]), Namespace: r.OperatorNamespace,
			Labels: map[string]string{pendingStopLabel: pendingStopValue},
		},
		Immutable: new(true),
		Data:      map[string]string{"hostID": workload.Status.HostID, "workloadID": string(workload.UID)},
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
	stopCtx, cancel := context.WithTimeout(ctx, workloadEvictionStopTimeout)
	defer cancel()
	_, err = NewWashHostClient(r.Bus, hostID).Stop(stopCtx, &runtimev2.WorkloadStopRequest{WorkloadId: record.Data["workloadID"]})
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

func (r *WorkloadReconciler) setupStopReplay(mgr ctrl.Manager) error {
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
