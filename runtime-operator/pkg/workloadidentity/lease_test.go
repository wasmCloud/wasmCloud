package workloadidentity

import (
	"bytes"
	"crypto/ed25519"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
)

const testNamespace = "tenant-a"
const testIdentity = "payments"
const testOwnerKind = "Workload"

func testSigner(t *testing.T) (*Signer, ed25519.PublicKey) {
	t.Helper()
	key := ed25519.NewKeyFromSeed(bytes.Repeat([]byte{7}, 32))
	policy := Policy{Namespace: testNamespace, Identity: &runtimev2.WorkloadIdentity{
		IdentityRef: testIdentity, ApprovedDigests: []string{"sha256:" + strings.Repeat("a", 64)},
		JwtAudiences: []string{"sts"}, IngressHosts: []string{"pay.test"},
	}}
	signer, err := NewSigner("operator-1", key, []Policy{policy})
	if err != nil {
		t.Fatal(err)
	}
	// Setup owns copies of both policy and key.
	policy.Identity.ApprovedDigests[0] = "modified"
	public := key.Public().(ed25519.PublicKey)
	clear(key)
	return signer, public
}

func TestSignedLeaseSizeLimit(t *testing.T) {
	signer, _ := testSigner(t)
	digests := make([]string, 700)
	for i := range digests {
		digests[i] = fmt.Sprintf("sha256:%064x", i)
	}
	_, err := NewSigner("operator", signer.key, []Policy{{Namespace: testNamespace,
		Identity: &runtimev2.WorkloadIdentity{IdentityRef: testIdentity, ApprovedDigests: digests}}})
	if err == nil || !strings.Contains(err.Error(), "65536-byte host limit") {
		t.Fatalf("oversized policy: %v", err)
	}
	longHost := strings.Repeat("h", maxSignedLeaseBytes)
	if _, err := signer.Mint(longHost, "w", testNamespace, testIdentity, nil, 1, time.Now()); err == nil {
		t.Fatal("oversized placement received a lease")
	}
}

func TestMintSignsAllPlacementClaims(t *testing.T) {
	signer, public := testSigner(t)
	now := time.Unix(1700000000, 1234)
	owner := &runtimev2.WorkloadOwner{Kind: testOwnerKind, Name: testIdentity, Uid: "w1"}
	identity, err := signer.Mint("host-1", "w1", testNamespace, testIdentity, owner, 42, now)
	if err != nil {
		t.Fatal(err)
	}
	parts := strings.Split(string(identity.SignedLease), ".")
	if len(parts) != 3 {
		t.Fatal("not a compact JWS")
	}
	signature, err := base64.RawURLEncoding.DecodeString(parts[2])
	if err != nil {
		t.Fatal(err)
	}
	if !ed25519.Verify(public, []byte(parts[0]+"."+parts[1]), signature) {
		t.Fatal("invalid signature")
	}
	payload, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		t.Fatal(err)
	}
	var got claims
	if err := json.Unmarshal(payload, &got); err != nil {
		t.Fatal(err)
	}
	if got.Owner == nil || got.Owner.Kind != owner.Kind || got.Owner.Name != owner.Name || got.Owner.Uid != owner.Uid {
		t.Fatal("lease does not bind the start owner")
	}
	if got.HostID != "host-1" || got.WorkloadID != "w1" ||
		got.Namespace != testNamespace || got.IdentityRef != testIdentity ||
		got.Sequence != 42 || got.IssuedAt != now.Unix() || got.ExpiresAt != now.Add(LeaseTTL).Unix() ||
		len(got.ApprovedDigests) != 1 || got.ApprovedDigests[0] != "sha256:"+strings.Repeat("a", 64) {
		t.Fatalf("wrong claims: %+v", got)
	}
	if !bytes.Equal(identity.SchedulingLease, identity.SignedLease) || identity.SchedulingLeaseExpiresAt != got.ExpiresAt {
		t.Fatal("legacy issuer token or expiry differs from signed lease")
	}
	if len(identity.JwtAudiences) != 1 || identity.IngressHosts[0] != "pay.test" {
		t.Fatal("lost identity policy")
	}
	if ed25519.Verify(public, []byte(parts[0]+"."+parts[1]+"x"), signature) {
		t.Fatal("tampered payload verified")
	}
	// Minted values cannot modify the signing policy either.
	identity.ApprovedDigests[0] = "changed"
	next, err := signer.Mint("host-1", "w1", testNamespace, testIdentity, nil, 43, now)
	if err != nil || next.ApprovedDigests[0] == "changed" {
		t.Fatal("mint leaked policy ownership")
	}
}

func TestMintRefusesMissingOrInvalidAuthority(t *testing.T) {
	signer, _ := testSigner(t)
	for _, input := range []struct {
		host, workload, namespace, identity string
		seq                                 uint64
	}{
		{"", "w1", testNamespace, testIdentity, 1}, {"h1", "", testNamespace, testIdentity, 1},
		{"h1", "w1", "other", testIdentity, 1}, {"h1", "w1", testNamespace, "other", 1},
		{"h1", "w1", testNamespace, testIdentity, 0},
	} {
		_, err := signer.Mint(input.host, input.workload, input.namespace, input.identity, nil, input.seq, time.Now())
		if err == nil {
			t.Fatalf("accepted invalid placement: %+v", input)
		}
	}
}

func TestLoadLocalSigningConfiguration(t *testing.T) {
	dir := t.TempDir()
	key := ed25519.NewKeyFromSeed(bytes.Repeat([]byte{7}, 32))
	der, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatal(err)
	}
	keyFile := filepath.Join(dir, "key.pem")
	if err := os.WriteFile(keyFile, pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der}), 0600); err != nil {
		t.Fatal(err)
	}
	config := `{
        "key_id":"operator-1", "private_key_file":"key.pem",
        "identities":[{"namespace":"tenant-a", "identity":{
            "identity_ref":"payments", "approved_digests":["sha256:` + strings.Repeat("a", 64) + `"]
        }}]
    }`
	configFile := filepath.Join(dir, "config.json")
	if err := os.WriteFile(configFile, []byte(config), 0600); err != nil {
		t.Fatal(err)
	}
	signer, err := Load(configFile)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := signer.Mint("h1", "w1", testNamespace, testIdentity, nil, 1, time.Now()); err != nil {
		t.Fatal(err)
	}
	for _, invalid := range []string{
		config + ` {}`,
		`{"key_id":"operator-1","private_key_file":"key.pem","unknown":true}`,
		strings.Replace(config, "sha256:", "sha512:", 1),
		strings.Replace(config, `"identity_ref"`, `"allow_any_digest":true, "identity_ref"`, 1),
	} {
		if err := os.WriteFile(configFile, []byte(invalid), 0600); err != nil {
			t.Fatal(err)
		}
		if _, err := Load(configFile); err == nil {
			t.Fatal("accepted invalid signing configuration")
		}
	}
}

func TestMintMatchesHostInteroperabilityVector(t *testing.T) {
	encoded, err := os.ReadFile("testdata/lease.json")
	if err != nil {
		t.Fatal(err)
	}
	var vector struct {
		PublicKey   string `json:"public_key"`
		SignedLease string `json:"signed_lease"`
	}
	if err := json.Unmarshal(encoded, &vector); err != nil {
		t.Fatal(err)
	}
	signer, public := testSigner(t)
	owner := &runtimev2.WorkloadOwner{Kind: testOwnerKind, Name: testIdentity, Uid: "w1"}
	identity, err := signer.Mint("host-1", "w1", testNamespace, testIdentity, owner, 42, time.Unix(1700000000, 0))
	if err != nil {
		t.Fatal(err)
	}
	if string(identity.SignedLease) != vector.SignedLease ||
		base64.RawURLEncoding.EncodeToString(public) != vector.PublicKey {
		t.Fatal("operator no longer matches the host's signed lease vector")
	}
}

func TestMintRefusesIncompleteOwners(t *testing.T) {
	signer, _ := testSigner(t)
	for _, owner := range []*runtimev2.WorkloadOwner{
		{}, {Kind: testOwnerKind, Name: testIdentity}, {Kind: testOwnerKind, Uid: "w1"}, {Name: testIdentity, Uid: "w1"},
	} {
		_, err := signer.Mint("host-1", "w1", testNamespace, testIdentity, owner, 1, time.Unix(1700000000, 0))
		if err == nil {
			t.Fatal("signed an incomplete owner")
		}
	}
}
