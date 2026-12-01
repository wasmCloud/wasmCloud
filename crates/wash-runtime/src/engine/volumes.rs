//! Directory handles retained from volume validation through WASI preopens.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use tokio::sync::RwLock;
use wasmtime_wasi::filesystem::{Descriptor, Dir};
use wasmtime_wasi::{FsPerms, OpenMode};

use crate::engine::ctx::ActiveCtx;
use crate::engine::workload::WorkloadComponent;
use crate::types::VolumeMount;

/// A directory opened without following links after its path was checked.
#[derive(Debug, Clone)]
pub(crate) struct OpenedVolume {
    pub(crate) path: PathBuf,
    dir: Arc<std::fs::File>,
}

/// A pinned directory with the permissions and name exposed to the guest.
#[derive(Clone)]
pub(crate) struct ResolvedVolumeMount {
    dir: Dir,
    mount_path: String,
}

impl ResolvedVolumeMount {
    pub(crate) fn from_opened(volume: &OpenedVolume, mount: &VolumeMount) -> anyhow::Result<Self> {
        Self::new(volume, &mount.mount_path, mount.read_only)
    }

    /// Mount an opened directory at `mount_path` in the guest. The path is
    /// refused unless [`normalize_mount_path`] accepts it.
    pub(crate) fn new(
        volume: &OpenedVolume,
        mount_path: &str,
        read_only: bool,
    ) -> anyhow::Result<Self> {
        let mount_path = normalize_mount_path(mount_path)
            .map_err(|why| anyhow::anyhow!("volumeMount mountPath {mount_path:?} {why}"))?;
        let (perms, mode) = if read_only {
            (FsPerms::ReadOnly, OpenMode::READ)
        } else {
            (FsPerms::ReadWrite, OpenMode::READ | OpenMode::WRITE)
        };
        Ok(Self {
            dir: Dir::new(volume.dir.try_clone()?, perms, mode, false),
            mount_path,
        })
    }

    pub(crate) async fn from_mount(host_path: &Path, mount: &VolumeMount) -> anyhow::Result<Self> {
        let path = host_path.to_path_buf();
        let volume =
            tokio::task::spawn_blocking(move || ReservedHostPaths::default().open(&path)).await??;
        Self::from_opened(&volume, mount)
    }

    /// The path the guest sees the directory at.
    #[cfg(all(test, feature = "host-component-plugins", feature = "oci"))]
    pub(crate) fn mount_path(&self) -> &str {
        &self.mount_path
    }
}

/// A guest mount path without empty segments or a trailing `/`, so `/models`
/// and `/models/` name one mount.
pub(crate) fn normalize_mount_path(path: &str) -> Result<String, &'static str> {
    let rest = path.strip_prefix('/').ok_or("must be absolute")?;
    let mut normalized = String::new();
    for part in rest.split('/').filter(|part| !part.is_empty()) {
        if part == "." || part == ".." {
            return Err("must not contain `.` or `..`");
        }
        normalized.push('/');
        normalized.push_str(part);
    }
    if normalized.is_empty() {
        normalized.push('/');
    }
    Ok(normalized)
}

/// Expose retained handles alongside any preopens supplied by an embedder.
impl ActiveCtx<'_> {
    fn volume_directories(
        &mut self,
    ) -> wasmtime::Result<Vec<(wasmtime::component::Resource<Descriptor>, String)>> {
        let mut view = wasmtime_wasi::filesystem::WasiFilesystemCtxView {
            ctx: self.ctx.ctx.filesystem(),
            table: self.table,
        };
        let mut directories =
            wasmtime_wasi::p2::bindings::filesystem::preopens::Host::get_directories(&mut view)?;
        for mount in &self.ctx.volume_mounts {
            let descriptor = self.table.push(Descriptor::Dir(mount.dir.clone()))?;
            directories.push((descriptor, mount.mount_path.clone()));
        }
        Ok(directories)
    }
}

impl wasmtime_wasi::p2::bindings::filesystem::preopens::Host for ActiveCtx<'_> {
    fn get_directories(
        &mut self,
    ) -> wasmtime::Result<Vec<(wasmtime::component::Resource<Descriptor>, String)>> {
        self.volume_directories()
    }
}

impl wasmtime_wasi::p3::bindings::filesystem::preopens::Host for ActiveCtx<'_> {
    fn get_directories(
        &mut self,
    ) -> wasmtime::Result<Vec<(wasmtime::component::Resource<Descriptor>, String)>> {
        self.volume_directories()
    }
}

pub(crate) async fn resolve_volume_mounts(
    volume_mounts: &[(PathBuf, VolumeMount)],
) -> anyhow::Result<Vec<ResolvedVolumeMount>> {
    let mut resolved = Vec::with_capacity(volume_mounts.len());
    for (host_path, mount) in volume_mounts {
        resolved.push(ResolvedVolumeMount::from_mount(host_path, mount).await?);
    }
    Ok(resolved)
}

/// Resolve and cache the volume mounts for the given components in the workload
/// component map.
///
/// Open unresolved mounts outside the components lock. Existing handles are kept.
pub(crate) async fn resolve_component_volume_mounts_in_map(
    components: &Arc<RwLock<BTreeMap<Arc<str>, Box<WorkloadComponent>>>>,
    component_ids: &[Arc<str>],
) -> anyhow::Result<()> {
    let pending = {
        let components = components.read().await;
        let mut pending = Vec::new();
        for component_id in component_ids {
            let component = components
                .get(component_id)
                .with_context(|| format!("component '{component_id}' not found"))?;
            if component.metadata.resolved_volume_mounts.is_empty()
                && !component.metadata.volume_mounts.is_empty()
            {
                pending.push((
                    component_id.clone(),
                    component.metadata.volume_mounts.clone(),
                ));
            }
        }
        pending
    };

    if pending.is_empty() {
        return Ok(());
    }

    let mut resolved = Vec::with_capacity(pending.len());
    for (component_id, volume_mounts) in pending {
        resolved.push((component_id, resolve_volume_mounts(&volume_mounts).await?));
    }

    let mut components = components.write().await;
    for (component_id, resolved_volume_mounts) in resolved {
        let component = components
            .get_mut(&component_id)
            .with_context(|| format!("component '{component_id}' not found"))?;
        if component.metadata.resolved_volume_mounts.is_empty() {
            component.metadata.resolved_volume_mounts = resolved_volume_mounts;
        }
    }

    Ok(())
}

/// `path` as is, or taken against the working directory if it is relative.
fn absolute_from_cwd(path: PathBuf) -> PathBuf {
    if path.is_relative() {
        std::env::current_dir().unwrap_or_default().join(path)
    } else {
        path
    }
}

/// Host paths no workload volume may expose: the host's own credentials and
/// configuration, and the `emptyDir` scratch root holding every workload's
/// scratch. Kernel filesystems such as `/proc` are refused as well, whatever
/// is reserved (see [`kernel_mounts`]).
///
/// A `hostPath` volume is refused when it equals a reserved path, lies inside
/// one, or contains one, since a volume containing a credential file exposes
/// it — and, when writable, lets the workload replace it.
///
/// Each reserved path is resolved again at every check, not once: a Kubernetes
/// Secret file resolves through a `..data` link that rotation repoints, and a
/// path such as an OCI cache may not exist until after the host starts. It is
/// matched both as written and as it resolves now, and a path that does not
/// exist resolves through its nearest existing ancestor.
#[derive(Debug, Clone, Default)]
pub struct ReservedHostPaths(Arc<[PathBuf]>);

impl ReservedHostPaths {
    /// Reserve `paths`; a relative one is taken against the working directory.
    pub fn new(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut reserved: Vec<PathBuf> = paths.into_iter().map(absolute_from_cwd).collect();
        reserved.sort();
        reserved.dedup();
        Self(reserved.into())
    }

    /// Open the checked directory without following replacement symlinks.
    pub(crate) fn open(&self, volume: &Path) -> anyhow::Result<OpenedVolume> {
        let path = self.check(volume)?;
        Self::open_checked(volume, path)
    }

    fn open_checked(volume: &Path, path: PathBuf) -> anyhow::Result<OpenedVolume> {
        let dir = open_canonical_dir(&path)
            .with_context(|| format!("failed to open hostPath volume '{}'", volume.display()))?;
        Ok(OpenedVolume {
            path,
            dir: Arc::new(dir),
        })
    }

    /// Check the path without exposing reserved names in the returned error.
    fn check(&self, volume: &std::path::Path) -> anyhow::Result<PathBuf> {
        let canonical = canonicalize_volume(volume)?;
        self.check_canonical(volume, &canonical)?;
        Ok(canonical)
    }

    fn check_canonical(&self, volume: &Path, canonical: &Path) -> anyhow::Result<()> {
        let exposed = |reserved: &std::path::Path| {
            canonical.starts_with(reserved) || reserved.starts_with(canonical)
        };
        if let Some(kernel) = kernel_mounts().into_iter().find(|mount| exposed(mount)) {
            tracing::warn!(
                volume = %canonical.display(),
                mount = %kernel.display(),
                "refused a hostPath volume that would expose a kernel filesystem"
            );
            anyhow::bail!(
                "hostPath volume '{}' would expose the kernel filesystem at '{}', through which a \
                 workload could reach the host's memory, devices or kernel settings",
                volume.display(),
                kernel.display()
            );
        }
        match self.exposed_by(canonical) {
            Some(reserved) => {
                tracing::warn!(
                    volume = %canonical.display(),
                    reserved = %reserved.display(),
                    "refused a hostPath volume that would expose a reserved host path"
                );
                anyhow::bail!(
                    "hostPath volume '{}' would expose a path this host reserves: its own \
                     credentials or configuration, or the emptyDir scratch holding other \
                     workloads' volumes",
                    volume.display()
                )
            }
            None => Ok(()),
        }
    }

    /// The listed path `canonical` equals, lies inside, or contains.
    fn exposed_by(&self, canonical: &Path) -> Option<&PathBuf> {
        exposed_in(&self.0, canonical)
    }
}

/// The path in `listed` that `canonical` equals, lies inside, or contains,
/// matching each listed path both as written and as it resolves now.
fn exposed_in<'a>(listed: &'a [PathBuf], canonical: &Path) -> Option<&'a PathBuf> {
    let exposed = |listed: &Path| canonical.starts_with(listed) || listed.starts_with(canonical);
    listed
        .iter()
        .find(|listed| exposed(listed) || exposed(&resolve_existing(listed)))
}

/// Directories host plugins mount, which no workload volume may expose. One
/// list is shared by every clone of a [`HostPathPolicy`]. A path appears once
/// for each registration of it, so a plugin unloading does not reopen a
/// directory another plugin still mounts.
type PluginVolumes = Arc<std::sync::RwLock<Arc<PluginVolumePaths>>>;

#[derive(Debug, Clone, Default)]
struct PluginVolumePaths {
    /// Configured paths follow symlink changes when a workload is checked.
    configured: Vec<PathBuf>,
    /// Canonical paths reserved before the plugin opens its directories.
    registered: Vec<PathBuf>,
}

impl PluginVolumePaths {
    fn exposed_by(&self, canonical: &Path) -> Option<&PathBuf> {
        self.registered
            .iter()
            .find(|path| canonical.starts_with(path) || path.starts_with(canonical))
            .or_else(|| exposed_in(&self.configured, canonical))
    }
}

/// A plugin's claim that keeps workloads out of the directories it mounts.
/// The plugin and its supervisor share this claim until both release it.
#[cfg(all(feature = "host-component-plugins", feature = "oci"))]
#[derive(Debug)]
#[must_use = "the directories are released when this is dropped"]
pub(crate) struct PluginVolumeRegistration {
    listed: PluginVolumes,
    paths: Vec<PathBuf>,
}

#[cfg(all(feature = "host-component-plugins", feature = "oci"))]
impl Drop for PluginVolumeRegistration {
    fn drop(&mut self) {
        let mut listed = self
            .listed
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let registered = &mut Arc::make_mut(&mut listed).registered;
        for path in &self.paths {
            if let Some(at) = registered.iter().position(|listed| listed == path) {
                registered.swap_remove(at);
            }
        }
    }
}

fn canonicalize_volume(volume: &Path) -> anyhow::Result<PathBuf> {
    volume.canonicalize().map_err(|err| {
        anyhow::anyhow!(
            "failed to resolve hostPath volume '{}': {err}",
            volume.display()
        )
    })
}

/// Which host directories a workload's `hostPath` volume may name.
///
/// This is a host-wide guardrail for a trusted embedder or operator, and for
/// migrating hosts whose workloads already mount host directories. It is not a
/// multi-tenant storage policy: every workload on the host may name any
/// directory it permits. Where tenants author workloads, their raw `hostPath`
/// volumes should be disabled in the control plane, which should instead
/// project an already-open, per-workload directory into the runtime.
///
/// A volume is resolved to its canonical path first, and every rule is applied
/// to that path, so neither `..` nor a symlink inside a permitted directory
/// reaches outside it. The canonical path is also the one opened and mounted.
#[derive(Debug, Clone, Default)]
pub(crate) struct HostPathPolicy {
    /// Shared by every clone of the engine that owns this policy, so a path
    /// reserved through one of them is refused through all of them.
    reserved: Arc<std::sync::RwLock<ReservedHostPaths>>,
    /// Directories host plugins mount. No workload volume may expose one.
    /// Shared by every clone, so a plugin that loads after the engine is
    /// built still keeps workloads out of its volumes.
    plugin_volumes: PluginVolumes,
    /// Directories a volume must lie within. Empty permits none.
    allowed: Arc<[PathBuf]>,
    meters: Option<Arc<crate::host::quota::PolicyMeters>>,
}

impl HostPathPolicy {
    /// Reserve further paths, for this policy and every clone of it.
    #[cfg(feature = "oci")]
    pub(crate) fn reserve(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut reserved = self
            .reserved
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *reserved = ReservedHostPaths::new(reserved.0.iter().cloned().chain(paths));
    }

    /// Relative paths in either list are taken against the working directory.
    /// The scratch root is reserved alongside `reserved`.
    pub(crate) fn new(
        reserved: impl IntoIterator<Item = PathBuf>,
        allowed: impl IntoIterator<Item = PathBuf>,
        scratch: Option<PathBuf>,
        meters: Option<Arc<crate::host::quota::PolicyMeters>>,
    ) -> Self {
        Self {
            reserved: Arc::new(std::sync::RwLock::new(ReservedHostPaths::new(
                reserved.into_iter().chain(scratch),
            ))),
            plugin_volumes: Arc::default(),
            allowed: ReservedHostPaths::new(allowed).0,
            meters,
        }
    }

    /// Keep workload volumes out of these directories for as long as the
    /// policy lives, before any plugin that mounts them has loaded. Adds to
    /// the shared list, so every clone sees them.
    pub(crate) fn with_plugin_volumes(self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.reserve_plugin_volumes(paths);
        self
    }

    /// Keep workload volumes out of these directories for as long as the
    /// policy lives, whatever becomes of the plugin that mounts them: one that
    /// fails, or whose supervisor stops restarting it, releases its load-time
    /// registration but not these. Adds to the shared list, so every clone
    /// sees them.
    pub(crate) fn reserve_plugin_volumes(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: Vec<_> = paths.into_iter().map(absolute_from_cwd).collect();
        let mut listed = self
            .plugin_volumes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let configured = &mut Arc::make_mut(&mut listed).configured;
        for path in paths {
            if !configured.contains(&path) {
                configured.push(path);
            }
        }
    }

    /// Reserve the canonical paths before opening the plugin's directories.
    /// If any open fails, the temporary registration is released.
    /// A workload that already holds a directory keeps it.
    #[cfg(all(feature = "host-component-plugins", feature = "oci"))]
    pub(crate) fn open_plugin_volumes(
        &self,
        volumes: Vec<(String, PathBuf)>,
        owner: &str,
    ) -> anyhow::Result<(BTreeMap<String, OpenedVolume>, PluginVolumeRegistration)> {
        let reserved = self.reserved_snapshot();
        let mut checked = Vec::with_capacity(volumes.len());
        for (name, path) in volumes {
            let canonical = reserved.check(&path).with_context(|| {
                format!(
                    "{owner}: volume '{name}' hostPath {} cannot be mounted",
                    path.display()
                )
            })?;
            checked.push((name, path, canonical));
        }
        let registration = self.register_plugin_volumes(
            checked
                .iter()
                .map(|(_, _, canonical)| canonical.clone())
                .collect(),
        );
        let mut opened = BTreeMap::new();
        for (name, path, canonical) in checked {
            let dir = ReservedHostPaths::open_checked(&path, canonical)
                .with_context(|| format!("{owner}: volume '{name}' cannot be mounted"))?;
            opened.insert(name, dir);
        }
        Ok((opened, registration))
    }

    #[cfg(all(feature = "host-component-plugins", feature = "oci"))]
    fn register_plugin_volumes(&self, paths: Vec<PathBuf>) -> PluginVolumeRegistration {
        let mut listed = self
            .plugin_volumes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::make_mut(&mut listed)
            .registered
            .extend(paths.iter().cloned());
        PluginVolumeRegistration {
            listed: Arc::clone(&self.plugin_volumes),
            paths,
        }
    }

    fn reserved_snapshot(&self) -> ReservedHostPaths {
        self.reserved
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Check a workload's `hostPath` volume and open the directory that was
    /// checked. Every rule applies.
    pub(crate) fn open(&self, volume: &Path) -> anyhow::Result<OpenedVolume> {
        let canonical = canonicalize_volume(volume)?;
        loop {
            // A cheap clone of the list, so the check's file I/O holds no lock.
            let reserved = self.reserved_snapshot();
            let listed = Arc::clone(
                &self
                    .plugin_volumes
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            reserved
                .check_canonical(volume, &canonical)
                .and_then(|()| Self::check_plugin_volumes(&listed, volume, &canonical))
                .and_then(|()| self.check_allowed(volume, &canonical))
                .inspect_err(|_| {
                    if let Some(meters) = &self.meters {
                        meters.record_host_path_denied();
                    }
                })?;
            let opened = ReservedHostPaths::open_checked(volume, canonical.clone())?;
            // Filesystem work uses an immutable snapshot outside the lock.
            // Retry if a plugin registered while this directory was opening.
            let current = self
                .plugin_volumes
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if Arc::ptr_eq(&listed, &current) {
                return Ok(opened);
            }
        }
    }

    /// A workload volume must not expose a directory a host plugin mounts: a
    /// workload able to write it could change what the plugin serves.
    fn check_plugin_volumes(
        listed: &PluginVolumePaths,
        volume: &Path,
        canonical: &Path,
    ) -> anyhow::Result<()> {
        let Some(plugin_volume) = listed.exposed_by(canonical) else {
            return Ok(());
        };
        tracing::warn!(
            volume = %canonical.display(),
            plugin_volume = %plugin_volume.display(),
            "refused a hostPath volume that would expose a host plugin's volume"
        );
        anyhow::bail!(
            "hostPath volume '{}' would expose a directory a host plugin mounts as a volume",
            volume.display()
        )
    }

    /// A volume must lie within an allowed directory. Each is resolved at the
    /// time of the check, as the reserved paths are, so one that is itself a
    /// link is judged by where it leads now.
    fn check_allowed(&self, volume: &Path, canonical: &Path) -> anyhow::Result<()> {
        if self
            .allowed
            .iter()
            .any(|allowed| canonical.starts_with(resolve_existing(allowed)))
        {
            return Ok(());
        }
        tracing::warn!(
            volume = %canonical.display(),
            "refused a hostPath volume outside the host paths this host permits"
        );
        anyhow::bail!(
            "hostPath volume '{}' is outside the host paths this host permits \
             (--allowed-host-path)",
            volume.display()
        )
    }
}

/// Where kernel filesystems are mounted: no volume may lie inside one or
/// contain one. Through `/proc/self/mem` a workload could read the host's
/// memory, keys included, and change it through a writable volume; `/sys` and
/// `/dev` reach kernel settings and devices. A container's `/dev` is usually a
/// plain tmpfs of device nodes, so it is listed by path as well as by type.
fn kernel_mounts() -> Vec<PathBuf> {
    let mut mounts: Vec<PathBuf> = ["/proc", "/sys", "/dev"]
        .iter()
        .map(PathBuf::from)
        .collect();
    if let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") {
        mounts.extend(kernel_mount_points(&mountinfo));
    }
    mounts
}

/// Filesystem types that expose the kernel rather than stored data.
const KERNEL_FILESYSTEMS: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "debugfs",
    "tracefs",
    "securityfs",
    "cgroup",
    "cgroup2",
    "bpf",
    "configfs",
    "efivarfs",
    "pstore",
    "binfmt_misc",
    "mqueue",
    "fusectl",
];

/// The mount points in a `/proc/<pid>/mountinfo` whose filesystem type is one
/// of [`KERNEL_FILESYSTEMS`].
fn kernel_mount_points(mountinfo: &str) -> impl Iterator<Item = PathBuf> + '_ {
    mountinfo.lines().filter_map(|line| {
        // `id parent dev root mount-point options [optional...] - type source ...`
        let (fields, rest) = line.split_once(" - ")?;
        let mount_point = fields.split(' ').nth(4)?;
        let fs_type = rest.split(' ').next()?;
        KERNEL_FILESYSTEMS
            .contains(&fs_type)
            .then(|| PathBuf::from(unescape_mountinfo(mount_point)))
    })
}

/// Undo mountinfo's octal escapes (`\040` for a space, and so on).
fn unescape_mountinfo(field: &str) -> String {
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        let escaped = match (byte, tail) {
            (b'\\', [a, b, c, ..]) => std::str::from_utf8(&[*a, *b, *c])
                .ok()
                .and_then(|digits| u8::from_str_radix(digits, 8).ok()),
            _ => None,
        };
        match (escaped, tail) {
            (Some(unescaped), [_, _, _, after @ ..]) => {
                out.push(unescaped);
                rest = after;
            }
            _ => {
                out.push(byte);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Walk from the root by handle, rejecting links at every component.
pub(crate) fn open_canonical_dir(path: &Path) -> std::io::Result<std::fs::File> {
    use cap_primitives::fs::{open_ambient_dir, open_dir_nofollow};
    use std::path::Component;

    let root: PathBuf = path
        .components()
        .take_while(|part| matches!(part, Component::Prefix(_) | Component::RootDir))
        .collect();
    let mut dir = open_ambient_dir(&root, cap_primitives::ambient_authority())?;
    for part in path.components().skip(root.components().count()) {
        if !matches!(part, Component::Normal(_)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected a canonical directory path",
            ));
        }
        dir = open_dir_nofollow(&dir, Path::new(part.as_os_str()))?;
    }
    Ok(dir)
}

/// `path` canonicalized through its nearest existing ancestor, with the part
/// that does not exist yet joined back on.
fn resolve_existing(path: &std::path::Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if let Ok(canonical) = current.canonicalize() {
            return missing
                .iter()
                .rev()
                .fold(canonical, |acc, part| acc.join(part));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod reserved_tests {
    use super::*;

    #[test]
    fn a_volume_inside_or_around_a_reserved_path_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let creds = root.path().join("creds");
        let data = root.path().join("data");
        std::fs::create_dir_all(creds.join("nested")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(creds.join("client.key"), "k").unwrap();
        let reserved = ReservedHostPaths::new([creds.join("client.key")]);

        // Containing the file, at any depth, exposes it.
        assert!(reserved.check(&creds).is_err());
        assert!(reserved.check(root.path()).is_err());
        // A sibling directory does not.
        assert_eq!(reserved.check(&data).unwrap(), data.canonicalize().unwrap());
        reserved.check(&creds.join("nested")).unwrap();

        let reserved = ReservedHostPaths::new([creds.clone()]);
        assert!(reserved.check(&creds.join("nested")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_does_not_step_around_a_reservation() {
        let root = tempfile::tempdir().unwrap();
        let creds = root.path().join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        let link = root.path().join("innocent");
        std::os::unix::fs::symlink(&creds, &link).unwrap();
        let reserved = ReservedHostPaths::new([creds]);
        assert!(reserved.check(&link).is_err());
    }

    /// A Kubernetes Secret volume: `tls.key` is a link through `..data`, which
    /// rotation repoints at a new timestamped directory.
    #[cfg(unix)]
    #[test]
    fn a_rotated_secret_stays_reserved() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let secret = root.path().join("secret");
        std::fs::create_dir_all(secret.join("..2026_1")).unwrap();
        std::fs::write(secret.join("..2026_1/tls.key"), "k1").unwrap();
        symlink("..2026_1", secret.join("..data")).unwrap();
        symlink("..data/tls.key", secret.join("tls.key")).unwrap();
        let reserved = ReservedHostPaths::new([secret.join("tls.key")]);

        // Rotation: a new directory, and `..data` swapped onto it.
        std::fs::create_dir_all(secret.join("..2026_2")).unwrap();
        std::fs::write(secret.join("..2026_2/tls.key"), "k2").unwrap();
        std::fs::remove_file(secret.join("..data")).unwrap();
        symlink("..2026_2", secret.join("..data")).unwrap();

        assert!(reserved.check(&secret.join("..data")).is_err());
        assert!(reserved.check(&secret.join("..2026_2")).is_err());
        assert!(reserved.check(&secret).is_err());
    }

    /// Kernel filesystems are refused with no reservations configured at all,
    /// as is any volume that contains one, `/` included.
    #[cfg(unix)]
    #[test]
    fn kernel_filesystems_are_never_exposed() {
        let none = ReservedHostPaths::default();
        for path in ["/", "/dev"] {
            let err = none.check(Path::new(path)).unwrap_err().to_string();
            assert!(err.contains("kernel filesystem"), "{path}: {err}");
        }
        #[cfg(target_os = "linux")]
        for path in ["/proc", "/proc/self", "/sys", "/sys/kernel"] {
            assert!(none.check(Path::new(path)).is_err(), "{path}");
        }
        let data = tempfile::tempdir().unwrap();
        none.check(data.path()).unwrap();
    }

    /// A procfs or sysfs mounted somewhere other than its usual place is found
    /// by type, and a mount point with a space in it is read back whole.
    #[test]
    fn kernel_mounts_are_found_by_type() {
        let mountinfo = "\
22 1 0:21 / /host/proc rw,nosuid shared:5 - proc proc rw
23 1 0:22 / /data rw,relatime shared:6 - ext4 /dev/sda1 rw
24 1 0:23 / /mnt/with\\040space rw - sysfs sysfs rw
25 1 0:24 / /var/lib/kubelet rw - overlay overlay rw";
        let found: Vec<PathBuf> = kernel_mount_points(mountinfo).collect();
        assert_eq!(
            found,
            [
                PathBuf::from("/host/proc"),
                PathBuf::from("/mnt/with space")
            ]
        );
    }

    /// A reserved path created after the host started, such as an OCI cache
    /// on its first pull, is reserved from then on.
    #[test]
    fn a_path_created_later_is_reserved_once_it_exists() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let reserved = ReservedHostPaths::new([cache.clone()]);
        std::fs::create_dir_all(cache.join("blobs")).unwrap();
        assert!(reserved.check(&cache).is_err());
        assert!(reserved.check(&cache.join("blobs")).is_err());
        assert!(reserved.check(root.path()).is_err());
    }
}

#[cfg(all(test, unix))]
mod pinned_tests {
    use super::*;
    use crate::engine::ctx::Ctx;
    use std::os::unix::fs::symlink;
    use wasmtime::component::{Resource, ResourceTable};
    use wasmtime_wasi::p2::bindings::filesystem::types::{
        DescriptorFlags, HostDescriptor, OpenFlags, PathFlags,
    };

    #[test]
    fn a_link_swapped_after_the_check_is_refused_at_any_depth() {
        for replace_parent in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let safe = root.path().join("data/volume");
            let secret = root.path().join("secret/volume");
            std::fs::create_dir_all(&safe).unwrap();
            std::fs::create_dir_all(&secret).unwrap();
            let reserved = ReservedHostPaths::new([secret.clone()]);
            let checked = reserved.check(&safe).unwrap();
            let replaced = if replace_parent {
                safe.parent().unwrap()
            } else {
                &safe
            };
            std::fs::rename(replaced, root.path().join("original")).unwrap();
            let target = if replace_parent {
                "secret"
            } else {
                "../secret/volume"
            };
            symlink(target, replaced).unwrap();
            assert!(open_canonical_dir(&checked).is_err());
        }
    }

    #[tokio::test]
    async fn p2_and_p3_preopens_keep_the_checked_directory_and_permissions() {
        crate::init_crypto();
        let root = tempfile::tempdir().unwrap();
        let safe = root.path().join("data");
        let secret = root.path().join("secret");
        std::fs::create_dir(&safe).unwrap();
        std::fs::create_dir(&secret).unwrap();
        std::fs::write(safe.join("value"), "safe").unwrap();
        std::fs::write(secret.join("value"), "private key").unwrap();
        let reserved = ReservedHostPaths::new([secret.join("value")]);
        let volume = reserved.open(&safe).unwrap();
        std::fs::rename(&safe, root.path().join("original")).unwrap();
        symlink("secret", &safe).unwrap();

        for p3 in [false, true] {
            for read_only in [false, true] {
                let mount = VolumeMount {
                    name: "data".into(),
                    mount_path: "/data".into(),
                    read_only,
                };
                let resolved = ResolvedVolumeMount::from_opened(&volume, &mount).unwrap();
                let mut ctx = Ctx::builder("workload", "component").build();
                ctx.volume_mounts.push(resolved);
                let mut table = ResourceTable::new();
                let mut active = ActiveCtx {
                    ctx: &mut ctx,
                    table: &mut table,
                };
                let mut directories = if p3 {
                    wasmtime_wasi::p3::bindings::filesystem::preopens::Host::get_directories(
                        &mut active,
                    )
                    .unwrap()
                } else {
                    wasmtime_wasi::p2::bindings::filesystem::preopens::Host::get_directories(
                        &mut active,
                    )
                    .unwrap()
                };
                assert_eq!(directories.len(), 1);
                let (directory, name) = directories.pop().unwrap();
                assert_eq!(name, "/data");
                let mut view = wasmtime_wasi::filesystem::WasiFilesystemCtxView {
                    ctx: ctx.ctx.filesystem(),
                    table: &mut table,
                };
                let file = view
                    .open_at(
                        Resource::new_borrow(directory.rep()),
                        PathFlags::empty(),
                        "value".into(),
                        OpenFlags::empty(),
                        DescriptorFlags::READ,
                    )
                    .await
                    .unwrap();
                assert_eq!(view.read(file, 32, 0).await.unwrap().0, b"safe");
                let write = view
                    .open_at(
                        Resource::new_borrow(directory.rep()),
                        PathFlags::empty(),
                        "new".into(),
                        OpenFlags::CREATE,
                        DescriptorFlags::WRITE,
                    )
                    .await;
                assert_eq!(write.is_err(), read_only);
            }
        }
        assert!(!secret.join("new").exists());
    }

    #[test]
    fn an_existing_allowed_symlink_can_be_pinned() {
        let root = tempfile::tempdir().unwrap();
        let safe = root.path().join("data");
        std::fs::create_dir(&safe).unwrap();
        symlink("data", root.path().join("alias")).unwrap();
        ReservedHostPaths::default()
            .open(&root.path().join("alias"))
            .unwrap();
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod allowlist_tests {
    use super::*;
    use crate::host::quota::PolicyMeters;

    fn policy(allowed: &[&Path]) -> (HostPathPolicy, Arc<PolicyMeters>) {
        let meters = Arc::new(PolicyMeters::default());
        let policy = HostPathPolicy::new(
            [],
            allowed.iter().map(|p| p.to_path_buf()),
            None,
            Some(Arc::clone(&meters)),
        );
        (policy, meters)
    }

    #[test]
    fn a_volume_must_lie_within_an_allowed_directory() {
        let root = tempfile::tempdir().unwrap();
        let allowed = root.path().join("allowed");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(allowed.join("nested")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let (policy, meters) = policy(&[&allowed]);

        assert_eq!(
            policy.open(&allowed.join("nested")).unwrap().path,
            allowed.join("nested").canonicalize().unwrap()
        );
        policy.open(&allowed).unwrap();
        assert!(policy.open(&outside).is_err());
        assert!(policy.open(root.path()).is_err());
        // Judged after canonicalization, so `..` cannot climb out.
        assert!(policy.open(&allowed.join("nested/../../outside")).is_err());
        assert_eq!(meters.host_path_denied(), 3);
    }

    /// A match on the path's text would take `/data-secret` for part of
    /// `/data`; matching whole components does not.
    #[test]
    fn a_sibling_sharing_a_name_prefix_is_outside() {
        let root = tempfile::tempdir().unwrap();
        let allowed = root.path().join("data");
        let sibling = root.path().join("data-secret");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let (policy, _) = policy(&[&allowed]);
        assert!(policy.open(&sibling).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_an_allowed_directory_cannot_lead_out() {
        let root = tempfile::tempdir().unwrap();
        let allowed = root.path().join("allowed");
        let secret = root.path().join("secret");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        std::os::unix::fs::symlink(&secret, allowed.join("escape")).unwrap();
        let (policy, _) = policy(&[&allowed]);
        assert!(policy.open(&allowed.join("escape")).is_err());
    }

    /// An allowed directory that is itself a link is judged by where it leads.
    #[cfg(unix)]
    #[test]
    fn an_allowed_directory_behind_a_link_is_honored() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir_all(real.join("vol")).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (policy, _) = policy(&[&link]);
        policy.open(&link.join("vol")).unwrap();
        policy.open(&real.join("vol")).unwrap();
    }

    #[test]
    fn no_allowed_directory_permits_no_volume() {
        let root = tempfile::tempdir().unwrap();
        let (policy, meters) = policy(&[]);
        let err = policy.open(root.path()).unwrap_err();
        assert!(err.to_string().contains("--allowed-host-path"), "{err}");
        assert_eq!(meters.host_path_denied(), 1);
    }

    /// A kernel filesystem is refused even when an operator lists it as allowed.
    #[cfg(unix)]
    #[test]
    fn a_kernel_filesystem_is_refused_even_when_allowed() {
        let (policy, _) = policy(&[Path::new("/")]);
        for path in ["/", "/dev"] {
            let err = policy.open(Path::new(path)).unwrap_err().to_string();
            assert!(err.contains("kernel filesystem"), "{path}: {err}");
        }
    }

    /// A reserved path is refused even inside an allowed directory.
    #[test]
    fn a_reserved_path_is_refused_even_when_allowed() {
        let root = tempfile::tempdir().unwrap();
        let creds = root.path().join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        let policy = HostPathPolicy::new([creds.clone()], [root.path().to_path_buf()], None, None);
        assert!(policy.open(&creds).is_err());
        assert!(policy.open(root.path()).is_err());
    }

    /// A directory a host plugin mounts is refused to a workload even when
    /// allowed: a volume equal to it, inside it, or containing it.
    #[test]
    fn a_plugin_volume_is_refused_to_a_workload_even_when_allowed() {
        let root = tempfile::tempdir().unwrap();
        let models = root.path().join("models");
        let other = root.path().join("other");
        std::fs::create_dir_all(models.join("weights")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let meters = Arc::new(PolicyMeters::default());
        let policy = HostPathPolicy::new(
            [],
            [root.path().to_path_buf()],
            None,
            Some(Arc::clone(&meters)),
        )
        .with_plugin_volumes([models.clone()]);
        for volume in [&models, &models.join("weights"), &root.path().to_path_buf()] {
            let err = policy.open(volume).unwrap_err().to_string();
            assert!(err.contains("host plugin"), "{}: {err}", volume.display());
        }
        assert_eq!(meters.host_path_denied(), 3);
        policy.open(&other).unwrap();
    }

    /// The list binds workloads only: the plugin mounts its directory, and a
    /// second plugin may mount the same one.
    #[cfg(all(feature = "host-component-plugins", feature = "oci"))]
    #[test]
    fn a_plugin_volume_stays_open_to_plugins() {
        let root = tempfile::tempdir().unwrap();
        let policy = HostPathPolicy::new([], [], None, None)
            .with_plugin_volumes([root.path().to_path_buf()]);
        let volumes = vec![("data".to_owned(), root.path().to_path_buf())];
        let _first = policy
            .open_plugin_volumes(volumes.clone(), "first")
            .unwrap();
        let _second = policy.open_plugin_volumes(volumes, "second").unwrap();
    }

    #[cfg(all(feature = "host-component-plugins", feature = "oci"))]
    #[test]
    fn a_failed_plugin_open_releases_only_its_own_reservations() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let file = root.path().join("file");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(&file, b"not a directory").unwrap();
        let policy = HostPathPolicy::new([], [root.path().to_path_buf()], None, None);
        let volumes = vec![("data".to_owned(), data.clone())];
        let first = policy
            .open_plugin_volumes(volumes.clone(), "first")
            .unwrap();

        let mut invalid = volumes;
        invalid.push(("file".to_owned(), file));
        assert!(policy.open_plugin_volumes(invalid, "invalid").is_err());
        assert!(
            policy.open(&data).is_err(),
            "the first plugin still holds data"
        );
        drop(first);
        policy
            .open(&data)
            .expect("the failed plugin released its claim");
    }

    #[cfg(all(feature = "host-component-plugins", feature = "oci"))]
    #[test]
    fn unloading_a_plugin_preserves_a_configured_reservation() {
        let root = tempfile::tempdir().unwrap();
        let policy = HostPathPolicy::new([], [root.path().to_path_buf()], None, None)
            .with_plugin_volumes([root.path().to_path_buf()]);
        let plugin = policy
            .open_plugin_volumes(vec![("data".to_owned(), root.path().to_path_buf())], "test")
            .unwrap();
        drop(plugin);
        assert!(policy.open(root.path()).is_err());
    }

    /// A host reserves its OCI storage on the engine it was given. The handle
    /// an embedder kept is a clone, and must refuse that storage too.
    #[cfg(feature = "oci")]
    #[test]
    fn a_path_reserved_through_one_clone_is_refused_through_every_clone() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let kept = HostPathPolicy::new(
            Vec::<PathBuf>::new(),
            [root.path().to_path_buf()],
            None,
            None,
        );
        let hosts = kept.clone();
        assert!(kept.open(&cache).is_ok());
        hosts.reserve([cache.clone()]);
        assert!(hosts.open(&cache).is_err());
        assert!(kept.open(&cache).is_err());
    }

    /// The scratch root is reserved like a credential path: a volume equal to
    /// it, inside it, or containing it is refused even when allowed, and every
    /// refusal is counted.
    #[test]
    fn the_scratch_root_is_refused_even_when_allowed() {
        let root = tempfile::tempdir().unwrap();
        let scratch = root.path().join("scratch");
        let workload = scratch.join("w1");
        std::fs::create_dir_all(&workload).unwrap();
        let meters = Arc::new(PolicyMeters::default());
        let policy = HostPathPolicy::new(
            [],
            [root.path().to_path_buf(), scratch.clone()],
            Some(scratch.clone()),
            Some(Arc::clone(&meters)),
        );
        for volume in [&scratch, &workload, &root.path().to_path_buf()] {
            let err = policy.open(volume).unwrap_err().to_string();
            assert!(
                err.contains("emptyDir scratch"),
                "{}: {err}",
                volume.display()
            );
        }
        assert_eq!(meters.host_path_denied(), 3);
    }

    /// Every mount is held to one rule, a workload's as a plugin's: the path
    /// is absolute, has no `.` or `..`, and has one spelling.
    #[test]
    fn a_mount_path_must_be_absolute_and_plain() {
        let root = tempfile::tempdir().unwrap();
        let volume = ReservedHostPaths::default().open(root.path()).unwrap();
        let mount = |mount_path: &str| VolumeMount {
            name: "data".into(),
            mount_path: mount_path.into(),
            read_only: false,
        };
        for (path, why) in [
            ("data", "must be absolute"),
            ("", "must be absolute"),
            ("/a/../data", "must not contain"),
            ("/./data", "must not contain"),
        ] {
            let Err(err) = ResolvedVolumeMount::from_opened(&volume, &mount(path)) else {
                panic!("mount path {path:?} should be refused");
            };
            assert!(err.to_string().contains(why), "{path:?}: {err}");
        }
        for path in ["/data", "/data/", "//data"] {
            let resolved = ResolvedVolumeMount::from_opened(&volume, &mount(path)).unwrap();
            assert_eq!(resolved.mount_path, "/data", "{path:?}");
        }
    }

    /// The gate decides which paths, never which permissions.
    #[test]
    fn an_allowed_volume_keeps_the_permissions_it_declared() {
        let root = tempfile::tempdir().unwrap();
        let (policy, _) = policy(&[root.path()]);
        let volume = policy.open(root.path()).unwrap();
        for read_only in [false, true] {
            let mount = VolumeMount {
                name: "data".into(),
                mount_path: "/data".into(),
                read_only,
            };
            let resolved = ResolvedVolumeMount::from_opened(&volume, &mount).unwrap();
            assert_eq!(resolved.dir.perms == FsPerms::ReadWrite, !read_only);
        }
    }
}
