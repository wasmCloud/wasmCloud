package runtime

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strings"
	"testing"
	"time"

	"golang.org/x/time/rate"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/tools/events"
	"k8s.io/client-go/util/workqueue"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
)

// TestPlacementCarriesComponentInstanceLimits checks that every instance limit
// a component declares on the CRD reaches the host.
//
// Placement is the one place they are copied from the Kubernetes type to the
// proto one, field by field, and a limit that never arrives looks exactly like
// a limit that arrived and was honoured: the default for each is the
// conservative value, so an unset maxConcurrency and a dropped one both give
// one call at a time. The runtime pins the half below this (see
// `wire_limits_reach_the_runtime` in crates/wash-runtime); this pins the half
// above it, without needing a cluster.
func TestPlacementCarriesComponentInstanceLimits(t *testing.T) {
	reply, err := protojson.Marshal(&runtimev2.WorkloadStartResponse{
		WorkloadStatus: &runtimev2.WorkloadStatus{
			WorkloadId:    "workload-1",
			WorkloadState: runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING,
		},
	})
	if err != nil {
		t.Fatalf("marshal start response: %v", err)
	}

	bus := &mockBus{reply: &wasmbus.Message{Data: reply}}
	host := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: testHeartbeatHostID, Namespace: testNamespace},
		HostID:     testHeartbeatHostID,
	}
	r := &WorkloadReconciler{Client: newWorkloadClient(t, host), Bus: bus, OperatorNamespace: testNamespace}
	workload := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: "limits", Namespace: metav1.NamespaceDefault},
		Spec: runtimev1alpha1.WorkloadSpec{
			Components: []runtimev1alpha1.WorkloadComponent{{
				Name:                 "pooled",
				Image:                "example.com/pooled:1",
				PoolSize:             4,
				MaxInvocations:       100,
				MaxConcurrency:       8,
				ReclaimWindowSeconds: 30,
				ReclaimMinInstances:  2,
			}},
		},
		Status: runtimev1alpha1.WorkloadStatus{HostID: testHeartbeatHostID},
	}

	// Placement ends by skipping the rest of the reconciliation, having sent
	// the start request this test reads back.
	if err := place(context.Background(), r, workload); !errors.Is(err, condition.ErrSkipReconciliation()) {
		t.Fatalf("reconcilePlacement: %v", err)
	}

	var req runtimev2.WorkloadStartRequest
	if err := protojson.Unmarshal(bus.gotData, &req); err != nil {
		t.Fatalf("unmarshal start request: %v", err)
	}
	components := req.GetWorkload().GetWitWorld().GetComponents()
	if len(components) != 1 {
		t.Fatalf("got %d components, want 1", len(components))
	}

	got := components[0]
	for _, limit := range []struct {
		name string
		got  int32
		want int32
	}{
		{"poolSize", got.GetPoolSize(), 4},
		{"maxInvocations", got.GetMaxInvocations(), 100},
		{"maxConcurrency", got.GetMaxConcurrency(), 8},
		{"reclaimWindowSeconds", got.GetReclaimWindowSeconds(), 30},
		{"reclaimMinInstances", got.GetReclaimMinInstances(), 2},
	} {
		if limit.got != limit.want {
			t.Errorf("%s reached the host as %d, want %d", limit.name, limit.got, limit.want)
		}
	}
}

const (
	testIdentityRef      = "reports"
	testIdentityWorkload = "identity"
)

// identityWorkload is a workload placed on the heartbeat host that names ref.
func identityWorkload(ref *corev1.LocalObjectReference) *runtimev1alpha1.Workload {
	return &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: testIdentityWorkload, Namespace: metav1.NamespaceDefault},
		Spec: runtimev1alpha1.WorkloadSpec{
			Components:  []runtimev1alpha1.WorkloadComponent{{Name: "web", Image: "example.com/web:1"}},
			IdentityRef: ref,
		},
		Status: runtimev1alpha1.WorkloadStatus{HostID: testHeartbeatHostID},
	}
}

// TestPlacementCarriesIdentityRef checks that a workload's identityRef reaches
// the host, that a workload without one is sent no identity, and that one is
// refused rather than started without its identity when its identityRef names
// nothing or its host would ignore it.
func TestPlacementCarriesIdentityRef(t *testing.T) {
	reply, err := protojson.Marshal(&runtimev2.WorkloadStartResponse{
		WorkloadStatus: &runtimev2.WorkloadStatus{
			WorkloadId:    "workload-1",
			WorkloadState: runtimev2.WorkloadState_WORKLOAD_STATE_RUNNING,
		},
	})
	if err != nil {
		t.Fatalf("marshal start response: %v", err)
	}
	current := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: testHeartbeatHostID, Namespace: testNamespace},
		HostID:     testHeartbeatHostID,
		Status:     runtimev1alpha1.HostStatus{WorkloadIdentity: true},
	}
	old := current.DeepCopy()
	old.Status.WorkloadIdentity = false
	named := &corev1.LocalObjectReference{Name: testIdentityRef}
	for _, tt := range []struct {
		name    string
		host    *runtimev1alpha1.Host
		ref     *corev1.LocalObjectReference
		want    *runtimev2.WorkloadIdentity
		refused bool
	}{
		{name: "named", host: current, ref: named, want: &runtimev2.WorkloadIdentity{IdentityRef: testIdentityRef}},
		{name: "unset", host: current},
		{name: "unset on a host without identity support", host: old},
		{name: "empty", host: current, ref: &corev1.LocalObjectReference{}, refused: true},
		{name: "named on a host without identity support", host: old, ref: named, refused: true},
	} {
		t.Run(tt.name, func(t *testing.T) {
			bus := &mockBus{reply: &wasmbus.Message{Data: reply}}
			r := &WorkloadReconciler{Client: newWorkloadClient(t, tt.host), Bus: bus, OperatorNamespace: testNamespace}
			workload := identityWorkload(tt.ref)
			workload.Spec.HostID = tt.host.HostID
			err := place(context.Background(), r, workload)
			if tt.refused {
				if err == nil || errors.Is(err, condition.ErrSkipReconciliation()) {
					t.Fatalf("reconcilePlacement: %v, want a refusal", err)
				}
				if bus.gotData != nil {
					t.Fatal("a workload that would run without its identity reached the host")
				}
				return
			}
			if !errors.Is(err, condition.ErrSkipReconciliation()) {
				t.Fatalf("reconcilePlacement: %v", err)
			}
			var req runtimev2.WorkloadStartRequest
			if err := protojson.Unmarshal(bus.gotData, &req); err != nil {
				t.Fatalf("unmarshal start request: %v", err)
			}
			if got := req.GetWorkload().GetIdentity(); !proto.Equal(got, tt.want) {
				t.Fatalf("identity reached the host as %v, want %v", got, tt.want)
			}
		})
	}
}

func TestReselectIncompatibleIdentityHostAfterConfirmedStop(t *testing.T) {
	for _, state := range []runtimev2.WorkloadState{
		runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING, runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND,
		runtimev2.WorkloadState_WORKLOAD_STATE_ERROR,
	} {
		workload := identityWorkload(&corev1.LocalObjectReference{Name: testIdentityRef})
		workload.UID = testWorkloadUID
		workload.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadConditionConfig))
		old := readyHost("old", workload.Namespace)
		spare := readyHost("spare", workload.Namespace)
		spare.Status.WorkloadIdentity = true
		workload.Status.HostID, workload.Status.Environment = old.HostID, old.Environment
		bus := &mockBus{}
		r := &WorkloadReconciler{Client: schedulingClient(t, interceptor.Funcs{}, old, spare), Bus: bus, OperatorNamespace: testNamespace}
		bus.reply = &wasmbus.Message{Data: []byte(fmt.Sprintf(
			`{"workloadStatus":{"workloadId":%q,"workloadState":%q}}`, workload.UID, state.String()))}
		if err := r.reconcilePlacement(t.Context(), workload); err == nil {
			t.Fatal("expected placement to wait")
		}
		if len(bus.requests) != 1 || !strings.HasSuffix(bus.requests[0].Subject, ".workload.stop") {
			t.Fatal("expected one stop on the previous host")
		}
		absent := state == runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND
		if cleared := workload.Status.HostID == "" && workload.Status.Environment == ""; cleared != absent {
			t.Fatalf("state %s: assignment cleared = %t", state, cleared)
		}
		if absent {
			if err := r.reconcileHostSelection(t.Context(), workload); !errors.Is(err, condition.ErrSkipReconciliation()) || workload.Status.HostID != spare.HostID {
				t.Fatalf("reselection chose %q, want %q: %v", workload.Status.HostID, spare.HostID, err)
			}
		}
	}
}

func TestSupportsIdentity(t *testing.T) {
	plain := &runtimev1alpha1.WorkloadSpec{}
	named := &runtimev1alpha1.WorkloadSpec{IdentityRef: &corev1.LocalObjectReference{Name: testIdentityRef}}
	current := &runtimev1alpha1.Host{Status: runtimev1alpha1.HostStatus{WorkloadIdentity: true}}
	old := &runtimev1alpha1.Host{}
	for _, tt := range []struct {
		name string
		host *runtimev1alpha1.Host
		spec *runtimev1alpha1.WorkloadSpec
		want bool
	}{
		{"no identity on an old host", old, plain, true},
		{"no identity on an unregistered host", nil, plain, true},
		{"identity on a current host", current, named, true},
		{"identity on an old host", old, named, false},
		{"identity on an unregistered host", nil, named, false},
	} {
		if got := supportsIdentity(tt.host, tt.spec, false); got != tt.want {
			t.Errorf("%s: supportsIdentity = %v, want %v", tt.name, got, tt.want)
		}
	}
}

const testWorkloadUID = "workload-uid"

// A Workload deleted mid-start has a host but no recorded workload id; it must still be stopped.
func TestFinalizeStopsWorkloadWithoutRecordedPlacement(t *testing.T) {
	reply, err := protojson.Marshal(&runtimev2.WorkloadStopResponse{
		WorkloadStatus: &runtimev2.WorkloadStatus{WorkloadId: testWorkloadUID, WorkloadState: runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING},
	})
	if err != nil {
		t.Fatalf("marshal stop response: %v", err)
	}

	bus := &mockBus{reply: &wasmbus.Message{Data: reply}}
	r := &WorkloadReconciler{Bus: bus}
	workload := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: "deleted-mid-start", Namespace: "default", UID: testWorkloadUID},
		Status:     runtimev1alpha1.WorkloadStatus{HostID: "host-1"},
	}

	if err := r.finalize(context.Background(), workload); err != nil {
		t.Fatalf("finalize: %v", err)
	}

	if want := "runtime.host.host-1.workload.stop"; bus.gotSubject != want {
		t.Fatalf("stop sent to %q, want %q", bus.gotSubject, want)
	}
	var req runtimev2.WorkloadStopRequest
	if err := protojson.Unmarshal(bus.gotData, &req); err != nil {
		t.Fatalf("unmarshal stop request: %v", err)
	}
	if req.GetWorkloadId() != testWorkloadUID {
		t.Errorf("stop named workload %q, want the Workload's UID %q", req.GetWorkloadId(), testWorkloadUID)
	}
}

// No host was ever selected, so no start was sent and there is nothing to stop.
func TestFinalizeSkipsWorkloadWithoutHost(t *testing.T) {
	bus := &mockBus{err: errors.New("no request expected")}
	r := &WorkloadReconciler{Bus: bus}
	workload := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: "unscheduled", Namespace: "default", UID: testWorkloadUID},
	}

	if err := r.finalize(context.Background(), workload); err != nil {
		t.Fatalf("finalize: %v", err)
	}
	if bus.gotSubject != "" {
		t.Errorf("finalize sent %q for a Workload with no host", bus.gotSubject)
	}
}

// newWorkloadClient builds a fake client wired with the HostID index the
// Workload reconciler uses to look up the Host it is placed on. Workload status
// is a subresource, as on a cluster, so Reconcile can patch it.
func newWorkloadClient(t *testing.T, objs ...client.Object) client.WithWatch {
	t.Helper()
	return fake.NewClientBuilder().
		WithScheme(newScaleTestScheme(t)).
		WithObjects(objs...).
		WithStatusSubresource(&runtimev1alpha1.Workload{}).
		WithIndex(&corev1.ConfigMap{}, pendingStopHostIndex, pendingStopIndexValue).
		WithIndex(&runtimev1alpha1.Host{}, hostIDIndex,
			func(obj client.Object) []string {
				host, ok := obj.(*runtimev1alpha1.Host)
				if !ok || host.HostID == "" {
					return nil
				}
				return []string{host.HostID}
			}).
		Build()
}

func placedWorkload() *runtimev1alpha1.Workload {
	w := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: placedName, UID: testWorkloadUID},
	}
	w.Status.HostID = testHeartbeatHostID
	w.Status.WorkloadID = "workload-id"
	w.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadConditionPlacement))
	return w
}

// A stop that fails on a host still heartbeating may have left the workload
// running, so the finalizer must stay and the stop be retried.
func TestFinalizeRetriesFailedStopOnReadyHost(t *testing.T) {
	host := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: "host", Namespace: testNamespace},
		HostID:     testHeartbeatHostID,
	}
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	stopErr := errors.New("nats: timeout")
	r := &WorkloadReconciler{
		Client:            newWorkloadClient(t, host),
		Bus:               &mockBus{err: stopErr},
		OperatorNamespace: testNamespace,
	}

	if err := r.finalize(context.Background(), placedWorkload()); !errors.Is(err, stopErr) {
		t.Fatalf("finalize returned %v, want the stop error so it is retried", err)
	}
}

// A host that stopped heartbeating may never answer, and its Host may never be
// reaped, so waiting on it could block the deletion for good.
func TestFinalizeGivesUpFailedStopOnUnavailableHost(t *testing.T) {
	host := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: "host", Namespace: testNamespace},
		HostID:     testHeartbeatHostID,
	}
	r := &WorkloadReconciler{
		Client:            newWorkloadClient(t, host),
		Bus:               &mockBus{err: errors.New("nats: timeout")},
		OperatorNamespace: testNamespace,
	}

	if err := r.finalize(context.Background(), placedWorkload()); err != nil {
		t.Fatalf("finalize: %v", err)
	}
}

// A Host being deleted is still Ready, but nothing new may be placed on it.
func TestFindFreeHostSkipsHostBeingDeleted(t *testing.T) {
	deleting := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{
			Name:              "deleting",
			Namespace:         testNamespace,
			DeletionTimestamp: &metav1.Time{Time: time.Now()},
			Finalizers:        []string{hostFinalizerName},
		},
		HostID: "deleting-host",
	}
	deleting.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
	live := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: "live", Namespace: testNamespace},
		HostID:     "live-host",
	}
	live.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))

	s := runtime.NewScheme()
	if err := runtimev1alpha1.AddToScheme(s); err != nil {
		t.Fatalf("add runtime v1alpha1: %v", err)
	}
	r := &WorkloadReconciler{
		Client: fake.NewClientBuilder().
			WithScheme(s).
			WithObjects(deleting, live).
			WithIndex(&runtimev1alpha1.Host{}, workloadSchedulableHostsIndex, schedulableHostIndexValue).
			Build(),
		OperatorNamespace: testNamespace,
		AllowSharedHosts:  true,
	}
	workload := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: "pending"},
	}

	// findFreeHost shuffles its candidates, so one pick could miss the bug.
	for range 20 {
		host, err := r.findFreeHost(context.Background(), workload)
		if err != nil {
			t.Fatalf("findFreeHost: %v", err)
		}
		if host.HostID != live.HostID {
			t.Fatalf("placed on host %q, want %q", host.HostID, live.HostID)
		}
	}
}

// Pinning skips findFreeHost, so it must refuse a Host being deleted itself.
func TestHostSelectionWaitsOnPinnedHostBeingDeleted(t *testing.T) {
	deleting := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{
			Name:              "deleting",
			Namespace:         testNamespace,
			DeletionTimestamp: &metav1.Time{Time: time.Now()},
			Finalizers:        []string{hostFinalizerName},
		},
		HostID: testHeartbeatHostID,
	}
	r := &WorkloadReconciler{
		Client:            newWorkloadClient(t, deleting),
		OperatorNamespace: testNamespace,
	}
	workload := &runtimev1alpha1.Workload{
		ObjectMeta: metav1.ObjectMeta{Name: pinnedName},
	}
	workload.Spec.HostID = testHeartbeatHostID
	workload.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadConditionConfig))

	if err := r.reconcileHostSelection(context.Background(), workload); err == nil {
		t.Fatal("host selection accepted a pinned host that is being deleted")
	}
	if workload.Status.HostID != "" {
		t.Errorf("recorded HostID %q for a host that is being deleted", workload.Status.HostID)
	}
}

// Pinning skips findFreeHost, so it must apply the Environment rule itself:
// with sharing disabled, spec.hostId cannot reach another tenant's host.
func TestHostSelectionHoldsPinnedHostToEnvironment(t *testing.T) {
	for _, tc := range []struct {
		name        string
		shared      bool
		environment string
		registered  bool
		wantPlaced  bool
		wantEvent   string
	}{
		{name: "other tenant", environment: otherTenant, registered: true, wantEvent: "CrossEnvironmentSchedulingDenied"},
		{name: "own tenant", environment: testTenant, registered: true, wantPlaced: true},
		{name: "unregistered", environment: testTenant, wantEvent: "PinnedHostNotRegistered"},
		{name: "shared hosts", shared: true, environment: otherTenant, registered: true, wantPlaced: true},
	} {
		var objs []client.Object
		if tc.registered {
			objs = append(objs, &runtimev1alpha1.Host{
				ObjectMeta:  metav1.ObjectMeta{Name: pinnedName, Namespace: testNamespace},
				HostID:      testHeartbeatHostID,
				Environment: tc.environment,
			})
		}
		recorder := events.NewFakeRecorder(4)
		r := &WorkloadReconciler{
			Client:            newWorkloadClient(t, objs...),
			Recorder:          recorder,
			OperatorNamespace: testNamespace,
			AllowSharedHosts:  tc.shared,
		}
		workload := &runtimev1alpha1.Workload{
			ObjectMeta: metav1.ObjectMeta{Name: pinnedName, Namespace: testTenant},
		}
		workload.Spec.HostID = testHeartbeatHostID
		workload.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadConditionConfig))

		err := r.reconcileHostSelection(context.Background(), workload)
		if placed := workload.Status.HostID == testHeartbeatHostID; placed != tc.wantPlaced {
			t.Errorf("%s: placed = %v (err %v), want %v", tc.name, placed, err, tc.wantPlaced)
		}
		if tc.wantPlaced && workload.Status.Environment != tc.environment {
			t.Errorf("%s: Environment = %q, want %q", tc.name, workload.Status.Environment, tc.environment)
		}
		select {
		case event := <-recorder.Events:
			if tc.wantEvent == "" || !strings.Contains(event, tc.wantEvent) {
				t.Errorf("%s: unexpected event %q", tc.name, event)
			}
		default:
			if tc.wantEvent != "" {
				t.Errorf("%s: no %s event", tc.name, tc.wantEvent)
			}
		}
	}
}

// A workload placed before the Environment rule covered it, pinned or before
// allowSharedHosts was turned off, is stopped there and selected again.
func TestHostSelectionEvictsPlacedWorkloadOutsideEnvironment(t *testing.T) {
	stopped, err := protojson.Marshal(&runtimev2.WorkloadStopResponse{
		WorkloadStatus: &runtimev2.WorkloadStatus{WorkloadId: testWorkloadUID, WorkloadState: runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING},
	})
	if err != nil {
		t.Fatalf("marshal stop response: %v", err)
	}
	for _, tc := range []struct {
		name        string
		shared      bool
		environment string
		stopErr     error
		limited     bool
		wantEvicted bool
		wantStop    bool
	}{
		{name: "other tenant", environment: otherTenant, wantEvicted: true, wantStop: true},
		{name: "stop fails", environment: otherTenant, stopErr: errors.New("nats: timeout"), wantStop: true},
		{name: "paced", environment: otherTenant, limited: true},
		{name: "own tenant", environment: testTenant},
		{name: "shared hosts", shared: true, environment: otherTenant},
	} {
		host := &runtimev1alpha1.Host{
			ObjectMeta:  metav1.ObjectMeta{Name: placedName, Namespace: testNamespace},
			HostID:      testHeartbeatHostID,
			Environment: tc.environment,
		}
		host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
		bus := &mockBus{reply: &wasmbus.Message{Data: stopped}, err: tc.stopErr}
		recorder := events.NewFakeRecorder(4)
		r := &WorkloadReconciler{
			Client:            newWorkloadClient(t, host),
			Bus:               bus,
			Recorder:          recorder,
			OperatorNamespace: testNamespace,
			AllowSharedHosts:  tc.shared,
		}
		if tc.limited {
			r.EvictionLimiter = rate.NewLimiter(0, 0)
		}
		workload := &runtimev1alpha1.Workload{
			ObjectMeta: metav1.ObjectMeta{Name: placedName, Namespace: testTenant, UID: testWorkloadUID},
		}
		workload.Status.HostID = testHeartbeatHostID
		workload.Status.WorkloadID = testWorkloadUID
		workload.Status.SetConditions(
			condition.ReadyCondition(runtimev1alpha1.WorkloadConditionPlacement),
			condition.ReadyCondition(runtimev1alpha1.WorkloadConditionSync),
			condition.ReadyCondition(condition.TypeReady),
		)

		err := r.reconcileHostSelection(context.Background(), workload)
		if evicted := workload.Status.HostID == ""; evicted != tc.wantEvicted {
			t.Errorf("%s: evicted = %v (err %v), want %v", tc.name, evicted, err, tc.wantEvicted)
		}
		if tc.wantEvicted && workload.Status.WorkloadID != "" {
			t.Errorf("%s: kept WorkloadID %q after eviction", tc.name, workload.Status.WorkloadID)
		}
		// Nothing after HostSelection may still say the stopped workload runs.
		if tc.wantEvicted && !workload.Status.AnyUnknown(condition.TypeReady) {
			t.Errorf("%s: Ready = %s after eviction", tc.name, workload.Status.GetCondition(condition.TypeReady).Status)
		}
		if tc.limited && err == nil {
			t.Errorf("%s: a paced eviction reported nothing", tc.name)
		}
		if stopSent := bus.gotSubject != ""; stopSent != tc.wantStop {
			t.Errorf("%s: stop sent = %v, want %v", tc.name, stopSent, tc.wantStop)
		}
		if (err != nil) != (tc.wantStop || tc.limited) {
			t.Errorf("%s: err = %v", tc.name, err)
		}
		// A host that did not answer is not asked again within the interval.
		if tc.stopErr != nil {
			bus.gotSubject = ""
			again := r.reconcileHostSelection(context.Background(), workload)
			if bus.gotSubject != "" || !condition.IsStatusUnknown(again) {
				t.Errorf("%s: retried the stop at once (sent %q, err %v)", tc.name, bus.gotSubject, again)
			}
		}
		// Recorded once the stop goes through, not on each failed attempt.
		if got := drainEvents(recorder); tc.wantEvicted != (len(got) == 1 && strings.Contains(got[0], "CrossEnvironmentSchedulingDenied")) {
			t.Errorf("%s: events = %q", tc.name, got)
		}
	}
}

func deletingHost(hostID string) *runtimev1alpha1.Host {
	return &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{
			Name:              hostID,
			Namespace:         testNamespace,
			DeletionTimestamp: &metav1.Time{Time: time.Now()},
			Finalizers:        []string{hostFinalizerName},
		},
		HostID: hostID,
	}
}

// A host chosen before its deletion began must not get the start: its
// finalizer has listed its Workloads already and would miss this one.
func TestPlacementSkipsHostBeingDeleted(t *testing.T) {
	for _, pinned := range []bool{false, true} {
		bus := &mockBus{err: errors.New("no request expected")}
		r := &WorkloadReconciler{
			Client:            newWorkloadClient(t, deletingHost(testHeartbeatHostID)),
			Bus:               bus,
			OperatorNamespace: testNamespace,
		}
		workload := &runtimev1alpha1.Workload{ObjectMeta: metav1.ObjectMeta{Name: "chosen"}}
		workload.Status.HostID = testHeartbeatHostID
		if pinned {
			workload.Spec.HostID = testHeartbeatHostID
		}

		if err := place(context.Background(), r, workload); err == nil {
			t.Fatalf("pinned=%v: placement succeeded on a host being deleted", pinned)
		}
		if bus.gotSubject != "" {
			t.Errorf("pinned=%v: sent %q to a host being deleted", pinned, bus.gotSubject)
		}
		// Unpinned goes back to host selection; pinned has nowhere else to go.
		wantHostID := ""
		if pinned {
			wantHostID = testHeartbeatHostID
		}
		if workload.Status.HostID != wantHostID {
			t.Errorf("pinned=%v: HostID = %q, want %q", pinned, workload.Status.HostID, wantHostID)
		}
	}
}

// A chosen host whose Host is already gone is not started on either. A pinned
// one may simply not be registered yet, so its start is still sent.
func TestPlacementSkipsHostThatIsGone(t *testing.T) {
	for _, pinned := range []bool{false, true} {
		bus := &mockBus{err: errors.New("host unreachable")}
		r := &WorkloadReconciler{Client: newWorkloadClient(t), Bus: bus, OperatorNamespace: testNamespace}
		workload := &runtimev1alpha1.Workload{ObjectMeta: metav1.ObjectMeta{Name: "chosen"}}
		workload.Status.HostID = testHeartbeatHostID
		if pinned {
			workload.Spec.HostID = testHeartbeatHostID
		}

		_ = place(context.Background(), r, workload)
		if sent := bus.gotSubject != ""; sent != pinned {
			t.Errorf("pinned=%v: start sent = %v", pinned, sent)
		}
		if !pinned && workload.Status.HostID != "" {
			t.Errorf("an unpinned workload kept HostID %q for a host that is gone", workload.Status.HostID)
		}
	}
}

// A draining host still answers status, so sync has to read the Host itself.
func TestSyncFailsWhenHostIsGoingAway(t *testing.T) {
	for name, objs := range map[string][]client.Object{
		"deleted":       nil,
		"being deleted": {deletingHost(testHeartbeatHostID)},
	} {
		bus := &mockBus{err: errors.New("no request expected")}
		r := &WorkloadReconciler{
			Client:            newWorkloadClient(t, objs...),
			Bus:               bus,
			OperatorNamespace: testNamespace,
		}

		if err := r.reconcileSync(context.Background(), placedWorkload()); err == nil {
			t.Errorf("%s: sync succeeded for a workload whose host is %s", name, name)
		}
		if bus.gotSubject != "" {
			t.Errorf("%s: asked the host for status anyway (%q)", name, bus.gotSubject)
		}
	}

	live := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: "live", Namespace: testNamespace},
		HostID:     testHeartbeatHostID,
	}
	bus := &mockBus{err: errors.New("host unreachable")}
	r := &WorkloadReconciler{Client: newWorkloadClient(t, live), Bus: bus, OperatorNamespace: testNamespace}
	_ = r.reconcileSync(context.Background(), placedWorkload())
	if bus.gotSubject == "" {
		t.Errorf("sync never asked a live host for the workload's status")
	}
}

// Once the Host is gone there is nothing left to stop the workload on.
func TestFinalizeGivesUpFailedStopWhenHostIsGone(t *testing.T) {
	r := &WorkloadReconciler{
		Client:            newWorkloadClient(t),
		Bus:               &mockBus{err: errors.New("nats: no responders available for request")},
		OperatorNamespace: testNamespace,
	}

	if err := r.finalize(context.Background(), placedWorkload()); err != nil {
		t.Fatalf("finalize: %v", err)
	}
}

// The host matches plugin secret grants by the replica set, daemon set, and
// deployment names a start request carries, so placement takes them from the
// verified controller chain and never from annotations written on the Workload.
func TestReplicaAnnotationsComeFromOwners(t *testing.T) {
	const keptAnnotation, keptValue = "example.com/kept", "yes"
	spoofed := map[string]string{
		workloadDeploymentNameAnnotation:   "spoofed-deployment",
		workloadDaemonSetNameAnnotation:    "spoofed-daemonset",
		workloadReplicaSetNameAnnotation:   "spoofed-replicaset",
		workloadReplicaSetLegacyAnnotation: "spoofed-replicaset",
		keptAnnotation:                     keptValue,
	}

	for _, tc := range []struct {
		name   string
		owners ownerAnnotations
		want   map[string]string
	}{
		{"unowned", ownerAnnotations{}, map[string]string{keptAnnotation: keptValue}},
		{"a deployment replica", ownerAnnotations{replicaSet: "billing-api-5d8f9c", deployment: "billing-api"}, map[string]string{
			keptAnnotation:                   keptValue,
			workloadReplicaSetNameAnnotation: "billing-api-5d8f9c",
			workloadDeploymentNameAnnotation: "billing-api",
		}},
		{"a standalone replica", ownerAnnotations{replicaSet: "standalone"}, map[string]string{
			keptAnnotation:                   keptValue,
			workloadReplicaSetNameAnnotation: "standalone",
		}},
		{"a daemonset replica", ownerAnnotations{daemonSet: "log-shipper"}, map[string]string{
			keptAnnotation:                  keptValue,
			workloadDaemonSetNameAnnotation: "log-shipper",
		}},
	} {
		got := annotationsForOwner(spoofed, tc.owners)
		if !maps.Equal(got, tc.want) {
			t.Errorf("%s: got %v, want %v", tc.name, got, tc.want)
		}
	}
}

// A blip stalls a host's evictions for one stop timeout; only failures in a row
// stretch it, up to a reconcile interval, and an answer clears it.
func TestStalledHostsBackOff(t *testing.T) {
	var s stalledHosts
	if s.stalled("h") {
		t.Fatal("a host that never failed is stalled")
	}
	waits := make([]time.Duration, 0, 5)
	for range 5 {
		s.failed("h")
		waits = append(waits, time.Until(s.stalls["h"].until).Round(time.Second))
	}
	want := []time.Duration{5 * time.Second, 10 * time.Second, 20 * time.Second, 30 * time.Second, 30 * time.Second}
	for i := range want {
		if waits[i] != want[i] {
			t.Fatalf("waits = %v, want %v", waits, want)
		}
	}
	if !s.stalled("h") {
		t.Fatal("a failing host is not stalled")
	}
	s.answered("h")
	if s.stalled("h") {
		t.Fatal("an answer did not clear the stall")
	}
	// A host whose stall ended long ago, such as one since removed, is
	// forgotten the next time any host fails.
	s.stalls["removed"] = hostStall{failures: 3, until: time.Now().Add(-2 * workloadReconcileInterval)}
	s.failed("other")
	if _, kept := s.stalls["removed"]; kept {
		t.Error("a long-expired stall was kept")
	}
}

// Eviction gives up on a stop only for a host known to have failed, and only
// the first workload there spends a stop timeout: the rest are dropped without
// asking. A host that is merely not reporting may still run its workloads, so
// they are kept until a stop goes through.
func TestEvictionGivesUpOnlyOnFailedHost(t *testing.T) {
	for _, tc := range []struct {
		name        string
		ready       condition.Condition
		wantDropped bool
	}{
		{name: "failed", ready: condition.ErrorCondition(condition.TypeReady, "Reconcile", errors.New("host has not reported recently")), wantDropped: true},
		{name: "not reporting", ready: condition.UnknownCondition(condition.TypeReady, "Reconcile", "host is not reporting")},
	} {
		host := &runtimev1alpha1.Host{
			ObjectMeta:  metav1.ObjectMeta{Name: "quiet", Namespace: testNamespace},
			HostID:      testHeartbeatHostID,
			Environment: otherTenant,
		}
		host.Status.SetConditions(tc.ready)
		bus := &mockBus{err: errors.New("nats: no responders available for request")}
		r := &WorkloadReconciler{Client: newWorkloadClient(t, host), Bus: bus, OperatorNamespace: testNamespace}
		placed := func(name string) *runtimev1alpha1.Workload {
			w := &runtimev1alpha1.Workload{
				ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: testTenant, UID: types.UID(name)},
			}
			w.Status.HostID = testHeartbeatHostID
			return w
		}

		first := placed("first")
		_ = r.reconcileHostSelection(context.Background(), first)
		if dropped := first.Status.HostID == ""; dropped != tc.wantDropped || bus.gotSubject == "" {
			t.Errorf("%s: first dropped = %v, stop sent %q; want dropped = %v after one try",
				tc.name, dropped, bus.gotSubject, tc.wantDropped)
		}

		bus.gotSubject = ""
		second := placed("second")
		_ = r.reconcileHostSelection(context.Background(), second)
		if dropped := second.Status.HostID == ""; dropped != tc.wantDropped || bus.gotSubject != "" {
			t.Errorf("%s: second dropped = %v, stop sent %q; want dropped = %v without asking",
				tc.name, dropped, bus.gotSubject, tc.wantDropped)
		}
		// Each dropped workload's stop stays pending in case the host recovers.
		if records, want := pendingStopRecords(t, r), map[bool]int{true: 2}[tc.wantDropped]; len(records) != want {
			t.Errorf("%s: %d pending stops recorded, want %d", tc.name, len(records), want)
		}
	}
}

// The wait for an unregistered pinned host is recorded once, when it begins.
func TestPinnedHostNotRegisteredRecordedOnce(t *testing.T) {
	recorder := events.NewFakeRecorder(4)
	r := &WorkloadReconciler{Client: newWorkloadClient(t), Recorder: recorder, OperatorNamespace: testNamespace}
	workload := &runtimev1alpha1.Workload{ObjectMeta: metav1.ObjectMeta{Name: pinnedName, Namespace: testTenant}}
	workload.Spec.HostID = testHeartbeatHostID
	workload.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadConditionConfig))

	for pass := range 4 {
		err := r.reconcileHostSelection(context.Background(), workload)
		// What the conditioned reconciler records from the returned error.
		workload.Status.SetConditions(condition.UnknownCondition(
			runtimev1alpha1.WorkloadConditionHostSelection, "Reconcile", err.Error()))
		// A pass that failed another way in between does not restart the wait.
		if pass == 1 {
			workload.Status.SetConditions(condition.ErrorCondition(
				runtimev1alpha1.WorkloadConditionHostSelection, "Reconcile", errors.New("list hosts: timeout")))
		}
	}
	if got := drainEvents(recorder); len(got) != 1 {
		t.Fatalf("events = %q, want one when the wait began", got)
	}

	// Pinned to another unregistered host, it is a new wait.
	workload.Spec.HostID = "another-host"
	_ = r.reconcileHostSelection(context.Background(), workload)
	if got := drainEvents(recorder); len(got) != 1 || !strings.Contains(got[0], "another-host") {
		t.Errorf("events = %q, want one for the new host", got)
	}
}

// The mapping has to agree with findFreeHost and the pinned path of host
// selection: a Workload it skips waits out its reconcile interval.
func TestWorkloadsForHostEnqueuesThoseItCanTake(t *testing.T) {
	const (
		arrivingID = "arriving"
		otherID    = "other"
		tenant     = "tenant-a"
		otherGroup = "other-group"
	)
	matching := map[string]string{testHostGroupLabel: testHostGroup}
	pending := func(name, namespace string, spec runtimev1alpha1.WorkloadSpec) *runtimev1alpha1.Workload {
		return &runtimev1alpha1.Workload{ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: namespace}, Spec: spec}
	}
	placed := pending("placed", tenant, runtimev1alpha1.WorkloadSpec{HostSelector: matching})
	placed.Status.HostID = otherID
	placed.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadConditionPlacement))
	// Placed on this very Host already: nothing to wake.
	placedHere := pending("placed-here", tenant, runtimev1alpha1.WorkloadSpec{HostSelector: matching})
	placedHere.Status.HostID = arrivingID
	placedHere.Status.SetConditions(condition.ReadyCondition(runtimev1alpha1.WorkloadConditionPlacement))
	// Shared mode records a pinned host before that Host exists.
	pinnedRecorded := pending("pinned-recorded", tenant, runtimev1alpha1.WorkloadSpec{HostID: arrivingID})
	pinnedRecorded.Status.HostID = arrivingID
	// A host was chosen but the start has not succeeded; another Host cannot help.
	chosenElsewhere := pending("chosen-elsewhere", tenant, runtimev1alpha1.WorkloadSpec{HostSelector: matching})
	chosenElsewhere.Status.HostID = otherID
	// Chosen for this host before it was Ready: its arrival is the retry.
	chosenHere := pending("chosen-here", tenant, runtimev1alpha1.WorkloadSpec{HostSelector: matching})
	chosenHere.Status.HostID = arrivingID
	objects := []client.Object{
		placedHere, pinnedRecorded, chosenElsewhere, chosenHere,
		pending("selected", tenant, runtimev1alpha1.WorkloadSpec{HostSelector: matching}),
		pending("no-selector", tenant, runtimev1alpha1.WorkloadSpec{}),
		pending("own-environment", tenant, runtimev1alpha1.WorkloadSpec{HostSelector: matching, Environment: tenant}),
		pending("other-group", tenant, runtimev1alpha1.WorkloadSpec{HostSelector: map[string]string{testHostGroupLabel: otherGroup}}),
		pending("other-namespace", "tenant-b", runtimev1alpha1.WorkloadSpec{HostSelector: matching}),
		pending("other-environment", tenant, runtimev1alpha1.WorkloadSpec{HostSelector: matching, Environment: "tenant-b"}),
		pending("pinned", tenant, runtimev1alpha1.WorkloadSpec{HostID: arrivingID, HostSelector: map[string]string{testHostGroupLabel: otherGroup}}),
		pending("pinned-elsewhere", tenant, runtimev1alpha1.WorkloadSpec{HostID: otherID, HostSelector: matching}),
		// Woken only by a Host that enforces its identity.
		pending("identity", tenant, runtimev1alpha1.WorkloadSpec{
			HostSelector: matching,
			IdentityRef:  &corev1.LocalObjectReference{Name: testIdentityRef},
		}),
		placed,
	}

	ready := func(mutate func(*runtimev1alpha1.Host)) *runtimev1alpha1.Host {
		host := &runtimev1alpha1.Host{
			ObjectMeta:  metav1.ObjectMeta{Name: arrivingID, Namespace: testNamespace, Labels: matching},
			HostID:      arrivingID,
			Environment: tenant,
		}
		host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))
		if mutate != nil {
			mutate(host)
		}
		return host
	}

	isolated := []string{"chosen-here", "no-selector", "own-environment", "pinned", "pinned-recorded", "selected"}
	withIdentity := append(slices.Clone(isolated), "identity")
	slices.Sort(withIdentity)

	for _, tc := range []struct {
		name         string
		allowSharing bool
		host         *runtimev1alpha1.Host
		want         []string
	}{
		{
			name: "isolated, a Host in the Workload's namespace",
			host: ready(nil),
			want: isolated,
		},
		{
			name:         "shared, a Host in any Environment",
			allowSharing: true,
			host:         ready(func(h *runtimev1alpha1.Host) { h.Environment = "elsewhere" }),
			want:         []string{"chosen-here", "no-selector", "other-namespace", "pinned", "pinned-recorded", "selected"},
		},
		{
			name: "isolated, a Host that enforces identity",
			host: ready(func(h *runtimev1alpha1.Host) { h.Status.WorkloadIdentity = true }),
			want: withIdentity,
		},
		{
			name: "a Host not Ready yet",
			host: ready(func(h *runtimev1alpha1.Host) { h.Status.Conditions = nil }),
		},
		{
			name: "a Host being deleted",
			host: ready(func(h *runtimev1alpha1.Host) { h.DeletionTimestamp = &metav1.Time{Time: time.Now()} }),
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := &WorkloadReconciler{
				Client: fake.NewClientBuilder().
					WithScheme(newScaleTestScheme(t)).
					WithObjects(objects...).
					WithIndex(&runtimev1alpha1.Workload{}, workloadUnplacedIndex, unplacedWorkloadIndexValue).
					Build(),
				AllowSharedHosts: tc.allowSharing,
			}

			var got []string
			for _, request := range r.workloadsForHost(context.Background(), tc.host) {
				got = append(got, request.Name)
			}
			slices.Sort(got)
			if !slices.Equal(got, tc.want) {
				t.Fatalf("enqueued %v, want %v", got, tc.want)
			}
		})
	}
}

func TestWorkloadsForHostIgnoresFailedList(t *testing.T) {
	r := &WorkloadReconciler{
		Client: fake.NewClientBuilder().
			WithScheme(newScaleTestScheme(t)).
			WithInterceptorFuncs(interceptor.Funcs{
				List: func(context.Context, client.WithWatch, client.ObjectList, ...client.ListOption) error {
					return errors.New("cache not synced")
				},
			}).
			Build(),
	}
	host := &runtimev1alpha1.Host{}
	host.Status.SetConditions(condition.ReadyCondition(condition.TypeReady))

	if requests := r.workloadsForHost(context.Background(), host); requests != nil {
		t.Fatalf("enqueued %v after a failed list", requests)
	}
}

// Every Workload a Host event wakes is enqueued, but spread out, so placements
// see the Hosts that turn Ready just after this one. Deletes wake nothing.
func TestHostEventsSpreadWakeupsAndIgnoreDeletes(t *testing.T) {
	requests := make([]reconcile.Request, 50)
	for i := range requests {
		requests[i] = reconcile.Request{NamespacedName: types.NamespacedName{Namespace: "tenant", Name: fmt.Sprintf("w%d", i)}}
	}
	const spread = time.Second
	h := enqueueSpread(func(context.Context, client.Object) []reconcile.Request { return requests }, spread)
	q := &delayRecordingQueue{TypedRateLimitingInterface: workqueue.NewTypedRateLimitingQueue(workqueue.DefaultTypedControllerRateLimiter[reconcile.Request]())}
	defer q.ShutDown()
	h.Update(context.Background(), event.UpdateEvent{ObjectOld: &runtimev1alpha1.Host{}, ObjectNew: &runtimev1alpha1.Host{}}, q)
	if len(q.delays) != len(requests) {
		t.Fatalf("enqueued %d of %d", len(q.delays), len(requests))
	}
	distinct := map[time.Duration]bool{}
	for _, d := range q.delays {
		if d < 0 || d >= spread {
			t.Fatalf("delay %v outside [0, %v)", d, spread)
		}
		distinct[d] = true
	}
	if len(distinct) < 2 {
		t.Fatal("wake-ups were not spread")
	}
	if ignoreDeletes.Delete(event.DeleteEvent{Object: &runtimev1alpha1.Host{}}) {
		t.Fatal("a deleted Host woke Workloads")
	}
	if !ignoreDeletes.Update(event.UpdateEvent{ObjectOld: &runtimev1alpha1.Host{}, ObjectNew: &runtimev1alpha1.Host{}}) {
		t.Fatal("ignoreDeletes filtered an update")
	}
}

type delayRecordingQueue struct {
	workqueue.TypedRateLimitingInterface[reconcile.Request]
	delays []time.Duration
}

func (q *delayRecordingQueue) AddAfter(item reconcile.Request, d time.Duration) {
	q.delays = append(q.delays, d)
}
