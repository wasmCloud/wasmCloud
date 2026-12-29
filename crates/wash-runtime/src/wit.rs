//! WebAssembly Interface Types (WIT) support for wasmcloud.
//!
//! This module provides types and utilities for working with WIT interface
//! specifications. WIT is used to describe the capabilities that components
//! require and that plugins provide.
//!
//! # Key Types
//!
//! - [`WitWorld`] - A collection of imports and exports representing a WIT world
//! - [`WitInterface`] - A specific interface specification with namespace, package, and version
//!
//! # Interface Matching
//!
//! The [`WitInterface::contains`] method is used to determine if one interface
//! specification can satisfy another. This is crucial for matching component
//! requirements with plugin capabilities.

mod config;

pub use config::{Config, ConfigStr, ConfigValue};

use std::{collections::HashSet, fmt::Display, hash::DefaultHasher};

use serde::{Deserialize, Serialize};

/// A collection of WIT interfaces representing a world definition.
///
/// A WIT world describes the imports and exports that a component or
/// plugin provides. This is used for capability matching between
/// workloads and plugins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WitWorld {
    /// The interfaces that this world imports (requires from the host)
    pub imports: HashSet<WitInterface>,
    /// The interfaces that this world exports (provides to the host)
    pub exports: HashSet<WitInterface>,
}

impl WitWorld {
    /// This function checks if the world includes a specific interface. This is
    /// slightly different than checking directly against the imports or exports
    /// because it takes into account the possibility of interface nesting and
    /// versioning. See [`WitInterface::contains`] for more details.
    pub fn includes(&self, interface: &WitInterface) -> bool {
        self.imports.iter().any(|i| i.contains(interface))
            || self.exports.iter().any(|e| e.contains(interface))
    }

    /// Whether this world imports or exports anything of `interface`'s package
    /// at a compatible version.
    fn mentions_package(&self, interface: &WitInterface) -> bool {
        self.imports.iter().any(|im| interface.same_package(im))
            || self.exports.iter().any(|ex| interface.same_package(ex))
    }

    /// Whether this world *uses* `interface` — imports or exports at least one
    /// of the interfaces the entry names.
    ///
    /// The question a workload item asks of a host interface entry. One entry
    /// is shared by every item, and a manifest may give a package only one
    /// unnamed entry, so an entry names what the workload *collectively* uses
    /// and an item that uses a subset of it still needs the plugin serving it.
    ///
    /// The provider side asks [`WitWorld::includes_bidirectional`] instead: a
    /// plugin that serves part of an entry must not claim it, or the rest is
    /// left bound by nobody.
    pub fn uses(&self, interface: &WitInterface) -> bool {
        // An entry naming no interface stands for its whole package, so a world
        // uses it by using the package at all — never by saying nothing about
        // it, which would make such an entry everyone's.
        if interface.interfaces.is_empty() {
            return self.mentions_package(interface);
        }
        interface.interfaces.iter().any(|i| {
            self.imports
                .iter()
                .any(|im| interface.same_package(im) && im.interfaces.contains(i))
                || self
                    .exports
                    .iter()
                    .any(|ex| interface.same_package(ex) && ex.interfaces.contains(i))
        })
    }

    /// This function checks if the world includes a specific interface. This is
    /// different than [`WitWorld::includes`] because it considers that in one
    /// [`WitInterface`] there may be both imports and exports.
    ///
    /// Every interface the entry names has to be covered. Asked of a plugin's
    /// world, that is "can this plugin serve the whole entry"; asked of a
    /// workload item's world it is too strict — see [`WitWorld::uses`].
    pub fn includes_bidirectional(&self, interface: &WitInterface) -> bool {
        // Each requested interface must be covered by *some* import or export of
        // the same package (see [`WitInterface::same_package`]). The label/name
        // is intentionally ignored for checking "does the world use this
        // namespace:package interface", and label routing is resolved later
        // during plugin binding. A package can spread its interfaces across
        // multiple entries (e.g. `wasmcloud:postgres` imports `types` unnamed and
        // `query` under several labels), so check every entry per interface
        // rather than binding to the first package match.
        //
        // An entry naming no interface still has to be a package this world
        // knows: covering everything vacuously would match every plugin, and
        // the first by id would claim a package it does not serve.
        if interface.interfaces.is_empty() {
            return self.mentions_package(interface);
        }
        interface.interfaces.iter().all(|i| {
            self.imports
                .iter()
                .any(|im| interface.same_package(im) && im.interfaces.contains(i))
                || self
                    .exports
                    .iter()
                    .any(|ex| interface.same_package(ex) && ex.interfaces.contains(i))
        })
    }

    /// Whether this world *provides* `interface` — covers every one of its
    /// interfaces from this world's own imports.
    ///
    /// A plugin's world states what it provides in `imports`, by the convention
    /// [`crate::plugin::HostPlugin::world`] follows: a plugin declaring
    /// `wasi:keyvalue/store` there is offering to serve it. Its `exports` mean
    /// the opposite direction — an interface the plugin *calls* on a workload,
    /// as `wasmcloud:messaging` does with `handler`.
    ///
    /// [`WitWorld::includes_bidirectional`] deliberately ignores that
    /// distinction, because a workload satisfies an interface by importing or
    /// exporting it. Asking whether a *provider* exists is the opposite
    /// question, and answering it with the bidirectional check would count a
    /// plugin's own outbound calls as though it served them.
    pub fn provides(&self, interface: &WitInterface) -> bool {
        interface.interfaces.iter().all(|i| {
            self.imports
                .iter()
                .any(|im| interface.same_package(im) && im.interfaces.contains(i))
        })
    }

    /// Checks if a guest world (imports) can be satisfied by a host world (exports).
    ///
    /// A host world satisfies a guest world if all interfaces required by the guest
    /// are provided by the host, considering interface containment (subset/superset)
    /// and ignoring any additional interfaces or versions in the host.
    ///
    /// # Arguments
    /// * `guest` - The guest world to check
    ///
    /// # Returns
    /// `true` if the host world (self) provides all interfaces required by the guest world
    /// through direct exports or through superset relationships.
    pub fn satisfies(&self, guest: &WitWorld) -> bool {
        // For each interface that the guest imports, find a matching export in the host
        for required in &guest.imports {
            // Check if there's a direct match or a superset match
            let matched: Vec<_> = self
                .exports
                .iter()
                .filter(|provided| provided.contains(required))
                .collect();

            // If no matches found, guest cannot be satisfied
            if matched.is_empty() {
                return false;
            }

            // If there's more than one match, we need to ensure it's not a version conflict
            if matched.len() > 1 {
                // All matched exports must have the same version (if versioned)
                let versions: HashSet<_> =
                    matched.iter().filter_map(|m| m.version.as_ref()).collect();
                if versions.len() > 1 {
                    return false; // Conflicting versions
                }
            }
        }

        true
    }
}

/// Represents a WIT interface specification with namespace, package, and optional version.
///
/// A `WitInterface` identifies a specific set of interfaces from a WIT package.
/// It follows the format: `namespace:package/interface1,interface2@version`
/// where interfaces and version are optional.
///
/// # Examples
/// - `wasi:http` - Just namespace and package
/// - `wasi:http/incoming-handler` - With a single interface
/// - `wasi:http/incoming-handler,outgoing-handler@0.2.0` - Multiple interfaces with version
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WitInterface {
    /// The namespace of the interface (e.g., "wasi")
    pub namespace: String,
    /// The package name (e.g., "http", "blobstore")
    pub package: String,
    /// The specific interfaces within the package (e.g., "incoming-handler", "types")
    pub interfaces: HashSet<String>,
    /// Optional semantic version for the interface
    #[serde(default)]
    pub version: Option<semver::Version>,
    /// Additional configuration parameters for this interface. Defaulted: an
    /// entry bound under an operator-declared binding configures nothing here.
    #[serde(default)]
    pub config: Config,
    /// Optional name identifying this specific instance when multiple entries
    /// of the same namespace:package exist. Three meanings, all routing keys:
    /// the `identifier` a multiplexing plugin opens with (store::open, etc.);
    /// the binding name an operator declares under a `host.plugins` entry; and,
    /// for an intra-workload import, the `name` of the component in the same
    /// workload that serves it.
    ///
    /// When a name means more than one of those at once, the host wins: a name
    /// declared on a `hostInterfaces` entry is served by the host even if a
    /// component in the workload carries it too.
    #[serde(default)]
    pub name: Option<String>,
}

/// Config keys, never config values: see [`Config`].
impl std::fmt::Debug for WitInterface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WitInterface")
            .field("namespace", &self.namespace)
            .field("package", &self.package)
            .field("interfaces", &self.interfaces)
            .field("version", &self.version)
            .field("name", &self.name)
            .field("config", &self.config)
            .finish()
    }
}

impl WitInterface {
    /// Returns the instance name of this WitInterface, aka the namespace:package@version
    /// identifier without the interfaces or config. When a name is present, it is
    /// included as namespace:package/name@version.
    pub fn instance(&self) -> String {
        let base = match &self.name {
            Some(name) => format!("{}:{}/{name}", self.namespace, self.package),
            None => format!("{}:{}", self.namespace, self.package),
        };
        if let Some(v) = &self.version {
            format!("{base}@{v}")
        } else {
            base
        }
    }

    /// Merges another WitInterface into this one, returning a boolean
    /// indicating whether the namespace, package, name, and exact version matched.
    pub fn merge(&mut self, other: &WitInterface) -> bool {
        if self.namespace != other.namespace
            || self.package != other.package
            || self.name != other.name
            || self.version != other.version
        {
            return false;
        }

        self.interfaces.extend(other.interfaces.clone());
        self.config.extend(other.config.clone());
        true
    }

    /// Returns `true` if `other` belongs to the same `namespace:package` at a
    /// compatible version. Compatibility follows the Component Model's semver
    /// rule: versions share a major, and `0.x` versions also share a minor. If
    /// either omits a version, any version is considered compatible.
    pub fn same_package(&self, other: &WitInterface) -> bool {
        if self.namespace != other.namespace || self.package != other.package {
            return false;
        }
        versions_compatible(self.version.as_ref(), other.version.as_ref())
    }

    /// Checks if this interface contains (is a superset of) another interface.
    ///
    /// This method is used to determine if a plugin or component that provides
    /// this interface can satisfy a requirement for the other interface.
    ///
    /// # Arguments
    /// * `other` - The interface to check against
    ///
    /// # Returns
    /// `true` if:
    /// - The namespace and package match at a compatible version (see
    ///   [`WitInterface::same_package`])
    /// - If both interfaces specify a name, they match
    /// - The other's interfaces are a subset of this interface's interfaces
    pub fn contains(&self, other: &WitInterface) -> bool {
        if !self.same_package(other) {
            return false;
        }

        // If both interfaces specify a name, they must match
        if let Some(n) = &self.name
            && let Some(on) = &other.name
            && n != on
        {
            return false;
        }

        self.interfaces.is_superset(&other.interfaces)
    }

    /// Whether this is a WASI base package the host links itself, at a version
    /// compatible with one it links.
    pub fn is_host_builtin(&self) -> bool {
        self.namespace == "wasi"
            && WASI_BASE_PACKAGES.contains(&self.package.as_str())
            && wasi_base_versions(&self.package)
                .iter()
                .any(|v| versions_compatible(self.version.as_ref(), Some(v)))
    }

    /// Returns `true` if this interface is an incoming `wasi:http` handler.
    ///
    /// This recognises both the WASI P2 `incoming-handler` interface and the
    /// unified WASI P3 `handler` interface, so HTTP entrypoints are detected
    /// regardless of which WASI version a component targets.
    pub fn is_incoming_http_handler(&self) -> bool {
        self.namespace == "wasi"
            && self.package == "http"
            && (self.interfaces.contains("incoming-handler") || self.interfaces.contains("handler"))
    }

    /// Returns `true` if this interface is `wasi:cli/run` — the one interface of
    /// `wasi:cli` the WASI base does not serve, since a component exports `run`
    /// rather than importing it from the host.
    pub fn is_cli_run(&self) -> bool {
        self.namespace == "wasi" && self.package == "cli" && self.interfaces.contains("run")
    }
}

/// Whether two interface versions resolve to one another under the Component
/// Model's semver rule; an unversioned side matches anything.
///
/// Versions match when equal or when they share a canonical version. A
/// prerelease or `0.0.x` version has no canonical version.
pub(crate) fn versions_compatible(
    a: Option<&semver::Version>,
    b: Option<&semver::Version>,
) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            (a.major, a.minor, a.patch, &a.pre) == (b.major, b.minor, b.patch, &b.pre)
                || canonical_version(a).is_some_and(|c| Some(c) == canonical_version(b))
        }
        _ => true,
    }
}

/// The `(major, minor)` prefix compatible versions share, matching wasmtime's
/// `alternate_lookup_key`. The minor is only significant for `0.x`.
fn canonical_version(v: &semver::Version) -> Option<(u64, u64)> {
    match (v.major, v.minor) {
        _ if !v.pre.is_empty() => None,
        (0, 0) => None,
        (0, minor) => Some((0, minor)),
        (major, _) => Some((major, 0)),
    }
}

/// WASI packages the host links into every component and plugin store.
///
/// `tls` is listed whenever the `wasi-tls` feature is built in, but an engine
/// links it only when
/// [`EngineBuilder::with_wasi_tls`](crate::engine::EngineBuilder::with_wasi_tls)
/// turns it on. On an engine with it off, a `wasi:tls` entry still counts as
/// host-served here; a component importing it is left unlinked, and a host
/// component plugin importing it is refused when it loads.
pub(crate) const WASI_BASE_PACKAGES: &[&str] = &[
    "io",
    "filesystem",
    "clocks",
    "random",
    "cli",
    "sockets",
    "http",
    #[cfg(feature = "wasi-tls")]
    "tls",
];

/// Versions of a [`WASI_BASE_PACKAGES`] package the host links. Anything
/// compatible with one of them resolves against it. WASI 0.3 folded `wasi:io`
/// into the component model, so it has no 0.3 release.
fn wasi_base_versions(package: &str) -> &'static [semver::Version] {
    const P2: &[semver::Version] = &[semver::Version::new(0, 2, 0)];
    const P2_AND_P3: &[semver::Version] =
        &[semver::Version::new(0, 2, 0), semver::Version::new(0, 3, 0)];
    #[cfg(feature = "wasi-tls")]
    #[expect(
        clippy::expect_used,
        reason = "the linked TLS version is a valid constant"
    )]
    static TLS: std::sync::LazyLock<[semver::Version; 1]> = std::sync::LazyLock::new(|| {
        [semver::Version::parse("0.3.0-draft").expect("valid linked TLS version")]
    });
    match package {
        "io" => P2,
        #[cfg(feature = "wasi-tls")]
        "tls" => TLS.as_ref(),
        _ => P2_AND_P3,
    }
}

impl Display for WitInterface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.namespace, self.package)?;
        if let Some(name) = &self.name {
            write!(f, " [{name}]")?;
        }
        if !self.interfaces.is_empty() {
            write!(f, "/")?;
            let interfaces: Vec<_> = self.interfaces.clone().into_iter().collect();
            write!(f, "{}", interfaces.join(","))?;
        }
        if let Some(v) = &self.version {
            write!(f, "@{v}")?;
        }
        Ok(())
    }
}

impl std::hash::Hash for WitInterface {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.namespace.hash(state);
        self.package.hash(state);
        self.name.hash(state);
        // HashSet has non-deterministic iteration order,
        // so we XOR individual hashes to produce an order-independent result.
        let mut interfaces_hash = 0u64;
        for iface in &self.interfaces {
            let mut h = DefaultHasher::new();
            iface.hash(&mut h);
            interfaces_hash ^= std::hash::Hasher::finish(&h);
        }
        interfaces_hash.hash(state);
        self.version.hash(state);
        // A secret hashes by key alone; equal configs still hash alike.
        for (k, v) in &self.config {
            k.hash(state);
            v.as_text().hash(state);
        }
    }
}

impl From<&str> for WitInterface {
    fn from(s: &str) -> Self {
        // Expected format: namespace:package/interface@version
        // Also supports for convenience: namespace:package/interface,interface2,interface3@version
        // interface and version are optional

        let (main, version) = match s.split_once('@') {
            Some((m, v)) => (m, Some(v)),
            None => (s, None),
        };
        let (namespace_package, interface) = match main.split_once('/') {
            Some((np, iface)) => (np, Some(iface)),
            None => (main, None),
        };
        let (namespace, package) = match namespace_package.split_once(':') {
            Some((ns, pkg)) => (ns, pkg),
            None => ("", namespace_package),
        };
        let interfaces = match interface {
            Some(iface) => iface
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            None => HashSet::new(),
        };
        let version = version.and_then(|v| semver::Version::parse(v).ok());

        WitInterface {
            namespace: namespace.to_string(),
            package: package.to_string(),
            interfaces,
            version,
            config: Config::new(),
            name: None,
        }
    }
}

impl From<String> for WitInterface {
    fn from(s: String) -> Self {
        WitInterface::from(s.as_str())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {

    /// `WitInterface` is `?`-logged on several bind paths, and after binding
    /// resolution its config carries the operator's resolved `secretFrom`
    /// material.
    #[test]
    fn debug_shows_config_keys_and_no_config_values() {
        let interface = WitInterface {
            namespace: "wasmcloud".to_string(),
            package: "nats".to_string(),
            interfaces: ["core".to_string()].into_iter().collect(),
            version: Some(semver::Version::new(0, 1, 0)),
            config: [
                ("creds", ConfigValue::from("SUPERSECRET")),
                (
                    "password",
                    crate::plugin::SecretValue::new("hunter2").into(),
                ),
            ]
            .into_iter()
            .collect::<Config>(),
            ..Default::default()
        };

        let rendered = format!("{interface:?}");
        assert!(!rendered.contains("SUPERSECRET"), "{rendered}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
        // Keys stay: which settings are present is the diagnostic value, and a
        // key name is not the secret.
        assert!(rendered.contains("creds"), "{rendered}");
        assert!(rendered.contains("password"), "{rendered}");
        assert!(rendered.contains("wasmcloud"), "{rendered}");
    }

    use super::*;
    use std::collections::HashSet;

    fn create_interface(namespace: &str, package: &str, interfaces: &[&str]) -> WitInterface {
        WitInterface {
            namespace: namespace.to_string(),
            package: package.to_string(),
            interfaces: interfaces.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn create_interface_with_version(
        namespace: &str,
        package: &str,
        interfaces: &[&str],
        version: &str,
    ) -> WitInterface {
        WitInterface {
            namespace: namespace.to_string(),
            package: package.to_string(),
            interfaces: interfaces.iter().map(|s| s.to_string()).collect(),
            version: Some(semver::Version::parse(version).unwrap()),
            ..Default::default()
        }
    }

    #[test]
    fn test_contains_basic() {
        let interface_a = create_interface("wasi", "logging", &["log", "error", "debug"]);
        let interface_b = create_interface("wasi", "logging", &["log", "error"]);
        let interface_c = create_interface("wasi", "logging", &["log", "trace"]);

        // interface_a contains interface_b (superset)
        assert!(interface_a.contains(&interface_b));
        // interface_b does not contain interface_a (not a superset)
        assert!(!interface_b.contains(&interface_a));
        // interface_a does not contain interface_c (not a superset - missing "trace")
        assert!(!interface_a.contains(&interface_c));
        // An interface contains itself
        assert!(interface_a.contains(&interface_a));
    }

    #[test]
    fn test_contains_namespace_and_package_matching() {
        // Different namespaces should not match
        let wit1 = WitInterface::from("wasi:blobstore");
        let wit2 = WitInterface::from("custom:blobstore");
        assert!(!wit1.contains(&wit2));

        // Different packages should not match
        let wit3 = WitInterface::from("wasi:blobstore");
        let wit4 = WitInterface::from("wasi:keyvalue");
        assert!(!wit3.contains(&wit4));

        // Same namespace and package should match
        let wit5 = WitInterface::from("wasi:blobstore");
        let wit6 = WitInterface::from("wasi:blobstore");
        assert!(wit5.contains(&wit6));

        // Empty namespace cases
        let wit7 = WitInterface::from("blobstore/types");
        let wit8 = WitInterface::from("blobstore/types");
        assert!(wit7.contains(&wit8));

        // Mixed empty namespace should not match
        let wit9 = WitInterface::from("wasi:blobstore/types");
        let wit10 = WitInterface::from("blobstore/types");
        assert!(!wit9.contains(&wit10));
    }

    #[test]
    fn test_contains_interface_subsets() {
        // Subset relationship
        let wit1 = WitInterface::from("wasi:blobstore/types,container,blobstore");
        let wit2 = WitInterface::from("wasi:blobstore/types,container");
        assert!(wit1.contains(&wit2));

        // Not a subset - wit2 has interfaces wit1 doesn't have
        let wit3 = WitInterface::from("wasi:blobstore/types");
        let wit4 = WitInterface::from("wasi:blobstore/types,container");
        assert!(!wit3.contains(&wit4));

        // Empty set is a subset of any set
        let wit5 = WitInterface::from("wasi:blobstore/types,container");
        let wit6 = WitInterface::from("wasi:blobstore");
        assert!(wit5.contains(&wit6));

        // Overlapping but not subset
        let wit7 = WitInterface::from("wasi:cli/stdin,stdout");
        let wit8 = WitInterface::from("wasi:cli/stdout,stderr");
        assert!(!wit7.contains(&wit8));

        // Single interface vs multiple
        let wit9 = WitInterface::from("wasi:cli/environment,exit,stdin,stdout");
        let wit10 = WitInterface::from("wasi:cli/environment");
        assert!(wit9.contains(&wit10));
    }

    #[test]
    fn test_contains_version_handling() {
        // Same versions should match
        let wit1 = WitInterface::from("wasi:blobstore/types@0.2.0");
        let wit2 = WitInterface::from("wasi:blobstore/types@0.2.0");
        assert!(wit1.contains(&wit2));

        // Different versions should not match
        let wit3 = WitInterface::from("wasi:blobstore/types@0.2.0");
        let wit4 = WitInterface::from("wasi:blobstore/types@0.3.0");
        assert!(!wit3.contains(&wit4));

        // wit1 has version, wit2 doesn't - still matches (wit2 is less restrictive)
        let wit5 = WitInterface::from("wasi:blobstore/types@0.2.0");
        let wit6 = WitInterface::from("wasi:blobstore/types");
        assert!(wit5.contains(&wit6));

        // wit1 has no version requirement, wit2 can have any version
        let wit7 = WitInterface::from("wasi:blobstore/types");
        let wit8 = WitInterface::from("wasi:blobstore/types@0.2.0");
        assert!(wit7.contains(&wit8));

        // Complex scenario with version
        let wit9 = WitInterface::from("wasi:http/types,incoming-handler,outgoing-handler@0.2.0");
        let wit10 = WitInterface::from("wasi:http/types,incoming-handler@0.2.0");
        assert!(wit9.contains(&wit10));
    }

    #[test]
    fn test_component_model_version_compatibility() {
        let interface = |version| WitInterface::from(format!("wasmcloud:nats/core@{version}"));

        assert!(interface("0.1.0").same_package(&interface("0.1.1")));
        assert!(!interface("0.1.0").same_package(&interface("0.2.0")));
        assert!(interface("1.2.0").same_package(&interface("1.9.0")));
        assert!(!interface("1.2.0").same_package(&interface("2.0.0")));
        assert!(!interface("0.1.0-draft").same_package(&interface("0.1.0")));
        assert!(interface("0.1.0-draft").same_package(&interface("0.1.0-draft")));
        assert!(!interface("0.1.0-draft").same_package(&interface("0.1.1-draft")));
        assert!(interface("0.0.1").same_package(&interface("0.0.1")));
        assert!(!interface("0.0.1").same_package(&interface("0.0.2")));
        assert!(interface("0.2.3").same_package(&interface("0.2.3+abc")));
    }

    #[test]
    fn wasi_builtins_match_any_compatible_version() {
        for builtin in [
            "wasi:random/random@0.2.2",
            "wasi:random/random@0.2.12",
            "wasi:random/random",
            "wasi:clocks/monotonic-clock@0.3.0",
            "wasi:http/types@0.2.6",
        ] {
            assert!(WitInterface::from(builtin).is_host_builtin(), "{builtin}");
        }
        for other in [
            "wasi:random/random@0.1.0",
            "wasi:random/random@0.4.0",
            "wasi:random/random@0.3.0-rc-2026-01-01",
            "wasi:io/streams@0.3.0",
            "wasi:keyvalue/store@0.2.0-draft",
            "wasmcloud:random/random@0.2.2",
        ] {
            assert!(!WitInterface::from(other).is_host_builtin(), "{other}");
        }
    }

    #[test]
    fn tls_builtin_matches_only_the_linked_draft_when_enabled() {
        for interface in [
            "wasi:tls/client@0.3.0-draft",
            "wasi:tls/types@0.3.0-draft",
            "wasi:tls/client",
        ] {
            assert_eq!(
                WitInterface::from(interface).is_host_builtin(),
                cfg!(feature = "wasi-tls"),
                "{interface}",
            );
        }
        for interface in [
            "wasi:tls/client@0.2.0-draft",
            "wasi:tls/client@0.3.0",
            "wasi:tls/client@0.3.1-draft",
            "wasi:tls/client@0.3.0-rc.1",
            "other:tls/client@0.3.0-draft",
        ] {
            assert!(
                !WitInterface::from(interface).is_host_builtin(),
                "{interface}"
            );
        }
    }

    #[test]
    fn test_contains_with_version() {
        let interface_a = create_interface_with_version("wasi", "http", &["handler"], "0.2.0");
        let interface_b = create_interface_with_version("wasi", "http", &["handler"], "0.2.0");
        let interface_c = create_interface_with_version("wasi", "http", &["handler"], "0.3.0");

        // Same versions should match
        assert!(interface_a.contains(&interface_b));
        // Different versions should not match
        assert!(!interface_a.contains(&interface_c));
    }

    #[test]
    fn test_is_incoming_http_handler() {
        // P2 incoming handler
        let p2 = WitInterface::from("wasi:http/incoming-handler");
        assert!(p2.is_incoming_http_handler());

        // Unified P3 handler, with and without version
        let p3 = WitInterface::from("wasi:http/handler");
        assert!(p3.is_incoming_http_handler());
        let p3_versioned = WitInterface::from("wasi:http/handler@0.3.0");
        assert!(p3_versioned.is_incoming_http_handler());

        // Outgoing-only is not an incoming handler
        let outgoing = WitInterface::from("wasi:http/outgoing-handler");
        assert!(!outgoing.is_incoming_http_handler());

        // Same interface name in a different package does not match
        let messaging = WitInterface::from("wasmcloud:messaging/handler");
        assert!(!messaging.is_incoming_http_handler());
        let other_ns = WitInterface::from("wasi:messaging/incoming-handler");
        assert!(!other_ns.is_incoming_http_handler());
    }

    #[test]
    fn test_contains_config_ignored() {
        // Config doesn't affect contains logic, only namespace, package, interfaces, and version matter
        let mut wit1 = WitInterface::from("wasi:blobstore/types");
        wit1.config.insert("key".to_string(), "value1".to_string());

        let mut wit2 = WitInterface::from("wasi:blobstore/types");
        wit2.config.insert("key".to_string(), "value2".to_string());

        // Config differences are ignored
        assert!(wit1.contains(&wit2));
    }

    #[test]
    fn test_world_includes() {
        let required_interface = create_interface("wasi", "keyvalue", &["get"]);
        let broader_interface = create_interface("wasi", "keyvalue", &["get", "set"]);
        let different_interface = create_interface("wasi", "logging", &["log"]);

        // World that imports the exact interface
        let world1 = WitWorld {
            imports: [required_interface.clone()].iter().cloned().collect(),
            exports: HashSet::new(),
        };
        assert!(world1.includes(&required_interface));

        // World that imports a broader interface
        let world2 = WitWorld {
            imports: [broader_interface.clone()].iter().cloned().collect(),
            exports: HashSet::new(),
        };
        assert!(world2.includes(&required_interface));
        assert!(!world1.includes(&broader_interface));

        // World that exports the interface
        let world3 = WitWorld {
            imports: HashSet::new(),
            exports: [broader_interface.clone()].iter().cloned().collect(),
        };
        assert!(world3.includes(&required_interface));

        // World with a non-matching interface
        let world4 = WitWorld {
            imports: [different_interface].iter().cloned().collect(),
            exports: HashSet::new(),
        };
        assert!(!world4.includes(&required_interface));
    }

    #[test]
    fn test_world_satisfies() {
        // Guest requires 'logging' and 'keyvalue-read'
        let guest_world = WitWorld {
            imports: [
                create_interface("wasi", "logging", &["log"]),
                create_interface("wasi", "keyvalue", &["get", "exists"]),
            ]
            .iter()
            .cloned()
            .collect(),
            exports: HashSet::new(),
        };

        // Host that provides exactly what's needed
        let host_world_exact = WitWorld {
            imports: HashSet::new(),
            exports: [
                create_interface("wasi", "logging", &["log"]),
                create_interface("wasi", "keyvalue", &["get", "exists"]),
            ]
            .iter()
            .cloned()
            .collect(),
        };
        assert!(host_world_exact.satisfies(&guest_world));

        // Host that provides superset interfaces
        let host_world_superset = WitWorld {
            imports: HashSet::new(),
            exports: [
                create_interface("wasi", "logging", &["log", "error"]),
                create_interface("wasi", "keyvalue", &["get", "exists", "set", "delete"]),
            ]
            .iter()
            .cloned()
            .collect(),
        };
        assert!(host_world_superset.satisfies(&guest_world));

        // Host that is missing one of the required interfaces
        let host_world_missing = WitWorld {
            imports: HashSet::new(),
            exports: [create_interface("wasi", "logging", &["log"])]
                .iter()
                .cloned()
                .collect(),
        };
        assert!(!host_world_missing.satisfies(&guest_world));

        // Host that provides a subset of a required interface (not enough)
        let host_world_subset = WitWorld {
            imports: HashSet::new(),
            exports: [
                create_interface("wasi", "logging", &["log"]),
                create_interface("wasi", "keyvalue", &["get"]), // Missing "exists"
            ]
            .iter()
            .cloned()
            .collect(),
        };
        assert!(!host_world_subset.satisfies(&guest_world));
    }

    #[test]
    fn test_parse_basic_formats() {
        // Basic namespace:package
        let wit1 = WitInterface::from("wasi:blobstore");
        assert_eq!(wit1.namespace, "wasi");
        assert_eq!(wit1.package, "blobstore");
        assert!(wit1.interfaces.is_empty());
        assert!(wit1.version.is_none());

        // Single interface
        let wit2 = WitInterface::from("wasi:http/incoming-handler");
        assert_eq!(wit2.namespace, "wasi");
        assert_eq!(wit2.package, "http");
        assert_eq!(wit2.interfaces.len(), 1);
        assert!(wit2.interfaces.contains("incoming-handler"));

        // Multiple interfaces
        let wit3 = WitInterface::from("wasi:http/incoming-handler,outgoing-handler,types");
        assert_eq!(wit3.interfaces.len(), 3);
        assert!(wit3.interfaces.contains("incoming-handler"));
        assert!(wit3.interfaces.contains("outgoing-handler"));
        assert!(wit3.interfaces.contains("types"));

        // Just package (no namespace)
        let wit4 = WitInterface::from("mypackage");
        assert_eq!(wit4.namespace, "");
        assert_eq!(wit4.package, "mypackage");
        assert!(wit4.interfaces.is_empty());

        // No namespace with interface
        let wit5 = WitInterface::from("blobstore/types");
        assert_eq!(wit5.namespace, "");
        assert_eq!(wit5.package, "blobstore");
        assert!(wit5.interfaces.contains("types"));
    }

    #[test]
    fn test_parse_with_versions() {
        // Basic version
        let wit1 = WitInterface::from("wasi:blobstore/types@0.2.0");
        assert_eq!(wit1.version, Some(semver::Version::parse("0.2.0").unwrap()));

        // Multiple interfaces with version
        let wit2 = WitInterface::from("wasi:keyvalue/store,atomics,batch@0.2.0-draft");
        assert_eq!(wit2.interfaces.len(), 3);
        assert_eq!(
            wit2.version,
            Some(semver::Version::parse("0.2.0-draft").unwrap())
        );

        // No namespace with version
        let wit3 = WitInterface::from("mypackage/interface1,interface2@1.0.0");
        assert_eq!(wit3.namespace, "");
        assert_eq!(wit3.version, Some(semver::Version::parse("1.0.0").unwrap()));

        // Just package with version
        let wit4 = WitInterface::from("mypackage@1.0.0");
        assert!(wit4.interfaces.is_empty());
        assert_eq!(wit4.version, Some(semver::Version::parse("1.0.0").unwrap()));

        // Prerelease version
        let wit5 = WitInterface::from("wasi:logging/logging@0.1.0-draft");
        assert_eq!(
            wit5.version,
            Some(semver::Version::parse("0.1.0-draft").unwrap())
        );

        // Complex version
        let wit6 = WitInterface::from("wasi:cli/environment@0.2.0-rc.2024-12-05");
        assert_eq!(
            wit6.version,
            Some(semver::Version::parse("0.2.0-rc.2024-12-05").unwrap())
        );

        // Invalid version is ignored
        let wit7 = WitInterface::from("wasi:blobstore/types@invalid-version");
        assert!(wit7.version.is_none());
    }

    #[test]
    fn test_parse_edge_cases() {
        // Spaces in interfaces
        let wit1 = WitInterface::from("wasi:http/incoming-handler, outgoing-handler , types");
        assert_eq!(wit1.interfaces.len(), 3);
        assert!(wit1.interfaces.contains("incoming-handler"));
        assert!(wit1.interfaces.contains("outgoing-handler"));
        assert!(wit1.interfaces.contains("types"));

        // Empty interface segments (trailing comma)
        let wit2 = WitInterface::from("wasi:http/incoming-handler,");
        assert_eq!(wit2.interfaces.len(), 1);
        assert!(wit2.interfaces.contains("incoming-handler"));

        // Leading comma
        let wit3 = WitInterface::from("wasi:http/,incoming-handler");
        assert_eq!(wit3.interfaces.len(), 1);
        assert!(wit3.interfaces.contains("incoming-handler"));

        // Double comma
        let wit4 = WitInterface::from("wasi:http/incoming-handler,,outgoing-handler");
        assert_eq!(wit4.interfaces.len(), 2);

        // Colon in package name (edge case)
        let wit5 = WitInterface::from("foo:bar:baz/interface");
        assert_eq!(wit5.namespace, "foo");
        assert_eq!(wit5.package, "bar:baz");
        assert!(wit5.interfaces.contains("interface"));
    }

    #[test]
    fn test_parse_from_string() {
        let iface: WitInterface = "wasi:http/incoming-handler@0.2.0".into();
        assert_eq!(iface.namespace, "wasi");
        assert_eq!(iface.package, "http");
        assert_eq!(iface.interfaces.len(), 1);
        assert!(iface.interfaces.contains("incoming-handler"));
        assert_eq!(
            iface.version,
            Some(semver::Version::parse("0.2.0").unwrap())
        );

        let iface2: WitInterface = "wasmcloud:messaging".into();
        assert_eq!(iface2.namespace, "wasmcloud");
        assert_eq!(iface2.package, "messaging");
        assert!(iface2.interfaces.is_empty());
        assert_eq!(iface2.version, None);

        let iface3: WitInterface = "wasi:keyvalue/store,atomic@0.1.0".into();
        assert_eq!(iface3.namespace, "wasi");
        assert_eq!(iface3.package, "keyvalue");
        assert_eq!(iface3.interfaces.len(), 2);
        assert!(iface3.interfaces.contains("store"));
        assert!(iface3.interfaces.contains("atomic"));
    }

    #[test]
    fn test_display() {
        let iface = create_interface("wasi", "http", &["incoming-handler"]);
        assert_eq!(format!("{iface}"), "wasi:http/incoming-handler");

        let iface_with_version =
            create_interface_with_version("wasi", "http", &["incoming-handler"], "0.2.0");
        assert_eq!(
            format!("{iface_with_version}"),
            "wasi:http/incoming-handler@0.2.0"
        );

        let iface_no_interfaces = create_interface("wasi", "logging", &[]);
        assert_eq!(format!("{iface_no_interfaces}"), "wasi:logging");
    }

    #[test]
    fn test_display_with_name() {
        let mut iface = create_interface("wasi", "keyvalue", &["store"]);
        iface.name = Some("cache".to_string());
        assert_eq!(format!("{iface}"), "wasi:keyvalue [cache]/store");

        let mut iface_no_interfaces = create_interface("wasi", "keyvalue", &[]);
        iface_no_interfaces.name = Some("sessions".to_string());
        assert_eq!(format!("{iface_no_interfaces}"), "wasi:keyvalue [sessions]");
    }

    #[test]
    fn test_instance_with_name() {
        let mut iface = create_interface("wasi", "keyvalue", &["store"]);
        assert_eq!(iface.instance(), "wasi:keyvalue");

        iface.name = Some("cache".to_string());
        assert_eq!(iface.instance(), "wasi:keyvalue/cache");

        let mut iface_v = create_interface_with_version("wasi", "keyvalue", &["store"], "0.2.0");
        iface_v.name = Some("sessions".to_string());
        assert_eq!(iface_v.instance(), "wasi:keyvalue/sessions@0.2.0");
    }

    #[test]
    fn test_merge_with_matching_name() {
        let mut iface1 = create_interface("wasi", "keyvalue", &["store"]);
        iface1.name = Some("cache".to_string());

        let mut iface2 = create_interface("wasi", "keyvalue", &["atomics"]);
        iface2.name = Some("cache".to_string());

        assert!(iface1.merge(&iface2));
        assert!(iface1.interfaces.contains("store"));
        assert!(iface1.interfaces.contains("atomics"));
    }

    #[test]
    fn test_merge_with_different_name() {
        let mut iface1 = create_interface("wasi", "keyvalue", &["store"]);
        iface1.name = Some("cache".to_string());

        let mut iface2 = create_interface("wasi", "keyvalue", &["store"]);
        iface2.name = Some("sessions".to_string());

        // Different names => different instances => merge fails
        assert!(!iface1.merge(&iface2));
    }

    #[test]
    fn test_merge_named_vs_unnamed() {
        let mut iface1 = create_interface("wasi", "keyvalue", &["store"]);
        // iface1 has no name (None)

        let mut iface2 = create_interface("wasi", "keyvalue", &["store"]);
        iface2.name = Some("cache".to_string());

        // One named, one unnamed => different instances => merge fails
        assert!(!iface1.merge(&iface2));
    }

    #[test]
    fn test_merge_exact_identity_and_config() {
        for (left, right, matches) in [
            ("wasi:keyvalue", "wasi:keyvalue", true),
            ("wasi:keyvalue@0.2.0", "wasi:keyvalue@0.2.0", true),
            (
                "wasi:keyvalue@0.2.0-rc.1+build.1",
                "wasi:keyvalue@0.2.0-rc.1+build.1",
                true,
            ),
            ("wasi:keyvalue", "custom:keyvalue", false),
            ("wasi:keyvalue", "wasi:blobstore", false),
            ("wasi:keyvalue", "wasi:keyvalue@0.2.0", false),
            ("wasi:keyvalue@0.2.0", "wasi:keyvalue", false),
            ("wasi:keyvalue@0.2.0", "wasi:keyvalue@0.2.1", false),
            (
                "wasi:keyvalue@0.2.0-rc.1",
                "wasi:keyvalue@0.2.0-rc.2",
                false,
            ),
            (
                "wasi:keyvalue@0.2.0+build.1",
                "wasi:keyvalue@0.2.0+build.2",
                false,
            ),
        ] {
            let mut target = WitInterface::from(left);
            target.interfaces.insert("store".into());
            target.config = [("retained", "original"), ("overridden", "old")].into();
            let original = target.clone();
            let mut source = WitInterface::from(right);
            source.interfaces.insert("atomics".into());
            source.config = [("overridden", "new"), ("added", "value")].into();

            assert_eq!(target.merge(&source), matches, "{left} / {right}");
            if matches {
                assert_eq!(
                    target.interfaces,
                    HashSet::from(["store".into(), "atomics".into()])
                );
                assert_eq!(
                    target.config,
                    [
                        ("retained", "original"),
                        ("overridden", "new"),
                        ("added", "value")
                    ]
                    .into()
                );
            } else {
                assert_eq!(target, original);
            }
        }
    }

    #[test]
    fn test_contains_unnamed_provider_matches_named_request() {
        // An unnamed provider satisfies a named request (name acts as wildcard when absent)
        let provider = create_interface("wasi", "keyvalue", &["store", "atomics"]);

        let mut named_req = create_interface("wasi", "keyvalue", &["store"]);
        named_req.name = Some("cache".to_string());

        assert!(provider.contains(&named_req));
    }

    #[test]
    fn test_contains_matching_names() {
        // When both interfaces have the same name, contains should match
        let mut a = create_interface("wasi", "keyvalue", &["store", "atomics"]);
        a.name = Some("cache".to_string());

        let mut b = create_interface("wasi", "keyvalue", &["store"]);
        b.name = Some("cache".to_string());

        assert!(a.contains(&b));
    }

    #[test]
    fn test_contains_different_names() {
        // When both interfaces have different names, contains should not match
        let mut a = create_interface("wasi", "keyvalue", &["store", "atomics"]);
        a.name = Some("cache".to_string());

        let mut b = create_interface("wasi", "keyvalue", &["store"]);
        b.name = Some("sessions".to_string());

        assert!(!a.contains(&b));
    }

    #[test]
    fn test_hash_includes_name() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut iface1 = create_interface("wasi", "keyvalue", &["store"]);
        let mut iface2 = create_interface("wasi", "keyvalue", &["store"]);
        iface2.name = Some("cache".to_string());

        let hash = |i: &WitInterface| {
            let mut h = DefaultHasher::new();
            i.hash(&mut h);
            h.finish()
        };

        // Different names should produce different hashes
        assert_ne!(hash(&iface1), hash(&iface2));

        // Same name should produce the same hash
        iface1.name = Some("cache".to_string());
        assert_eq!(hash(&iface1), hash(&iface2));
    }

    #[test]
    fn includes_bidirectional_covers_multi_interface_package() {
        // A package whose interfaces are split across several imports — one
        // unnamed `types` plus two `(implements ..)`-labeled `query` imports —
        // mirrors a multiplexed `wasmcloud:postgres` guest. Every interface must
        // resolve regardless of `imports` (a HashSet) iteration order.
        let types = create_interface_with_version("wasmcloud", "postgres", &["types"], "0.1.1");
        let mut query_a =
            create_interface_with_version("wasmcloud", "postgres", &["query"], "0.1.1");
        query_a.name = Some("team-a".to_string());
        let mut query_b =
            create_interface_with_version("wasmcloud", "postgres", &["query"], "0.1.1");
        query_b.name = Some("team-b".to_string());

        let world = WitWorld {
            imports: HashSet::from([types, query_a.clone(), query_b.clone()]),
            exports: HashSet::new(),
        };

        // Both labeled query interfaces are part of the world even though a
        // different `types` import shares the package.
        assert!(world.includes_bidirectional(&query_a));
        assert!(world.includes_bidirectional(&query_b));
        // An interface the package does not provide is still rejected.
        let prepared =
            create_interface_with_version("wasmcloud", "postgres", &["prepared"], "0.1.1");
        assert!(!world.includes_bidirectional(&prepared));
    }

    /// An entry may be split across the two halves of a world, as when a plugin
    /// calls a workload's handler and serves the rest of the package.
    #[test]
    fn includes_bidirectional_joins_imports_and_exports() {
        let world = WitWorld {
            imports: HashSet::from([WitInterface::from("wasmcloud:messaging/handler")]),
            exports: HashSet::from([WitInterface::from("wasmcloud:messaging/consumer,types")]),
        };
        for covered in ["handler", "consumer,types", "handler,consumer,types"] {
            let entry = WitInterface::from(format!("wasmcloud:messaging/{covered}").as_str());
            assert!(world.includes_bidirectional(&entry), "{covered}");
        }
        let split = WitInterface::from("wasmcloud:messaging/handler,consumer,types");
        assert!(!world.includes(&split), "neither half covers it alone");
        let unserved = WitInterface::from("wasmcloud:messaging/producer");
        assert!(!world.includes_bidirectional(&unserved));
    }

    /// A host entry names what a whole workload uses, so a component using one
    /// of its interfaces uses the entry — while a plugin has to serve all of
    /// them to claim it.
    #[test]
    fn uses_asks_for_any_interface_and_includes_asks_for_all() {
        let component = WitWorld {
            imports: HashSet::from([create_interface("wasi", "keyvalue", &["store"])]),
            exports: HashSet::new(),
        };
        let entry = create_interface("wasi", "keyvalue", &["store", "atomics"]);

        assert!(
            component.uses(&entry),
            "the component imports one of the entry's interfaces"
        );
        assert!(
            !component.includes_bidirectional(&entry),
            "it does not cover the whole entry, which is what a provider must do"
        );

        // A package the world never mentions is neither used nor covered.
        let unrelated = create_interface("wasi", "blobstore", &["blobstore"]);
        assert!(!component.uses(&unrelated));
        assert!(!component.includes_bidirectional(&unrelated));

        // An entry naming no interface stands for its whole package.
        let package_only = create_interface("wasi", "keyvalue", &[]);
        assert!(component.uses(&package_only));

        // It is still that package's, not everyone's: a world saying nothing
        // about it neither uses nor covers it. Otherwise such an entry matches
        // every world it is offered to — every plugin included, where the first
        // by id would claim a package it does not serve.
        let elsewhere = create_interface("wasi", "blobstore", &[]);
        assert!(!component.uses(&elsewhere));
        assert!(!component.includes_bidirectional(&elsewhere));
        assert!(component.includes_bidirectional(&package_only));
    }
}
