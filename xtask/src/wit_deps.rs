//! Check and sync vendored WIT dependencies under `crates/wash-runtime/wit/`
//! against the canonical packages in `wit/`.
//!
//! `crates/wash-runtime` ships its `wit/**/deps/` trees as committed regular
//! files so `cargo package` and downstream git/crates.io consumers build
//! without symlinks or registry access. For every canonical package under
//! `wit/<pkg>/wit/` vendored under a `deps/` directory in
//! `crates/wash-runtime/wit/`, `check` verifies that no symlinks exist, that
//! version bumps do not leave behind only stale copies, and that the vendored
//! files match `wit/<pkg>/wit/` byte-for-byte. `sync` refreshes those vendored
//! copies. After a version bump it adds the new version beside the other ones,
//! which it never changes, in each `deps/` directory that vendors the package.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use wasm_pkg_common::package::Version;
use wit_parser::UnresolvedPackageGroup;

struct CanonicalPackage {
    wit_dir: PathBuf,
    prefix: String,
    deps_dir_name: String,
}

impl CanonicalPackage {
    /// Whether `dir_name` holds a different version of this package, or an
    /// unversioned copy. The rest of the name must be a whole version:
    /// neither `acme-foo-bar-0.1.0` nor `acme-foo-3d-0.1.0` is `acme:foo`.
    fn is_other_version(&self, dir_name: &str) -> bool {
        dir_name != self.deps_dir_name
            && (self.prefix.strip_suffix('-') == Some(dir_name)
                || dir_name
                    .strip_prefix(&self.prefix)
                    .is_some_and(|version| Version::parse(version).is_ok()))
    }
}

pub(crate) fn check(workspace: &Path) -> Result<()> {
    let wit_root = workspace.join("wit");
    let runtime_wit = workspace.join("crates/wash-runtime/wit");

    reject_symlinks(&wit_root, true)?;
    reject_symlinks(&runtime_wit, false)?;

    let packages = discover_canonical_packages(&wit_root)?;
    let deps_roots = discover_deps_roots(&runtime_wit)?;
    let mut checked = 0usize;
    let mut mismatches = Vec::new();

    for deps_root in &deps_roots {
        let existing_dirs = list_child_names(deps_root)?;

        for package in &packages {
            let has_exact = existing_dirs
                .iter()
                .any(|name| name == &package.deps_dir_name);
            let has_other_version = existing_dirs
                .iter()
                .any(|name| package.is_other_version(name));

            if !has_exact {
                if has_other_version {
                    let rel = display_rel(workspace, &deps_root.join(&package.deps_dir_name));
                    mismatches.push(format!(
                        "{rel}: missing current canonical version (only other version(s) present)"
                    ));
                }
                continue;
            }
            checked += 1;

            let deps_dir = deps_root.join(&package.deps_dir_name);
            let canonical_files = read_top_level_wit_files(&package.wit_dir)?;
            let vendored_files = read_all_regular_files(&deps_dir)?;

            if canonical_files != vendored_files {
                mismatches.push(format_mismatch(
                    &display_rel(workspace, &deps_dir),
                    &canonical_files,
                    &vendored_files,
                ));
            }
        }
    }

    ensure!(
        checked > 0,
        "no matching canonical WIT packages found between {} and {}",
        wit_root.display(),
        runtime_wit.display()
    );

    if !mismatches.is_empty() {
        for mismatch in &mismatches {
            eprintln!("{mismatch}");
        }
        bail!(
            "{} vendored WIT package(s) drifted from wit/; run `cargo xtask sync-wit-deps`",
            mismatches.len()
        );
    }

    println!("Vendored WIT deps check: {checked} packages in sync, 0 symlinks");
    Ok(())
}

pub(crate) fn sync(workspace: &Path) -> Result<()> {
    let wit_root = workspace.join("wit");
    let runtime_wit = workspace.join("crates/wash-runtime/wit");

    reject_symlinks(&wit_root, true)?;

    let packages = discover_canonical_packages(&wit_root)?;
    let deps_roots = discover_deps_roots(&runtime_wit)?;
    let mut synced = 0usize;

    for deps_root in &deps_roots {
        let existing_dirs = list_child_names(deps_root)?;

        for package in &packages {
            let deps_dir = deps_root.join(&package.deps_dir_name);
            let existing = match fs::symlink_metadata(&deps_dir) {
                Ok(meta) => Some(meta),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    let others: Vec<&str> = existing_dirs
                        .iter()
                        .map(String::as_str)
                        .filter(|name| package.is_other_version(name))
                        .collect();
                    // This root does not vendor the package at all.
                    if others.is_empty() {
                        continue;
                    }
                    println!(
                        "Adding {}; kept {} (remove any that nothing uses)",
                        display_rel(workspace, &deps_dir),
                        others.join(", ")
                    );
                    None
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("read metadata for {}", deps_dir.display()));
                }
            };

            let canonical_files = read_top_level_wit_files(&package.wit_dir)?;

            // Remove existing entry before recreating so symlinked dirs and
            // stale files (such as a flattened `package.wit`) are replaced.
            if let Some(meta) = existing {
                remove_path(&deps_dir, &meta)?;
            }
            fs::create_dir_all(&deps_dir)
                .with_context(|| format!("create {}", deps_dir.display()))?;

            for (file_name, bytes) in &canonical_files {
                let dest = deps_dir.join(file_name);
                fs::write(&dest, bytes).with_context(|| format!("write {}", dest.display()))?;
            }
            synced += 1;
        }
    }

    ensure!(
        synced > 0,
        "no matching canonical WIT packages found between {} and {}",
        wit_root.display(),
        runtime_wit.display()
    );

    println!(
        "Synced {synced} vendored WIT package(s) under {}",
        runtime_wit.display()
    );
    Ok(())
}

fn discover_canonical_packages(wit_root: &Path) -> Result<Vec<CanonicalPackage>> {
    let mut entries: Vec<PathBuf> = fs::read_dir(wit_root)
        .with_context(|| format!("read {}", wit_root.display()))?
        .map(|entry| entry.map(|item| item.path()))
        .collect::<Result<_, std::io::Error>>()
        .with_context(|| format!("read entry in {}", wit_root.display()))?;
    entries.sort();

    let mut packages = Vec::new();
    for entry in entries {
        let wit_dir = entry.join("wit");
        if !wit_dir.is_dir() {
            continue;
        }

        let parsed = UnresolvedPackageGroup::parse_dir(&wit_dir)
            .with_context(|| format!("parse canonical WIT package {}", wit_dir.display()))?;
        let pkg_name = &parsed.main.name;
        let prefix = format!("{}-{}-", pkg_name.namespace, pkg_name.name);
        let deps_dir_name = match &pkg_name.version {
            Some(version) => format!("{prefix}{version}"),
            None => format!("{}-{}", pkg_name.namespace, pkg_name.name),
        };

        packages.push(CanonicalPackage {
            wit_dir,
            prefix,
            deps_dir_name,
        });
    }

    Ok(packages)
}

/// Find every `deps/` directory under `crates/wash-runtime/wit/` (e.g.
/// `wit/deps` and `wit/broker/deps`) without descending inside a `deps/` tree.
fn discover_deps_roots(runtime_wit: &Path) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    collect_deps_roots(runtime_wit, &mut roots)?;
    roots.sort();
    Ok(roots)
}

fn collect_deps_roots(dir: &Path, roots: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry
            .with_context(|| format!("read entry in {}", dir.display()))?
            .path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("read metadata for {}", path.display()))?;
        if !meta.is_dir() {
            continue;
        }
        if path.file_name().is_some_and(|name| name == "deps") {
            roots.push(path);
        } else {
            collect_deps_roots(&path, roots)?;
        }
    }
    Ok(())
}

fn list_child_names(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry
            .with_context(|| format!("read entry in {}", dir.display()))?
            .path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            bail!("non-UTF-8 entry in {}", dir.display());
        };
        names.push(name.to_string());
    }
    names.sort();
    Ok(names)
}

fn remove_path(path: &Path, meta: &fs::Metadata) -> Result<()> {
    if meta.file_type().is_symlink() || meta.is_file() {
        fs::remove_file(path)
            .or_else(|_| fs::remove_dir(path))
            .with_context(|| format!("remove {}", path.display()))?;
    } else {
        fs::remove_dir_all(path).with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(())
}

/// Walk `root` recursively and fail if any entry is a symbolic link.
/// When `skip_gitignored_deps` is true, skip `deps/` directories (such as local
/// `wit/*/wit/deps/` created by `wash wit fetch`).
fn reject_symlinks(root: &Path, skip_gitignored_deps: bool) -> Result<()> {
    let mut symlinks = Vec::new();
    collect_symlinks(root, skip_gitignored_deps, &mut symlinks)?;
    if !symlinks.is_empty() {
        symlinks.sort();
        for path in &symlinks {
            eprintln!("symlink not allowed: {}", path.display());
        }
        bail!(
            "found {} symlink(s) under {}; store regular files instead",
            symlinks.len(),
            root.display()
        );
    }
    Ok(())
}

fn collect_symlinks(
    dir: &Path,
    skip_gitignored_deps: bool,
    found: &mut Vec<PathBuf>,
) -> Result<()> {
    let meta = fs::symlink_metadata(dir)
        .with_context(|| format!("read metadata for {}", dir.display()))?;
    if meta.file_type().is_symlink() {
        found.push(dir.to_path_buf());
        return Ok(());
    }
    if !meta.is_dir() {
        return Ok(());
    }

    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry
            .with_context(|| format!("read entry in {}", dir.display()))?
            .path();
        if skip_gitignored_deps && path.file_name().is_some_and(|name| name == "deps") {
            continue;
        }
        collect_symlinks(&path, skip_gitignored_deps, found)?;
    }
    Ok(())
}

/// Read top-level `.wit` files directly in `wit_dir`, ignoring any local
/// `deps/` directory created by `wash wit fetch`.
fn read_top_level_wit_files(wit_dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(wit_dir).with_context(|| format!("read {}", wit_dir.display()))? {
        let path = entry
            .with_context(|| format!("read entry in {}", wit_dir.display()))?
            .path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("read metadata for {}", path.display()))?;
        if !meta.is_file() || path.extension().is_none_or(|ext| ext != "wit") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            bail!("non-UTF-8 filename in {}", wit_dir.display());
        };
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        files.insert(name.to_string(), bytes);
    }
    ensure!(
        !files.is_empty(),
        "no top-level .wit files found in {}",
        wit_dir.display()
    );
    Ok(files)
}

/// Read every entry in a vendored `wit/**/deps/<pkg>` directory, rejecting
/// unexpected subdirectories so stale layouts cannot hide.
fn read_all_regular_files(deps_dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(deps_dir).with_context(|| format!("read {}", deps_dir.display()))? {
        let path = entry
            .with_context(|| format!("read entry in {}", deps_dir.display()))?
            .path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("read metadata for {}", path.display()))?;
        ensure!(
            meta.is_file(),
            "unexpected non-file entry in vendored WIT dir: {}",
            path.display()
        );
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            bail!("non-UTF-8 filename in {}", deps_dir.display());
        };
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        files.insert(name.to_string(), bytes);
    }
    Ok(files)
}

fn display_rel(workspace: &Path, path: &Path) -> String {
    path.strip_prefix(workspace)
        .unwrap_or(path)
        .display()
        .to_string()
}

fn format_mismatch(
    deps_dir_label: &str,
    canonical: &BTreeMap<String, Vec<u8>>,
    vendored: &BTreeMap<String, Vec<u8>>,
) -> String {
    let mut details = Vec::new();
    for (name, canonical_bytes) in canonical {
        match vendored.get(name) {
            None => details.push(format!("missing {name}")),
            Some(vendored_bytes) if vendored_bytes != canonical_bytes => {
                details.push(format!("differs {name}"));
            }
            Some(_) => {}
        }
    }
    for name in vendored.keys() {
        if !canonical.contains_key(name) {
            details.push(format!("extra {name}"));
        }
    }
    format!("{deps_dir_label}: {}", details.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_wit(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().expect("file has parent")).expect("create parent dirs");
        fs::write(path, content).expect("write wit file");
    }

    fn setup_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("create tempdir");
        let root = dir.path();

        let sample = "package wasmcloud:sample@0.1.0;\n\ninterface ping {\n    run: func();\n}\n";
        write_wit(&root.join("wit/sample/wit/world.wit"), sample);
        write_wit(
            &root.join("crates/wash-runtime/wit/deps/wasmcloud-sample-0.1.0/world.wit"),
            sample,
        );

        // Frozen older version alongside the current canonical version stays untouched.
        write_wit(
            &root.join("crates/wash-runtime/wit/deps/wasmcloud-sample-0.0.9/package.wit"),
            "package wasmcloud:sample@0.0.9;\n",
        );

        // Nested deps/ root (like crates/wash-runtime/wit/broker/deps/).
        let nested = "package wasmcloud:nested@0.2.0;\n\ninterface hook {\n    call: func();\n}\n";
        write_wit(&root.join("wit/nested/wit/world.wit"), nested);
        write_wit(
            &root.join("crates/wash-runtime/wit/broker/deps/wasmcloud-nested-0.2.0/world.wit"),
            nested,
        );

        dir
    }

    #[test]
    fn matching_deps_pass_and_ignore_local_wit_deps_subdir() {
        let dir = setup_workspace();
        write_wit(
            &dir.path().join("wit/sample/wit/deps/other/package.wit"),
            "package acme:other@0.1.0;\n",
        );

        check(dir.path()).expect("matching deps should pass");
    }

    #[test]
    fn drifted_content_fails_check_and_sync_repairs_it() {
        let dir = setup_workspace();
        let vendored = dir
            .path()
            .join("crates/wash-runtime/wit/broker/deps/wasmcloud-nested-0.2.0/world.wit");
        fs::write(&vendored, "package wasmcloud:nested@0.2.0;\n").expect("mutate vendored file");

        let err = check(dir.path()).expect_err("drifted content must fail");
        assert!(
            err.to_string().contains("sync-wit-deps"),
            "unexpected error: {err}"
        );

        sync(dir.path()).expect("sync should repair drift");
        check(dir.path()).expect("check should pass after sync");
    }

    #[test]
    fn extra_vendored_file_fails_check_and_sync_cleans_it() {
        let dir = setup_workspace();
        let extra = dir
            .path()
            .join("crates/wash-runtime/wit/deps/wasmcloud-sample-0.1.0/package.wit");
        fs::write(&extra, "stale").expect("write stale file");

        assert!(check(dir.path()).is_err(), "extra file must fail check");

        sync(dir.path()).expect("sync should remove stale file");
        assert!(!extra.exists(), "stale file should be removed");
        check(dir.path()).expect("check should pass after sync");

        // Older frozen version must remain untouched.
        assert!(
            dir.path()
                .join("crates/wash-runtime/wit/deps/wasmcloud-sample-0.0.9/package.wit")
                .exists()
        );
    }

    #[test]
    fn version_bump_fails_check_and_sync_adds_the_new_version() {
        let dir = setup_workspace();
        let bumped = "package wasmcloud:sample@0.2.0;\n\ninterface ping {\n    run: func();\n}\n";
        write_wit(&dir.path().join("wit/sample/wit/world.wit"), bumped);
        let runtime_wit = dir.path().join("crates/wash-runtime/wit");
        let older = ["wasmcloud-sample-0.0.9", "wasmcloud-sample-0.1.0"];
        let read_older = || {
            older.map(|name| {
                read_all_regular_files(&runtime_wit.join("deps").join(name))
                    .expect("read older version")
            })
        };
        let before = read_older();

        let err = check(dir.path()).expect_err("unbumped vendored version must fail");
        assert!(
            err.to_string().contains("sync-wit-deps"),
            "unexpected error: {err}"
        );

        sync(dir.path()).expect("sync should add the new version");
        check(dir.path()).expect("check should pass after sync");
        assert_eq!(read_older(), before, "older versions must stay untouched");
        assert_eq!(
            list_child_names(&runtime_wit.join("broker/deps")).expect("list broker deps"),
            ["wasmcloud-nested-0.2.0"],
            "a root that does not vendor the package must not gain it"
        );
    }

    #[test]
    fn package_sharing_a_name_prefix_is_not_another_version() {
        let dir = setup_workspace();
        let deps = dir.path().join("crates/wash-runtime/wit/broker/deps");
        // WIT allows a digit to start any part of a name but the first.
        for name in ["sample-3d", "sample-extra"] {
            write_wit(
                &deps.join(format!("wasmcloud-{name}-0.1.0/package.wit")),
                &format!("package wasmcloud:{name}@0.1.0;\n"),
            );
        }

        check(dir.path()).expect("a different package should not need wasmcloud:sample");
        sync(dir.path()).expect("sync");
        assert_eq!(
            list_child_names(&deps).expect("list broker deps"),
            [
                "wasmcloud-nested-0.2.0",
                "wasmcloud-sample-3d-0.1.0",
                "wasmcloud-sample-extra-0.1.0"
            ]
        );
    }

    #[test]
    fn unversioned_copy_of_a_versioned_package_fails_check_until_synced() {
        let dir = setup_workspace();
        let deps = dir.path().join("crates/wash-runtime/wit/broker/deps");
        write_wit(
            &deps.join("wasmcloud-sample/package.wit"),
            "package wasmcloud:sample;\n",
        );

        check(dir.path()).expect_err("an unversioned copy alone must fail");
        sync(dir.path()).expect("sync should add the versioned copy");
        check(dir.path()).expect("check should pass after sync");
        assert!(deps.join("wasmcloud-sample-0.1.0/world.wit").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_under_runtime_wit_fails_check_and_sync_replaces_symlinked_dir() {
        let dir = setup_workspace();
        let deps_dir = dir
            .path()
            .join("crates/wash-runtime/wit/deps/wasmcloud-sample-0.1.0");
        fs::remove_dir_all(&deps_dir).expect("remove regular dir");
        std::os::unix::fs::symlink(dir.path().join("wit/sample/wit"), &deps_dir)
            .expect("create symlinked deps dir");

        let err = check(dir.path()).expect_err("symlinked dir must fail check");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected error: {err}"
        );

        sync(dir.path()).expect("sync should replace symlinked dir with regular files");
        check(dir.path()).expect("check should pass after sync");
    }
}
