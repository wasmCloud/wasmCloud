package integration

import (
	"context"
	"fmt"

	. "github.com/onsi/ginkgo/v2"
	. "github.com/onsi/gomega"
	apierrors "k8s.io/apimachinery/pkg/api/errors"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

// The API server refuses a service port the host would refuse at start, so
// the mistake is reported when the resource is applied.
var _ = Describe("Workload service port admission", func() {
	seq := 0

	create := func(port runtimev1alpha1.ServicePort) error {
		seq++
		w := newWorkload(fmt.Sprintf("service-port-admission-%d", seq), "service-port-admission-host")
		w.Spec.Service = &runtimev1alpha1.WorkloadService{
			Image: "example.com/service:1",
			Ports: []runtimev1alpha1.ServicePort{port},
		}
		return k8sClient.Create(context.Background(), w)
	}

	It("refuses a published UDP port", func() {
		err := create(runtimev1alpha1.ServicePort{Name: "dns", Port: 5353, Protocol: "UDP", Publish: 31053})
		Expect(apierrors.IsInvalid(err)).To(BeTrue(), "admitted, or failed for another reason: %v", err)
		Expect(err.Error()).To(ContainSubstring("a UDP port cannot be published"))
	})

	DescribeTable("admits",
		func(port runtimev1alpha1.ServicePort) {
			Expect(create(port)).To(Succeed())
		},
		Entry("a declared UDP port", runtimev1alpha1.ServicePort{Name: "dns", Port: 5353, Protocol: "UDP"}),
		Entry("a published TCP port",
			runtimev1alpha1.ServicePort{Name: "web", Port: 8080, Protocol: "TCP", Publish: 31080}),
		Entry("a published port with the default protocol",
			runtimev1alpha1.ServicePort{Name: "web", Port: 8080, Publish: 31081}),
	)
})
