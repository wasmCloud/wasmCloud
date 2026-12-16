package runtime_operator

import (
	runtime_controllers "go.wasmcloud.dev/runtime-operator/v2/internal/controller/runtime"
)

// PortRange is an inclusive range of TCP ports, First through Last.
type PortRange = runtime_controllers.PortRange

// PublishedPortRanges maps a namespace to the real ports its Workloads may
// publish. A namespace it does not list may publish no port, so an empty map
// allows none. The key AnyNamespace grants its ranges to every namespace.
// Build one with ParsePublishedPortRanges, or as a map literal of PortRange
// values; NewEmbeddedOperator does not check a literal, so its ranges must
// satisfy the rules ParsePublishedPortRanges enforces.
type PublishedPortRanges = runtime_controllers.PublishedPortRanges

// AnyNamespace is the PublishedPortRanges key whose ranges every namespace
// may publish.
const AnyNamespace = runtime_controllers.AnyNamespace

// ParsePublishedPortRanges reads the -published-port-ranges flag syntax: a
// comma-separated list of namespace=first-last or namespace=port entries.
// Ports run from 1 to 65535 and first may not exceed last. A namespace may
// appear more than once, but two namespaces may not share a port, so * cannot
// overlap a named namespace. An empty string allows no namespace any port.
func ParsePublishedPortRanges(s string) (PublishedPortRanges, error) {
	return runtime_controllers.ParsePublishedPortRanges(s)
}
