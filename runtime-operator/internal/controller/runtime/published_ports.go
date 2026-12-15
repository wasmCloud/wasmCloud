package runtime

import (
	"context"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"time"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/labels"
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

	// reasonPublishedPortNotAllowed marks a Workload that publishes a port
	// outside the ranges the operator allows its namespace.
	reasonPublishedPortNotAllowed condition.ConditionReason = "PublishedPortNotAllowed"

	// publishedPortReleaseAnnotation marks a previous revision's replica that
	// a rollout chose to remove because it alone holds a published port a
	// new replica needs. Its value names the new WorkloadReplicaSet.
	// Scale-down removes marked replicas first.
	publishedPortReleaseAnnotation = "runtime.wasmcloud.dev/released-for-published-ports"

	// publishedPortReleasesAnnotation records a rollout's last release from
	// a previous WorkloadReplicaSet, as publishedPortRelease formats it.
	publishedPortReleasesAnnotation = "runtime.wasmcloud.dev/published-port-release"

	// publishedPortReleaseGrace is how long a rollout waits for a release to
	// let a new replica place before it releases another.
	publishedPortReleaseGrace = time.Minute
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
// the new revision: one on a host where another Workload, the host itself or
// one of its plugins also holds the port is kept, since removing it would
// free nothing. The release marks the replica, which scale-down removes
// first, and scales the previous ReplicaSet down by one. It records how
// many new replicas were placed at the time, so the next release waits for
// that number to grow rather than releasing again for a new replica that has
// not yet retried placement. Reports whether it released anything.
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
	stuck, placed, err := r.publishedPortPlacement(ctx, current)
	if err != nil || stuck == 0 {
		return false, err
	}
	// One at a time: the next release waits until the last one has let a
	// new replica place, or until it has had time to and evidently could
	// not, because another Workload took the host first.
	if last, ok := lastPublishedPortRelease(previous); ok &&
		placed <= last.placed && time.Since(last.at) < publishedPortReleaseGrace {
		return false, nil
	}
	victims, err := r.soleBlockingReplicas(ctx, current, previous)
	if err != nil || len(victims) == 0 {
		return false, err
	}
	victims = victims[:1]

	if err := r.confirmDeploymentForChildWrite(ctx, deployment); err != nil {
		return false, err
	}
	// Mark before scaling down, so the scale-down that follows removes
	// these replicas and not others.
	for i := range victims {
		victim := &victims[i]
		if victim.Annotations[publishedPortReleaseAnnotation] != "" {
			continue
		}
		patch := client.MergeFrom(victim.DeepCopy())
		if victim.Annotations == nil {
			victim.Annotations = map[string]string{}
		}
		victim.Annotations[publishedPortReleaseAnnotation] = current.Name
		if err := r.Patch(ctx, victim, patch); err != nil {
			return false, client.IgnoreNotFound(err)
		}
	}
	replicas := *previous.Spec.Replicas - int32(len(victims))
	previous.Spec.Replicas = &replicas
	if previous.Annotations == nil {
		previous.Annotations = map[string]string{}
	}
	previous.Annotations[publishedPortReleasesAnnotation] = publishedPortRelease{placed: placed, at: time.Now()}.String()
	if err := r.Update(ctx, previous); err != nil {
		return false, fmt.Errorf("scaling down WorkloadReplicaSet %s: %w", previous.Name, err)
	}
	if r.Recorder != nil {
		names := make([]string, 0, len(victims))
		for i := range victims {
			names = append(names, victims[i].Name)
		}
		r.Recorder.Eventf(deployment, nil, corev1.EventTypeNormal, "PublishedPortsReleased", "Rollout",
			"Released %s from WorkloadReplicaSet %s before the new one is available, because each alone holds a published port a new replica needs",
			strings.Join(names, ", "), previous.Name)
	}
	return true, nil
}

// publishedPortPlacement counts current's live replicas that found no host
// because every suitable one publishes a port they need, and those that
// have a host.
func (r *WorkloadDeploymentReconciler) publishedPortPlacement(ctx context.Context, current *runtimev1alpha1.WorkloadReplicaSet) (stuck, placed int, err error) {
	var workloads runtimev1alpha1.WorkloadList
	if err := r.List(ctx, &workloads,
		client.InNamespace(current.Namespace),
		client.MatchingFields{workloadReplicaSetOwnerIndex: string(current.UID)},
	); err != nil {
		return 0, 0, err
	}
	for i := range workloads.Items {
		w := &workloads.Items[i]
		switch {
		case !w.DeletionTimestamp.IsZero():
		case w.Status.HostID != "":
			placed++
		case w.Status.GetCondition(runtimev1alpha1.WorkloadConditionHostSelection).Reason == reasonPublishedPortsInUse:
			stuck++
		}
	}
	return stuck, placed, nil
}

// soleBlockingReplicas lists previous's live replicas whose host would take
// a replica of current if that replica were gone: the host suits current's
// template and nothing else there holds a port current publishes. Replicas
// already marked for release come first, then by name.
func (r *WorkloadDeploymentReconciler) soleBlockingReplicas(
	ctx context.Context,
	current, previous *runtimev1alpha1.WorkloadReplicaSet,
) ([]runtimev1alpha1.Workload, error) {
	var workloads runtimev1alpha1.WorkloadList
	if err := r.List(ctx, &workloads,
		client.InNamespace(previous.Namespace),
		client.MatchingFields{workloadReplicaSetOwnerIndex: string(previous.UID)},
	); err != nil {
		return nil, err
	}
	spec := &current.Spec.Template.Spec
	ports := publishedPorts(spec)
	var victims []runtimev1alpha1.Workload
	for i := range workloads.Items {
		w := &workloads.Items[i]
		if !w.DeletionTimestamp.IsZero() || w.Status.HostID == "" {
			continue
		}
		host, err := r.hostByID(ctx, w.Status.HostID)
		if err != nil {
			return nil, err
		}
		if host == nil || !r.hostSuits(host, current.Namespace, spec) {
			continue
		}
		sole, err := r.onlyPreviousHolds(ctx, ports, host.HostID, previous.UID)
		if err != nil {
			return nil, err
		}
		if sole {
			victims = append(victims, *w)
		}
	}
	slices.SortFunc(victims, func(a, b runtimev1alpha1.Workload) int {
		if aMarked, bMarked := releasedForPublishedPorts(&a), releasedForPublishedPorts(&b); aMarked != bMarked {
			if aMarked {
				return -1
			}
			return 1
		}
		return strings.Compare(a.Name, b.Name)
	})
	return victims, nil
}

// hostSuits reports whether host could take a Workload with spec in
// namespace, apart from the ports other Workloads publish there.
func (r *WorkloadDeploymentReconciler) hostSuits(host *runtimev1alpha1.Host, namespace string, spec *runtimev1alpha1.WorkloadSpec) bool {
	if !isSchedulable(host) || hostReservesPublishedPort(host, spec) {
		return false
	}
	if !labels.SelectorFromSet(spec.HostSelector).Matches(labels.Set(host.Labels)) {
		return false
	}
	environment, err := hostEnvironmentFilter(r.AllowSharedHosts, namespace, spec)
	if err != nil {
		return false
	}
	return environment == "" || host.Environment == environment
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

// publishedPortRelease records a rollout's last release from a previous
// WorkloadReplicaSet: how many new replicas had a host then, and when.
type publishedPortRelease struct {
	placed int
	at     time.Time
}

func (p publishedPortRelease) String() string {
	return fmt.Sprintf("%d@%s", p.placed, p.at.UTC().Format(time.RFC3339))
}

func lastPublishedPortRelease(rs *runtimev1alpha1.WorkloadReplicaSet) (publishedPortRelease, bool) {
	placed, at, ok := strings.Cut(rs.Annotations[publishedPortReleasesAnnotation], "@")
	if !ok {
		return publishedPortRelease{}, false
	}
	n, err := strconv.Atoi(placed)
	if err != nil {
		return publishedPortRelease{}, false
	}
	t, err := time.Parse(time.RFC3339, at)
	if err != nil {
		return publishedPortRelease{}, false
	}
	return publishedPortRelease{placed: n, at: t}, true
}
