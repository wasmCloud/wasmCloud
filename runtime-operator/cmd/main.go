/*
Copyright 2024.

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

	http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

package main

import (
	"context"
	"crypto/tls"
	"errors"
	"flag"
	"fmt"
	"os"
	"strings"
	"time"

	// Import all Kubernetes client auth plugins (e.g. Azure, GCP, OIDC, etc.)
	// to ensure that exec-entrypoint and run can make use of them.
	_ "k8s.io/client-go/plugin/pkg/client/auth"

	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/runtime"
	utilruntime "k8s.io/apimachinery/pkg/util/runtime"
	clientgoscheme "k8s.io/client-go/kubernetes/scheme"
	"k8s.io/client-go/rest"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/cache"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/healthz"
	"sigs.k8s.io/controller-runtime/pkg/metrics/filters"
	metricsserver "sigs.k8s.io/controller-runtime/pkg/metrics/server"
	"sigs.k8s.io/controller-runtime/pkg/webhook"

	"go.wasmcloud.dev/runtime-operator/v2/pkg/logging"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/natsclient"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/workloadidentity"

	"github.com/nats-io/nats.go"
	runtime_operator "go.wasmcloud.dev/runtime-operator/v2"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	// +kubebuilder:scaffold:imports
)

var (
	scheme   = runtime.NewScheme()
	setupLog = ctrl.Log.WithName("setup")
)

func init() {
	utilruntime.Must(clientgoscheme.AddToScheme(scheme))
	utilruntime.Must(runtimev1alpha1.AddToScheme(scheme))
	// +kubebuilder:scaffold:scheme
}

// invalidLoggingError is returned before a logger exists to report it.
type invalidLoggingError struct{ error }

func main() {
	err := run(ctrl.SetupSignalHandler(), flag.CommandLine, os.Args[1:], ctrl.GetConfig)
	var invalidLogging invalidLoggingError
	switch {
	case err == nil:
	case errors.As(err, &invalidLogging):
		fmt.Fprintln(os.Stderr, err)
		os.Exit(2)
	default:
		setupLog.Error(err, "operator exited")
		os.Exit(1)
	}
}

// run parses args into fs, starts the operator, and blocks until ctx is done
// or the manager fails. getConfig runs after parsing so it sees -kubeconfig.
func run(ctx context.Context, fs *flag.FlagSet, args []string, getConfig func() (*rest.Config, error)) error {
	var (
		identityConfig              string
		metricsAddr                 string
		natsUrl                     string
		natsClient                  = natsclient.Flags{Name: "runtime-operator"}
		natsCa                      string
		natsClientCert              string
		natsClientKey               string
		natsTLSFirst                bool
		enableLeaderElection        bool
		probeAddr                   string
		secureMetrics               bool
		enableHTTP2                 bool
		cpuBackpressureThreshold    float64
		memoryBackpressureThreshold float64
		disableArtifactController   bool
		watchNamespaces             string
		hostNamespaces              string
		allowSharedHosts            bool
		workloadConcurrency         int
		cleanupConcurrency          int
		hostConcurrency             int
		replicaBatchSize            int
		replicaConcurrency          int
		readyRequeueInterval        time.Duration
	)

	fs.StringVar(&identityConfig, "workload-identity-config", "",
		"Path to operator-controlled JSON identity policies and Ed25519 signing key configuration.")
	fs.StringVar(&metricsAddr, "metrics-bind-address", ":8081", "The address the metrics endpoint binds to. "+
		"Use :8443 for HTTPS or :8080 for HTTP, or leave as 0 to disable the metrics service.")
	fs.StringVar(&probeAddr, "health-probe-bind-address", ":8082", "The address the probe endpoint binds to.")
	natsClient.Register(fs, "nats")
	fs.StringVar(&natsCa, "nats-ca", "", "Path to TLS CA pem")
	fs.StringVar(&natsClientCert, "nats-client-cert", "", "Path to TLS client certificate pem")
	fs.StringVar(&natsClientKey, "nats-client-key", "", "Path to TLS client key pem")
	fs.BoolVar(&natsTLSFirst, "nats-tls-first", false, "Skip NATS Server discovery during TLS")
	fs.StringVar(&natsUrl, "nats-url", wasmbus.NatsDefaultURL, "The nats server address to connect to.")
	fs.BoolVar(&enableLeaderElection, "leader-elect", false,
		"Enable leader election for controller manager. "+
			"Enabling this will ensure there is only one active controller manager.")
	fs.BoolVar(&secureMetrics, "metrics-secure", false,
		"If set, the metrics endpoint is served securely via HTTPS. Use --metrics-secure=false to use HTTP instead.")
	fs.BoolVar(&enableHTTP2, "enable-http2", false,
		"If set, HTTP/2 will be enabled for the metrics and webhook servers")
	fs.Float64Var(&cpuBackpressureThreshold, "cpu-backpressure-threshold", 80.0, "CPU backpressure threshold (%)")
	fs.Float64Var(
		&memoryBackpressureThreshold,
		"memory-backpressure-threshold",
		80.0,
		"Memory backpressure threshold (%)")
	fs.BoolVar(
		&disableArtifactController,
		"disable-artifact-controller",
		false,
		"Delegates Artifact reconciliation to an external controller.",
	)
	fs.StringVar(
		&watchNamespaces,
		"watch-namespaces",
		"",
		"Comma-separated list of namespaces to watch for WorkloadDeployment-side resources "+
			"(artifacts, workloads, workloadreplicasets, workloaddeployments, workloaddaemonsets + the "+
			"services/endpointslices/configmaps/secrets/events the workload reconcilers touch). "+
			"If empty, watches all namespaces.",
	)
	fs.StringVar(
		&hostNamespaces,
		"host-namespaces",
		"",
		"Comma-separated list of namespaces where host Pods run. The operator's Pod informer "+
			"cache and per-namespace Pod RBAC cover this set so HostPodReconciler can manage "+
			"finalizers on host Pods. Does NOT affect where Host CRDs are created — every Host "+
			"always lives in the operator's own namespace. If empty, host Pods are assumed to "+
			"run only in the operator's own namespace.",
	)
	fs.BoolVar(
		&allowSharedHosts,
		"allow-shared-hosts",
		true,
		"If true (default), a WorkloadDeployment may schedule onto a Host whose Environment "+
			"differs from the workload's own namespace via spec.template.spec.environment. "+
			"If false, scheduling is locked to the workload's own namespace and any non-matching "+
			"environment is rejected.",
	)

	fs.IntVar(&workloadConcurrency, "workload-concurrency", 8,
		"Maximum concurrent Workload reconciliations in each of the live and start pools.")
	fs.IntVar(&cleanupConcurrency, "workload-cleanup-concurrency", 16, "Maximum concurrent Workload finalizations.")
	fs.IntVar(&hostConcurrency, "workload-host-concurrency", 2,
		"Maximum concurrent reconciliations per host for each of live passes, starts and cleanup.")
	fs.IntVar(&replicaBatchSize, "replica-batch-size", 64, "Maximum ReplicaSet creates or deletes per scaling pass.")
	fs.IntVar(&replicaConcurrency, "replica-concurrency", 8, "Maximum concurrent API mutations within a ReplicaSet batch.")
	fs.DurationVar(&readyRequeueInterval, "ready-requeue-interval", 0,
		"Polling interval for healthy workloads; zero uses controller defaults.")
	logOptions := logging.Options{Development: true}
	logOptions.BindFlags(fs)
	if err := fs.Parse(args); err != nil {
		return err
	}
	if workloadConcurrency < 1 || cleanupConcurrency < 1 || hostConcurrency < 1 ||
		replicaBatchSize < 1 || replicaConcurrency < 1 || readyRequeueInterval < 0 {
		return errors.New("scaling concurrency and batch sizes must be positive; ready requeue interval must be nonnegative")
	}
	logger, err := logOptions.Logger(os.Stderr)
	if err != nil {
		return invalidLoggingError{err}
	}
	logging.Configure(logger)

	// OPERATOR_NAMESPACE is required: every Host CRD is created here, and
	// the namespaced Role for Host CRUD binds to this namespace.
	operatorNamespace := os.Getenv("OPERATOR_NAMESPACE")
	if operatorNamespace == "" {
		return errors.New("missing required configuration: OPERATOR_NAMESPACE is unset")
	}

	operatorCfg := runtime_operator.EmbeddedOperatorConfig{
		DisableArtifactController: disableArtifactController,
		WorkloadConcurrency:       workloadConcurrency,
		CleanupConcurrency:        cleanupConcurrency,
		HostConcurrency:           hostConcurrency,
		ReplicaBatchSize:          replicaBatchSize,
		ReplicaConcurrency:        replicaConcurrency,
		ReadyRequeueInterval:      readyRequeueInterval,
		NatsURL:                   natsUrl,
		HeartbeatTTL:              runtime_operator.DefaultHeartbeatTTL,
		HostCPUThreshold:          cpuBackpressureThreshold,
		HostMemoryThreshold:       memoryBackpressureThreshold,
		Namespace:                 operatorNamespace,
		HostNamespaces:            splitCSVList(hostNamespaces),
		AllowSharedHosts:          allowSharedHosts,
	}

	if identityConfig != "" {
		signer, err := workloadidentity.Load(identityConfig)
		if err != nil {
			return fmt.Errorf("configure workload identity leases: %w", err)
		}
		operatorCfg.IdentityLeases = signer
	}

	clientOptions, err := natsClient.Options()
	if err != nil {
		return fmt.Errorf("invalid NATS client configuration: %w", err)
	}
	operatorCfg.NatsOptions = append(operatorCfg.NatsOptions, clientOptions...)

	if natsCa != "" {
		operatorCfg.NatsOptions = append(operatorCfg.NatsOptions, nats.RootCAs(natsCa))
	}

	if natsClientCert != "" && natsClientKey != "" {
		operatorCfg.NatsOptions = append(operatorCfg.NatsOptions, nats.ClientCert(natsClientCert, natsClientKey))
	}

	if natsTLSFirst {
		operatorCfg.NatsOptions = append(operatorCfg.NatsOptions, nats.TLSHandshakeFirst())
	}

	// Surface NATS connection state.
	operatorCfg.NatsOptions = append(operatorCfg.NatsOptions,
		nats.DisconnectErrHandler(func(_ *nats.Conn, err error) {
			setupLog.Error(err, "nats disconnected")
		}),
		nats.ReconnectHandler(func(nc *nats.Conn) {
			setupLog.Info("nats reconnected", "url", nc.ConnectedUrl())
		}),
		nats.ClosedHandler(func(_ *nats.Conn) {
			setupLog.Error(nil, "nats connection closed")
		}),
	)
	// Last, so it wraps the handlers above rather than replacing them.
	liveness := natsclient.NewLiveness(natsClient.AuthFailureGrace)
	operatorCfg.NatsOptions = append(operatorCfg.NatsOptions, liveness.Option())

	// if the enable-http2 flag is false (the default), http/2 should be disabled
	// due to its vulnerabilities. More specifically, disabling http/2 will
	// prevent from being vulnerable to the HTTP/2 Stream Cancellation and
	// Rapid Reset CVEs. For more information see:
	// - https://github.com/advisories/GHSA-qppj-fm5r-hxr3
	// - https://github.com/advisories/GHSA-4374-p667-p6c8
	disableHTTP2 := func(c *tls.Config) {
		setupLog.Info("disabling http/2")
		c.NextProtos = []string{"http/1.1"}
	}

	var tlsOpts []func(*tls.Config)
	if !enableHTTP2 {
		tlsOpts = append(tlsOpts, disableHTTP2)
	}

	webhookServer := webhook.NewServer(webhook.Options{
		TLSOpts: tlsOpts,
	})

	// Metrics endpoint is enabled in 'config/default/kustomization.yaml'. The Metrics options configure the server.
	// More info:
	// - https://pkg.go.dev/sigs.k8s.io/controller-runtime@v0.19.1/pkg/metrics/server
	// - https://book.kubebuilder.io/reference/metrics.html
	metricsServerOptions := metricsserver.Options{
		BindAddress:   metricsAddr,
		SecureServing: secureMetrics,
		TLSOpts:       tlsOpts,
	}

	if secureMetrics {
		// FilterProvider is used to protect the metrics endpoint with authn/authz.
		// These configurations ensure that only authorized users and service accounts
		// can access the metrics endpoint. The RBAC are configured in 'config/rbac/kustomization.yaml'. More info:
		// https://pkg.go.dev/sigs.k8s.io/controller-runtime@v0.19.1/pkg/metrics/filters#WithAuthenticationAndAuthorization
		metricsServerOptions.FilterProvider = filters.WithAuthenticationAndAuthorization

		// TODO(user): If CertDir, CertName, and KeyName are not specified, controller-runtime will automatically
		// generate self-signed certificates for the metrics server. While convenient for development and testing,
		// this setup is not recommended for production.
	}
	var cacheOpts cache.Options

	// -watch-namespaces narrows the cache for workload-side resources
	// (artifacts, workloads, workloaddeployments, etc.). Empty == all
	// namespaces.
	cacheOpts.DefaultNamespaces = parseNamespaceSet(watchNamespaces)

	// Host objects always live in the operator's own namespace —
	// hostStatusUpdater unconditionally creates them there, regardless of
	// where the underlying host pod runs. The Host informer cache scopes
	// to that single namespace.
	hostCacheNamespaces := map[string]cache.Config{
		operatorCfg.Namespace: {},
	}

	// The Pod informer cache covers the operator's own namespace plus
	// `-host-namespaces` so HostPodReconciler can manage finalizers on
	// host Pods regardless of which namespace the platform team deploys
	// them into. The HostPodLabel predicate keeps the working set
	// bounded to actual host Pods.
	podCacheNamespaces := map[string]cache.Config{
		operatorCfg.Namespace: {},
	}
	for _, ns := range operatorCfg.HostNamespaces {
		podCacheNamespaces[ns] = cache.Config{}
	}
	if len(podCacheNamespaces) == 0 {
		podCacheNamespaces[cache.AllNamespaces] = cache.Config{}
	}

	cacheOpts.ByObject = map[client.Object]cache.ByObject{
		&runtimev1alpha1.Host{}: {Namespaces: hostCacheNamespaces},
		&corev1.Pod{}:           {Namespaces: podCacheNamespaces},
	}
	// Pending deletion stops outlive tenant namespaces. Their ConfigMaps live
	// beside the operator, including when only tenant namespaces are watched.
	if namespaces := parseNamespaceSet(watchNamespaces); len(namespaces) != 0 {
		namespaces[operatorCfg.Namespace] = cache.Config{}
		cacheOpts.ByObject[&corev1.ConfigMap{}] = cache.ByObject{Namespaces: namespaces}
	}

	restConfig, err := getConfig()
	if err != nil {
		return fmt.Errorf("unable to get kubeconfig: %w", err)
	}

	mgr, err := ctrl.NewManager(restConfig, ctrl.Options{
		Scheme:                 scheme,
		Metrics:                metricsServerOptions,
		Cache:                  cacheOpts,
		WebhookServer:          webhookServer,
		HealthProbeBindAddress: probeAddr,
		LeaderElection:         enableLeaderElection,
		LeaderElectionID:       "d34db3ef.wasmcloud.dev",
		// LeaderElectionReleaseOnCancel defines if the leader should step down voluntarily
		// when the Manager ends. This requires the binary to immediately end when the
		// Manager is stopped, otherwise, this setting is unsafe. Setting this significantly
		// speeds up voluntary leader transitions as the new leader don't have to wait
		// LeaseDuration time first.
		//
		// In the default scaffold provided, the program ends immediately after
		// the manager stops, so would be fine to enable this option. However,
		// if you are doing or is intended to do any operation such as perform cleanups
		// after the manager stops then its usage might be unsafe.
		// LeaderElectionReleaseOnCancel: true,
	})
	if err != nil {
		return fmt.Errorf("unable to start manager: %w", err)
	}

	embeddedOperator, err := runtime_operator.NewEmbeddedOperator(ctx, mgr, operatorCfg)
	if err != nil {
		return fmt.Errorf("unable to create runtime operator: %w", err)
	}

	// +kubebuilder:scaffold:builder

	if err := mgr.AddHealthzCheck("healthz", healthz.Ping); err != nil {
		return fmt.Errorf("unable to set up health check: %w", err)
	}
	// Liveness must reflect NATS connectivity: a closed connection, or one whose
	// credential the server has refused past the grace, means the operator can
	// no longer observe host heartbeats, so the kubelet should restart the pod.
	// Reconnecting for any other reason stays healthy so routine NATS rollouts
	// don't trigger restart storms.
	liveness.Watch(embeddedOperator.NatsConn)
	if err := mgr.AddHealthzCheck("nats", liveness.Check); err != nil {
		return fmt.Errorf("unable to set up nats health check: %w", err)
	}
	if err := mgr.AddReadyzCheck("readyz", healthz.Ping); err != nil {
		return fmt.Errorf("unable to set up ready check: %w", err)
	}

	setupLog.Info("starting manager")
	if err := mgr.Start(ctx); err != nil {
		return fmt.Errorf("problem running manager: %w", err)
	}
	return nil
}

// splitCSVList parses a comma-separated string into a trimmed, non-empty
// slice of values. Returns nil for an empty input.
func splitCSVList(raw string) []string {
	if raw == "" {
		return nil
	}
	parts := strings.Split(raw, ",")
	out := make([]string, 0, len(parts))
	for _, p := range parts {
		if p = strings.TrimSpace(p); p != "" {
			out = append(out, p)
		}
	}
	if len(out) == 0 {
		return nil
	}
	return out
}

// parseNamespaceSet parses a comma-separated namespace list into a
// controller-runtime cache namespace map. Returns nil for an empty input,
// which controller-runtime interprets as "all namespaces".
func parseNamespaceSet(raw string) map[string]cache.Config {
	if raw == "" {
		return nil
	}
	parts := strings.Split(raw, ",")
	out := make(map[string]cache.Config, len(parts))
	for _, ns := range parts {
		ns = strings.TrimSpace(ns)
		if ns != "" {
			out[ns] = cache.Config{}
		}
	}
	if len(out) == 0 {
		return nil
	}
	return out
}
