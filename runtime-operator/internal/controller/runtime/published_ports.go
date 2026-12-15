package runtime

import (
	"context"
	"fmt"
	"slices"
	"strconv"
	"strings"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

const (
	// workloadPublishedPortIndex indexes Workloads by each real port their
	// service publishes, so host selection finds the holders of a port
	// without listing every Workload.
	workloadPublishedPortIndex = "spec.service.ports.publish"

	// reasonPublishedPortsInUse marks a HostSelection failure caused only by
	// every otherwise suitable host already publishing one of the Workload's
	// ports. A rollout reads it to free the ports its previous revision holds.
	reasonPublishedPortsInUse condition.ConditionReason = "PublishedPortsInUse"

	// hostReservedPortLabelPrefix starts a heartbeat label, one per port,
	// naming a real TCP port the host holds for one of its plugins or its own
	// listeners. Hosts send labels so the heartbeat stays readable by
	// operators that refuse an unknown protobuf field.
	hostReservedPortLabelPrefix = "runtime.wasmcloud.dev/reserved-port."

	// reasonPublishedPortNotAllowed marks a Workload that publishes a port
	// outside the ranges the operator allows its namespace.
	reasonPublishedPortNotAllowed condition.ConditionReason = "PublishedPortNotAllowed"

	// publishedPortReleaseAnnotation marks a previous revision's replica that
	// a rollout chose to remove because it alone holds a published port a
	// new replica needs. Its value names the new WorkloadReplicaSet.
	// Scale-down removes marked replicas first.
	publishedPortReleaseAnnotation = "runtime.wasmcloud.dev/released-for-published-ports"

	// publishedPortReleasesAnnotation names, on a previous
	// WorkloadReplicaSet, the UID of the marked replica a rollout last
	// scaled it down for.
	publishedPortReleasesAnnotation = "runtime.wasmcloud.dev/published-port-release"
)

// publishedPorts is the real ports spec's service publishes.
func publishedPorts(spec *runtimev1alpha1.WorkloadSpec) []int32 {
	if spec == nil || spec.Service == nil {
		return nil
	}
	var ports []int32
	for _, p := range spec.Service.Ports {
		if p.Publish != 0 && !slices.Contains(ports, p.Publish) {
			ports = append(ports, p.Publish)
		}
	}
	return ports
}

func publishedPortIndexValue(rawObj client.Object) []string {
	workload, ok := rawObj.(*runtimev1alpha1.Workload)
	if !ok {
		return nil
	}
	ports := publishedPorts(&workload.Spec)
	values := make([]string, 0, len(ports))
	for _, port := range ports {
		values = append(values, strconv.Itoa(int(port)))
	}
	return values
}

// publishedPortHolders maps each host on which another Workload publishes one
// of workload's ports to a description of that holder. A host publishes on
// one address, so the port number alone decides a clash, whatever the
// namespace. With startedOnly, only Workloads the host has accepted count;
// otherwise any Workload assigned a host counts, including one still being
// placed or torn down, since it holds or is about to hold the port.
func (r *WorkloadReconciler) publishedPortHolders(ctx context.Context, workload *runtimev1alpha1.Workload, startedOnly bool) (map[string]string, error) {
	holders := map[string]string{}
	for _, port := range publishedPorts(&workload.Spec) {
		var others runtimev1alpha1.WorkloadList
		if err := r.List(ctx, &others, client.MatchingFields{workloadPublishedPortIndex: strconv.Itoa(int(port))}); err != nil {
			return nil, err
		}
		for i := range others.Items {
			other := &others.Items[i]
			if other.UID == workload.UID || other.Status.HostID == "" {
				continue
			}
			if startedOnly && other.Status.WorkloadID == "" {
				continue
			}
			if _, seen := holders[other.Status.HostID]; !seen {
				holders[other.Status.HostID] = describeHolder(port, workload.Namespace, other)
			}
		}
	}
	return holders, nil
}

// describeHolder says which Workload publishes port. A holder in another
// namespace is not named, so a clash does not tell one tenant what another
// runs.
func describeHolder(port int32, namespace string, other *runtimev1alpha1.Workload) string {
	if other.Namespace != namespace {
		return fmt.Sprintf("port %d is published by a Workload in another namespace", port)
	}
	return fmt.Sprintf("port %d is published by Workload %s/%s", port, other.Namespace, other.Name)
}

// withoutPublishedPortClashes drops the candidates on which another Workload
// already publishes one of workload's ports, so a host is not chosen only for
// its start to be refused. Reports the clashes it dropped.
func (r *WorkloadReconciler) withoutPublishedPortClashes(ctx context.Context, workload *runtimev1alpha1.Workload, candidates []*runtimev1alpha1.Host) ([]*runtimev1alpha1.Host, []string, error) {
	if len(publishedPorts(&workload.Spec)) == 0 {
		return candidates, nil, nil
	}
	holders, err := r.publishedPortHolders(ctx, workload, false)
	if err != nil {
		return nil, nil, err
	}
	kept := candidates[:0:0]
	var clashes []string
	for _, host := range candidates {
		if holder, clash := holders[host.HostID]; clash {
			clashes = append(clashes, fmt.Sprintf("host %s: %s", host.HostID, holder))
			continue
		}
		if port, clash := reservedByHost(host, workload); clash {
			clashes = append(clashes, fmt.Sprintf("host %s: port %d is held by the host or one of its plugins", host.HostID, port))
			continue
		}
		kept = append(kept, host)
	}
	return kept, clashes, nil
}

// reservedByHost reports a port workload publishes that host already holds
// for one of its plugins or its own listeners, as its heartbeat reports them.
func reservedByHost(host *runtimev1alpha1.Host, workload *runtimev1alpha1.Workload) (int32, bool) {
	return reservedPortIn(host, &workload.Spec)
}

// hostReservesPublishedPort reports whether host holds one of the ports spec
// publishes for its plugins or its own listeners.
func hostReservesPublishedPort(host *runtimev1alpha1.Host, spec *runtimev1alpha1.WorkloadSpec) bool {
	_, clash := reservedPortIn(host, spec)
	return clash
}

func reservedPortIn(host *runtimev1alpha1.Host, spec *runtimev1alpha1.WorkloadSpec) (int32, bool) {
	if host == nil {
		return 0, false
	}
	for _, port := range publishedPorts(spec) {
		if slices.Contains(host.ReservedPorts, uint32(port)) {
			return port, true
		}
	}
	return 0, false
}

// templatesSharePublishedPort reports whether two templates publish a port in
// common, so replicas of one can block replicas of the other on a host.
func templatesSharePublishedPort(a, b *runtimev1alpha1.WorkloadSpec) bool {
	theirs := publishedPorts(b)
	for _, port := range publishedPorts(a) {
		if slices.Contains(theirs, port) {
			return true
		}
	}
	return false
}

// releaseHostOnPublishedPortClash gives up a chosen host that can no longer
// take workload because one of its published ports is now held there, and
// reports why. Two Workloads can choose one host before either records it;
// once the host has accepted one, the other moves on instead of retrying a
// start the host keeps refusing. A plugin's port can also appear after the
// host was chosen, when the host restarts with a new plugin configuration.
// A pinned host is kept: the Workload asked for it.
func (r *WorkloadReconciler) releaseHostOnPublishedPortClash(ctx context.Context, workload *runtimev1alpha1.Workload, host *runtimev1alpha1.Host) error {
	if workload.Spec.HostID != "" || len(publishedPorts(&workload.Spec)) == 0 {
		return nil
	}
	hostID := workload.Status.HostID
	holders, err := r.publishedPortHolders(ctx, workload, true)
	if err != nil {
		return err
	}
	reason := ""
	if holder, clash := holders[hostID]; clash {
		reason = "on host " + hostID + " " + holder
	} else if port, clash := reservedByHost(host, workload); clash {
		reason = fmt.Sprintf("host %s holds port %d for itself or one of its plugins", hostID, port)
	}
	if reason == "" {
		return nil
	}
	r.releaseChosenHost(ctx, workload)
	return condition.ErrStatusUnknown(fmt.Errorf("%s; choosing another host", reason))
}

// releasePreviousForPublishedPorts lets a rollout's new replicas place when
// replicas of the previous revision hold the published ports they need. A
// host publishes a port for one Workload at a time, so waiting for the new
// revision to become available would wait forever; this is what a
// Kubernetes Deployment using hostPort on one node needs too.
//
// It releases one previous replica at a time, like a Deployment with
// maxUnavailable 1, and only a replica that alone keeps its host from taking
// the new revision: its host passes the filter host selection applies, and
// no other Workload, nor the host itself or its plugins, holds the port
// there. Unavailable replicas go first, and since removing one costs no
// availability, they are released whatever the budget. A healthy replica is
// released only while the previous replicas still running plus the new
// replicas available are at least the desired count, so that afterwards at
// most one is missing, as a Deployment's maxUnavailable counts. A new
// replica that has a host but crashes does not count, so a broken revision
// takes at most one healthy replica down; and if something else takes a
// freed port, no new replica comes up and no further healthy replica is
// released.
//
// A release takes two passes. The first marks the replica. A later pass,
// once the cache shows the mark, scales the previous ReplicaSet down by one,
// so the scale-down, which removes marked replicas first, cannot choose
// from a cache that does not show it yet. The previous ReplicaSet records
// the UID of the replica it was scaled down for, in the same update, so a
// mark is never counted twice. The second pass checks the mark again first:
// one left by another rollout, or no longer justified because no new replica
// is stuck, the budget no longer allows it, or the replica no longer alone
// blocks its host, is cleared rather than scaled down for. Reports whether
// it changed anything.
func (r *WorkloadDeploymentReconciler) releasePreviousForPublishedPorts(
	ctx context.Context,
	deployment *runtimev1alpha1.WorkloadDeployment,
	current *runtimev1alpha1.WorkloadReplicaSet,
	replicaSets []runtimev1alpha1.WorkloadReplicaSet,
	prevSetName string,
) (bool, error) {
	if prevSetName == "" || prevSetName == current.Name {
		return false, nil
	}
	var previous *runtimev1alpha1.WorkloadReplicaSet
	for i := range replicaSets {
		if replicaSets[i].Name == prevSetName {
			previous = replicaSets[i].DeepCopy()
			break
		}
	}
	if previous == nil || previous.Spec.Replicas == nil || *previous.Spec.Replicas == 0 ||
		!templatesSharePublishedPort(&current.Spec.Template.Spec, &previous.Spec.Template.Spec) {
		return false, nil
	}
	old, err := r.liveReplicas(ctx, previous)
	if err != nil {
		return false, err
	}
	mark, inFlight := pendingMark(previous, old)
	if inFlight {
		// Scaled down for it already; scale-down removes it next.
		return false, nil
	}

	stuck, ready, err := r.publishedPortPlacement(ctx, current)
	if err != nil {
		return false, err
	}
	affordable := releaseBudget(current, previous, old, ready)
	check, checkable := r.newBlockerCheck(current, previous)

	// Second pass: a mark the cache shows, not yet scaled down for. It is
	// acted on only if it is this rollout's and still justified.
	if mark != nil {
		justified := mark.Annotations[publishedPortReleaseAnnotation] == current.Name &&
			stuck > 0 && affordable(mark) && checkable
		return true, r.settleMark(ctx, deployment, previous, mark, check, justified)
	}

	// First pass: choose a replica and mark it.
	if stuck == 0 || !checkable {
		return false, nil
	}
	victim, err := r.soleBlockingReplica(ctx, check, old)
	if err != nil || victim == nil {
		return false, err
	}
	if !affordable(victim) {
		return false, nil
	}
	if err := r.confirmDeploymentForChildWrite(ctx, deployment); err != nil {
		return false, err
	}
	patch := client.MergeFrom(victim.DeepCopy())
	if victim.Annotations == nil {
		victim.Annotations = map[string]string{}
	}
	victim.Annotations[publishedPortReleaseAnnotation] = current.Name
	if err := r.Patch(ctx, victim, patch); err != nil {
		return false, client.IgnoreNotFound(err)
	}
	return true, nil
}

// pendingMark finds a replica of old marked for release that previous has
// not been scaled down for yet. inFlight reports a marked replica it has
// been scaled down for, which scale-down removes next.
func pendingMark(previous *runtimev1alpha1.WorkloadReplicaSet, old []runtimev1alpha1.Workload) (mark *runtimev1alpha1.Workload, inFlight bool) {
	for i := range old {
		if !releasedForPublishedPorts(&old[i]) {
			continue
		}
		if previous.Annotations[publishedPortReleasesAnnotation] == string(old[i].UID) {
			return nil, true
		}
		if mark == nil {
			mark = &old[i]
		}
	}
	return mark, false
}

// releaseBudget reports whether releasing a previous replica keeps the
// rollout within one missing replica: the previous replicas still running
// plus the new replicas available are at least the desired count. Removing a
// replica that is not available costs nothing, so only a healthy one waits
// for the budget.
func releaseBudget(
	current, previous *runtimev1alpha1.WorkloadReplicaSet,
	old []runtimev1alpha1.Workload,
	ready int,
) func(*runtimev1alpha1.Workload) bool {
	running := 0
	for i := range old {
		if old[i].Status.IsAvailable() {
			running++
		}
	}
	desired := int(*previous.Spec.Replicas)
	if current.Spec.Replicas != nil {
		desired = int(*current.Spec.Replicas)
	}
	return func(w *runtimev1alpha1.Workload) bool {
		return !w.Status.IsAvailable() || running+ready >= desired
	}
}

// settleMark scales previous down for mark if it still alone blocks its
// host and justified holds, and otherwise clears it.
func (r *WorkloadDeploymentReconciler) settleMark(
	ctx context.Context,
	deployment *runtimev1alpha1.WorkloadDeployment,
	previous *runtimev1alpha1.WorkloadReplicaSet,
	mark *runtimev1alpha1.Workload,
	check blockerCheck,
	justified bool,
) error {
	if justified {
		alone, err := r.blocksAlone(ctx, check, mark)
		if err != nil {
			return err
		}
		justified = alone
	}
	if !justified {
		return r.unmark(ctx, deployment, mark)
	}
	return r.scaleDownFor(ctx, deployment, previous, mark)
}

// unmark clears a release mark that is no longer justified, so neither this
// rollout nor scale-down acts on it.
func (r *WorkloadDeploymentReconciler) unmark(
	ctx context.Context,
	deployment *runtimev1alpha1.WorkloadDeployment,
	w *runtimev1alpha1.Workload,
) error {
	if err := r.confirmDeploymentForChildWrite(ctx, deployment); err != nil {
		return err
	}
	patch := client.MergeFrom(w.DeepCopy())
	delete(w.Annotations, publishedPortReleaseAnnotation)
	return client.IgnoreNotFound(r.Patch(ctx, w, patch))
}

// scaleDownFor scales previous down by one for victim, a replica already
// marked for release, and records victim's UID in the same update.
func (r *WorkloadDeploymentReconciler) scaleDownFor(
	ctx context.Context,
	deployment *runtimev1alpha1.WorkloadDeployment,
	previous *runtimev1alpha1.WorkloadReplicaSet,
	victim *runtimev1alpha1.Workload,
) error {
	if err := r.confirmDeploymentForChildWrite(ctx, deployment); err != nil {
		return err
	}
	replicas := max(0, *previous.Spec.Replicas-1)
	previous.Spec.Replicas = &replicas
	if previous.Annotations == nil {
		previous.Annotations = map[string]string{}
	}
	previous.Annotations[publishedPortReleasesAnnotation] = string(victim.UID)
	if err := r.Update(ctx, previous); err != nil {
		return fmt.Errorf("scaling down WorkloadReplicaSet %s: %w", previous.Name, err)
	}
	if r.Recorder != nil {
		r.Recorder.Eventf(deployment, nil, corev1.EventTypeNormal, "PublishedPortsReleased", "Rollout",
			"Released %s from WorkloadReplicaSet %s before the new one is available, because it alone holds a published port a new replica needs",
			victim.Name, previous.Name)
	}
	return nil
}

// liveReplicas lists rs's replicas that are not being deleted.
func (r *WorkloadDeploymentReconciler) liveReplicas(ctx context.Context, rs *runtimev1alpha1.WorkloadReplicaSet) ([]runtimev1alpha1.Workload, error) {
	var workloads runtimev1alpha1.WorkloadList
	if err := r.List(ctx, &workloads,
		client.InNamespace(rs.Namespace),
		client.MatchingFields{workloadReplicaSetOwnerIndex: string(rs.UID)},
	); err != nil {
		return nil, err
	}
	live := workloads.Items[:0]
	for _, w := range workloads.Items {
		if w.DeletionTimestamp.IsZero() {
			live = append(live, w)
		}
	}
	return live, nil
}

// publishedPortPlacement counts current's live replicas that found no host
// because every suitable one publishes a port they need, and those that are
// available.
func (r *WorkloadDeploymentReconciler) publishedPortPlacement(ctx context.Context, current *runtimev1alpha1.WorkloadReplicaSet) (stuck, ready int, err error) {
	live, err := r.liveReplicas(ctx, current)
	if err != nil {
		return 0, 0, err
	}
	for i := range live {
		w := &live[i]
		switch {
		case w.Status.HostID != "":
			if w.Status.IsAvailable() {
				ready++
			}
		case w.Status.GetCondition(runtimev1alpha1.WorkloadConditionHostSelection).Reason == reasonPublishedPortsInUse:
			stuck++
		}
	}
	return stuck, ready, nil
}

// blockerCheck holds what deciding whether a previous replica alone blocks
// a new one needs: the new template's host filter and published ports.
type blockerCheck struct {
	spec     *runtimev1alpha1.WorkloadSpec
	filter   hostFilter
	ports    []int32
	previous types.UID
}

// newBlockerCheck is the check for a rollout from previous to current. It
// reports false when current's template may be placed nowhere, so no
// previous replica blocks it.
func (r *WorkloadDeploymentReconciler) newBlockerCheck(current, previous *runtimev1alpha1.WorkloadReplicaSet) (blockerCheck, bool) {
	spec := &current.Spec.Template.Spec
	environment, err := hostEnvironmentFilter(r.AllowSharedHosts, current.Namespace, spec)
	if err != nil {
		// The template's environment is refused, so its replicas fail host
		// selection with that reason, not a port clash, and say so on their
		// own conditions. No host would take them, so there is nothing to
		// free.
		return blockerCheck{}, false
	}
	return blockerCheck{
		spec:     spec,
		filter:   newHostFilter(r.IdentityLeases, current.Namespace, spec, environment),
		ports:    publishedPorts(spec),
		previous: previous.UID,
	}, true
}

// blocksAlone reports whether w's host would take a replica of the new
// template if w were gone: the host passes the template's host filter,
// holds none of its ports for itself, and no Workload but a previous
// replica publishes one of them there.
func (r *WorkloadDeploymentReconciler) blocksAlone(ctx context.Context, c blockerCheck, w *runtimev1alpha1.Workload) (bool, error) {
	if w.Status.HostID == "" {
		return false, nil
	}
	host, err := r.hostByID(ctx, w.Status.HostID)
	if err != nil {
		return false, err
	}
	if host == nil || hostReservesPublishedPort(host, c.spec) {
		return false, nil
	}
	if fits, _ := c.filter.fits(host); !fits {
		return false, nil
	}
	return r.onlyPreviousHolds(ctx, c.ports, host.HostID, c.previous)
}

// soleBlockingReplica picks one of old, previous's live replicas, that
// alone blocks its host (see blocksAlone). Unavailable replicas come first,
// then by name.
func (r *WorkloadDeploymentReconciler) soleBlockingReplica(
	ctx context.Context,
	c blockerCheck,
	old []runtimev1alpha1.Workload,
) (*runtimev1alpha1.Workload, error) {
	slices.SortFunc(old, func(a, b runtimev1alpha1.Workload) int {
		if aUp, bUp := a.Status.IsAvailable(), b.Status.IsAvailable(); aUp != bUp {
			if aUp {
				return 1
			}
			return -1
		}
		return strings.Compare(a.Name, b.Name)
	})
	for i := range old {
		alone, err := r.blocksAlone(ctx, c, &old[i])
		if err != nil {
			return nil, err
		}
		if alone {
			return &old[i], nil
		}
	}
	return nil, nil
}

// onlyPreviousHolds reports whether every Workload publishing one of ports on
// hostID is a replica of the ReplicaSet with UID previous.
func (r *WorkloadDeploymentReconciler) onlyPreviousHolds(ctx context.Context, ports []int32, hostID string, previous types.UID) (bool, error) {
	for _, port := range ports {
		var holders runtimev1alpha1.WorkloadList
		if err := r.List(ctx, &holders, client.MatchingFields{workloadPublishedPortIndex: strconv.Itoa(int(port))}); err != nil {
			return false, err
		}
		for i := range holders.Items {
			h := &holders.Items[i]
			if h.Status.HostID != hostID {
				continue
			}
			if owner := metav1.GetControllerOf(h); owner == nil || owner.UID != previous {
				return false, nil
			}
		}
	}
	return true, nil
}

func (r *WorkloadDeploymentReconciler) hostByID(ctx context.Context, hostID string) (*runtimev1alpha1.Host, error) {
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

// releasedForPublishedPorts reports whether a rollout chose workload to make
// way for a new replica that needs its published port.
func releasedForPublishedPorts(workload *runtimev1alpha1.Workload) bool {
	return workload.Annotations[publishedPortReleaseAnnotation] != ""
}

// reservedPortsFromLabels is the ports a heartbeat's labels say the host
// holds for its plugins or its own listeners, in ascending order. A label
// that does not name a port is ignored.
func reservedPortsFromLabels(labels map[string]string) []uint32 {
	var ports []uint32
	for key, value := range labels {
		suffix, ok := strings.CutPrefix(key, hostReservedPortLabelPrefix)
		if !ok || value != strconv.FormatBool(true) {
			continue
		}
		port, err := strconv.ParseUint(suffix, 10, 16)
		if err != nil || port == 0 {
			continue
		}
		ports = append(ports, uint32(port))
	}
	slices.Sort(ports)
	return ports
}
