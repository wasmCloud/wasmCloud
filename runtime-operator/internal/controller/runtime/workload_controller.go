package runtime

import (
	"cmp"
	"context"
	"errors"
	"fmt"
	"math/rand/v2"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"golang.org/x/time/rate"
	corev1 "k8s.io/api/core/v1"
	apiequality "k8s.io/apimachinery/pkg/api/equality"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/labels"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/tools/events"
	"k8s.io/client-go/util/workqueue"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/handler"
	"sigs.k8s.io/controller-runtime/pkg/predicate"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
	"sigs.k8s.io/controller-runtime/pkg/source"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/workloadidentity"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
)

const (
	workloadReconcileInterval = 30 * time.Second
	workloadStartTimeout      = 60 * time.Second
	workloadStatusTimeout     = 5 * time.Second
	workloadStopTimeout       = 30 * time.Second
	// workloadEvictionStopTimeout bounds how long one eviction holds the
	// controller's worker on a host that is not answering.
	workloadEvictionStopTimeout   = 5 * time.Second
	workloadFinalizerName         = "runtime.wasmcloud.dev/workload-finalizer"
	workloadSchedulableHostsIndex = "spec.isSchedulable"
	// hostEnvironmentIndex indexes Hosts by their Environment field for
	// O(1) lookup when scheduling enforces tenant isolation. The
	// Environment value is whatever the host self-reported in its
	// heartbeat (typically a namespace); the Host object itself always
	// lives in the operator's namespace.
	hostEnvironmentIndex = "spec.environment"
	// workloadUnplacedIndex indexes the Workloads waiting for a host, so a Host
	// becoming schedulable looks at those alone rather than at every Workload.
	workloadUnplacedIndex = "status.unplaced"
	// workloadReplicaSetLegacyAnnotation is an older spelling of
	// workloadReplicaSetNameAnnotation that the host still reads.
	workloadReplicaSetLegacyAnnotation = "runtime.wasmcloud.dev/workload-replicaset"
	workloadKind                       = "Workload"
	workloadReplicaSetKind             = "WorkloadReplicaSet"
	workloadDeploymentKind             = "WorkloadDeployment"
	// hostAcceptsOwnerLabel is set by hosts that read Workload.owner. Older
	// hosts refuse a start request with a field they do not know.
	hostAcceptsOwnerLabel = "runtime.wasmcloud.dev/accepts-workload-owner"
	// hostVerifiesIdentityLeasesLabel is reported from the host's verifier configuration.
	hostVerifiesIdentityLeasesLabel = "runtime.wasmcloud.dev/verifies-identity-leases"
	// reasonOwnerChanged refuses a placement whose owner differs from the one
	// recorded in status.owner.
	reasonOwnerChanged = "OwnerChanged"
	// reasonOwnerUnverified holds a placement whose controller cannot be shown
	// to have made the Workload. It is retried, since a deployment names a new
	// set only after creating it.
	reasonOwnerUnverified = "OwnerUnverified"
)

// WorkloadReconciler reconciles a Workload object
type WorkloadReconciler struct {
	// IdentityLeases signs grants from operator-controlled identity policies.
	IdentityLeases *workloadidentity.Signer
	APIReader      client.Reader
	objectSlots    hostSlots
	busyWaits      busyBackoff
	statusBatches  *statusBatches
	client.Client
	ReadyRequeueInterval time.Duration
	Concurrency          int
	CleanupConcurrency   int
	HostConcurrency      int
	liveSlots            hostSlots
	cleanupSlots         hostSlots
	startSlots           hostSlots
	liveWake             chan event.GenericEvent
	cleanupWake          chan event.GenericEvent
	startWake            chan event.GenericEvent
	replayWake           chan event.GenericEvent
	cleanupStalls        stalledHosts
	// stopLocks serializes a pending stop's replay with a start of the same
	// workload on the same host, keyed by the record's name.
	stopLocks hostSlots
	Bus       wasmbus.Bus
	Recorder  events.EventRecorder
	// OperatorNamespace is the namespace every Host CRD lives in. The
	// scheduler always lists Hosts in this namespace; tenant boundaries
	// are enforced via the Host.Environment field, not via Host.Namespace.
	OperatorNamespace string
	// AllowSharedHosts controls whether a Workload may schedule onto a Host
	// whose Environment differs from the Workload's own namespace (via
	// Spec.Environment). When false, cross-tenant scheduling is rejected
	// and a Warning Event is recorded on the Workload.
	AllowSharedHosts bool
	// PublishedPortRanges lists the real ports each namespace's Workloads
	// may publish. A namespace it does not list may publish none.
	PublishedPortRanges PublishedPortRanges
	// siblingPlacements spreads a ReplicaSet's replicas across hosts.
	siblingPlacements siblingPlacements
	// EvictionLimiter paces stopping workloads placed outside the
	// Environment they may run in. Nil stops them all as they are found.
	EvictionLimiter *rate.Limiter
	// RetiredHosts identifies hosts whose Pods are terminating. Their stop
	// records remain replayable even when their heartbeats cannot register
	// them for placement again.
	RetiredHosts *RetiredHosts
	// stalledHosts, pinnedWaits and startWaits are this process's memory only.
	// A restart or a new leader starts them empty: each stalled host gets one
	// fresh stop attempt, each pinned wait still under way is recorded once
	// more, and each start held back is sent at once.
	stalledHosts stalledHosts
	// pinnedWaits maps the UID of a Workload waiting for its pinned host to
	// register to that host's ID, once the wait has been recorded.
	pinnedWaits sync.Map
	// startWaits maps the UID of a Workload whose last start its host turned
	// down to a startWait.
	startWaits sync.Map
	reconciler condition.AnyConditionedReconciler
}

// startWait holds back a Workload's next start after its host turned one down.
// The host's reason can differ each time, such as a memory reading, and the
// status write each new reason makes sets off the next pass at once. Once
// Placement records the reason, the next start to that host for that spec
// waits a reconcile interval instead.
type startWait struct {
	hostID     string
	generation int64
	reason     string
	until      time.Time
}

func (w startWait) holds(workload *runtimev1alpha1.Workload) bool {
	return w.hostID == workload.Status.HostID && w.generation == workload.Generation &&
		w.reason == workload.Status.GetCondition(runtimev1alpha1.WorkloadConditionPlacement).Message &&
		time.Now().Before(w.until)
}

// stalledHosts remembers hosts that did not answer an eviction's stop, so the
// workloads still to be evicted from them wait rather than each spending a
// stop timeout. The wait doubles with each consecutive failure, from one
// eviction stop timeout up to a reconcile interval, so a single blip costs
// the rest of the host's evictions only seconds. A host whose stall ended a
// reconcile interval ago is forgotten, so the map holds only recent failures.
type stalledHosts struct {
	mu     sync.Mutex
	stalls map[string]hostStall
}

type hostStall struct {
	failures int
	until    time.Time
}

func (s *stalledHosts) failed(hostID string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.stalls == nil {
		s.stalls = make(map[string]hostStall)
	}
	now := time.Now()
	for id, stall := range s.stalls {
		if now.Sub(stall.until) > workloadReconcileInterval {
			delete(s.stalls, id)
		}
	}
	stall := s.stalls[hostID]
	stall.failures++
	wait := workloadEvictionStopTimeout << min(stall.failures-1, 8)
	stall.until = now.Add(min(wait, workloadReconcileInterval))
	s.stalls[hostID] = stall
}

func (s *stalledHosts) answered(hostID string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.stalls, hostID)
}

func (s *stalledHosts) stalled(hostID string) bool {
	return s.remaining(hostID) > 0
}

// remaining is how long hostID's stall lasts, zero when it is not stalled.
func (s *stalledHosts) remaining(hostID string) time.Duration {
	s.mu.Lock()
	defer s.mu.Unlock()
	return max(0, time.Until(s.stalls[hostID].until))
}

// NewEvictionLimiter allows ten evictions a second, the rate at which a
// cluster that turns allowSharedHosts off moves its cross-tenant workloads.
func NewEvictionLimiter() *rate.Limiter {
	return rate.NewLimiter(10, 10)
}

func (r *WorkloadReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	return r.reconciler.Reconcile(ctx, req)
}

func (r *WorkloadReconciler) reconcileConfig(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	// Before a host is chosen, check that placement can read everything the
	// start request carries. Once a host is chosen, placement reads it all again.
	if workload.Status.HostID != "" {
		return nil
	}

	_, err := r.materializeWorkload(ctx, workload)
	return err
}

func (r *WorkloadReconciler) reconcileHostSelection(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	if workload.Status.HostID != "" {
		return r.evictOutsideEnvironment(ctx, workload)
	}

	if !workload.Status.AllTrue(runtimev1alpha1.WorkloadConditionConfig) {
		return condition.ErrStatusUnknown(fmt.Errorf("waiting for config"))
	}

	if err := r.denyPublishedPort(workload); err != nil {
		return err
	}

	condition.ForceStatusUpdate(ctx)
	// A read that predates the recorded HostID would pick a second host and
	// overwrite the first after the start already went to it.
	condition.RequireOptimisticLock(ctx)
	if workload.Spec.HostID != "" {
		environment, err := hostEnvironmentFilter(r.AllowSharedHosts, workload.Namespace, &workload.Spec)
		if err != nil {
			return r.denyEnvironment(workload, "Reject", err)
		}
		host, err := r.lookupHostByID(ctx, workload.Spec.HostID)
		if environment != "" {
			// Isolation needs the pinned host's Environment, so a host that
			// cannot be read or is not registered yet is waited on.
			switch {
			case err != nil:
				return err
			case host == nil:
				waiting := condition.ErrStatusUnknown(fmt.Errorf(
					"pinned host %s is not registered, so its Environment cannot be checked", workload.Spec.HostID))
				// Once when the wait begins, not on every pass of it, nor again
				// after a pass that failed some other way.
				if waitedOn, _ := r.pinnedWaits.Swap(workload.UID, workload.Spec.HostID); waitedOn != workload.Spec.HostID && r.Recorder != nil {
					r.Recorder.Eventf(workload, nil, corev1.EventTypeWarning,
						"PinnedHostNotRegistered", "Wait",
						"Pinned host %q has no Host object; placement waits for one so its Environment can be checked",
						workload.Spec.HostID)
				}
				return waiting
			case host.Environment != environment:
				r.pinnedWaits.Delete(workload.UID)
				return r.denyHost(workload, host, environment, "Reject")
			}
			r.pinnedWaits.Delete(workload.UID)
		}
		if err == nil && host != nil && !host.DeletionTimestamp.IsZero() {
			return condition.ErrStatusUnknown(fmt.Errorf("pinned host %s is being deleted", workload.Spec.HostID))
		}
		workload.Status.HostID = workload.Spec.HostID
		// Best-effort lookup of the pinned host's Environment so the
		// ENVIRONMENT status column reflects the host's tenant. A miss
		// here just leaves the field empty; placement will surface the
		// real failure if the HostID is invalid.
		if err == nil && host != nil {
			workload.Status.Environment = host.Environment
		}
		r.recordOwnerWithHost(ctx, workload, host)
		return condition.ErrSkipReconciliation()
	}

	r.pinnedWaits.Delete(workload.UID)
	selectedHost, err := r.findFreeHost(ctx, workload)
	if err != nil {
		return err
	}

	workload.Status.HostID = selectedHost.HostID
	workload.Status.Environment = selectedHost.Environment
	r.recordOwnerWithHost(ctx, workload, selectedHost)
	return condition.ErrSkipReconciliation()
}

// recordOwnerWithHost records the owner in the write that records the host,
// so the start pass finds it durable and spends its start slot on the start
// instead of on recording it. Placement verifies the owner again before any
// start, and records it itself when this could not.
//
// The owner is read from the cache here. A cache that lags its controller
// chain leaves the owner for placement to record, and placement's own read
// past the cache is what a start is authorized by.
func (r *WorkloadReconciler) recordOwnerWithHost(ctx context.Context, workload *runtimev1alpha1.Workload, host *runtimev1alpha1.Host) {
	owner, _, err := r.workloadOwner(ctx, r.Client, workload, host)
	if err != nil {
		return
	}
	// Placement refuses an owner of another kind or name; overwriting the
	// record here would hide that.
	if placed := workload.Status.Owner; placed != nil && (placed.Kind != owner.Kind || placed.Name != owner.Name) {
		return
	}
	workload.Status.Owner = owner
}

func (r *WorkloadReconciler) findFreeHost(ctx context.Context, workload *runtimev1alpha1.Workload) (*runtimev1alpha1.Host, error) {
	hostList := runtimev1alpha1.HostList{}

	environmentFilter, err := hostEnvironmentFilter(r.AllowSharedHosts, workload.Namespace, &workload.Spec)
	if err != nil {
		return nil, r.denyEnvironment(workload, "Reject", err)
	}

	// Every Host object lives in the operator's namespace. Tenant
	// isolation is enforced by an indexed match on Host.Environment, not by
	// Host.Namespace.
	listOpts := []client.ListOption{
		client.InNamespace(r.OperatorNamespace),
		client.MatchingLabels(workload.Spec.HostSelector),
		client.MatchingFields{
			workloadSchedulableHostsIndex: string(condition.ConditionTrue),
		},
	}
	if environmentFilter != "" {
		listOpts = append(listOpts, client.MatchingFields{
			hostEnvironmentIndex: environmentFilter,
		})
	}

	if err := r.List(ctx, &hostList, listOpts...); err != nil {
		return nil, err
	}

	rand.Shuffle(len(hostList.Items), func(i, j int) {
		hostList.Items[i], hostList.Items[j] = hostList.Items[j], hostList.Items[i]
	})
	filter := newHostFilter(r.IdentityLeases, workload.Namespace, &workload.Spec, environmentFilter)
	lacking := 0
	var missingFeatures []string
	candidates := make([]*runtimev1alpha1.Host, 0, len(hostList.Items))
	for i := range hostList.Items {
		host := &hostList.Items[i]
		fits, missing := filter.fits(host)
		if len(missing) > 0 {
			lacking++
			for _, feature := range missing {
				if !slices.Contains(missingFeatures, feature) {
					missingFeatures = append(missingFeatures, feature)
				}
			}
			continue
		}
		if fits {
			candidates = append(candidates, host)
		}
	}
	candidates, clashes, err := r.withoutPublishedPortClashes(ctx, workload, candidates)
	if err != nil {
		return nil, err
	}
	// The candidates were shuffled. Sorted, the message stays the same from
	// one pass to the next, so a stuck Workload does not rewrite its
	// condition, and requeue, on every pass.
	slices.Sort(clashes)
	if len(candidates) == 0 {
		lackingNote := ""
		if lacking > 0 {
			lackingNote = fmt.Sprintf("%d matching host(s) do not advertise %s", lacking, strings.Join(missingFeatures, ", "))
		}
		// A port clash is reported ahead of missing features: the clashing
		// hosts are the ones that could take this Workload, and a rollout
		// reads this reason to free them.
		if len(clashes) > 0 {
			if lackingNote != "" {
				lackingNote = "; " + lackingNote
			}
			return nil, condition.ErrWithReason(reasonPublishedPortsInUse, fmt.Errorf(
				"no suitable host found: every otherwise suitable host already publishes a port this Workload publishes (%s)%s",
				strings.Join(clashes, "; "), lackingNote))
		}
		if lackingNote != "" {
			return nil, fmt.Errorf("no suitable host found: %s", lackingNote)
		}
		return nil, fmt.Errorf("no suitable host found")
	}

	return r.chooseHost(ctx, workload, candidates)
}

// startSpec prepares a workload for a compatible host after recording its verified owner.
func (r *WorkloadReconciler) startSpec(ctx context.Context, workload *runtimev1alpha1.Workload, host *runtimev1alpha1.Host) (*runtimev2.Workload, error) {
	spec, err := r.materializeWorkload(ctx, workload)
	if err != nil {
		return nil, err
	}
	if !supportsIdentity(host, &workload.Spec, r.IdentityLeases != nil) {
		return nil, r.incompatibleHost(ctx, workload, "workload identity capabilities")
	}
	if err := r.checkHostFeatures(ctx, workload, host); err != nil {
		return nil, err
	}
	var names ownerAnnotations
	spec.Owner, names, err = r.placementOwnerForHost(ctx, workload, host)
	if err != nil {
		return nil, err
	}
	spec.Annotations = annotationsForOwner(workload.Annotations, names)
	if spec.Identity != nil && r.IdentityLeases != nil {
		if spec.Owner == nil {
			return nil, errors.New("signed identity leases require a host that accepts verified workload owners")
		}
		spec.Identity, err = r.mintIdentityLease(ctx, workload, spec.Owner)
		if err != nil {
			return nil, err
		}
	}
	return spec, nil
}

// An automatic assignment may already have dispatched a start whose reply was lost.
// capability names what the host lacks, for the status message.
func (r *WorkloadReconciler) incompatibleHost(ctx context.Context, workload *runtimev1alpha1.Workload, capability string) error {
	hostID := workload.Status.HostID
	if workload.Spec.HostID != "" {
		return condition.ErrStatusUnknown(fmt.Errorf("pinned host %s does not report the required %s", hostID, capability))
	}
	if workload.UID == "" {
		return fmt.Errorf("cannot clear a placement lacking %s without its workload UID", capability)
	}
	stopCtx, cancel := context.WithTimeout(ctx, workloadEvictionStopTimeout)
	defer cancel()
	resp, err := NewWashHostClient(r.Bus, hostID).Stop(stopCtx, &runtimev2.WorkloadStopRequest{WorkloadId: string(workload.UID)})
	if err != nil {
		return err
	}
	if resp.GetWorkloadStatus().GetWorkloadState() != runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND {
		return condition.ErrStatusUnknown(fmt.Errorf("waiting for workload to finish stopping on host %s, which lacks %s", hostID, capability))
	}
	workload.Status.HostID = ""
	workload.Status.Environment = ""
	r.startWaits.Delete(workload.UID)
	r.forgetPlacement(workload)
	condition.RequireOptimisticLock(ctx)
	condition.ForceStatusUpdate(ctx)
	condition.ForceRequeue(ctx)
	return condition.ErrStatusUnknown(fmt.Errorf("selecting a host with %s after clearing host %s", capability, hostID))
}

// supportsIdentity is whether host enforces spec's identityRef, if it has one.
// A host that predates identity drops the field and would start the workload
// without its approved-digest check. Signed placement also requires verified
// owner support and a configured lease verifier.
func supportsIdentity(host *runtimev1alpha1.Host, spec *runtimev1alpha1.WorkloadSpec, signed bool) bool {
	if spec.IdentityRef == nil {
		return true
	}
	return host != nil && host.Status.WorkloadIdentity && (!signed ||
		(host.Labels[hostVerifiesIdentityLeasesLabel] == strconv.FormatBool(true) && host.Labels[hostAcceptsOwnerLabel] == strconv.FormatBool(true)))
}

// denyHost records that host's Environment is outside the one the workload may
// be placed in, and returns the error for its condition.
func (r *WorkloadReconciler) denyHost(workload *runtimev1alpha1.Workload, host *runtimev1alpha1.Host, environment, action string) error {
	if r.Recorder != nil {
		r.Recorder.Eventf(workload, nil, corev1.EventTypeWarning,
			"CrossEnvironmentSchedulingDenied", action,
			"Host %q is in Environment %q; this workload in %q may only be placed in %q",
			host.HostID, host.Environment, workload.Namespace, environment,
		)
	}
	return fmt.Errorf("host %s is in Environment %q, but the workload may only be placed in %q",
		host.HostID, host.Environment, environment)
}

// evictOutsideEnvironment stops a placed workload whose host the Environment
// rule does not admit, such as one placed before allowSharedHosts was turned
// off, and clears its placement so host selection runs again under the rule.
//
// Stops are paced by EvictionLimiter, and a heartbeating host that did not
// answer one is skipped for a while (see stalledHosts), so a mass eviction
// neither restarts every workload at once nor holds the controller on a host
// that is not answering.
func (r *WorkloadReconciler) evictOutsideEnvironment(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	hostID := workload.Status.HostID
	environment, denied := hostEnvironmentFilter(r.AllowSharedHosts, workload.Namespace, &workload.Spec)
	if denied == nil && environment == "" {
		return nil
	}
	host, err := r.lookupHostByID(ctx, hostID)
	if err != nil {
		return err
	}
	// A host that is gone is left to placement and sync.
	if denied == nil && (host == nil || host.Environment == environment) {
		return nil
	}

	// Unknown, not an error: the reconcile interval is the retry, rather than
	// a requeue a second later for every workload waiting its turn.
	//
	// Eviction drops a workload it could not stop only from a host known to
	// have failed. One that is merely not reporting, as after a missed
	// heartbeat, may still be running it, and a workload dropped there would
	// keep running on the wrong tenant's host with nothing tracking it.
	failed := hostFailed(host)
	stalled := r.stalledHosts.stalled(hostID)
	if stalled && !failed {
		return condition.ErrStatusUnknown(fmt.Errorf(
			"host %s is outside the allowed Environment and did not answer a stop; retrying", hostID))
	}
	if r.EvictionLimiter != nil && !r.EvictionLimiter.Allow() {
		return condition.ErrStatusUnknown(fmt.Errorf(
			"host %s is outside the allowed Environment; waiting to stop the workload there", hostID))
	}
	switch {
	case stalled:
		// Failed, and it did not answer the last stop: stopOnHost would only
		// spend its timeout to give up on it again.
		ctrl.LoggerFrom(ctx).Info("dropping a workload from a failed host that did not answer a stop",
			"hostID", hostID, "workloadID", string(workload.GetUID()))
		// A failed host can recover still running it: keep the stop pending.
		if err := r.recordPendingStop(ctx, workload); err != nil {
			return err
		}
	default:
		answered, err := r.stopOnHost(ctx, workload, workloadEvictionStopTimeout, hostFailed)
		if answered {
			r.stalledHosts.answered(hostID)
		} else if stopShowsHostStalled(ctx, err) {
			r.stalledHosts.failed(hostID)
		}
		if err != nil {
			return err
		}
		if !answered {
			// stopOnHost gave up on a failed host; keep the stop pending.
			if err := r.recordPendingStop(ctx, workload); err != nil {
				return err
			}
		}
	}

	// Recorded once the stop has gone through, not on every pass before it.
	var reason error
	if denied == nil {
		reason = fmt.Errorf("stopped: %w", r.denyHost(workload, host, environment, "Evict"))
	} else {
		reason = fmt.Errorf("stopped on host %s: %w", hostID, r.denyEnvironment(workload, "Evict", denied))
	}
	workload.Status.HostID = ""
	workload.Status.WorkloadID = ""
	workload.Status.Environment = ""
	r.forgetPlacement(workload)
	// The loop stops at this condition's change, so the ones after it would
	// otherwise still say the workload is placed, synced and ready.
	for _, ct := range []condition.ConditionType{
		runtimev1alpha1.WorkloadConditionPlacement,
		runtimev1alpha1.WorkloadConditionSync,
		condition.TypeReady,
	} {
		workload.Status.SetConditions(condition.UnknownCondition(ct, "Evicted", reason.Error()))
	}
	condition.ForceStatusUpdate(ctx)
	condition.RequireOptimisticLock(ctx)
	return condition.ErrStatusUnknown(reason)
}

// denyPublishedPort refuses to place a Workload that publishes a port outside
// the ranges the operator allows its namespace, so a tenant cannot take a
// port another tenant serves on.
func (r *WorkloadReconciler) denyPublishedPort(workload *runtimev1alpha1.Workload) error {
	port, denied := r.PublishedPortRanges.disallowed(workload.Namespace, &workload.Spec)
	if !denied {
		return nil
	}
	allowed := r.PublishedPortRanges.describe(workload.Namespace)
	if r.Recorder != nil {
		r.Recorder.Eventf(workload, nil, corev1.EventTypeWarning,
			string(reasonPublishedPortNotAllowed), "Reject",
			"Port %d is outside the published ports namespace %q may use (%s)",
			port, workload.Namespace, allowed)
	}
	return condition.ErrWithReason(reasonPublishedPortNotAllowed, fmt.Errorf(
		"port %d is outside the published ports namespace %q may use (%s); the operator's publishedPortRanges grants them",
		port, workload.Namespace, allowed))
}

// denyEnvironment records that the workload's own spec.environment is refused,
// and returns err for its condition.
func (r *WorkloadReconciler) denyEnvironment(workload *runtimev1alpha1.Workload, action string, err error) error {
	if errors.Is(err, errCrossEnvironmentDenied) && r.Recorder != nil {
		r.Recorder.Eventf(workload, nil, corev1.EventTypeWarning,
			"CrossEnvironmentSchedulingDenied", action,
			"Environment %q is outside %q and operator has allowSharedHosts=false",
			workload.Spec.Environment, workload.Namespace,
		)
	}
	return err
}

var errCrossEnvironmentDenied = errors.New("cross-environment scheduling denied")

// hostEnvironmentFilter returns the Host.Environment that a workload with
// spec, in namespace, may be scheduled onto; "" accepts any. It follows the
// AllowSharedHosts × Spec.Environment matrix in namespace-host.md. Default
// mode (AllowSharedHosts=true, Environment unset) imposes no filter, exactly
// preserving the legacy Cluster-scope scheduling behavior.
func hostEnvironmentFilter(allowSharedHosts bool, namespace string, spec *runtimev1alpha1.WorkloadSpec) (string, error) {
	switch {
	case spec.Environment != "" && spec.Environment != namespace:
		// Explicit cross-tenant target.
		if !allowSharedHosts {
			return "", fmt.Errorf(
				"%w: workload targets Environment %q but operator has allowSharedHosts=false",
				errCrossEnvironmentDenied, spec.Environment,
			)
		}
		return spec.Environment, nil
	case spec.Environment != "":
		// Environment explicitly set to the workload's own namespace.
		return namespace, nil
	case !allowSharedHosts:
		// No Environment, sharing disabled — lock to the workload's namespace.
		return namespace, nil
	}
	return "", nil
}

// hostFilter is the test host selection applies to every host it lists for
// a Workload, apart from published ports other Workloads hold. A rollout
// uses the same test before it frees a host for a new revision.
type hostFilter struct {
	spec        *runtimev1alpha1.WorkloadSpec
	selector    labels.Selector
	environment string
	features    []string
	signed      bool
}

// newHostFilter is the filter for a Workload with spec in namespace that may
// be placed in environment ("" for any), under leases (nil when the
// operator signs none).
func newHostFilter(leases *workloadidentity.Signer, namespace string, spec *runtimev1alpha1.WorkloadSpec, environment string) hostFilter {
	return hostFilter{
		spec:        spec,
		selector:    labels.SelectorFromSet(spec.HostSelector),
		environment: environment,
		features:    requiredHostFeatures(leases, namespace, spec),
		signed:      leases != nil,
	}
}

// fits reports whether host can take the Workload, and the features it
// lacks when that is the only reason it cannot.
func (f hostFilter) fits(host *runtimev1alpha1.Host) (bool, []string) {
	if !isSchedulable(host) || !supportsIdentity(host, f.spec, f.signed) ||
		!f.selector.Matches(labels.Set(host.Labels)) ||
		(f.environment != "" && host.Environment != f.environment) {
		return false, nil
	}
	if missing := missingHostFeatures(host, f.features); len(missing) > 0 {
		return false, missing
	}
	return true, nil
}

// requiredHostFeatures lists the host features a start request for spec in
// namespace uses, which a host that does not advertise them would ignore or
// refuse. leases is nil when the operator signs none.
func requiredHostFeatures(leases *workloadidentity.Signer, namespace string, spec *runtimev1alpha1.WorkloadSpec) []string {
	var features []string
	if len(spec.PluginSecretFrom) > 0 {
		features = append(features, runtimev1alpha1.HostFeaturePluginSecretRefs)
	}
	if spec.IdentityRef != nil && leases.LimitsPeerTrustDomains(namespace, spec.IdentityRef.Name) {
		features = append(features, runtimev1alpha1.HostFeatureIdentityPeerTrustDomains)
	}
	if spec.Service != nil && len(spec.Service.Ports) > 0 {
		features = append(features, runtimev1alpha1.HostFeatureServicePorts)
	}
	return features
}

// missingHostFeatures returns the features host does not advertise.
func missingHostFeatures(host *runtimev1alpha1.Host, features []string) []string {
	var missing []string
	for _, feature := range features {
		if !host.HasFeature(feature) {
			missing = append(missing, feature)
		}
	}
	return missing
}

// pluginSecretRefs carries a Workload's PluginSecretFrom onto the wire as
// names only: the host authorizes and resolves them.
func pluginSecretRefs(secretFrom []runtimev1alpha1.PluginSecretReference) ([]*runtimev2.PluginSecretRef, error) {
	if len(secretFrom) == 0 {
		return nil, nil
	}
	refs := make([]*runtimev2.PluginSecretRef, 0, len(secretFrom))
	for _, from := range secretFrom {
		ref := &runtimev2.PluginSecretRef{Name: from.Name}
		if len(from.Keys) > 0 {
			ref.Keys = make(map[string]string, len(from.Keys))
		}
		for _, key := range from.Keys {
			configKey := key.ConfigKey()
			if _, dup := ref.Keys[configKey]; dup {
				return nil, fmt.Errorf("pluginSecretFrom %q delivers secret key %q twice", from.Name, configKey)
			}
			ref.Keys[configKey] = key.Key
		}
		refs = append(refs, ref)
	}
	return refs, nil
}

// isSchedulable reports whether new workloads may be placed on host. A Host
// being deleted stays Ready until it is gone, but its finalizer may already
// have listed the workloads it cleans up, so one placed now would be missed.
func isSchedulable(host *runtimev1alpha1.Host) bool {
	return host.DeletionTimestamp.IsZero() && host.Status.IsAvailable()
}

func schedulableHostIndexValue(rawObj client.Object) []string {
	if host, ok := rawObj.(*runtimev1alpha1.Host); ok && isSchedulable(host) {
		return []string{string(condition.ConditionTrue)}
	}
	return []string{}
}

// unplacedWorkloadIndexValue indexes Workloads not yet placed. That includes
// ones whose host is already chosen but not started on: a pinned Workload in
// shared mode records its pinned host before that Host exists.
func unplacedWorkloadIndexValue(rawObj client.Object) []string {
	workload, ok := rawObj.(*runtimev1alpha1.Workload)
	if !ok || !workload.DeletionTimestamp.IsZero() ||
		workload.Status.GetCondition(runtimev1alpha1.WorkloadConditionPlacement).Status == condition.ConditionTrue {
		return nil
	}
	return []string{string(condition.ConditionTrue)}
}

// workloadsForHost enqueues the unplaced Workloads that host can take. Once its
// condition stops changing, a Workload that found no host otherwise looks again
// only on its reconcile interval, however soon a host arrives.
func (r *WorkloadReconciler) workloadsForHost(ctx context.Context, obj client.Object) []reconcile.Request {
	host, ok := obj.(*runtimev1alpha1.Host)
	if !ok || !isSchedulable(host) {
		return nil
	}
	workloads := &runtimev1alpha1.WorkloadList{}
	if err := r.List(ctx, workloads, client.MatchingFields{workloadUnplacedIndex: string(condition.ConditionTrue)}); err != nil {
		ctrl.LoggerFrom(ctx).Error(err, "listing unplaced Workloads for Host event")
		return nil
	}
	var requests []reconcile.Request
	for i := range workloads.Items {
		workload := &workloads.Items[i]
		switch {
		// A pinned Workload waits for its one host, whatever its selector says.
		case workload.Spec.HostID != "":
			if workload.Spec.HostID != host.HostID {
				continue
			}
		// A host is already chosen; only that host arriving helps.
		case workload.Status.HostID != "":
			if workload.Status.HostID != host.HostID {
				continue
			}
		default:
			if !labels.SelectorFromSet(workload.Spec.HostSelector).Matches(labels.Set(host.Labels)) {
				continue
			}
		}
		filter, err := hostEnvironmentFilter(r.AllowSharedHosts, workload.Namespace, &workload.Spec)
		if err != nil || (filter != "" && filter != host.Environment) {
			continue
		}
		// Placement would refuse this host for an identity workload.
		if !supportsIdentity(host, &workload.Spec, r.IdentityLeases != nil) {
			continue
		}
		// Host selection would also skip a host lacking a feature the Workload
		// uses. A Workload already assigned to this host is still woken, so
		// placement can give the host up.
		if workload.Status.HostID == "" &&
			len(missingHostFeatures(host, requiredHostFeatures(r.IdentityLeases, workload.Namespace, &workload.Spec))) > 0 {
			continue
		}
		requests = append(requests, reconcile.Request{
			NamespacedName: types.NamespacedName{Namespace: workload.Namespace, Name: workload.Name},
		})
	}
	return requests
}

// hostArrivalSpread is how far apart the Workloads woken by one Host becoming
// schedulable are placed. Hosts of a scaled group turn Ready seconds apart;
// placing every waiting Workload the instant the first does would put them all
// on that one Host, and nothing rebalances them later.
const hostArrivalSpread = 3 * time.Second

// ignoreDeletes drops Host delete events: a Host that is going cannot take a
// Workload, though its final cached state may still read as schedulable.
var ignoreDeletes = predicate.Funcs{DeleteFunc: func(event.DeleteEvent) bool { return false }}

// enqueueSpread enqueues what mapFn returns, each after a random delay within
// spread, so the placements the event triggers see the Hosts that arrive just
// after it.
func enqueueSpread(mapFn handler.MapFunc, spread time.Duration) handler.EventHandler {
	add := func(ctx context.Context, obj client.Object, q workqueue.TypedRateLimitingInterface[reconcile.Request]) {
		for _, request := range mapFn(ctx, obj) {
			q.AddAfter(request, rand.N(spread))
		}
	}
	return handler.Funcs{
		CreateFunc: func(ctx context.Context, e event.CreateEvent, q workqueue.TypedRateLimitingInterface[reconcile.Request]) {
			add(ctx, e.Object, q)
		},
		UpdateFunc: func(ctx context.Context, e event.UpdateEvent, q workqueue.TypedRateLimitingInterface[reconcile.Request]) {
			add(ctx, e.ObjectNew, q)
		},
		GenericFunc: func(ctx context.Context, e event.GenericEvent, q workqueue.TypedRateLimitingInterface[reconcile.Request]) {
			add(ctx, e.Object, q)
		},
	}
}

// lookupHostByID finds a Host CRD by HostID. Hosts always live in the
// operator's namespace, so the lookup is namespace-scoped and indexed.
// Returns (nil, nil) when no host matches; an error only on List failure.
func (r *WorkloadReconciler) lookupHostByID(ctx context.Context, hostID string) (*runtimev1alpha1.Host, error) {
	var hosts runtimev1alpha1.HostList
	if err := r.List(ctx, &hosts,
		client.InNamespace(r.OperatorNamespace),
		client.MatchingFields{hostIDIndex: hostID},
	); err != nil {
		return nil, err
	}
	if len(hosts.Items) == 0 {
		return nil, nil
	}
	return &hosts.Items[0], nil
}

// translateServicePorts converts spec-level service ports onto the wire.
//
// Protocol defaults to TCP when unset, as the runtime does. An absent Publish
// stays 0, which the runtime reads as "declared but not published": proto3 has
// no optional scalar to say absent.
func translateServicePorts(ports []runtimev1alpha1.ServicePort) []*runtimev2.Port {
	if len(ports) == 0 {
		return nil
	}
	out := make([]*runtimev2.Port, 0, len(ports))
	for _, p := range ports {
		protocol := p.Protocol
		if protocol == "" {
			protocol = "TCP"
		}
		out = append(out, &runtimev2.Port{
			Name:     p.Name,
			Port:     uint32(p.Port),
			Protocol: protocol,
			Publish:  uint32(p.Publish),
		})
	}
	return out
}

// materializeLocalResources converts a spec-level LocalResources into the
// runtimev2 equivalent, materializing config layers and volume mounts.
func materializeLocalResources(ctx context.Context, c client.Client, namespace string, spec *runtimev1alpha1.LocalResources, label string) (*runtimev2.LocalResources, error) {
	lr := &runtimev2.LocalResources{}
	if spec == nil {
		return lr, nil
	}

	lr.AllowedHosts = spec.AllowedHosts
	lr.AllowedIpNameLookups = spec.AllowedIPNameLookups
	lr.AllowedHostLoopbackPorts = spec.AllowedHostLoopbackPorts
	lr.Config = spec.Config

	if spec.Environment != nil {
		env, err := MaterializeConfigLayer(ctx, c, namespace, spec.Environment)
		if err != nil {
			return nil, fmt.Errorf("materializing local resources config for %s: %w", label, err)
		}
		lr.Environment = env
	}

	if spec.VolumeMounts != nil {
		lr.VolumeMounts = make([]*runtimev2.VolumeMount, 0, len(spec.VolumeMounts))
		for _, vm := range spec.VolumeMounts {
			lr.VolumeMounts = append(lr.VolumeMounts, &runtimev2.VolumeMount{
				Name:      vm.Name,
				MountPath: vm.MountPath,
				ReadOnly:  vm.ReadOnly,
			})
		}
	}

	return lr, nil
}

// injectServiceDNSAliases adds host-aliases to the HostInterfaces the host
// routes incoming wasi:http requests to, p2's incoming-handler and p3's
// handler, so the wash-runtime DynamicRouter accepts requests arriving via
// Kubernetes Service DNS. Aliases the workload already lists come first.
func injectServiceDNSAliases(hostInterfaces []*runtimev2.WitInterface, svcName, namespace string) {
	serviceAliases := []string{
		fmt.Sprintf("%s.%s", svcName, namespace),
		fmt.Sprintf("%s.%s.svc", svcName, namespace),
	}

	for _, hi := range hostInterfaces {
		incoming := slices.Contains(hi.Interfaces, "incoming-handler") || slices.Contains(hi.Interfaces, "handler")
		if hi.Namespace != "wasi" || hi.Package != "http" || !incoming {
			continue
		}
		if hi.Config == nil {
			hi.Config = make(map[string]string)
		}
		// Split as the host reads the list: comma-separated, trimmed, no blanks.
		var aliases []string
		for _, alias := range strings.Split(hi.Config["host-aliases"], ",") {
			if alias = strings.TrimSpace(alias); alias != "" && !slices.Contains(aliases, alias) {
				aliases = append(aliases, alias)
			}
		}
		for _, alias := range serviceAliases {
			if !slices.Contains(aliases, alias) {
				aliases = append(aliases, alias)
			}
		}
		hi.Config["host-aliases"] = strings.Join(aliases, ",")
	}
}

// releaseChosenHost sends a Workload back to host selection, unless it is
// pinned. The optimistic lock keeps a stale read from undoing a later choice.
func (r *WorkloadReconciler) releaseChosenHost(ctx context.Context, workload *runtimev1alpha1.Workload) {
	if workload.Spec.HostID != "" {
		return
	}
	workload.Status.HostID = ""
	workload.Status.Environment = ""
	r.forgetPlacement(workload)
	condition.ForceStatusUpdate(ctx)
	condition.RequireOptimisticLock(ctx)
}

// checkHostFeatures refuses a host that does not act on a feature the
// Workload's start request uses, since it would start the Workload without
// it. A pinned host not registered yet is waited for; a chosen host is
// stopped and given up so another can be selected.
func (r *WorkloadReconciler) checkHostFeatures(ctx context.Context, workload *runtimev1alpha1.Workload, host *runtimev1alpha1.Host) error {
	features := requiredHostFeatures(r.IdentityLeases, workload.Namespace, &workload.Spec)
	if len(features) == 0 {
		return nil
	}
	if host == nil {
		return condition.ErrStatusUnknown(fmt.Errorf("waiting for pinned host %s to report its features", workload.Status.HostID))
	}
	missing := missingHostFeatures(host, features)
	if len(missing) == 0 {
		return nil
	}
	if workload.Spec.HostID == "" {
		return r.incompatibleHost(ctx, workload, "host features "+strings.Join(missing, ", "))
	}
	return fmt.Errorf("host %s does not advertise %s, which this Workload uses", host.HostID, strings.Join(missing, ", "))
}

func (r *WorkloadReconciler) reconcilePlacement(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	if workload.Status.HostID == "" {
		return condition.ErrStatusUnknown(fmt.Errorf("waiting for Host Selection"))
	}
	// don't replace
	if workload.Status.WorkloadID != "" {
		return nil
	}
	// Host selection can finish during a live pass. Only the start controller
	// may send the RPC; its watch sees the persisted assignment afterward.
	if r.startWake != nil && ctx.Value(startWorkerKey{}) != true {
		return condition.ErrStatusUnknown(fmt.Errorf("waiting to start on host %s", workload.Status.HostID))
	}

	// The cache can advance between budget admission and this pipeline's
	// read. A reassignment needs its own host's slot before any start is sent.
	if hostID, ok := ctx.Value(startBudgetKey{}).(string); ok && hostID != workload.Status.HostID {
		condition.ForceRequeue(ctx)
		return condition.ErrStatusUnknown(fmt.Errorf("host assignment changed after start admission; retrying"))
	}

	// The host may have gone, or started deleting, after it was chosen. Its
	// finalizer has listed its Workloads already, so one started there now is
	// missed. A pinned host that is not registered yet is still tried.
	host, err := r.lookupHostByID(ctx, workload.Status.HostID)
	if err != nil {
		return err
	}
	goingAway := host != nil && !host.DeletionTimestamp.IsZero()
	if goingAway || (host == nil && workload.Spec.HostID == "") {
		hostID := workload.Status.HostID
		r.releaseChosenHost(ctx, workload)
		return condition.ErrStatusUnknown(fmt.Errorf("host %s is gone or being deleted", hostID))
	}
	if wait, ok := r.startWaits.Load(workload.UID); ok && wait.(startWait).holds(workload) {
		// Placement keeps the host's last answer until the next start.
		return condition.ErrNoop()
	}

	// Cleanup may have completed while a stale live object was still cached.
	// Owner references and annotations can also change without a generation bump.
	// Check durable intent immediately before dispatching a new start. The
	// shared object budget keeps finalization from overlapping this operation.
	if r.APIReader != nil {
		current := &runtimev1alpha1.Workload{}
		if err := r.APIReader.Get(ctx, client.ObjectKeyFromObject(workload), current); err != nil {
			return err
		}
		if current.UID != workload.UID || !current.DeletionTimestamp.IsZero() ||
			current.ResourceVersion != workload.ResourceVersion || current.Status.HostID != workload.Status.HostID ||
			current.Status.WorkloadID != workload.Status.WorkloadID {
			return condition.ErrStatusUnknown(fmt.Errorf("workload changed before start; retrying"))
		}
	}
	// Reusing this host/UID must wait for its old stop to be confirmed.
	// Serialization also keeps a delayed replay from overlapping the start.
	releaseStopLock, ok := r.stopLocks.acquire(pendingStopName(workload.Status.HostID, string(workload.UID)), 1)
	if !ok {
		condition.ForceRequeue(ctx)
		return condition.ErrStatusUnknown(fmt.Errorf("a pending stop for this workload is being replayed on host %s; retrying", workload.Status.HostID))
	}
	defer releaseStopLock()
	if err := r.waitForPendingStop(ctx, workload); err != nil {
		return err
	}
	if err := r.releaseHostOnPublishedPortClash(ctx, workload, host); err != nil {
		return err
	}
	spec, err := r.startSpec(ctx, workload, host)
	if err != nil {
		return err
	}
	req := &runtimev2.WorkloadStartRequest{WorkloadId: string(workload.GetUID()), Workload: spec}

	client := NewWashHostClient(r.Bus, workload.Status.HostID)
	startCtx, cancel := context.WithTimeout(ctx, workloadStartTimeout)
	defer cancel()

	resp, err := client.Start(startCtx, req)
	if err != nil {
		return err
	}
	workloadID, err := placedID(ctx, client, resp)
	if err != nil {
		if resp.GetWorkloadStatus().GetWorkloadState() == runtimev2.WorkloadState_WORKLOAD_STATE_ERROR {
			r.startWaits.Store(workload.UID, startWait{
				hostID:     workload.Status.HostID,
				generation: workload.Generation,
				reason:     err.Error(),
				until:      time.Now().Add(workloadReconcileInterval),
			})
		}
		return err
	}
	if err := r.acknowledgeStartedIdentityLease(ctx, workload, workloadID, spec.Identity, resp.GetWorkloadStatus()); err != nil {
		return err
	}
	r.startWaits.Delete(workload.UID)

	workload.Status.WorkloadID = workloadID
	condition.ForceStatusUpdate(ctx)
	return handToSync(ctx, resp.GetWorkloadStatus())
}

// handToSync ends the Placement of a pass whose start the host accepted. The
// host answered with the status Sync would ask it for next, so a pass holding
// a start slot carries a running or completed answer on to Sync, and records
// the placement and its readiness in one status write. Any other answer is not
// the status of what the host holds, and is left for Sync to ask about.
func handToSync(ctx context.Context, started *runtimev2.WorkloadStatus) error {
	pass, _ := ctx.Value(startPassKey{}).(*startPass)
	if pass == nil {
		return condition.ErrSkipReconciliation()
	}
	switch started.GetWorkloadState() {
	case runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING, runtimev2.WorkloadState_WORKLOAD_STATE_COMPLETED:
		pass.started = started
		return nil
	default:
		return condition.ErrSkipReconciliation()
	}
}

// placementOwnerForHost records the verified owner before the first start and
// returns its wire representation (for hosts that advertise support) along
// with the controller names needed for replica grouping annotations.
func (r *WorkloadReconciler) placementOwnerForHost(ctx context.Context, workload *runtimev1alpha1.Workload, host *runtimev1alpha1.Host) (*runtimev2.WorkloadOwner, ownerAnnotations, error) {
	// Placement authorizes grants from the current controller chain.
	reader := r.APIReader
	if reader == nil {
		reader = r.Client
	}
	owner, names, err := r.workloadOwner(ctx, reader, workload, host)
	if errors.Is(err, errOwnerUnverified) {
		if !errors.Is(err, errSetNotRecorded) {
			r.warn(workload, reasonOwnerUnverified, err)
		}
		return nil, ownerAnnotations{}, condition.ErrWithReason(reasonOwnerUnverified, err)
	} else if err != nil {
		return nil, ownerAnnotations{}, err
	}
	// Only the object read by this name holds it, so a new UID means the old
	// owner is gone and its replacement adopted this Workload.
	if placed := workload.Status.Owner; placed != nil && (placed.Kind != owner.Kind || placed.Name != owner.Name) {
		err := fmt.Errorf("this workload is owned by %s %s, but it was first placed for %s %s; recreate the Workload to run it for its new owner",
			owner.Kind, owner.Name, placed.Kind, placed.Name)
		r.warn(workload, reasonOwnerChanged, err)
		return nil, ownerAnnotations{}, condition.ErrWithReason(reasonOwnerChanged, err)
	}
	// Recorded before any host is asked, so what the host consults during
	// the start, such as an identity issuer, reads the owner it was sent.
	// Host selection usually recorded it already; this is for when it could
	// not, or the owner has since been replaced.
	if placed := workload.Status.Owner; placed == nil || *placed != *owner {
		workload.Status.Owner = owner
		condition.ForceStatusUpdate(ctx)
		condition.RequireOptimisticLock(ctx)
		condition.ForceRequeue(ctx)
		return nil, ownerAnnotations{}, condition.ErrNoop()
	}
	if host == nil || host.Labels[hostAcceptsOwnerLabel] != "true" {
		return nil, names, nil
	}
	return &runtimev2.WorkloadOwner{Kind: owner.Kind, Name: owner.Name, Uid: string(owner.UID)}, names, nil
}

// placedID is the id under which host's answer to a start places the workload.
func placedID(ctx context.Context, host *WashHostClient, resp *runtimev2.WorkloadStartResponse) (string, error) {
	started := resp.GetWorkloadStatus()
	switch state := started.GetWorkloadState(); state {
	case runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING, runtimev2.WorkloadState_WORKLOAD_STATE_COMPLETED:
		if started.GetWorkloadId() == "" {
			return "", fmt.Errorf("host %s answered the start without a workload id", host.HostID)
		}
		return started.GetWorkloadId(), nil
	case runtimev2.WorkloadState_WORKLOAD_STATE_ERROR:
		return heldID(ctx, host, started)
	default:
		return "", fmt.Errorf("host %s answered the start with %s", host.HostID, describeStatus(started))
	}
}

// describeStatus is a host's workload status as its state, then the host's
// message when it gives one.
func describeStatus(status *runtimev2.WorkloadStatus) string {
	if message := status.GetMessage(); message != "" {
		return status.GetWorkloadState().String() + ": " + message
	}
	return status.GetWorkloadState().String()
}

// heldID is the placement a start the host turned down still makes. When the
// host holds the id afterwards, as for a replayed start or a failure it keeps
// for Sync to report, that is the placement. Held as starting or stopping, as
// while the host retries a failed start's cleanup, the id can yet be released,
// so Placement waits with the host's reason.
func heldID(ctx context.Context, host *WashHostClient, refusal *runtimev2.WorkloadStatus) (string, error) {
	refused := fmt.Errorf("host %s did not start the workload: %s",
		host.HostID, cmp.Or(refusal.GetMessage(), refusal.GetWorkloadState().String()))
	workloadID := refusal.GetWorkloadId()
	if workloadID == "" {
		return "", refused
	}
	held, err := heldState(ctx, host, workloadID)
	if err != nil {
		return "", fmt.Errorf("%w; checking for an earlier start: %w", refused, err)
	}
	switch held {
	case runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING, runtimev2.WorkloadState_WORKLOAD_STATE_COMPLETED,
		runtimev2.WorkloadState_WORKLOAD_STATE_ERROR:
		return workloadID, nil
	case runtimev2.WorkloadState_WORKLOAD_STATE_STARTING, runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING:
		return "", condition.ErrStatusUnknown(fmt.Errorf("%w; the host holds the id in %s", refused, held))
	default:
		return "", refused
	}
}

// heldState is the state host holds workloadID in, checked under its own
// deadline rather than what is left of the start's.
func heldState(ctx context.Context, host *WashHostClient, workloadID string) (runtimev2.WorkloadState, error) {
	ctx, cancel := context.WithTimeout(ctx, workloadStatusTimeout)
	defer cancel()
	resp, err := host.Status(ctx, &runtimev2.WorkloadStatusRequest{WorkloadId: workloadID})
	if err != nil {
		return runtimev2.WorkloadState_WORKLOAD_STATE_UNSPECIFIED, err
	}
	// A status request the host could not read is answered with an error
	// state for no workload id, which says nothing about this one.
	status := resp.GetWorkloadStatus()
	if status.GetWorkloadId() != workloadID {
		return runtimev2.WorkloadState_WORKLOAD_STATE_UNSPECIFIED, fmt.Errorf("host %s answered for workload %q with %s",
			host.HostID, status.GetWorkloadId(), describeStatus(status))
	}
	return status.GetWorkloadState(), nil
}

// checkVolumeMounts refuses a mount that names no volume in the spec. The host
// would start the component without it, logging only a warning. Admission
// cannot check this within its cost budget, so the operator does, before a
// host is chosen.
func checkVolumeMounts(spec *runtimev1alpha1.WorkloadSpec) error {
	defined := make(map[string]bool, len(spec.Volumes))
	for _, v := range spec.Volumes {
		defined[v.Name] = true
	}
	check := func(owner string, resources *runtimev1alpha1.LocalResources) error {
		if resources == nil {
			return nil
		}
		for _, m := range resources.VolumeMounts {
			if !defined[m.Name] {
				return fmt.Errorf("%s mounts volume %q, which is not defined in volumes", owner, m.Name)
			}
		}
		return nil
	}
	for _, c := range spec.Components {
		if err := check(fmt.Sprintf("component %q", c.Name), c.LocalResources); err != nil {
			return err
		}
	}
	if spec.Service != nil {
		return check("service", spec.Service.LocalResources)
	}
	return nil
}

// materializeWorkload is the Workload as the host is sent it, without its
// annotations: every ConfigMap, Secret and registry credential it names, read
// from its namespace.
func (r *WorkloadReconciler) materializeWorkload(ctx context.Context, workload *runtimev1alpha1.Workload) (*runtimev2.Workload, error) {
	if err := checkVolumeMounts(&workload.Spec); err != nil {
		return nil, err
	}
	volumes := make([]*runtimev2.Volume, 0, len(workload.Spec.Volumes))
	for _, v := range workload.Spec.Volumes {
		vol := &runtimev2.Volume{
			Name: v.Name,
		}
		// Admission allows at most one type. A volume with none is an
		// emptyDir, said here rather than left to the host's default.
		if v.HostPathVolume != nil {
			vol.VolumeType = &runtimev2.Volume_HostPath{
				HostPath: &runtimev2.HostPathVolume{
					LocalPath: v.HostPathVolume.Path,
				},
			}
		} else {
			vol.VolumeType = &runtimev2.Volume_EmptyDir{EmptyDir: &runtimev2.EmptyDirVolume{}}
		}

		volumes = append(volumes, vol)
	}

	witWorld := &runtimev2.WitWorld{
		HostInterfaces: make([]*runtimev2.WitInterface, 0, len(workload.Spec.HostInterfaces)),
		Components:     make([]*runtimev2.Component, 0, len(workload.Spec.Components)),
	}
	for _, hi := range workload.Spec.HostInterfaces {
		hiConfig, err := MaterializeConfigLayer(ctx, r.Client, workload.Namespace, &hi.ConfigLayer)
		if err != nil {
			return nil, fmt.Errorf("materializing host interface config for %s/%s: %w", hi.Namespace, hi.Package, err)
		}
		witWorld.HostInterfaces = append(witWorld.HostInterfaces, &runtimev2.WitInterface{
			Namespace:  hi.Namespace,
			Package:    hi.Package,
			Version:    hi.Version,
			Interfaces: hi.Interfaces,
			Config:     hiConfig,
			Name:       hi.Name,
		})
	}

	for _, c := range workload.Spec.Components {
		localResources, err := materializeLocalResources(ctx, r.Client, workload.Namespace, c.LocalResources, fmt.Sprintf("component %q", c.Name))
		if err != nil {
			return nil, err
		}

		var imagePullSecret *runtimev2.ImagePullSecret
		if c.ImagePullSecret != nil {
			imagePullSecret, err = MaterializeImagePullSecret(ctx, r.Client, workload.Namespace, c.ImagePullSecret.Name, c.Image)
			if err != nil {
				return nil, fmt.Errorf("materializing image pull secret for component %q: %w", c.Name, err)
			}
		}

		witWorld.Components = append(witWorld.Components, &runtimev2.Component{
			Name:                 c.Name,
			Image:                c.Image,
			ImagePullSecret:      imagePullSecret,
			ImagePullPolicy:      translatePullPolicy(c.ImagePullPolicy),
			PoolSize:             c.PoolSize,
			MaxInvocations:       c.MaxInvocations,
			MaxConcurrency:       c.MaxConcurrency,
			ReclaimWindowSeconds: c.ReclaimWindowSeconds,
			ReclaimMinInstances:  c.ReclaimMinInstances,
			LocalResources:       localResources,
		})
	}

	if workload.Spec.Kubernetes != nil && workload.Spec.Kubernetes.Service != nil {
		injectServiceDNSAliases(witWorld.HostInterfaces, workload.Spec.Kubernetes.Service.Name, workload.Namespace)
	}

	var service *runtimev2.Service
	if s := workload.Spec.Service; s != nil {
		localResources, err := materializeLocalResources(ctx, r.Client, workload.Namespace, s.LocalResources, "service")
		if err != nil {
			return nil, err
		}

		var imagePullSecret *runtimev2.ImagePullSecret
		if s.ImagePullSecret != nil {
			imagePullSecret, err = MaterializeImagePullSecret(ctx, r.Client, workload.Namespace, s.ImagePullSecret.Name, s.Image)
			if err != nil {
				return nil, fmt.Errorf("materializing image pull secret for service: %w", err)
			}
		}

		service = &runtimev2.Service{
			Image:           s.Image,
			ImagePullSecret: imagePullSecret,
			ImagePullPolicy: translatePullPolicy(s.ImagePullPolicy),
			LocalResources:  localResources,
			MaxRestarts:     uint64(s.MaxRestarts),
			Ports:           translateServicePorts(s.Ports),
		}
	}

	var identity *runtimev2.WorkloadIdentity
	if ref := workload.Spec.IdentityRef; ref != nil {
		// Refused rather than started without an identity, for objects
		// admitted before the CRD required a name.
		if ref.Name == "" {
			return nil, errors.New("identityRef must name a WorkloadIdentity")
		}
		identity = &runtimev2.WorkloadIdentity{IdentityRef: ref.Name}
	}

	secretRefs, err := pluginSecretRefs(workload.Spec.PluginSecretFrom)
	if err != nil {
		return nil, err
	}

	return &runtimev2.Workload{
		Namespace:     workload.Namespace,
		Name:          workload.Name,
		WitWorld:      witWorld,
		Volumes:       volumes,
		Service:       service,
		Identity:      identity,
		PluginSecrets: secretRefs,
	}, nil
}

type ownerAnnotations struct {
	daemonSet  string
	replicaSet string
	deployment string
}

// annotationsForOwner copies workload's annotations for the host, replacing
// any controller grouping annotations with the verified names from owners.
// The host groups replicas, and matches plugin secret grants written by name,
// by those names. Grants that name an owner's kind match the owner sent
// alongside instead.
func annotationsForOwner(source map[string]string, owners ownerAnnotations) map[string]string {
	annotations := make(map[string]string, len(source)+2)
	for k, v := range source {
		switch k {
		case workloadDeploymentNameAnnotation, workloadDaemonSetNameAnnotation,
			workloadReplicaSetNameAnnotation, workloadReplicaSetLegacyAnnotation:
			continue
		}
		annotations[k] = v
	}
	if owners.daemonSet != "" {
		annotations[workloadDaemonSetNameAnnotation] = owners.daemonSet
	}
	if owners.replicaSet != "" {
		annotations[workloadReplicaSetNameAnnotation] = owners.replicaSet
	}
	if owners.deployment != "" {
		annotations[workloadDeploymentNameAnnotation] = owners.deployment
	}
	return annotations
}

var errOwnerUnverified = errors.New("owner unverified")

// errSetNotRecorded is a set its deployment has not recorded yet, as while a
// rollout's status write lands. It holds placement without a warning.
var errSetNotRecorded = errors.New("set not recorded")

// inThisAPI reports whether ref names an object of this API group, at any
// version.
func inThisAPI(ref *metav1.OwnerReference) bool {
	if ref == nil {
		return false
	}
	gv, err := schema.ParseGroupVersion(ref.APIVersion)
	return err == nil && gv.Group == runtimev1alpha1.GroupVersion.Group
}

func unverified(format string, args ...any) error {
	return fmt.Errorf("%w: "+format, append([]any{errOwnerUnverified}, args...)...)
}

// workloadOwner is what grants name workload by: its controller, read back by
// UID, whose current template workload's spec must be, or workload itself.
// A set stands for its deployment only while the deployment records it. A
// failed check wraps errOwnerUnverified; any other error is a failed read.
// The chain is read through reader.
func (r *WorkloadReconciler) workloadOwner(ctx context.Context, reader client.Reader, workload *runtimev1alpha1.Workload, host *runtimev1alpha1.Host) (*runtimev1alpha1.WorkloadOwner, ownerAnnotations, error) {
	ref := metav1.GetControllerOf(workload)
	if !inThisAPI(ref) {
		return &runtimev1alpha1.WorkloadOwner{Kind: workloadKind, Name: workload.Name, UID: workload.UID}, ownerAnnotations{}, nil
	}
	key := client.ObjectKey{Namespace: workload.Namespace, Name: ref.Name}
	gone := func(err error) error {
		return cmp.Or(err, unverified("%s %s, which controls this Workload, is gone or was replaced", ref.Kind, ref.Name))
	}
	switch ref.Kind {
	case workloadDaemonSetKind:
		var daemonSet runtimev1alpha1.WorkloadDaemonSet
		if found, err := getOwner(ctx, reader, key, ref, &daemonSet); !found {
			return nil, ownerAnnotations{}, gone(err)
		}
		template := daemonSet.Spec.Template.DeepCopy()
		if err := resolveDaemonSetTemplate(ctx, reader, &daemonSet, template); err != nil {
			return nil, ownerAnnotations{}, err
		}
		want := template.Spec.DeepCopy()
		want.HostID = workload.Spec.HostID
		if workload.Annotations[workloadDaemonSetGenerationAnnotation] != template.Hash() || !apiequality.Semantic.DeepEqual(workload.Spec, *want) {
			return nil, ownerAnnotations{}, unverified("this Workload is not what WorkloadDaemonSet %s makes from its current template", daemonSet.Name)
		}
		// hostId is the one field an instance chooses for itself.
		if host != nil {
			current := &runtimev1alpha1.Host{}
			if err := reader.Get(ctx, client.ObjectKeyFromObject(host), current); err != nil {
				if apierrors.IsNotFound(err) {
					return nil, ownerAnnotations{}, condition.ErrStatusUnknown(fmt.Errorf("host %s is gone or being deleted", workload.Status.HostID))
				}
				return nil, ownerAnnotations{}, err
			}
			if !current.DeletionTimestamp.IsZero() {
				return nil, ownerAnnotations{}, condition.ErrStatusUnknown(fmt.Errorf("host %s is gone or being deleted", workload.Status.HostID))
			}
			host = current
		}
		if host == nil || host.HostID != workload.Spec.HostID || host.HostID != workload.Status.HostID ||
			!labels.SelectorFromSet(template.Spec.HostSelector).Matches(labels.Set(host.Labels)) {
			return nil, ownerAnnotations{}, unverified("host %s is not one WorkloadDaemonSet %s selects", workload.Spec.HostID, daemonSet.Name)
		}
		return &runtimev1alpha1.WorkloadOwner{Kind: workloadDaemonSetKind, Name: daemonSet.Name, UID: daemonSet.UID},
			ownerAnnotations{daemonSet: daemonSet.Name}, nil
	case workloadReplicaSetKind:
		var replicaSet runtimev1alpha1.WorkloadReplicaSet
		if found, err := getOwner(ctx, reader, key, ref, &replicaSet); !found {
			return nil, ownerAnnotations{}, gone(err)
		}
		if workload.Annotations[workloadReplicaSetGenerationAnnotation] != replicaSet.Spec.Template.Hash() ||
			!apiequality.Semantic.DeepEqual(workload.Spec, replicaSet.Spec.Template.Spec) {
			return nil, ownerAnnotations{}, unverified("this Workload is not what WorkloadReplicaSet %s makes from its template", replicaSet.Name)
		}
		deploymentRef := metav1.GetControllerOf(&replicaSet)
		if !inThisAPI(deploymentRef) || deploymentRef.Kind != workloadDeploymentKind {
			return &runtimev1alpha1.WorkloadOwner{Kind: workloadReplicaSetKind, Name: replicaSet.Name, UID: replicaSet.UID},
				ownerAnnotations{replicaSet: replicaSet.Name}, nil
		}
		var deployment runtimev1alpha1.WorkloadDeployment
		key.Name = deploymentRef.Name
		if found, err := getOwner(ctx, reader, key, deploymentRef, &deployment); !found {
			return nil, ownerAnnotations{}, cmp.Or(err, unverified("WorkloadDeployment %s, which controls WorkloadReplicaSet %s, is gone or was replaced", deploymentRef.Name, replicaSet.Name))
		}
		for _, set := range []*runtimev1alpha1.WorkloadReplicaSetReference{deployment.Status.CurrentReplicaSet, deployment.Status.PreviousReplicaSet} {
			if set == nil || set.Name != replicaSet.Name {
				continue
			}
			if set.UID != replicaSet.UID || set.TemplateDigest != replicaSet.Spec.Template.Digest() {
				return nil, ownerAnnotations{}, unverified("WorkloadReplicaSet %s is not the set WorkloadDeployment %s recorded under that name, or its template changed since", replicaSet.Name, deployment.Name)
			}
			return &runtimev1alpha1.WorkloadOwner{Kind: workloadDeploymentKind, Name: deployment.Name, UID: deployment.UID},
				ownerAnnotations{replicaSet: replicaSet.Name, deployment: deployment.Name}, nil
		}
		// %.0w wraps errSetNotRecorded without printing it.
		return nil, ownerAnnotations{}, fmt.Errorf("%w: %.0wWorkloadDeployment %s does not name WorkloadReplicaSet %s as its current or previous set",
			errOwnerUnverified, errSetNotRecorded, deployment.Name, replicaSet.Name)
	default:
		return &runtimev1alpha1.WorkloadOwner{Kind: workloadKind, Name: workload.Name, UID: workload.UID}, ownerAnnotations{}, nil
	}
}

func (r *WorkloadReconciler) warn(workload *runtimev1alpha1.Workload, reason string, err error) {
	if r.Recorder != nil {
		r.Recorder.Eventf(workload, nil, corev1.EventTypeWarning, reason, "Place", "%s", err.Error())
	}
}

// getOwner reads the object owner names into obj. It reports false, with no
// error, when the object is gone or has been replaced under the same name.
func getOwner(ctx context.Context, reader client.Reader, key client.ObjectKey, owner *metav1.OwnerReference, obj client.Object) (bool, error) {
	err := reader.Get(ctx, key, obj)
	switch {
	case apierrors.IsNotFound(err):
		return false, nil
	case err != nil:
		return false, fmt.Errorf("reading %s %s, which owns this Workload: %w", owner.Kind, owner.Name, err)
	}
	return obj.GetUID() == owner.UID, nil
}

func (r *WorkloadReconciler) reconcileSync(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	if !workload.Status.AllTrue(runtimev1alpha1.WorkloadConditionPlacement) {
		return condition.ErrStatusUnknown(fmt.Errorf("workload is not placed yet"))
	}

	// A draining host still answers status, so the Host is the only sign it
	// is going away. Failing sync lets the ReplicaSet replace the workload.
	host, err := r.lookupHostByID(ctx, workload.Status.HostID)
	if err != nil {
		return err
	}
	if host == nil {
		return fmt.Errorf("host %s no longer exists", workload.Status.HostID)
	}
	if !host.DeletionTimestamp.IsZero() {
		return fmt.Errorf("host %s is being deleted", workload.Status.HostID)
	}

	var status *runtimev2.WorkloadStatus
	// A start this pass sent was answered with the status asked for here.
	if pass, _ := ctx.Value(startPassKey{}).(*startPass); pass != nil && pass.started.GetWorkloadId() == workload.Status.WorkloadID {
		status = pass.started
	}
	if status == nil && r.statusBatches != nil {
		if status, err = r.statusBatches.status(ctx, r, workload); err != nil {
			return err
		}
	}
	if status == nil {
		queryCtx, cancel := context.WithTimeout(ctx, workloadStatusTimeout)
		defer cancel()
		resp, err := NewWashHostClient(r.Bus, workload.Status.HostID).Status(queryCtx,
			&runtimev2.WorkloadStatusRequest{WorkloadId: workload.Status.WorkloadID})
		if err != nil {
			return err
		}
		status = resp.GetWorkloadStatus()
	}

	if state := status.GetWorkloadState(); state == runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING ||
		state == runtimev2.WorkloadState_WORKLOAD_STATE_COMPLETED {
		if state == runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING {
			return r.renewIdentityLease(ctx, workload)
		}
		return nil
	}

	// The host's own reason, not just the state name. `WORKLOAD_STATE_ERROR`
	// on its own is what a `kubectl describe` used to show for a workload the
	// host had already diagnosed precisely — a component whose minimum linear
	// memory exceeds `--default-heap-memory`, say, where the host log names
	// the requirement, the flag and the value to raise it to. This condition
	// message is the only path that reason has to somebody who is not reading
	// host logs, so it carries it.
	// Only an errored workload carries a message; every other state is named
	// by WorkloadState alone, so this does not render the state twice.
	return fmt.Errorf("workload is not operational: %s", describeStatus(status))
}

func (r *WorkloadReconciler) reconcileReady(_ context.Context, workload *runtimev1alpha1.Workload) error {
	if !workload.Status.AllTrue(runtimev1alpha1.WorkloadConditionPlacement, runtimev1alpha1.WorkloadConditionSync) {
		return fmt.Errorf("workload is not placed or not synced")
	}

	return nil
}

func (r *WorkloadReconciler) finalize(ctx context.Context, workload *runtimev1alpha1.Workload) error {
	r.pinnedWaits.Delete(workload.UID)
	r.startWaits.Delete(workload.UID)
	r.forgetPlacement(workload)
	// Don't gate on Placement: it is recorded only after the start returns, so a
	// Workload deleted mid-start would skip the stop and stay running on the host.
	// HostID is set before any start is sent.
	if workload.Status.HostID == "" {
		// nothing to do, no start was ever sent
		return nil
	}
	// A failed stop has already established that this host is unreachable.
	// withHostBudget, the only way cleanup reaches here, applies the give-up
	// policy the stop below would (hostUnavailable) without paying that
	// timeout once for every remaining replica. Persist each unconfirmed stop
	// before allowing the Workload to disappear.
	if dropped, _ := ctx.Value(stalledVerdictKey{}).(bool); dropped {
		return r.recordPendingStop(ctx, workload)
	}
	// Deletion gives up sooner than eviction, on any host not heartbeating:
	// waiting for its Host to be reaped could block the deletion for good.
	answered, err := r.stopOnHost(ctx, workload, workloadStopTimeout, hostUnavailable)
	if answered {
		r.cleanupStalls.answered(workload.Status.HostID)
	} else if stopShowsHostStalled(ctx, err) {
		r.cleanupStalls.failed(workload.Status.HostID)
	}
	if !answered && err == nil {
		return r.recordPendingStop(ctx, workload)
	}
	return err
}

// stalledCleanupGivesUp reports whether a deletion on a stalled host can be
// dropped without another stop: the same hostUnavailable policy finalize's
// stop applies after its timeout. Callers check cleanupStalls first.
func (r *WorkloadReconciler) stalledCleanupGivesUp(ctx context.Context, workload *runtimev1alpha1.Workload) (bool, error) {
	host, err := r.lookupHostByID(ctx, workload.Status.HostID)
	if err != nil {
		return false, err
	}
	if !hostUnavailable(host) {
		return false, nil
	}
	ctrl.LoggerFrom(ctx).Info("dropping workload on a stalled, unavailable host without another stop",
		"hostID", workload.Status.HostID, "workloadID", string(workload.GetUID()))
	return true, nil
}

// hostUnavailable reports whether host is gone or not heartbeating.
func hostUnavailable(host *runtimev1alpha1.Host) bool {
	return host == nil || !host.Status.IsAvailable()
}

// hostFailed reports whether host is gone or known to have failed, rather
// than only not reporting for now.
func hostFailed(host *runtimev1alpha1.Host) bool {
	return host == nil || host.Status.GetCondition(condition.TypeReady).Status == condition.ConditionFalse
}

// hostLookupError marks a stopOnHost failure to read the Host after a failed
// stop, which says nothing about the host itself.
type hostLookupError struct{ err error }

func (e hostLookupError) Error() string { return "look up host after a failed stop: " + e.err.Error() }
func (e hostLookupError) Unwrap() error { return e.err }

// stopShowsHostStalled reports whether a stopOnHost call that did not get an
// answer counts against the host. A cancelled reconcile or a failed Host
// lookup does not: neither is evidence the host stopped answering.
func stopShowsHostStalled(ctx context.Context, err error) bool {
	if ctx.Err() != nil {
		return false
	}
	var lookup hostLookupError
	return !errors.As(err, &lookup)
}

// stopOnHost stops the workload on the host it was placed on. A transport
// failure retries unless giveUp says the host is past waiting for. Explicit
// rejections always retry and count as answers rather than host stalls.
func (r *WorkloadReconciler) stopOnHost(ctx context.Context, workload *runtimev1alpha1.Workload, timeout time.Duration, giveUp func(*runtimev1alpha1.Host) bool) (answered bool, err error) {
	workloadID := string(workload.GetUID())

	client := NewWashHostClient(r.Bus, workload.Status.HostID)
	req := &runtimev2.WorkloadStopRequest{
		WorkloadId: workloadID,
	}

	stopCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	response, err := client.Stop(stopCtx, req)
	if response != nil {
		// An explicit rejection is an answer, so it must retain the finalizer
		// for retry without suppressing the rest of this host's stop calls.
		return true, err
	}
	// A host that may be running the workload is asked again.
	host, lookupErr := r.lookupHostByID(ctx, workload.Status.HostID)
	if lookupErr != nil {
		return false, hostLookupError{lookupErr}
	}
	if !giveUp(host) {
		return false, fmt.Errorf("stop workload on host %s: %w", workload.Status.HostID, err)
	}
	ctrl.LoggerFrom(ctx).Error(err, "failed to stop workload on an unavailable host, dropping it",
		"hostID", workload.Status.HostID, "workloadID", workloadID)
	return false, nil
}

// newReconciler builds the finalizer and condition pipeline Reconcile runs on
// r.Client. Each condition gates the ones after it, so the order is part of
// the behavior.
func (r *WorkloadReconciler) newReconciler() *condition.ConditionedReconciler[*runtimev1alpha1.Workload] {
	reconciler := condition.NewConditionedReconciler(r.Client, r.Scheme(), &runtimev1alpha1.Workload{}, workloadReconcileInterval)
	reconciler.ReadyRequeueIntervalFor(func(workload *runtimev1alpha1.Workload) time.Duration {
		if r.IdentityLeases != nil && workload.Spec.IdentityRef != nil {
			return min(r.ReadyRequeueInterval, workloadidentity.RenewInterval)
		}
		return r.ReadyRequeueInterval
	})
	reconciler.OptimisticStatusWrites()
	if r.IdentityLeases != nil {
		reader := client.Reader(r.Client)
		if r.APIReader != nil {
			reader = r.APIReader
		}
		// A sequence reservation advances status during this pass. Rebase
		// only onto that exact write; any concurrent change still requeues.
		reconciler.RetryStatusConflicts(reader, func(fresh, desired *runtimev1alpha1.Workload) bool {
			return fresh.ResourceVersion == desired.ResourceVersion
		})
	}
	reconciler.BatchStatusUpdates()
	reconciler.SetFinalizer(workloadFinalizerName, r.finalize)
	reconciler.SetCondition(runtimev1alpha1.WorkloadConditionConfig, r.reconcileConfig)
	reconciler.SetCondition(runtimev1alpha1.WorkloadConditionHostSelection, r.reconcileHostSelection)
	reconciler.SetCondition(runtimev1alpha1.WorkloadConditionPlacement, r.reconcilePlacement)
	reconciler.SetCondition(runtimev1alpha1.WorkloadConditionSync, r.reconcileSync)
	reconciler.SetCondition(condition.TypeReady, r.reconcileReady)
	return reconciler
}

// SetupWithManager sets up the controller with the Manager.
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloads,verbs=get;list;watch;create;update;patch;delete
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloads/status,verbs=get;update;patch
// +kubebuilder:rbac:groups=runtime.wasmcloud.dev,resources=workloads/finalizers,verbs=update
// +kubebuilder:rbac:groups="",resources=configmaps,verbs=get;list;watch
// +kubebuilder:rbac:groups="",namespace=system,resources=configmaps,verbs=create;delete
// +kubebuilder:rbac:groups="",resources=secrets,verbs=get;list;watch
// +kubebuilder:rbac:groups="",resources=events,verbs=create;get;list;patch;update;watch

func (r *WorkloadReconciler) SetupWithManager(mgr ctrl.Manager) error {
	r.APIReader = mgr.GetAPIReader()
	if r.Concurrency <= 0 {
		r.Concurrency = DefaultWorkloadConcurrency
	}
	if r.CleanupConcurrency <= 0 {
		r.CleanupConcurrency = DefaultCleanupConcurrency
	}
	r.statusBatches = &statusBatches{}
	r.liveWake = make(chan event.GenericEvent, slotWakeBuffer)
	r.cleanupWake = make(chan event.GenericEvent, slotWakeBuffer)
	r.startWake = make(chan event.GenericEvent, slotWakeBuffer)
	r.replayWake = make(chan event.GenericEvent, slotWakeBuffer)
	if err := mgr.GetFieldIndexer().IndexField(context.Background(), &runtimev1alpha1.Workload{}, statusBucketIndex, statusBucketValue); err != nil {
		return err
	}
	reconciler := r.newReconciler()
	cleanup := reconciler.SeparateFinalizer()
	r.reconciler = r.routeStarts(r.withHostBudget(reconciler, false), false)

	// Index Hosts by HostID for lookupHostByID. WorkloadRouteReconciler reads
	// it too.
	if err := mgr.GetFieldIndexer().IndexField(
		context.Background(),
		&runtimev1alpha1.Host{},
		hostIDIndex,
		func(rawObj client.Object) []string {
			host, ok := rawObj.(*runtimev1alpha1.Host)
			if !ok || host.HostID == "" {
				return nil
			}
			return []string{host.HostID}
		},
	); err != nil {
		return err
	}

	err := mgr.GetFieldIndexer().IndexField(context.Background(), &runtimev1alpha1.Host{}, workloadSchedulableHostsIndex, schedulableHostIndexValue)
	if err != nil {
		return err
	}

	// Index Hosts by their Environment field so findFreeHost can do an
	// O(matching) indexed list when AllowSharedHosts=false or
	// Spec.Environment pins scheduling to a specific tenant.
	if err := mgr.GetFieldIndexer().IndexField(
		context.Background(),
		&runtimev1alpha1.Host{},
		hostEnvironmentIndex,
		func(rawObj client.Object) []string {
			host, ok := rawObj.(*runtimev1alpha1.Host)
			if !ok || host.Environment == "" {
				return nil
			}
			return []string{host.Environment}
		},
	); err != nil {
		return err
	}

	if err := mgr.GetFieldIndexer().IndexField(
		context.Background(),
		&runtimev1alpha1.Workload{},
		workloadUnplacedIndex,
		unplacedWorkloadIndexValue,
	); err != nil {
		return err
	}

	if err := mgr.GetFieldIndexer().IndexField(
		context.Background(),
		&runtimev1alpha1.Workload{},
		workloadPublishedPortIndex,
		publishedPortIndexValue,
	); err != nil {
		return err
	}

	if err := ctrl.NewControllerManagedBy(mgr).
		For(&runtimev1alpha1.Workload{}).
		Watches(&runtimev1alpha1.Host{},
			enqueueSpread(r.workloadsForHost, hostArrivalSpread),
			builder.WithPredicates(hostPlacementChanged, ignoreDeletes)).
		WatchesRawSource(source.Channel(r.liveWake, &handler.EnqueueRequestForObject{})).
		Named("workload-replica").
		WithOptions(controller.Options{MaxConcurrentReconciles: r.Concurrency}).
		Complete(r); err != nil {
		return err
	}
	if err := ctrl.NewControllerManagedBy(mgr).
		For(&runtimev1alpha1.Workload{}, builder.WithPredicates(predicate.NewPredicateFuncs(func(obj client.Object) bool {
			return !obj.GetDeletionTimestamp().IsZero()
		}))).
		WatchesRawSource(source.Channel(r.cleanupWake, &handler.EnqueueRequestForObject{})).
		Named("workload-cleanup").
		WithOptions(controller.Options{MaxConcurrentReconciles: r.CleanupConcurrency}).
		Complete(r.withHostBudget(cleanup, true)); err != nil {
		return err
	}
	if err := ctrl.NewControllerManagedBy(mgr).
		For(&runtimev1alpha1.Workload{}, builder.WithPredicates(predicate.NewPredicateFuncs(needsStart))).
		Watches(&runtimev1alpha1.Host{},
			enqueueSpread(r.workloadsForHost, hostArrivalSpread),
			builder.WithPredicates(hostPlacementChanged, ignoreDeletes)).
		Watches(&runtimev1alpha1.WorkloadDeployment{},
			handler.EnqueueRequestsFromMapFunc(r.unplacedReplicasOf),
			builder.WithPredicates(recordedSetsChanged)).
		WatchesRawSource(source.Channel(r.startWake, &handler.EnqueueRequestForObject{})).
		Named("workload-start").
		WithOptions(controller.Options{MaxConcurrentReconciles: r.Concurrency, NewQueue: newStartQueue}).
		Complete(r.routeStarts(r.withHostBudget(reconciler, false), true)); err != nil {
		return err
	}
	return r.setupStopReplay(mgr)
}

// recordedSetsChanged passes a WorkloadDeployment whose status names a set it
// did not name before.
var recordedSetsChanged = predicate.Funcs{
	CreateFunc:  func(event.CreateEvent) bool { return false },
	DeleteFunc:  func(event.DeleteEvent) bool { return false },
	GenericFunc: func(event.GenericEvent) bool { return false },
	UpdateFunc: func(e event.UpdateEvent) bool {
		old, okOld := e.ObjectOld.(*runtimev1alpha1.WorkloadDeployment)
		updated, okNew := e.ObjectNew.(*runtimev1alpha1.WorkloadDeployment)
		return okOld && okNew && (!apiequality.Semantic.DeepEqual(old.Status.CurrentReplicaSet, updated.Status.CurrentReplicaSet) ||
			!apiequality.Semantic.DeepEqual(old.Status.PreviousReplicaSet, updated.Status.PreviousReplicaSet))
	},
}

// unplacedReplicasOf is the unplaced Workloads of the sets obj records, which
// placement refuses until the deployment records their set. The index is
// registered by WorkloadReplicaSetReconciler.
func (r *WorkloadReconciler) unplacedReplicasOf(ctx context.Context, obj client.Object) []reconcile.Request {
	deployment, ok := obj.(*runtimev1alpha1.WorkloadDeployment)
	if !ok {
		return nil
	}
	var requests []reconcile.Request
	for _, set := range []*runtimev1alpha1.WorkloadReplicaSetReference{deployment.Status.CurrentReplicaSet, deployment.Status.PreviousReplicaSet} {
		if set == nil || set.UID == "" {
			continue
		}
		var workloads runtimev1alpha1.WorkloadList
		if err := r.List(ctx, &workloads, client.InNamespace(deployment.Namespace), client.MatchingFields{workloadReplicaSetOwnerIndex: string(set.UID)}); err != nil {
			ctrl.LoggerFrom(ctx).Error(err, "listing the replicas of a recorded set", "replicaSet", set.Name)
			continue
		}
		for i := range workloads.Items {
			if w := &workloads.Items[i]; needsStart(w) {
				requests = append(requests, reconcile.Request{NamespacedName: types.NamespacedName{Namespace: w.Namespace, Name: w.Name}})
			}
		}
	}
	return requests
}
