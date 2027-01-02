package v1alpha1

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/google/cel-go/cel"
	"github.com/google/cel-go/ext"
	"gopkg.in/yaml.v3"
)

// unnamedHostInterfaceRule extracts the "at most one unnamed" CEL rule from
// the generated Workload CRD, so the test exercises the exact expression the
// apiserver evaluates at admission.
func unnamedHostInterfaceRule(t *testing.T) string {
	t.Helper()

	path := filepath.Join("..", "..", "..", "config", "crd", "bases",
		"runtime.wasmcloud.dev_workloads.yaml")
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read CRD: %v", err)
	}

	var doc yaml.Node
	if err := yaml.Unmarshal(raw, &doc); err != nil {
		t.Fatalf("parse CRD: %v", err)
	}

	var rule string
	var walk func(n *yaml.Node)
	walk = func(n *yaml.Node) {
		if n.Kind == yaml.MappingNode {
			for i := 0; i+1 < len(n.Content); i += 2 {
				key, val := n.Content[i].Value, n.Content[i+1].Value
				if key == "message" && strings.Contains(val, "at most one unnamed") {
					for j := 0; j+1 < len(n.Content); j += 2 {
						if n.Content[j].Value == "rule" {
							rule = n.Content[j+1].Value
						}
					}
				}
			}
		}
		for _, child := range n.Content {
			walk(child)
		}
	}
	walk(&doc)

	if rule == "" {
		t.Fatal("unnamed hostInterface CEL rule not found in CRD")
	}
	return rule
}

func TestUnnamedHostInterfaceCELRule(t *testing.T) {
	env, err := cel.NewEnv(
		cel.Variable("self", cel.ListType(cel.MapType(cel.StringType, cel.DynType))),
		ext.Strings(),
	)
	if err != nil {
		t.Fatalf("cel env: %v", err)
	}

	ast, iss := env.Compile(unnamedHostInterfaceRule(t))
	if iss.Err() != nil {
		t.Fatalf("compile rule: %v", iss.Err())
	}
	program, err := env.Program(ast)
	if err != nil {
		t.Fatalf("program: %v", err)
	}

	entry := func(name, version string) map[string]any {
		e := map[string]any{
			"__namespace__": "wasi",
			"__package__":   "http",
			"interfaces":    []any{"handler"},
		}
		if name != "" {
			e["name"] = name
		}
		if version != "" {
			e["version"] = version
		}
		return e
	}

	cases := []struct {
		name string
		self []map[string]any
		want bool
	}{
		{"single unnamed", []map[string]any{entry("", "0.2.0")}, true},
		// The #5467 reproducer: semver-incompatible versions are distinct
		// interfaces and may both be unnamed.
		{"incompatible versions coexist", []map[string]any{entry("", "0.3.0"), entry("", "0.2.0")}, true},
		{"incompatible majors coexist", []map[string]any{entry("", "1.2.0"), entry("", "2.0.0")}, true},
		{"incompatible patch-only coexist", []map[string]any{entry("", "0.0.1"), entry("", "0.0.2")}, true},
		{"prerelease and release coexist", []map[string]any{entry("", "0.2.0-draft"), entry("", "0.2.0")}, true},
		// Compatible versions are one interface, so two unnamed entries stay
		// ambiguous and must be rejected, matching canonVersion.
		{"compatible versions rejected", []map[string]any{entry("", "0.2.1"), entry("", "0.2.6")}, false},
		{"compatible majors rejected", []map[string]any{entry("", "1.2.0"), entry("", "1.9.0")}, false},
		{"same version rejected", []map[string]any{entry("", "0.2.0"), entry("", "0.2.0")}, false},
		{"unversioned pair rejected", []map[string]any{entry("", ""), entry("", "")}, false},
		{"unversioned and versioned coexist", []map[string]any{entry("", ""), entry("", "0.2.0")}, true},
		{"named entries unaffected", []map[string]any{entry("a", "0.2.0"), entry("b", "0.2.0"), entry("", "0.2.0")}, true},
		{"same prerelease ignoring build rejected", []map[string]any{entry("", "0.2.0-draft+build1"), entry("", "0.2.0-draft")}, false},
		{"partial and full compatible rejected", []map[string]any{entry("", "0.2"), entry("", "0.2.6")}, false},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			out, _, err := program.Eval(map[string]any{"self": tc.self})
			if err != nil {
				t.Fatalf("eval: %v", err)
			}
			if got := out.Value().(bool); got != tc.want {
				t.Errorf("rule = %v, want %v", got, tc.want)
			}
		})
	}
}
