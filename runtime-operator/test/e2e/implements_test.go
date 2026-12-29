package e2e

import (
	"fmt"
	"os/exec"
	"strings"
	"time"

	. "github.com/onsi/ginkgo/v2"
	. "github.com/onsi/gomega"

	"go.wasmcloud.dev/runtime-operator/v2/test/utils"
)

// End-to-end coverage for `(implements ..)` named host interfaces: a single
// WorkloadDeployment that declares the *same* namespace:package (wasi:keyvalue)
// twice under distinct names (`team-a`, `team-b`), each routed to its own
// backend. Reaching Ready exercises the whole stack end-to-end:
//
//   - admission: the CEL XValidation rules on WorkloadSpec.hostInterfaces accept
//     two same-package entries because they carry distinct names (and still
//     reject true duplicates / a second unnamed entry);
//   - reconcile: the operator copies both named entries onto the derived
//     Workload CR; and
//   - host: the multiplexed keyvalue plugin (registered in `wash host` under the
//     `wasm_component_model_implements` feature) binds the component's `team-a`
//     and `team-b` `(implements ..)` imports to separate backends — without it
//     the WorkloadDeployment can't instantiate and never reaches Ready.
//
// The byte-level isolation check (write `from-a` via team-a, `from-b` via
// team-b, read back `isolated`) is covered in-process by
// crates/wash-runtime/tests/integration_keyvalue_implements.rs; this spec proves
// the operator and host wire that routing up in a real cluster.
//
// The component under test is the keyvalue-implements fixture
// (crates/wash-runtime/tests/fixtures/keyvalue-implements): it exports
// wasi:http/incoming-handler and imports wasi:keyvalue/store twice under the
// labels `team-a` and `team-b`. Like every e2e fixture it is built and served
// from the in-cluster registry (make e2e-images), so this spec runs only when
// that flow is enabled and self-skips otherwise. Excluded from `make test`
// (which skips ./test/e2e); runs in the dedicated `make test-e2e` job.
var _ = Describe("Implements Named Host Interfaces", Ordered, func() {
	const workloadName = "keyvalue-implements"

	var componentImage string

	BeforeAll(func() {
		// The keyvalue-implements fixture is built and served from the in-cluster
		// registry (make e2e-images), like every other e2e fixture, and
		// `(implements ..)` multiplexing is a default host feature — so this runs
		// on both legs whenever the registry flow is on.
		if !inClusterRegistry {
			Skip("skipping implements e2e (needs the in-cluster registry)")
		}
		componentImage = registryRef("keyvalue-implements")

		ensureDefaultHostGroup()
	})

	AfterEach(func() {
		if !CurrentSpecReport().Failed() {
			return
		}
		// Reaching Ready requires the host to pull the component, decode its
		// `(implements ..)` imports, and bind team-a/team-b — so the hostgroup
		// pod logs + pod state are the most direct evidence of where it broke
		// (image pull, decode, or plugin bind). The WorkloadDeployment/Workload
		// status conditions show whether placement vs sync vs health failed.
		dump("Pods", "get", "pods", "-n", namespace, "-o", "wide")
		dump("Events", "get", "events", "-n", namespace,
			"--sort-by=.lastTimestamp")
		dump("Hostgroup logs", "logs", "-n", namespace,
			"-l", "wasmcloud.com/name=hostgroup", "--tail=600", "--prefix=true")
		dump("WorkloadDeployment", "get", "workloaddeployment", workloadName,
			"-n", namespace, "-o", "yaml")
		dump("WorkloadReplicaSets", "get", "workloadreplicasets.runtime.wasmcloud.dev",
			"-n", namespace, "-o", "yaml")
		dump("Workload CRs", "get", "workloads.runtime.wasmcloud.dev",
			"-n", namespace, "-o", "yaml")
		dump("Operator logs", "logs", "-n", namespace,
			"-l", "wasmcloud.com/name=runtime-operator", "--tail=200")
	})

	AfterAll(func() {
		if componentImage == "" {
			return
		}
		_ = exec.Command("kubectl", "delete", "workloaddeployment", workloadName,
			"-n", namespace, "--ignore-not-found=true").Run()
	})

	It("admits two named entries of the same package and keeps them distinct", func() {
		By("applying a WorkloadDeployment with team-a and team-b keyvalue imports")
		// Two entries of wasi:keyvalue under distinct names route to separate
		// backends; the unnamed http interface is the default route. Admission
		// must accept this (same package, distinct names) — the pre-feature
		// rules rejected duplicate namespace:package outright.
		manifest := fmt.Sprintf(`apiVersion: runtime.wasmcloud.dev/v1alpha1
kind: WorkloadDeployment
metadata:
  name: %s
  namespace: %s
spec:
  replicas: 1
  template:
    spec:
      # The registry hostgroup serves only the registry, over TLS, which the
      # gateway cannot reach.
      hostSelector:
        hostgroup: default
      hostInterfaces:
        - namespace: wasi
          package: http
          version: "0.2.2"
          interfaces:
            - incoming-handler
          config:
            host: keyvalue-implements
        - namespace: wasi
          package: keyvalue
          name: team-a
          version: "0.2.0-draft"
          interfaces:
            - store
          config:
            backend: in-memory
        - namespace: wasi
          package: keyvalue
          name: team-b
          version: "0.2.0-draft"
          interfaces:
            - store
          config:
            backend: in-memory
      components:
        - name: keyvalue-implements
          image: %s
`, workloadName, namespace, componentImage)

		applyManifest(namespace, manifest)
		waitForWorkloadDeploymentReady(namespace, workloadName)

		By("verifying both named interfaces survive onto the derived Workload CR")
		// team-a and team-b differ only by name. The operator copies the template's
		// entries as they are, so both names must be on the Workload.
		Eventually(func(g Gomega) {
			cmd := exec.Command("kubectl", "get", "workloads.runtime.wasmcloud.dev",
				"-n", namespace,
				"-o", "jsonpath={.items[*].spec.hostInterfaces[*].name}")
			output, err := utils.Run(cmd)
			g.Expect(err).NotTo(HaveOccurred())
			names := strings.Fields(output)
			g.Expect(names).To(ContainElement("team-a"))
			g.Expect(names).To(ContainElement("team-b"))
		}).WithTimeout(2 * time.Minute).Should(Succeed())
	})
})
