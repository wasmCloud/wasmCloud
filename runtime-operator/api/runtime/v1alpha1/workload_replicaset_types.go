package v1alpha1

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"hash/fnv"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/apimachinery/pkg/util/rand"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
)

const (
	WorkloadReplicaSetConditionScaleUp   condition.ConditionType = "ScaleUp"
	WorkloadReplicaSetConditionScaleDown condition.ConditionType = "ScaleDown"
)

type WorkloadReplicaTemplate struct {
	// +kubebuilder:validation:Optional
	Annotations map[string]string `json:"annotations,omitempty"`
	// +kubebuilder:validation:Optional
	Labels map[string]string `json:"labels,omitempty"`
	// +kubebuilder:validation:Required
	Spec WorkloadSpec `json:"spec,omitempty"`
}

func (w *WorkloadReplicaTemplate) Hash() string {
	h := fnv.New32a()
	rawSpec, _ := json.Marshal(w.Spec)
	_, _ = h.Write(rawSpec)
	return rand.SafeEncodeString(fmt.Sprint(h.Sum32()))
}

// Digest is a SHA-256 of the whole template. Hash is a short FNV for names
// and change detection, too weak to tell a tampered template from its own.
func (w *WorkloadReplicaTemplate) Digest() string {
	raw, _ := json.Marshal(w)
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:])
}

// WorkloadReplicaSetSpec defines the desired state of WorkloadReplicaSet.
type WorkloadReplicaSetSpec struct {
	// +kubebuilder:validation:Optional
	// +kubebuilder:default=1
	Replicas *int32 `json:"replicas,omitempty"`
	// +kubebuilder:validation:Required
	Template WorkloadReplicaTemplate `json:"template,omitempty"`
}

type ReplicaSetStatus struct {
	// +kubebuilder:validation:Optional
	Expected int32 `json:"expected,omitempty"`
	// +kubebuilder:validation:Optional
	Current int32 `json:"current,omitempty"`
	// +kubebuilder:validation:Optional
	Ready int32 `json:"ready,omitempty"`
	// +kubebuilder:validation:Optional
	Unavailable int32 `json:"unavailable,omitempty"`
}

// WorkloadReplicaSetStatus defines the observed state of WorkloadReplicaSet.
type WorkloadReplicaSetStatus struct {
	// ReplacesReplicaSetUID is recorded by the deployment controller on the
	// object returned by Create. The status subresource is cleared on create,
	// so a same-name replacement cannot inherit this receipt.
	// +kubebuilder:validation:Optional
	ReplacesReplicaSetUID types.UID `json:"replacesReplicaSetUID,omitempty"`

	condition.ConditionedStatus `json:",inline"`
	// +kubebuilder:validation:Optional
	Replicas *ReplicaSetStatus `json:"replicas,omitempty"`

	// CurrentReplicas is the number of Workloads of the current template.
	// Exposed as the /scale subresource statusReplicasPath; mirrors
	// .status.replicas.current as a flat int.
	// +kubebuilder:validation:Optional
	CurrentReplicas int32 `json:"currentReplicas,omitempty"`

	// Selector is the serialized label selector exposed by the /scale
	// subresource (scale.status.selector).
	// +kubebuilder:validation:Optional
	Selector string `json:"selector,omitempty"`
}

// +kubebuilder:object:root=true
// +kubebuilder:subresource:status
// +kubebuilder:subresource:scale:specpath=.spec.replicas,statuspath=.status.currentReplicas,selectorpath=.status.selector
// +kubebuilder:printcolumn:name="REPLICAS",type=integer,JSONPath=`.spec.replicas`
// +kubebuilder:printcolumn:name="READY",type=string,JSONPath=`.status.conditions[?(@.type=="Ready")].status`

// WorkloadReplicaSet maintains a specified number of running Workload replicas; it is normally created and managed by a WorkloadDeployment.
type WorkloadReplicaSet struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`

	Spec   WorkloadReplicaSetSpec   `json:"spec,omitempty"`
	Status WorkloadReplicaSetStatus `json:"status,omitempty"`
}

// fulfill the ConditionedStatus interface
func (a *WorkloadReplicaSet) ConditionedStatus() *condition.ConditionedStatus {
	return &a.Status.ConditionedStatus
}

func (a *WorkloadReplicaSet) InitializeConditionedStatus() {
}

// +kubebuilder:object:root=true

// WorkloadReplicaSetList contains a list of WorkloadReplicaSet.
type WorkloadReplicaSetList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []WorkloadReplicaSet `json:"items"`
}

func init() {
	SchemeBuilder.Register(&WorkloadReplicaSet{}, &WorkloadReplicaSetList{})
}
