package v1alpha1

import (
	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
)

const (
	HostConditionReporting condition.ConditionType = "Reporting"
)

// HostStatus defines the observed state of Host.
type HostStatus struct {
	condition.ConditionedStatus `json:",inline"`

	Version           string `json:"version,omitempty"`
	OSName            string `json:"osName,omitempty"`
	OSArch            string `json:"osArch,omitempty"`
	OSKernel          string `json:"osKernel,omitempty"`
	SystemCPUUsage    string `json:"systemCPUUsage,omitempty"`
	SystemMemoryTotal int64  `json:"systemMemoryTotal,omitempty"`
	SystemMemoryFree  int64  `json:"systemMemoryFree,omitempty"`
	ComponentCount    int    `json:"componentCount,omitempty"`
	WorkloadCount     int    `json:"workloadCount,omitempty"`
	// WorkloadIdentity is whether the host reports that it enforces a
	// workload's identityRef. A workload that names one is placed only on
	// such a host.
	WorkloadIdentity bool `json:"workloadIdentity,omitempty"`

	LastSeen metav1.Time `json:"lastSeen,omitempty"`
}

// +kubebuilder:object:root=true
// +kubebuilder:subresource:status
// +kubebuilder:resource:scope=Namespaced
// +kubebuilder:printcolumn:name="HOSTID",type=string,JSONPath=`.hostId`
// +kubebuilder:printcolumn:name="HOSTGROUP",type=string,JSONPath=`.metadata.labels.hostgroup`
// +kubebuilder:printcolumn:name="ENVIRONMENT",type=string,JSONPath=`.environment`
// +kubebuilder:printcolumn:name="READY",type=string,JSONPath=`.status.conditions[?(@.type=="Ready")].status`
// +kubebuilder:printcolumn:name="AGE",type="date",JSONPath=".metadata.creationTimestamp"

// Host represents a running wasmCloud host that workloads can be scheduled onto.
type Host struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`

	// +kubebuilder:validation:Required
	HostID string `json:"hostId"`
	// +kubebuilder:validation:Optional
	Hostname string `json:"hostname"`
	// +kubebuilder:validation:Optional
	HTTPPort uint32 `json:"httpPort"`
	// Environment records where the host is running. For Kubernetes host
	// pods this is the pod's namespace; for out-of-cluster hosts it can be
	// any operator-defined identifier (e.g. a region or data center).
	// +kubebuilder:validation:Optional
	Environment string `json:"environment,omitempty"`
	// ReservedPorts are the real TCP ports the host holds for something other
	// than a Workload: host component plugins and its own listeners. A
	// Workload publishing one of them is not placed on this host.
	// +kubebuilder:validation:Optional
	// +listType=set
	ReservedPorts []uint32 `json:"reservedPorts,omitempty"`

	Status HostStatus `json:"status,omitempty"`
}

// HostFeaturePluginSecretRefs is the feature of a host that resolves a
// Workload's PluginSecretFrom at bind. An older host rejects the start request
// for an unknown field.
const HostFeaturePluginSecretRefs = "plugin-secret-refs"

// HostFeatureIdentityPeerTrustDomains is the feature of a host that limits an
// identity's ingress callers to listed peer trust domains. An older host
// rejects the start request for an unknown field.
const HostFeatureIdentityPeerTrustDomains = "identity-peer-trust-domains"

// HostFeatureServicePorts is the feature of a host that acts on a Workload's
// service.ports, binding the ports it publishes. An older host rejects the
// start request for an unknown field.
const HostFeatureServicePorts = "service-ports"

// HostFeatureLabelPrefix prefixes the heartbeat label, copied onto the
// Host, that marks each start-request feature the host acts on.
const HostFeatureLabelPrefix = "runtime.wasmcloud.dev/feature."

// HasFeature reports whether the host's labels mark feature on.
func (a *Host) HasFeature(feature string) bool {
	return a.Labels[HostFeatureLabelPrefix+feature] == "true"
}

// fulfill the ConditionedStatus interface
func (a *Host) ConditionedStatus() *condition.ConditionedStatus {
	return &a.Status.ConditionedStatus
}

func (a *Host) InitializeConditionedStatus() {
}

// +kubebuilder:object:root=true

// HostList contains a list of Host.
type HostList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []Host `json:"items"`
}

func init() {
	SchemeBuilder.Register(&Host{}, &HostList{})
}
