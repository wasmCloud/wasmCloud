package runtime_operator

// This will be moved to go.wasmcloud.dev/runtime-operator/operator.go

import (
	"context"
	"errors"
	"maps"
	"time"

	"github.com/nats-io/nats.go"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtime_controllers "go.wasmcloud.dev/runtime-operator/v2/internal/controller/runtime"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/workloadidentity"
	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/fields"
	"k8s.io/apimachinery/pkg/labels"
	"k8s.io/client-go/discovery"
	"sigs.k8s.io/controller-runtime/pkg/cache"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/manager"
)

// DefaultHeartbeatTTL is how long a host may go unheard-from before it is
// considered unreachable: four missed heartbeats at the host's 15s interval.
const DefaultHeartbeatTTL = 60 * time.Second

// MinHeartbeatTTL is the shortest TTL the operator honours. Hosts publish every
// 15s, so under two intervals a live fleet reads as unheard between ticks and
// no host is ever reaped.
const MinHeartbeatTTL = 30 * time.Second

type EmbeddedOperatorConfig struct {
	// IdentityLeases enables signed leases from fixed operator policy.
	IdentityLeases *workloadidentity.Signer
	// NATS connection string. Used to communicate with hosts.
	NatsURL string
	// NATS options. Used to configure the NATS connection.
	NatsOptions []nats.Option
	// Heartbeat TTL. Used to determine how long to wait before considering a
	// host unreachable. Unset means DefaultHeartbeatTTL; anything under
	// MinHeartbeatTTL is raised to it.
	HeartbeatTTL time.Duration
	// ReadyRequeueInterval overrides periodic polling for healthy workload
	// Deployments, ReplicaSets, and Workloads. Zero uses their defaults.
	ReadyRequeueInterval time.Duration
	// Scaling bounds concurrent controller and host work. Zero uses defaults.
	// WorkloadConcurrency applies independently to the live and start pools.
	WorkloadConcurrency int
	CleanupConcurrency  int
	HostConcurrency     int
	ReplicaBatchSize    int
	ReplicaConcurrency  int
	// Host CPU threshold (percentage).
	// Used to calculate workload scheduling, avoiding hosts that are over this threshold.
	HostCPUThreshold float64
	// Host Memory threshold (percentage).
	// Used to calculate workload scheduling, avoiding hosts that are over this threshold.
	HostMemoryThreshold float64
	// Disable Artifact Controller. If set, Artifacts must be marked as 'Ready' elsewhere.
	// Useful when introducing a custom artifact management solution.
	DisableArtifactController bool
	// Namespace is the namespace the operator itself runs in. Every Host
	// CRD is created here regardless of where the underlying host pod
	// runs; tenant attribution is carried on the Host's Environment
	// field. Pending-stop ConfigMaps are also kept here, so the manager's
	// cache must include this namespace for ConfigMaps.
	Namespace string
	// HostNamespaces is the list of namespaces where host Pods run. The
	// operator's Pod informer cache and per-namespace Pod RBAC cover this
	// set so HostPodReconciler can manage finalizers on host Pods.
	HostNamespaces []string
	// AllowSharedHosts controls whether a WorkloadDeployment may schedule
	// onto a Host whose Environment differs from the workload's own
	// namespace (via WorkloadSpec.Environment). Default (true) preserves
	// legacy Cluster-scope scheduling semantics: with Environment unset
	// the scheduler imposes no Environment filter. When false, scheduling
	// is locked to the workload's own namespace and any non-matching
	// Environment is rejected with a Warning Event.
	AllowSharedHosts bool
	// Scheduling chooses among the hosts an unpinned Workload may be placed
	// on. The zero value places at random.
	Scheduling HostScheduling
}

// HostScheduling chooses among the hosts an unpinned Workload may be placed on.
type HostScheduling = runtime_controllers.HostScheduling

const (
	HostSchedulingRandom        = runtime_controllers.HostSchedulingRandom
	HostSchedulingLeastSiblings = runtime_controllers.HostSchedulingLeastSiblings
)

// ParseHostScheduling reads a strategy name; "" means random.
func ParseHostScheduling(name string) (HostScheduling, error) {
	return runtime_controllers.ParseHostScheduling(name)
}

// CacheOptions returns the cache settings for a manager hosting the operator.
// defaultNamespaces scopes workload resources. Pass nil or an empty map to
// watch workload resources in all namespaces. Hosts are watched in Namespace
// and Pods in Namespace and HostNamespaces. The ConfigMap cache includes
// unfiltered records in Namespace for pending-stop replay. Set Namespace
// before constructing the manager.
func (cfg EmbeddedOperatorConfig) CacheOptions(defaultNamespaces map[string]cache.Config) cache.Options {
	podNamespaces := map[string]cache.Config{cfg.Namespace: {}}
	for _, ns := range cfg.HostNamespaces {
		podNamespaces[ns] = cache.Config{}
	}

	return cache.Options{
		DefaultNamespaces: maps.Clone(defaultNamespaces),
		ByObject: map[client.Object]cache.ByObject{
			&runtimev1alpha1.Host{}: {Namespaces: map[string]cache.Config{cfg.Namespace: {}}},
			&corev1.Pod{}:           {Namespaces: podNamespaces},
			&corev1.ConfigMap{}:     pendingStopCacheOptions(cfg.Namespace, defaultNamespaces),
		},
	}
}

// pendingStopCacheOptions keeps durable stop records visible to the replay
// index. Selectors and transforms for workload resources can hide records or
// remove the data that the index needs.
func pendingStopCacheOptions(operatorNamespace string, defaultNamespaces map[string]cache.Config) cache.ByObject {
	labelSelector := labels.Everything()
	fieldSelector := fields.Everything()
	transform := cache.TransformStripManagedFields()
	if len(defaultNamespaces) == 0 {
		return cache.ByObject{Label: labelSelector, Field: fieldSelector, Transform: transform}
	}

	namespaces := maps.Clone(defaultNamespaces)
	operatorConfig, ok := namespaces[operatorNamespace]
	if !ok {
		operatorConfig = namespaces[cache.AllNamespaces]
	}
	operatorConfig.LabelSelector = labelSelector
	operatorConfig.FieldSelector = fieldSelector
	operatorConfig.Transform = transform
	namespaces[operatorNamespace] = operatorConfig
	return cache.ByObject{Namespaces: namespaces}
}

// EmbeddedOperator is the main struct for the embedded operator.
// It allows embedding the Runtime Operator into other applications.
type EmbeddedOperator struct {
	Bus      wasmbus.Bus
	NatsConn *nats.Conn
}

// NewEmbeddedOperator creates a new EmbeddedOperator.
// Use cfg.CacheOptions when constructing the manager to include the operator
// namespace in the ConfigMap cache. The operator needs get, list, and watch
// access to cached ConfigMaps, and create and delete in cfg.Namespace.
func NewEmbeddedOperator(
	ctx context.Context,
	mgr manager.Manager,
	cfg EmbeddedOperatorConfig,
) (_ *EmbeddedOperator, err error) {
	// Validate before any side effects (NATS connect, controller setup).
	// Every Host CRD is created in cfg.Namespace, and the operator's
	// namespaced Role for Host CRUD binds there.
	if cfg.Namespace == "" {
		return nil, errors.New("EmbeddedOperatorConfig.Namespace is required")
	}

	switch {
	case cfg.HeartbeatTTL <= 0:
		cfg.HeartbeatTTL = DefaultHeartbeatTTL
	case cfg.HeartbeatTTL < MinHeartbeatTTL:
		mgr.GetLogger().Info("HeartbeatTTL raised to the minimum the host heartbeat interval allows",
			"configured", cfg.HeartbeatTTL, "using", MinHeartbeatTTL)
		cfg.HeartbeatTTL = MinHeartbeatTTL
	}

	nc, err := wasmbus.NatsConnectContext(ctx, cfg.NatsURL, cfg.NatsOptions...)
	if err != nil {
		return nil, err
	}
	// Nothing owns the connection until the operator is returned.
	defer func() {
		if err != nil {
			nc.Close()
		}
	}()
	bus := wasmbus.NewNatsBus(nc)
	retiredHosts := &runtime_controllers.RetiredHosts{}

	if !cfg.DisableArtifactController {
		if err = (&runtime_controllers.ArtifactReconciler{
			Client: mgr.GetClient(),
			Scheme: mgr.GetScheme(),
		}).SetupWithManager(mgr); err != nil {
			return nil, err
		}
	}

	if err = (&runtime_controllers.HostReconciler{
		Client:             mgr.GetClient(),
		Scheme:             mgr.GetScheme(),
		Bus:                bus,
		UnreachableTimeout: cfg.HeartbeatTTL,
		CPUThreshold:       cfg.HostCPUThreshold,
		MemoryThreshold:    cfg.HostMemoryThreshold,
		OperatorNamespace:  cfg.Namespace,
		RetiredHosts:       retiredHosts,
	}).SetupWithManager(mgr); err != nil {
		return nil, err
	}

	if err = (&runtime_controllers.HostPodReconciler{
		Client:            mgr.GetClient(),
		Scheme:            mgr.GetScheme(),
		OperatorNamespace: cfg.Namespace,
		RetiredHosts:      retiredHosts,
	}).SetupWithManager(mgr); err != nil {
		return nil, err
	}

	if err = (&runtime_controllers.WorkloadReconciler{
		IdentityLeases:       cfg.IdentityLeases,
		Concurrency:          cfg.WorkloadConcurrency,
		CleanupConcurrency:   cfg.CleanupConcurrency,
		HostConcurrency:      cfg.HostConcurrency,
		ReadyRequeueInterval: cfg.ReadyRequeueInterval,
		Client:               mgr.GetClient(),
		Bus:                  bus,
		Recorder:             mgr.GetEventRecorder("workload-controller"),
		OperatorNamespace:    cfg.Namespace,
		AllowSharedHosts:     cfg.AllowSharedHosts,
		Scheduling:           cfg.Scheduling,
		EvictionLimiter:      runtime_controllers.NewEvictionLimiter(),
		RetiredHosts:         retiredHosts,
	}).SetupWithManager(mgr); err != nil {
		return nil, err
	}

	if err = (&runtime_controllers.WorkloadReplicaSetReconciler{
		BatchSize:            cfg.ReplicaBatchSize,
		Concurrency:          cfg.ReplicaConcurrency,
		ReadyRequeueInterval: cfg.ReadyRequeueInterval,
		Client:               mgr.GetClient(),
		Scheme:               mgr.GetScheme(),
		Recorder:             mgr.GetEventRecorder("workload-replicaset-controller"),
	}).SetupWithManager(mgr); err != nil {
		return nil, err
	}

	if err = (&runtime_controllers.WorkloadDeploymentReconciler{
		ReadyRequeueInterval: cfg.ReadyRequeueInterval,
		Client:               mgr.GetClient(),
		Scheme:               mgr.GetScheme(),
		Recorder:             mgr.GetEventRecorder("workload-deployment-controller"),
	}).SetupWithManager(mgr); err != nil {
		return nil, err
	}

	// An upgrade that skipped the chart's crds/ has no WorkloadDaemonSet CRD.
	// Its informer would never sync and take every other controller down.
	daemonSetCRD := &crdWatch{
		gv:   runtimev1alpha1.GroupVersion,
		kind: "WorkloadDaemonSet",
	}
	if daemonSetCRD.discovery, err = discovery.NewDiscoveryClientForConfig(mgr.GetConfig()); err != nil {
		return nil, err
	}
	installed, err := daemonSetCRD.installed()
	switch {
	case err != nil:
		return nil, err
	case !installed:
		mgr.GetLogger().Error(nil, "WorkloadDaemonSet CRD is not installed, its controller is off; "+
			"the operator restarts once the CRD is applied")
		if err = mgr.Add(daemonSetCRD); err != nil {
			return nil, err
		}
	default:
		if err = (&runtime_controllers.WorkloadDaemonSetReconciler{
			RequireSignedIdentity: cfg.IdentityLeases != nil,
			Client:                mgr.GetClient(),
			APIReader:             mgr.GetAPIReader(),
			Scheme:                mgr.GetScheme(),
			OperatorNamespace:     cfg.Namespace,
			AllowSharedHosts:      cfg.AllowSharedHosts,
		}).SetupWithManager(mgr); err != nil {
			return nil, err
		}
	}

	if err = (&runtime_controllers.WorkloadRouteReconciler{
		Client:            mgr.GetClient(),
		Scheme:            mgr.GetScheme(),
		OperatorNamespace: cfg.Namespace,
	}).SetupWithManager(mgr); err != nil {
		return nil, err
	}

	return &EmbeddedOperator{
		Bus:      bus,
		NatsConn: nc,
	}, nil
}
