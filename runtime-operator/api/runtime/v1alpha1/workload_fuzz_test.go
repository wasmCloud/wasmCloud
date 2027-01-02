package v1alpha1

import (
	"encoding/json"
	"testing"
)

// FuzzWorkloadSpecJSON verifies that unmarshaling arbitrary bytes into
// WorkloadSpec never panics, and that any successfully-decoded spec keeps its
// Hash across a trip through encoding/json. A deployment rolls its workloads
// when that hash changes, so a field that decoded differently the second time
// would roll them with nothing changed. What the API server itself does to a
// stored spec, such as defaulting and pruning, is not exercised here.
func FuzzWorkloadSpecJSON(f *testing.F) {
	f.Add([]byte(`{"environment":"dev","components":[{"name":"c","image":"nginx"}]}`))
	f.Add([]byte(`{}`))
	f.Add([]byte(`null`))
	f.Add([]byte(`{"hostInterfaces":[{"namespace":"wasi","package":"http","interfaces":["incoming-handler"]}]}`))
	f.Add([]byte(`{"volumes":[{"name":"tmp","ephemeral":{}}]}`))

	f.Fuzz(func(t *testing.T, specJSON []byte) {
		spec := &WorkloadSpec{}
		if err := json.Unmarshal(specJSON, spec); err != nil {
			return // malformed JSON is expected and fine
		}

		stored, err := json.Marshal(spec)
		if err != nil {
			t.Fatalf("marshal a decoded spec: %v", err)
		}
		reread := &WorkloadSpec{}
		if err := json.Unmarshal(stored, reread); err != nil {
			t.Fatalf("unmarshal a marshaled spec: %v", err)
		}

		before := WorkloadReplicaTemplate{Spec: *spec}
		after := WorkloadReplicaTemplate{Spec: *reread}
		if before.Hash() != after.Hash() {
			t.Errorf("Hash changed across a JSON round trip of %s", stored)
		}
	})
}
