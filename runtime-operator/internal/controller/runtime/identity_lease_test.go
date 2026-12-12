package runtime

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"errors"
	"math"
	"strconv"
	"strings"
	"testing"
	"time"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/workloadidentity"
	"google.golang.org/protobuf/encoding/protojson"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
)

func identitySigner(t *testing.T) *workloadidentity.Signer {
	t.Helper()
	signer, err := workloadidentity.NewSigner("operator-1", ed25519.NewKeyFromSeed(bytes.Repeat([]byte{7}, 32)),
		[]workloadidentity.Policy{{Namespace: metav1.NamespaceDefault, Identity: &runtimev2.WorkloadIdentity{
			IdentityRef: testIdentityRef, ApprovedDigests: []string{"sha256:" + strings.Repeat("a", 64)},
		}}})
	if err != nil {
		t.Fatal(err)
	}
	return signer
}

func identityLeaseWorkload() *runtimev1alpha1.Workload {
	workload := identityWorkload(&corev1.LocalObjectReference{Name: testIdentityRef})
	workload.UID = types.UID("w1")
	workload.Status.Owner = &runtimev1alpha1.WorkloadOwner{
		Kind: "Workload", Name: workload.Name, UID: workload.UID,
	}
	return workload
}

func TestIdentityLeasesReachStartAndRenewWithDurableSequences(t *testing.T) {
	ctx := context.Background()
	workload := identityLeaseWorkload()
	host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Labels: map[string]string{hostAcceptsOwnerLabel: strconv.FormatBool(true), hostVerifiesIdentityLeasesLabel: strconv.FormatBool(true)}}, Status: runtimev1alpha1.HostStatus{WorkloadIdentity: true}}
	kube := newWorkloadClient(t, workload)
	if err := kube.Get(ctx, client.ObjectKeyFromObject(workload), workload); err != nil {
		t.Fatal(err)
	}
	r := &WorkloadReconciler{Client: kube, IdentityLeases: identitySigner(t)}
	spec, err := r.startSpec(ctx, workload, host)
	if err != nil {
		t.Fatal(err)
	}
	if len(spec.GetIdentity().GetSignedLease()) == 0 || workload.Status.IdentityLease.Sequence != 1 {
		t.Fatal("start did not get a signed lease and durable sequence")
	}
	persisted := &runtimev1alpha1.Workload{}
	if err := kube.Get(ctx, client.ObjectKeyFromObject(workload), persisted); err != nil {
		t.Fatal(err)
	}
	if persisted.Status.IdentityLease.Sequence != 1 {
		t.Fatal("sequence was not persisted before start")
	}

	// Simulate a new leader, a successful start, and a renewal coming due.
	persisted.Status.WorkloadID = "w1"
	if err := kube.Status().Update(ctx, persisted); err != nil {
		t.Fatal(err)
	}
	persisted.Status.IdentityLease.RenewAfter = metav1.Time{}
	if err := kube.Status().Update(ctx, persisted); err != nil {
		t.Fatal(err)
	}
	bus := &mockBus{reply: &wasmbus.Message{Data: []byte(`{}`)}}
	r = &WorkloadReconciler{Client: kube, IdentityLeases: identitySigner(t), Bus: bus}
	if err := r.renewIdentityLease(ctx, persisted); err != nil {
		t.Fatal(err)
	}
	var renewal runtimev2.WorkloadIdentityRenewRequest
	if err := protojson.Unmarshal(bus.gotData, &renewal); err != nil {
		t.Fatal(err)
	}
	if renewal.WorkloadId != "w1" || renewal.IdentityRef != testIdentityRef || len(renewal.SignedLease) == 0 {
		t.Fatal("renewal lost identity or signed lease")
	}
	parts := strings.Split(string(renewal.SignedLease), ".")
	payload, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		t.Fatal(err)
	}
	var claims struct {
		Sequence uint64 `json:"seq"`
		Host     string `json:"host_id"`
		Workload string `json:"workload_id"`
	}
	if err := json.Unmarshal(payload, &claims); err != nil {
		t.Fatal(err)
	}
	if claims.Sequence != 2 || claims.Host != testHeartbeatHostID || claims.Workload != "w1" {
		t.Fatalf("wrong renewal claims: %+v", claims)
	}
	bus.gotData = nil
	if err := r.renewIdentityLease(ctx, persisted); err != nil {
		t.Fatal(err)
	}
	if bus.gotData != nil {
		t.Fatal("metadata write triggered an immediate second renewal")
	}
}

func TestIdentitySequenceRefusesReplacedDeletingOrInvalidWorkloads(t *testing.T) {
	for _, sequence := range []int64{-1, math.MaxInt64} {
		workload := identityLeaseWorkload()
		workload.Status.IdentityLease = &runtimev1alpha1.IdentityLeaseStatus{Sequence: sequence}
		r := &WorkloadReconciler{Client: newWorkloadClient(t, workload), IdentityLeases: identitySigner(t)}
		if err := r.Get(t.Context(), client.ObjectKeyFromObject(workload), workload); err != nil {
			t.Fatal(err)
		}
		if _, err := r.mintIdentityLease(context.Background(), workload, nil); err == nil {
			t.Fatal("accepted an invalid sequence")
		}
	}
	workload := identityLeaseWorkload()
	r := &WorkloadReconciler{Client: newWorkloadClient(t, workload), IdentityLeases: identitySigner(t)}
	if err := r.Get(t.Context(), client.ObjectKeyFromObject(workload), workload); err != nil {
		t.Fatal(err)
	}
	stale := workload.DeepCopy()
	workload.Annotations = map[string]string{"placement-change": "updated"}
	if err := r.Update(t.Context(), workload); err != nil {
		t.Fatal(err)
	}
	if _, err := r.mintIdentityLease(t.Context(), stale, nil); err == nil {
		t.Fatal("signed after placement metadata changed")
	}
	workload.UID = types.UID("replaced")
	if _, err := r.mintIdentityLease(context.Background(), workload, nil); err == nil {
		t.Fatal("signed for a replaced workload")
	}
}

func TestIdentityRenewalReportsHostRefusal(t *testing.T) {
	bus := &mockBus{reply: &wasmbus.Message{Data: []byte(`{"error":"stale sequence"}`)}}
	if err := NewWashHostClient(bus, "h1").RenewIdentity(context.Background(), &runtimev2.WorkloadIdentityRenewRequest{WorkloadId: "w1"}); err == nil {
		t.Fatal("host refusal was treated as a successful renewal")
	}
}

func TestIdentitySequenceReservationAllowsPlacementStatusToCommit(t *testing.T) {
	workload := identityLeaseWorkload()
	workload.Finalizers = []string{workloadFinalizerName}
	workload.InitializeConditionedStatus()
	host := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: testHeartbeatHostID, Namespace: testNamespace, Labels: map[string]string{hostAcceptsOwnerLabel: strconv.FormatBool(true), hostVerifiesIdentityLeasesLabel: strconv.FormatBool(true)}},
		HostID:     testHeartbeatHostID,
		Status:     runtimev1alpha1.HostStatus{WorkloadIdentity: true},
	}
	kube := newWorkloadClient(t, workload, host)
	bus := &mockBus{reply: &wasmbus.Message{Data: []byte(`{"workloadStatus":{"workloadId":"w1","workloadState":"WORKLOAD_STATE_RUNNING"}}`)}}
	r := &WorkloadReconciler{Client: kube, APIReader: kube, Bus: bus, IdentityLeases: identitySigner(t),
		OperatorNamespace: testNamespace, AllowSharedHosts: true}
	key := client.ObjectKeyFromObject(workload)
	if _, err := r.newReconciler().Reconcile(context.Background(), reconcile.Request{NamespacedName: key}); err != nil {
		t.Fatal(err)
	}
	persisted := &runtimev1alpha1.Workload{}
	if err := kube.Get(context.Background(), key, persisted); err != nil {
		t.Fatal(err)
	}
	if persisted.Status.WorkloadID != "w1" || persisted.Status.IdentityLease.Sequence != 1 || persisted.Status.IdentityLease.Pending {
		t.Fatalf("signed start could not commit placement status: id=%q seq=%d", persisted.Status.WorkloadID,
			persisted.Status.IdentityLease.Sequence)
	}
}

func TestIdentitySigningDoesNotLengthenHealthyPolling(t *testing.T) {
	for _, test := range []struct {
		name     string
		plain    bool
		interval time.Duration
		want     time.Duration
	}{
		{name: "controller interval", want: workloadReconcileInterval},
		{name: "short", interval: 10 * time.Second, want: 10 * time.Second},
		{name: "ordinary workload", plain: true, interval: 30 * time.Minute, want: 30 * time.Minute},
		{name: "long", interval: 10 * time.Minute, want: workloadidentity.RenewInterval},
	} {
		t.Run(test.name, func(t *testing.T) {
			workload := identityLeaseWorkload()
			workload.Finalizers = []string{workloadFinalizerName}
			workload.InitializeConditionedStatus()
			workload.Status.WorkloadID = "w1"
			workload.Status.IdentityLease = &runtimev1alpha1.IdentityLeaseStatus{
				Sequence: 1, RenewAfter: metav1.NewTime(time.Now().Add(time.Hour)),
			}
			if test.plain {
				workload.Spec.IdentityRef = nil
				workload.Status.IdentityLease = nil
			}
			host := &runtimev1alpha1.Host{
				ObjectMeta: metav1.ObjectMeta{Name: testHeartbeatHostID, Namespace: testNamespace, Labels: map[string]string{hostAcceptsOwnerLabel: strconv.FormatBool(true), hostVerifiesIdentityLeasesLabel: strconv.FormatBool(true)}},
				HostID:     testHeartbeatHostID,
				Status:     runtimev1alpha1.HostStatus{WorkloadIdentity: true},
			}
			kube := newWorkloadClient(t, workload, host)
			bus := &mockBus{reply: &wasmbus.Message{Data: []byte(`{"workloadStatus":{"workloadId":"w1","workloadState":"WORKLOAD_STATE_RUNNING"}}`)}}
			r := &WorkloadReconciler{Client: kube, APIReader: kube, Bus: bus, IdentityLeases: identitySigner(t),
				OperatorNamespace: testNamespace, AllowSharedHosts: true, ReadyRequeueInterval: test.interval}
			key := client.ObjectKeyFromObject(workload)
			reconciler := r.newReconciler()
			// The first pass records ready conditions. The second is healthy polling.
			if _, err := reconciler.Reconcile(t.Context(), reconcile.Request{NamespacedName: key}); err != nil {
				t.Fatal(err)
			}
			result, err := reconciler.Reconcile(t.Context(), reconcile.Request{NamespacedName: key})
			if err != nil {
				t.Fatal(err)
			}
			if result.RequeueAfter != test.want {
				t.Fatalf("healthy poll interval = %v, want %v", result.RequeueAfter, test.want)
			}
		})
	}
}

func TestIdentityRenewalFailureRemainsVisibleUntilAcceptance(t *testing.T) {
	for _, transportFailure := range []bool{false, true} {
		workload := identityLeaseWorkload()
		workload.Status.WorkloadID = "w1"
		kube := newWorkloadClient(t, workload)
		if err := kube.Get(t.Context(), client.ObjectKeyFromObject(workload), workload); err != nil {
			t.Fatal(err)
		}
		bus := &mockBus{reply: &wasmbus.Message{Data: []byte(`{"error":"lease refused"}`)}}
		if transportFailure {
			bus.err = errors.New("renewal timed out")
		}
		r := &WorkloadReconciler{Client: kube, APIReader: kube, IdentityLeases: identitySigner(t), Bus: bus}
		if err := r.renewIdentityLease(t.Context(), workload); err == nil {
			t.Fatal("failed renewal reported success")
		}
		// Reconstruct the reconciler from durable state, as after a restart.
		if err := kube.Get(t.Context(), client.ObjectKeyFromObject(workload), workload); err != nil {
			t.Fatal(err)
		}
		version := workload.ResourceVersion
		r = &WorkloadReconciler{Client: kube, APIReader: kube, IdentityLeases: identitySigner(t), Bus: bus}
		if err := r.renewIdentityLease(t.Context(), workload); err == nil {
			t.Fatal("retry delay erased the renewal failure")
		}
		if len(bus.requests) != 1 || workload.ResourceVersion != version {
			t.Fatal("pending renewal was not throttled")
		}
		workload.Status.IdentityLease.RenewAfter = metav1.Time{}
		if err := kube.Status().Update(t.Context(), workload); err != nil {
			t.Fatal(err)
		}
		bus.err = nil
		bus.reply = &wasmbus.Message{Data: []byte(`{}`)}
		if err := r.renewIdentityLease(t.Context(), workload); err != nil {
			t.Fatal(err)
		}
		if err := kube.Get(t.Context(), client.ObjectKeyFromObject(workload), workload); err != nil {
			t.Fatal(err)
		}
		if workload.Status.IdentityLease.Pending || workload.Status.IdentityLease.Sequence != 2 {
			t.Fatal("accepted renewal did not clear pending state and advance its sequence")
		}
		if err := r.renewIdentityLease(t.Context(), workload); err != nil {
			t.Fatal(err)
		}
		if len(bus.requests) != 2 {
			t.Fatal("accepted renewal triggered another immediate RPC")
		}
	}
}

func TestIdentitySequenceIgnoresTenantAnnotationRewinds(t *testing.T) {
	workload := identityLeaseWorkload()
	kube := newWorkloadClient(t, workload)
	if err := kube.Get(t.Context(), client.ObjectKeyFromObject(workload), workload); err != nil {
		t.Fatal(err)
	}
	r := &WorkloadReconciler{Client: kube, APIReader: kube, IdentityLeases: identitySigner(t)}
	for want := int64(1); want <= 3; want++ {
		if _, err := r.mintIdentityLease(t.Context(), workload, nil); err != nil {
			t.Fatal(err)
		}
		workload.Annotations = map[string]string{"runtime.wasmcloud.dev/identity-lease-seq": "0"}
		if want == 3 {
			workload.Annotations = nil
		}
		workload.Status.IdentityLease.Sequence = 0
		// A normal resource update cannot rewrite the status subresource.
		if err := kube.Update(t.Context(), workload); err != nil {
			t.Fatal(err)
		}
		if err := kube.Get(t.Context(), client.ObjectKeyFromObject(workload), workload); err != nil {
			t.Fatal(err)
		}
		if workload.Status.IdentityLease.Sequence != want {
			t.Fatal("tenant update rewound the sequence")
		}
		workload.Status.IdentityLease.RenewAfter = metav1.Time{}
		if err := kube.Status().Update(t.Context(), workload); err != nil {
			t.Fatal(err)
		}
	}
}

func TestIdentityPlacementRejectsDifferentHostID(t *testing.T) {
	workload := identityLeaseWorkload()
	workload.Finalizers = []string{workloadFinalizerName}
	workload.InitializeConditionedStatus()
	host := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: testHeartbeatHostID, Namespace: testNamespace, Labels: map[string]string{
			hostAcceptsOwnerLabel: strconv.FormatBool(true), hostVerifiesIdentityLeasesLabel: strconv.FormatBool(true)}},
		HostID: testHeartbeatHostID, Status: runtimev1alpha1.HostStatus{WorkloadIdentity: true},
	}
	kube := newWorkloadClient(t, workload, host)
	bus := &mockBus{reply: &wasmbus.Message{Data: []byte(`{"workloadStatus":{"workloadId":"other","workloadState":"WORKLOAD_STATE_RUNNING"}}`)}}
	r := &WorkloadReconciler{Client: kube, APIReader: kube, Bus: bus, IdentityLeases: identitySigner(t), OperatorNamespace: testNamespace, AllowSharedHosts: true}
	key := client.ObjectKeyFromObject(workload)
	if _, err := r.newReconciler().Reconcile(t.Context(), reconcile.Request{NamespacedName: key}); err != nil {
		t.Fatal(err)
	}
	if err := kube.Get(t.Context(), key, workload); err != nil {
		t.Fatal(err)
	}
	if workload.Status.WorkloadID != "" || workload.Status.IdentityLease == nil || !workload.Status.IdentityLease.Pending {
		t.Fatal("accepted or acknowledged a different workload ID")
	}
	workload.Status.WorkloadID = "unexpected-workload-id"
	bus.requests = nil
	if err := r.renewIdentityLease(t.Context(), workload); err == nil || len(bus.requests) != 0 {
		t.Fatal("dispatched renewal for a different workload ID")
	}
}

func TestIdentitySignedPlacementRequiresVerifierAndOwnerCapabilities(t *testing.T) {
	spec := identityLeaseWorkload().Spec
	for _, verifier := range []bool{false, true} {
		for _, owner := range []bool{false, true} {
			host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Labels: map[string]string{
				hostAcceptsOwnerLabel: strconv.FormatBool(owner), hostVerifiesIdentityLeasesLabel: strconv.FormatBool(verifier)}}, Status: runtimev1alpha1.HostStatus{WorkloadIdentity: true}}
			if supportsIdentity(host, &spec, true) != (owner && verifier) {
				t.Fatal("signed placement ignored required capabilities")
			}
			if !supportsIdentity(host, &spec, false) {
				t.Fatal("unsigned placement requires a verifier")
			}
			plain := spec.DeepCopy()
			plain.IdentityRef = nil
			if !supportsIdentity(host, plain, true) {
				t.Fatal("identity-free placement requires a verifier")
			}
		}
	}
}

func TestIdentityFailedStartDoesNotRemintOnStatusEvents(t *testing.T) {
	workload := identityLeaseWorkload()
	workload.Finalizers = []string{workloadFinalizerName}
	workload.InitializeConditionedStatus()
	host := &runtimev1alpha1.Host{
		ObjectMeta: metav1.ObjectMeta{Name: testHeartbeatHostID, Namespace: testNamespace, Labels: map[string]string{
			hostAcceptsOwnerLabel: strconv.FormatBool(true), hostVerifiesIdentityLeasesLabel: strconv.FormatBool(true)}},
		HostID: testHeartbeatHostID, Status: runtimev1alpha1.HostStatus{WorkloadIdentity: true},
	}
	kube := newWorkloadClient(t, workload, host)
	bus := &mockBus{err: errors.New("start connection lost")}
	r := &WorkloadReconciler{Client: kube, APIReader: kube, Bus: bus, IdentityLeases: identitySigner(t),
		OperatorNamespace: testNamespace, AllowSharedHosts: true}
	key := client.ObjectKeyFromObject(workload)
	for attempt := 0; attempt < 3; attempt++ {
		// A reservation's status write wakes the same unplaced workload again.
		if _, err := r.newReconciler().Reconcile(t.Context(), reconcile.Request{NamespacedName: key}); err != nil {
			t.Fatal(err)
		}
	}
	if err := kube.Get(t.Context(), key, workload); err != nil {
		t.Fatal(err)
	}
	if len(bus.requests) != 1 || workload.Status.IdentityLease.Sequence != 1 || !workload.Status.IdentityLease.Pending {
		t.Fatalf("failed start bypassed retry delay: requests=%d lease=%+v", len(bus.requests), workload.Status.IdentityLease)
	}
	workload.Status.IdentityLease.RenewAfter = metav1.Time{}
	if err := kube.Status().Update(t.Context(), workload); err != nil {
		t.Fatal(err)
	}
	if _, err := r.newReconciler().Reconcile(t.Context(), reconcile.Request{NamespacedName: key}); err != nil {
		t.Fatal(err)
	}
	if err := kube.Get(t.Context(), key, workload); err != nil {
		t.Fatal(err)
	}
	if len(bus.requests) != 2 || workload.Status.IdentityLease.Sequence != 2 {
		t.Fatal("failed start did not retry after its deadline")
	}
}

func peerLimitingSigner(t *testing.T) *workloadidentity.Signer {
	t.Helper()
	signer, err := workloadidentity.NewSigner("operator-1", ed25519.NewKeyFromSeed(bytes.Repeat([]byte{7}, 32)),
		[]workloadidentity.Policy{{Namespace: metav1.NamespaceDefault, Identity: &runtimev2.WorkloadIdentity{
			IdentityRef: testIdentityRef, ApprovedDigests: []string{"sha256:" + strings.Repeat("a", 64)},
			PeerTrustDomains: &runtimev2.PeerTrustDomains{},
		}}})
	if err != nil {
		t.Fatal(err)
	}
	return signer
}

// A host that predates peer_trust_domains refuses a start that carries it, so
// a policy that sets it, even to an empty list, needs the host's label.
func TestPeerTrustDomainPolicyRequiresTheHostFeature(t *testing.T) {
	newHost := func(feature bool) *runtimev1alpha1.Host {
		host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Labels: map[string]string{
			hostAcceptsOwnerLabel: strconv.FormatBool(true), hostVerifiesIdentityLeasesLabel: strconv.FormatBool(true)}},
			Status: runtimev1alpha1.HostStatus{WorkloadIdentity: true}}
		if feature {
			advertiseFeature(host, runtimev1alpha1.HostFeatureIdentityPeerTrustDomains)
		}
		return host
	}
	for _, tc := range []struct {
		name    string
		signer  *workloadidentity.Signer
		feature bool
		starts  bool
	}{
		{"limiting policy, older host", peerLimitingSigner(t), false, false},
		{"limiting policy, current host", peerLimitingSigner(t), true, true},
		{"open policy, older host", identitySigner(t), false, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			workload := identityLeaseWorkload()
			workload.Spec.HostID = testHeartbeatHostID
			kube := newWorkloadClient(t, workload)
			if err := kube.Get(t.Context(), client.ObjectKeyFromObject(workload), workload); err != nil {
				t.Fatal(err)
			}
			r := &WorkloadReconciler{Client: kube, IdentityLeases: tc.signer}
			spec, err := r.startSpec(t.Context(), workload, newHost(tc.feature))
			if !tc.starts {
				if err == nil || !strings.Contains(err.Error(), runtimev1alpha1.HostFeatureIdentityPeerTrustDomains) {
					t.Fatalf("startSpec = %v, want a refusal naming the missing feature", err)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			if sent := spec.GetIdentity().GetPeerTrustDomains() != nil; sent != tc.feature {
				t.Fatalf("peer trust domains sent = %v, want %v", sent, tc.feature)
			}
		})
	}
}
