package v1alpha1

import "testing"

func TestHostInterfaceHasInterface(t *testing.T) {
	iface := HostInterface{Interfaces: []string{"store", "atomics"}}
	for name, want := range map[string]bool{"store": true, "atomics": true, "batch": false, "": false} {
		if got := iface.HasInterface(name); got != want {
			t.Errorf("HasInterface(%q) = %v, want %v", name, got, want)
		}
	}
}
