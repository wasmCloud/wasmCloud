// +kubebuilder:rbac:groups=discovery.k8s.io,resources=endpointslices,verbs=create;delete;get;list;patch;update;watch
// +kubebuilder:rbac:groups="",resources=services,verbs=get;list;watch
// +kubebuilder:rbac:groups="",resources=services/finalizers,verbs=update
// +kubebuilder:rbac:groups="",resources=pods,verbs=get;list;watch

package runtime

import (
	"context"
	stderrors "errors"
	"fmt"
	"hash/fnv"
	"net"
	"reflect"
	"sort"
	"time"

	corev1 "k8s.io/api/core/v1"
	discoveryv1 "k8s.io/api/discovery/v1"
	"k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/handler"
	"sigs.k8s.io/controller-runtime/pkg/predicate"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

const (
	// workloadKubernetesServiceIndex indexes Workloads by their Kubernetes.Service name.
	workloadKubernetesServiceIndex = "spec.kubernetes.service.name"
	// hostIDIndex indexes Hosts by their HostID field for O(1) lookup.
	hostIDIndex = "spec.hostId"
	// routeManagerLabel is the label applied to EndpointSlices managed by this controller.
	routeManagerLabel = "wasmcloud.dev/route-manager"
	// routeManagedValue is the routeManagerLabel value that marks a slice as managed.
	routeManagedValue = "true"
)

// WorkloadRouteReconciler maintains EndpointSlices for Kubernetes Services
// referenced by WorkloadDeployments. When a Workload becomes ready, this
// reconciler ensures the Service's EndpointSlice contains the pod IP of the
// host running that workload.
type WorkloadRouteReconciler struct {
	client.Client
	Scheme *runtime.Scheme
	// OperatorNamespace is where every Host CRD lives.
	OperatorNamespace string
}

// Reconcile is keyed on namespace/service-name (not workload name) so that a
// single reconciliation pass can collect all Ready workloads for a given
// Service and produce an authoritative EndpointSlice.
func (r *WorkloadRouteReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	log := ctrl.LoggerFrom(ctx).WithValues("service", req.NamespacedName)

	serviceName := req.Name
	namespace := req.Namespace

	// An empty service name is meaningless for this controller (a Workload
	// without spec.kubernetes.service.name should never have enqueued
	// here). Drop early as a defensive guard.
	if serviceName == "" {
		return ctrl.Result{}, nil
	}

	// Fetch the Service first. If it doesn't exist there is nothing to
	// reconcile — EndpointSlices we may have created carry an
	// OwnerReference on the Service, so Kubernetes GC handles cleanup
	// when the Service is deleted. Returning silently here avoids
	// spurious "service not found" logs for Workloads that don't define
	// a kubernetes.service block at all (their events can still reach
	// this reconciler via stale field-index entries during deletion).
	svc := &corev1.Service{}
	if err := r.Get(ctx, types.NamespacedName{Namespace: namespace, Name: serviceName}, svc); err != nil {
		if errors.IsNotFound(err) {
			return ctrl.Result{}, nil
		}
		return ctrl.Result{}, fmt.Errorf("getting service %s: %w", serviceName, err)
	}

	// Collect all Workloads in this namespace that reference this service.
	workloadList := &runtimev1alpha1.WorkloadList{}
	if err := r.List(ctx, workloadList,
		client.InNamespace(namespace),
		client.MatchingFields{workloadKubernetesServiceIndex: serviceName},
	); err != nil {
		return ctrl.Result{}, fmt.Errorf("listing workloads for service %s: %w", serviceName, err)
	}

	// Deduplicate endpoints by pod IP. Multiple workloads on the same host
	// result in a single endpoint because the host's DynamicRouter handles
	// internal workload selection.
	type endpointInfo struct {
		podIP    string
		httpPort int32
	}
	endpoints := make(map[string]endpointInfo) // key = podIP
	seenHosts := make(map[string]bool)

	for i := range workloadList.Items {
		workload := &workloadList.Items[i]
		if !workload.DeletionTimestamp.IsZero() || !workload.Status.IsAvailable() {
			continue
		}
		if workload.Status.HostID == "" {
			continue
		}

		if seenHosts[workload.Status.HostID] {
			continue
		}
		seenHosts[workload.Status.HostID] = true
		// Look up the Host CRD by HostID.
		host, err := r.findHostByID(ctx, workload.Status.HostID)
		if err != nil {
			log.V(1).Info("host not found for workload, skipping", "hostID", workload.Status.HostID, "workload", workload.Name)
			continue
		}
		if host.Hostname == "" || host.HTTPPort == 0 {
			continue
		}

		// host.Hostname is the heartbeat's req.Hostname — documented as
		// the host pod's IP (see HostPodLabel comment in
		// host_pod_controller.go). EndpointSlice.AddressType=IPv4 (set
		// below) rejects non-IP entries with `Invalid value: "<x>":
		// must be a valid IPv4 address`, leaving the Service with zero
		// endpoints. When the host process reports its OS hostname
		// instead (default pod template, or any pod that pins
		// spec.hostname), translate hostname → pod IP via a Pod
		// lookup.
		podIP := host.Hostname
		if net.ParseIP(podIP) == nil {
			pod, err := r.findPodByHostname(ctx, host.Hostname)
			if err != nil {
				log.V(1).Info("pod lookup failed for non-IP host.Hostname, skipping workload", "hostID", workload.Status.HostID, "hostname", host.Hostname, "err", err)
				continue
			}
			if pod.Status.PodIP == "" {
				log.V(1).Info("matching pod has no PodIP yet, skipping workload", "hostID", workload.Status.HostID, "pod", pod.Name)
				continue
			}
			podIP = pod.Status.PodIP
		}
		httpPort := int32(host.HTTPPort)
		if _, exists := endpoints[podIP]; !exists {
			endpoints[podIP] = endpointInfo{podIP: podIP, httpPort: httpPort}
		}
	}

	sliceName := endpointSliceName(serviceName)

	// Set the port to the first HTTPPort, since all Hosts within the same HostGroup have the same HTTPPort.
	// Doing a range, since endpoints is a map object and can't use index.
	var port int32
	for _, ep := range endpoints {
		port = ep.httpPort
		break
	}

	portName := "http"
	proto := corev1.ProtocolTCP
	ready := true
	serving := true

	desiredSlice := &discoveryv1.EndpointSlice{
		ObjectMeta: metav1.ObjectMeta{
			Name:      sliceName,
			Namespace: namespace,
			Labels: map[string]string{
				discoveryv1.LabelServiceName: serviceName,
				routeManagerLabel:            routeManagedValue,
			},
			OwnerReferences: []metav1.OwnerReference{
				*metav1.NewControllerRef(svc, corev1.SchemeGroupVersion.WithKind("Service")),
			},
		},
		AddressType: discoveryv1.AddressTypeIPv4,
		Ports: []discoveryv1.EndpointPort{
			{
				Name:     &portName,
				Port:     &port,
				Protocol: &proto,
			},
		},
	}

	for _, ep := range endpoints {
		ip := ep.podIP
		desiredSlice.Endpoints = append(desiredSlice.Endpoints, discoveryv1.Endpoint{
			Addresses: []string{ip},
			Conditions: discoveryv1.EndpointConditions{
				Ready:   &ready,
				Serving: &serving,
			},
		})
	}

	// Normalize endpoint order for deterministic Create and stable comparison.
	sortEndpoints := func(eps []discoveryv1.Endpoint) {
		sort.Slice(eps, func(i, j int) bool {
			if len(eps[i].Addresses) == 0 || len(eps[j].Addresses) == 0 {
				return false
			}
			return eps[i].Addresses[0] < eps[j].Addresses[0]
		})
	}
	sortEndpoints(desiredSlice.Endpoints)

	if err := r.syncSlices(ctx, desiredSlice, !svc.DeletionTimestamp.IsZero()); err != nil {
		if stderrors.Is(err, errSliceNotYetCached) {
			return ctrl.Result{RequeueAfter: time.Second}, nil
		}
		return ctrl.Result{}, err
	}
	return ctrl.Result{}, nil
}

// Preserve existing membership so deleting one endpoint changes only its slice.
// Fill available capacity before allocating another bounded slice.
// A Service being deleted gets no new slice: GC would delete it and the
// slice watch would rebuild it in a loop. Its existing slices stay current.
func (r *WorkloadRouteReconciler) syncSlices(
	ctx context.Context, desired *discoveryv1.EndpointSlice, serviceDeleting bool,
) error {
	// List by service name only and keep slices that carry the route-manager
	// label or that this Service controls, so a slice whose label was removed
	// is adopted and repaired rather than left advertising stale endpoints.
	all := &discoveryv1.EndpointSliceList{}
	if err := r.List(ctx, all, client.InNamespace(desired.Namespace),
		client.MatchingLabels{discoveryv1.LabelServiceName: desired.Labels[discoveryv1.LabelServiceName]}); err != nil {
		return err
	}
	// A slice another controller manages, such as the built-in one for a
	// Service with a selector, is never adopted.
	var ownerUID types.UID
	if len(desired.OwnerReferences) > 0 {
		ownerUID = desired.OwnerReferences[0].UID
	}
	list := &discoveryv1.EndpointSliceList{Items: make([]discoveryv1.EndpointSlice, 0, len(all.Items))}
	for i := range all.Items {
		if managesSlice(&all.Items[i], ownerUID) {
			list.Items = append(list.Items, all.Items[i])
		}
	}
	// Read the legacy deterministic name too, so damaged labels can be repaired.
	legacy := &discoveryv1.EndpointSlice{}
	if err := r.Get(ctx, client.ObjectKeyFromObject(desired), legacy); err == nil {
		found := false
		for i := range list.Items {
			if list.Items[i].Name == legacy.Name {
				found = true
				break
			}
		}
		if !found {
			adopt, err := legacySliceAdoptable(legacy, desired)
			if err != nil {
				return err
			}
			if adopt {
				list.Items = append(list.Items, *legacy)
			}
		}
	} else if !errors.IsNotFound(err) {
		return err
	}
	sort.Slice(list.Items, func(i, j int) bool { return list.Items[i].Name < list.Items[j].Name })
	remaining := make(map[string]discoveryv1.Endpoint, len(desired.Endpoints))
	for _, ep := range desired.Endpoints {
		remaining[ep.Addresses[0]] = ep
	}
	slices := make([]*discoveryv1.EndpointSlice, 0, len(list.Items))
	occupied := make(map[string]bool)
	for i := range list.Items {
		current := &list.Items[i]
		occupied[current.Name] = true
		// Adopting a deleting slice would not stop its deletion; its delete
		// event requeues this Service, and the next pass rebuilds it.
		if !current.DeletionTimestamp.IsZero() {
			// Without the label, its delete event maps back to this Service
			// only through an owner reference, so an error's backoff makes
			// sure the Service is retried.
			if current.Labels[routeManagerLabel] != routeManagedValue {
				return fmt.Errorf("EndpointSlice %s is being deleted without the %s label", current.Name, routeManagerLabel)
			}
			ctrl.LoggerFrom(ctx).V(1).Info("waiting for EndpointSlice deletion to finish", "endpointSlice", current.Name)
			return nil
		}
		// A slice still owned by a replaced Service is adopted below, so GC
		// does not remove it once the old Service is gone.
		next := desired.DeepCopy()
		next.Name = current.Name
		next.ResourceVersion = current.ResourceVersion
		next.Endpoints = nil
		for _, ep := range current.Endpoints {
			if len(ep.Addresses) != 1 || len(next.Endpoints) >= 100 {
				continue
			}
			if wanted, ok := remaining[ep.Addresses[0]]; ok {
				next.Endpoints = append(next.Endpoints, wanted)
				delete(remaining, ep.Addresses[0])
			}
		}
		slices = append(slices, next)
	}
	addresses := make([]string, 0, len(remaining))
	for address := range remaining {
		addresses = append(addresses, address)
	}
	sort.Strings(addresses)
	slot := 0
	for _, address := range addresses {
		for slot < len(slices) && len(slices[slot].Endpoints) >= 100 {
			slot++
		}
		if slot == len(slices) {
			next := desired.DeepCopy()
			next.Endpoints = nil
			next.Name = freeSliceName(desired.Name, occupied)
			slices = append(slices, next)
		}
		slices[slot].Endpoints = append(slices[slot].Endpoints, remaining[address])
	}
	return r.applySlices(ctx, list, slices, occupied, serviceDeleting)
}

// legacySliceAdoptable decides what to do with a slice at the deterministic
// name that the label List missed. One with the route-manager label, or that
// this Service controls, is adopted and its labels repaired. Any other is left
// alone and reported when this pass would need its name. An unlabelled
// deleting one is reported too: the slice watch maps its delete event to
// nothing, so only the error's backoff requeues the Service.
func legacySliceAdoptable(legacy, desired *discoveryv1.EndpointSlice) (bool, error) {
	if legacy.Labels[routeManagerLabel] == routeManagedValue {
		return true, nil
	}
	if !legacy.DeletionTimestamp.IsZero() {
		if len(desired.Endpoints) == 0 {
			return false, nil
		}
		return false, fmt.Errorf("EndpointSlice %s is being deleted without the %s label", legacy.Name, routeManagerLabel)
	}
	owner := metav1.GetControllerOfNoCopy(legacy)
	if owner != nil && len(desired.OwnerReferences) > 0 && owner.UID == desired.OwnerReferences[0].UID {
		return true, nil
	}
	if len(desired.Endpoints) == 0 {
		return false, nil
	}
	return false, fmt.Errorf("EndpointSlice %s exists and is not managed by this controller", legacy.Name)
}

// freeSliceName returns the first name for base, then base-1, base-2 and so
// on, that is not in occupied, and marks it taken.
func freeSliceName(base string, occupied map[string]bool) string {
	for suffix := 0; ; suffix++ {
		name := base
		if suffix > 0 {
			name = endpointSliceName(fmt.Sprintf("%s-%d", base, suffix))
		}
		if !occupied[name] {
			occupied[name] = true
			return name
		}
	}
}

// managesSlice reports whether this controller manages slice for the Service
// with ownerUID: it carries the route-manager label, or that Service controls
// it and no other controller claims it.
func managesSlice(slice client.Object, ownerUID types.UID) bool {
	labels := slice.GetLabels()
	if labels[routeManagerLabel] == routeManagedValue {
		return true
	}
	if _, managedElsewhere := labels[discoveryv1.LabelManagedBy]; managedElsewhere {
		return false
	}
	owner := metav1.GetControllerOfNoCopy(slice)
	return owner != nil && owner.UID == ownerUID
}

// managedSliceServiceRequest maps an EndpointSlice this controller manages to
// its Service. Slices another controller manages map to nothing.
func managedSliceServiceRequest(_ context.Context, obj client.Object) []reconcile.Request {
	labels := obj.GetLabels()
	name := labels[discoveryv1.LabelServiceName]
	if owner := metav1.GetControllerOfNoCopy(obj); owner != nil && owner.Kind == "Service" && owner.APIVersion == "v1" {
		if !managesSlice(obj, owner.UID) {
			return nil
		}
		name = owner.Name
	} else if labels[routeManagerLabel] != routeManagedValue {
		return nil
	}
	if name == "" {
		return nil
	}
	return []reconcile.Request{{NamespacedName: types.NamespacedName{Namespace: obj.GetNamespace(), Name: name}}}
}

// errSliceNotYetCached means a slice this controller created is not in its
// cache yet. The pass is retried shortly rather than reported as a failure.
var errSliceNotYetCached = stderrors.New("endpoint slice not yet in cache")

// createSlice creates next, moving it to a free name when an object this
// controller does not own already holds the generated one.
func (r *WorkloadRouteReconciler) createSlice(ctx context.Context, next *discoveryv1.EndpointSlice, occupied map[string]bool) error {
	base := next.Labels[discoveryv1.LabelServiceName]
	for range 8 {
		err := r.Create(ctx, next)
		if !errors.IsAlreadyExists(err) {
			return err
		}
		existing := &discoveryv1.EndpointSlice{}
		if err := r.Get(ctx, client.ObjectKeyFromObject(next), existing); err != nil {
			if errors.IsNotFound(err) {
				// The cache has not seen the slice this name belongs to,
				// most likely one an earlier pass just created.
				return errSliceNotYetCached
			}
			return err
		}
		owner := metav1.GetControllerOfNoCopy(existing)
		if owner != nil && len(next.OwnerReferences) > 0 && owner.UID == next.OwnerReferences[0].UID {
			return errSliceNotYetCached
		}
		next.Name = freeSliceName(endpointSliceName(base), occupied)
	}
	return fmt.Errorf("no free EndpointSlice name for service %s", base)
}

func (r *WorkloadRouteReconciler) applySlices(
	ctx context.Context, list *discoveryv1.EndpointSliceList, slices []*discoveryv1.EndpointSlice,
	occupied map[string]bool, serviceDeleting bool,
) error {
	existing := make(map[string]*discoveryv1.EndpointSlice, len(list.Items))
	for i := range list.Items {
		existing[list.Items[i].Name] = &list.Items[i]
	}
	for _, next := range slices {
		current := existing[next.Name]
		if len(next.Endpoints) == 0 {
			if current != nil {
				if err := deleteObservedObject(ctx, r.Client, current); err != nil {
					return err
				}
			}
			continue
		}
		sort.Slice(next.Endpoints, func(i, j int) bool { return next.Endpoints[i].Addresses[0] < next.Endpoints[j].Addresses[0] })
		if current == nil {
			if serviceDeleting {
				continue
			}
			if err := r.createSlice(ctx, next, occupied); err != nil {
				return err
			}
			continue
		}
		sort.Slice(current.Endpoints, func(i, j int) bool {
			if len(current.Endpoints[i].Addresses) == 0 || len(current.Endpoints[j].Addresses) == 0 {
				return len(current.Endpoints[i].Addresses) < len(current.Endpoints[j].Addresses)
			}
			return current.Endpoints[i].Addresses[0] < current.Endpoints[j].Addresses[0]
		})
		if reflect.DeepEqual(current.Labels, next.Labels) && reflect.DeepEqual(current.OwnerReferences, next.OwnerReferences) && reflect.DeepEqual(current.Endpoints, next.Endpoints) && reflect.DeepEqual(current.Ports, next.Ports) && current.AddressType == next.AddressType {
			continue
		}
		current.Labels, current.OwnerReferences = next.Labels, next.OwnerReferences
		current.Endpoints, current.Ports, current.AddressType = next.Endpoints, next.Ports, next.AddressType
		if err := r.Update(ctx, current); err != nil {
			return err
		}
	}
	return nil
}

// findPodByHostname locates the HostPodLabel-bearing Pod whose OS hostname
// matches the given hostname, matching first on Spec.Hostname (pinned pod
// templates), then on metadata.Name (default — pod name is also the
// container's OS hostname). The cluster-wide List is cache-bounded to
// the operator and host namespaces by the manager's cache options.
func (r *WorkloadRouteReconciler) findPodByHostname(ctx context.Context, hostname string) (*corev1.Pod, error) {
	podList := &corev1.PodList{}
	if err := r.List(ctx, podList); err != nil {
		return nil, fmt.Errorf("listing pods: %w", err)
	}
	for i := range podList.Items {
		pod := &podList.Items[i]
		if _, ok := pod.Labels[HostPodLabel]; !ok {
			continue
		}
		if pod.Spec.Hostname == hostname || pod.Name == hostname {
			return pod, nil
		}
	}
	return nil, fmt.Errorf("no pod labelled %q matches hostname %q", HostPodLabel, hostname)
}

// findHostByID looks up a Host CRD by its HostID field using a field index.
// Hosts always live in the operator's namespace, so the lookup is
// namespace-scoped.
func (r *WorkloadRouteReconciler) findHostByID(ctx context.Context, hostID string) (*runtimev1alpha1.Host, error) {
	hostList := &runtimev1alpha1.HostList{}
	if err := r.List(ctx, hostList,
		client.InNamespace(r.OperatorNamespace),
		client.MatchingFields{hostIDIndex: hostID},
	); err != nil {
		return nil, err
	}
	if len(hostList.Items) == 0 {
		return nil, fmt.Errorf("no host found with hostID %s", hostID)
	}
	return &hostList.Items[0], nil
}

// endpointSliceName returns a deterministic, Kubernetes-safe name for the
// EndpointSlice associated with a given Service name. The result is at most
// 63 characters (the Kubernetes name limit).
func endpointSliceName(serviceName string) string {
	h := fnv.New32a()
	_, _ = h.Write([]byte(serviceName))
	suffix := fmt.Sprintf("%08x", h.Sum32())
	prefix := serviceName
	// 8 hex chars + 1 dash = 9 chars of suffix; keep prefix ≤ 54 chars.
	if len(prefix) > 54 {
		prefix = prefix[:54]
	}
	return fmt.Sprintf("%s-%s", prefix, suffix)
}

// SetupWithManager sets up the controller with the Manager.
// RBAC markers for this controller are declared at package level at the top
// of the file — see https://github.com/kubernetes-sigs/controller-tools for
// why declaration-attached markers can be silently skipped on some files.
func (r *WorkloadRouteReconciler) SetupWithManager(mgr ctrl.Manager) error {
	// Index Workloads by their KubernetesService name for efficient lookup.
	// Workloads without a kubernetes.service block, or with an empty
	// Service.Name, are excluded — they have no EndpointSlice to manage.
	if err := mgr.GetFieldIndexer().IndexField(
		context.Background(),
		&runtimev1alpha1.Workload{},
		workloadKubernetesServiceIndex,
		func(rawObj client.Object) []string {
			workload, ok := rawObj.(*runtimev1alpha1.Workload)
			if !ok || workload.Spec.Kubernetes == nil || workload.Spec.Kubernetes.Service == nil {
				return nil
			}
			if workload.Spec.Kubernetes.Service.Name == "" {
				return nil
			}
			return []string{workload.Spec.Kubernetes.Service.Name}
		},
	); err != nil {
		return err
	}

	// The Host-by-HostID index this controller reads is registered by
	// WorkloadReconciler, which needs it on every pass.

	// workloadToServiceRequest maps a Workload event to a reconcile request
	// keyed on the Workload's KubernetesService (namespace/service-name).
	// Workloads without a kubernetes.service block, or with an empty
	// Service.Name, do not enqueue — there is nothing for this reconciler
	// to do for them.
	workloadToServiceRequest := func(_ context.Context, obj client.Object) []reconcile.Request {
		workload, ok := obj.(*runtimev1alpha1.Workload)
		if !ok || workload.Spec.Kubernetes == nil || workload.Spec.Kubernetes.Service == nil {
			return nil
		}
		if workload.Spec.Kubernetes.Service.Name == "" {
			return nil
		}
		return []reconcile.Request{
			{NamespacedName: types.NamespacedName{
				Namespace: workload.Namespace,
				Name:      workload.Spec.Kubernetes.Service.Name,
			}},
		}
	}

	return ctrl.NewControllerManagedBy(mgr).
		Watches(&runtimev1alpha1.Workload{}, coalesce(handler.EnqueueRequestsFromMapFunc(workloadToServiceRequest))).
		Watches(&corev1.Service{}, coalesce(handler.EnqueueRequestsFromMapFunc(r.serviceToRequest)),
			builder.WithPredicates(routedServiceChanged)).
		// A slice reaching the cache, or changing outside this controller,
		// gets a pass: one planned against a cache that had not yet seen a
		// slice it created can publish an endpoint twice, and the next pass
		// removes the duplicate. Its deletion requeues the Service too.
		Watches(&discoveryv1.EndpointSlice{}, coalesce(handler.EnqueueRequestsFromMapFunc(managedSliceServiceRequest))).
		Named("workload-route").
		Complete(r)
}

// serviceToRequest enqueues a Service only when a Workload routes to it, so
// the other Services in the cluster are never reconciled.
func (r *WorkloadRouteReconciler) serviceToRequest(ctx context.Context, obj client.Object) []reconcile.Request {
	request := []reconcile.Request{{NamespacedName: types.NamespacedName{
		Namespace: obj.GetNamespace(),
		Name:      obj.GetName(),
	}}}
	workloads := &runtimev1alpha1.WorkloadList{}
	if err := r.List(ctx, workloads,
		client.InNamespace(obj.GetNamespace()),
		client.MatchingFields{workloadKubernetesServiceIndex: obj.GetName()},
	); err != nil {
		// Reconciling is idempotent; an extra pass is cheaper than a lost one.
		return request
	}
	if len(workloads.Items) == 0 {
		return nil
	}
	return request
}

// routedServiceChanged drops Service updates that keep the same object alive,
// such as status writes; only a new UID or the start of deletion matters here.
var routedServiceChanged = predicate.Funcs{
	UpdateFunc: func(e event.UpdateEvent) bool {
		return e.ObjectOld.GetUID() != e.ObjectNew.GetUID() ||
			e.ObjectOld.GetDeletionTimestamp().IsZero() != e.ObjectNew.GetDeletionTimestamp().IsZero()
	},
}
