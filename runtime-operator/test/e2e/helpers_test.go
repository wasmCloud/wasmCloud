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

// dump writes one kubectl command's output to the Ginkgo log under label, for a
// failed spec's AfterEach.
func dump(label string, args ...string) {
	out, err := utils.Run(exec.Command("kubectl", args...))
	if err != nil {
		_, _ = fmt.Fprintf(GinkgoWriter, "=== %s (FAILED: %s) ===\n", label, err)
		return
	}
	_, _ = fmt.Fprintf(GinkgoWriter, "=== %s ===\n%s\n", label, out)
}

// applyManifest applies a manifest into ns, whatever namespace the caller's
// kubectl context has.
func applyManifest(ns, manifest string) {
	GinkgoHelper()
	cmd := exec.Command("kubectl", "apply", "-n", ns, "-f", "-")
	cmd.Stdin = strings.NewReader(manifest)
	_, err := utils.Run(cmd)
	Expect(err).NotTo(HaveOccurred(), "failed to apply the manifest")
}

// waitForWorkloadDeploymentReady waits for a WorkloadDeployment's Ready
// condition, which holds only once its ReplicaSet and Workloads exist and run.
func waitForWorkloadDeploymentReady(ns, name string) {
	GinkgoHelper()
	By("waiting for the WorkloadDeployment to become Ready")
	Eventually(func(g Gomega) {
		output, err := utils.Run(exec.Command("kubectl", "get", "workloaddeployment", name,
			"-n", ns, "-o", `jsonpath={.status.conditions[?(@.type=="Ready")].status}`))
		g.Expect(err).NotTo(HaveOccurred())
		g.Expect(output).To(Equal(conditionTrue))
	}).WithTimeout(3 * time.Minute).Should(Succeed())
}

// waitForHostRegistered waits for a Host CR. A Ready host pod only means the
// wash binary is running, not that it has reached NATS and sent a heartbeat,
// and a workload applied before the Host CR exists finds no host to land on.
func waitForHostRegistered() {
	GinkgoHelper()
	By("waiting for a Host CR to be registered")
	Eventually(func(g Gomega) {
		output, err := utils.Run(exec.Command("kubectl", "get", "hosts.runtime.wasmcloud.dev",
			"-n", namespace, "-o", "jsonpath={.items}"))
		g.Expect(err).NotTo(HaveOccurred())
		g.Expect(output).NotTo(Equal("[]"), "no Host CR registered yet")
	}).WithTimeout(2 * time.Minute).Should(Succeed())
}

// ensureDefaultHostGroup scales the default host group back up, which an
// earlier spec may have left at zero, and waits for its host. It keeps a spec
// independent of the order Ginkgo runs them in.
func ensureDefaultHostGroup() {
	GinkgoHelper()
	By("ensuring at least one hostgroup pod is running")
	_, err := utils.Run(exec.Command("kubectl", "scale", "deployment/hostgroup-default",
		"--replicas=1", "-n", namespace))
	Expect(err).NotTo(HaveOccurred(), "failed to scale the hostgroup")
	waitForDefaultHostGroupRollout()
	waitForHostRegistered()
}

// waitForDefaultHostGroupRollout waits for the default host group's Deployment
// to finish rolling out. A host that cannot load a plugin it is configured with
// fails to start, so that failure shows up here.
func waitForDefaultHostGroupRollout() {
	GinkgoHelper()
	_, err := utils.Run(exec.Command("kubectl", "rollout", "status",
		"-n", namespace, "deployment/hostgroup-default", "--timeout=3m"))
	Expect(err).NotTo(HaveOccurred(), "the hostgroup did not finish rolling out")
}
