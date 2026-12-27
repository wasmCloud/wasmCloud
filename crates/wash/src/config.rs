//! Contains the [Config] struct and related functions for managing
//! wash configuration, including loading, saving, and merging configurations
//! with explicit defaults.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use figment::{
    Figment,
    providers::{Env, Format, Json, Toml},
};
use serde::{Deserialize, Serialize};
use serde_saphyr::figment::Yaml;
use tracing::info;
use wash_runtime::component_source::ComponentSource;
use wash_runtime::host::allowed_hosts::AllowedHost;
use wash_runtime::host::allowed_ip_name::AllowedIpName;
use wash_runtime::host::allowed_loopback::AllowedLoopbackPort;
use wash_runtime::host::http::TlsConfig;
use wash_runtime::oci::OciPullPolicy;
use wash_runtime::wit::WitInterface;

pub(crate) mod dev_secrets;
pub use dev_secrets::DevSecret;

pub use crate::project_paths::{locate_config as locate_user_config, locate_project_config};
use crate::wit::WitConfig;

/// Main wash configuration structure with hierarchical merging support and explicit defaults
///
/// The "global" [Config] is stored under the user's XDG_CONFIG_HOME directory
/// (typically `~/.config/wash/config.yaml`), while the "local" project configuration
/// is stored in the project's `.wash/config.yaml` file. This allows for both reasonable
/// global defaults and project-specific overrides.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Version of the configuration schema (default: current Cargo package version)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Build configuration for different project types (default: empty/optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildConfig>,

    /// Wash dev configuration (default: empty/optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev: Option<DevConfig>,

    /// `wash host` configuration (default: empty/optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<HostConfig>,

    /// Wash new configuration (default: empty/optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new: Option<NewConfig>,

    /// Workload-level configuration that describes the component being developed
    /// (env vars, wasi:config values, outbound allowlist). Field shape mirrors
    /// `WorkloadDeployment.spec.template.spec.components[].localResources`.
    ///
    /// Shared defaults deny egress. `wash dev` supplies its own allow-all default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload: Option<WorkloadConfig>,

    /// Named ConfigMap-equivalent sources referenced by `workload.environment.configFrom`.
    ///
    /// `BTreeMap` so iteration / serialization order is deterministic.
    #[serde(
        default,
        rename = "configs",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub config_sources: BTreeMap<String, ConfigSource>,

    /// Named Secret-equivalent sources referenced by `workload.environment.secretFrom`.
    ///
    /// `BTreeMap` so iteration / serialization order is deterministic.
    #[serde(
        default,
        rename = "secrets",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub secret_sources: BTreeMap<String, SecretEntry>,

    /// Named CA bundles an `allowedHosts` entry's `tls.trust` selects.
    #[serde(
        default,
        rename = "trustBundles",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub trust_bundles: BTreeMap<String, wash_runtime::plugin::TrustBundle>,

    /// Named client identities an `allowedHosts` entry's `tls.identity`
    /// selects. The key material stays here, read by the host; a grant only
    /// names it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub identities: BTreeMap<String, wash_runtime::plugin::IdentitySource>,

    /// WIT dependency management configuration (default: empty/optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wit: Option<WitConfig>,
    // TODO(#15): Support dev config which can be overridden in local project config
    // e.g. for runtime config, http ports, etc
}

impl Default for Config {
    fn default() -> Self {
        Config {
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            build: None,
            new: None,
            dev: None,
            host: None,
            workload: None,
            config_sources: BTreeMap::new(),
            secret_sources: BTreeMap::new(),
            trust_bundles: BTreeMap::new(),
            identities: BTreeMap::new(),
            wit: None,
        }
    }
}

impl Config {
    /// The files and directories the `configs:`/`secrets:`/`trustBundles:`/
    /// `identities:` catalogs read, with relative paths resolved against
    /// `project_dir` — paths a host reserves so no workload volume can expose
    /// them.
    pub fn reserved_host_paths(&self, project_dir: &Path) -> Vec<PathBuf> {
        let resolve = |path: &PathBuf| {
            if path.is_relative() {
                project_dir.join(path)
            } else {
                path.clone()
            }
        };
        self.config_sources
            .values()
            .flat_map(|source| [&source.file, &source.dir])
            .chain(
                self.secret_sources
                    .values()
                    .filter_map(SecretEntry::as_static)
                    .flat_map(|source| [&source.file, &source.dir]),
            )
            .flatten()
            .chain(self.trust_bundles.values().map(|bundle| &bundle.ca))
            .chain(
                self.identities
                    .values()
                    .flat_map(|identity| [&identity.cert, &identity.key]),
            )
            .map(resolve)
            .collect()
    }

    /// Get the WIT directory from the configuration, defaulting to "./wit" if not set
    pub fn wit_dir(&self) -> PathBuf {
        if let Some(wit_config) = &self.wit
            && let Some(wit_dir) = &wit_config.wit_dir
        {
            return wit_dir.clone();
        }
        PathBuf::from("wit")
    }

    /// Get the development configuration, defaulting to [DevConfig::default()] if not set
    pub fn dev(&self) -> DevConfig {
        self.dev.clone().unwrap_or_default()
    }

    /// Get the `wash host` configuration, defaulting to [HostConfig::default()] if not set
    pub fn host(&self) -> HostConfig {
        self.host.clone().unwrap_or_default()
    }

    pub fn build(&self) -> BuildConfig {
        self.build.clone().unwrap_or_default()
    }

    /// Validate the configuration by delegating to each section's own validator.
    ///
    /// All section errors are collected before returning so the caller sees every
    /// issue in a single `Err`. `project_dir` is used to resolve relative WIT source
    /// paths during validation.
    pub async fn validate(&self, project_dir: &Path) -> Result<()> {
        let mut errors: Vec<String> = Vec::new();

        if let Some(build) = &self.build
            && let Err(e) = build.validate()
        {
            errors.extend(e.to_string().lines().map(String::from));
        }
        if let Some(dev) = &self.dev
            && let Err(e) = dev.validate()
        {
            errors.extend(e.to_string().lines().map(String::from));
        }
        if let Some(wit) = &self.wit {
            match wit.validate(project_dir) {
                Ok(()) => {}
                Err(e) => errors.extend(e.to_string().lines().map(String::from)),
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            bail!("{}", errors.join("\n"))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NewConfig {
    /// Optional command to run after creating a new project
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Configuration for building WebAssembly components
///
/// # Example
///
/// ```yaml
/// build:
///   command: cargo build --target wasm32-wasip2 --release
///   component_path: target/wasm32-wasip2/release/my_component.wasm
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BuildConfig {
    /// Command to build the component
    pub command: Option<String>,
    /// Environment variables to set when running the build command
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    /// Expected path to the built Wasm component artifact
    /// If not specified, defaults to `<project-dir>.wasm`.
    /// Relative paths are resolved against the project directory.
    /// Exposed to build commands via `WASH_COMPONENT_PATH` env var.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_path: Option<PathBuf>,
}

impl BuildConfig {
    pub fn validate(&self) -> Result<()> {
        if let Some(cmd) = &self.command
            && cmd.trim().is_empty()
        {
            bail!("build.command is empty");
        }
        Ok(())
    }
}

/// Workload-level configuration that mirrors the `localResources` shape of a
/// `WorkloadDeployment` component.
///
/// Currently consumed by `wash dev`; the same shape is intended to round-trip
/// to a Kubernetes `WorkloadDeployment`.
///
/// Use [`WorkloadConfig::builder`] to construct so future fields don't break
/// callers.
#[derive(Debug, Clone, Default, Serialize, Deserialize, bon::Builder)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct WorkloadConfig {
    /// Environment variables for the component (wasi:cli/env). Combines inline
    /// values with named references to top-level `configs:` and `secrets:`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<EnvironmentLayer>,
    /// Opaque key-value config delivered to the component (e.g. wasi:config/store).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub config: HashMap<String, String>,
    /// Outbound allowlist for HTTP requests and `wasi:sockets` connections.
    /// Each entry parses into a typed [`AllowedHost`]; YAML/JSON callers
    /// continue to write plain strings.
    ///
    /// Empty or omitted denies all egress. `wash dev` supplies an allow-all
    /// default before merging configuration; explicit lists, including `[]`,
    /// override it. Empty lists survive serialization.
    #[serde(default)]
    pub allowed_hosts: Vec<AllowedHost>,
    /// Names components may resolve through
    /// `wasi:sockets/ip-name-lookup` (`resolve-addresses`). Each entry
    /// parses into a typed [`AllowedIpName`]; YAML/JSON callers write plain
    /// strings such as `"*"`, `"*.example.com"`, `"example.com"`, or a
    /// literal IP address.
    ///
    /// A host named in `allowedHosts` may be resolved without being listed
    /// here; this list is for names beyond those. Resolution is otherwise
    /// opt-in: nothing substitutes an allow-all policy for a workload that
    /// declared none. `*` in `allowedHosts` opens no lookup.
    #[serde(default)]
    #[builder(default)]
    pub allowed_ip_name_lookups: Vec<AllowedIpName>,
    /// Ports on the machine's own loopback components may reach through
    /// `host.wasmcloud.internal`. Each entry is a port with an optional
    /// protocol: `5432`, `5432/tcp`, `53/udp`.
    ///
    /// An omitted or empty list denies every host-loopback connection, and a
    /// non-empty one is inert unless the host runs with
    /// `--allow-host-loopback`. `127.0.0.1` keeps meaning the workload's own
    /// virtual network either way.
    #[serde(default)]
    #[builder(default)]
    pub allowed_host_loopback_ports: Vec<AllowedLoopbackPort>,
}

// The `configs:`/`secrets:` source model moved to wash-runtime so every
// embedder resolves these the same way (see
// `wash_runtime::config_source`). Re-exported here because this module is
// the documented home of the config schema.
pub use wash_runtime::config_source::{
    ConfigSource, EnvironmentLayer, PluginSecretSource, SecretEntry, SecretSource,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevVolume {
    /// Host path to mount
    pub host_path: PathBuf,
    /// Absolute guest path inside the dev environment
    pub guest_path: PathBuf,
}

/// Where a config block's wasm component comes from: exactly one of `file` or
/// `image`, plus a pull policy that only an image can honor.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ComponentSourceConfig {
    /// Local wasm file path. Mutually exclusive with `image`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// OCI image reference. Mutually exclusive with `file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Pull policy for `image` sources: `always`, `ifNotPresent`, or `never`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_policy: Option<String>,
}

impl ComponentSourceConfig {
    /// A local file source.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            file: Some(path.into()),
            ..Default::default()
        }
    }

    /// An OCI image source, pulled under the default policy.
    pub fn image(image: impl Into<String>) -> Self {
        Self {
            image: Some(image.into()),
            ..Default::default()
        }
    }

    /// Resolve to a runtime [`ComponentSource`].
    ///
    /// `name` names the config block and leads every error. Pass something the
    /// user can find in their `config.yaml`, e.g. `"dev.components['sidecar']"`.
    pub fn to_source(&self, name: &str) -> Result<ComponentSource> {
        let pull_policy = match &self.pull_policy {
            Some(policy) => Some(
                policy
                    .parse::<OciPullPolicy>()
                    .with_context(|| name.to_string())?,
            ),
            None => None,
        };
        ComponentSource::from_image_or_file(
            self.image.clone(),
            self.file.clone(),
            pull_policy,
            name,
        )
    }
}

/// A component loaded alongside the main dev component.
///
/// `environment` / `config` / `allowedHosts` / `allowedIpNameLookups` override
/// the workload-level `workload:` block for this component. See
/// [`crate::workload::resolve_component_workload`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevComponent {
    /// Name of the component
    pub name: String,
    /// Where the component's wasm comes from: a local `file` or an `image`.
    #[serde(flatten)]
    pub source: ComponentSourceConfig,
    /// Environment variables (wasi:cli/env), merged over
    /// `workload.environment`. This component wins on key conflicts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<EnvironmentLayer>,
    /// Opaque key-value config, merged over `workload.config`. This
    /// component wins on key conflicts.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub config: HashMap<String, String>,
    /// Outbound HTTP allowlist. When set it replaces `workload.allowedHosts`
    /// for this component (`[]` denies all egress); when omitted the
    /// workload list applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<AllowedHost>>,
    /// Names this component may resolve through
    /// `wasi:sockets/ip-name-lookup`. When set it replaces
    /// `workload.allowedIpNameLookups` for this component (an explicit `[]`
    /// denies every lookup); when omitted the workload list applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_ip_name_lookups: Option<Vec<AllowedIpName>>,
    /// Host-loopback ports this component may reach. When set it replaces
    /// `workload.allowedHostLoopbackPorts` for this component; when omitted the
    /// workload list applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_host_loopback_ports: Option<Vec<AllowedLoopbackPort>>,
    /// How many instances of this component to keep warm between calls.
    ///
    /// Unset (or `0`) keeps the default: every call runs in a fresh instance
    /// and component state is ephemeral. Setting it lets an instance be reused
    /// by the next call, so whatever the guest caches in memory — a connection
    /// pool, a lazily built runtime — survives instead of being rebuilt per
    /// call. Work past what the warm instances can take is still served, from
    /// fresh ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_size: Option<i32>,
    /// How many calls a warm instance serves before it is retired and the next
    /// call starts cold. Unset (or `0`) means no limit. Only meaningful
    /// alongside `poolSize`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_invocations: Option<i32>,
    /// How many calls one warm instance may serve at the same time.
    ///
    /// Unset means one, which is what a component gets without asking: an
    /// instance serves a single call at a time. Raising it lets an instance
    /// overlap calls while it is awaiting I/O, which is where a pool of
    /// instances would otherwise sit idle.
    ///
    /// Only safe for a guest that yields rather than blocks. A guest driving
    /// its own executor — anything calling `block_on` — must stay at one, or a
    /// second concurrent call will try to enter that executor from inside
    /// itself. Only meaningful alongside `poolSize`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<i32>,
    /// How long the pool watches its own peak concurrency before retiring the
    /// warm instances that peak did not need, in seconds.
    ///
    /// A pool grows to `poolSize` under load and, unset, stays there: a
    /// spike's high-water mark outlives the spike. Set this and the pool
    /// sweeps every window, keeps the instances its measured peak actually
    /// needed and drains the rest — never ending a call in flight. Unset (or
    /// `0`) means warm instances are never reclaimed for idleness. Only
    /// meaningful alongside `poolSize`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reclaim_window_seconds: Option<i32>,
    /// How many warm instances a reclaim sweep never retires below.
    ///
    /// Unset (or `0`) lets a fully idle pool empty out, so the next call
    /// after a quiet spell starts cold. A value at or above `poolSize`
    /// disables reclaim entirely, since a sweep could never find a surplus to
    /// retire. A floor on reclaim, not a target to grow to: instances are
    /// still only built when a call needs one. Only meaningful alongside
    /// `reclaimWindowSeconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reclaim_min_instances: Option<i32>,
}

impl DevComponent {
    /// Creates a file-backed component entry with no per-component overrides.
    pub fn new(name: impl Into<String>, file: impl Into<PathBuf>) -> Self {
        Self::from_source(name, ComponentSourceConfig::file(file))
    }

    /// Creates a component entry from any source with no per-component
    /// overrides.
    pub fn from_source(name: impl Into<String>, source: ComponentSourceConfig) -> Self {
        Self {
            name: name.into(),
            source,
            environment: None,
            config: HashMap::new(),
            allowed_hosts: None,
            allowed_ip_name_lookups: None,
            allowed_host_loopback_ports: None,
            pool_size: None,
            max_invocations: None,
            max_concurrency: None,
            reclaim_window_seconds: None,
            reclaim_min_instances: None,
        }
    }
}

/// A host plugin an operator declares under `host.plugins`.
///
/// Two flavors share this shape:
///
/// - **native** — no `file`/`image`. The host already has the plugin compiled
///   in; the entry exists to configure it (`config`, `bindings`,
///   `workloadConfig`, `hostOwnedKeys`).
/// - **component** — exactly one of `file` (local path) or `image` (OCI
///   reference). A WebAssembly component providing a host capability, served to
///   every workload that imports its interface. Requires a wash build with the
///   `host-component-plugins` feature.
///
/// The load-bearing fields (`config`, `bindings`, `workloadConfig`,
/// `hostOwnedKeys`) apply to both — an operator configures a plugin the same way
/// whether the host implements it in Rust or loads it as a component.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostPluginConfig {
    /// Host-unique plugin id. For a native plugin this is the id the plugin
    /// reports from `HostPlugin::id()`; for a component plugin it is the id the
    /// host registers it under.
    pub id: String,
    /// Where a component plugin's wasm comes from: a local `file` or an
    /// `image`. Omitted for a native plugin.
    #[serde(flatten)]
    pub source: ComponentSourceConfig,
    /// Whether a workload's own `interface-binding` config may set keys this
    /// plugin considers the host's.
    ///
    /// `deny` makes this entry the whole allowlist: a workload that sets a
    /// host-owned key, that widens a grant the operator declared, or that names
    /// a label absent from `bindings` once a named binding or a restricting
    /// unnamed binding is declared, fails to deploy. An unnamed layer restricts
    /// when it sets a host-owned key, a ceiling, or a value different from the
    /// base, including a value absent from the base. An empty layer or repeated
    /// workload-owned defaults leave labels open. Declare served labels
    /// explicitly, or move restrictions for every binding to the base `config`.
    /// `allow` layers a workload's config over the operator's instead,
    /// and `warn` is `allow` with everything `deny` would refuse logged.
    ///
    /// Omitted takes the front end's default: `deny` under `wash host`, `allow`
    /// under `wash dev`. Dev differs because there is no operator there — the
    /// person writing `dev.plugins` and the person writing the manifest are the
    /// same person, so there is no boundary for `deny` to enforce and a project
    /// manifest should stay runnable on its own. Writing `deny` explicitly in
    /// `dev.plugins` is how a developer rehearses against a production posture.
    ///
    /// `deny` only bites where something is declared: a plugin that names no
    /// keys in code, under an entry that sets none, owns nothing and refuses
    /// nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_config: Option<WorkloadConfigPolicy>,
    /// Extra keys this operator claims for the host under `workloadConfig:
    /// deny`, on top of the ones the plugin declares in code and the ones this
    /// entry actually sets. A plugin that closed its schema will refuse a key
    /// it does not read, so this names real keys, not arbitrary ones.
    ///
    /// The point is the keys left *unset*: without this, an allowlist the
    /// operator never wrote would fall through to whatever the workload wrote.
    /// Naming it here makes it resolve to empty instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_owned_keys: Vec<String>,
    /// The named bindings this host serves for the plugin — the operator's
    /// declaration of the `interface-binding{name, config}` a workload asks for
    /// by name (`(implements ..)` label). Each entry layers over this entry's
    /// own `config`/`configFrom`/`secretFrom`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bindings: BTreeMap<String, PluginBindingConfig>,
    /// Supervised driver restarts before the plugin is declared dead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_restarts: Option<u32>,
    /// OCI digest to pin (`image` sources only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_digest: Option<String>,
    /// This plugin's own bind-time config, delivered to every native
    /// capability it imports (e.g. `wasmcloud:secrets`) via `on-workload-bind`
    /// — never written to a file the plugin itself reads. `config`/
    /// `configFrom`/`secretFrom` merge exactly like `workload.environment`
    /// (inline → configFrom → secretFrom, last source wins), resolved
    /// against the same top-level `configs:`/`secrets:` catalogs.
    #[serde(flatten)]
    pub environment: EnvironmentLayer,
    /// Hosts this plugin may reach. Component plugins are gated at their WASI
    /// sockets and HTTP interfaces. Native plugins must enforce this against
    /// their client endpoints or fail host startup. Empty denies all.
    ///
    /// The guarantee differs. A component plugin's connection is checked at
    /// the address a name resolved to, against the host's address-range
    /// policy. A native plugin checks the declared endpoint and its resolved
    /// addresses before connecting, but its networking client can resolve the
    /// name again. Use literal IP addresses where the checked address must be
    /// the one the client connects to.
    ///
    /// An entry is either a host string or a `{ host, tls }` record whose `tls`
    /// block selects, by name, the `trustBundles` entry a TLS connection to that
    /// host verifies the server with and the `identities` entry it presents.
    /// `tls: {}` is the platform's default roots and no identity. A plugin that
    /// cannot apply a `tls` block fails to load rather than connecting without
    /// it: a native plugin must support it, and a component plugin must import
    /// `wasi:http` or `wasi:tls/client`. Declaring `tls` on an entry implicitly
    /// requires TLS for that endpoint (plaintext HTTP to it is refused).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hosts: Vec<wash_runtime::plugin::PluginAllowedHost>,
    /// Names this plugin may resolve. Empty denies every lookup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_ip_name_lookups: Vec<AllowedIpName>,
    /// Ports on the machine's loopback this plugin may reach. Component
    /// plugins use raw `wasi:sockets` with `host.wasmcloud.internal`;
    /// `wasi:http` does not resolve that sentinel. Native clients check their
    /// loopback endpoint directly. The host-wide gate must also be enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_host_loopback_ports: Vec<AllowedLoopbackPort>,
    /// Ports this plugin listens on. An omitted or empty list means it binds
    /// nothing reachable, which is what every plugin got before ports existed.
    ///
    /// Each entry needs a `name` and the `port` the plugin's own code binds.
    /// Optional: `protocol` (TCP or UDP, default TCP) and `bind`, a concrete
    /// address the plugin binds itself. Unspecified (`0.0.0.0`) and loopback
    /// addresses are rejected. Omitting `bind` declares the port without
    /// exposing it. `publish` is rejected until host-component splicing is
    /// implemented.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<wash_runtime::host::declared_port::DeclaredPort>,
    /// Named volumes this plugin's `volumeMounts` use, written as a Workload's
    /// `volumes` are. Only `hostPath` volumes are supported. On `wash host`, no
    /// workload volume may expose one of these directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<PluginVolumeConfig>,
    /// Where the plugin sees each volume, e.g. model weights it serves from.
    /// Omitted or empty gives the plugin no filesystem.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volume_mounts: Vec<PluginVolumeMountConfig>,
}

/// One named binding under a `host.plugins` entry: the operator's config for
/// the `(implements ..)` label a workload asks for.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginBindingConfig {
    /// This binding's own keys, layered over the plugin entry's. Resolved
    /// through the same `configs:`/`secrets:` catalogs as everything else.
    #[serde(flatten)]
    pub environment: EnvironmentLayer,
}

/// A named volume on a `host.plugins` entry. Config-file spelling of
/// [`wash_runtime::types::Volume`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginVolumeConfig {
    /// The name a `volumeMounts` entry uses.
    pub name: String,
    /// A directory on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<PluginHostPathConfig>,
    /// Not supported on a plugin yet. Parsed only so that it is refused as
    /// such, rather than as an unknown field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_dir: Option<PluginEmptyDirConfig>,
}

/// An `emptyDir` volume on a plugin, which is refused. Any fields it has are
/// ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEmptyDirConfig {}

impl PluginVolumeConfig {
    fn to_volume(&self, what: &str) -> Result<wash_runtime::types::Volume> {
        if self.empty_dir.is_some() {
            bail!(
                "{what} volume '{}' is an emptyDir, which host component plugins do not \
                 support yet",
                self.name
            );
        }
        let Some(host_path) = &self.host_path else {
            bail!(
                "{what} volume '{}' has no `hostPath`, the only volume kind host plugins support",
                self.name
            );
        };
        Ok(wash_runtime::types::Volume {
            name: self.name.clone(),
            volume_type: wash_runtime::types::VolumeType::HostPath(
                wash_runtime::types::HostPathVolume {
                    local_path: host_path.path.to_string_lossy().into_owned(),
                },
            ),
        })
    }
}

/// The host directory of a plugin's `hostPath` volume.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginHostPathConfig {
    /// Relative paths resolve against the directory `wash` runs in, like a
    /// plugin's `file`.
    pub path: PathBuf,
}

/// Where a `host.plugins` entry's plugin sees one of its volumes. Config-file
/// spelling of [`wash_runtime::types::VolumeMount`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginVolumeMountConfig {
    /// The `volumes` entry to mount.
    pub name: String,
    /// Absolute path the plugin sees the directory at.
    pub mount_path: String,
    /// Whether the plugin may only read from the directory.
    #[serde(default)]
    pub read_only: bool,
}

/// Config-file spelling of
/// [`wash_runtime::plugin::WorkloadConfigPolicy`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum WorkloadConfigPolicy {
    /// A workload's own interface config may set host-owned keys, over the
    /// operator's.
    Allow,
    /// Host-owned keys come only from the operator.
    ///
    /// The default on `wash host`. It refuses only the keys a plugin claims or
    /// an entry sets: a plugin that names no keys of its own, under an entry
    /// that sets none, owns none.
    #[default]
    Deny,
    /// `allow` plus diagnostics: nothing is refused, but everything `deny`
    /// would refuse is logged. How an operator rehearses a flip to `deny`.
    Warn,
}

impl From<WorkloadConfigPolicy> for wash_runtime::plugin::WorkloadConfigPolicy {
    fn from(policy: WorkloadConfigPolicy) -> Self {
        match policy {
            WorkloadConfigPolicy::Allow => Self::Allow,
            WorkloadConfigPolicy::Deny => Self::Deny,
            WorkloadConfigPolicy::Warn => Self::Warn,
        }
    }
}

impl HostPluginConfig {
    /// Whether this entry names a component to load, rather than configuring a
    /// plugin the host already has.
    pub fn is_component(&self) -> bool {
        self.source.file.is_some() || self.source.image.is_some()
    }

    /// What this entry gives its plugin beyond running code, for a person
    /// deciding whether to load it: host directories, secrets, values from the
    /// `configs:` catalog (which can read environment variables), inline
    /// config (which reaches the native plugins it imports), listeners, and
    /// network reach. Empty for an entry that sets none of them.
    ///
    /// Descriptive only. Whether to ask is not decided from this list:
    /// `wash host` asks about every component plugin a project declares.
    pub fn requested_grants(&self) -> Vec<&'static str> {
        let layers = || {
            std::iter::once(&self.environment)
                .chain(self.bindings.values().map(|binding| &binding.environment))
        };
        let mut grants = Vec::new();
        if !self.volumes.is_empty() || !self.volume_mounts.is_empty() {
            grants.push("hostPath volumes");
        }
        if layers().any(|layer| !layer.secret_from.is_empty()) {
            grants.push("secrets");
        }
        if layers().any(|layer| !layer.config_from.is_empty()) {
            grants.push("configs");
        }
        if layers().any(|layer| !layer.config.is_empty()) {
            grants.push("inline config");
        }
        if !self.ports.is_empty() {
            grants.push("listening ports");
        }
        if !self.allowed_hosts.is_empty()
            || !self.allowed_ip_name_lookups.is_empty()
            || !self.allowed_host_loopback_ports.is_empty()
        {
            grants.push("network egress");
        }
        grants
    }

    /// Refuse fields that only mean something for a plugin this host loads.
    ///
    /// A native entry configures a plugin the host already has: there is no
    /// driver to restart, no image to pull or pin, and no listener to publish.
    /// Its egress lists are not among these — a native plugin enforces them
    /// itself, against the endpoints it dials. Accepting a field that means
    /// nothing is the same failure `hostPlugins` without a source has — a line
    /// an operator wrote deliberately that does nothing, and reads as if it did.
    ///
    /// # Errors
    ///
    /// Names every component-only field set on a native entry.
    fn reject_component_only_fields(&self) -> Result<()> {
        if self.is_component() {
            return Ok(());
        }
        let mut set: Vec<&str> = Vec::new();
        if self.max_restarts.is_some() {
            set.push("maxRestarts");
        }
        if self.expected_digest.is_some() {
            set.push("digest");
        }
        if self.source.pull_policy.is_some() {
            set.push("pullPolicy");
        }
        if !self.ports.is_empty() {
            set.push("ports");
        }
        if !self.volumes.is_empty() {
            set.push("volumes");
        }
        if !self.volume_mounts.is_empty() {
            set.push("volumeMounts");
        }
        if set.is_empty() {
            return Ok(());
        }
        bail!(
            "host.plugins '{}' sets {}, which only apply to a plugin this host loads, but names \
             no `image` or `file`. Either add the source, or drop the fields — a native entry \
             configures a plugin the host already has",
            self.id,
            set.iter()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", "),
        )
    }

    /// The egress half of `allowedHosts`, without any `tls` blocks.
    fn egress_hosts(&self) -> Arc<[AllowedHost]> {
        self.allowed_hosts.iter().map(|e| e.host.clone()).collect()
    }

    /// The trust the `tls` blocks on `allowedHosts` select from `catalog`.
    /// `None` when no entry declares `tls`.
    fn tls_policy(
        &self,
        catalog: &Arc<wash_runtime::plugin::TlsCatalog>,
    ) -> Result<Option<Arc<wash_runtime::plugin::PluginTlsPolicy>>> {
        Ok(
            wash_runtime::plugin::PluginTlsPolicy::from_grants(&self.allowed_hosts, catalog)
                .with_context(|| format!("host.plugins '{}'", self.id))?
                .map(Arc::new),
        )
    }

    /// Resolve this entry's operator declaration: base config, every named
    /// binding, the policy, and the extra host-owned keys.
    ///
    /// # Errors
    ///
    /// An empty `id`, an empty binding name, a `configFrom`/`secretFrom`
    /// reference that does not resolve — same failure modes as
    /// [`crate::workload::resolve_workload`] — or a `tls` block `catalog`
    /// cannot satisfy.
    pub fn to_binding_set(
        &self,
        config: &Config,
        project_dir: &Path,
        repo_root: Option<&Path>,
        default_policy: WorkloadConfigPolicy,
        catalog: &Arc<wash_runtime::plugin::TlsCatalog>,
    ) -> Result<wash_runtime::plugin::PluginBindingSet> {
        if self.id.is_empty() {
            bail!("host.plugins entry is missing a non-empty `id`");
        }
        self.reject_component_only_fields()?;
        let resolve = |env: &EnvironmentLayer, owner: &str| {
            wash_runtime::config_source::resolve_plugin_environment_layer(
                env,
                owner,
                &config.config_sources,
                &config.secret_sources,
                project_dir,
                repo_root,
            )
            .with_context(|| format!("failed to resolve {owner}"))
        };

        let owner = format!("host.plugins '{}'", self.id);
        let (base, base_secrets) = resolve(&self.environment, &owner)?;
        let mut set = wash_runtime::plugin::PluginBindingSet::new(self.id.clone())
            .with_base(base.into())
            .with_base_secrets(base_secrets)
            .with_host_owned_keys(&self.host_owned_keys)
            .with_workload_config(self.workload_config.unwrap_or(default_policy).into());
        // Declared only when the operator wrote one of the lists. An entry that
        // sets none of them is configuring bindings, not a network ceiling, and
        // declaring an empty policy for it would deny that plugin every
        // endpoint it has been reaching.
        if !self.allowed_hosts.is_empty()
            || !self.allowed_ip_name_lookups.is_empty()
            || !self.allowed_host_loopback_ports.is_empty()
        {
            set = set.with_egress_policy(
                self.egress_hosts(),
                self.allowed_ip_name_lookups.clone().into(),
                self.allowed_host_loopback_ports.clone().into(),
            );
        }
        if let Some(tls) = self.tls_policy(catalog)? {
            set = set.with_tls_policy(tls);
        }
        for (name, binding) in &self.bindings {
            if name.is_empty() {
                bail!(
                    "host.plugins '{}' has a binding with an empty name; the unnamed binding \
                     is configured by the entry's own `config`",
                    self.id
                );
            }
            let (config, secrets) =
                resolve(&binding.environment, &format!("{owner} binding '{name}'"))?;
            set = set
                .with_binding(name.clone(), config.into())
                .with_binding_secrets(name.clone(), secrets);
        }
        Ok(set)
    }

    /// Convert to a runtime [`wash_runtime::plugin::ComponentPluginSpec`],
    /// without resolving `configFrom`/`secretFrom` or reading `tls` files —
    /// used where no [`Config`] is available, and leaving `tls_policy` unset.
    /// Prefer [`HostPluginConfig::to_spec`] when one is.
    ///
    /// `expectedDigest` on a file source is caught by the loader, which only
    /// checks a pin against an `Oci` source, so this only has to validate
    /// what it can see without fetching.
    pub fn to_spec_unresolved(&self) -> Result<wash_runtime::plugin::ComponentPluginSpec> {
        if self.id.is_empty() {
            bail!("host.plugins entry is missing a non-empty `id`");
        }
        if !self.is_component() {
            bail!(
                "host.plugins '{}' declares no `file` or `image`, so it configures a plugin the \
                 host already has rather than loading one",
                self.id
            );
        }
        let what = format!("host.plugins '{}'", self.id);
        // Catch a bad port declaration here, where the error can name the
        // config entry, rather than at plugin start.
        wash_runtime::host::declared_port::validate_plugin_ports(&self.ports, &what)?;
        let volumes = self
            .volumes
            .iter()
            .map(|v| v.to_volume(&what))
            .collect::<Result<Vec<_>>>()?;
        let volume_mounts: Vec<_> = self
            .volume_mounts
            .iter()
            .map(|m| wash_runtime::types::VolumeMount {
                name: m.name.clone(),
                mount_path: m.mount_path.clone(),
                read_only: m.read_only,
            })
            .collect();
        // The same rules the loader applies, so a bad volume declaration fails
        // here, naming the config entry, rather than at plugin start.
        wash_runtime::plugin::component_plugin_spec::validate_plugin_volumes(
            &volumes,
            &volume_mounts,
            &what,
        )?;
        Ok(wash_runtime::plugin::ComponentPluginSpec {
            id: self.id.clone(),
            source: self.source.to_source(&what)?,
            max_restarts: self.max_restarts,
            expected_digest: self.expected_digest.clone(),
            config: self.environment.config.clone(),
            allowed_hosts: self.egress_hosts(),
            allowed_ip_name_lookups: self.allowed_ip_name_lookups.clone().into(),
            allowed_host_loopback_ports: self.allowed_host_loopback_ports.clone().into(),
            ports: self.ports.clone().into(),
            volumes: volumes.into(),
            volume_mounts: volume_mounts.into(),
            tls_policy: None,
        })
    }

    /// Convert to a runtime [`wash_runtime::plugin::ComponentPluginSpec`],
    /// resolving `configFrom`/`secretFrom` against `config`'s top-level
    /// `configs:`/`secrets:` catalogs the same way a workload's
    /// `environment.configFrom`/`secretFrom` resolve.
    ///
    /// The TLS trust is the one `bindings` already resolved for this entry,
    /// not a second read of its files: the plugin is built with the trust its
    /// declaration is later checked against, and a file rotated in between
    /// cannot split the two.
    ///
    /// # Errors
    ///
    /// Same failure modes as [`crate::workload::resolve_workload`], for this
    /// plugin's own `configFrom`/`secretFrom` references.
    pub fn to_spec(
        &self,
        config: &Config,
        project_dir: &Path,
        repo_root: Option<&Path>,
        bindings: &wash_runtime::plugin::PluginBindings,
    ) -> Result<wash_runtime::plugin::ComponentPluginSpec> {
        let mut spec = self.to_spec_unresolved()?;
        spec.tls_policy = bindings.for_plugin(&self.id).tls_policy();
        let owner = format!("host.plugins '{}'", self.id);
        spec.config = wash_runtime::config_source::resolve_environment_layer(
            Some(&self.environment),
            &owner,
            &config.config_sources,
            &config.secret_sources,
            project_dir,
            repo_root,
        )?;
        Ok(spec)
    }
}

/// `wash host` configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostConfig {
    /// Every plugin this host serves, native or component, and how the operator
    /// configures it: `config`, named `bindings`, `workloadConfig`,
    /// `hostOwnedKeys`. A component entry (`file`/`image`) is also loaded, and
    /// requires a wash build with the `host-component-plugins` feature.
    ///
    /// Merges with (does not replace) `hostPlugins` and any plugins declared
    /// via repeated `--host-plugin` flags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<HostPluginConfig>,
    /// Deprecated alias for [`HostConfig::plugins`], from when only component
    /// plugins could be declared. Entries here must name a `file` or `image`;
    /// a native plugin's configuration belongs under `plugins`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_plugins: Vec<HostPluginConfig>,

    /// Removed: `wasmcloud:nats` is a `plugins` entry like any other.
    ///
    /// Present only so that upgrading with the old block still in place is an
    /// error. Serde ignores unknown fields, so without this the block parses to
    /// nothing and the host starts having silently lost every binding, every
    /// credential and every grant it declared — visible only as calls denied
    /// one at a time, on a config file that still reads correct.
    #[serde(default, skip_serializing)]
    pub wasmcloud_nats: Option<serde::de::IgnoredAny>,
}

impl HostConfig {
    /// Refuse a config file still written against the removed shape.
    ///
    /// # Errors
    ///
    /// `host.wasmcloudNats` is present.
    fn reject_removed_keys(&self) -> Result<()> {
        if self.wasmcloud_nats.is_some() {
            bail!(
                "`host.wasmcloudNats` has been removed: declare `wasmcloud:nats` under \
                 `host.plugins` as an entry with `id: wasmcloud-nats`, moving the block's own \
                 `config`/`configFrom`/`secretFrom` onto the entry and its `bindings` across \
                 unchanged. `--wasmcloud-nats-workload-config` is now that entry's \
                 `workloadConfig`"
            )
        }
        Ok(())
    }
}

/// Merge a `plugins` list with its deprecated source-only alias, `plugins`
/// first. `alias` names the deprecated key for error messages
/// (`host.hostPlugins` / `dev.host_plugins`).
fn merge_plugin_entries<'a>(
    plugins: &'a [HostPluginConfig],
    deprecated: &'a [HostPluginConfig],
    alias: &str,
    canonical: &str,
) -> Result<Vec<&'a HostPluginConfig>> {
    for entry in deprecated {
        if !entry.is_component() {
            bail!(
                "{alias} '{}' declares no `file` or `image`. `{alias}` is a deprecated alias that \
                 only ever loaded component plugins; move the entry to `{canonical}`, which \
                 configures native plugins too",
                entry.id
            );
        }
    }
    let all: Vec<&HostPluginConfig> = plugins.iter().chain(deprecated.iter()).collect();
    let mut seen = HashSet::new();
    for entry in &all {
        if !seen.insert(entry.id.as_str()) {
            bail!(
                "plugin id '{}' is declared more than once across `{canonical}` and `{alias}`; \
                 ids are host-unique",
                entry.id
            );
        }
    }
    Ok(all)
}

/// Load `trustBundles:` and `identities:` with relative paths resolved against
/// `project_dir`. Identities with `refresh` start rotating, which needs the
/// host's async runtime.
fn load_tls_catalog(
    config: &Config,
    project_dir: &Path,
) -> Result<Arc<wash_runtime::plugin::TlsCatalog>> {
    let bundles = config
        .trust_bundles
        .iter()
        .map(|(name, bundle)| {
            let mut bundle = bundle.clone();
            bundle.resolve_relative_to(project_dir);
            (name.clone(), bundle)
        })
        .collect();
    let identities = config
        .identities
        .iter()
        .map(|(name, identity)| {
            let mut identity = identity.clone();
            identity.resolve_relative_to(project_dir);
            (name.clone(), identity)
        })
        .collect();
    wash_runtime::plugin::TlsCatalog::load(&bundles, &identities)
        .context("failed to load `trustBundles`/`identities`")
}

/// Resolve every entry's operator declaration into one catalog.
fn plugin_bindings_from(
    entries: &[&HostPluginConfig],
    config: &Config,
    project_dir: &Path,
    repo_root: Option<&Path>,
    default_policy: WorkloadConfigPolicy,
) -> Result<wash_runtime::plugin::PluginBindings> {
    // On the catalog, not just on each entry: a front end's default is a
    // statement about the whole host, and the plugins nobody wrote an entry for
    // are exactly the ones it has to cover. Without it `wash dev` would hand
    // every undeclared plugin the struct default of `deny` — which for
    // `wasmcloud:nats`, the one plugin with a non-empty schema, refuses the
    // self-contained manifest dev exists to run.
    let mut bindings = wash_runtime::plugin::PluginBindings::new()
        .with_default_workload_config(default_policy.into())
        .with_secret_catalog(config.secret_sources.iter().filter_map(
            |(name, entry)| match entry {
                SecretEntry::Plugin(source) => Some((name.as_str().into(), source.clone())),
                SecretEntry::Static(_) => None,
            },
        ));
    // Loaded once for every entry, so plugins selecting one identity share its
    // one rotating credential.
    let catalog = load_tls_catalog(config, project_dir)?;
    for entry in entries {
        bindings = bindings.with_plugin(entry.to_binding_set(
            config,
            project_dir,
            repo_root,
            default_policy,
            &catalog,
        )?);
    }
    Ok(bindings)
}

impl HostConfig {
    /// Every declared plugin, `plugins` before the deprecated `hostPlugins`.
    ///
    /// # Errors
    ///
    /// A `hostPlugins` entry with no source (that shape only ever named a
    /// component plugin), or one id declared twice across the two lists.
    pub fn all_plugins(&self) -> Result<Vec<&HostPluginConfig>> {
        merge_plugin_entries(
            &self.plugins,
            &self.host_plugins,
            "host.hostPlugins",
            "host.plugins",
        )
    }

    /// The component plugins to load — every declared entry with a source.
    ///
    /// # Errors
    ///
    /// Same as [`HostConfig::all_plugins`].
    pub fn component_plugins(&self) -> Result<Vec<&HostPluginConfig>> {
        Ok(self
            .all_plugins()?
            .into_iter()
            .filter(|entry| entry.is_component())
            .collect())
    }

    /// The operator's binding declarations for every plugin, native and
    /// component alike.
    ///
    /// # Errors
    ///
    /// Same as [`HostConfig::all_plugins`], plus any unresolvable
    /// `configFrom`/`secretFrom` in an entry or one of its bindings.
    pub fn to_plugin_bindings(
        &self,
        config: &Config,
        project_dir: &Path,
        repo_root: Option<&Path>,
    ) -> Result<wash_runtime::plugin::PluginBindings> {
        self.reject_removed_keys()?;
        plugin_bindings_from(
            &self.all_plugins()?,
            config,
            project_dir,
            repo_root,
            WorkloadConfigPolicy::Deny,
        )
    }
}

/// Built-in trust roots for outbound HTTPS from components, before any extra
/// CA bundles are layered on top. CLI/config mirror of
/// [`wash_runtime::host::http_client::TrustRoots`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum HttpClientTrustRoots {
    /// Compiled-in webpki roots plus the platform's native store.
    /// The native store honours `SSL_CERT_FILE`/`SSL_CERT_DIR`.
    WebpkiAndNative,
    /// Compiled-in webpki roots only — reproducible, ignores the host
    /// environment. The default, matching the behavior before this option
    /// existed.
    #[default]
    Webpki,
    /// Platform native store only.
    Native,
    /// No built-in roots: trust exactly the configured extra CA bundles.
    ExtraOnly,
}

impl HttpClientTrustRoots {
    // serde's `skip_serializing_if` hands the field by reference.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl From<HttpClientTrustRoots> for wash_runtime::host::http_client::TrustRoots {
    fn from(roots: HttpClientTrustRoots) -> Self {
        match roots {
            HttpClientTrustRoots::WebpkiAndNative => Self::WebpkiAndNative,
            HttpClientTrustRoots::Webpki => Self::Webpki,
            HttpClientTrustRoots::Native => Self::Native,
            HttpClientTrustRoots::ExtraOnly => Self::ExtraOnly,
        }
    }
}

/// Build the host's [`QuotaRegistry`] from optional config/CLI overrides.
///
/// One registry governs every surface a guest can hold a connection on, so
/// these are the numbers an operator tunes. `None` keeps the built-in default
/// for that setting.
///
/// # Errors
///
/// Rejects a zero for any ceiling or for the wait, which would silently mean
/// "no connections" or "never wait" rather than what the operator meant, and
/// any ceiling above [`tokio::sync::Semaphore::MAX_PERMITS`], which would panic
/// inside the semaphore — for per-workload ceilings, only once the first
/// workload claims a quota.
///
/// [`QuotaRegistry`]: wash_runtime::host::quota::QuotaRegistry
pub fn connection_quotas(
    max_connections: Option<usize>,
    max_http_per_workload: Option<usize>,
    max_sockets_per_workload: Option<usize>,
    max_inbound_per_workload: Option<usize>,
    http_connection_wait: Option<std::time::Duration>,
) -> anyhow::Result<std::sync::Arc<wash_runtime::host::quota::QuotaRegistry>> {
    let checked = |value: Option<usize>, name: &str| -> anyhow::Result<Option<usize>> {
        anyhow::ensure!(value != Some(0), "{name} must be at least 1");
        within_max_permits(value, name)?;
        Ok(value)
    };
    let defaults = wash_runtime::host::quota::QuotaLimits::default();
    let resolve = |value: Option<usize>, default: usize, name: &str| -> anyhow::Result<usize> {
        Ok(checked(value, name)?.unwrap_or(default))
    };
    let limits = wash_runtime::host::quota::QuotaLimits {
        outbound_http: resolve(
            max_http_per_workload,
            defaults.outbound_http,
            "max_outbound_http_connections_per_workload",
        )?,
        outbound_sockets: resolve(
            max_sockets_per_workload,
            defaults.outbound_sockets,
            "max_outbound_socket_connections_per_workload",
        )?,
        inbound_sockets: resolve(
            max_inbound_per_workload,
            defaults.inbound_sockets,
            "max_inbound_socket_connections_per_workload",
        )?,
    };
    let max_connections = checked(max_connections, "max_connections")?;
    if let Some(total) = max_connections
        && limits
            .outbound_http
            .max(limits.outbound_sockets)
            .max(limits.inbound_sockets)
            > total
    {
        // Harmless (the host-wide ceiling simply gates first), but almost
        // certainly an operator mixing the two knobs up.
        tracing::warn!(
            ?limits,
            max_connections = total,
            "a per-workload ceiling exceeds max_connections; the host-wide cap will gate first"
        );
    }

    // An unset flag means the built-in ceiling, not "unbounded": without one, a
    // crowd of workloads each holding its per-guest allowance exhausts the
    // host's file descriptors, and the failures land on ingress and OCI pulls
    // rather than on whoever caused them.
    let host_wide =
        max_connections.or_else(|| Some(wash_runtime::host::quota::default_max_connections()));
    let registry = wash_runtime::host::quota::QuotaRegistry::new(limits, host_wide);
    match http_connection_wait {
        Some(wait) if wait.is_zero() => {
            anyhow::bail!("http_connection_wait must be greater than zero")
        }
        Some(wait) => Ok(std::sync::Arc::new(
            registry.as_ref().clone().with_http_wait(wait),
        )),
        None => Ok(registry),
    }
}

/// Resolve the messaging admission ceilings into the [`MessagingLimits`] every
/// messaging backend on this host shares.
///
/// Mirrors [`connection_quotas`]: the same two-level host-wide/per-workload
/// shape, and the same treatment of a zero.
///
/// `None` for either ceiling means the operator said nothing, and the number is
/// derived from all installed pool totals — including independent overrides — so a
/// host told it is larger sizes its messaging ceiling to match instead of
/// leaving a stock default silently binding. This is why the flags must not
/// carry a `default_value_t`: a parse-time default is indistinguishable here
/// from an operator typing the same number.
///
/// # Errors
///
/// Rejects a ceiling outside `1..=`[`MessagingLimits::MAX_IN_FLIGHT`]. Zero
/// would silently mean "process no messages", which is never what an operator
/// meant; a value above the maximum would panic inside the semaphore at
/// startup. Better a startup error than a host that looks healthy and quietly
/// consumes nothing, or one that aborts with a backtrace.
///
/// [`MessagingLimits`]: wash_runtime::plugin::wasmcloud_messaging::MessagingLimits
/// [`MessagingLimits::MAX_IN_FLIGHT`]: wash_runtime::plugin::wasmcloud_messaging::MessagingLimits::MAX_IN_FLIGHT
pub fn wasmcloud_messaging_limits(
    max_in_flight: Option<usize>,
    max_in_flight_per_component: Option<usize>,
    engine: &wash_runtime::engine::Engine,
) -> anyhow::Result<wash_runtime::plugin::wasmcloud_messaging::MessagingLimits> {
    use wash_runtime::plugin::wasmcloud_messaging::MessagingLimits;

    let checked = |value: Option<usize>, flag: &str| -> anyhow::Result<Option<usize>> {
        match value {
            Some(0) => anyhow::bail!("{flag} must be at least 1"),
            Some(v) if v > MessagingLimits::MAX_IN_FLIGHT => anyhow::bail!(
                "{flag} must be at most {} (the most a semaphore can hold), got {v}",
                MessagingLimits::MAX_IN_FLIGHT
            ),
            other => Ok(other),
        }
    };

    // A per-component ceiling above the host-wide total is harmless — the host
    // semaphore gates first — but almost certainly an operator mixing the two
    // knobs up, so `MessagingLimits::new` warns about it, exactly as
    // `connection_quotas` does for its equivalent.
    let limits = MessagingLimits::resolve(
        checked(max_in_flight, "wasmcloud_messaging_max_in_flight")?,
        checked(
            max_in_flight_per_component,
            "wasmcloud_messaging_max_in_flight_per_component",
        )?,
        engine,
    );

    // Both numbers vary by host — pooling on or off, the size of the pool, and
    // which flags were given — so an operator cannot read them off the docs.
    // They are also the numbers a shed warning tells them to go and raise, which
    // makes this the one derived ceiling worth a line at startup.
    tracing::info!(
        host_total = limits.host_total(),
        per_component_default = limits.per_component_default(),
        host_total_source = if max_in_flight.is_some() {
            "flag"
        } else if engine.total_memories().is_some() {
            "derived from the instance pool"
        } else {
            "built-in default (pooling disabled)"
        },
        per_component_source = if max_in_flight_per_component.is_some() {
            "flag"
        } else {
            "derived from the host total"
        },
        "wasmcloud:messaging admission ceilings resolved"
    );

    Ok(limits)
}

/// Rejects a ceiling above [`tokio::sync::Semaphore::MAX_PERMITS`], where
/// `Semaphore::new` panics, so it fails at startup instead.
pub fn within_max_permits(value: Option<usize>, name: &str) -> anyhow::Result<()> {
    const MAX_PERMITS: usize = tokio::sync::Semaphore::MAX_PERMITS;
    match value {
        Some(v) if v > MAX_PERMITS => {
            anyhow::bail!(
                "{name} must be at most {MAX_PERMITS} (the most a semaphore can hold), got {v}"
            )
        }
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DevConfig {
    /// Command to run the component in dev mode
    /// If not specified, defaults to 'build.command'.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Expected path to the built Wasm component artifact for dev mode.
    /// Overrides `build.component_path`. Useful when `dev.command` builds a
    /// different artifact (e.g. cargo debug profile in `target/.../debug/`
    /// instead of `release/`). Relative paths are resolved against the project
    /// directory. Exposed to build commands via `WASH_COMPONENT_PATH`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_path: Option<PathBuf>,
    /// Address for the dev server to bind to (default: "0.0.0.0:8000")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,

    /// Whether the component under development should be treated as a service
    #[serde(default)]
    pub service: bool,
    /// Optional path to a wasm component to be used as a service. Mutually
    /// exclusive with `service_image`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_file: Option<PathBuf>,
    /// Optional OCI image for the component to be used as a service. Mutually
    /// exclusive with `service_file`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_image: Option<String>,
    /// Pull policy for `service_image`: `always`, `ifNotPresent`, or `never`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_pull_policy: Option<String>,
    /// Ports the service listens on inside the workload's virtual loopback,
    /// and which of them the host exposes on a real address.
    ///
    /// Each entry needs a `name` and the `port` the service binds on
    /// `127.0.0.1`; add `publish: <hostPort>` to expose it. Omitting `publish`
    /// declares the port without exposing it, which is exactly today's
    /// behavior. `bind` is not accepted here — handing a guest a real listening
    /// socket is an operator's call, and a workload's ports are not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_ports: Vec<wash_runtime::host::declared_port::DeclaredPort>,

    /// Reach registries over HTTP instead of HTTPS. Applies to every image a
    /// dev session pulls components, the service, and host plugins.
    /// Mirrors `wash host --allow-insecure-registries`.
    #[serde(default)]
    pub allow_insecure_registries: bool,

    /// Additional components to load alongside the main component
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<DevComponent>,

    /// Every plugin this dev host serves, native or component, and how it is
    /// configured: `config`, named `bindings`, `workloadConfig`,
    /// `hostOwnedKeys`. A component entry (`file`/`image`) is also loaded, and
    /// requires a wash build with the `host-component-plugins` feature.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<HostPluginConfig>,
    /// Deprecated alias for [`DevConfig::plugins`], from when only component
    /// plugins could be declared. Entries here must name a `file` or `image`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_plugins: Vec<HostPluginConfig>,

    /// Volumes to mount into the dev environment
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<DevVolume>,

    /// Secrets the component sends by placeholder, as it would under a host
    /// that brokers them. The component's `env` variable holds a placeholder;
    /// `wash dev` writes the real value into outgoing requests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<DevSecret>,

    /// Environment variables exported into the `wash dev` process before the
    /// host is built. Surfaces values to plugins and runtime crates that read
    /// from `std::env` (e.g. `RUST_LOG`, `OTEL_*`, libpq's `PG*` family).
    /// Distinct from `workload.environment`, which is delivered to the
    /// component via `wasi:cli/env`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub environment: HashMap<String, String>,

    /// Host interfaces configuration
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_interfaces: Vec<WitInterface>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_cert_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_key_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_ca_path: Option<PathBuf>,
    /// Re-read `tls_cert_path`, `tls_key_path` and `tls_ca_path` on this
    /// interval (minimum `1s`), such as `30s` or `5m`, so a rotated certificate
    /// is served without restarting. Unset reads them once. A deleted or
    /// empty CA file rejects every client after two consecutive reloads;
    /// a malformed one keeps the previous CA trusted. An unreadable key or
    /// invalid replacement certificate chain also keeps the previous CA
    /// trusted, even if its file is deleted. Restore valid serving files or
    /// stop the host in that case.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_reload_interval: Option<String>,

    /// Extra CA certificate bundle files (PEM) trusted for *outbound* HTTPS
    /// requests made by the component (`wasi:http` outgoing handler), layered
    /// on top of `http_client_trust_roots`. Use this to reach hosts behind a
    /// corporate or otherwise private CA. Unlike `tls_ca_path` (which
    /// configures the ingress HTTP server), these apply to requests the
    /// component sends out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub http_client_ca_paths: Vec<PathBuf>,

    /// Built-in trust roots for the component's *outbound* HTTPS requests,
    /// before `http_client_ca_paths` bundles are layered on top. Defaults to
    /// `webpki`; set `webpki-and-native` to also trust the platform store
    /// (which honours `SSL_CERT_FILE`/`SSL_CERT_DIR`).
    #[serde(default, skip_serializing_if = "HttpClientTrustRoots::is_default")]
    pub http_client_trust_roots: HttpClientTrustRoots,

    /// Raw `wasi:sockets` connections one workload may hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_outbound_socket_connections_per_workload: Option<usize>,

    /// Inbound published-port connections one workload may serve at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_inbound_socket_connections_per_workload: Option<usize>,

    /// Host-wide cap on live *outbound* HTTP connections across all
    /// workloads combined (in-flight or idle in a keep-alive pool). Defaults
    /// to the runtime's built-in limit; size it for the number of
    /// concurrently busy workloads times their burst concurrency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<usize>,

    /// Cap on live *outbound* HTTP connections a single workload may hold,
    /// across all authorities it talks to. Defaults to the runtime's
    /// built-in limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_outbound_http_connections_per_workload: Option<usize>,

    /// How long an outbound request waits for a connection slot once one of
    /// the caps above is reached, before failing with a connect timeout.
    /// A duration such as `5s` or `500ms`; defaults to the
    /// runtime's built-in wait. A component's own `connect-timeout` bounds
    /// its request independently, so this only decides how long an attempt
    /// nothing is waiting on may hold a slot reservation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_connection_wait: Option<String>,

    /// Enable WASI WebGPU support in the dev environment. Only supported on non-Windows platforms.
    #[serde(default)]
    pub wasi_webgpu: bool,

    /// Enable WASI TLS support (`wasi:tls`, client connections) in the dev
    /// environment. Handshakes trust the public webpki roots only.
    #[serde(default)]
    pub wasi_tls: bool,

    /// Shared NATS connection URL for the data-plane plugins
    /// blobstore, keyvalue, and messaging. Mirroring the `wash host`
    /// with `--data-nats-url`. When set, all three use NATS unless a per-plugin
    /// URL below overrides it (e.g. `wasi_keyvalue_redis_url`,
    /// `wasi_keyvalue_path`, `wasi_keyvalue_nats_url`, `wasi_blobstore_path`).
    /// Example: nats://127.0.0.1:4222
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_nats_url: Option<url::Url>,

    /// Optional Redis connection URL for the WASI keyvalue plugin.
    /// Example: redis://127.0.0.1:6379
    /// The query may tune the connection with the same keys a host binding
    /// takes, e.g. `?backend-response-timeout-ms=500`.
    /// When set, takes precedence over wasi_keyvalue_path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wasi_keyvalue_redis_url: Option<url::Url>,

    /// Optional path for WASI keyvalue filesystem storage. If not set, an in-memory store is used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wasi_keyvalue_path: Option<PathBuf>,

    /// Optional NATS connection URL for the WASI keyvalue plugin. Overrides
    /// `data_nats_url` for keyvalue.
    /// Example: nats://127.0.0.1:4222
    /// When set, takes precedence over wasi_keyvalue_path but is overridden by wasi_keyvalue_redis_url.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wasi_keyvalue_nats_url: Option<url::Url>,

    /// Removed: `wasmcloud:nats` is a `dev.plugins` entry like any other. See
    /// [`HostConfig::wasmcloud_nats`] — present only so the old key is an error
    /// rather than silently dropped.
    #[serde(default, skip_serializing)]
    pub wasmcloud_nats: Option<serde::de::IgnoredAny>,

    /// Optional path for WASI blobstore filesystem storage. If not set, an in-memory store is used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wasi_blobstore_path: Option<PathBuf>,

    /// Optional PostgreSQL connection URL for the wasmcloud:postgres plugin.
    /// Example: postgres://user:pass@bouncer:6432?sslmode=require&pool_size=10&max_result_bytes=67108864
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postgres_url: Option<url::Url>,

    /// Enable WASI OpenTelemetry support
    #[serde(default)]
    pub wasi_otel: bool,

    /// Additional wasm proposals to enable on the engine, by name. Accepted
    /// names match `wash_runtime`'s `WasmProposal`: component-model-async,
    /// component-model-map, component-model-threading, gc, exception-handling,
    /// wide-arithmetic, threads, tail-call.
    #[serde(default)]
    pub wasm_proposals: Vec<String>,

    /// Roughly the most bytes a guest may copy to the host in one call
    /// (e.g. `256MiB`).
    ///
    /// Also bounds each read the host makes from a future or stream, but not
    /// byte streams it reads directly, such as HTTP bodies and socket writes.
    /// wasmtime's [`Store::set_hostcall_fuel`]; unset, its default of 128 MiB.
    /// Past it the call traps. Unrelated to `--meters fuel`, which counts
    /// instructions.
    ///
    /// [`Store::set_hostcall_fuel`]: https://docs.rs/wasmtime/latest/wasmtime/struct.Store.html#method.set_hostcall_fuel
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostcall_fuel: Option<String>,
}

impl DevConfig {
    /// Every declared plugin, `plugins` before the deprecated `host_plugins`.
    ///
    /// # Errors
    ///
    /// Same as [`HostConfig::all_plugins`].
    pub fn all_plugins(&self) -> Result<Vec<&HostPluginConfig>> {
        merge_plugin_entries(
            &self.plugins,
            &self.host_plugins,
            "dev.host_plugins",
            "dev.plugins",
        )
    }

    /// The component plugins the dev host loads — every entry with a source.
    ///
    /// # Errors
    ///
    /// Same as [`DevConfig::all_plugins`].
    pub fn component_plugins(&self) -> Result<Vec<&HostPluginConfig>> {
        Ok(self
            .all_plugins()?
            .into_iter()
            .filter(|entry| entry.is_component())
            .collect())
    }

    /// Refuse a config file still written against the removed shape.
    ///
    /// # Errors
    ///
    /// `dev.wasmcloud_nats` is present.
    fn reject_removed_keys(&self) -> Result<()> {
        if self.wasmcloud_nats.is_some() {
            bail!(
                "`dev.wasmcloud_nats` has been removed: declare `wasmcloud:nats` under \
                 `dev.plugins` as an entry with `id: wasmcloud-nats`, moving the block's own \
                 `config`/`configFrom`/`secretFrom` onto the entry and its `bindings` across \
                 unchanged"
            )
        }
        Ok(())
    }

    /// The operator's binding declarations for every plugin the dev host
    /// serves.
    ///
    /// # Errors
    ///
    /// Same as [`DevConfig::all_plugins`], plus any unresolvable
    /// `configFrom`/`secretFrom`.
    pub fn to_plugin_bindings(
        &self,
        config: &Config,
        project_dir: &Path,
        repo_root: Option<&Path>,
    ) -> Result<wash_runtime::plugin::PluginBindings> {
        self.reject_removed_keys()?;
        // `allow`, not `deny`: there is no operator in `wash dev`, so there is
        // no boundary to enforce and a project's manifest has to stay runnable
        // on its own. An entry that says `deny` explicitly still gets it.
        plugin_bindings_from(
            &self.all_plugins()?,
            config,
            project_dir,
            repo_root,
            WorkloadConfigPolicy::Allow,
        )
    }

    /// The connection quota registry this dev config asks for.
    ///
    /// Lives here rather than at the call site so the five knobs are read in
    /// one place, next to the fields they come from — adding a surface means
    /// touching this method, not every caller.
    ///
    /// # Errors
    ///
    /// Fails if `http_connection_wait` is not a duration, or if any ceiling is
    /// zero.
    pub fn connection_quotas(
        &self,
    ) -> Result<std::sync::Arc<wash_runtime::host::quota::QuotaRegistry>> {
        let http_connection_wait = self
            .http_connection_wait
            .as_deref()
            .map(wash_runtime::duration::parse_duration)
            .transpose()
            .context("dev.http_connection_wait is not a valid duration (e.g. `5s`)")?;
        connection_quotas(
            self.max_connections,
            self.max_outbound_http_connections_per_workload,
            self.max_outbound_socket_connections_per_workload,
            self.max_inbound_socket_connections_per_workload,
            http_connection_wait,
        )
    }

    /// Check `service_ports` against the shape rules, and that the session
    /// has a service to own them: without one a `publish` entry would run
    /// unexposed with no error.
    pub fn validate_service_ports(&self) -> Result<()> {
        wash_runtime::host::declared_port::validate_workload_ports(
            &self.service_ports,
            "dev.service_ports",
        )?;
        if !self.service_ports.is_empty() && !self.service && self.service_source()?.is_none() {
            bail!(
                "dev.service_ports declares ports, but this session has no service to own \
                 them. Set dev.service = true, or configure dev.service_file or \
                 dev.service_image"
            );
        }
        Ok(())
    }

    /// Where the separately-configured service component comes from, or `None`
    /// when none is configured.
    ///
    /// `dev.service = true` makes the component under development the service,
    /// and then this is ignored. See `wash dev`'s workload assembly.
    pub fn service_source(&self) -> Result<Option<ComponentSource>> {
        if self.service_file.is_none() && self.service_image.is_none() {
            return Ok(None);
        }
        ComponentSourceConfig {
            file: self.service_file.clone(),
            image: self.service_image.clone(),
            pull_policy: self.service_pull_policy.clone(),
        }
        .to_source("dev.service_file/service_image")
        .map(Some)
    }

    /// Resolve the ingress configuration used by both validation and startup.
    pub(crate) fn ingress_tls(&self) -> Result<Option<TlsConfig>> {
        let (cert, key) = match (&self.tls_cert_path, &self.tls_key_path) {
            (Some(cert), Some(key)) => (cert, key),
            (Some(_), None) => bail!("dev.tls_cert_path is set but dev.tls_key_path is missing"),
            (None, Some(_)) => bail!("dev.tls_key_path is set but dev.tls_cert_path is missing"),
            (None, None) => {
                anyhow::ensure!(
                    self.tls_ca_path.is_none(),
                    "dev.tls_ca_path requires dev.tls_cert_path and dev.tls_key_path"
                );
                anyhow::ensure!(
                    self.tls_reload_interval.is_none(),
                    "dev.tls_reload_interval requires dev.tls_cert_path and dev.tls_key_path"
                );
                return Ok(None);
            }
        };
        let mut tls = TlsConfig::new(cert, key);
        if let Some(ca) = &self.tls_ca_path {
            tls = tls.with_ca(ca);
        }
        if let Some(raw) = &self.tls_reload_interval {
            let interval = wash_runtime::duration::parse_duration(raw).with_context(|| {
                format!("dev.tls_reload_interval '{raw}' is not a valid duration (e.g. `30s`)")
            })?;
            tls = tls
                .with_reload_interval(interval)
                .with_context(|| format!("dev.tls_reload_interval '{raw}' is invalid"))?;
        }
        Ok(Some(tls))
    }

    pub fn validate(&self) -> Result<()> {
        let mut errors: Vec<String> = Vec::new();

        if let Err(err) = dev_secrets::parse(&self.secrets) {
            errors.push(format!("{err:#}"));
        }

        if let Some(addr) = &self.address
            && addr.parse::<std::net::SocketAddr>().is_err()
        {
            errors.push(format!(
                "dev.address '{addr}' is not a valid host:port socket address"
            ));
        }

        if let Err(err) = self.ingress_tls() {
            errors.push(err.to_string());
        }

        if let Some(url) = &self.data_nats_url {
            check_url_scheme("dev.data_nats_url", url, &["nats", "tls"], &mut errors);
        }
        if let Some(url) = &self.wasi_keyvalue_redis_url {
            check_url_scheme(
                "dev.wasi_keyvalue_redis_url",
                url,
                &["redis", "rediss"],
                &mut errors,
            );
        }
        if let Some(url) = &self.wasi_keyvalue_nats_url {
            check_url_scheme(
                "dev.wasi_keyvalue_nats_url",
                url,
                &["nats", "tls"],
                &mut errors,
            );
        }
        if let Some(url) = &self.postgres_url {
            check_url_scheme(
                "dev.postgres_url",
                url,
                &["postgres", "postgresql"],
                &mut errors,
            );
        }

        if cfg!(target_os = "windows") && self.wasi_webgpu {
            errors.push("dev.wasi_webgpu is not supported on Windows".to_string());
        }
        if cfg!(target_arch = "s390x") && self.wasi_webgpu {
            errors.push("dev.wasi_webgpu is not supported on s390x".to_string());
        }
        if !cfg!(feature = "wasi-tls") && self.wasi_tls {
            errors.push("dev.wasi_tls needs a wash built with the `wasi-tls` feature".to_string());
        }

        for proposal in &self.wasm_proposals {
            if let Err(err) = proposal.parse::<wash_runtime::engine::WasmProposal>() {
                errors.push(format!("dev.wasm_proposals: {err}"));
            }
        }

        if let Err(err) =
            wash_runtime::engine::host_memory::parse_hostcall_fuel(self.hostcall_fuel.as_deref())
        {
            errors.push(format!("dev.hostcall_fuel: {err}"));
        }

        for comp in &self.components {
            if comp.name.trim().is_empty() {
                errors.push("dev.components contains an entry with empty name".to_string());
            }
            if let Err(err) = comp
                .source
                .to_source(&format!("dev.components['{}']", comp.name))
            {
                errors.push(format!("{err:#}"));
            }
        }

        match self.all_plugins() {
            Ok(plugins) => {
                for plugin in plugins.iter().filter(|p| p.is_component()) {
                    if let Err(err) = plugin.to_spec_unresolved() {
                        errors.push(format!("{err:#}"));
                    }
                }
            }
            Err(err) => errors.push(format!("{err:#}")),
        }

        if let Err(err) = self.service_source() {
            errors.push(format!("{err:#}"));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            bail!("{}", errors.join("\n"))
        }
    }
}

/// Load configuration with hierarchical merging
/// Order of precedence (lowest to highest):
/// 1. Default values
/// 2. Global config (~/.wash/config.yaml)
/// 3. Local project config (.wash/config.yaml)
/// 4. Environment variables (WASH_ prefix)
/// 5. Command line arguments
///
/// # Arguments
/// - `global_config_path`:
pub fn load_config<T>(
    global_config_path: &Path,
    project_dir: Option<&Path>,
    cli_args: Option<T>,
) -> Result<Config>
where
    T: Serialize + Into<Config>,
{
    load_config_with_defaults(global_config_path, project_dir, cli_args, Config::default())
}

/// Load configuration over command-specific defaults at the lowest precedence.
pub(crate) fn load_config_with_defaults<T>(
    global_config_path: &Path,
    project_dir: Option<&Path>,
    cli_args: Option<T>,
    defaults: Config,
) -> Result<Config>
where
    T: Serialize + Into<Config>,
{
    let mut figment = Figment::from(figment::providers::Serialized::defaults(defaults));

    // Global config file
    if global_config_path.exists() {
        figment = figment.merge(load_config_file(global_config_path)?);
    }

    // Local project config
    if let Some(project_dir) = project_dir {
        let project_config_path = locate_project_config(project_dir);
        if project_config_path.exists() {
            figment = figment.merge(load_config_file(&project_config_path)?);
        }
    }

    // Environment variables with WASH_ prefix
    figment = figment.merge(Env::prefixed("WASH_"));

    // TODO(#16): There's more testing to be done here to ensure that CLI args can override existing
    // config without replacing present values with empty values.
    if let Some(args) = cli_args {
        // Convert CLI args to configuration format
        let cli_config: Config = args.into();
        figment = figment.merge(figment::providers::Serialized::defaults(cli_config));
    }

    figment
        .extract()
        .context("failed to load wash configuration")
}

/// Parse a single config file at `path` and deserialize it into a [`Config`].
///
/// Unlike [`load_config`], this does not merge defaults, other config layers, or env
/// variables — it reflects exactly what is in the given file. Useful for validation.
pub fn load_config_from_file(path: &Path) -> Result<Config> {
    load_config_file(path)?
        .extract()
        .with_context(|| format!("failed to parse config from {}", path.display()))
}

fn load_config_file(file_path: &Path) -> Result<Figment> {
    let mut figment = Figment::new();

    match file_path.extension().and_then(|s| s.to_str()) {
        Some("yaml") | Some("yml") => {
            figment = figment.merge(Yaml::file_exact(file_path));
        }
        Some("json") => {
            figment = figment.merge(Json::file_exact(file_path));
        }
        Some("toml") => {
            figment = figment.merge(Toml::file_exact(file_path));
        }
        Some(ext) => {
            bail!("Unsupported global config file extension: {ext}");
        }
        None => {
            bail!(
                "Global config file has no extension: {}",
                file_path.display()
            );
        }
    }

    Ok(figment)
}

/// Save configuration to specified path
pub async fn save_config(config: &Config, path: &Path) -> Result<()> {
    // Ensure directory exists
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.with_context(|| {
            format!(
                "Failed to create config directory: {parent}",
                parent = parent.display()
            )
        })?;
    }

    let yaml_config =
        serde_saphyr::to_string(config).context("failed to serialize configuration")?;

    tokio::fs::write(path, yaml_config)
        .await
        .with_context(|| format!("failed to write config file: {}", path.display()))?;

    Ok(())
}

pub async fn generate_default_config(path: &Path, force: bool) -> Result<()> {
    generate_config(&Config::default(), path, force).await
}

/// Generate an example configuration file with illustrative build/dev/wit sections,
/// useful for the `wash config init` command.
pub async fn generate_example_config(path: &Path, force: bool) -> Result<()> {
    generate_config(&example_config(), path, force).await
}

/// Export `dev.environment` from the loaded wash config into the current
/// process via `std::env::set_var`. Must be called from `main()` *before*
/// plugins, so that values like `OTEL_*` and `RUST_LOG`
/// configured under `dev.environment` are visible to the tracing subscriber
/// (which reads `OTEL_*` and `RUST_LOG` at init time and never again).
///
/// Best-effort: if the global XDG config dir can't be determined or the
/// project config can't be loaded, returns silently. The tracing
/// subscriber isn't initialized at this point so we have nowhere to log.
///
/// # Safety
///
/// `std::env::set_var` is `unsafe` in the 2024 edition because it races
/// with concurrent `getenv` from other threads. Callers MUST invoke this
/// once, very early in `main()`, before any worker thread has begun
/// reading env vars.
#[allow(unsafe_code)]
pub fn apply_dev_environment(user_config_override: Option<&Path>, project_dir: &Path) {
    let global_config_path = match user_config_override {
        Some(path) => path.to_path_buf(),
        None => {
            let Ok(strategy) = etcetera::choose_app_strategy(etcetera::AppStrategyArgs {
                top_level_domain: "com.wasmcloud".to_string(),
                author: "wasmCloud Team".to_string(),
                app_name: "wash".to_string(),
            }) else {
                return;
            };
            locate_user_config(&etcetera::AppStrategy::config_dir(&strategy))
        }
    };

    let Ok(config) = load_config::<Config>(&global_config_path, Some(project_dir), None) else {
        return;
    };

    for (key, value) in &config.dev().environment {
        // SAFETY: see function-level docs.
        unsafe { std::env::set_var(key, value) };
    }
}

async fn generate_config(config: &Config, path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "Configuration file already exists at {}. Use --force to overwrite",
            path.display()
        );
    }

    let content = match path.extension().and_then(|e| e.to_str()) {
        Some("json") => {
            serde_json::to_string_pretty(config).context("failed to serialize config to JSON")?
        }
        Some("toml") => toml::to_string(config).context("failed to serialize config to TOML")?,
        _ => serde_saphyr::to_string(config).context("failed to serialize config to YAML")?,
    };

    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed to create config directory: {}", parent.display()))?;
    }

    tokio::fs::write(path, content)
        .await
        .with_context(|| format!("failed to write config file: {}", path.display()))?;

    info!(config_path = %path.display(), "generated configuration");
    Ok(())
}

/// Build an example [`Config`] populated with sensible build, dev, and wit values.
pub fn example_config() -> Config {
    Config {
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
        build: Some(BuildConfig {
            command: Some("cargo build --target wasm32-wasip2 --release".to_string()),
            env: HashMap::new(),
            component_path: Some(PathBuf::from(
                "target/wasm32-wasip2/release/component.wasm".to_string(),
            )),
        }),
        dev: Some(DevConfig {
            address: Some("0.0.0.0:8000".to_string()),
            service_file: Some(PathBuf::from("example/path/to/service.wasm")),
            components: vec![DevComponent::new(
                "example-sidecar",
                "example/path/to/sidecar.wasm",
            )],
            volumes: vec![DevVolume {
                host_path: PathBuf::from("./data"),
                guest_path: PathBuf::from("/data"),
            }],
            host_interfaces: vec![WitInterface {
                namespace: "wasi".to_string(),
                package: "http".to_string(),
                interfaces: HashSet::from_iter(["incoming-handler".to_string()]),
                version: Some(semver::Version::new(0, 2, 0)),
                config: Default::default(),
                name: None,
            }],
            data_nats_url: url::Url::parse("nats://127.0.0.1:4222").ok(),
            wasi_keyvalue_redis_url: url::Url::parse("redis://127.0.0.1:6379").ok(),
            wasi_keyvalue_path: Some(PathBuf::from("./data/keyvalue")),
            wasi_keyvalue_nats_url: url::Url::parse("nats://127.0.0.1:4222").ok(),
            wasi_blobstore_path: Some(PathBuf::from("./data/blobstore")),
            postgres_url: url::Url::parse("postgres://user:pass@127.0.0.1:5432").ok(),
            ..Default::default()
        }),
        host: None,
        new: None,
        wit: Some(WitConfig {
            registries: vec![],
            skip_fetch: false,
            wit_dir: Some(PathBuf::from("wit")),
            sources: HashMap::from_iter([
                (
                    "example:http".to_string(),
                    "https://example.com/wit.tar.gz".to_string(),
                ),
                (
                    "example:git".to_string(),
                    "git+https://github.com/user/repo.git".to_string(),
                ),
                (
                    "example:oci".to_string(),
                    "ghcr.io/user/package".to_string(),
                ),
            ]),
        }),
        workload: None,
        config_sources: BTreeMap::new(),
        secret_sources: BTreeMap::new(),
        trust_bundles: BTreeMap::new(),
        identities: BTreeMap::new(),
    }
}

/// Returns `url` with its username and password masked, for logs and errors.
pub(crate) fn redact_url(url: &url::Url) -> url::Url {
    let mut redacted = url.clone();
    // Both setters only fail on URLs that cannot carry credentials.
    if !redacted.username().is_empty() {
        let _ = redacted.set_username("REDACTED");
    }
    if redacted.password().is_some() {
        let _ = redacted.set_password(Some("REDACTED"));
    }
    redacted
}

fn check_url_scheme(field: &str, value: &url::Url, expected: &[&str], errors: &mut Vec<String>) {
    if expected.contains(&value.scheme()) {
        return;
    }

    errors.push(format!(
        "{field} '{}' has scheme '{}', expected one of: {}",
        redact_url(value),
        value.scheme(),
        expected.join(", ")
    ));
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::time::Duration;

    use super::*;

    fn published_service_port() -> wash_runtime::host::declared_port::DeclaredPort {
        wash_runtime::host::declared_port::DeclaredPort {
            name: "web".into(),
            port: 8080,
            protocol: Default::default(),
            publish: Some(31000),
            bind: None,
        }
    }

    #[test]
    fn service_ports_without_a_service_are_refused() {
        let config = DevConfig {
            service_ports: vec![published_service_port()],
            ..Default::default()
        };
        let err = config.validate_service_ports().unwrap_err().to_string();
        assert!(err.contains("no service to own them"), "got: {err}");
    }

    #[test]
    fn service_ports_with_a_service_are_accepted() {
        let dev_service = DevConfig {
            service: true,
            service_ports: vec![published_service_port()],
            ..Default::default()
        };
        dev_service.validate_service_ports().unwrap();
        let configured_service = DevConfig {
            service_file: Some(PathBuf::from("service.wasm")),
            service_ports: vec![published_service_port()],
            ..Default::default()
        };
        configured_service.validate_service_ports().unwrap();
        DevConfig::default().validate_service_ports().unwrap();
    }

    #[test]
    fn build_no_command_is_ok() {
        assert!(BuildConfig::default().validate().is_ok());
    }

    #[test]
    fn connection_quotas_default_when_unset() {
        let quotas = connection_quotas(None, None, None, None, None).unwrap();
        let defaults = wash_runtime::host::quota::QuotaLimits::default();
        assert_eq!(quotas.limits(), defaults);
    }

    #[test]
    fn connection_quotas_apply_overrides() {
        let quotas = connection_quotas(
            Some(64),
            Some(8),
            Some(16),
            Some(32),
            Some(Duration::from_millis(250)),
        )
        .unwrap();
        assert_eq!(quotas.limits().outbound_http, 8);
        assert_eq!(quotas.limits().outbound_sockets, 16);
        assert_eq!(quotas.limits().inbound_sockets, 32);
        assert_eq!(quotas.http_wait(), Duration::from_millis(250));
    }

    /// Each surface is its own ceiling, so filling one must leave the others
    /// alone — the property the unified quota exists to provide.
    #[test]
    fn connection_quotas_are_per_surface_and_per_guest() {
        let quotas = connection_quotas(None, Some(4), Some(1), Some(1), None).unwrap();
        let guest = quotas.for_guest("w-1");
        let _held = guest
            .try_acquire_outbound_socket()
            .expect("its one socket slot");
        assert!(
            guest.try_acquire_outbound_socket().is_none(),
            "sockets are at ceiling"
        );
        assert!(
            guest.try_acquire_inbound_socket().is_some(),
            "inbound must not be affected"
        );
        assert_eq!(
            guest.outbound_http_available(),
            4,
            "http must not be affected"
        );
        assert!(
            quotas
                .for_guest("w-2")
                .try_acquire_outbound_socket()
                .is_some(),
            "another guest has its own allowance"
        );
    }

    /// Every knob is a hard bound, so a zero would wedge that surface
    /// entirely — reject it at startup rather than at the first request.
    #[test]
    fn connection_quotas_reject_zero() {
        assert!(connection_quotas(Some(0), None, None, None, None).is_err());
        assert!(connection_quotas(None, Some(0), None, None, None).is_err());
        assert!(connection_quotas(None, None, Some(0), None, None).is_err());
        assert!(connection_quotas(None, None, None, Some(0), None).is_err());
        assert!(connection_quotas(None, None, None, None, Some(Duration::ZERO)).is_err());
    }

    /// A ceiling above `Semaphore::MAX_PERMITS` would panic inside
    /// `Semaphore::new`, so it must fail at startup instead.
    #[test]
    fn connection_quotas_reject_above_max_permits() {
        let max = tokio::sync::Semaphore::MAX_PERMITS;
        let over = max + 1;
        assert!(connection_quotas(Some(over), None, None, None, None).is_err());
        assert!(connection_quotas(None, Some(over), None, None, None).is_err());
        assert!(connection_quotas(None, None, Some(over), None, None).is_err());
        assert!(connection_quotas(None, None, None, Some(over), None).is_err());
        assert!(connection_quotas(Some(usize::MAX), None, None, None, None).is_err());
        assert!(connection_quotas(Some(max), Some(max), Some(max), Some(max), None).is_ok());
    }

    fn messaging_engine(memories: Option<u32>) -> wash_runtime::engine::Engine {
        let mut builder = wash_runtime::engine::Engine::builder()
            .without_max_process_memory()
            .with_pooling_allocator(false);
        if let Some(memories) = memories {
            // Install explicit limits so environment overrides cannot change
            // the test. Small table slots also keep Windows commit use low.
            let mut pool = wasmtime::PoolingAllocationConfig::default();
            pool.total_memories(memories)
                .total_core_instances(memories.saturating_mul(16))
                .total_tables(memories.saturating_mul(4))
                .total_component_instances(memories)
                .total_stacks(memories)
                .table_elements(1)
                .max_memory_size(1 << 16);
            builder = builder.with_pooling_config(pool);
        }
        builder.build().expect("messaging test engine should build")
    }

    #[test]
    fn wasmcloud_messaging_limits_reject_zero() {
        // Zero would silently mean "process no messages" — a host that looks
        // healthy and quietly consumes nothing. Better a startup error.
        let engine = messaging_engine(None);
        assert!(wasmcloud_messaging_limits(Some(0), Some(32), &engine).is_err());
        assert!(wasmcloud_messaging_limits(Some(128), Some(0), &engine).is_err());
    }

    #[test]
    fn wasmcloud_messaging_limits_reject_more_than_a_semaphore_can_hold() {
        // Above this the semaphore panics at startup, so an unchecked value is
        // not a large ceiling but an abort with a backtrace. `usize::MAX` is
        // what a fat-fingered "unlimited" looks like.
        let too_big = wash_runtime::plugin::wasmcloud_messaging::MessagingLimits::MAX_IN_FLIGHT + 1;
        let engine = messaging_engine(None);
        assert!(wasmcloud_messaging_limits(Some(too_big), None, &engine).is_err());
        assert!(wasmcloud_messaging_limits(None, Some(too_big), &engine).is_err());
        assert!(wasmcloud_messaging_limits(Some(usize::MAX), None, &engine).is_err());
    }

    #[test]
    fn within_max_permits_rejects_only_what_a_semaphore_cannot_hold() {
        let max = tokio::sync::Semaphore::MAX_PERMITS;
        assert!(within_max_permits(None, "x").is_ok());
        assert!(within_max_permits(Some(max), "x").is_ok());
        assert!(within_max_permits(Some(max + 1), "x").is_err());
        assert!(within_max_permits(Some(usize::MAX), "x").is_err());
    }

    #[test]
    fn wasmcloud_messaging_limits_apply_overrides() {
        let engine = messaging_engine(None);
        let limits =
            wasmcloud_messaging_limits(Some(64), Some(8), &engine).expect("valid ceilings");
        assert_eq!(limits.host_total(), 64);
        assert_eq!(limits.per_component_default(), 8);

        // An explicit ceiling wins over what the pool would have derived —
        // otherwise the flag would be advisory on a pooled host.
        let engine = messaging_engine(Some(256));
        let limits =
            wasmcloud_messaging_limits(Some(64), Some(8), &engine).expect("valid ceilings");
        assert_eq!(limits.host_total(), 64);
        assert_eq!(limits.per_component_default(), 8);
    }

    #[test]
    fn wasmcloud_messaging_limits_default_to_the_documented_pair() {
        // No flags and no pool to derive from: the pinned defaults stand.
        let engine = messaging_engine(None);
        let limits = wasmcloud_messaging_limits(None, None, &engine)
            .expect("the built-in defaults are valid");
        assert_eq!(limits.host_total(), 128);
        assert_eq!(limits.per_component_default(), 32);
    }

    #[test]
    fn setting_only_the_host_ceiling_still_moves_the_per_component_default() {
        // The operator-visible symptom of deriving the two independently:
        // `--wasmcloud-messaging-max-in-flight 1024` was accepted, the host
        // ceiling rose, and every component stayed pinned at the pool-derived
        // default — so on any host with fewer than ~31 messaging components the
        // flag changed nothing at all.
        let engine = messaging_engine(Some(256));
        let derived = wasmcloud_messaging_limits(None, None, &engine).expect("valid");
        let raised = wasmcloud_messaging_limits(Some(1024), None, &engine).expect("valid");
        assert_eq!(raised.host_total(), 1024);
        assert!(
            raised.per_component_default() > derived.per_component_default(),
            "raising only the host ceiling left the per-component default at {}",
            raised.per_component_default()
        );

        // Lowering it must not leave the per-component default stranded above
        // the total the operator just set.
        let lowered = wasmcloud_messaging_limits(Some(4), None, &engine).expect("valid");
        assert!(lowered.per_component_default() <= lowered.host_total());
    }

    #[test]
    fn wasmcloud_messaging_limits_do_not_over_commit_a_small_pool() {
        // A pool of 4 linear memories holds 4 components. The derived ceiling must not
        // exceed that: admitting 8 would fail at instantiation, which is the
        // exhaustion these ceilings exist to prevent.
        let engine = messaging_engine(Some(4));
        let limits = wasmcloud_messaging_limits(None, None, &engine).expect("valid");
        assert!(
            limits.host_total() <= 4,
            "a pool of 4 linear memories derived a ceiling of {} messages",
            limits.host_total()
        );
    }

    #[test]
    fn wasmcloud_messaging_limits_scale_with_the_pool() {
        // The point of deriving: a host told it is larger gets a larger
        // messaging ceiling, instead of the stock default silently binding.
        let stock_engine = messaging_engine(Some(32));
        let stock = wasmcloud_messaging_limits(None, None, &stock_engine).expect("valid");
        let big_engine = messaging_engine(Some(128));
        let big = wasmcloud_messaging_limits(None, None, &big_engine).expect("valid");
        assert!(
            big.host_total() > stock.host_total(),
            "raising --max-memories must raise the messaging ceiling: \
             {} vs {}",
            big.host_total(),
            stock.host_total()
        );
        // And the per-component ceiling never exceeds the host one, however the
        // pool is sized.
        for limits in [&stock, &big] {
            assert!(limits.per_component_default() <= limits.host_total());
        }
    }

    #[test]
    fn build_valid_command_is_ok() {
        let cfg = BuildConfig {
            command: Some("cargo build".to_string()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn build_empty_command_is_err() {
        let cfg = BuildConfig {
            command: Some("".to_string()),
            ..Default::default()
        };
        assert!(
            cfg.validate()
                .unwrap_err()
                .to_string()
                .contains("build.command")
        );
    }

    #[test]
    fn dev_environment_deserializes_from_yaml() {
        // Locks in the YAML contract surfaced to users:
        //
        //   dev:
        //     environment:
        //       KEY: value
        //
        // A regression here (e.g. someone adding `rename_all = "camelCase"`
        // to `DevConfig`, or moving the field) would silently drop user-
        // configured env vars at `wash dev` startup.
        let yaml = r#"
dev:
  environment:
    RUST_LOG: debug
    OTEL_EXPORTER_OTLP_ENDPOINT: http://localhost:4317
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let env = config.dev().environment;
        assert_eq!(env.get("RUST_LOG").map(String::as_str), Some("debug"));
        assert_eq!(
            env.get("OTEL_EXPORTER_OTLP_ENDPOINT").map(String::as_str),
            Some("http://localhost:4317")
        );
    }

    #[test]
    fn build_whitespace_command_is_err() {
        let cfg = BuildConfig {
            command: Some("   ".to_string()),
            ..Default::default()
        };
        assert!(
            cfg.validate()
                .unwrap_err()
                .to_string()
                .contains("build.command")
        );
    }

    #[test]
    fn shared_config_loading_defaults_to_deny_all_egress() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global.yaml");
        for yaml in [
            None,
            Some("workload: {}"),
            Some("workload:\n  config: {x: value}"),
        ] {
            if let Some(yaml) = yaml {
                std::fs::write(&global, yaml).unwrap();
            }
            let config = load_config::<Config>(&global, None, None).unwrap();
            let resolved = crate::workload::resolve_workload(&config, dir.path(), None).unwrap();
            assert!(resolved.allowed_hosts.is_empty());
            assert!(resolved.allowed_ip_name_lookups.is_empty());
            assert!(resolved.allowed_host_loopback_ports.is_empty());
        }
    }

    #[test]
    fn workload_yaml_uses_camel_case_for_renamed_fields() {
        // `WorkloadConfig`, `EnvironmentLayer`, and `ConfigSource` carry
        // `rename_all = "camelCase"`. Users write `configFrom` / `secretFrom`
        // / `allowedHosts` / `fromEnv` in YAML; if a refactor drops one of
        // those `rename_all` attributes, the camelCase keys get silently
        // dropped (parses fine, fields stay default). Pin the contract.
        let yaml = r#"
workload:
  environment:
    config:
      INLINE_KEY: inline_value
    configFrom:
      - app
    secretFrom:
      - creds
  config:
    flag: "on"
  allowedHosts:
    - https://api.example.com
  allowedIpNameLookups:
    - "*.example.com"
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let workload = config.workload.expect("workload should parse");

        let env = workload
            .environment
            .expect("environment layer should parse");
        assert_eq!(env.config.get("INLINE_KEY").unwrap(), "inline_value");
        assert_eq!(env.config_from, vec!["app".to_string()]);
        assert_eq!(env.secret_from, vec!["creds".to_string()]);

        assert_eq!(workload.config.get("flag").unwrap(), "on");
        assert_eq!(
            workload.allowed_hosts,
            vec!["https://api.example.com".parse().unwrap()]
        );
        assert_eq!(
            workload.allowed_ip_name_lookups,
            vec!["*.example.com".parse().unwrap()]
        );
    }

    #[test]
    fn dev_default_is_valid() {
        assert!(DevConfig::default().validate().is_ok());
    }

    #[test]
    fn dev_wasm_proposals_are_validated() {
        let valid = DevConfig {
            wasm_proposals: vec!["component-model-threading".to_string()],
            ..Default::default()
        };
        assert!(valid.validate().is_ok());

        let invalid = DevConfig {
            wasm_proposals: vec!["not-a-proposal".to_string()],
            ..Default::default()
        };
        let err = invalid.validate().unwrap_err().to_string();
        assert!(err.contains("dev.wasm_proposals"), "{err}");
        assert!(err.contains("component-model-threading"), "{err}");
    }

    #[test]
    fn dev_hostcall_fuel_is_validated() {
        let cfg = |raw: &str| DevConfig {
            hostcall_fuel: Some(raw.to_string()),
            ..Default::default()
        };
        assert!(cfg("256MiB").validate().is_ok());
        assert!(cfg("  ").validate().is_ok());
        let err = cfg("0").validate().unwrap_err().to_string();
        assert!(
            err.contains("dev.hostcall_fuel: must be greater than zero"),
            "{err}"
        );
        let err = cfg("abc").validate().unwrap_err().to_string();
        assert!(err.contains("dev.hostcall_fuel"), "{err}");
    }

    #[test]
    fn dev_valid_address_is_ok() {
        let cfg = DevConfig {
            address: Some("0.0.0.0:8080".to_string()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dev_invalid_address_is_err() {
        let cfg = DevConfig {
            address: Some("not-an-address".to_string()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("dev.address"));
    }

    #[test]
    fn dev_tls_cert_without_key_is_err() {
        let cfg = DevConfig {
            tls_cert_path: Some("cert.pem".into()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("tls_cert_path"));
    }

    #[test]
    fn dev_tls_reload_interval_is_validated() {
        let tls = |interval: &str| DevConfig {
            tls_cert_path: Some("cert.pem".into()),
            tls_key_path: Some("key.pem".into()),
            tls_reload_interval: Some(interval.to_string()),
            ..Default::default()
        };
        for valid in ["1s", "1000ms", "30s"] {
            assert!(tls(valid).validate().is_ok(), "{valid}");
        }
        for bad in ["0", "1ns", "999ms", "soon"] {
            let err = tls(bad).validate().unwrap_err().to_string();
            assert!(err.contains("dev.tls_reload_interval"), "{err}");
        }
        let cfg = DevConfig {
            tls_reload_interval: Some("30s".to_string()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("dev.tls_reload_interval"), "{err}");
    }

    #[test]
    fn dev_tls_ca_requires_a_serving_certificate() {
        let cfg = DevConfig {
            tls_ca_path: Some("ca.pem".into()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("dev.tls_ca_path"), "{err}");
    }

    #[test]
    fn dev_tls_key_without_cert_is_err() {
        let cfg = DevConfig {
            tls_key_path: Some("key.pem".into()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("tls_key_path"));
    }

    #[test]
    fn dev_tls_both_set_is_ok() {
        let cfg = DevConfig {
            tls_cert_path: Some("cert.pem".into()),
            tls_key_path: Some("key.pem".into()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dev_redis_wrong_scheme_is_err() {
        let cfg = DevConfig {
            wasi_keyvalue_redis_url: Some(url::Url::parse("http://localhost:6379").unwrap()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("wasi_keyvalue_redis_url"));
    }

    #[test]
    fn dev_redis_valid_scheme_is_ok() {
        let cfg = DevConfig {
            wasi_keyvalue_redis_url: Some(url::Url::parse("redis://127.0.0.1:6379").unwrap()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dev_rediss_valid_scheme_is_ok() {
        let cfg = DevConfig {
            wasi_keyvalue_redis_url: Some(url::Url::parse("rediss://127.0.0.1:6380").unwrap()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dev_nats_wrong_scheme_is_err() {
        let cfg = DevConfig {
            wasi_keyvalue_nats_url: Some(url::Url::parse("http://localhost:4222").unwrap()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("wasi_keyvalue_nats_url"));
    }

    #[test]
    fn dev_nats_valid_scheme_is_ok() {
        let cfg = DevConfig {
            wasi_keyvalue_nats_url: Some(url::Url::parse("nats://127.0.0.1:4222").unwrap()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dev_data_nats_wrong_scheme_is_err() {
        let cfg = DevConfig {
            data_nats_url: Some(url::Url::parse("http://localhost:4222").unwrap()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("data_nats_url"));
    }

    #[test]
    fn dev_data_nats_valid_scheme_is_ok() {
        let cfg = DevConfig {
            data_nats_url: Some(url::Url::parse("nats://127.0.0.1:4222").unwrap()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dev_postgres_wrong_scheme_is_err() {
        let cfg = DevConfig {
            postgres_url: Some(url::Url::parse("mysql://localhost/db").unwrap()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("postgres_url"));
    }

    #[test]
    fn dev_wrong_scheme_error_redacts_credentials() {
        let cfg = DevConfig {
            wasi_keyvalue_redis_url: Some(
                url::Url::parse("http://alice:hunter2@localhost:6379").unwrap(),
            ),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(!err.contains("alice"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
        assert!(err.contains("REDACTED:REDACTED@localhost:6379"), "{err}");
    }

    #[test]
    fn redact_url_masks_only_present_credentials() {
        let url = url::Url::parse("rediss://:secret@cache:6380/0?timeout=5").unwrap();
        assert_eq!(
            redact_url(&url).as_str(),
            "rediss://:REDACTED@cache:6380/0?timeout=5"
        );
        let url = url::Url::parse("nats://127.0.0.1:4222").unwrap();
        assert_eq!(redact_url(&url), url);
    }

    #[test]
    fn dev_postgres_valid_scheme_is_ok() {
        let cfg = DevConfig {
            postgres_url: Some(url::Url::parse("postgres://user:pass@localhost/db").unwrap()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dev_postgresql_valid_scheme_is_ok() {
        let cfg = DevConfig {
            postgres_url: Some(url::Url::parse("postgresql://user:pass@localhost/db").unwrap()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dev_component_empty_name_is_err() {
        let cfg = DevConfig {
            components: vec![DevComponent::new("  ", "comp.wasm")],
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("dev.components"));
    }

    #[test]
    fn dev_component_empty_file_is_err() {
        let cfg = DevConfig {
            components: vec![DevComponent::new("sidecar", "")],
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("`file` source is empty"), "{err}");
    }

    #[test]
    fn dev_component_valid_is_ok() {
        let cfg = DevConfig {
            components: vec![
                DevComponent::new("sidecar", "sidecar.wasm"),
                DevComponent::from_source(
                    "pulled",
                    ComponentSourceConfig::image("ghcr.io/acme/sidecar:1"),
                ),
            ],
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dev_component_ambiguous_source_is_err() {
        // Both sources, then neither, then a pull policy on a file.
        for source in [
            ComponentSourceConfig {
                file: Some("sidecar.wasm".into()),
                image: Some("ghcr.io/acme/sidecar:1".into()),
                pull_policy: None,
            },
            ComponentSourceConfig::default(),
            ComponentSourceConfig {
                file: Some("sidecar.wasm".into()),
                image: None,
                pull_policy: Some("always".into()),
            },
            ComponentSourceConfig {
                file: None,
                image: Some("ghcr.io/acme/sidecar:1".into()),
                pull_policy: Some("sometimes".into()),
            },
        ] {
            let cfg = DevConfig {
                components: vec![DevComponent::from_source("sidecar", source)],
                ..Default::default()
            };
            let err = cfg.validate().unwrap_err().to_string();
            assert!(err.contains("dev.components['sidecar']"), "{err}");
        }
    }

    #[test]
    fn dev_component_image_source_parses_from_yaml() {
        // `image` / `pullPolicy` are flattened alongside `file`, so a sidecar
        // names its wasm exactly the way a host plugin does.
        let yaml = r#"
dev:
  components:
    - name: sidecar
      image: ghcr.io/acme/sidecar:1.0.0
      pullPolicy: always
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let dev = config.dev();
        let source = dev.components[0].source.to_source("sidecar").unwrap();
        assert_eq!(
            source,
            ComponentSource::Oci {
                image: "ghcr.io/acme/sidecar:1.0.0".into(),
                pull_policy: OciPullPolicy::Always,
            }
        );
    }

    #[test]
    fn dev_service_takes_a_file_or_an_image_but_not_both() {
        let none = DevConfig::default();
        assert!(none.service_source().unwrap().is_none());

        let file = DevConfig {
            service_file: Some("service.wasm".into()),
            ..Default::default()
        };
        assert_eq!(
            file.service_source().unwrap(),
            Some(ComponentSource::File("service.wasm".into()))
        );

        let image = DevConfig {
            service_image: Some("ghcr.io/acme/svc:1".into()),
            service_pull_policy: Some("always".into()),
            ..Default::default()
        };
        assert_eq!(
            image.service_source().unwrap(),
            Some(ComponentSource::Oci {
                image: "ghcr.io/acme/svc:1".into(),
                pull_policy: OciPullPolicy::Always,
            })
        );

        let both = DevConfig {
            service_file: Some("service.wasm".into()),
            service_image: Some("ghcr.io/acme/svc:1".into()),
            ..Default::default()
        };
        assert!(both.service_source().is_err());
        assert!(both.validate().is_err());
    }

    #[test]
    fn dev_component_overrides_parse_from_yaml() {
        // Per-component overrides use the same camelCase shape as the
        // `workload:` block (and the k8s `localResources` they mirror).
        let yaml = r#"
dev:
  components:
    - name: hello
      file: hello.wasm
      environment:
        config:
          MY_ENV_VAR: hello
        configFrom:
          - shared
      config:
        flag: "on"
      allowedHosts:
        - https://api.example.com
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let dev = config.dev();
        let component = &dev.components[0];
        let env = component.environment.as_ref().unwrap();
        assert_eq!(env.config.get("MY_ENV_VAR").unwrap(), "hello");
        assert_eq!(env.config_from, vec!["shared".to_string()]);
        assert_eq!(component.config.get("flag").unwrap(), "on");
        assert_eq!(
            component.allowed_hosts.as_deref().unwrap(),
            &["https://api.example.com".parse().unwrap()]
        );

        // Omitting all three leaves the overrides empty (inherit workload).
        let yaml = "dev:\n  components:\n    - name: hello\n      file: hello.wasm\n";
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let dev = config.dev();
        let component = &dev.components[0];
        assert!(component.environment.is_none());
        assert!(component.config.is_empty());
        assert!(component.allowed_hosts.is_none());
    }

    #[test]
    fn dev_host_plugins_parse_from_yaml_and_convert_to_spec() {
        // The `dev.host_plugins` key follows DevConfig's snake_case; each entry's
        // fields follow the camelCase used by other nested dev structs.
        let yaml = r#"
dev:
  host_plugins:
    - id: acme-kv
      file: ./build/kv_plugin.wasm
      maxRestarts: 3
      allowedHostLoopbackPorts: [9000]
    - id: acme-widgets
      image: ghcr.io/acme/widgets:1.2.0
      pullPolicy: ifNotPresent
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let dev = config.dev();
        assert_eq!(dev.host_plugins.len(), 2);

        let kv = dev.host_plugins[0].to_spec_unresolved().unwrap();
        assert_eq!(kv.id, "acme-kv");
        assert_eq!(
            kv.source,
            ComponentSource::File("./build/kv_plugin.wasm".into())
        );
        assert_eq!(kv.max_restarts, Some(3));
        assert_eq!(
            &*kv.allowed_host_loopback_ports,
            &[AllowedLoopbackPort::tcp(9000)]
        );

        let widgets = dev.host_plugins[1].to_spec_unresolved().unwrap();
        assert_eq!(
            widgets.source,
            ComponentSource::image("ghcr.io/acme/widgets:1.2.0")
        );
    }

    /// The shape an operator writes for `wasmcloud:nats` since it is a
    /// `host.plugins` entry like any other. A renamed or moved field would
    /// leave the block silently ignored, and every workload would fall back to
    /// the bare data-plane address with no grant — visible only as denied
    /// calls.
    #[test]
    fn wasmcloud_nats_declares_its_bindings_under_host_plugins() {
        let yaml = r#"
secrets:
  orders-nats-creds:
    inline:
      creds: /etc/nats/orders.creds
host:
  plugins:
    - id: wasmcloud-nats
      config:
        servers: nats://nats.default.svc:4222
      bindings:
        orders:
          config:
            subject-allow: orders.processed,orders.received
            stream-allow: ORDERS,PROCESSED
            bucket-allow: order-totals
          secretFrom:
            - orders-nats-creds
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let bindings = config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect("the declaration must resolve");
        let declared = bindings.for_plugin("wasmcloud-nats");
        assert_eq!(declared.binding_names().collect::<Vec<_>>(), ["orders"]);
        assert_eq!(
            declared.workload_config(),
            wash_runtime::plugin::WorkloadConfigPolicy::Deny,
            "`wash host` denies by default"
        );

        let resolved = declared
            .resolve(
                "orders",
                &Default::default(),
                &wash_runtime::plugin::wasmcloud_nats::binding_schema(),
                wash_runtime::plugin::bindings::never_narrows(),
            )
            .expect("a workload that asks for `orders` is served");

        // The base reaches the named binding, the grants come with it, and the
        // credential arrives from the secrets catalog rather than a manifest.
        assert_eq!(
            resolved.get("servers"),
            Some("nats://nats.default.svc:4222")
        );
        assert_eq!(
            resolved.get("subject-allow"),
            Some("orders.processed,orders.received")
        );
        assert_eq!(resolved.get("creds"), Some("/etc/nats/orders.creds"));
    }

    /// The S3 blobstore backend takes its credentials the same way: from the
    /// secrets catalog through `secretFrom`, never from a workload's own
    /// config, since every S3 key is host-owned under `deny`.
    #[cfg(feature = "wasm_component_model_implements")]
    #[tokio::test]
    async fn s3_blobstore_credentials_arrive_through_secret_from() {
        use wash_runtime::plugin::HostPlugin;
        use wash_runtime::plugin::multiplex::BackendProvider;
        use wash_runtime::plugin::wasi_blobstore::{MultiplexedBlobstore, S3BlobProvider};

        let yaml = r#"
secrets:
  s3-assets:
    inline:
      AWS_ACCESS_KEY_ID: AKIA-FROM-THE-CATALOG
      AWS_SECRET_ACCESS_KEY: secret-from-the-catalog
host:
  plugins:
    - id: wasi-blobstore-multiplexed
      bindings:
        assets:
          config:
            backend: s3
            region: eu-central-1
          secretFrom:
            - s3-assets
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let bindings = config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect("the declaration must resolve");
        let declared = bindings.for_plugin("wasi-blobstore-multiplexed");
        let schema = MultiplexedBlobstore::new().binding_schema();

        let resolved = declared
            .resolve(
                "assets",
                &wash_runtime::wit::Config::new(),
                &schema,
                wash_runtime::plugin::bindings::never_narrows(),
            )
            .expect("a workload that asks for `assets` is served");
        assert_eq!(
            resolved.get("AWS_ACCESS_KEY_ID"),
            Some("AKIA-FROM-THE-CATALOG"),
            "the credential arrives from the secrets catalog"
        );
        // The S3 backend accepts the resolved binding as it stands: the
        // catalog's env-var names are spellings it reads.
        assert!(S3BlobProvider.instantiate(&resolved, None).await.is_ok());

        // A workload cannot bring or replace a credential itself.
        let err = declared
            .resolve(
                "assets",
                &wash_runtime::wit::Config::from([("aws_secret_access_key", "from-the-manifest")]),
                &schema,
                wash_runtime::plugin::bindings::never_narrows(),
            )
            .expect_err("a workload-written credential is refused under `deny`")
            .to_string();
        assert!(err.contains("aws_secret_access_key"), "got: {err}");
        assert!(!err.contains("from-the-manifest"), "got: {err}");
    }

    /// The old block is an error, not an ignored key. Serde drops unknown
    /// fields, so an operator who upgrades with `host.wasmcloudNats` still in
    /// place would otherwise start a host that silently serves no binding, no
    /// credential and no grant.
    #[test]
    fn the_removed_wasmcloud_nats_block_is_refused_by_name() {
        let yaml = r#"
host:
  wasmcloudNats:
    config:
      servers: nats://nats.default.svc:4222
    bindings:
      orders:
        config:
          subject-allow: orders.>
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let err = config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect_err("the removed block must be refused")
            .to_string();
        assert!(err.contains("host.wasmcloudNats"), "got: {err}");
        assert!(err.contains("id: wasmcloud-nats"), "got: {err}");

        let dev_yaml = r#"
dev:
  wasmcloud_nats:
    config:
      servers: nats://127.0.0.1:4222
"#;
        let config: Config = serde_saphyr::from_str(dev_yaml).unwrap();
        let err = config
            .dev()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect_err("the removed block must be refused under dev too")
            .to_string();
        assert!(err.contains("dev.wasmcloud_nats"), "got: {err}");
    }

    /// `wash dev` leaves a manifest free to describe its own binding, and that
    /// has to hold for a plugin nobody wrote a `dev.plugins` entry for —
    /// `wasmcloud:nats` is the plugin with a closed schema, so a `deny` here
    /// refuses exactly the self-contained manifest dev exists to run.
    #[test]
    fn dev_allows_a_plugin_it_declares_nothing_for() {
        let config: Config = serde_saphyr::from_str("dev: {}").unwrap();
        let bindings = config
            .dev()
            .to_plugin_bindings(&config, Path::new("."), None)
            .unwrap();
        assert_eq!(
            bindings
                .for_plugin(wash_runtime::plugin::wasmcloud_nats::PLUGIN_NATS_ID)
                .workload_config(),
            wash_runtime::plugin::WorkloadConfigPolicy::Allow,
        );
        // And the set a front end layers its own flag defaults onto, which is
        // the one `wash dev` actually hands the host.
        assert_eq!(
            bindings
                .for_plugin(wash_runtime::plugin::wasmcloud_nats::PLUGIN_NATS_ID)
                .workload_config(),
            wash_runtime::plugin::WorkloadConfigPolicy::Allow,
        );

        // `wash host` is the other way round, for the same reason it always
        // was: there an operator exists, so there is a boundary to enforce.
        let config: Config = serde_saphyr::from_str("host: {}").unwrap();
        assert_eq!(
            config
                .host()
                .to_plugin_bindings(&config, Path::new("."), None)
                .unwrap()
                .for_plugin(wash_runtime::plugin::wasmcloud_nats::PLUGIN_NATS_ID)
                .workload_config(),
            wash_runtime::plugin::WorkloadConfigPolicy::Deny,
        );
    }

    /// A component plugin's volumes and mounts reach its spec as written,
    /// `readOnly` defaulting to read-write like a workload's mount.
    #[test]
    fn host_plugin_volumes_parse_from_yaml_and_convert_to_spec() {
        use wash_runtime::types::{HostPathVolume, Volume, VolumeMount, VolumeType};
        let yaml = r#"
host:
  plugins:
    - id: model-server
      file: ./build/model_server.wasm
      volumes:
        - name: models
          hostPath:
            path: ./models
        - name: cache
          hostPath:
            path: /var/cache/models
      volumeMounts:
        - name: models
          mountPath: /models
          readOnly: true
        - name: cache
          mountPath: /cache
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let spec = config.host().plugins[0].to_spec_unresolved().unwrap();
        let host_path = |name: &str, path: &str| Volume {
            name: name.into(),
            volume_type: VolumeType::HostPath(HostPathVolume {
                local_path: path.into(),
            }),
        };
        assert_eq!(
            &*spec.volumes,
            &[
                host_path("models", "./models"),
                host_path("cache", "/var/cache/models"),
            ]
        );
        assert_eq!(
            &*spec.volume_mounts,
            &[
                VolumeMount {
                    name: "models".into(),
                    mount_path: "/models".into(),
                    read_only: true,
                },
                VolumeMount {
                    name: "cache".into(),
                    mount_path: "/cache".into(),
                    read_only: false,
                },
            ]
        );
    }

    /// A key the entry does not know is refused rather than dropped: a
    /// misspelled `readOnly` would otherwise leave the mount read-write.
    #[test]
    fn a_plugin_volume_entry_refuses_unknown_keys() {
        let cases = [
            (
                "a misspelled readOnly on a mount",
                "volumeMounts: [{name: models, mountPath: /models, readonly: true}]",
                "readonly",
            ),
            (
                "readOnly on the volume instead of the mount",
                "volumes: [{name: models, hostPath: {path: ./models}, readOnly: true}]",
                "readOnly",
            ),
            (
                "a key hostPath does not have",
                "volumes: [{name: models, hostPath: {path: ./models, type: Directory}}]",
                "type",
            ),
        ];
        for (what, entry, key) in cases {
            let yaml = format!(
                "host:\n  plugins:\n    - id: model-server\n      file: ./m.wasm\n      {entry}\n"
            );
            let err = match serde_saphyr::from_str::<Config>(&yaml) {
                Ok(_) => panic!("{what} must be refused"),
                Err(err) => err.to_string(),
            };
            assert!(
                err.contains(&format!("unknown field `{key}`")),
                "{what}: {err}"
            );
        }
    }

    /// An `emptyDir` volume parses, so it is refused as unsupported rather
    /// than as a key the entry does not know.
    #[test]
    fn a_plugin_empty_dir_volume_is_refused_as_unsupported() {
        let yaml = r#"
host:
  plugins:
    - id: model-server
      file: ./build/model_server.wasm
      volumes:
        - name: scratch
          emptyDir: {sizeLimit: 1Gi}
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let err = config.host().plugins[0]
            .to_spec_unresolved()
            .expect_err("an emptyDir volume must be refused")
            .to_string();
        assert!(
            err.contains("volume 'scratch' is an emptyDir") && err.contains("do not support yet"),
            "got: {err}"
        );
    }

    /// A volume declaration the loader would refuse is refused when the config
    /// is read, naming the config entry, before any directory is opened.
    #[test]
    fn a_bad_plugin_volume_declaration_is_refused_when_read() {
        let cases = [
            (
                "volumes: [{name: models, hostPath: {path: ./models}}]\n      \
                 volumeMounts: [{name: models, mountPath: models}]",
                "must be absolute",
            ),
            (
                "volumes: [{name: models, hostPath: {path: ./models}}]\n      \
                 volumeMounts: [{name: models, mountPath: /a/../models}]",
                "must not contain",
            ),
            (
                "volumes: [{name: models, hostPath: {path: ./models}}]\n      \
                 volumeMounts: [{name: weights, mountPath: /models}]",
                "does not declare",
            ),
            (
                "volumes: [{name: models, hostPath: {path: ./a}}, \
                 {name: models, hostPath: {path: ./b}}]",
                "two volumes are named 'models'",
            ),
            (
                "volumes: [{name: models, hostPath: {path: ./models}}]\n      \
                 volumeMounts: [{name: models, mountPath: /m}, {name: models, mountPath: /m/}]",
                "two volumeMounts mount at",
            ),
        ];
        for (entry, expected) in cases {
            let yaml = format!(
                "host:\n  plugins:\n    - id: model-server\n      file: ./m.wasm\n      {entry}\n"
            );
            let config: Config = serde_saphyr::from_str(&yaml).unwrap();
            let err = config.host().plugins[0]
                .to_spec_unresolved()
                .expect_err("the declaration must be refused")
                .to_string();
            assert!(err.contains(expected), "expected {expected:?}, got: {err}");
            assert!(
                err.contains("host.plugins 'model-server'"),
                "error should name the entry: {err}"
            );
        }
    }

    /// Only `hostPath` volumes are supported, so a volume without one is
    /// refused rather than dropped.
    #[test]
    fn a_plugin_volume_without_a_host_path_is_refused() {
        let yaml = r#"
host:
  plugins:
    - id: model-server
      file: ./build/model_server.wasm
      volumes:
        - name: scratch
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let err = config.host().plugins[0]
            .to_spec_unresolved()
            .expect_err("a volume without a hostPath must be refused")
            .to_string();
        assert!(
            err.contains("volume 'scratch' has no `hostPath`"),
            "got: {err}"
        );
    }

    /// A native plugin's store is the workload's, so a volume declared on its
    /// entry would preopen nothing.
    #[test]
    fn a_native_entry_refuses_volumes() {
        let yaml = r#"
host:
  plugins:
    - id: wasmcloud-nats
      volumes:
        - name: models
          hostPath:
            path: ./models
      volumeMounts:
        - name: models
          mountPath: /models
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let err = config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect_err("volumes on a native entry must be refused")
            .to_string();
        assert!(err.contains("`volumes`, `volumeMounts`"), "got: {err}");
    }

    /// A native entry may declare egress, but not component lifecycle fields.
    #[test]
    fn a_native_entry_refuses_component_only_fields() {
        let yaml = r#"
host:
  plugins:
    - id: wasmcloud-nats
      maxRestarts: 3
      allowedHosts: ["nats.internal"]
      allowedHostLoopbackPorts: [4222]
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let err = config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect_err("component-only fields on a native entry must be refused")
            .to_string();
        assert!(err.contains("`maxRestarts`"), "got: {err}");

        let yaml = r#"
host:
  plugins:
    - id: wasmcloud-nats
      allowedHosts: ["nats://nats.internal:4222"]
      allowedIpNameLookups: ["nats.internal"]
      allowedHostLoopbackPorts: [4222]
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let bindings = config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect("native egress policy is valid");
        let policy = bindings
            .for_plugin("wasmcloud-nats")
            .egress_policy(&wash_runtime::sockets::policy::SocketPolicy {
                host_loopback_enabled: true,
                ..Default::default()
            })
            .expect("egress policy is retained");
        policy
            .check_url(
                "nats://nats.internal:4222",
                wash_runtime::host::declared_port::Protocol::Tcp,
                4222,
            )
            .unwrap();

        // An entry that names no list declares no ceiling, so the plugin stays
        // unmanaged. Declaring an empty one instead would be deny-all, and
        // would cut off every plugin an operator configured for some other
        // reason — a binding, a `workloadConfig` — the moment they upgraded.
        let yaml = r#"
host:
  plugins:
    - id: wasmcloud-nats
      workloadConfig: allow
      bindings:
        primary:
          config:
            servers: nats://127.0.0.1:4222
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let bindings = config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect("an entry with no egress list is valid");
        assert!(
            bindings
                .for_plugin("wasmcloud-nats")
                .egress_policy(&wash_runtime::sockets::policy::SocketPolicy::default())
                .is_none(),
            "an entry with no egress list must not declare a ceiling"
        );

        // The same fields are fine once the entry names a source.
        let yaml = r#"
host:
  plugins:
    - id: wasmcloud-secrets
      image: ghcr.io/wasmcloud/plugins/secrets:0.1.0
      maxRestarts: 3
      allowedHosts: ["vault.internal"]
      allowedHostLoopbackPorts: [8200]
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect("a component entry may set them");
    }

    #[test]
    fn figment_loads_integer_loopback_ports() {
        let dir = tempfile::tempdir().unwrap();
        let wash_dir = dir.path().join(crate::cli::CONFIG_DIR_NAME);
        std::fs::create_dir(&wash_dir).unwrap();
        std::fs::write(
            wash_dir.join("config.yaml"),
            r#"
host:
  plugins:
    - id: wasmcloud-nats
      allowedHostLoopbackPorts: [5432, 53/udp]
"#,
        )
        .unwrap();

        let loaded = load_config::<Config>(&dir.path().join("global.yaml"), Some(dir.path()), None)
            .expect("Figment accepts integer loopback ports");
        assert_eq!(
            loaded.host().plugins[0].allowed_host_loopback_ports,
            [AllowedLoopbackPort::tcp(5432), AllowedLoopbackPort::udp(53)]
        );
    }

    /// A binding under an empty name is refused: the unnamed binding is
    /// configured by the entry itself, so an empty key is a typo that would
    /// otherwise be silently unreachable.
    #[test]
    fn a_binding_with_an_empty_name_is_refused() {
        let yaml = r#"
host:
  plugins:
    - id: wasmcloud-nats
      bindings:
        "":
          config:
            subject-allow: orders.>
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect_err("an empty binding name must be refused");
    }

    /// `wash dev` reads the same entry shape under its own snake_case key, and
    /// leaves the policy at `allow` so a project's manifest stays runnable on
    /// its own.
    #[test]
    fn dev_plugins_default_to_allow() {
        let yaml = r#"
dev:
  data_nats_url: nats://127.0.0.1:4222
  plugins:
    - id: wasmcloud-nats
      config:
        servers: nats://127.0.0.1:4322
      bindings:
        orders:
          config:
            subject-allow: orders.>
    - id: wasmcloud-postgres
      workloadConfig: deny
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let bindings = config
            .dev()
            .to_plugin_bindings(&config, Path::new("."), None)
            .expect("the declaration must resolve");

        let nats = bindings.for_plugin("wasmcloud-nats");
        assert_eq!(
            nats.workload_config(),
            wash_runtime::plugin::WorkloadConfigPolicy::Allow,
            "dev leaves a manifest free to describe its own binding"
        );
        assert_eq!(
            nats.host_layer("orders").get("servers"),
            Some("nats://127.0.0.1:4322")
        );

        assert_eq!(
            bindings.for_plugin("wasmcloud-postgres").workload_config(),
            wash_runtime::plugin::WorkloadConfigPolicy::Deny,
            "an explicit `deny` is how a developer rehearses the production posture"
        );
    }

    #[test]
    fn host_plugins_is_a_deprecated_alias_that_still_loads() {
        // The shape from before `host.plugins` existed keeps working, merged
        // with (not replaced by) the new key.
        let yaml = r#"
host:
  plugins:
    - id: wasmcloud-nats
      workloadConfig: deny
      config:
        servers: nats://nats.default.svc:4222
  hostPlugins:
    - id: etcd-secrets
      image: ghcr.io/example/etcd-secrets:1.0.0
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let host = config.host();
        let ids: Vec<&str> = host
            .all_plugins()
            .unwrap()
            .iter()
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(ids, ["wasmcloud-nats", "etcd-secrets"]);

        // Only the entry with a source is loaded as a component.
        let components: Vec<&str> = host
            .component_plugins()
            .unwrap()
            .iter()
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(components, ["etcd-secrets"]);
    }

    #[test]
    fn a_native_entry_under_the_deprecated_alias_says_where_it_goes() {
        let yaml = r#"
host:
  hostPlugins:
    - id: wasmcloud-nats
      config:
        servers: nats://nats:4222
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let err = config.host().all_plugins().unwrap_err().to_string();
        assert!(err.contains("host.plugins"), "got: {err}");
        assert!(err.contains("deprecated"), "got: {err}");
    }

    #[test]
    fn a_plugin_id_declared_in_both_lists_is_refused() {
        let yaml = r#"
host:
  plugins:
    - id: etcd-secrets
      image: ghcr.io/example/etcd-secrets:1.0.0
  hostPlugins:
    - id: etcd-secrets
      image: ghcr.io/example/etcd-secrets:2.0.0
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let err = config.host().all_plugins().unwrap_err().to_string();
        assert!(err.contains("more than once"), "got: {err}");
    }

    #[test]
    fn plugin_bindings_resolve_config_from_and_secret_from_per_binding() {
        // The shape from the design: a native entry configured host-wide, with
        // a named binding layering its own grants and credentials on top.
        let yaml = r#"
configs:
  orders-grants:
    inline:
      stream-allow: ORDERS
secrets:
  orders-nats-creds:
    inline:
      creds: /etc/nats/orders.creds
host:
  plugins:
    - id: wasmcloud-nats
      workloadConfig: deny
      hostOwnedKeys: [inbox-prefix]
      config:
        servers: nats://nats.default.svc:4222
      bindings:
        orders:
          config:
            subject-allow: orders.processed,orders.received
          configFrom: [orders-grants]
          secretFrom: [orders-nats-creds]
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let entry = &config.host().plugins[0];
        assert_eq!(entry.workload_config, Some(WorkloadConfigPolicy::Deny));
        assert!(!entry.is_component());

        let set = entry
            .to_binding_set(
                &config,
                Path::new("."),
                None,
                WorkloadConfigPolicy::Deny,
                &load_tls_catalog(&config, Path::new(".")).unwrap(),
            )
            .unwrap();
        assert_eq!(
            set.workload_config(),
            wash_runtime::plugin::WorkloadConfigPolicy::Deny
        );
        assert_eq!(set.binding_names().collect::<Vec<_>>(), ["orders"]);

        let layer = set.host_layer("orders");
        assert_eq!(layer.get("servers"), Some("nats://nats.default.svc:4222"));
        assert_eq!(
            layer.get("subject-allow"),
            Some("orders.processed,orders.received")
        );
        assert_eq!(layer.get("stream-allow"), Some("ORDERS"));
        assert_eq!(layer.get("creds"), Some("/etc/nats/orders.creds"));

        // Declared-but-unset keys are the operator's too.
        // `hostOwnedKeys` claims a key the operator left unset. Setting a value
        // is *not* a claim: `subject-allow` has a value here and is still the
        // schema's to classify, so an operator's convenience default does not
        // silently become a ceiling nobody can move.
        let owned = set.effective_host_owned(&wash_runtime::plugin::BindingSchema::empty());
        assert!(owned.contains("inbox-prefix"));
        assert!(!owned.contains("subject-allow"));
    }

    /// A `secrets:` entry refuses an unknown field, and a bad value is
    /// reported at its own key.
    #[test]
    fn a_secrets_entry_error_names_its_field() {
        let load = |yaml: &str| {
            Figment::from(Yaml::string(yaml))
                .extract::<Config>()
                .unwrap_err()
                .to_string()
        };
        let err = load("secrets:\n  db:\n    inline:\n      ON: true\n");
        assert!(err.contains("secrets.db.inline.ON"), "{err}");
        let err = load("secrets:\n  db:\n    fromenv: [X]\n");
        assert!(
            err.contains("unknown field") && err.contains("fromenv"),
            "{err}"
        );
        let err = load(
            "secrets:\n  db:\n    plugin: vault\n    keys: {url: k}\n    workloads:\n      - \
             {namespace: a, nmae: b}\n",
        );
        assert!(
            err.contains("unknown field") && err.contains("nmae"),
            "{err}"
        );
    }

    /// A plugin-backed `secrets:` entry named by a binding's `secretFrom`
    /// carries its keys into the set without values, and a component plugin
    /// cannot take one into its own config.
    #[test]
    fn a_plugin_secret_reaches_a_binding_as_a_pending_key() {
        let yaml = r#"
secrets:
  billing-db:
    plugin: vault-secrets
    keys:
      url: apps/billing/pg-url
    workloads:
      - namespace: billing
        name: billing-api
host:
  plugins:
    - id: wasmcloud-postgres
      bindings:
        app-db:
          secretFrom: [billing-db]
    - id: etcd-secrets
      image: ghcr.io/example/etcd-secrets:1.0.0
      secretFrom: [billing-db]
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let set = config.host().plugins[0]
            .to_binding_set(
                &config,
                Path::new("."),
                None,
                WorkloadConfigPolicy::Deny,
                &load_tls_catalog(&config, Path::new(".")).unwrap(),
            )
            .unwrap();
        assert!(!set.host_layer("app-db").contains_key("url"));
        let pending: Vec<_> = set.plugin_secrets().collect();
        assert_eq!(pending.len(), 1);
        let (binding, key, secret) = pending[0];
        assert_eq!((binding, key), (Some("app-db"), "url"));
        assert_eq!(secret.plugin.as_str(), "vault-secrets");
        assert_eq!(secret.key.as_str(), "apps/billing/pg-url");
        assert_eq!(
            secret.grant,
            wash_runtime::plugin::WorkloadGrant::Only(vec![
                wash_runtime::plugin::WorkloadSelector::workload("billing", "billing-api")
            ])
        );

        let err = config.host().plugins[1]
            .to_spec(&config, Path::new("."), None, &Default::default())
            .unwrap_err();
        assert!(format!("{err:#}").contains("billing-db"), "{err:#}");
    }

    /// Every plugin-backed entry reaches the host's catalog, named by a plugin
    /// or not, since a workload's own interface may name it; a static entry
    /// does not.
    #[test]
    fn plugin_secrets_reach_the_catalog_workloads_name() {
        let yaml = r#"
secrets:
  billing-db:
    plugin: vault-secrets
    keys:
      url: apps/billing/pg-url
    workloads: all
  local:
    inline:
      token: abc
host:
  plugins:
    - id: wasmcloud-nats
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let bindings = config
            .host()
            .to_plugin_bindings(&config, Path::new("."), None)
            .unwrap();
        let names: Vec<&str> = bindings
            .secret_catalog()
            .keys()
            .map(|name| name.as_str())
            .collect();
        assert_eq!(names, ["billing-db"]);
    }

    #[test]
    fn workload_config_defaults_to_deny_when_the_key_is_omitted() {
        // Stricter by default, and non-breaking because it refuses nothing
        // where nothing is declared.
        let yaml = r#"
host:
  plugins:
    - id: wasmcloud-nats
    - id: relaxed
      workloadConfig: allow
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let host = config.host();
        assert_eq!(
            host.plugins[0].workload_config, None,
            "omitted takes the front end's default"
        );
        assert_eq!(
            host.plugins[1].workload_config,
            Some(WorkloadConfigPolicy::Allow)
        );

        let bindings = host
            .to_plugin_bindings(&config, Path::new("."), None)
            .unwrap();
        assert_eq!(
            bindings.for_plugin("wasmcloud-nats").workload_config(),
            wash_runtime::plugin::WorkloadConfigPolicy::Deny
        );
        assert_eq!(
            bindings.for_plugin("relaxed").workload_config(),
            wash_runtime::plugin::WorkloadConfigPolicy::Allow
        );
    }

    #[test]
    fn a_native_entry_is_not_a_component_spec() {
        let yaml = r#"
host:
  plugins:
    - id: wasmcloud-nats
      config:
        servers: nats://nats:4222
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let err = config.host().plugins[0]
            .to_spec_unresolved()
            .unwrap_err()
            .to_string();
        assert!(err.contains("no `file` or `image`"), "got: {err}");
    }

    #[test]
    fn saved_yaml_loads_back_unchanged() {
        // Values that YAML would read as booleans, numbers or null unless the
        // writer quotes them.
        let yaml = r#"
configs:
  tricky:
    inline:
      yes-word: "yes"
      on-word: "on"
      null-word: "null"
      tilde: "~"
      octal: "0123"
      float: "1.0"
      empty: ""
      colon: "a: b"
      multiline: "line one\nline two"
host:
  hostPlugins:
    - id: etcd-secrets
      image: ghcr.io/example/etcd-secrets:1.0.0
      allowedHosts:
        - https://etcd.internal:2379
      allowedHostLoopbackPorts:
        - 2379
        - 53/udp
      ports:
        - name: metrics
          port: 9100
          bind: 192.0.2.10
      configFrom:
        - tricky
"#;
        let parsed: Config = serde_saphyr::from_str(yaml).unwrap();
        let saved = serde_saphyr::to_string(&parsed).unwrap();

        let reparsed: Config = serde_saphyr::from_str(&saved).unwrap();
        let loaded: Config = Figment::from(Yaml::string(&saved)).extract().unwrap();
        let expected = serde_json::to_value(&parsed).unwrap();
        let inline = &expected["configs"]["tricky"]["inline"];
        assert_eq!(inline["octal"], "0123", "{expected}");
        assert_eq!(inline["yes-word"], "yes", "{expected}");
        assert_eq!(
            serde_json::to_value(&reparsed).unwrap(),
            expected,
            "{saved}"
        );
        assert_eq!(serde_json::to_value(&loaded).unwrap(), expected, "{saved}");
    }

    #[test]
    fn a_tls_block_selects_from_catalogs_resolved_against_the_project_dir() {
        wash_runtime::init_crypto();
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("tls")).unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params
            .self_signed(&rcgen::KeyPair::generate().unwrap())
            .unwrap();
        std::fs::write(project.path().join("tls/ca.crt"), ca.pem()).unwrap();

        let yaml = r#"
trustBundles:
  nats-ca:
    ca: tls/ca.crt
    roots: replace
host:
  plugins:
    - id: wasmcloud-nats
      allowedHosts:
        - host: "tls://nats.internal:4222"
          tls:
            trust: nats-ca
        - "nats.internal:8222"
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let hp = &config.host().plugins[0];
        let catalog = load_tls_catalog(&config, project.path()).unwrap();
        let set = hp
            .to_binding_set(
                &config,
                project.path(),
                None,
                WorkloadConfigPolicy::Deny,
                &catalog,
            )
            .unwrap();
        let trust = set
            .tls_policy()
            .expect("a `tls` block declares a policy")
            .for_endpoint("nats.internal", 4222, &["tls"])
            .unwrap()
            .expect("the entry's endpoint is covered");
        assert_eq!(trust.grant().trust.as_deref(), Some("nats-ca"));
        assert!(
            config
                .reserved_host_paths(project.path())
                .contains(&project.path().join("tls/ca.crt"))
        );

        // A bundle that does not load fails with its name.
        let err = load_tls_catalog(&config, &project.path().join("elsewhere")).unwrap_err();
        assert!(format!("{err:#}").contains("nats-ca"), "got: {err:#}");

        // A selection naming nothing declared fails with the plugin's id.
        let empty = wash_runtime::plugin::TlsCatalog::empty().unwrap();
        let err = hp
            .to_binding_set(
                &config,
                project.path(),
                None,
                WorkloadConfigPolicy::Deny,
                &empty,
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("wasmcloud-nats"),
            "got: {err:#}"
        );
    }

    #[test]
    fn host_plugins_parse_from_yaml_and_resolve_config_from_secret_from() {
        // `host.hostPlugins` mirrors `dev.host_plugins`'s shape but adds
        // `config`/`configFrom`/`secretFrom` (this plugin's own bind-time
        // config, resolved the same way `workload.environment` is) and
        // `allowedHosts`/`allowedIpNameLookups`/`allowedHostLoopbackPorts`.
        let yaml = r#"
configs:
  etcd-connection-settings:
    inline:
      etcd-prefix: /wasmcloud/secrets
secrets:
  etcd-client-cert:
    inline:
      api-key: s3cr3t-value
host:
  hostPlugins:
    - id: etcd-secrets
      image: ghcr.io/example/etcd-secrets:1.0.0
      allowedHosts:
        - https://etcd.internal:2379
      allowedIpNameLookups:
        - etcd.internal
      allowedHostLoopbackPorts:
        - 2379
        - 53/udp
      ports:
        - name: metrics
          port: 9100
          bind: 192.0.2.10
      config:
        literal-key: literal-value
      configFrom:
        - etcd-connection-settings
      secretFrom:
        - etcd-client-cert
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let host = config.host();
        assert_eq!(host.host_plugins.len(), 1);
        let hp = &host.host_plugins[0];
        assert_eq!(hp.id, "etcd-secrets");
        assert_eq!(hp.allowed_hosts.len(), 1);
        assert_eq!(hp.allowed_ip_name_lookups.len(), 1);
        assert_eq!(
            hp.allowed_host_loopback_ports,
            vec![AllowedLoopbackPort::tcp(2379), AllowedLoopbackPort::udp(53)]
        );

        let spec = hp
            .to_spec(&config, Path::new("."), None, &Default::default())
            .expect("host_plugins entry should resolve");
        assert_eq!(spec.id, "etcd-secrets");
        assert_eq!(
            spec.source,
            ComponentSource::image("ghcr.io/example/etcd-secrets:1.0.0")
        );
        assert_eq!(spec.allowed_hosts.len(), 1);
        assert_eq!(spec.allowed_ip_name_lookups.len(), 1);
        assert_eq!(
            &*spec.allowed_host_loopback_ports,
            &[AllowedLoopbackPort::tcp(2379), AllowedLoopbackPort::udp(53)]
        );
        assert_eq!(spec.ports.len(), 1);
        assert_eq!(spec.ports[0].name, "metrics");
        // inline < configFrom < secretFrom precedence, all three present.
        assert_eq!(spec.config.get("literal-key").unwrap(), "literal-value");
        assert_eq!(
            spec.config.get("etcd-prefix").unwrap(),
            "/wasmcloud/secrets"
        );
        assert_eq!(spec.config.get("api-key").unwrap(), "s3cr3t-value");
    }

    #[test]
    fn host_plugins_unresolved_config_from_reference_is_an_error() {
        let yaml = r#"
host:
  hostPlugins:
    - id: etcd-secrets
      image: ghcr.io/example/etcd-secrets:1.0.0
      configFrom:
        - missing
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        let hp = &config.host().host_plugins[0];
        assert!(
            hp.to_spec(&config, Path::new("."), None, &Default::default())
                .is_err()
        );
    }

    #[test]
    fn host_plugin_rejects_a_broad_loopback_grant() {
        let yaml = r#"
host:
  plugins:
    - id: postgres
      image: ghcr.io/example/postgres:1.0.0
      allowedHostLoopbackPorts:
        - 5000-6000
"#;
        let err = serde_saphyr::from_str::<Config>(yaml)
            .expect_err("loopback port ranges must be rejected")
            .to_string();
        assert!(err.contains("range"), "got: {err}");
    }

    #[test]
    fn host_plugin_config_validation_rejects_ambiguous_specs() {
        // Both sources set.
        let both = HostPluginConfig {
            id: "x".into(),
            source: ComponentSourceConfig {
                file: Some("a.wasm".into()),
                image: Some("ghcr.io/x:1".into()),
                pull_policy: None,
            },
            ..Default::default()
        };
        assert!(both.to_spec_unresolved().is_err());

        // No source.
        let neither = HostPluginConfig {
            id: "x".into(),
            ..Default::default()
        };
        assert!(neither.to_spec_unresolved().is_err());

        // pullPolicy with a file source.
        let pull_on_file = HostPluginConfig {
            id: "x".into(),
            source: ComponentSourceConfig {
                file: Some("a.wasm".into()),
                image: None,
                pull_policy: Some("always".into()),
            },
            ..Default::default()
        };
        assert!(pull_on_file.to_spec_unresolved().is_err());

        // Empty id.
        let empty_id = HostPluginConfig {
            source: ComponentSourceConfig::file("a.wasm"),
            ..Default::default()
        };
        assert!(empty_id.to_spec_unresolved().is_err());
    }

    #[test]
    fn dev_multiple_errors_are_all_reported() {
        let cfg = DevConfig {
            address: Some("bad-addr".to_string()),
            tls_cert_path: Some("cert.pem".into()),
            wasi_keyvalue_redis_url: Some(url::Url::parse("http://localhost").unwrap()),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("dev.address"), "missing address error");
        assert!(err.contains("tls_cert_path"), "missing tls error");
        assert!(
            err.contains("wasi_keyvalue_redis_url"),
            "missing redis error"
        );
    }

    #[test]
    fn configs_and_secrets_named_map_with_camel_case_source_fields() {
        // The top-level `configs:` and `secrets:` blocks are name -> ConfigSource
        // maps, and ConfigSource's `from_env` field is `fromEnv` in YAML.
        // `secrets:` shares the same struct as `configs:` — pin both so a
        // future split into separate types doesn't silently lose schema parity.
        let yaml = r#"
configs:
  app:
    inline:
      APP_FOO: app_foo_value
    file: ./app.env
secrets:
  creds:
    fromEnv:
      - DB_PASSWORD
    inline:
      DB_USER: alice
"#;
        let config: Config = serde_saphyr::from_str(yaml).unwrap();

        let app = config
            .config_sources
            .get("app")
            .expect("configs.app should parse");
        assert_eq!(app.inline.get("APP_FOO").unwrap(), "app_foo_value");
        assert_eq!(app.file.as_deref(), Some(Path::new("./app.env")));

        let creds = config
            .secret_sources
            .get("creds")
            .and_then(SecretEntry::as_static)
            .expect("secrets.creds should parse");
        assert_eq!(creds.from_env, vec!["DB_PASSWORD".to_string()]);
        assert_eq!(creds.inline.get("DB_USER").unwrap(), "alice");
    }

    #[test]
    fn dev_environment_defaults_to_empty() {
        // `dev.environment` is optional — a `dev:` block without it must
        // not fail to parse, and must produce an empty map (not panic on
        // the `set_var` loop reading a None).
        let yaml = "dev: {}\n";
        let config: Config = serde_saphyr::from_str(yaml).unwrap();
        assert!(config.dev().environment.is_empty());
    }
}
