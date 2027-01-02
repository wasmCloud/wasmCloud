package v1alpha1

import (
	"fmt"

	"github.com/Masterminds/semver/v3"
	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
)

const (
	WorkloadConditionHostSelection condition.ConditionType = "HostSelection"
	WorkloadConditionPlacement     condition.ConditionType = "Placement"
	WorkloadConditionConfig        condition.ConditionType = "Config"
	WorkloadConditionSync          condition.ConditionType = "Sync"
)

// EphemeralVolume represents a temporary directory that shares a workload's lifetime.
type EphemeralVolume struct{}

// HostPathVolume represents a pre-existing file or directory on the host machine.
type HostPathVolume struct {
	// Path of the file or directory on the host.
	// +kubebuilder:validation:Required
	Path string `json:"path"`
}

// Volume represents a named volume that can be mounted by components.
// At most one volume type may be set; a volume with none is ephemeral.
// +kubebuilder:validation:XValidation:rule="!(has(self.ephemeral) && has(self.hostPath))",message="ephemeral and hostPath are mutually exclusive"
type Volume struct {
	// Name of the volume. Must be a DNS_LABEL and unique within the Workload.
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:MaxLength=63
	// +kubebuilder:validation:Pattern=`^[a-z0-9]([-a-z0-9]*[a-z0-9])?$`
	Name string `json:"name"`
	// EphemeralVolume represents a temporary directory that shares a workload's lifetime.
	// It is the default when no volume type is set.
	// +kubebuilder:validation:Optional
	EphemeralVolume *EphemeralVolume `json:"ephemeral,omitempty"`
	// HostPathVolume represents a pre-existing file or directory on the host machine.
	// +kubebuilder:validation:Optional
	HostPathVolume *HostPathVolume `json:"hostPath,omitempty"`
}

// VolumeMount describes a mounting of a Volume within a component.
type VolumeMount struct {
	// Name must match the Name of a Volume defined in the WorkloadSpec.Volumes field.
	// +kubebuilder:validation:Required
	Name string `json:"name"`
	// MountPath is the path within the component where the volume should be mounted.
	// It must be absolute, and no segment may be `.` or `..`; the host refuses
	// any other path when the workload starts.
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:Pattern=`^/(([^/]*[^/.][^/]*|[.][.][.]+)?/?)*$`
	MountPath string `json:"mountPath"`
	// ReadOnly indicates whether the volume should be mounted as read-only.
	// +kubebuilder:validation:Optional
	ReadOnly bool `json:"readOnly,omitempty"`
}

type ConfigLayer struct {
	// +kubebuilder:validation:Optional
	// ConfigFrom is a list of references to ConfigMaps that will be provided to the workload.
	// The keys and values of all referenced ConfigMaps will be merged. In case of key conflicts,
	// the last ConfigMap in the list wins.
	// +kubebuilder:validation:Optional
	ConfigFrom []corev1.LocalObjectReference `json:"configFrom,omitempty"`
	// The keys and values of all referenced Secrets will be merged. In case of key conflicts,
	// the last Secret in the list wins.
	// The values of the Secrets will be base64-decoded, utf-8 decoded before being provided to the workload.
	// +kubebuilder:validation:Optional
	SecretFrom []corev1.LocalObjectReference `json:"secretFrom,omitempty"`
	// +kubebuilder:validation:Optional
	Config map[string]string `json:"config,omitempty"`
}

// LocalResources describes resources that will be made available to a workload component.
type LocalResources struct {
	// VolumeMounts is a list of volume mounts that will be mounted into the workload component.
	// The volumes must be defined in the WorkloadSpec.Volumes field.
	// +kubebuilder:validation:Optional
	VolumeMounts []VolumeMount `json:"volumeMounts,omitempty"`
	// +kubebuilder:validation:Optional
	Environment *ConfigLayer `json:"environment,omitempty"`
	// +kubebuilder:validation:Optional
	Config map[string]string `json:"config,omitempty"`
	// AllowedHosts is the outbound egress allowlist for this component.
	//
	// Each entry must match one of:
	//   - "*"                       (allow all)
	//   - "host[:port]"             e.g. "example.com" or "example.com:8443"
	//   - "scheme://host[:port][/]" e.g. "https://api.example.com" or "https://api.example.com/"
	//   - "*.suffix[:port]"         e.g. "*.example.com" or "*.example.com:8443"
	//   - "scheme://*.suffix[:port][/]" e.g. "https://*.example.com"
	//
	// This is a hosts policy, not a URL policy: entries must not include a
	// path (beyond bare `/`), query string, or fragment. The wildcard must
	// be `*.<rest>` (leading dot required); a bare `*foo` is rejected.
	//
	// A raw socket carries no name, so an entry naming a host permits a
	// wasi:sockets connection only to an address the component resolved
	// that name into, on the entry's port, for a short time after the
	// lookup. The entry also permits the lookup itself. An entry with a
	// scheme and no port permits that scheme's default port.
	//
	// Empty or absent allowedHosts denies all outgoing requests
	// (fail-closed). To opt into unrestricted egress, set `allowedHosts:
	// ["*"]` explicitly. Final validation runs in the runtime. This regex
	// is an admission-time guard, not the source of truth.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:items:Pattern=`^\*$|^([A-Za-z][A-Za-z0-9+.-]*://)(\*\.)?[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?)*(:[0-9]{1,5})?/?$|^(\*\.)?[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?)*(:[0-9]{1,5})?$`
	AllowedHosts []string `json:"allowedHosts,omitempty"`
	// AllowedIPNameLookups is the set of names this component may resolve
	// through wasi:sockets/ip-name-lookup (resolve-addresses).
	//
	// Each entry must match one of:
	//   - "*"                (resolve any name)
	//   - "*.suffix"         e.g. "*.wasmcloud.io"
	//   - "host"             e.g. "api.wasmcloud.io"
	//   - a literal IP address, e.g. "10.0.0.1" or "::1"
	//
	// A name is not a URL: entries must not carry a scheme, port, path,
	// query string, or fragment. The wildcard must be "*.<rest>" with a
	// leading dot; a bare "*foo" is rejected.
	//
	// A host named in allowedHosts may be resolved without being listed
	// here: this list is for names beyond those. With neither naming it, a
	// lookup is denied and reported to the component as
	// permanent-resolver-failure. To resolve any name, set
	// allowedIpNameLookups: ["*"] explicitly; `*` in allowedHosts permits
	// connections but opens no lookup. Final validation runs in the runtime.
	// This regex is an admission-time guard, not the source of truth.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:items:Pattern=`^\*$|^(\*\.)?[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?)*$|^[0-9A-Fa-f:.]+$`
	AllowedIPNameLookups []string `json:"allowedIpNameLookups,omitempty"`
	// AllowedHostLoopbackPorts lists ports on the machine's own loopback this
	// component may reach through the reserved name
	// `host.wasmcloud.internal`.
	//
	// Each entry is a port with an optional protocol:
	//   - "5432"      TCP port 5432 (the default)
	//   - "5432/tcp"  TCP port 5432
	//   - "53/udp"    UDP port 53
	//
	// Deliberately narrow: no ranges, no wildcards, no names. Reaching the
	// host's own loopback is the most privileged grant here, and the set of
	// local ports a component legitimately needs is small and knowable.
	//
	// An empty or absent list denies every host-loopback connection. A
	// non-empty list is still inert unless the host itself runs with
	// --allow-host-loopback, so neither the workload author nor the operator
	// can open this door alone. Note that "127.0.0.1" keeps meaning the
	// workload's own virtual loopback; only the reserved name reaches the
	// machine. Final validation runs in the runtime. This regex is an
	// admission-time guard, not the source of truth.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:items:Pattern=`^[0-9]{1,5}(/(tcp|udp|TCP|UDP))?$`
	AllowedHostLoopbackPorts []string `json:"allowedHostLoopbackPorts,omitempty"`
}

// WorkloadComponent represents a component of a workload.
// Components are stateless, invocation-driven units of computation.
// Components are isolated from each other and can be scaled independently.
// Each Component has a Root WIT World, representing the Components imports/exports. The combined
// list of all Components' Root WIT Worlds within a workload must be compatible with the Host's WIT World.
// All components within a workload are guaranteed to be placed on the same Wasm Host.
type WorkloadComponent struct {
	// +kubebuilder:validation:Required
	Name string `json:"name"`
	// +kubebuilder:validation:Required
	Image string `json:"image"`
	// +kubebuilder:validation:Optional
	ImagePullSecret *corev1.LocalObjectReference `json:"imagePullSecret,omitempty"`
	// +kubebuilder:validation:Optional
	ImagePullPolicy corev1.PullPolicy `json:"imagePullPolicy,omitempty"`
	// PoolSize is how many instances of this component are kept warm between
	// calls. Unset means none are: every call gets a fresh instance, and the
	// component's state stays ephemeral.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:Minimum=0
	PoolSize int32 `json:"poolSize,omitempty"`
	// MaxInvocations retires a warm instance once it has served this many
	// calls, and a fresh one takes its place. Unset means an instance serves
	// calls indefinitely. Only meaningful alongside PoolSize.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:Minimum=0
	MaxInvocations int32 `json:"maxInvocations,omitempty"`
	// MaxConcurrency is how many calls one warm instance may serve at the same
	// time. Unset means one, which is what a component gets without asking.
	// Raising it lets an instance overlap calls while it awaits I/O, and is
	// only safe for a guest that yields rather than blocks. Only meaningful
	// alongside PoolSize.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:Minimum=0
	MaxConcurrency int32 `json:"maxConcurrency,omitempty"`
	// ReclaimWindowSeconds is how long the pool watches its own peak
	// concurrency before retiring the warm instances that peak did not need.
	// A pool grows to PoolSize under load and, unset, stays there, so a
	// spike's high-water mark outlives the spike. Set this and the pool
	// sweeps every window, keeps the instances its measured peak actually
	// needed and drains the rest. Unset means warm instances are never
	// reclaimed for idleness. Only meaningful alongside PoolSize.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:Minimum=0
	ReclaimWindowSeconds int32 `json:"reclaimWindowSeconds,omitempty"`
	// ReclaimMinInstances is how many warm instances an idle sweep never
	// retires below. Unset lets a fully idle pool empty out, so the next call
	// after a quiet spell starts cold. A value at or above PoolSize disables
	// reclaim entirely, since a sweep could never find a surplus to retire.
	// This is a floor on reclaim, not a target to grow to: instances are
	// still only built when a call needs one. Only meaningful alongside
	// ReclaimWindowSeconds.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:Minimum=0
	ReclaimMinInstances int32 `json:"reclaimMinInstances,omitempty"`
	// +kubebuilder:validation:Optional
	LocalResources *LocalResources `json:"localResources,omitempty"`
}

// ServicePort is a port a workload's service listens on inside the workload's
// virtual network, and whether the host exposes it on a real address.
// +kubebuilder:validation:XValidation:rule="!(has(self.publish) && has(self.protocol) && self.protocol == 'UDP')",message="a UDP port cannot be published"
type ServicePort struct {
	// Name identifies this port within the workload. It appears in logs and in
	// the error when two declarations claim the same real port.
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:Pattern=`^[a-z0-9][a-z0-9-]*$`
	// +kubebuilder:validation:MaxLength=63
	Name string `json:"name"`
	// Port is what the service binds on 127.0.0.1 inside its virtual network.
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:Minimum=1
	// +kubebuilder:validation:Maximum=65535
	Port int32 `json:"port"`
	// Protocol is TCP (the default) or UDP. A UDP port may be declared, so the
	// workload's own components reach it, but it cannot be published.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:Enum=TCP;UDP
	Protocol string `json:"protocol,omitempty"`
	// Publish is the real port the host binds, splicing accepted connections
	// into the service's listener. The service keeps binding 127.0.0.1:Port.
	// Absent declares the port without exposing it. Needs a TCP port and a
	// host with publishing enabled (the chart's networking.publishPorts).
	//
	// A published service is reachable by every co-tenant on the machine
	// unless the host enforces socket egress.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:Minimum=1
	// +kubebuilder:validation:Maximum=65535
	Publish int32 `json:"publish,omitempty"`
}

// WorkloadService represents a long-running service that is part of the workload.
// It is also sometimes referred to as a "sidecar" and is optional.
// A Service differs from a Component in that it is long-running and represents the Workload's "localhost".
// Services can bind to TCP & UDP ports, which are accessible by Components within the same workload via "localhost" or "127.0.0.1".
// Services export a single WIT interface, shaped as wasi:cli/run.
// Services can import interfaces from any Component within the same workload, or from the Host.
type WorkloadService struct {
	// +kubebuilder:validation:Required
	Image string `json:"image"`
	// Ports this service listens on, and which of them the host publishes.
	// +kubebuilder:validation:Optional
	// +listType=map
	// +listMapKey=name
	Ports []ServicePort `json:"ports,omitempty"`
	// +kubebuilder:validation:Optional
	ImagePullSecret *corev1.LocalObjectReference `json:"imagePullSecret,omitempty"`
	// +kubebuilder:validation:Optional
	ImagePullPolicy corev1.PullPolicy `json:"imagePullPolicy,omitempty"`
	// +kubebuilder:validation:Optional
	MaxRestarts int32 `json:"maxRestarts"`
	// +kubebuilder:validation:Optional
	LocalResources *LocalResources `json:"localResources,omitempty"`
}

// PluginSecretReference names an entry of the host's `pluginSecrets`.
type PluginSecretReference struct {
	// Name of the `pluginSecrets` entry.
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:MinLength=1
	Name string `json:"name"`
	// Keys selects the entry's keys this Workload takes. Unset takes every
	// key of the entry under its own name.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:MinItems=1
	Keys []PluginSecretKey `json:"keys,omitempty"`
}

// PluginSecretKey selects one key of a `pluginSecrets` entry.
type PluginSecretKey struct {
	// Key is the entry's key.
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:MinLength=1
	Key string `json:"key"`
	// As is the config key the value is delivered under. Defaults to Key.
	// +kubebuilder:validation:Optional
	As string `json:"as,omitempty"`
}

// ConfigKey is the config key the value is delivered under.
func (k PluginSecretKey) ConfigKey() string {
	if k.As != "" {
		return k.As
	}
	return k.Key
}

type HostInterface struct {
	// Provides the config / configmap / secret references for this host interface
	ConfigLayer `json:",inline"`

	// Name uniquely identifies this interface instance when multiple entries
	// share the same namespace+package. It is the `(implements <name>)` id the
	// host uses to route a component's named import to this interface's backend,
	// so two imports of the same namespace:package can resolve to different
	// backends.
	// Required when multiple entries of the same namespace:package exist.
	// A name declared here takes precedence over a component of the same
	// name in the same Workload: the host serves the label, and the
	// component's export is not linked for it.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:Pattern=`^[a-z0-9][a-z0-9-]*$`
	// +kubebuilder:validation:MaxLength=64
	Name string `json:"name,omitempty"`

	// +kubebuilder:validation:Required
	// +kubebuilder:validation:MaxLength=128
	Namespace string `json:"namespace"`
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:MaxLength=128
	Package string `json:"package"`
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:MinItems=1
	Interfaces []string `json:"interfaces,omitempty"`
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:MaxLength=64
	Version string `json:"version,omitempty"`
}

func (h *HostInterface) HasInterface(iface string) bool {
	for _, existing := range h.Interfaces {
		if existing == iface {
			return true
		}
	}
	return false
}

func (h *HostInterface) EnsureInterfaces(ifaces ...string) {
	for _, iface := range ifaces {
		if !h.HasInterface(iface) {
			h.Interfaces = append(h.Interfaces, iface)
		}
	}
}

// KubernetesServiceRef references an existing Kubernetes Service that the
// operator will manage an EndpointSlice for, pointing to the host pods that
// are running this workload.
type KubernetesServiceRef struct {
	// Name is the name of the Kubernetes Service in the same namespace.
	// +kubebuilder:validation:Required
	Name string `json:"name"`
}

// KubernetesSpec groups Kubernetes-specific configuration for a workload.
type KubernetesSpec struct {
	// Service references an existing Kubernetes Service that the operator will
	// maintain an EndpointSlice for, pointing to the host pods running this
	// workload. When set, the operator also registers DNS aliases for the
	// service (e.g. service-name, service-name.namespace.svc.cluster.local)
	// with the host so cluster-internal callers can reach the workload via
	// Service DNS without going through an external gateway.
	// +kubebuilder:validation:Optional
	Service *KubernetesServiceRef `json:"service,omitempty"`
}

// WorkloadSpec defines the desired state of Workload.
type WorkloadSpec struct {
	// +kubebuilder:validation:Optional
	HostSelector map[string]string `json:"hostSelector,omitempty"`
	// +kubebuilder:validation:Optional
	HostID string `json:"hostId,omitempty"`

	// Environment, if set, scopes scheduling to Hosts whose Environment
	// matches this value, regardless of the Workload's own namespace.
	// The value is matched against Host.Environment — typically a
	// Kubernetes namespace for in-cluster host pods, or any
	// operator-defined identifier for out-of-cluster hosts (e.g. a
	// region or data center). Only honored when the operator is started
	// with allowSharedHosts=true, or when Environment equals the
	// Workload's namespace.
	// +kubebuilder:validation:Optional
	Environment string `json:"environment,omitempty"`

	// +kubebuilder:validation:Optional
	Components []WorkloadComponent `json:"components,omitempty"`

	// HostInterfaces declares the host-provided interfaces this workload needs.
	// Two routing invariants are enforced at admission, complementing the
	// host-side checks:
	//   1. No two entries may be exact duplicates (same namespace, package,
	//      name, and version).
	//   2. At most one entry of a given namespace:package and compatible
	//      version may be unnamed — the unnamed entry is the default route and
	//      cannot be shared. Declare distinct `name`s to route multiple imports
	//      of the same package to different backends. Semver-incompatible
	//      versions of the same package may coexist unnamed (they are distinct
	//      interfaces). The rule compares canonical versions, mirroring
	//      canonVersion below: a prerelease keeps the whole version, a nonzero
	//      major keeps the major, and 0.x keeps major.minor.
	//
	// Declaring an interface here does not by itself guarantee the host serves
	// it. A Workload serves itself first: where exactly one component in the
	// Workload exports a declared interface, that component answers its
	// siblings' unlabelled imports of it, and the host binds only the
	// exporting component (an export is how the host reaches into a Workload).
	// Two or more exporters are ambiguous and fall back to the host.
	//
	// Both routes can be stated explicitly, and an explicit route always wins.
	// Give the entry a `name` and import under that `(implements <name>)`
	// label to reach the host; import under a label naming a component to
	// reach that component.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:MaxItems=64
	// +kubebuilder:validation:XValidation:rule="self.all(x, self.exists_one(y, y.__namespace__ == x.__namespace__ && y.__package__ == x.__package__ && (has(y.name) ? y.name : '') == (has(x.name) ? x.name : '') && (has(y.version) ? y.version : '') == (has(x.version) ? x.version : '')))",message="hostInterfaces must not contain duplicate entries with the same namespace, package, name, and version"
	// +kubebuilder:validation:XValidation:rule="self.all(x, (has(x.name) && x.name != '') || self.filter(y, y.__namespace__ == x.__namespace__ && y.__package__ == x.__package__ && !(has(y.name) && y.name != '') && ((has(y.version) ? y.version : '').contains('-') ? (has(y.version) ? y.version : '').split('+')[0] : (has(y.version) ? y.version : '').matches('^[1-9][0-9]*([.][0-9]+){0,2}$') ? (has(y.version) ? y.version : '').split('.')[0] : (has(y.version) ? y.version : '').matches('^0[.][1-9][0-9]*([.][0-9]+)?$') ? '0.' + (has(y.version) ? y.version : '').split('.')[1] : (has(y.version) ? y.version : '')) == ((has(x.version) ? x.version : '').contains('-') ? (has(x.version) ? x.version : '').split('+')[0] : (has(x.version) ? x.version : '').matches('^[1-9][0-9]*([.][0-9]+){0,2}$') ? (has(x.version) ? x.version : '').split('.')[0] : (has(x.version) ? x.version : '').matches('^0[.][1-9][0-9]*([.][0-9]+)?$') ? '0.' + (has(x.version) ? x.version : '').split('.')[1] : (has(x.version) ? x.version : ''))).size() == 1)",message="at most one unnamed hostInterface is allowed per namespace:package and compatible version; set a unique name to disambiguate multiple imports of the same package"
	HostInterfaces []HostInterface `json:"hostInterfaces,omitempty"`
	// +kubebuilder:validation:Optional
	Service *WorkloadService `json:"service,omitempty"`
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:MaxItems=64
	// +listType=map
	// +listMapKey=name
	Volumes []Volume `json:"volumes,omitempty"`

	// PluginSecretFrom names entries of the host's `pluginSecrets` (its
	// plugin-backed `secrets:` catalog) that this Workload receives through
	// its components' `wasmcloud:secrets` imports (served by the built-in
	// `wasmcloud-secrets` plugin). No `wasmcloud:secrets` `hostInterfaces`
	// entry is required: each component's own WIT imports determine whether it
	// receives opaque handles (`store` / `secret`) and whether it can read
	// them (`reveal`).
	//
	// Entries bound by any other host plugin stay reserved for host plugins
	// and cannot be referenced here. This cannot select workload identities or
	// host-only broker credentials.
	//
	// Each time it binds the Workload, the host checks the entry's `workloads`
	// grant, then asks the entry's plugin for the values through
	// `wasmcloud:host/secret-source`. The values never pass through the
	// operator or a Kubernetes Secret. Only a host that advertises support is
	// chosen for a Workload that sets this; when host groups declare different
	// `pluginSecrets` catalogs, use `hostSelector` to target a group that
	// serves the referenced entries.
	// +kubebuilder:validation:Optional
	// +listType=map
	// +listMapKey=name
	PluginSecretFrom []PluginSecretReference `json:"pluginSecretFrom,omitempty"`

	// IdentityRef names the WorkloadIdentity the workload runs as, in the
	// workload's namespace. The operator passes only the name: the host also
	// needs a scheduling lease and the approved component digests, which a
	// control plane that defines WorkloadIdentity supplies, and refuses the
	// workload without them or without an identity issuer.
	// +kubebuilder:validation:Optional
	// +kubebuilder:validation:XValidation:rule="has(self.name) && self.name != ''",message="identityRef.name is required"
	IdentityRef *corev1.LocalObjectReference `json:"identityRef,omitempty"`

	// Kubernetes groups Kubernetes-specific configuration such as Service
	// references and endpoint management.
	// +kubebuilder:validation:Optional
	Kubernetes *KubernetesSpec `json:"kubernetes,omitempty"`
}

func (s *WorkloadSpec) EnsureHostInterface(iface HostInterface) {
	for i, existing := range s.HostInterfaces {
		// Merge only entries that share a routing identity (namespace, package,
		// name) AND a semver-compatible version. Following the component-model
		// canonical-version rules (and wit-parser's merge-imports-by-semver),
		// only compatible versions collapse: e.g. 0.2.1 and 0.2.6 (canonical
		// "0.2") merge keeping the higher, while 0.2 and 0.3 stay distinct.
		// Name is part of the identity, so differently-named interfaces of the
		// same package never merge.
		if existing.Namespace == iface.Namespace &&
			existing.Package == iface.Package &&
			existing.Name == iface.Name &&
			canonVersion(existing.Version) == canonVersion(iface.Version) {
			existing.EnsureInterfaces(iface.Interfaces...)
			if iface.Config != nil && existing.Config == nil {
				existing.Config = make(map[string]string)
			}

			for k, v := range iface.Config {
				existing.Config[k] = v
			}
			// Settle a compatible merge on the newer version.
			existing.Version = maxVersion(existing.Version, iface.Version)
			s.HostInterfaces[i] = existing

			return
		}
	}
	s.HostInterfaces = append(s.HostInterfaces, iface)
}

// canonVersion returns the canonical version prefix that determines whether two
// interface versions are compatible for deduplication, per the component-model
// `canonversion` rules:
//   - with a prerelease    -> the whole version         (0.2.6-rc.1 -> "0.2.6-rc.1")
//   - major > 0            -> "<major>"                 (1.2.3      -> "1")
//   - major == 0, minor>0  -> "<major>.<minor>"         (0.2.6      -> "0.2")
//   - otherwise            -> "<major>.<minor>.<patch>" (0.0.1      -> "0.0.1")
//
// Compatible versions share a canonical prefix and so link by trivial string
// equality. An empty version canonicalizes to "" (unversioned); a version that
// does not parse as semver is returned verbatim, so it only matches an
// identical string rather than silently merging.
func canonVersion(v string) string {
	if v == "" {
		return ""
	}
	parsed, err := semver.NewVersion(v)
	if err != nil {
		return v
	}
	switch {
	case parsed.Prerelease() != "":
		return fmt.Sprintf("%d.%d.%d-%s", parsed.Major(), parsed.Minor(), parsed.Patch(), parsed.Prerelease())
	case parsed.Major() > 0:
		return fmt.Sprintf("%d", parsed.Major())
	case parsed.Minor() > 0:
		return fmt.Sprintf("%d.%d", parsed.Major(), parsed.Minor())
	default:
		return fmt.Sprintf("%d.%d.%d", parsed.Major(), parsed.Minor(), parsed.Patch())
	}
}

// maxVersion returns the semver-greater of two compatible versions so a merge
// settles on the newer one. Unparseable versions sort below parseable ones; if
// both are unparseable the non-empty one (else a) is kept.
func maxVersion(a, b string) string {
	av, aerr := semver.NewVersion(a)
	bv, berr := semver.NewVersion(b)
	switch {
	case aerr != nil && berr != nil:
		if a == "" {
			return b
		}
		return a
	case aerr != nil:
		return b
	case berr != nil:
		return a
	default:
		if av.LessThan(bv) {
			return b
		}
		return a
	}
}

// IdentityLeaseStatus records the last reserved signed lease and whether the
// host accepted it. Only writers of workloads/status may advance this state.
type IdentityLeaseStatus struct {
	// Sequence increases before each dispatch, even when dispatch fails.
	// +kubebuilder:validation:Minimum=0
	Sequence   int64       `json:"sequence"`
	RenewAfter metav1.Time `json:"renewAfter"`
	Pending    bool        `json:"pending,omitempty"`
}

// WorkloadStatus defines the observed state of Workload.
type WorkloadStatus struct {
	// IdentityLease persists signing progress independently of tenant metadata.
	// +kubebuilder:validation:Optional
	IdentityLease               *IdentityLeaseStatus `json:"identityLease,omitempty"`
	condition.ConditionedStatus `json:",inline"`
	// +kubebuilder:validation:Optional
	HostID string `json:"hostId,omitempty"`
	// Environment records the Environment of the Host this Workload was
	// scheduled onto (Host.Environment). Populated by the scheduler at
	// host-selection time; reflects where the workload is actually
	// running, regardless of whether Spec.Environment was explicitly set.
	// +kubebuilder:validation:Optional
	Environment string `json:"environment,omitempty"`
	// +kubebuilder:validation:Optional
	WorkloadID string `json:"workloadId,omitempty"`
	// Owner is what grants name this Workload by, verified and recorded
	// before each start. A new UID is taken; a new kind or name is refused
	// with OwnerChanged. It is as trustworthy as write access to
	// workloads/status.
	// +kubebuilder:validation:Optional
	Owner *WorkloadOwner `json:"owner,omitempty"`
}

// WorkloadOwner names an object in the Workload's namespace by kind, name and
// UID. Kinds keep names apart, so a Workload and a WorkloadDeployment of the
// same name are different owners, and the UID tells an object from one
// recreated under its name.
type WorkloadOwner struct {
	// +kubebuilder:validation:Required
	Kind string `json:"kind"`
	// +kubebuilder:validation:Required
	Name string `json:"name"`
	// UID tells the owner from one recreated under its name.
	// +kubebuilder:validation:Required
	UID types.UID `json:"uid"`
}

// +kubebuilder:object:root=true
// +kubebuilder:subresource:status
// +kubebuilder:resource:shortName=ww
// +kubebuilder:printcolumn:name="HOSTID",type=string,JSONPath=".status.hostId"
// +kubebuilder:printcolumn:name="ENVIRONMENT",type=string,JSONPath=".status.environment"
// +kubebuilder:printcolumn:name="READY",type=string,JSONPath=`.status.conditions[?(@.type=="Ready")].status`
// +kubebuilder:printcolumn:name="AGE",type="date",JSONPath=".metadata.creationTimestamp"

// Workload defines a set of WebAssembly components and services to run on wasmCloud hosts, with the configuration, volumes, and host interfaces they use.
type Workload struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`

	Spec   WorkloadSpec   `json:"spec,omitempty"`
	Status WorkloadStatus `json:"status,omitempty"`
}

// fulfill the ConditionedStatus interface
func (a *Workload) ConditionedStatus() *condition.ConditionedStatus {
	return &a.Status.ConditionedStatus
}

func (a *Workload) InitializeConditionedStatus() {
}

// +kubebuilder:object:root=true

// WorkloadList contains a list of Workload.
type WorkloadList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []Workload `json:"items"`
}

func init() {
	SchemeBuilder.Register(&Workload{}, &WorkloadList{})
}
