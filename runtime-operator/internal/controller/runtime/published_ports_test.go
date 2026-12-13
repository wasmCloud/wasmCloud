package runtime

import (
	"context"
	"errors"
	"slices"
	"strings"
	"testing"

	"github.com/go-logr/logr"
	"google.golang.org/protobuf/encoding/protojson"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
)

// testServiceImage is the image the service fixtures name; nothing pulls it.
const testServiceImage = "example.com/service:1"

// testServicePortName names the one port the service fixtures declare.
const testServicePortName = "web"

func publishingSpec(ports ...int32) runtimev1alpha1.WorkloadSpec {
	service := &runtimev1alpha1.WorkloadService{Image: testServiceImage}
	for i, port := range ports {
		service.Ports = append(service.Ports, runtimev1alpha1.ServicePort{
			Name: "p" + string(rune('a'+i)), Port: 8080 + int32(i), Publish: port,
		})
	}
	return runtimev1alpha1.WorkloadSpec{Service: service}
}

func publishingWorkload(ports ...int32) *runtimev1alpha1.Workload {
	workload := configuredWorkload()
	workload.Spec = publishingSpec(ports...)
	return workload
}

// holder is a Workload on hostID publishing ports, accepted by the host when
// started is set.
func holder(name string, uid types.UID, hostID string, started bool, ports ...int32) *runtimev1alpha1.Workload {
	workload := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: otherTenant, UID: uid},
		Spec:       publishingSpec(ports...),
	}
	workload.Status.HostID = hostID
	if started {
		workload.Status.WorkloadID = string(uid)
	}
	return workload
}

// portSchedulingClient adds the published-port index to schedulingClient.
func portSchedulingClient(t *testing.T, objs ...client.Object) client.WithWatch {
	t.Helper()
	indexes := workloadHostIndexes(t)
	builder := fake.NewClientBuilder().
		WithScheme(newScaleTestScheme(t)).
		WithObjects(objs...).
		WithStatusSubresource(&runtimev1alpha1.Workload{})
	for _, index := range []string{hostIDIndex, workloadSchedulableHostsIndex, hostEnvironmentIndex} {
		builder = builder.WithIndex(&runtimev1alpha1.Host{}, index, indexes[index])
	}
	builder = builder.
		WithIndex(&runtimev1alpha1.Workload{}, workloadReplicaSetOwnerIndex, replicaSetOwnerIndexValue(replicaSetKind)).
		WithIndex(&runtimev1alpha1.Workload{}, workloadPublishedPortIndex, indexes[workloadPublishedPortIndex])
	return builder.Build()
}

func TestPublishedPortIndexValue(t *testing.T) {
	got := publishedPortIndexValue(&runtimev1alpha1.Workload{Spec: publishingSpec(31000, 0, 31000, 31001)})
	if strings.Join(got, ",") != "31000,31001" {
		t.Fatalf("index values = %v, want each published port once", got)
	}
	if got := publishedPortIndexValue(&runtimev1alpha1.Workload{}); len(got) != 0 {
		t.Fatalf("a workload without a service indexed %v", got)
	}
	if got := publishedPortIndexValue(&runtimev1alpha1.Host{}); got != nil {
		t.Fatalf("a host indexed %v", got)
	}
}

// A host where another Workload publishes the same port is skipped, so the
// start is not sent only to be refused.
func TestFindFreeHostSkipsAHostPublishingTheSamePort(t *testing.T) {
	taken, free := readyHost("taken", otherTenant), readyHost("free", otherTenant)
	r := &WorkloadReconciler{
		Client: portSchedulingClient(t, taken, free,
			holder("old", "old-uid", taken.HostID, true, 31000)),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
	for range 20 {
		host, err := r.findFreeHost(context.Background(), publishingWorkload(31000))
		if err != nil {
			t.Fatalf("findFreeHost: %v", err)
		}
		if host.HostID != free.HostID {
			t.Fatalf("chose %s, which already publishes the port", host.HostID)
		}
	}
}

// A Workload still being placed holds its chosen host's port too, so two
// replicas are not sent to one host together.
func TestFindFreeHostCountsAHolderNotYetStarted(t *testing.T) {
	taken := readyHost("taken", otherTenant)
	r := &WorkloadReconciler{
		Client: portSchedulingClient(t, taken,
			holder("sibling", "sibling-uid", taken.HostID, false, 31000)),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
	_, err := r.findFreeHost(context.Background(), publishingWorkload(31000))
	if err == nil {
		t.Fatal("chose a host a placing sibling already claimed")
	}
	if got := condition.ErrorConditionFor(runtimev1alpha1.WorkloadConditionHostSelection, err).Reason; got != reasonPublishedPortsInUse {
		t.Fatalf("reason = %q, want %q", got, reasonPublishedPortsInUse)
	}
	if !strings.Contains(err.Error(), "sibling") {
		t.Fatalf("error does not name the holder: %v", err)
	}
}

// Different ports, the Workload itself, and holders with no host do not
// block a host.
func TestFindFreeHostIgnoresNonClashingWorkloads(t *testing.T) {
	host := readyHost("only", otherTenant)
	workload := publishingWorkload(31000)
	self := workload.DeepCopy()
	self.Status.HostID = host.HostID
	r := &WorkloadReconciler{
		Client: portSchedulingClient(t, host,
			holder("other-port", "other-port-uid", host.HostID, true, 31001),
			holder("unplaced", "unplaced-uid", "", false, 31000),
			self),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
	got, err := r.findFreeHost(context.Background(), workload)
	if err != nil {
		t.Fatalf("findFreeHost: %v", err)
	}
	if got.HostID != host.HostID {
		t.Fatalf("chose %s, want %s", got.HostID, host.HostID)
	}
}

// Placement gives a host up only for a holder the host has accepted, since
// that is the start the host will refuse.
func TestPublishedPortHoldersStartedOnly(t *testing.T) {
	r := &WorkloadReconciler{Client: portSchedulingClient(t,
		holder("running", "running-uid", "a-id", true, 31000),
		holder("placing", "placing-uid", "b-id", false, 31000),
	)}
	all, err := r.publishedPortHolders(context.Background(), publishingWorkload(31000), false)
	if err != nil {
		t.Fatal(err)
	}
	started, err := r.publishedPortHolders(context.Background(), publishingWorkload(31000), true)
	if err != nil {
		t.Fatal(err)
	}
	if len(all) != 2 || len(started) != 1 || started["a-id"] == "" {
		t.Fatalf("all = %v, started = %v", all, started)
	}
}

func TestTemplatesSharePublishedPort(t *testing.T) {
	a, b, c := publishingSpec(31000, 31001), publishingSpec(31001), publishingSpec(31002)
	if !templatesSharePublishedPort(&a, &b) {
		t.Error("templates publishing 31001 share a port")
	}
	if templatesSharePublishedPort(&a, &c) {
		t.Error("templates with disjoint ports share none")
	}
	empty := runtimev1alpha1.WorkloadSpec{}
	if templatesSharePublishedPort(&a, &empty) {
		t.Error("a template publishing nothing shares nothing")
	}
}

func replicaSetWith(name string, uid types.UID, spec runtimev1alpha1.WorkloadSpec) runtimev1alpha1.WorkloadReplicaSet {
	rs := runtimev1alpha1.WorkloadReplicaSet{ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: testTenant, UID: uid}}
	rs.Spec.Template.Spec = spec
	return rs
}

// stuckReplicaOf is a Workload controlled by rs whose host selection failed with
// reason.
func stuckReplicaOf(rs *runtimev1alpha1.WorkloadReplicaSet, reason condition.ConditionReason) *runtimev1alpha1.Workload {
	controller := true
	workload := &runtimev1alpha1.Workload{ObjectMeta: metav1.ObjectMeta{
		Name: rs.Name + "-0", Namespace: rs.Namespace, UID: rs.UID + "-0",
		OwnerReferences: []metav1.OwnerReference{{
			APIVersion: replicaSetKind.GroupVersion().String(), Kind: replicaSetKind.Kind,
			Name: rs.Name, UID: rs.UID, Controller: &controller,
		}},
	}}
	workload.Status.SetConditions(condition.ErrorCondition(runtimev1alpha1.WorkloadConditionHostSelection, reason, errors.New("no suitable host")))
	return workload
}

// A rollout frees the previous revision only when the new revision's replicas
// are stuck on ports the previous one also publishes.
func TestPreviousHoldsPublishedPorts(t *testing.T) {
	prev := replicaSetWith("prev", "prev-uid", publishingSpec(31000))
	cur := replicaSetWith("cur", "cur-uid", publishingSpec(31000))
	other := replicaSetWith("cur", "cur-uid", publishingSpec(31005))
	cases := []struct {
		name    string
		current runtimev1alpha1.WorkloadReplicaSet
		reason  condition.ConditionReason
		want    bool
	}{
		{"stuck on a shared port", cur, reasonPublishedPortsInUse, true},
		{"unplaced for another reason", cur, "Reconcile", false},
		{"no port in common", other, reasonPublishedPortsInUse, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			c := fake.NewClientBuilder().
				WithScheme(newScaleTestScheme(t)).
				WithObjects(stuckReplicaOf(&tc.current, tc.reason)).
				WithIndex(&runtimev1alpha1.Workload{}, workloadReplicaSetOwnerIndex, replicaSetOwnerIndexValue(replicaSetKind)).
				Build()
			r := &WorkloadDeploymentReconciler{Client: c}
			got, err := r.previousHoldsPublishedPorts(context.Background(), &tc.current,
				[]runtimev1alpha1.WorkloadReplicaSet{prev, tc.current}, prev.Name)
			if err != nil {
				t.Fatal(err)
			}
			if got != tc.want {
				t.Fatalf("previousHoldsPublishedPorts = %v, want %v", got, tc.want)
			}
		})
	}
}

// The heartbeat's reserved ports land on the Host, follow the host when they
// change, and clear when the host stops holding any.
func TestHeartbeatRecordsReservedPorts(t *testing.T) {
	c := hostPodClientBuilder(t).WithStatusSubresource(&runtimev1alpha1.Host{}).Build()
	updater := &hostStatusUpdater{client: c, operatorNamespace: testNamespace, fleet: &fleetWitness{}}
	send := func(ports ...uint32) []uint32 {
		t.Helper()
		data, err := protojson.Marshal(&runtimev2.HostHeartbeat{
			FriendlyName: "ports-host", Id: testHeartbeatHostID, Hostname: "10.9.9.9", ReservedPorts: ports,
		})
		if err != nil {
			t.Fatal(err)
		}
		updater.handleHeartbeat(context.Background(), logr.Discard(), "runtime.operator.heartbeat."+testHeartbeatHostID, data)
		host := &runtimev1alpha1.Host{}
		if err := c.Get(context.Background(), client.ObjectKey{Namespace: testNamespace, Name: "ports-host"}, host); err != nil {
			t.Fatal(err)
		}
		return host.ReservedPorts
	}
	if got := send(8000, 31001); !slices.Equal(got, []uint32{8000, 31001}) {
		t.Fatalf("created with %v", got)
	}
	if got := send(8000, 31002); !slices.Equal(got, []uint32{8000, 31002}) {
		t.Fatalf("updated to %v", got)
	}
	if got := send(); len(got) != 0 {
		t.Fatalf("cleared to %v", got)
	}
}

// A host holding the port for one of its plugins is skipped like one where
// another Workload publishes it.
func TestFindFreeHostSkipsAHostWhosePluginHoldsThePort(t *testing.T) {
	plugin, free := readyHost("plugin", otherTenant), readyHost("free", otherTenant)
	plugin.ReservedPorts = []uint32{8000, 31000}
	r := &WorkloadReconciler{
		Client:            portSchedulingClient(t, plugin, free),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
	for range 20 {
		host, err := r.findFreeHost(context.Background(), publishingWorkload(31000))
		if err != nil {
			t.Fatalf("findFreeHost: %v", err)
		}
		if host.HostID != free.HostID {
			t.Fatalf("chose %s, whose plugin holds the port", host.HostID)
		}
	}

	r.Client = portSchedulingClient(t, plugin)
	_, err := r.findFreeHost(context.Background(), publishingWorkload(31000))
	if got := condition.ErrorConditionFor(runtimev1alpha1.WorkloadConditionHostSelection, err).Reason; err == nil || got != reasonPublishedPortsInUse {
		t.Fatalf("err = %v, reason %q, want %q", err, got, reasonPublishedPortsInUse)
	}
	if !strings.Contains(err.Error(), "held by the host or one of its plugins") {
		t.Fatalf("error does not say who holds the port: %v", err)
	}
}

func TestHostReservesPublishedPort(t *testing.T) {
	host := readyHost("h", otherTenant)
	host.ReservedPorts = []uint32{31000}
	spec := publishingSpec(31000)
	if !hostReservesPublishedPort(host, &spec) {
		t.Error("a reserved published port must clash")
	}
	other := publishingSpec(31001)
	if hostReservesPublishedPort(host, &other) || hostReservesPublishedPort(nil, &spec) {
		t.Error("a different port, or an unknown host, must not clash")
	}
}
