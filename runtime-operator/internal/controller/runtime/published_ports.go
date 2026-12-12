package runtime

import (
	"context"
	"fmt"
	"slices"
	"strconv"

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
				holders[other.Status.HostID] = fmt.Sprintf("port %d is published by Workload %s/%s", port, other.Namespace, other.Name)
			}
		}
	}
	return holders, nil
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
