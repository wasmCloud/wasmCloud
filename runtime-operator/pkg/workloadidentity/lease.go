// Package workloadidentity signs scheduling leases for hosts with workload credentials.
package workloadidentity

import (
	"crypto/ed25519"
	"crypto/x509"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"time"

	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"google.golang.org/protobuf/proto"
)

// LeaseTTL leaves time for several reconciliation retries before expiry.
const LeaseTTL = 10 * time.Minute

// RenewInterval bounds healthy workload polling when lease signing is enabled.
const RenewInterval = 2 * time.Minute

// maxSignedLeaseBytes is the compact JWS limit enforced by the runtime verifier.
const maxSignedLeaseBytes = 64 * 1024

// Policy is an operator-controlled identity grant, resolved within its namespace.
// Approved digests identify uncompressed Wasm bytes, never OCI manifests.
type Policy struct {
	Namespace string                      `json:"namespace"`
	Identity  *runtimev2.WorkloadIdentity `json:"identity"`
}

// Signer holds a local Ed25519 key and fixed identity policy. Sequence numbers
// must be durably reserved by the caller before a minted lease is published.
type Signer struct {
	encodedHeader string
	key           ed25519.PrivateKey
	policies      map[string]*runtimev2.WorkloadIdentity
}

// NewSigner copies key and policy so callers cannot change grants after setup.
func NewSigner(keyID string, key ed25519.PrivateKey, policies []Policy) (*Signer, error) {
	if keyID == "" || len(key) != ed25519.PrivateKeySize {
		return nil, errors.New("lease signing requires a key ID and an Ed25519 private key")
	}
	header, err := json.Marshal(struct {
		Algorithm string `json:"alg"`
		Type      string `json:"typ"`
		KeyID     string `json:"kid"`
	}{"EdDSA", "wasmcloud-lease+jwt", keyID})
	if err != nil {
		return nil, err
	}
	signer := &Signer{
		encodedHeader: base64.RawURLEncoding.EncodeToString(header), key: append(ed25519.PrivateKey(nil), key...),
		policies: make(map[string]*runtimev2.WorkloadIdentity),
	}
	for _, policy := range policies {
		if policy.Namespace == "" || policy.Identity.GetIdentityRef() == "" ||
			len(policy.Identity.GetApprovedDigests()) == 0 {
			return nil, errors.New("identity policies require namespace, identity_ref and approved_digests")
		}
		// The signed claims have no such grant, so hosts would refuse every start.
		if policy.Identity.AllowAnyDigest {
			return nil, errors.New("identity policies cannot set allow_any_digest")
		}
		for _, digest := range policy.Identity.ApprovedDigests {
			if len(digest) != 71 || digest[:7] != "sha256:" {
				return nil, errors.New("approved digests must be sha256:<64 lowercase hex>")
			}
			if _, err := hex.DecodeString(digest[7:]); err != nil {
				return nil, errors.New("approved digest has invalid hex")
			}
			for _, char := range digest[7:] {
				if char >= 'A' && char <= 'F' {
					return nil, errors.New("approved digest must be lowercase")
				}
			}
		}
		key := policy.Namespace + "/" + policy.Identity.IdentityRef
		if _, exists := signer.policies[key]; exists {
			return nil, fmt.Errorf("duplicate identity policy %s", key)
		}
		// Reject policies that cannot fit even before placement IDs are filled in.
		if _, err := signer.signingInput(claims{Namespace: policy.Namespace,
			IdentityRef: policy.Identity.IdentityRef, ApprovedDigests: policy.Identity.ApprovedDigests}); err != nil {
			return nil, fmt.Errorf("identity policy %s: %w", key, err)
		}
		signer.policies[key] = proto.Clone(policy.Identity).(*runtimev2.WorkloadIdentity)
	}
	return signer, nil
}

// Load reads a JSON signing configuration and a PEM PKCS#8 Ed25519 key. A
// relative private_key_file is resolved against the configuration directory.
func Load(path string) (*Signer, error) {
	configFile, err := os.Open(path)
	if err != nil {
		return nil, fmt.Errorf("open identity signing configuration: %w", err)
	}
	defer func() { _ = configFile.Close() }()
	var config struct {
		KeyID          string   `json:"key_id"`
		PrivateKeyFile string   `json:"private_key_file"`
		Identities     []Policy `json:"identities"`
	}
	decoder := json.NewDecoder(configFile)
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&config); err != nil {
		return nil, errors.New("invalid identity signing configuration")
	}
	if decoder.Decode(new(any)) != io.EOF || config.PrivateKeyFile == "" {
		return nil, errors.New("identity signing configuration needs one object and private_key_file")
	}
	keyPath := config.PrivateKeyFile
	if !filepath.IsAbs(keyPath) {
		keyPath = filepath.Join(filepath.Dir(path), keyPath)
	}
	encoded, err := os.ReadFile(keyPath)
	if err != nil {
		return nil, fmt.Errorf("read identity signing key: %w", err)
	}
	defer clear(encoded)
	block, rest := pem.Decode(encoded)
	if block == nil || block.Type != "PRIVATE KEY" || len(rest) != 0 {
		return nil, errors.New("identity signing key must be one PKCS#8 PEM private key")
	}
	defer clear(block.Bytes)
	parsed, err := x509.ParsePKCS8PrivateKey(block.Bytes)
	if err != nil {
		return nil, errors.New("invalid identity signing key")
	}
	key, ok := parsed.(ed25519.PrivateKey)
	if !ok {
		return nil, errors.New("identity signing key must be Ed25519")
	}
	defer clear(key)
	return NewSigner(config.KeyID, key, config.Identities)
}

// LimitsPeerTrustDomains is whether the policy for identityRef sets the peer
// trust domains its workloads accept. A nil Signer has no policies.
func (s *Signer) LimitsPeerTrustDomains(namespace, identityRef string) bool {
	if s == nil {
		return false
	}
	return s.policies[namespace+"/"+identityRef].GetPeerTrustDomains() != nil
}

type claims struct {
	Owner           *runtimev2.WorkloadOwner `json:"owner,omitempty"`
	HostID          string                   `json:"host_id"`
	WorkloadID      string                   `json:"workload_id"`
	Namespace       string                   `json:"namespace"`
	IdentityRef     string                   `json:"identity_ref"`
	ApprovedDigests []string                 `json:"approved_digests"`
	IssuedAt        int64                    `json:"iat"`
	ExpiresAt       int64                    `json:"exp"`
	Sequence        uint64                   `json:"seq"`
}

// Mint signs a compact JWS for exactly this placement. The JWS itself is the
// issuer token, preventing an unsigned opaque token from poisoning issuance.
func (s *Signer) Mint(
	hostID, workloadID, namespace, identityRef string, owner *runtimev2.WorkloadOwner, sequence uint64, now time.Time,
) (*runtimev2.WorkloadIdentity, error) {
	if hostID == "" || workloadID == "" || sequence == 0 || now.Unix() < 0 {
		return nil, errors.New("lease needs host, workload, positive sequence and Unix time")
	}
	if owner != nil && (owner.Kind == "" || owner.Name == "" || owner.Uid == "") {
		return nil, errors.New("lease owner requires kind, name and uid")
	}
	policy := s.policies[namespace+"/"+identityRef]
	if policy == nil {
		return nil, fmt.Errorf("no identity policy for %s/%s", namespace, identityRef)
	}
	expires := now.Truncate(time.Second).Add(LeaseTTL).Unix()
	encoded, err := s.signingInput(claims{owner, hostID, workloadID, namespace, identityRef,
		policy.ApprovedDigests, now.Unix(), expires, sequence})
	if err != nil {
		return nil, err
	}
	token := []byte(encoded + "." + base64.RawURLEncoding.EncodeToString(ed25519.Sign(s.key, []byte(encoded))))
	identity := proto.Clone(policy).(*runtimev2.WorkloadIdentity)
	identity.SignedLease = token
	identity.SchedulingLease = append([]byte(nil), token...)
	identity.SchedulingLeaseExpiresAt = expires
	return identity, nil
}

func (s *Signer) signingInput(c claims) (string, error) {
	payload, err := json.Marshal(c)
	if err != nil {
		return "", err
	}
	enc := base64.RawURLEncoding
	size := len(s.encodedHeader) + 2 + enc.EncodedLen(len(payload)) + enc.EncodedLen(ed25519.SignatureSize)
	if size > maxSignedLeaseBytes {
		return "", fmt.Errorf("signed lease needs %d bytes, exceeding the %d-byte host limit", size, maxSignedLeaseBytes)
	}
	return s.encodedHeader + "." + enc.EncodeToString(payload), nil
}
