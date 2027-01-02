package e2e

import (
	"fmt"
	"os/exec"
	"slices"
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

// waitForDefaultHost waits for the default host group's Deployment to finish
// rolling out and for one of its current pods to have a Ready Host, and returns
// that Host's name.
//
// A host that cannot load a plugin it is configured with fails to start, so
// that failure shows up in the rollout. A Ready pod is not enough on its own:
// it only means the wash binary is running, not that it has reached NATS and
// sent a heartbeat, and a workload applied before then finds no host to land on.
//
// The Host is matched to a live pod by IP because other Hosts can be Ready too:
// the registry host group's, and for a short while the one a rollout replaced.
func waitForDefaultHost() string {
	GinkgoHelper()
	By("waiting for the default host group to finish rolling out")
	_, err := utils.Run(exec.Command("kubectl", "rollout", "status",
		"-n", namespace, "deployment/hostgroup-default", "--timeout=3m"))
	Expect(err).NotTo(HaveOccurred(), "the default host group did not finish rolling out")

	By("waiting for a current pod of the default host group to have a Ready Host")
	var hostName string
	Eventually(func(g Gomega) {
		pods := readyDefaultHostPodIPs(g)
		g.Expect(pods).NotTo(BeEmpty(), "no current Ready host pod found")

		out, err := utils.Run(exec.Command("kubectl", "get", "hosts.runtime.wasmcloud.dev",
			"-n", namespace, "-l", "hostgroup=default",
			"-o", `jsonpath={range .items[*]}`+
				`{.metadata.name}{"\t"}`+
				`{.hostname}{"\t"}`+
				`{.status.conditions[?(@.type=="Ready")].status}`+
				`{"\n"}{end}`))
		g.Expect(err).NotTo(HaveOccurred())
		hostName = ""
		for _, line := range strings.Split(out, "\n") {
			fields := strings.SplitN(line, "\t", 3)
			if len(fields) == 3 && fields[2] == conditionTrue && slices.Contains(pods, fields[1]) {
				hostName = fields[0]
				return
			}
		}
		g.Expect(hostName).NotTo(BeEmpty(),
			"no Ready Host belongs to a current Ready pod; pod IPs: %v, hosts: %q", pods, out)
	}).WithTimeout(3 * time.Minute).WithPolling(2 * time.Second).Should(Succeed())
	return hostName
}

// readyDefaultHostPodIPs returns the IPs of the default host group's Ready pods
// that are not terminating.
func readyDefaultHostPodIPs(g Gomega) []string {
	out, err := utils.Run(exec.Command("kubectl", "get", "pods", "-n", namespace,
		"-l", "wasmcloud.com/hostgroup=default", "--field-selector=status.phase=Running",
		"-o", `jsonpath={range .items[*]}`+
			`{.metadata.deletionTimestamp}{"\t"}`+
			`{.status.podIP}{"\t"}`+
			`{.status.conditions[?(@.type=="Ready")].status}`+
			`{"\n"}{end}`))
	g.Expect(err).NotTo(HaveOccurred())
	var ips []string
	for _, line := range strings.Split(out, "\n") {
		fields := strings.SplitN(line, "\t", 3)
		if len(fields) == 3 && fields[0] == "" && fields[1] != "" && fields[2] == conditionTrue {
			ips = append(ips, fields[1])
		}
	}
	return ips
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
	waitForDefaultHost()
}

// expectNoForbiddenErrors asserts that the operator has logged no RBAC
// rejection, which the API server formats as `<resource>.<group> "<name>" is
// forbidden: <reason>`. It catches a denial that no resource assertion notices,
// because the operator logs it and retries.
//
// It reads only the running operator pod, and a `helm upgrade` that changes the
// operator's arguments replaces that pod, so call it before each such upgrade.
func expectNoForbiddenErrors() {
	GinkgoHelper()
	output, err := utils.Run(exec.Command("kubectl", "logs", "-n", namespace,
		"-l", "wasmcloud.com/name=runtime-operator", "--tail=-1"))
	Expect(err).NotTo(HaveOccurred())
	// kubectl succeeds when the selector matches no pod, so look for a line that
	// shows this is the operator's log, from its start.
	Expect(output).To(ContainSubstring("starting manager"),
		"this is not the operator's whole log")
	Expect(output).NotTo(ContainSubstring("is forbidden"),
		"the operator was denied a request, likely by a missing RBAC rule")
}
