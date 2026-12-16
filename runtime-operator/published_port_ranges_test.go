package runtime_operator_test

import (
	"maps"
	"slices"
	"testing"

	runtime_operator "go.wasmcloud.dev/runtime-operator/v2"
)

// An embedder outside this module builds the config from exported names only.
func TestPublishedPortRangesBuildableByEmbedders(t *testing.T) {
	parsed, err := runtime_operator.ParsePublishedPortRanges(" tenant-a=31000-31099, tenant-a=31200 ,*=30000")
	if err != nil {
		t.Fatal(err)
	}
	literal := runtime_operator.PublishedPortRanges{
		"tenant-a":                    {{First: 31000, Last: 31099}, {First: 31200, Last: 31200}},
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
