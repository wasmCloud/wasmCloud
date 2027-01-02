package runtime_operator_test

import (
	"maps"
	"slices"
	"testing"

	runtime_operator "go.wasmcloud.dev/runtime-operator/v2"
)

const tenantA = "tenant-a"

// An embedder outside this module builds the config from exported names only.
func TestPublishedPortRangesBuildableByEmbedders(t *testing.T) {
	parsed, err := runtime_operator.ParsePublishedPortRanges(" tenant-a=31000-31099, tenant-a=31200 ,*=30000")
	if err != nil {
		t.Fatal(err)
	}
	literal := runtime_operator.PublishedPortRanges{
		tenantA:                       {{First: 31000, Last: 31099}, {First: 31200, Last: 31200}},
		runtime_operator.AnyNamespace: {{First: 30000, Last: 30000}},
	}
	if !maps.EqualFunc(parsed, literal, slices.Equal) {
		t.Fatalf("parsed %v, want %v", parsed, literal)
	}
	cfg := runtime_operator.EmbeddedOperatorConfig{PublishedPortRanges: parsed}
	if got := cfg.PublishedPortRanges["tenant-a"][1].String(); got != "31200" {
		t.Fatalf("String() = %q", got)
	}
}

func TestParsePublishedPortRangesEmpty(t *testing.T) {
	for _, s := range []string{"", "  "} {
		got, err := runtime_operator.ParsePublishedPortRanges(s)
		if err != nil || got == nil || len(got) != 0 {
			t.Errorf("%q: got %v, %v; want an empty, non-nil map", s, got, err)
		}
	}
}

func TestParsePublishedPortRangesErrors(t *testing.T) {
	for _, tc := range []struct{ in, want string }{
		{"tenant-a=31099-31000", `published port range "tenant-a=31099-31000": first port 31099 is above last port 31000`},
		{"tenant-a=0", `published port range "tenant-a=0": "0" is not a port between 1 and 65535`},
		{"tenant-a=0-10", `published port range "tenant-a=0-10": "0" is not a port between 1 and 65535`},
		{"tenant-a=65536", `published port range "tenant-a=65536": "65536" is not a port between 1 and 65535`},
		{"tenant-a=x", `published port range "tenant-a=x": "x" is not a port between 1 and 65535`},
		{"31000-31099", `published port range "31000-31099": want namespace=first-last or namespace=port`},
		{"=31000", `published port range "=31000": want namespace=first-last or namespace=port`},
		{"tenant-a=31000,", `published port range "": want namespace=first-last or namespace=port`},
		{
			"tenant-a=31000-31099,tenant-b=31050",
			"published port range 31050 for namespace tenant-b overlaps 31000-31099 for namespace tenant-a",
		},
		{
			"*=31000-31099,tenant-b=31050",
			"published port range 31050 for namespace tenant-b overlaps 31000-31099 for namespace *",
		},
	} {
		got, err := runtime_operator.ParsePublishedPortRanges(tc.in)
		if err == nil {
			t.Errorf("%q parsed as %v", tc.in, got)
			continue
		}
		if err.Error() != tc.want {
			t.Errorf("%q: error %q, want %q", tc.in, err, tc.want)
		}
	}
}

func TestPublishedPortRangesValidate(t *testing.T) {
	parsed, err := runtime_operator.ParsePublishedPortRanges("tenant-a=31000-31099,tenant-a=31050,*=30000-30999")
	if err != nil {
		t.Fatal(err)
	}
	for _, ok := range []runtime_operator.PublishedPortRanges{nil, {}, parsed} {
		if err := ok.Validate(); err != nil {
			t.Errorf("%v: %v", ok, err)
		}
	}
	for _, tc := range []struct {
		ranges runtime_operator.PublishedPortRanges
		want   string
	}{
		{
			runtime_operator.PublishedPortRanges{"": {{First: 31000, Last: 31000}}},
			"published port ranges name an empty namespace",
		},
		{
			runtime_operator.PublishedPortRanges{tenantA: {{First: 0, Last: 10}}},
			"published port range 0-10 for namespace tenant-a: want ports between 1 and 65535, first at most last",
		},
		{
			runtime_operator.PublishedPortRanges{tenantA: {{First: 31000, Last: 65536}}},
			"published port range 31000-65536 for namespace tenant-a: want ports between 1 and 65535, first at most last",
		},
		{
			runtime_operator.PublishedPortRanges{tenantA: {{First: 31099, Last: 31000}}},
			"published port range 31099-31000 for namespace tenant-a: want ports between 1 and 65535, first at most last",
		},
		{
			runtime_operator.PublishedPortRanges{
				tenantA:    {{First: 31000, Last: 31099}},
				"tenant-b": {{First: 31050, Last: 31050}},
			},
			"published port range 31050 for namespace tenant-b overlaps 31000-31099 for namespace tenant-a",
		},
		{
			runtime_operator.PublishedPortRanges{
				tenantA:                       {{First: 30500, Last: 30500}},
				runtime_operator.AnyNamespace: {{First: 30000, Last: 30999}},
			},
			"published port range 30500 for namespace tenant-a overlaps 30000-30999 for namespace *",
		},
	} {
		if err := tc.ranges.Validate(); err == nil || err.Error() != tc.want {
			t.Errorf("%v: error %v, want %q", tc.ranges, err, tc.want)
		}
	}
}
