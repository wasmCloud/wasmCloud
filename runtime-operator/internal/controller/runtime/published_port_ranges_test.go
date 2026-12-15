package runtime

import (
	"strings"
	"testing"

	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

func TestParsePublishedPortRanges(t *testing.T) {
	got, err := ParsePublishedPortRanges(" tenant-a=31000-31099, tenant-a=31200 ,tenant-b=32000-32099")
	if err != nil {
		t.Fatal(err)
	}
	if got.describe("tenant-a") != "31000-31099, 31200" || got.describe("tenant-b") != "32000-32099" {
		t.Fatalf("parsed %v", got)
	}
	empty, err := ParsePublishedPortRanges("")
	if err != nil {
		t.Fatal(err)
	}
	spec := publishingSpec(31000)
	if _, denied := empty.disallowed("tenant-a", &spec); !denied {
		t.Fatal("no ranges configured allowed a published port")
	}
	for _, bad := range []string{
		"31000-31099",                         // no namespace
		"=31000",                              // empty namespace
		"tenant-a=0",                          // below 1
		"tenant-a=65536",                      // above 65535
		"tenant-a=31099-31000",                // reversed
		"tenant-a=x",                          // not a number
		"tenant-a=31000-31099,tenant-b=31050", // shared across namespaces
		"*=31000-31099,tenant-b=31050",        // every namespace's range overlaps one namespace's
	} {
		if _, err := ParsePublishedPortRanges(bad); err == nil {
			t.Errorf("%q parsed", bad)
		}
	}
	// One namespace may list overlapping ranges of its own.
	if _, err := ParsePublishedPortRanges("tenant-a=31000-31099,tenant-a=31050"); err != nil {
		t.Errorf("overlap within a namespace: %v", err)
	}
}

func TestPublishedPortRangesDisallowed(t *testing.T) {
	ranges, err := ParsePublishedPortRanges("tenant-a=31000-31009")
	if err != nil {
		t.Fatal(err)
	}
	inside, outside, none := publishingSpec(31000, 31009), publishingSpec(31005, 31010), runtimev1alpha1.WorkloadSpec{}
	if _, denied := ranges.disallowed("tenant-a", &inside); denied {
		t.Error("refused ports inside the namespace's range")
	}
	if port, denied := ranges.disallowed("tenant-a", &outside); !denied || port != 31010 {
		t.Errorf("disallowed = %d, %v; want 31010", port, denied)
	}
	if _, denied := ranges.disallowed("tenant-b", &inside); !denied {
		t.Error("an unlisted namespace may publish")
	}
	if _, denied := ranges.disallowed("tenant-b", &none); denied {
		t.Error("refused a Workload that publishes nothing")
	}
	if _, denied := PublishedPortRanges(nil).disallowed("tenant-b", &inside); !denied {
		t.Error("no ranges configured allowed a port")
	}
}

// Ranges under * are every namespace's, on top of a namespace's own.
func TestPublishedPortRangesAnyNamespace(t *testing.T) {
	ranges, err := ParsePublishedPortRanges("*=30000-30999,tenant-a=31000")
	if err != nil {
		t.Fatal(err)
	}
	shared, own := publishingSpec(30500), publishingSpec(30500, 31000)
	if _, denied := ranges.disallowed("tenant-b", &shared); denied {
		t.Error("an unlisted namespace may not publish a port granted to every namespace")
	}
	if _, denied := ranges.disallowed("tenant-a", &own); denied {
		t.Error("a namespace lost its own range or the shared one")
	}
	if _, denied := ranges.disallowed("tenant-b", &own); !denied {
		t.Error("another namespace may publish tenant-a's port")
	}
	if got := ranges.describe("tenant-a"); got != "31000, 30000-30999" {
		t.Errorf("describe = %q", got)
	}
}

// Host selection refuses a Workload publishing outside its namespace's
// ranges before it picks a host, so it never takes another tenant's port.
func TestHostSelectionRefusesAPortOutsideTheNamespaceRange(t *testing.T) {
	ranges, err := ParsePublishedPortRanges(otherTenant + "=31000")
	if err != nil {
		t.Fatal(err)
	}
	host := readyHost("free", otherTenant)
	r := &WorkloadReconciler{
		Client:              portSchedulingClient(t, host),
		OperatorNamespace:   testNamespace,
		AllowSharedHosts:    true,
		PublishedPortRanges: ranges,
	}
	workload := publishingWorkload(31000) // in testTenant, which has no range
	err = r.reconcileHostSelection(t.Context(), workload)
	if got := condition.ErrorConditionFor(runtimev1alpha1.WorkloadConditionHostSelection, err).Reason; got != reasonPublishedPortNotAllowed {
		t.Fatalf("reason = %q (%v), want %q", got, err, reasonPublishedPortNotAllowed)
	}
	if workload.Status.HostID != "" {
		t.Fatalf("placed on %s", workload.Status.HostID)
	}
	if !strings.Contains(err.Error(), "none") {
		t.Fatalf("refusal does not say the namespace may publish nothing: %v", err)
	}
}
