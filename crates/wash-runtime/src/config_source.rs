//! The `configs:` / `secrets:` source model shared by every embedder.
//!
//! A host is handed flat key-value config; this module is where the layered
//! declaration of *where those values come from* is resolved into that flat
//! map. It lives in the runtime rather than in the `wash` CLI because the CLI
//! is not the only embedder: anything building a host (a Kubernetes control
//! plane, a custom supervisor) resolves the same `configFrom`/`secretFrom`
//! references against the same `dir:`/`file:`/`inline:`/`fromEnv:` sources,
//! and a second hand-written copy of these semantics is a copy that drifts.
//!
//! Configs and secrets carry distinct types ([`ConfigSource`],
//! [`SecretSource`]) so the stricter secret-handling posture can only be
//! applied to secrets:
//!
//! * **Path containment.** Every `file:`/`dir:` path is canonicalized and
//!   rejected if it escapes the project directory (defense against the
//!   `CVE-2025-62725` class, joining attacker-controlled path strings with a
//!   working directory without canonicalization).
//! * **Permission check (secrets only).** A secret `file:` source must be
//!   mode `0600` or `0400` on Unix. Looser modes are refused, matching the
//!   Kubernetes Secret volume `defaultMode: 0400` posture.
//! * **Repo-tree warning (secrets only).** When a resolved secret `file:`
//!   path sits inside the repo working tree we warn. This is the class of
//!   mistake behind the `.env` mass-exfiltration campaigns. Embedders that
//!   have no repo to speak of pass `repo_root: None` and skip it.
//! * **Logging hygiene.** Errors and traces reference sources and keys by
//!   name only; resolved values never appear in log output.
//! * **Memory only.** Resolved values are returned by value and never
//!   written back to disk.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use tracing::{trace, warn};

/// One layer of environment variables.
///
/// Inline values are written directly; `configFrom` / `secretFrom` reference
/// named entries in the top-level `configs:` / `secrets:` blocks by name. On
/// key conflicts later entries win, in order: inline → configFrom → secretFrom
/// (matches K8s `envFrom` semantics).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct EnvironmentLayer {
    /// Inline plain values. Suitable for non-sensitive defaults.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[builder(default)]
    pub config: HashMap<String, String>,
    /// Names of entries in the top-level `configs:` block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub config_from: Vec<String>,
    /// Names of entries in the top-level `secrets:` block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub secret_from: Vec<String>,
}

/// A source of non-sensitive key-value pairs for a `configs:` entry.
///
/// Multiple fields can be set on a single entry. They merge last-wins in the
/// order `inline` → `file` → `fromEnv` (matches K8s ConfigMap merge
/// semantics). Resolution is [`ConfigSource::resolve`].
///
/// See [`SecretSource`] for the sibling type that carries the stricter
/// posture (file-mode check, in-repo-tree warning, etc.). The two share
/// today's wire schema but are deliberately distinct types so secret
/// handling can never be applied to a config and vice versa.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ConfigSource {
    /// Literal key-value entries supplied inline.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[builder(default)]
    pub inline: HashMap<String, String>,
    /// Path to a `.env`-format file. Relative paths resolve against the
    /// project directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// Path to a directory of one-file-per-key entries — the shape a
    /// Kubernetes ConfigMap/Secret volume mount projects (filename = key,
    /// file content = value), unlike `file:`'s single `.env`-format blob.
    /// Entries whose name starts with `.` are skipped (kubelet's own
    /// `..data`/`..<timestamp>` bookkeeping). Relative paths resolve
    /// against the project directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Names of environment variables to pull from the developer's shell.
    /// Each name is read at resolve time via [`std::env::var`]; a missing
    /// variable is a hard error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub from_env: Vec<String>,
}

/// A source of sensitive key-value pairs for a `secrets:` entry.
///
/// Same wire shape as [`ConfigSource`] today, but a distinct Rust type so
/// the stricter resolve-time posture (Unix file mode `0600`/`0400`,
/// `O_NOFOLLOW` open + `fstat` perm check, in-repo-tree warning, no value
/// snippets in error / log output) can only be applied here. Resolution
/// is [`SecretSource::resolve`].
///
/// The two types may diverge in the future (e.g. a future `rotation`
/// field that only makes sense for secrets) — keeping them separate now
/// avoids retrofitting the type split later.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct SecretSource {
    /// Literal key-value entries supplied inline. Convenient for dev /
    /// test; do not commit production secrets this way.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[builder(default)]
    pub inline: HashMap<String, String>,
    /// Path to a `.env`-format file. Relative paths resolve against the
    /// project directory. The file must be Unix mode `0600` or `0400`
    /// and must not escape the project directory via `..` or symlink.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// Path to a directory of one-file-per-key entries — the shape a
    /// Kubernetes Secret volume mount projects (filename = key, file
    /// content = value). Unlike `file:`, entries here are read by
    /// following symlinks: a kubelet-projected volume is itself a
    /// symlink farm (`..data/<key>`, atomically swapped on rotation), a
    /// different trust boundary than a project-repo `file:` — the
    /// anti-symlink-race posture that path enforces doesn't apply to a
    /// kubelet-managed mount. Entries whose name starts with `.` are
    /// skipped. Relative paths resolve against the project directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Names of environment variables to pull from the developer's shell.
    /// Each name is read at resolve time via [`std::env::var`]; a missing
    /// variable is a hard error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub from_env: Vec<String>,
}

/// One entry of the top-level `secrets:` catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SecretEntry {
    /// Read when the host starts, from `inline`/`file`/`dir`/`fromEnv`.
    Static(SecretSource),
    /// Served by a host plugin each time a workload binds.
    Plugin(PluginSecretSource),
}

impl SecretEntry {
    /// The entry read at host start, if this is one.
    pub fn as_static(&self) -> Option<&SecretSource> {
        match self {
            Self::Static(source) => Some(source),
            Self::Plugin(_) => None,
        }
    }
}

impl From<SecretSource> for SecretEntry {
    fn from(source: SecretSource) -> Self {
        Self::Static(source)
    }
}

impl From<PluginSecretSource> for SecretEntry {
    fn from(source: PluginSecretSource) -> Self {
        Self::Plugin(source)
    }
}

/// A `secrets:` entry a host plugin serves through
/// `wasmcloud:host/secret-source`. It is resolved each time a workload binds:
/// entries named by a `host.plugins` entry or binding belong to that plugin,
/// while other entries may be referenced by a workload's `pluginSecretFrom`
/// and delivered through `wasmcloud-secrets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct PluginSecretSource {
    /// The plugin that serves the entry.
    pub plugin: crate::plugin::PluginId,
    /// Config key -> the key `plugin` is asked for. Never empty.
    pub keys: BTreeMap<String, crate::plugin::SecretKey>,
    /// The workloads that may have this entry's values. Required: a binding
    /// is visible to every workload on the host, so the entry says which of
    /// them may have them.
    pub workloads: crate::plugin::WorkloadGrant,
}

impl PluginSecretSource {
    /// An entry served by `plugin` to the workloads `workloads` admits,
    /// mapping each config key to the backend key it is asked for.
    pub fn new(
        plugin: impl Into<crate::plugin::PluginId>,
        keys: impl IntoIterator<Item = (String, crate::plugin::SecretKey)>,
        workloads: crate::plugin::WorkloadGrant,
    ) -> Self {
        Self {
            plugin: plugin.into(),
            keys: keys.into_iter().collect(),
            workloads,
        }
    }
}

/// The wire shape of a [`SecretEntry`]: either kind's fields, so a mix of the
/// two is refused by name rather than half-ignored. Spelled out rather than
/// flattened, so an unknown field is refused and an error names its field.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawSecretEntry {
    #[serde(default)]
    inline: HashMap<String, String>,
    #[serde(default)]
    file: Option<PathBuf>,
    #[serde(default)]
    dir: Option<PathBuf>,
    #[serde(default)]
    from_env: Vec<String>,
    #[serde(default)]
    plugin: Option<crate::plugin::PluginId>,
    #[serde(default)]
    keys: Option<BTreeMap<String, crate::plugin::SecretKey>>,
    #[serde(default)]
    workloads: Option<crate::plugin::WorkloadGrant>,
}

impl TryFrom<RawSecretEntry> for SecretEntry {
    type Error = String;

    fn try_from(raw: RawSecretEntry) -> std::result::Result<Self, String> {
        let source = SecretSource {
            inline: raw.inline,
            file: raw.file,
            dir: raw.dir,
            from_env: raw.from_env,
        };
        match (raw.plugin, raw.keys) {
            (None, None) if raw.workloads.is_none() => Ok(Self::Static(source)),
            (None, _) => {
                Err("`keys`/`workloads` are set without the `plugin` that serves them".into())
            }
            (Some(plugin), keys) => {
                if source != SecretSource::default() {
                    return Err(format!(
                        "names plugin '{plugin}' and also `inline`/`file`/`dir`/`fromEnv`; a \
                         plugin entry sets only `keys`"
                    ));
                }
                let Some(keys) = keys.filter(|keys| !keys.is_empty()) else {
                    return Err(format!(
                        "names plugin '{plugin}' but no `keys` to ask it for"
                    ));
                };
                let Some(workloads) = raw.workloads else {
                    return Err(format!(
                        "names plugin '{plugin}' but no `workloads` it is granted to; name the \
                         namespaces (and optionally workload names) that may use it, or write \
                         `workloads: all`"
                    ));
                };
                Ok(Self::Plugin(PluginSecretSource {
                    plugin,
                    keys,
                    workloads,
                }))
            }
        }
    }
}

impl<'de> Deserialize<'de> for SecretEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        RawSecretEntry::deserialize(d)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

/// Builds the flat env-var map for one [`EnvironmentLayer`] by walking
/// `environment.inline`, `environment.configFrom`, and
/// `environment.secretFrom` in K8s `envFrom` order (inline → configFrom →
/// secretFrom, later wins on key conflicts).
///
/// `owner` names the declaring scope (e.g. `"workload"` or
/// `"dev component 'hello'"`) in error messages.
pub fn resolve_environment_layer(
    env: Option<&EnvironmentLayer>,
    owner: &str,
    configs: &BTreeMap<String, ConfigSource>,
    secrets: &BTreeMap<String, SecretEntry>,
    project_dir: &Path,
    repo_root: Option<&Path>,
) -> Result<HashMap<String, String>> {
    let Some(env) = env else {
        return Ok(HashMap::new());
    };
    let mut out = HashMap::new();
    resolve_layer(
        env,
        owner,
        configs,
        secrets,
        project_dir,
        repo_root,
        &mut out,
        None,
    )?;
    Ok(out)
}

/// The shared walk behind [`resolve_environment_layer`] and
/// [`resolve_plugin_environment_layer`]. With `pending`, a plugin-backed
/// secret's keys land there instead of being read.
#[allow(clippy::too_many_arguments)]
fn resolve_layer(
    env: &EnvironmentLayer,
    owner: &str,
    configs: &BTreeMap<String, ConfigSource>,
    secrets: &BTreeMap<String, SecretEntry>,
    project_dir: &Path,
    repo_root: Option<&Path>,
    out: &mut HashMap<String, String>,
    pending: Option<&mut HashMap<String, crate::plugin::PluginSecretRef>>,
) -> Result<()> {
    // Layer order matches K8s envFrom: inline values first, then configFrom,
    // then secretFrom. Later layers overwrite earlier on key conflicts.
    out.extend(env.config.clone());

    apply_config_refs(&env.config_from, owner, configs, project_dir, out)
        .with_context(|| format!("failed to resolve {owner} environment.configFrom"))?;
    apply_secret_refs(
        &env.secret_from,
        owner,
        secrets,
        project_dir,
        repo_root,
        out,
        pending,
    )
    .with_context(|| format!("failed to resolve {owner} environment.secretFrom"))
}

/// Looks up each named reference in `catalog`, resolves its
/// [`ConfigSource`], and merges the result into `out`. Missing names are
/// a hard error so typos in `configFrom` fail loudly.
fn apply_config_refs(
    refs: &[String],
    owner: &str,
    catalog: &BTreeMap<String, ConfigSource>,
    project_dir: &Path,
    out: &mut HashMap<String, String>,
) -> Result<()> {
    for name in refs {
        let Some(source) = catalog.get(name) else {
            bail!(
                "{owner} references config '{name}' which is not defined in the top-level `configs:` block",
            );
        };
        let resolved = source.resolve(name, project_dir)?;
        out.extend(resolved);
    }
    Ok(())
}

/// [`resolve_environment_layer`] for a `host.plugins` entry or binding, which
/// may also name plugin-backed `secrets:` entries. Their keys come back
/// separately, to be resolved at bind. A key a plugin secret supplies is set
/// nowhere else in the layer: not in `config`, `configFrom` or another
/// `secretFrom` entry.
pub fn resolve_plugin_environment_layer(
    env: &EnvironmentLayer,
    owner: &str,
    configs: &BTreeMap<String, ConfigSource>,
    secrets: &BTreeMap<String, SecretEntry>,
    project_dir: &Path,
    repo_root: Option<&Path>,
) -> Result<(
    HashMap<String, String>,
    HashMap<String, crate::plugin::PluginSecretRef>,
)> {
    let mut out = HashMap::new();
    let mut pending = HashMap::new();
    resolve_layer(
        env,
        owner,
        configs,
        secrets,
        project_dir,
        repo_root,
        &mut out,
        Some(&mut pending),
    )?;
    Ok((out, pending))
}

/// Looks up each named reference in `catalog`, resolves its
/// [`SecretSource`], and merges the result into `out`. Missing names are
/// a hard error so typos in `secretFrom` fail loudly.
///
/// With `pending`, a plugin-backed entry's keys go there for the bind to
/// resolve, and one also set anywhere else in the layer is refused: a literal
/// beside a secret for the same key is a leftover, not an override. Without
/// it, a plugin-backed entry is refused.
fn apply_secret_refs(
    refs: &[String],
    owner: &str,
    catalog: &BTreeMap<String, SecretEntry>,
    project_dir: &Path,
    repo_root: Option<&Path>,
    out: &mut HashMap<String, String>,
    mut pending: Option<&mut HashMap<String, crate::plugin::PluginSecretRef>>,
) -> Result<()> {
    for name in refs {
        let Some(source) = catalog.get(name) else {
            bail!(
                "{owner} references secret '{name}' which is not defined in the top-level `secrets:` block",
            );
        };
        let source = match (source, pending.as_deref_mut()) {
            (SecretEntry::Static(source), _) => source,
            (SecretEntry::Plugin(source), Some(pending)) => {
                for (key, backend_key) in &source.keys {
                    if let Some(earlier) = pending.get(key) {
                        bail!(
                            "{owner} reads `{key}` from both secret '{}' and secret '{name}'; set \
                             it in one place",
                            earlier.source
                        );
                    }
                    if out.contains_key(key) {
                        bail!(
                            "{owner} sets `{key}` in its `config`, `configFrom` or an earlier \
                             `secretFrom` entry, and secret '{name}' serves it from plugin '{}'; \
                             set it in one place",
                            source.plugin
                        );
                    }
                    pending.insert(
                        key.clone(),
                        crate::plugin::PluginSecretRef {
                            source: name.as_str().into(),
                            plugin: source.plugin.clone(),
                            key: backend_key.clone(),
                            grant: source.workloads.clone(),
                        },
                    );
                }
                continue;
            }
            (SecretEntry::Plugin(source), None) => bail!(
                "secret source '{name}' is served by plugin '{}' when a workload binds, so it can \
                 feed only a `host.plugins` entry's bindings: not a workload, and not a component \
                 plugin's own config",
                source.plugin
            ),
        };
        let resolved = source.resolve(name, project_dir, repo_root)?;
        if let Some(pending) = pending.as_deref()
            && let Some((key, secret)) = resolved
                .keys()
                .filter_map(|key| Some((key, pending.get(key)?)))
                .min_by_key(|(key, _)| *key)
        {
            bail!(
                "{owner} reads `{key}` from secret '{name}' and from secret '{}', which plugin \
                 '{}' serves; set it in one place",
                secret.source,
                secret.plugin
            );
        }
        out.extend(resolved);
    }
    Ok(())
}

impl ConfigSource {
    /// Resolves this config source into a flat key-value map.
    ///
    /// Layers merge last-wins in the order `inline` → `file` → `fromEnv`
    /// (matches K8s ConfigMap merge semantics). `name` is used only in
    /// error / log messages — value snippets never appear in either.
    ///
    /// # Errors
    ///
    /// Returns an error if the `file:` path is unsafe (escapes the
    /// project directory) or unreadable, the file fails to parse as
    /// `.env`, or a `fromEnv` entry is missing from the process
    /// environment.
    pub fn resolve(&self, name: &str, project_dir: &Path) -> Result<HashMap<String, String>> {
        let mut out: HashMap<String, String> = HashMap::new();
        out.extend(self.inline.clone());

        if let Some(file) = self.file.as_ref() {
            let resolved_path = resolve_contained_path(file, project_dir)
                .with_context(|| format!("config source '{name}' has an unsafe `file:` path"))?;
            // `O_NOFOLLOW` on the open hardens against a symlink-swap race
            // between our `canonicalize` and the read — useful even for
            // non-secret config.
            let handle = open_file_secure(&resolved_path)
                .with_context(|| format!("could not open `file:` for config source '{name}'"))?;
            let parsed = parse_env_file(handle, &resolved_path)
                .with_context(|| format!("failed to parse `file:` for config source '{name}'"))?;
            out.extend(parsed);
        }

        if let Some(dir) = self.dir.as_ref() {
            let parsed = resolve_dir(dir, project_dir)
                .with_context(|| format!("failed to read `dir:` for config source '{name}'"))?;
            out.extend(parsed);
        }

        extend_from_env(&self.from_env, "config source", name, &mut out)?;
        Ok(out)
    }
}

impl SecretSource {
    /// Resolves this secret source into a flat key-value map under the
    /// stricter secret-handling posture.
    ///
    /// Layer order matches [`ConfigSource::resolve`] (inline → file →
    /// fromEnv, last-wins). In addition, when a `file:` is set the
    /// resolved path is:
    ///
    /// - opened with `O_NOFOLLOW` so a symlink swap between
    ///   canonicalize and open is rejected,
    /// - mode-checked via `fstat` on the open fd (must be `0600` or
    ///   `0400` on Unix), and
    /// - warned-about if it sits inside the repo working tree and is not
    ///   gitignored.
    ///
    /// `name` is used only in error / log messages — value snippets
    /// never appear in either.
    ///
    /// # Errors
    ///
    /// Returns an error if any check above fails, if the path is unsafe,
    /// if the file fails to parse, or if a `fromEnv` entry is missing
    /// from the process environment.
    pub fn resolve(
        &self,
        name: &str,
        project_dir: &Path,
        repo_root: Option<&Path>,
    ) -> Result<HashMap<String, String>> {
        let mut out: HashMap<String, String> = HashMap::new();
        out.extend(self.inline.clone());

        if let Some(file) = self.file.as_ref() {
            let (handle, resolved_path) = open_secret_file_or_pipe(file, project_dir)
                .with_context(|| format!("could not open `file:` for secret source '{name}'"))?;
            warn_if_in_repo(&resolved_path, repo_root, name);
            let parsed = parse_env_file(handle, &resolved_path)
                .with_context(|| format!("failed to parse `file:` for secret source '{name}'"))?;
            out.extend(parsed);
        }

        if let Some(dir) = self.dir.as_ref() {
            let parsed = resolve_dir(dir, project_dir)
                .with_context(|| format!("failed to read `dir:` for secret source '{name}'"))?;
            out.extend(parsed);
        }

        extend_from_env(&self.from_env, "secret source", name, &mut out)?;
        Ok(out)
    }
}

/// Reads every regular file directly inside `dir` as one key-value entry
/// (filename = key, UTF-8 file content = value) — the shape a Kubernetes
/// ConfigMap/Secret volume mount projects. Entries whose name starts with
/// `.` are skipped (kubelet's own `..data`/`..<timestamp>` bookkeeping, and
/// the conventional way to "hide" an entry from a directory listing).
/// Symlinks are followed deliberately: a kubelet-projected volume is itself
/// a symlink farm, atomically swapped on rotation.
fn resolve_dir(dir: &Path, project_dir: &Path) -> Result<HashMap<String, String>> {
    let resolved_dir = resolve_contained_path(dir, project_dir).context("unsafe `dir:` path")?;
    let mut out = HashMap::new();
    let entries = std::fs::read_dir(&resolved_dir)
        .with_context(|| format!("could not read directory {}", resolved_dir.display()))?;
    for entry in entries {
        let entry = entry
            .with_context(|| format!("could not read directory {}", resolved_dir.display()))?;
        let file_name = entry.file_name();
        let Some(key) = file_name.to_str() else {
            bail!(
                "entry {} in {} is not valid UTF-8",
                file_name.to_string_lossy(),
                resolved_dir.display()
            );
        };
        if key.starts_with('.') {
            continue;
        }
        let path = entry.path();
        // Resolve the symlink and require the real target to stay under
        // `resolved_dir` itself. A kubelet-projected volume's symlink farm
        // (`key -> ..data/<timestamp>/key`) always resolves within its own
        // mount root, so this passes; a `dir:` entry symlinked to point
        // somewhere else on disk (e.g. `~/.ssh/id_rsa`). The same
        // CVE-2025-62725-class risk `file:`'s containment check exists to
        // stop is rejected instead of silently read.
        let canonical = path
            .canonicalize()
            .with_context(|| format!("could not resolve {}", path.display()))?;
        if !canonical.starts_with(&resolved_dir) {
            bail!(
                "entry {} in `dir:` {} resolves outside the mounted directory ({})",
                key,
                resolved_dir.display(),
                canonical.display()
            );
        }
        // `fs::metadata` (not `DirEntry::metadata`, which behaves like
        // `lstat` and would see every kubelet-projected entry as a
        // symlink) follows the symlink to the real backing file.
        let is_file = std::fs::metadata(&canonical)
            .with_context(|| format!("could not stat {}", canonical.display()))?
            .is_file();
        if !is_file {
            continue;
        }
        let value = std::fs::read_to_string(&canonical)
            .with_context(|| format!("could not read {}", canonical.display()))?;
        out.insert(key.to_string(), value);
    }
    Ok(out)
}

/// Reads each named env var and inserts it into `out`. `kind` is the
/// label used in error messages (e.g. `"config source"` /
/// `"secret source"`).
fn extend_from_env(
    vars: &[String],
    kind: &str,
    name: &str,
    out: &mut HashMap<String, String>,
) -> Result<()> {
    for var in vars {
        match std::env::var(var) {
            Ok(v) => {
                out.insert(var.clone(), v);
            }
            Err(_) => {
                bail!("{kind} '{name}' references environment variable '{var}' which is not set");
            }
        }
    }
    Ok(())
}

/// The configured location before following symlinks. Reserve this path so a
/// rotating source is checked against its current target at volume admission.
pub fn source_file_path(path: &Path, project_dir: &Path) -> PathBuf {
    project_dir.join(expand_tilde(path))
}

/// Open a regular secret file for reading, without blocking. Relative paths
/// must stay within the project. Unix permissions are checked on the open
/// descriptor. The canonical path is returned for diagnostics and repository
/// warnings.
pub fn open_secret_file(path: &Path, project_dir: &Path) -> Result<(File, PathBuf)> {
    open_contained(path, project_dir, false)
}

/// Like [`open_secret_file`], but also accepts a named pipe, such as a password
/// manager's mounted `.env`, and waits for its writer.
fn open_secret_file_or_pipe(path: &Path, project_dir: &Path) -> Result<(File, PathBuf)> {
    open_contained(path, project_dir, true)
}

fn open_contained(path: &Path, project_dir: &Path, pipe: bool) -> Result<(File, PathBuf)> {
    let canonical = resolve_contained_path(path, project_dir)?;
    #[cfg(unix)]
    if pipe
        && std::fs::metadata(&canonical)
            .is_ok_and(|meta| std::os::unix::fs::FileTypeExt::is_fifo(&meta.file_type()))
    {
        tracing::info!(path = %canonical.display(), "waiting for a writer on secret file pipe");
    }
    let file = open_nofollow(&canonical, !pipe)
        .with_context(|| format!("could not open `{}`", canonical.display()))?;
    let kind = file.metadata()?.file_type();
    #[cfg(unix)]
    let is_pipe = pipe && std::os::unix::fs::FileTypeExt::is_fifo(&kind);
    #[cfg(not(unix))]
    let is_pipe = false;
    anyhow::ensure!(
        kind.is_file() || is_pipe,
        "`{}` is not a regular file",
        canonical.display()
    );
    check_secret_file_perms(&file, &canonical)?;
    Ok((file, canonical))
}

/// Open `canonical` without following links, walking its ancestors by handle.
#[cfg(unix)]
fn open_nofollow(canonical: &Path, nonblocking: bool) -> std::io::Result<File> {
    use cap_fs_ext::{FollowSymlinks, OpenOptions, OpenOptionsExt as _, OpenOptionsFollowExt as _};
    use rustix::fs::OFlags;

    let (Some(parent), Some(name)) = (canonical.parent(), canonical.file_name()) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    let mut flags = OFlags::NOCTTY;
    if nonblocking {
        flags |= OFlags::NONBLOCK;
    }
    match crate::engine::volumes::open_canonical_dir(parent) {
        Ok(dir) => {
            let mut options = OpenOptions::new();
            options.read(true).follow(FollowSymlinks::No);
            options.custom_flags(flags.bits() as i32);
            cap_primitives::fs::open(&dir, Path::new(name), &options)
        }
        // macOS can search a directory without opening it for reading.
        // Ask the kernel to reject links throughout the path during this open.
        #[cfg(target_os = "macos")]
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(flags.bits() as i32 | libc::O_NOFOLLOW_ANY)
                .open(canonical)
        }
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
fn open_nofollow(canonical: &Path, _nonblocking: bool) -> std::io::Result<File> {
    File::open(canonical)
}

/// Canonicalizes `path` (resolving symlinks) and rejects anything that
/// escapes `project_dir`.
///
/// The CVE-2025-62725 class is "join attacker-controlled segments to a
/// base dir without checking the result is still under it".
/// Canonicalizing both sides and comparing prefixes is the standard fix.
fn resolve_contained_path(path: &Path, project_dir: &Path) -> Result<PathBuf> {
    let candidate = source_file_path(path, project_dir);
    let canonical = candidate
        .canonicalize()
        .with_context(|| format!("could not resolve `file:` path: {}", candidate.display()))?;

    let project_canonical = project_dir.canonicalize().with_context(|| {
        format!(
            "could not canonicalize project_dir: {}",
            project_dir.display()
        )
    })?;

    // Absolute paths anywhere on disk are allowed (e.g. `~/.config/wash/...`),
    // BUT relative paths must stay under the project. We detect "was relative"
    // by checking whether the original path was relative.
    if !path.is_absolute() && !is_tilde(path) && !canonical.starts_with(&project_canonical) {
        bail!(
            "relative `file:` path resolves outside the project directory: {} -> {}",
            path.display(),
            canonical.display()
        );
    }

    Ok(canonical)
}

/// Expands a leading `~` or `~/` in `path` to the user's home directory.
///
/// Returns `path` unchanged when it doesn't start with `~`, when the path
/// isn't valid UTF-8, or when the home directory can't be determined.
fn expand_tilde(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    // `etcetera::home_dir` wraps the same `home_dir` crate the rest of wash
    // uses for XDG resolution. Don't fall back to `$HOME`: an absent home
    // directory means "no expansion" rather than constructing a path that
    // can't possibly be right.
    let home = etcetera::home_dir().ok();
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = home.as_ref()
    {
        return home.join(rest);
    }
    if s == "~"
        && let Some(home) = home
    {
        return home;
    }
    path.to_path_buf()
}

/// Returns `true` when `path` is exactly `~` or starts with `~/`.
fn is_tilde(path: &Path) -> bool {
    matches!(path.to_str(), Some(s) if s == "~" || s.starts_with("~/"))
}

/// Opens `path` read-only with symlink-swap protection.
///
/// On Unix, `O_NOFOLLOW` ensures the final path component is not a
/// symlink: if `path` was swapped to a symlink between our `canonicalize`
/// check and this open, the call fails (`ELOOP`) instead of following the
/// new target. The canonicalize step already resolved any earlier
/// symlinks, so `O_NOFOLLOW` here is the last hop's guarantee.
///
/// On non-Unix platforms there's no portable equivalent — falls back to a
/// plain open and relies on the host's NTFS ACLs (the same posture as
/// `check_secret_file_perms` for Windows).
#[cfg(unix)]
fn open_file_secure(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
}

#[cfg(not(unix))]
fn open_file_secure(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// Rejects a secret file unless its mode is `0600` or `0400`.
///
/// Performs the check via `fstat` on the open descriptor (Unix), which is
/// race-free against symlink / path swaps between this check and the
/// subsequent read. On Windows there's no portable equivalent and the
/// check is a no-op — callers fall back to NTFS ACLs.
#[cfg(unix)]
fn check_secret_file_perms(file: &File, path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // `File::metadata` is `fstat` on Unix — it operates on the open
    // descriptor, not the path, so it can't be raced by a symlink swap
    // between check and read.
    let meta = file
        .metadata()
        .with_context(|| format!("could not stat secret file: {}", path.display()))?;
    let mode = meta.permissions().mode() & 0o777;
    // Allow only owner-read or owner-read-write. Anything group/world readable
    // is rejected — matches Kubernetes Secret volume defaultMode 0400.
    if mode != 0o600 && mode != 0o400 {
        bail!(
            "secret file {} has mode {:o}; require 0600 or 0400",
            path.display(),
            mode
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_secret_file_perms(_file: &File, path: &Path) -> Result<()> {
    // No portable equivalent on Windows — rely on the user's NTFS ACLs.
    // Emit a one-shot `warn!` so the developer knows their secrets aren't
    // mode-checked here; per-call warnings would spam workloads with
    // several secrets without adding signal.
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        warn!(
            ?path,
            "secret file permission checks are not enforced on this platform; \
             relying on the host filesystem ACLs"
        );
    }
    Ok(())
}

/// Emits a `warn!` log when `path` resolves inside the repo working tree
/// and is not gitignored.
///
/// This catches the common `.env`-in-repo footgun before a developer
/// accidentally commits secrets. Gitignored files are skipped (that's the
/// well-known `.env.local` dev pattern). If `repo_root` is unknown or git
/// is unavailable, errs on the side of warning. `path` must be canonical.
pub fn warn_if_in_repo(path: &Path, repo_root: Option<&Path>, name: &str) {
    let Some(root) = repo_root else {
        // Caller didn't supply a repo root, so we can't decide. Trace-only so
        // it doesn't drown the dev terminal but is still findable.
        trace!(secret = name, "skipping in-repo check: repo_root unknown");
        return;
    };
    let Ok(root_canon) = root.canonicalize() else {
        return;
    };
    if !path.starts_with(&root_canon) {
        return;
    }
    // In-tree but gitignored is the well-known pattern for local dev secret
    // files (`.env.local`, etc.) — don't be noisy about it. Only warn when
    // the file is in-tree AND tracked or untracked-but-not-ignored. If git
    // isn't available we err on the side of warning, matching the
    // pre-gitignore-aware behavior.
    if is_path_gitignored(&root_canon, path) {
        return;
    }
    warn!(
        secret = name,
        path = %path.display(),
        "secret file resolves inside the repo working tree and is not gitignored; add it to .gitignore"
    );
}

/// Returns `true` only when `git check-ignore` confidently reports `path` as
/// ignored from `repo_root`. Any other outcome — not ignored, git missing,
/// not a git repo, command failure — returns `false`. The caller treats
/// "we can't be sure" the same as "definitely not ignored" so a developer
/// who has e.g. uninstalled git still gets the warning.
fn is_path_gitignored(repo_root: &Path, path: &Path) -> bool {
    use std::process::{Command, Stdio};
    // `--quiet` suppresses stdout; exit code carries the answer (per
    // `git help check-ignore`):
    //   0 = ignored, 1 = not ignored, 128 = not a git repo or other error.
    // stderr is piped to /dev/null because the 128 case spits "fatal: not a
    // git repository" — fine for a fallback path, not fine to leak into the
    // user's `wash dev` terminal.
    let Ok(status) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .arg("check-ignore")
        .arg("--quiet")
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    else {
        return false;
    };
    status.code() == Some(0)
}

/// Minimal `.env` parser: `KEY=VALUE` per line, `#` line comments, blank lines
/// ignored. No quoting, escapes, or variable expansion — keep this surface
/// small and predictable.
///
/// Takes an already-open [`File`] so the caller can keep one descriptor for
/// the lifetime of the perm-check-then-read sequence (eliminates the TOCTOU
/// race between a path-based stat and a path-based open). Streams via
/// `BufReader` so a large `.env` file never lands in memory whole. `path`
/// is used only for error messages.
fn parse_env_file(file: File, path: &Path) -> Result<HashMap<String, String>> {
    let reader = BufReader::new(file);

    let mut out = HashMap::new();
    for (lineno, line) in reader.lines().enumerate() {
        let raw = line.with_context(|| format!("could not read file: {}", path.display()))?;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            bail!("line {} is not KEY=VALUE in {}", lineno + 1, path.display());
        };
        let key = k.trim().to_string();
        if key.is_empty() {
            bail!("line {} has empty key in {}", lineno + 1, path.display());
        }
        out.insert(key, v.trim().to_string());
    }
    Ok(out)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::env_guard::with_vars;
    use tempfile::TempDir;

    fn plugin_secret(plugin: &str, keys: &[(&str, &str)]) -> SecretEntry {
        SecretEntry::Plugin(PluginSecretSource::new(
            plugin,
            keys.iter().map(|(k, v)| (k.to_string(), (*v).into())),
            crate::plugin::WorkloadGrant::Only(vec![crate::plugin::WorkloadSelector::namespace(
                "billing",
            )]),
        ))
    }

    /// A plugin entry's keys come back pending rather than read, beside the
    /// static keys of the same layer.
    #[test]
    fn a_plugin_layer_keeps_plugin_keys_pending() {
        let secrets = BTreeMap::from([
            (
                "db".to_string(),
                plugin_secret("vault", &[("url", "apps/pg-url")]),
            ),
            (
                "static".to_string(),
                SecretSource::builder()
                    .inline(HashMap::from([("password".to_string(), "pw".to_string())]))
                    .build()
                    .into(),
            ),
        ]);
        let env = EnvironmentLayer::builder()
            .config(HashMap::from([("user".to_string(), "svc".to_string())]))
            .secret_from(vec!["db".to_string(), "static".to_string()])
            .build();
        let (values, pending) = resolve_plugin_environment_layer(
            &env,
            "test",
            &BTreeMap::new(),
            &secrets,
            Path::new("."),
            None,
        )
        .unwrap();
        assert_eq!(
            values,
            HashMap::from([
                ("user".to_string(), "svc".to_string()),
                ("password".to_string(), "pw".to_string())
            ])
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending["url"].source.as_str(), "db");
        assert_eq!(pending["url"].plugin.as_str(), "vault");
        assert_eq!(pending["url"].key.as_str(), "apps/pg-url");
    }

    /// A key a plugin secret supplies, set anywhere else in its layer, is
    /// refused whichever comes first.
    #[test]
    fn a_plugin_secret_key_set_elsewhere_in_the_layer_is_refused() {
        let secrets = BTreeMap::from([
            (
                "db".to_string(),
                plugin_secret("vault", &[("url", "apps/pg-url")]),
            ),
            (
                "db2".to_string(),
                plugin_secret("vault", &[("url", "apps/other")]),
            ),
            (
                "static".to_string(),
                SecretSource::builder()
                    .inline(HashMap::from([(
                        "url".to_string(),
                        "postgres://x".to_string(),
                    )]))
                    .build()
                    .into(),
            ),
        ]);
        let layer = |config: &[(&str, &str)], secret_from: &[&str]| {
            let env = EnvironmentLayer::builder()
                .config(
                    config
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                )
                .secret_from(secret_from.iter().map(|s| s.to_string()).collect())
                .build();
            resolve_plugin_environment_layer(
                &env,
                "binding 'app-db'",
                &BTreeMap::new(),
                &secrets,
                Path::new("."),
                None,
            )
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
        };
        for (config, secret_from, expect) in [
            (
                &[("url", "postgres://inline")][..],
                &["db"][..],
                "in its `config`",
            ),
            (&[][..], &["static", "db"][..], "in its `config`"),
            (
                &[][..],
                &["db", "static"][..],
                "from secret 'static' and from secret 'db'",
            ),
            (
                &[][..],
                &["db", "db2"][..],
                "both secret 'db' and secret 'db2'",
            ),
        ] {
            let err = layer(config, secret_from).unwrap_err();
            assert!(
                err.contains(expect) && err.contains("`url`"),
                "invalid configuration source did not report the expected key and reason"
            );
            assert!(!err.contains("postgres://"), "{err}");
        }
    }

    /// Anything else that reads `secrets:` (a workload's `secretFrom`, a
    /// component plugin's own config) refuses a plugin entry by name.
    #[test]
    fn a_plugin_entry_cannot_be_read_at_start() {
        let secrets = BTreeMap::from([("db".to_string(), plugin_secret("vault", &[("url", "k")]))]);
        let env = EnvironmentLayer::builder()
            .secret_from(vec!["db".to_string()])
            .build();
        let err = resolve_environment_layer(
            Some(&env),
            "workload",
            &BTreeMap::new(),
            &secrets,
            Path::new("."),
            None,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("host.plugins"), "{err:#}");
    }

    /// A plugin entry is told apart from a static one when it parses, and a
    /// mix of the two is refused there.
    #[test]
    fn a_plugin_entry_sets_only_keys() {
        let parse =
            |json: &str| serde_json::from_str::<SecretEntry>(json).map_err(|e| e.to_string());
        assert_eq!(
            parse(r#"{"plugin": "vault", "keys": {"url": "k"}, "workloads": [{"namespace": "billing"}]}"#)
                .unwrap(),
            plugin_secret("vault", &[("url", "k")])
        );
        assert!(matches!(
            parse(r#"{"plugin": "vault", "keys": {"url": "k"}, "workloads": "all"}"#).unwrap(),
            SecretEntry::Plugin(PluginSecretSource {
                workloads: crate::plugin::WorkloadGrant::All,
                ..
            })
        ));
        assert!(matches!(
            parse(r#"{"plugin": "vault", "keys": {"url": "k"}, "workloads": [{"namespace": "billing", "kind": "WorkloadDeployment", "name": "api", "uid": "u"}]}"#).unwrap(),
            SecretEntry::Plugin(PluginSecretSource {
                workloads: crate::plugin::WorkloadGrant::Only(selectors),
                ..
            }) if selectors.iter().all(|s| !s.is_by_name())
        ));
        assert!(matches!(
            parse(r#"{"inline": {"x": "y"}}"#).unwrap(),
            SecretEntry::Static(_)
        ));
        for (json, expect) in [
            (
                r#"{"plugin": "vault", "keys": {"url": "k"}, "inline": {"x": "y"}}"#,
                "only `keys`",
            ),
            (r#"{"plugin": "vault", "keys": {}}"#, "no `keys`"),
            (r#"{"plugin": "vault"}"#, "no `keys`"),
            (r#"{"keys": {"url": "k"}}"#, "without the `plugin`"),
            (r#"{"workloads": "all"}"#, "without the `plugin`"),
            (
                r#"{"plugin": "vault", "keys": {"url": "k"}}"#,
                "no `workloads`",
            ),
            (
                r#"{"plugin": "vault", "keys": {"url": "k"}, "workloads": []}"#,
                "grants no workload",
            ),
            (
                r#"{"plugin": "vault", "keys": {"url": "k"}, "workloads": [{"namespace": "a", "nmae": "b"}]}"#,
                "unknown field `nmae`",
            ),
            (
                r#"{"plugin": "vault", "keys": {"url": "k"}, "workloads": [{"namespace": "a", "kind": "WorkloadDeployment"}]}"#,
                "needs the owner's `name`",
            ),
            (
                r#"{"plugin": "vault", "keys": {"url": "k"}, "workloads": "all", "rotate": "1h"}"#,
                "unknown field `rotate`",
            ),
            (r#"{"fromenv": ["X"]}"#, "unknown field `fromenv`"),
        ] {
            let err = parse(json).unwrap_err();
            assert!(err.contains(expect), "{json}: {err}");
        }
    }

    #[test]
    fn parse_env_file_basic() {
        let dir = TempDir::new().unwrap();
        let f = dir.path().join("a.env");
        std::fs::write(&f, "# comment\nFOO=bar\n\nBAZ=qux\n").unwrap();
        let out = parse_env_file(open_file_secure(&f).unwrap(), &f).unwrap();
        assert_eq!(out.get("FOO").unwrap(), "bar");
        assert_eq!(out.get("BAZ").unwrap(), "qux");
    }

    #[test]
    fn relative_path_must_stay_under_project() {
        let outer = TempDir::new().unwrap();
        let project = outer.path().join("proj");
        std::fs::create_dir(&project).unwrap();
        let outside = outer.path().join("outside.env");
        std::fs::write(&outside, "X=1\n").unwrap();

        let err = resolve_contained_path(Path::new("../outside.env"), &project).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("outside the project directory"), "{}", msg);
    }

    #[test]
    fn relative_path_inside_project_ok() {
        let project = TempDir::new().unwrap();
        let inside = project.path().join("a.env");
        std::fs::write(&inside, "X=1\n").unwrap();

        let resolved = resolve_contained_path(Path::new("a.env"), project.path()).unwrap();
        assert!(resolved.ends_with("a.env"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn secret_file_refuses_a_fifo_without_waiting_for_a_writer() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let dir = TempDir::new().unwrap();
        mkfifoat(CWD, dir.path().join("token"), Mode::RUSR | Mode::WUSR).unwrap();
        let root = dir.path().to_owned();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = open_secret_file(Path::new("token"), &root);
            let _ = send.send(result);
        });
        let err = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("regular file"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_workload_secret_file_may_be_a_named_pipe() {
        let dir = TempDir::new().unwrap();
        let pipe = dir.path().join("secrets.env");
        let made = std::process::Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());
        let writer = std::thread::spawn(move || std::fs::write(pipe, "TOKEN=synthetic\n"));
        let source = SecretSource {
            file: Some("secrets.env".into()),
            ..Default::default()
        };
        let resolved = source.resolve("piped", dir.path(), None).unwrap();
        writer.join().unwrap().unwrap();
        assert_eq!(resolved["TOKEN"], "synthetic");
    }

    // macOS supports O_NOFOLLOW_ANY. On the other targets cap-primitives
    // uses O_PATH to walk directories without requesting read access.
    #[cfg(any(
        target_os = "macos",
        target_os = "android",
        target_os = "emscripten",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "linux",
        target_os = "redox",
    ))]
    #[test]
    fn secret_file_opens_under_a_search_only_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let token = locked.join("token");
        std::fs::write(&token, "TOKEN=synthetic\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o100)).unwrap();
        // Root reads the directory anyway, so the case under test never arises.
        if std::fs::read_dir(&locked).is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let result = open_secret_file(Path::new("locked/token"), dir.path());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn only_owner_readable_secret_modes_are_accepted() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        for (mode, accepted) in [
            (0o600, true),
            (0o400, true),
            (0o640, false),
            (0o604, false),
            (0o644, false),
        ] {
            let path = dir.path().join(format!("{mode:o}.env"));
            std::fs::write(&path, "X=1\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let handle = File::open(&path).unwrap();

            let checked = check_secret_file_perms(&handle, &path).map_err(|err| format!("{err:#}"));
            assert_eq!(checked.is_ok(), accepted, "mode {mode:o}: {checked:?}");
            if let Err(message) = checked {
                assert!(
                    message.contains(&format!("has mode {mode:o}; require 0600 or 0400")),
                    "mode {mode:o}: {message}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn config_and_secret_opens_refuse_a_final_symlink() {
        // Refusing the last hop closes the race between canonicalize and open:
        // a path swapped for a symlink in between fails instead of reading the
        // new target. `configs:` files open through `open_file_secure`, secret
        // files through `open_nofollow`.
        let dir = TempDir::new().unwrap();
        // `open_nofollow` takes a path whose ancestors are already resolved.
        let root = dir.path().canonicalize().unwrap();
        let real = root.join("real.env");
        std::fs::write(&real, "X=1\n").unwrap();
        let link = root.join("link.env");
        // Relative, so `open_nofollow` refuses it for being a link rather than
        // for leading out of the directory it opens within.
        std::os::unix::fs::symlink("real.env", &link).unwrap();

        type Open = fn(&Path) -> std::io::Result<File>;
        let opens: [(&str, Open); 3] = [
            ("open_file_secure", open_file_secure),
            ("open_nofollow, file", |path| open_nofollow(path, true)),
            ("open_nofollow, file or pipe", |path| {
                open_nofollow(path, false)
            }),
        ];
        for (name, open) in opens {
            open(&real).unwrap_or_else(|err| panic!("{name} refused a regular file: {err}"));
            let Err(err) = open(&link) else {
                panic!("{name} followed a symlink");
            };
            assert_eq!(
                err.raw_os_error(),
                Some(rustix::io::Errno::LOOP.raw_os_error()),
                "{name}: expected ELOOP, got {err:?}"
            );
        }
    }

    #[test]
    fn missing_named_ref_errors() {
        let mut env = EnvironmentLayer::default();
        env.config_from.push("missing".into());
        let project = TempDir::new().unwrap();
        let err = resolve_environment_layer(
            Some(&env),
            "workload",
            &BTreeMap::new(),
            &BTreeMap::new(),
            project.path(),
            None,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("missing"));
    }

    #[test]
    fn parse_env_file_rejects_missing_equals() {
        let dir = TempDir::new().unwrap();
        let f = dir.path().join("a.env");
        std::fs::write(&f, "FOO=bar\nNOEQUALS\n").unwrap();
        let err = parse_env_file(open_file_secure(&f).unwrap(), &f).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("line 2"), "{}", msg);
        assert!(msg.contains("not KEY=VALUE"), "{}", msg);
    }

    #[test]
    fn parse_env_file_rejects_empty_key() {
        let dir = TempDir::new().unwrap();
        let f = dir.path().join("a.env");
        std::fs::write(&f, "=value\n").unwrap();
        let err = parse_env_file(open_file_secure(&f).unwrap(), &f).unwrap_err();
        assert!(format!("{err:#}").contains("empty key"));
    }

    #[test]
    fn from_env_resolves_set_var_and_errors_on_missing() {
        let var = "WASH_TEST_FROM_ENV";
        let project = TempDir::new().unwrap();
        let source = ConfigSource {
            from_env: vec![var.to_string()],
            ..Default::default()
        };

        let out = with_vars([(var, Some("hello"))], || {
            source.resolve("c", project.path())
        })
        .unwrap();
        assert_eq!(out.get(var).unwrap(), "hello");

        let err = with_vars([(var, None::<&str>)], || {
            source.resolve("c", project.path())
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains(var));
    }

    #[test]
    fn source_precedence_inline_then_file_then_from_env() {
        // Within one source: inline → file → fromEnv (later wins). Use the
        // same key in all three so we can observe overrides.
        let project = TempDir::new().unwrap();
        let var = "WASH_TEST_PRECEDENCE";

        let f = project.path().join("a.env");
        std::fs::write(&f, format!("{var}=from_file\n")).unwrap();

        let source = ConfigSource {
            inline: HashMap::from([(var.to_string(), "from_inline".into())]),
            file: Some(f.clone()),
            dir: None,
            from_env: vec![var.to_string()],
        };
        let out = with_vars([(var, Some("from_env"))], || {
            source.resolve("c", project.path())
        })
        .unwrap();
        assert_eq!(out.get(var).unwrap(), "from_env", "fromEnv must win");

        // Drop fromEnv → file should win over inline.
        let source_no_env = ConfigSource {
            from_env: vec![],
            ..source.clone()
        };
        let out = source_no_env.resolve("c", project.path()).unwrap();
        assert_eq!(
            out.get(var).unwrap(),
            "from_file",
            "file must win over inline"
        );
    }

    #[test]
    fn dir_source_reads_one_file_per_key_like_a_k8s_volume_mount() {
        // A Kubernetes ConfigMap/Secret volume mount projects one regular
        // file per key (in practice via a symlink farm); `dir:` reads that
        // shape directly — filename is the key, content is the value.
        let project = TempDir::new().unwrap();
        let mount = project.path().join("mounted");
        std::fs::create_dir(&mount).unwrap();
        std::fs::write(mount.join("etcd-prefix"), "/wasmcloud/secrets").unwrap();
        std::fs::write(mount.join("api-key"), "s3cr3t-value").unwrap();
        // Kubelet bookkeeping entries (`..data`, `..2024_01_01.../`) must be
        // ignored, not read as keys.
        std::fs::create_dir(mount.join("..2024_01_01_00_00_00.123456789")).unwrap();
        std::fs::write(
            mount.join("..2024_01_01_00_00_00.123456789/api-key"),
            "stale",
        )
        .unwrap();

        let source = ConfigSource {
            dir: Some(mount),
            ..Default::default()
        };
        let out = source.resolve("mounted", project.path()).unwrap();
        assert_eq!(out.len(), 2, "hidden bookkeeping entries must be skipped");
        assert_eq!(out.get("etcd-prefix").unwrap(), "/wasmcloud/secrets");
        assert_eq!(out.get("api-key").unwrap(), "s3cr3t-value");
    }

    #[cfg(unix)]
    #[test]
    fn dir_source_follows_symlinks_like_a_projected_volume() {
        // The real K8s shape: the top-level entry is a symlink into a
        // timestamped target directory, not a regular file directly.
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        let mount = project.path().join("mounted");
        // The timestamped target lives *inside* the mount root, same as a
        // real kubelet-projected volume, not beside it.
        let target_dir = mount.join("..2024_01_01_00_00_00.123456789");
        std::fs::create_dir(&mount).unwrap();
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::write(target_dir.join("api-key"), "s3cr3t-value").unwrap();
        symlink(target_dir.join("api-key"), mount.join("api-key")).unwrap();

        let source = SecretSource {
            dir: Some(mount),
            ..Default::default()
        };
        let out = source.resolve("mounted", project.path(), None).unwrap();
        assert_eq!(out.get("api-key").unwrap(), "s3cr3t-value");
    }

    #[test]
    fn dir_source_rejects_unsafe_path() {
        // The sibling is readable and well formed, so only the containment
        // check can refuse it.
        let outer = TempDir::new().unwrap();
        let project = outer.path().join("project");
        let sibling = outer.path().join("sibling");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        std::fs::write(sibling.join("api-key"), "s3cr3t-value").unwrap();

        let dir = Some(PathBuf::from("../sibling"));
        let config = ConfigSource {
            dir: dir.clone(),
            ..Default::default()
        };
        let secret = SecretSource {
            dir,
            ..Default::default()
        };
        for (kind, resolved) in [
            ("config", config.resolve("escape", &project)),
            ("secret", secret.resolve("escape", &project, None)),
        ] {
            let Err(err) = resolved else {
                panic!("the {kind} source read a directory outside the project");
            };
            let message = format!("{err:#}");
            assert!(
                message.contains("outside the project directory"),
                "{kind}: {message}"
            );
        }
    }

    /// The CVE-2025-62725 case: the mount is inside the project, and one of
    /// its entries links to a file outside the mount.
    #[cfg(unix)]
    #[test]
    fn dir_source_rejects_an_entry_symlinked_out_of_the_mount() {
        let project = TempDir::new().unwrap();
        let mount = project.path().join("mounted");
        std::fs::create_dir(&mount).unwrap();
        let outside = project.path().join("id_rsa");
        std::fs::write(&outside, "s3cr3t-value").unwrap();
        std::os::unix::fs::symlink(&outside, mount.join("api-key")).unwrap();

        let config = ConfigSource {
            dir: Some(mount.clone()),
            ..Default::default()
        };
        let secret = SecretSource {
            dir: Some(mount),
            ..Default::default()
        };
        for (kind, resolved) in [
            ("config", config.resolve("linked", project.path())),
            ("secret", secret.resolve("linked", project.path(), None)),
        ] {
            let Err(err) = resolved else {
                panic!("the {kind} source followed an entry out of its mount");
            };
            let message = format!("{err:#}");
            assert!(
                message.contains("api-key")
                    && message.contains("resolves outside the mounted directory"),
                "{kind}: {message}"
            );
            assert!(!message.contains("s3cr3t-value"), "{kind}: {message}");
        }
    }

    #[test]
    fn env_layer_precedence_inline_then_config_from_then_secret_from() {
        // Across envFrom layers: inline → configFrom → secretFrom (later wins),
        // matching K8s envFrom merge semantics. Each layer also writes a
        // disjoint marker key so a regression that silently drops a layer is
        // caught even when the conflicting key still gets a winning value.
        let project = TempDir::new().unwrap();
        let env = EnvironmentLayer {
            config: HashMap::from([
                ("KEY".into(), "from_inline".into()),
                ("ONLY_INLINE".into(), "1".into()),
            ]),
            config_from: vec!["shared_cfg".into()],
            secret_from: vec!["shared_sec".into()],
        };
        let configs = BTreeMap::from([(
            "shared_cfg".to_string(),
            ConfigSource {
                inline: HashMap::from([
                    ("KEY".into(), "from_config".into()),
                    ("ONLY_CONFIG".into(), "1".into()),
                ]),
                ..Default::default()
            },
        )]);
        let secrets = BTreeMap::from([(
            "shared_sec".to_string(),
            SecretEntry::Static(SecretSource {
                inline: HashMap::from([
                    ("KEY".into(), "from_secret".into()),
                    ("ONLY_SECRET".into(), "1".into()),
                ]),
                ..Default::default()
            }),
        )]);

        // The secret source has no `file:`, so no perm check fires.
        let env = resolve_environment_layer(
            Some(&env),
            "workload",
            &configs,
            &secrets,
            project.path(),
            None,
        )
        .unwrap();
        assert_eq!(
            env.get("KEY").unwrap(),
            "from_secret",
            "secretFrom must win"
        );
        // Disjoint markers prove every layer ran.
        assert_eq!(
            env.get("ONLY_INLINE").unwrap(),
            "1",
            "inline layer was dropped"
        );
        assert_eq!(
            env.get("ONLY_CONFIG").unwrap(),
            "1",
            "configFrom layer was dropped"
        );
        assert_eq!(
            env.get("ONLY_SECRET").unwrap(),
            "1",
            "secretFrom layer was dropped"
        );
    }
}
