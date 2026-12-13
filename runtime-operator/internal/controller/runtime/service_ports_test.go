package runtime

import (
	"testing"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

func TestTranslateServicePortsDefaultsProtocolAndKeepsPublishZeroWhenAbsent(t *testing.T) {
	if got := translateServicePorts(nil); got != nil {
		t.Fatalf("no ports should translate to nil, got %v", got)
	}

	got := translateServicePorts([]runtimev1alpha1.ServicePort{
		{Name: testServicePortName, Port: 7000, Publish: 31000},
		{Name: "dns", Port: 5353, Protocol: "UDP"},
	})
	if len(got) != 2 {
		t.Fatalf("expected 2 ports, got %d", len(got))
	}
	if got[0].Name != testServicePortName || got[0].Port != 7000 || got[0].Protocol != "TCP" || got[0].Publish != 31000 {
		t.Errorf("published TCP port translated wrong: %+v", got[0])
	}
	if got[1].Protocol != "UDP" || got[1].Publish != 0 {
		t.Errorf("an absent publish must stay 0 so the runtime reads it as declared only: %+v", got[1])
	}
}
