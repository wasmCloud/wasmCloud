package runtime

import (
	"errors"
	"fmt"
	"maps"
	"slices"
	"strconv"
	"strings"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
)

// PortRange is an inclusive range of TCP ports.
type PortRange struct {
	First, Last int32
}

func (p PortRange) contains(port int32) bool {
	return port >= p.First && port <= p.Last
}

func (p PortRange) overlaps(o PortRange) bool {
	return p.First <= o.Last && o.First <= p.Last
}

func (p PortRange) String() string {
	if p.First == p.Last {
		return strconv.Itoa(int(p.First))
	}
	return fmt.Sprintf("%d-%d", p.First, p.Last)
}

// PublishedPortRanges maps a namespace to the real ports its Workloads may
// publish. A host publishes a port for one Workload at a time whatever its
// namespace, so on shared hosts whoever publishes a port first holds it.
// Giving each tenant its own ranges stops one tenant from taking, or
// waiting for, a port another tenant serves on.
//
// A namespace that is not listed may publish no port, so an empty map
// allows none. The key AnyNamespace grants its ranges to every namespace,
// for a cluster without tenants to keep apart.
type PublishedPortRanges map[string][]PortRange

// AnyNamespace is the PublishedPortRanges key whose ranges every namespace
// may publish.
const AnyNamespace = "*"

// ParsePublishedPortRanges reads a comma-separated list of
// namespace=first-last or namespace=port entries; a namespace may appear
// more than once, and the namespace * grants its ranges to every namespace.
// Two keys may not share a port, so * cannot overlap a named namespace. An
// empty string allows no namespace any port.
func ParsePublishedPortRanges(s string) (PublishedPortRanges, error) {
	s = strings.TrimSpace(s)
	if s == "" {
		return PublishedPortRanges{}, nil
	}
	ranges := PublishedPortRanges{}
	for entry := range strings.SplitSeq(s, ",") {
		entry = strings.TrimSpace(entry)
		namespace, spec, ok := strings.Cut(entry, "=")
		namespace = strings.TrimSpace(namespace)
		if !ok || namespace == "" {
			return nil, fmt.Errorf("published port range %q: want namespace=first-last or namespace=port", entry)
		}
		r, err := parsePortRange(strings.TrimSpace(spec))
		if err != nil {
			return nil, fmt.Errorf("published port range %q: %w", entry, err)
		}
		for other, theirs := range ranges {
			if other == namespace {
				continue
			}
			for _, o := range theirs {
				if r.overlaps(o) {
					return nil, overlapError(r, namespace, o, other)
				}
			}
		}
		ranges[namespace] = append(ranges[namespace], r)
	}
	return ranges, nil
}

// Validate applies the rules ParsePublishedPortRanges enforces to ranges
// built some other way: each namespace is named, each range runs from 1 to
// 65535 with First at most Last, and no two namespaces share a port.
func (p PublishedPortRanges) Validate() error {
	namespaces := slices.Sorted(maps.Keys(p))
	for i, namespace := range namespaces {
		if namespace == "" {
			return errors.New("published port ranges name an empty namespace")
		}
		for _, r := range p[namespace] {
			if r.First < 1 || r.Last > 65535 || r.First > r.Last {
				return fmt.Errorf("published port range %d-%d for namespace %s: want ports between 1 and 65535, first at most last",
					r.First, r.Last, namespace)
			}
			for _, other := range namespaces[:i] {
				for _, o := range p[other] {
					if r.overlaps(o) {
						return overlapError(r, namespace, o, other)
					}
				}
			}
		}
	}
	return nil
}

func overlapError(r PortRange, namespace string, o PortRange, other string) error {
	return fmt.Errorf("published port range %s for namespace %s overlaps %s for namespace %s", r, namespace, o, other)
}

func parsePortRange(s string) (PortRange, error) {
	first, last, isRange := strings.Cut(s, "-")
	lo, err := parsePort(first)
	if err != nil {
		return PortRange{}, err
	}
	hi := lo
	if isRange {
		if hi, err = parsePort(last); err != nil {
			return PortRange{}, err
		}
	}
	if lo > hi {
		return PortRange{}, fmt.Errorf("first port %d is above last port %d", lo, hi)
	}
	return PortRange{First: lo, Last: hi}, nil
}

func parsePort(s string) (int32, error) {
	n, err := strconv.ParseInt(strings.TrimSpace(s), 10, 32)
	if err != nil || n < 1 || n > 65535 {
		return 0, fmt.Errorf("%q is not a port between 1 and 65535", s)
	}
	return int32(n), nil
}

// disallowed reports a port spec publishes that namespace may not.
func (p PublishedPortRanges) disallowed(namespace string, spec *runtimev1alpha1.WorkloadSpec) (int32, bool) {
	allowed := p.allowed(namespace)
	for _, port := range publishedPorts(spec) {
		if !slices.ContainsFunc(allowed, func(r PortRange) bool { return r.contains(port) }) {
			return port, true
		}
	}
	return 0, false
}

// describe lists the ranges namespace may publish, for a refusal.
func (p PublishedPortRanges) describe(namespace string) string {
	allowed := p.allowed(namespace)
	if len(allowed) == 0 {
		return "none"
	}
	parts := make([]string, 0, len(allowed))
	for _, r := range allowed {
		parts = append(parts, r.String())
	}
	return strings.Join(parts, ", ")
}

// allowed is the ranges namespace may publish: its own and every namespace's.
func (p PublishedPortRanges) allowed(namespace string) []PortRange {
	if namespace == AnyNamespace {
		return p[AnyNamespace]
	}
	return append(slices.Clip(p[namespace]), p[AnyNamespace]...)
}
