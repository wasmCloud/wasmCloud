package runtime

import (
	"context"
	"errors"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/go-logr/logr"
	"google.golang.org/protobuf/encoding/protojson"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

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
// portSchedulingClient serves objs, with every Host in them advertising
// service ports, which every Workload these tests place publishes.
func portSchedulingClient(t *testing.T, objs ...client.Object) client.WithWatch {
	t.Helper()
	for _, obj := range objs {
		if host, ok := obj.(*runtimev1alpha1.Host); ok {
			advertiseFeature(host, runtimev1alpha1.HostFeatureServicePorts)
		}
	}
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
	if !strings.Contains(err.Error(), "another namespace") || strings.Contains(err.Error(), "sibling") {
		t.Fatalf("error does not redact the other namespace's holder: %v", err)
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

// replicaOn is a replica of rs placed on hostID.
func replicaOn(rs *runtimev1alpha1.WorkloadReplicaSet, name, hostID string) *runtimev1alpha1.Workload {
	workload := stuckReplicaOf(rs, "")
	workload.Name, workload.UID = name, types.UID(name+"-uid")
	workload.Spec = rs.Spec.Template.Spec
	workload.Status.Conditions = nil
	workload.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	workload.Status.HostID = hostID
	return workload
}

// rolloutFixture is a rollout from prev to cur, both publishing 31000, with
// one replica each of prev on hosts a and b, and the given replicas of cur
// stuck on the port.
type rolloutFixture struct {
	deployment *runtimev1alpha1.WorkloadDeployment
	prev, cur  runtimev1alpha1.WorkloadReplicaSet
	hostA      *runtimev1alpha1.Host
	hostB      *runtimev1alpha1.Host
}

func newRolloutFixture(replicas int32) *rolloutFixture {
	f := &rolloutFixture{
		deployment: &runtimev1alpha1.WorkloadDeployment{ObjectMeta: metav1.ObjectMeta{Name: testDeploymentName, Namespace: testTenant, UID: "deployment-uid"}},
		prev:       replicaSetWith("prev", "prev-uid", publishingSpec(31000)),
		cur:        replicaSetWith("cur", "cur-uid", publishingSpec(31000)),
		hostA:      readyHost("a", otherTenant),
		hostB:      readyHost("b", otherTenant),
	}
	f.prev.Spec.Replicas = new(replicas)
	f.cur.Spec.Replicas = new(replicas)
	return f
}

func (f *rolloutFixture) reconciler(t *testing.T, objs ...client.Object) *WorkloadDeploymentReconciler {
	t.Helper()
	objs = append(objs, f.prev.DeepCopy(), f.hostA, f.hostB)
	return &WorkloadDeploymentReconciler{
		Client:            portSchedulingClient(t, objs...),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
}

func (f *rolloutFixture) release(t *testing.T, r *WorkloadDeploymentReconciler) bool {
	t.Helper()
	var prev runtimev1alpha1.WorkloadReplicaSet
	if err := r.Get(t.Context(), client.ObjectKeyFromObject(&f.prev), &prev); err != nil {
		t.Fatal(err)
	}
	released, err := r.releasePreviousForPublishedPorts(t.Context(), f.deployment, &f.cur,
		[]runtimev1alpha1.WorkloadReplicaSet{prev, f.cur}, f.prev.Name)
	if err != nil {
		t.Fatal(err)
	}
	return released
}

func (f *rolloutFixture) previousReplicas(t *testing.T, r *WorkloadDeploymentReconciler) int32 {
	t.Helper()
	var prev runtimev1alpha1.WorkloadReplicaSet
	if err := r.Get(t.Context(), client.ObjectKeyFromObject(&f.prev), &prev); err != nil {
		t.Fatal(err)
	}
	return *prev.Spec.Replicas
}

func (f *rolloutFixture) scaledDownFor(t *testing.T, r *WorkloadDeploymentReconciler) string {
	t.Helper()
	var prev runtimev1alpha1.WorkloadReplicaSet
	if err := r.Get(t.Context(), client.ObjectKeyFromObject(&f.prev), &prev); err != nil {
		t.Fatal(err)
	}
	return prev.Annotations[publishedPortReleasesAnnotation]
}

func marked(t *testing.T, r *WorkloadDeploymentReconciler, w *runtimev1alpha1.Workload) bool {
	t.Helper()
	var got runtimev1alpha1.Workload
	if err := r.Get(t.Context(), client.ObjectKeyFromObject(w), &got); err != nil {
		t.Fatal(err)
	}
	return releasedForPublishedPorts(&got)
}

// A rollout releases a previous replica that alone holds the port on its
// host, rather than deleting the whole previous ReplicaSet. It marks the
// replica in one pass and scales the previous ReplicaSet down for it in a
// later one, once the cache shows the mark, and only once.
func TestReleasePreviousReleasesOnlyTheSoleBlocker(t *testing.T) {
	f := newRolloutFixture(2)
	oldA := replicaOn(&f.prev, "prev-a", f.hostA.HostID)
	oldB := replicaOn(&f.prev, "prev-b", f.hostB.HostID)
	stuck := stuckReplicaOf(&f.cur, reasonPublishedPortsInUse)
	// Another tenant also publishes 31000 on host b, so freeing it frees nothing.
	r := f.reconciler(t, oldA, oldB, stuck, holder("squatter", "squatter-uid", f.hostB.HostID, true, 31000))

	if !f.release(t, r) {
		t.Fatal("did not mark the replica that alone blocks host a")
	}
	if !marked(t, r, oldA) || marked(t, r, oldB) {
		t.Fatal("marked the wrong previous replica")
	}
	if got := f.previousReplicas(t, r); got != 2 {
		t.Fatalf("scaled down to %d in the pass that marked", got)
	}
	if !f.release(t, r) {
		t.Fatal("did not scale down for the marked replica")
	}
	if got, by := f.previousReplicas(t, r), f.scaledDownFor(t, r); got != 1 || by != string(oldA.UID) {
		t.Fatalf("previous replicas = %d for %q, want 1 for %s", got, by, oldA.UID)
	}
	if f.release(t, r) || f.previousReplicas(t, r) != 1 {
		t.Fatal("scaled down twice for one mark")
	}
}

// The pass that would scale down for a mark checks it again first. A mark
// that is not this rollout's, or no longer justified, is cleared and the
// previous ReplicaSet keeps its replicas.
func TestReleasePreviousClearsAMarkItCannotStandBehind(t *testing.T) {
	for _, tc := range []struct {
		name  string
		setup func(f *rolloutFixture, oldA *runtimev1alpha1.Workload) []client.Object
	}{
		{
			name: "left by another rollout",
			setup: func(f *rolloutFixture, oldA *runtimev1alpha1.Workload) []client.Object {
				oldA.Annotations = map[string]string{publishedPortReleaseAnnotation: "older-rollout"}
				return []client.Object{stuckReplicaOf(&f.cur, reasonPublishedPortsInUse)}
			},
		},
		{
			name: "no new replica stuck any more",
			setup: func(f *rolloutFixture, oldA *runtimev1alpha1.Workload) []client.Object {
				oldA.Annotations = map[string]string{publishedPortReleaseAnnotation: f.cur.Name}
				return []client.Object{replicaOn(&f.cur, "cur-placed", "elsewhere")}
			},
		},
		{
			name: "no longer alone on its host",
			setup: func(f *rolloutFixture, oldA *runtimev1alpha1.Workload) []client.Object {
				oldA.Annotations = map[string]string{publishedPortReleaseAnnotation: f.cur.Name}
				return []client.Object{
					stuckReplicaOf(&f.cur, reasonPublishedPortsInUse),
					holder("squatter", "squatter-uid", f.hostA.HostID, true, 31000),
				}
			},
		},
		{
			name: "over the budget for a healthy replica",
			setup: func(f *rolloutFixture, oldA *runtimev1alpha1.Workload) []client.Object {
				oldA.Annotations = map[string]string{publishedPortReleaseAnnotation: f.cur.Name}
				f.cur.Spec.Replicas = new(int32(3))
				return []client.Object{stuckReplicaOf(&f.cur, reasonPublishedPortsInUse)}
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newRolloutFixture(2)
			oldA := replicaOn(&f.prev, "prev-a", f.hostA.HostID)
			oldB := replicaOn(&f.prev, "prev-b", f.hostB.HostID)
			objs := append([]client.Object{oldA, oldB}, tc.setup(f, oldA)...)
			r := f.reconciler(t, objs...)
			if !f.release(t, r) {
				t.Fatal("left the mark in place")
			}
			if marked(t, r, oldA) {
				t.Fatal("did not clear the mark")
			}
			if got := f.previousReplicas(t, r); got != 2 {
				t.Fatalf("scaled the previous ReplicaSet down to %d for a mark it cannot stand behind", got)
			}
		})
	}
}

// Nothing is released when every previous replica shares its host's port
// with something else: another Workload, or the host's own plugin.
func TestReleasePreviousKeepsReplicasThatDoNotAloneBlock(t *testing.T) {
	f := newRolloutFixture(2)
	f.hostA.ReservedPorts = []uint32{31000}
	oldA := replicaOn(&f.prev, "prev-a", f.hostA.HostID)
	oldB := replicaOn(&f.prev, "prev-b", f.hostB.HostID)
	r := f.reconciler(t, oldA, oldB, stuckReplicaOf(&f.cur, reasonPublishedPortsInUse),
		holder("squatter", "squatter-uid", f.hostB.HostID, true, 31000))

	if f.release(t, r) {
		t.Fatal("released a replica whose host stays blocked")
	}
	if got := f.previousReplicas(t, r); got != 2 {
		t.Fatalf("previous replicas = %d, want 2", got)
	}
}

// A host the new template cannot use is no reason to release.
func TestReleasePreviousSkipsHostsTheNewTemplateCannotUse(t *testing.T) {
	f := newRolloutFixture(1)
	f.cur.Spec.Template.Spec.HostSelector = map[string]string{"rack": "r1"}
	old := replicaOn(&f.prev, "prev-a", f.hostA.HostID)
	r := f.reconciler(t, old, stuckReplicaOf(&f.cur, reasonPublishedPortsInUse))
	if f.release(t, r) {
		t.Fatal("released a replica on a host the new replicas cannot select")
	}
}

// Without a new replica stuck on a shared port, nothing is released.
func TestReleasePreviousNeedsAReplicaStuckOnASharedPort(t *testing.T) {
	cases := []struct {
		name   string
		spec   runtimev1alpha1.WorkloadSpec
		reason condition.ConditionReason
	}{
		{"unplaced for another reason", publishingSpec(31000), "Reconcile"},
		{"no port in common", publishingSpec(31005), reasonPublishedPortsInUse},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newRolloutFixture(1)
			f.cur.Spec.Template.Spec = tc.spec
			r := f.reconciler(t, replicaOn(&f.prev, "prev-a", f.hostA.HostID), stuckReplicaOf(&f.cur, tc.reason))
			if f.release(t, r) {
				t.Fatal("released without a replica stuck on a shared port")
			}
		})
	}
}

// Releases go one at a time: the next waits until the last has let a new
// replica come up, so at most one replica is missing. A new replica that
// has a host but is not available, such as one that crashes, does not count.
func TestReleasePreviousReleasesOneAtATime(t *testing.T) {
	f := newRolloutFixture(2)
	oldA := replicaOn(&f.prev, "prev-a", f.hostA.HostID)
	oldB := replicaOn(&f.prev, "prev-b", f.hostB.HostID)
	stuck0 := stuckReplicaOf(&f.cur, reasonPublishedPortsInUse)
	stuck1 := stuckReplicaOf(&f.cur, reasonPublishedPortsInUse)
	stuck1.Name, stuck1.UID = "cur-1", "cur-uid-1"
	r := f.reconciler(t, oldA, oldB, stuck0, stuck1)

	for pass := range 2 { // mark, then scale down
		if !f.release(t, r) {
			t.Fatalf("did not release the first blocker in pass %d", pass)
		}
	}
	if !marked(t, r, oldA) || marked(t, r, oldB) {
		t.Fatal("released more than one replica at once")
	}
	if f.release(t, r) {
		t.Fatal("acted again while the first release was in flight")
	}

	// Scale-down removes the first; no new replica has placed yet.
	if err := r.Delete(t.Context(), oldA); err != nil {
		t.Fatal(err)
	}
	if f.release(t, r) {
		t.Fatal("released a second replica before the first release let a new one place")
	}

	// The first release lets a new replica place on host a, but it is not
	// serving yet.
	stuck0.Status.HostID = f.hostA.HostID
	if err := r.Status().Update(t.Context(), stuck0); err != nil {
		t.Fatal(err)
	}
	if f.release(t, r) {
		t.Fatal("released a second replica before the new one became available")
	}
	stuck0.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	if err := r.Status().Update(t.Context(), stuck0); err != nil {
		t.Fatal(err)
	}
	if !f.release(t, r) || !marked(t, r, oldB) {
		t.Fatal("did not release the next blocker once a new replica was available")
	}
}

// If something else takes a freed port, no new replica places, and the
// rollout releases nothing more however long it waits.
func TestReleasePreviousStopsWhenAFreedPortIsTaken(t *testing.T) {
	f := newRolloutFixture(2)
	f.prev.Spec.Replicas = new(int32(1)) // one already released
	oldB := replicaOn(&f.prev, "prev-b", f.hostB.HostID)
	stuck0 := stuckReplicaOf(&f.cur, reasonPublishedPortsInUse)
	stuck1 := stuckReplicaOf(&f.cur, reasonPublishedPortsInUse)
	stuck1.Name, stuck1.UID = "cur-1", "cur-uid-1"
	r := f.reconciler(t, oldB, stuck0, stuck1,
		holder("thief", "thief-uid", f.hostA.HostID, true, 31000))
	if f.release(t, r) || marked(t, r, oldB) {
		t.Fatal("released another replica with one already missing")
	}
}

// A crashed previous replica is released first and whatever the budget,
// since removing it costs no availability: a rollout that fixes a broken
// revision is not held up by the replicas it replaces.
func TestReleasePreviousReleasesUnavailableReplicasFirst(t *testing.T) {
	f := newRolloutFixture(2)
	oldA := replicaOn(&f.prev, "prev-a", f.hostA.HostID)
	oldB := replicaOn(&f.prev, "prev-b", f.hostB.HostID)
	oldB.Status.Conditions = nil // crashed
	r := f.reconciler(t, oldA, oldB, stuckReplicaOf(&f.cur, reasonPublishedPortsInUse))
	if !f.release(t, r) {
		t.Fatal("did not release the crashed replica")
	}
	if !marked(t, r, oldB) || marked(t, r, oldA) {
		t.Fatal("released the healthy replica ahead of the crashed one")
	}
}

// A crashed replica still counts against the budget for a healthy one: when
// the crashed one does not alone block its host, the healthy one waits.
func TestReleasePreviousGatesHealthyReplicasOnTheBudget(t *testing.T) {
	f := newRolloutFixture(2)
	oldA := replicaOn(&f.prev, "prev-a", f.hostA.HostID)
	oldB := replicaOn(&f.prev, "prev-b", f.hostB.HostID)
	oldB.Status.Conditions = nil // crashed
	r := f.reconciler(t, oldA, oldB, stuckReplicaOf(&f.cur, reasonPublishedPortsInUse),
		holder("squatter", "squatter-uid", f.hostB.HostID, true, 31000))
	if f.release(t, r) || marked(t, r, oldA) {
		t.Fatal("released a healthy replica with another previous replica already down")
	}
}

// A mark an abandoned rollout left names another ReplicaSet. It is cleared,
// not scaled down for, so it cannot release a healthy replica past the
// budget.
func TestReleasePreviousClearsAnotherRolloutsMark(t *testing.T) {
	f := newRolloutFixture(2)
	oldA := replicaOn(&f.prev, "prev-a", f.hostA.HostID)
	oldA.Annotations = map[string]string{publishedPortReleaseAnnotation: "abandoned"}
	oldB := replicaOn(&f.prev, "prev-b", f.hostB.HostID)
	oldB.Status.Conditions = nil // crashed
	r := f.reconciler(t, oldA, oldB, stuckReplicaOf(&f.cur, reasonPublishedPortsInUse),
		holder("squatter", "squatter-uid", f.hostB.HostID, true, 31000))
	f.release(t, r)
	if f.previousReplicas(t, r) != 2 {
		t.Fatal("scaled down for a mark another rollout made")
	}
	if marked(t, r, oldA) {
		t.Fatal("kept a mark another rollout made")
	}
}

// Scale-down removes replicas a rollout released before any other, even
// available ones.
func TestReplicaScaleDownRemovesReleasedReplicasFirst(t *testing.T) {
	rs := cleanupReplicaSet()
	rs.Spec.Replicas = new(int32(1))
	bad := failedCleanupWorkload(rs, "a-bad", time.Now())
	released := cleanupWorkload(rs, "b-released")
	released.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	released.Annotations[publishedPortReleaseAnnotation] = "next"
	r := newCleanupReconciler(t, interceptor.Funcs{}, rs, bad, released)
	if err := r.reconcileScaleDown(t.Context(), rs); err != nil {
		t.Fatal(err)
	}
	if err := r.Get(t.Context(), client.ObjectKeyFromObject(released), &runtimev1alpha1.Workload{}); !apierrors.IsNotFound(err) {
		t.Fatalf("scale-down kept the released replica: %v", err)
	}
	if err := r.Get(t.Context(), client.ObjectKeyFromObject(bad), &runtimev1alpha1.Workload{}); err != nil {
		t.Fatalf("scale-down removed a replica it was not asked to: %v", err)
	}
}

// A clash with another namespace's Workload does not name it.
func TestPublishedPortHoldersRedactOtherNamespaces(t *testing.T) {
	same := holder("neighbor", "neighbor-uid", "a-id", true, 31000)
	same.Namespace = testTenant
	other := holder("secret-app", "secret-uid", "b-id", true, 31000)
	r := &WorkloadReconciler{Client: portSchedulingClient(t, same, other)}
	holders, err := r.publishedPortHolders(t.Context(), publishingWorkload(31000), false)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(holders["a-id"], testTenant+"/neighbor") {
		t.Fatalf("same-namespace holder not named: %q", holders["a-id"])
	}
	if strings.Contains(holders["b-id"], "secret") || strings.Contains(holders["b-id"], otherTenant) {
		t.Fatalf("other-namespace holder leaked: %q", holders["b-id"])
	}
}

func TestReservedPortsFromLabels(t *testing.T) {
	on, off := strconv.FormatBool(true), strconv.FormatBool(false)
	got := reservedPortsFromLabels(map[string]string{
		hostReservedPortLabelPrefix + "31900": on,
		hostReservedPortLabelPrefix + "8000":  on,
		hostReservedPortLabelPrefix + "0":     on,
		hostReservedPortLabelPrefix + "70000": on,
		hostReservedPortLabelPrefix + "x":     on,
		hostReservedPortLabelPrefix + "9000":  off,
		"tier":                                "31000",
	})
	if !slices.Equal(got, []uint32{8000, 31900}) {
		t.Fatalf("reserved ports = %v, want [8000 31900]", got)
	}
}

// The heartbeat's reserved ports land on the Host, follow the host when they
// change, and clear when the host stops holding any.
func TestHeartbeatRecordsReservedPorts(t *testing.T) {
	c := hostPodClientBuilder(t).WithStatusSubresource(&runtimev1alpha1.Host{}).Build()
	updater := &hostStatusUpdater{client: c, operatorNamespace: testNamespace, fleet: &fleetWitness{}}
	send := func(ports ...uint32) []uint32 {
		t.Helper()
		labels := map[string]string{}
		for _, port := range ports {
			labels[hostReservedPortLabelPrefix+strconv.Itoa(int(port))] = strconv.FormatBool(true)
		}
		data, err := protojson.Marshal(&runtimev2.HostHeartbeat{
			FriendlyName: "ports-host", Id: testHeartbeatHostID, Hostname: "10.9.9.9", Labels: labels,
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

// withPluginSecrets makes spec need hosts that advertise plugin secret refs.
func withPluginSecrets(spec runtimev1alpha1.WorkloadSpec) runtimev1alpha1.WorkloadSpec {
	spec.PluginSecretFrom = []runtimev1alpha1.PluginSecretReference{{Name: "db"}}
	return spec
}

// When the hosts with the features a Workload needs are all held, the port
// clash is the reason, not the hosts lacking features, so a rollout can free
// one.
func TestFindFreeHostReportsAClashAheadOfMissingFeatures(t *testing.T) {
	capable := hostWithFeatures("capable", runtimev1alpha1.HostFeaturePluginSecretRefs)
	plain := readyHost("plain", otherTenant)
	workload := publishingWorkload(31000)
	workload.Spec = withPluginSecrets(workload.Spec)
	r := &WorkloadReconciler{
		Client: portSchedulingClient(t, capable, plain,
			holder("old", "old-uid", capable.HostID, true, 31000)),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
	_, err := r.findFreeHost(t.Context(), workload)
	if got := condition.ErrorConditionFor(runtimev1alpha1.WorkloadConditionHostSelection, err).Reason; got != reasonPublishedPortsInUse {
		t.Fatalf("reason = %q (%v), want %q", got, err, reasonPublishedPortsInUse)
	}
	if !strings.Contains(err.Error(), runtimev1alpha1.HostFeaturePluginSecretRefs) {
		t.Fatalf("error drops the hosts lacking features: %v", err)
	}
}

// A host that predates service ports would refuse a start request carrying
// them, so a Workload declaring ports is not placed on it.
func TestFindFreeHostSkipsAHostWithoutServicePorts(t *testing.T) {
	r := &WorkloadReconciler{
		Client:            portSchedulingClient(t),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
	if err := r.Create(t.Context(), readyHost("older", otherTenant)); err != nil {
		t.Fatal(err)
	}
	_, err := r.findFreeHost(t.Context(), publishingWorkload(31000))
	if err == nil || !strings.Contains(err.Error(), runtimev1alpha1.HostFeatureServicePorts) {
		t.Fatalf("err = %v, want the host skipped for lacking %s", err, runtimev1alpha1.HostFeatureServicePorts)
	}
}

// A rollout does not free a host the new revision could not use anyway: one
// lacking a feature it needs, or workload identity it asks for.
func TestReleasePreviousSkipsHostsLackingWhatTheNewTemplateNeeds(t *testing.T) {
	cases := []struct {
		name string
		spec runtimev1alpha1.WorkloadSpec
	}{
		{"missing feature", withPluginSecrets(publishingSpec(31000))},
		{"no workload identity", func() runtimev1alpha1.WorkloadSpec {
			spec := publishingSpec(31000)
			spec.IdentityRef = &corev1.LocalObjectReference{Name: "id"}
			return spec
		}()},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newRolloutFixture(1)
			f.cur.Spec.Template.Spec = tc.spec
			r := f.reconciler(t, replicaOn(&f.prev, "prev-a", f.hostA.HostID), stuckReplicaOf(&f.cur, reasonPublishedPortsInUse))
			if f.release(t, r) {
				t.Fatal("released a replica on a host the new replicas cannot use")
			}
		})
	}
	// The same rollout releases once the host advertises the feature.
	f := newRolloutFixture(1)
	f.cur.Spec.Template.Spec = withPluginSecrets(publishingSpec(31000))
	advertiseFeature(f.hostA, runtimev1alpha1.HostFeaturePluginSecretRefs)
	r := f.reconciler(t, replicaOn(&f.prev, "prev-a", f.hostA.HostID), stuckReplicaOf(&f.cur, reasonPublishedPortsInUse))
	if !f.release(t, r) {
		t.Fatal("did not release on a host that advertises the feature")
	}
}
