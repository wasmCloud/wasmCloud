package runtime

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"errors"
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
	host := &runtimev1alpha1.Host{ObjectMeta: metav1.ObjectMeta{Labels: map[string]string{hostAcceptsOwnerLabel: strconv.FormatBool(true)}}, Status: runtimev1alpha1.HostStatus{WorkloadIdentity: true}}
	kube := newWorkloadClient(t, workload)
	if err := kube.Get(ctx, client.ObjectKeyFromObject(workload), workload); err != nil {
		t.Fatal(err)
	}
	r := &WorkloadReconciler{Client: kube, IdentityLeases: identitySigner(t)}
	spec, err := r.startSpec(ctx, workload, host)
	if err != nil {
		t.Fatal(err)
	}
	if len(spec.GetIdentity().GetSignedLease()) == 0 || workload.Annotations[identityLeaseSequence] != "1" {
		t.Fatal("start did not get a signed lease and durable sequence")
	}
	persisted := &runtimev1alpha1.Workload{}
	if err := kube.Get(ctx, client.ObjectKeyFromObject(workload), persisted); err != nil {
		t.Fatal(err)
	}
	if persisted.Annotations[identityLeaseSequence] != "1" {
		t.Fatal("sequence was not persisted before start")
	}

	// Simulate a new leader, a successful start, and a renewal coming due.
	persisted.Status.WorkloadID = "w1"
	if err := kube.Status().Update(ctx, persisted); err != nil {
		t.Fatal(err)
	}
	persisted.Annotations[identityLeaseRenewAfter] = "0"
	if err := kube.Update(ctx, persisted); err != nil {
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
	for _, sequence := range []string{"invalid", strconv.FormatUint(^uint64(0), 10)} {
		workload := identityLeaseWorkload()
		workload.Annotations = map[string]string{identityLeaseSequence: sequence}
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
		ObjectMeta: metav1.ObjectMeta{Name: testHeartbeatHostID, Namespace: testNamespace, Labels: map[string]string{hostAcceptsOwnerLabel: strconv.FormatBool(true)}},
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
	if persisted.Status.WorkloadID != "w1" || persisted.Annotations[identityLeaseSequence] != "1" || persisted.Annotations[identityLeasePending] != "" {
		t.Fatalf("signed start could not commit placement status: id=%q seq=%q", persisted.Status.WorkloadID,
			persisted.Annotations[identityLeaseSequence])
	}
}

func TestIdentitySigningDoesNotLengthenHealthyPolling(t *testing.T) {
	for _, test := range []struct {
		name     string
		interval time.Duration
		want     time.Duration
	}{
		{name: "controller interval", want: workloadReconcileInterval},
		{name: "short", interval: 10 * time.Second, want: 10 * time.Second},
		{name: "long", interval: 10 * time.Minute, want: workloadidentity.RenewInterval},
	} {
		t.Run(test.name, func(t *testing.T) {
			workload := identityLeaseWorkload()
			workload.Finalizers = []string{workloadFinalizerName}
			workload.InitializeConditionedStatus()
			workload.Status.WorkloadID = "w1"
			workload.Annotations = map[string]string{
				identityLeaseSequence:   "1",
				identityLeaseRenewAfter: strconv.FormatInt(time.Now().Add(time.Hour).Unix(), 10),
			}
			host := &runtimev1alpha1.Host{
				ObjectMeta: metav1.ObjectMeta{Name: testHeartbeatHostID, Namespace: testNamespace, Labels: map[string]string{hostAcceptsOwnerLabel: strconv.FormatBool(true)}},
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
		workload.Annotations[identityLeaseRenewAfter] = "0"
		if err := kube.Update(t.Context(), workload); err != nil {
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
		if workload.Annotations[identityLeasePending] != "" || workload.Annotations[identityLeaseSequence] != "2" {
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
