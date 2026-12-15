package runtime

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/go-logr/logr"
	"golang.org/x/sync/errgroup"
	"golang.org/x/sync/semaphore"
	"google.golang.org/protobuf/encoding/protojson"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/config"
	"sigs.k8s.io/controller-runtime/pkg/controller"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/predicate"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
)

const (
	hostHeartbeatTimeout   = 5 * time.Second
	hostReconcileInterval  = 1 * time.Minute
	hostFinalizerName      = "runtime.wasmcloud.dev/host-finalizer"
	hostCleanupConcurrency = 2
	// hostCleanupPassTimeout bounds one cleanup pass, so a Host whose deletes
	// hang cannot hold one of the hostCleanupConcurrency workers indefinitely.
	hostCleanupPassTimeout        = 30 * time.Second
	hostFinalizeDeleteConcurrency = 24
	// workloadByHostIDIndex indexes Workloads by their Status.HostID so
	// the host finalizer can fan out to assigned workloads without
	// scanning every Workload in the cluster.
	workloadByHostIDIndex = "status.hostId"
)

// HostReconciler reconciles a Host object
type HostReconciler struct {
	client.Client
	apiReader          client.Reader
	deleteSlots        *semaphore.Weighted
	Scheme             *runtime.Scheme
	Bus                wasmbus.Bus
	UnreachableTimeout time.Duration
	CPUThreshold       float64
	MemoryThreshold    float64
	// OperatorNamespace is the namespace the operator itself runs in. Every
	// Host object is created here regardless of where the underlying host
	// pod runs; tenant attribution lives on the Host's Environment field.
	OperatorNamespace string
	// RetiredHosts rejects heartbeats from removed Hosts and Pods.
	RetiredHosts *RetiredHosts

	// fleet gates host deletion; the heartbeat subscription writes to it.
	fleet fleetWitness

	reconciler condition.AnyConditionedReconciler
}

// fleetWitness records whether the operator is hearing the fleet.
//
// A host's probe and its pushed heartbeats both travel over the operator's one
// NATS connection, so a deaf operator sees every host fall silent at once and
// deleteUnresponsiveHost deletes them all, each finalizer taking its Workloads
// with it. Arrival is the evidence, not the connection's own state: NATS can
// hold the socket up while it has lost its routes to the hosts, or has dropped
// this subscription for overrunning its backlog.
//
// The signal is fleet-wide, so it catches total deafness only. A partition that
// isolates some hosts while others keep publishing still reaps the unreachable
// ones, as it did before this existed.
type fleetWitness struct {
	mu sync.Mutex
	// lastHeard is when a heartbeat from any host last arrived.
	lastHeard time.Time
	// heardSince is when the operator resumed hearing the fleet after its most
	// recent gap, or the zero time while it is hearing nothing.
	heardSince time.Time
}

// heard records a heartbeat arriving from some host.
func (w *fleetWitness) heard(now time.Time) {
	w.mu.Lock()
	defer w.mu.Unlock()
	w.lastHeard = now
}

// observe advances the grace period, or clears it if nothing has been heard
// within window. It must run on every reconcile rather than only when a host
// looks silent, or the clock reads zero through a healthy uptime and the first
// host to genuinely die waits an extra window to be reaped.
func (w *fleetWitness) observe(now time.Time, window time.Duration) {
	w.mu.Lock()
	defer w.mu.Unlock()

	if w.lastHeard.IsZero() || now.Sub(w.lastHeard) >= window {
		w.heardSince = time.Time{}
		return
	}
	if w.heardSince.IsZero() {
		w.heardSince = now
	}
}

// settled reports whether the operator has been hearing the fleet without a gap
// for a full window. It re-checks arrival itself rather than trusting the last
// observe: callers reach it after a heartbeat probe that can burn
// hostHeartbeatTimeout, and the fleet can fall silent inside that.
//
// The gap is what makes recent arrival alone insufficient: hosts publish every
// 15s, so for that long after the bus returns a live host has yet to be heard
// from while its neighbours have already ticked. Requiring the whole window
// keeps the ones that have not ticked from being condemned on their neighbours.
func (w *fleetWitness) settled(now time.Time, window time.Duration) bool {
	w.mu.Lock()
	defer w.mu.Unlock()

	if w.lastHeard.IsZero() || now.Sub(w.lastHeard) >= window {
		return false
	}
	if w.heardSince.IsZero() {
		return false
	}
	return now.Sub(w.heardSince) >= window
}

func (r *HostReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	return r.reconciler.Reconcile(ctx, req)
}

func (r *HostReconciler) reconcileReporting(ctx context.Context, host *runtimev1alpha1.Host) error {
	// Reporting is the first condition, so this runs on every reconcile pass
	// that can reach the readiness verdict.
	r.fleet.observe(time.Now(), r.UnreachableTimeout)

	client := NewWashHostClient(r.Bus, host.HostID)

	ctx, cancel := context.WithTimeout(ctx, hostHeartbeatTimeout)
	defer cancel()

	heartbeat, err := client.Heartbeat(ctx)
	if err != nil {
		return err
	}

	condition.ForceStatusUpdate(ctx)

	host.Status.SystemCPUUsage = strconv.FormatFloat(float64(heartbeat.GetSystemCpuUsage()), 'f', -1, 32)
	host.Status.SystemMemoryTotal = int64(heartbeat.GetSystemMemoryTotal())
	host.Status.SystemMemoryFree = int64(heartbeat.GetSystemMemoryFree())
	host.Status.ComponentCount = int(heartbeat.GetComponentCount())
	host.Status.WorkloadCount = int(heartbeat.GetWorkloadCount())
	host.Status.OSName = heartbeat.GetOsName()
	host.Status.OSArch = heartbeat.GetOsArch()
	host.Status.OSKernel = heartbeat.GetOsKernel()
	host.Status.Version = heartbeat.GetVersion()
	// During a rolling upgrade hosts can report either capability encoding.
	host.Status.WorkloadIdentity = heartbeat.GetWorkloadIdentity() ||
		heartbeat.GetLabels()["runtime.wasmcloud.dev/accepts-workload-identity"] == "true"

	host.Status.LastSeen = metav1.Now()
	return nil
}

func (r *HostReconciler) reconcileReady(_ context.Context, host *runtimev1alpha1.Host) error {
	if host.Status.AllTrue(runtimev1alpha1.HostConditionReporting) {
		return nil
	}

	now := time.Now()
	if host.Status.LastSeen.Add(r.UnreachableTimeout).After(now) {
		return condition.ErrStatusUnknown(errHostNotReporting)
	}

	// A definite failure here costs the host every Workload on it, so it is
	// only reachable once the operator has been hearing the rest of the fleet
	// long enough that this host's silence is the host's own.
	if !r.fleet.settled(now, r.UnreachableTimeout) {
		return condition.ErrStatusUnknown(
			fmt.Errorf("host has not reported recently, but the operator has not been hearing the fleet for %s", r.UnreachableTimeout))
	}

	return fmt.Errorf("host has not reported recently")
}

// finalize deletes all Workload objects assigned to this host so that the
// ReplicaSet controller can immediately schedule replacements rather than
// waiting for the unhealthy-workload grace period to expire.
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloads,verbs=get;list;delete
func (r *HostReconciler) finalize(ctx context.Context, host *runtimev1alpha1.Host) error {
	// Indexed list keyed on Status.HostID avoids scanning every Workload
	// in the cluster when a host is finalized. The list is cluster-wide
	// because Workloads live in tenant namespaces while Hosts live in the
	// operator's namespace.
	workloadList := &runtimev1alpha1.WorkloadList{}
	if err := r.List(ctx, workloadList,
		client.MatchingFields{workloadByHostIDIndex: host.HostID},
	); err != nil {
		return err
	}

	deletes, deleteCtx := errgroup.WithContext(ctx)
	for i := range workloadList.Items {
		workload := &workloadList.Items[i]
		if workload.DeletionTimestamp != nil {
			continue
		}
		if err := r.deleteSlots.Acquire(deleteCtx, 1); err != nil {
			break
		}
		deletes.Go(func() error {
			defer r.deleteSlots.Release(1)
			if err := deleteCtx.Err(); err != nil {
				return err
			}
			return r.deleteAssignedWorkload(deleteCtx, workload, host.HostID)
		})
	}

	if err := deletes.Wait(); err != nil {
		return err
	}
	return ctx.Err()
}

// Check both object identity and the observed assignment when deleting. A
// conflict is retried against an uncached read, since assignment or unrelated
// status may have changed since the index was read.
func (r *HostReconciler) deleteAssignedWorkload(ctx context.Context, workload *runtimev1alpha1.Workload, hostID string) error {
	_, err := deleteObservedWithReread(ctx, r.Client, r.apiReader, workload,
		func() *runtimev1alpha1.Workload { return &runtimev1alpha1.Workload{} },
		func(snapshot *runtimev1alpha1.Workload) rereadVerdict {
			if snapshot.UID != workload.UID || snapshot.Status.HostID != hostID || snapshot.DeletionTimestamp != nil {
				return spareSnapshot
			}
			return deleteSnapshot
		})
	return err
}

// errHostNotReporting is reconcileReady's verdict for a host that has stopped
// answering probes but was seen within UnreachableTimeout.
var errHostNotReporting = errors.New("host is not reporting")

// rebaseHostStatus rebases a conflicted Host status patch onto a fresh read.
// The heartbeat subscriber owns LastSeen too, so a later heartbeat is kept
// rather than rolled back.
//
// A heartbeat newer than anything this pass saw also refutes a not-Ready
// verdict drawn from the older LastSeen: writing it would let
// deleteUnresponsiveHost delete a Host that just reported. Ready is downgraded
// to Unknown instead, which is what the next pass concludes from the new
// LastSeen. The rest of the pass, Reporting included, is still written, so a
// host that heartbeats while its probes fail does not have every pass dropped.
func rebaseHostStatus(fresh, desired *runtimev1alpha1.Host) bool {
	if !fresh.Status.LastSeen.After(desired.Status.LastSeen.Time) {
		return true
	}
	desired.Status.LastSeen = fresh.Status.LastSeen
	if desired.Status.GetCondition(condition.TypeReady).Status == condition.ConditionFalse {
		desired.Status.SetConditions(condition.UnknownCondition(condition.TypeReady, "Reconcile",
			condition.ErrStatusUnknown(errHostNotReporting).Error()))
	}
	return true
}

// deleteUnresponsiveHost is the reconcile post-hook: a Host whose Ready
// condition has resolved to a definite not-ready (neither True nor Unknown)
// is deleted, and its finalizer cleans up assigned workloads. While Ready is
// still Unknown the host is left in place so a recovering host is not deleted
// out from under in-flight heartbeats.
//
// The delete is guarded by the observed resource version, so a write since the
// read (often this pass's own status patch, not yet in the cache) conflicts.
// That is expected: the Host is reread uncached and the decision made again,
// rather than failing the pass into backoff.
func (r *HostReconciler) deleteUnresponsiveHost(ctx context.Context, host *runtimev1alpha1.Host) error {
	_, err := deleteObservedWithReread(ctx, r.Client, r.apiReader, host,
		func() *runtimev1alpha1.Host { return &runtimev1alpha1.Host{} },
		func(snapshot *runtimev1alpha1.Host) rereadVerdict {
			// A replacement, or a Host whose deletion is already under way.
			if snapshot.UID != host.UID || !snapshot.DeletionTimestamp.IsZero() {
				return spareSnapshot
			}
			if snapshot.Status.AllTrue(condition.TypeReady) || snapshot.Status.AnyUnknown(condition.TypeReady) {
				return spareSnapshot
			}
			// Delete unresponsive host; the finalizer will clean up assigned workloads.
			return deleteSnapshot
		})
	return err
}

// SetupWithManager sets up the controller with the Manager.
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=hosts,verbs=get;list;watch;create;update;patch;delete
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=hosts/status,verbs=get;update;patch
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=hosts/finalizers,verbs=update

func (r *HostReconciler) SetupWithManager(mgr ctrl.Manager) error {
	r.apiReader = mgr.GetAPIReader()
	// Share the delete budget across all Host cleanup workers.
	r.deleteSlots = semaphore.NewWeighted(hostFinalizeDeleteConcurrency)
	reconciler := condition.NewConditionedReconciler(
		r.Client,
		r.Scheme,
		&runtimev1alpha1.Host{},
		hostReconcileInterval)
	// Cleanup can finish while a heartbeat probe is in flight. Its status must
	// not overwrite a same-name replacement or a newer heartbeat's LastSeen.
	// Heartbeats patch LastSeen often, so a conflict is expected: reapply the
	// pass to the same Host rather than dropping its Ready transition and
	// post-hooks, keeping whichever LastSeen is newer. A heartbeat that refutes
	// a not-Ready verdict turns it into Unknown (see rebaseHostStatus).
	reconciler.RetryStatusConflicts(r.apiReader, rebaseHostStatus)

	reconciler.SetFinalizer(hostFinalizerName, r.finalize)
	cleanup := reconciler.SeparateFinalizer()
	reconciler.SetCondition(runtimev1alpha1.HostConditionReporting, r.reconcileReporting)
	reconciler.SetCondition(condition.TypeReady, r.reconcileReady)

	reconciler.AddPostHook(r.deleteUnresponsiveHost)

	r.reconciler = reconciler

	statusUpdater := &hostStatusUpdater{
		bus:               r.Bus,
		client:            r.Client,
		operatorNamespace: r.OperatorNamespace,
		fleet:             &r.fleet,
		retiredHosts:      r.RetiredHosts,
		apiReader:         r.apiReader,
	}
	if err := mgr.Add(statusUpdater); err != nil {
		return err
	}

	// Index Workloads by Status.HostID so finalize can fan out to all
	// workloads assigned to a host via a direct field-indexed list rather
	// than scanning every Workload in the cluster.
	if err := mgr.GetFieldIndexer().IndexField(
		context.Background(),
		&runtimev1alpha1.Workload{},
		workloadByHostIDIndex,
		func(obj client.Object) []string {
			workload, ok := obj.(*runtimev1alpha1.Workload)
			if !ok || workload.Status.HostID == "" {
				return nil
			}
			return []string{workload.Status.HostID}
		},
	); err != nil {
		return err
	}

	if err := ctrl.NewControllerManagedBy(mgr).
		For(&runtimev1alpha1.Host{}, builder.WithPredicates(predicate.GenerationChangedPredicate{})).
		Named("workload-host").
		WithOptions(hostControllerOptions(mgr.GetControllerOptions())).
		Complete(r); err != nil {
		return err
	}

	// Cleanup has its own queue: even when every cleanup worker is blocked on
	// deletes, live Hosts can still become Ready. Include deleting objects in
	// the initial list so interrupted cleanup resumes after an operator restart.
	return ctrl.NewControllerManagedBy(mgr).
		For(&runtimev1alpha1.Host{}, builder.WithPredicates(hostCleanupPredicate())).
		Named("workload-host-cleanup").
		WithOptions(controller.Options{MaxConcurrentReconciles: hostCleanupConcurrency}).
		Complete(boundCleanupPass(cleanup, hostCleanupPassTimeout))
}

// boundCleanupPass runs each cleanup pass under timeout. A pass that runs out of
// time is requeued rather than failed: the Workloads it deleted stay deleted,
// and the next pass lists only the ones still assigned, so the other worker
// and the Hosts queued behind it get a turn in between.
func boundCleanupPass(cleanup reconcile.Reconciler, timeout time.Duration) reconcile.Reconciler {
	return reconcile.Func(func(ctx context.Context, req reconcile.Request) (reconcile.Result, error) {
		passCtx, cancel := context.WithTimeout(ctx, timeout)
		defer cancel()
		result, err := cleanup.Reconcile(passCtx, req)
		if err != nil && ctx.Err() == nil && errors.Is(passCtx.Err(), context.DeadlineExceeded) {
			ctrl.LoggerFrom(ctx).Info("Host cleanup pass ran out of time; requeueing", "host", req.Name, "timeout", timeout)
			return reconcile.Result{RequeueAfter: time.Second}, nil
		}
		return result, err
	})
}

// minHostWorkers keeps Host passes moving while one waits out a heartbeat
// probe to an unreachable host. Retiring Hosts are finalized by the separate
// workload-host-cleanup controller, so they no longer hold these workers.
const minHostWorkers = 2

// hostControllerOptions honors explicit manager tuning for the Host controller
// (its GroupKind entry first, then the manager-wide value, as the builder
// resolves them) but never drops below minHostWorkers.
func hostControllerOptions(manager config.Controller) controller.Options {
	workers := manager.GroupKindConcurrency[runtimev1alpha1.GroupVersion.WithKind("Host").GroupKind().String()]
	if workers == 0 {
		workers = manager.MaxConcurrentReconciles
	}
	return controller.Options{MaxConcurrentReconciles: max(minHostWorkers, workers)}
}

// hostCleanupPredicate admits a Host once when it starts deleting, and on the
// initial list. Later updates (heartbeats) are ignored; failed cleanup requeues
// with backoff.
func hostCleanupPredicate() predicate.Funcs {
	deleting := func(obj client.Object) bool { return !obj.GetDeletionTimestamp().IsZero() }
	return predicate.Funcs{
		CreateFunc: func(e event.CreateEvent) bool { return deleting(e.Object) },
		UpdateFunc: func(e event.UpdateEvent) bool {
			return !deleting(e.ObjectOld) && deleting(e.ObjectNew)
		},
		DeleteFunc:  func(event.DeleteEvent) bool { return false },
		GenericFunc: func(e event.GenericEvent) bool { return deleting(e.Object) },
	}
}

type hostStatusUpdater struct {
	bus    wasmbus.Bus
	client client.Client
	// operatorNamespace is the namespace every Host object is created in.
	operatorNamespace string
	// fleet is stamped on every heartbeat that arrives.
	fleet *fleetWitness
	// retiredHosts rejects late heartbeats after a Pod disappears.
	retiredHosts *RetiredHosts
	// apiReader reads past the cache, which can lag a Host's deletion.
	apiReader client.Reader
}

func (h *hostStatusUpdater) Start(ctx context.Context) error {
	subscription, err := h.bus.Subscribe("runtime.operator.heartbeat.>", 100)
	if err != nil {
		return err
	}

	log := ctrl.LoggerFrom(ctx).WithName("host-status-updater")

	subscription.Handle(func(msg *wasmbus.Message) {
		h.handleHeartbeat(ctx, log, msg.Subject, msg.Data)
	})

	<-ctx.Done()
	return subscription.Drain()
}

// retiredHostGone reads past the cache, which can still show the Host just
// deleted with no deletion timestamp.
func retiredHostGone(ctx context.Context, reader client.Reader, key types.NamespacedName, uid types.UID) (bool, error) {
	host := &runtimev1alpha1.Host{}
	if err := reader.Get(ctx, key, host); err != nil {
		if apierrors.IsNotFound(err) {
			return true, nil
		}
		return false, err
	}
	return host.UID != uid, nil
}

// handleHeartbeat accepts only the subject's host ID and refuses name takeovers.
// Existing Host writes require the resource version checked by the handler.
func (h *hostStatusUpdater) handleHeartbeat(ctx context.Context, log logr.Logger, subject string, data []byte) {
	var req runtimev2.HostHeartbeat
	if err := protojson.Unmarshal(data, &req); err != nil {
		log.Error(err, "failed to decode heartbeat message")
		return
	}

	hostID, ok := strings.CutPrefix(subject, "runtime.operator.heartbeat.")
	if !ok || hostID == "" || strings.ContainsAny(hostID, ".*> \t\r\n") || req.Id != hostID {
		log.Error(fmt.Errorf("heartbeat ID does not match its subject"), "rejecting heartbeat", "subject", subject, "hostID", req.Id)
		return
	}

	// Stamped before the bookkeeping below, which can fail on its own: arrival
	// is what proves the path from hosts to the operator works.
	h.fleet.heard(time.Now())
	var startedAt time.Time
	if req.GetStartedAt() != nil {
		startedAt = req.GetStartedAt().AsTime()
	}
	if h.retiredHosts.retiredID(req.Id, req.Hostname, startedAt) || h.retiredHosts.fromRetiredPod(req.Hostname, startedAt) {
		return
	}
	// A replacement under a retired ID waits for the retired Host to go: its
	// cleanup removes Workloads by host ID, the replacement's among them.
	if key, uid, ok := h.retiredHosts.awaitedHost(req.Id); ok {
		gone, err := retiredHostGone(ctx, h.apiReader, key, uid)
		if err != nil {
			log.Error(err, "failed to check for the retired Host", "host", key.Name, "hostID", req.Id)
		}
		if !gone {
			return
		}
		h.retiredHosts.hostGone(req.Id, uid)
	}

	// Every Host object lives in the operator's own namespace. Tenant
	// attribution is recorded on the Host's Environment field,
	// populated verbatim from req.Environment — the heartbeat is the
	// source of truth and is not validated against cluster state.
	host := &runtimev1alpha1.Host{
		TypeMeta: metav1.TypeMeta{
			APIVersion: runtimev1alpha1.GroupVersion.String(),
			Kind:       "Host",
		},
		ObjectMeta: metav1.ObjectMeta{
			Name:      req.FriendlyName,
			Namespace: h.operatorNamespace,
			Labels:    req.GetLabels(),
		},
		HostID:        req.Id,
		Hostname:      req.Hostname,
		HTTPPort:      req.HttpPort,
		Environment:   req.GetEnvironment(),
		ReservedPorts: reservedPortsFromLabels(req.GetLabels()),
	}
	// Read the current state from the cache to see if the values in the heartbeat changed.
	existing := &runtimev1alpha1.Host{}
	getErr := h.client.Get(ctx,
		types.NamespacedName{Name: req.FriendlyName, Namespace: h.operatorNamespace},
		existing)
	if getErr != nil && !apierrors.IsNotFound(getErr) {
		log.Error(getErr, "failed to read Host resource", "host", req.FriendlyName, "hostID", req.Id)
		return
	}

	if getErr == nil && existing.HostID != hostID {
		log.Error(fmt.Errorf("host name belongs to another host ID"), "rejecting heartbeat", "host", req.FriendlyName, "hostID", hostID)
		return
	}

	// A host keeps heartbeating while its Pod drains, after the Pod's Host was
	// deleted. Recreating the Host would offer the draining host new Workloads.
	if apierrors.IsNotFound(getErr) {
		draining, err := hostPodDraining(ctx, h.client, req.Hostname)
		if err != nil {
			log.Error(err, "failed to check for a draining host Pod", "host", req.FriendlyName, "hostID", req.Id)
		}
		if draining {
			return
		}
	}

	switch {
	case apierrors.IsNotFound(getErr):
		// Create must fail if another host claimed this name after the read.
		if err := h.client.Create(ctx, host, client.FieldOwner("host-status-updater")); err != nil {
			log.Error(err, "failed to create Host resource", "host", req.FriendlyName, "hostID", hostID)
			return
		}
	case hostSpecChanged(existing, host):
		// A merge patch from the read object clears dropped labels and fields,
		// and its resource version fails the patch if the Host changed since.
		next := existing.DeepCopy()
		next.Labels = host.Labels
		next.Hostname = host.Hostname
		next.HTTPPort = host.HTTPPort
		next.Environment = host.Environment
		next.ReservedPorts = host.ReservedPorts
		if err := h.client.Patch(ctx, next,
			client.MergeFromWithOptions(existing, client.MergeFromWithOptimisticLock{}),
			client.FieldOwner("host-status-updater")); err != nil {
			log.Error(err, "failed to patch Host resource", "host", req.FriendlyName, "hostID", hostID)
			return
		}
		host = next
	default:
		host = existing
	}

	// Patch only LastSeen on the status subresource. The measured system/OS
	// fields are written by reconcileReporting and must not be touched here.
	statusPatch, err := hostStatusPatch(host.ResourceVersion)
	if err != nil {
		log.Error(err, "failed to build Host status patch", "host", req.FriendlyName, "hostID", req.Id)
		return
	}
	if err := h.client.Status().Patch(ctx, host, client.RawPatch(types.MergePatchType, statusPatch)); err != nil {
		log.Error(err, "failed to update Host status", "host", req.FriendlyName, "hostID", req.Id)
	}
}

// hostSpecChanged returns true if any of the stored metadata
// spec fields differs from what the heartbeat returns
func hostSpecChanged(existing, next *runtimev1alpha1.Host) bool {
	return existing.HostID != next.HostID ||
		existing.Hostname != next.Hostname ||
		existing.HTTPPort != next.HTTPPort ||
		existing.Environment != next.Environment ||
		!slices.Equal(existing.ReservedPorts, next.ReservedPorts) ||
		!maps.Equal(existing.Labels, next.Labels)
}

// hostStatusPatch builds a JSON merge patch for the Host status subresource
// that always refreshes LastSeen.
func hostStatusPatch(resourceVersion string) ([]byte, error) {
	patch := map[string]any{"status": map[string]any{"lastSeen": metav1.Now()}}
	if resourceVersion != "" {
		patch["metadata"] = map[string]any{"resourceVersion": resourceVersion}
	}
	return json.Marshal(patch)
}
