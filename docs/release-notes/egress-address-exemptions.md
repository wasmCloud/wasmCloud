# Egress address exemptions and a separate metadata check (behavior change)

The host's egress address policy can now open one range without opening the rest.

## What changed

- **`--allow-egress-cidr <CIDR>`** exempts a range from `--deny-special-ranges` and `--deny-private-ranges`.
  It is repeatable, takes a comma-separated list, and reads `WASH_ALLOW_EGRESS_CIDR`.
  The chart sets it with `networking.allowEgressCidrs` on a `runtime.hostGroups` entry.
  An exemption cannot cover loopback, the unspecified address, or every address (`/0`); the host refuses to start with one.
- **Cloud metadata has its own check.** `169.254.169.254`, `fd00:ec2::254`, `168.63.129.16` and `100.100.100.200` stay refused unless the host sets `--allow-metadata-egress` (chart: `networking.allowMetadataEgress`).
  No exemption opens them.
- **Refusals name the range and the fix.** The host logs each refused address once a minute at most, with the range it fell in and the flag that would permit it.
  Native plugin and plugin TLS errors carry the same explanation.

Workloads still need an `allowedHosts` entry for every destination. These settings only decide which addresses an allowed destination may resolve to.

## Behavior change: `--deny-special-ranges=false` no longer opens metadata

A host running with `--deny-special-ranges=false` refuses cloud metadata after upgrading.
If a workload needs metadata, add `--allow-metadata-egress`. If the flag was set to reach one destination in a special range, replace it with an exemption for that range:

```sh
wash host --allow-egress-cidr 240.10.0.0/16
```

`169.254.169.254` is also link-local, so reaching it needs both `--allow-metadata-egress` and either `--deny-special-ranges=false` or an exemption covering it.

## Behavior change: raw sockets refuse host-owned ports

A port the host or a host component plugin holds on a real address (a plugin's `bind`, a published workload port, the HTTP ingress on a wildcard address) is now refused to workload raw sockets, as `wasi:http` already refused it.
This holds whatever `allowedHosts` grants and whatever range an exemption opens, so exempting a plugin's subnet does not open the plugin's own listener.
Other ports on the same address are unaffected.

## Metric labels

The `socket_policy.denied` and `socket_policy.would_deny` counters replace the `blocked_range` reason with `blocked_metadata`, `blocked_special` and `blocked_private`.
Update dashboards and alerts that match `blocked_range`.
