//! Integration tests for `wash wit` commands
//!
//! Real file I/O, no network: dependencies resolve from the in-repo vendored
//! WIT — see [`setup_test_project_with_world`].

// Increase the default recursion limit
#![recursion_limit = "256"]
// A test asserts success by panicking on the error path; clippy's
// allow-panic-in-tests only recognizes `#[test]`, not the `#[tokio::test]`
// wrapper, so silence the restriction lint at the file level.
#![allow(clippy::panic)]

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use wash::cli::{CliCommand, CliContext, wit::WitCommand};
use wasm_pkg_core::lock::LockFile;

/// The `wasi:logging` these tests add and fetch, vendored under wash-runtime.
const VENDORED_WASI_LOGGING: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../wash-runtime/wit/deps/wasi-logging-0.1.0-draft"
);

/// Likewise `wasi:config`. The `store` interface is in the rc, not the draft.
const VENDORED_WASI_CONFIG: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../wash-runtime/wit/deps/wasi-config-0.2.0-rc.1"
);

/// `CliContext::build()` moves the *process* working directory, so tests that
/// build one cannot overlap. Every such test takes this for its whole body.
///
/// Async-aware, because the body it guards is full of `.await`: a
/// `std::sync::MutexGuard` held across one blocks the worker thread rather than
/// the task, which deadlocks as soon as the runtime schedules another of these
/// tests onto it.
static CWD_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// No poisoning to handle: a panicking test leaves the cwd wherever it was, and
/// the next holder overwrites it regardless.
async fn lock_cwd() -> tokio::sync::MutexGuard<'static, ()> {
    CWD_GUARD.lock().await
}

/// A test project with a world.wit, plus a `wkg.toml` pointing both packages at
/// the vendored copies. Paths are absolute because the project is a `TempDir`.
async fn setup_test_project_with_world(content: &str) -> Result<(TempDir, std::path::PathBuf)> {
    let temp = TempDir::new().context("failed to create temp dir")?;
    let wit_dir = temp.path().join("wit");
    tokio::fs::create_dir_all(&wit_dir)
        .await
        .context("failed to create wit dir")?;
    tokio::fs::write(wit_dir.join("world.wit"), content)
        .await
        .context("failed to write world.wit")?;
    // TOML reads `\` in a basic string as an escape, and `CARGO_MANIFEST_DIR` is
    // backslash-separated on Windows; forward slashes work on every platform.
    let logging = VENDORED_WASI_LOGGING.replace('\\', "/");
    let config = VENDORED_WASI_CONFIG.replace('\\', "/");
    tokio::fs::write(
        temp.path().join("wkg.toml"),
        format!(
            "[overrides]\n\
             \"wasi:logging\" = {{ path = \"{logging}\" }}\n\
             \"wasi:config\" = {{ path = \"{config}\" }}\n"
        ),
    )
    .await
    .context("failed to write wkg.toml")?;
    Ok((temp, wit_dir))
}

/// The most common user workflow end-to-end, on a world whose opening brace is
/// on the next line.
#[tokio::test]
async fn test_add_fetch_clean_workflow() -> Result<()> {
    let _cwd = lock_cwd().await;
    let (temp, wit_dir) =
        setup_test_project_with_world("package test:component@0.1.0;\n\nworld example\n{\n}\n")
            .await?;

    let ctx = CliContext::builder()
        .non_interactive(true)
        .project_dir(temp.path().to_path_buf())
        .build()
        .await
        .context("failed to create CLI context")?;

    // 1. Add a dependency (must specify full interface path) - with timeout
    let add_cmd = WitCommand::Add {
        package: "wasi:logging/logging@0.1.0-draft".to_string(),
    };
    let result = timeout(Duration::from_secs(60), add_cmd.handle(&ctx))
        .await
        .context("add command timed out after 60s")?
        .context("add command failed")?;
    assert!(result.is_success(), "add command should succeed");

    // Verify import was added to world.wit
    let content = fs::read_to_string(wit_dir.join("world.wit"))?;
    assert!(
        content.contains("world example\n{\n    import wasi:logging/logging@0.1.0-draft;\n}"),
        "world.wit should contain the import inside the world block: {content}"
    );

    // 2. Fetch dependencies (creates lock file and wit/deps/) - with timeout
    let fetch_cmd = WitCommand::Fetch { clean: false };
    let result = timeout(Duration::from_secs(60), fetch_cmd.handle(&ctx))
        .await
        .context("fetch command timed out after 60s")?
        .context("fetch command failed")?;
    assert!(result.is_success(), "fetch command should succeed");

    // Verify lock file created
    assert!(
        temp.path().join("wkg.lock").exists(),
        "wkg.lock should be created"
    );

    // Verify deps directory created
    assert!(wit_dir.join("deps").exists(), "wit/deps/ should be created");

    // 3. Clean dependencies
    let clean_cmd = WitCommand::Clean {};
    let result = clean_cmd
        .handle(&ctx)
        .await
        .context("clean command failed")?;
    assert!(result.is_success(), "clean command should succeed");

    // Verify deps removed but lock file remains
    assert!(
        !wit_dir.join("deps").exists(),
        "wit/deps/ should be removed"
    );
    assert!(
        temp.path().join("wkg.lock").exists(),
        "wkg.lock should remain after clean"
    );

    Ok(())
}

/// Overridden packages get no `wkg.lock` entry, so a selective update has
/// nothing to drop while a full one still rewrites the file.
#[tokio::test]
async fn test_update_of_overridden_packages() -> Result<()> {
    let _cwd = lock_cwd().await;
    let (temp, _wit_dir) = setup_test_project_with_world(
        r#"package test:component@0.1.0;

world example {
    import wasi:logging/logging@0.1.0-draft;
    import wasi:config/store@0.2.0-rc.1;
}
"#,
    )
    .await?;

    let ctx = CliContext::builder()
        .non_interactive(true)
        .project_dir(temp.path().to_path_buf())
        .build()
        .await
        .context("failed to create CLI context")?;

    // Fetch to create initial lock file (with timeout)
    let fetch_cmd = WitCommand::Fetch { clean: false };
    timeout(Duration::from_secs(60), fetch_cmd.handle(&ctx))
        .await
        .context("fetch timed out after 60s")?
        .context("fetch failed")?;

    let lock_before = fs::read_to_string(temp.path().join("wkg.lock"))?;

    // Selective update invalidates by dropping the package's `wkg.lock` entry.
    // An overridden package has none, so it reports that instead.
    let update_cmd = WitCommand::Update {
        package: Some("wasi:logging".to_string()),
    };
    let result = timeout(Duration::from_secs(60), update_cmd.handle(&ctx))
        .await
        .context("selective update timed out after 60s")?
        .context("selective update failed")?;
    assert!(
        !result.is_success(),
        "selective update of a path-overridden package should report it is not locked"
    );

    // Rejecting it returns before the lock file is rewritten.
    let lock_after = fs::read_to_string(temp.path().join("wkg.lock"))?;
    assert_eq!(
        lock_before, lock_after,
        "a rejected selective update should leave wkg.lock untouched"
    );

    // Full update (with timeout), over a comment that only a rewrite removes
    let lock_path = temp.path().join("wkg.lock");
    fs::write(&lock_path, format!("{lock_before}# stale\n"))?;
    let update_all_cmd = WitCommand::Update { package: None };
    let result = timeout(Duration::from_secs(60), update_all_cmd.handle(&ctx))
        .await
        .context("full update timed out after 60s")?
        .context("full update failed")?;
    assert!(result.is_success(), "full update should succeed");
    assert_eq!(
        fs::read_to_string(&lock_path)?,
        lock_before,
        "a full update should rewrite wkg.lock"
    );

    Ok(())
}

/// Removing a dependency takes its import out of world.wit and leaves the others.
#[tokio::test]
async fn test_remove_workflow() -> Result<()> {
    let _cwd = lock_cwd().await;
    let (temp, wit_dir) = setup_test_project_with_world(
        r#"package test:component@0.1.0;

world example {
    import wasi:logging/logging@0.1.0-draft;
    import wasi:config/store@0.2.0-rc.1;
}
"#,
    )
    .await?;

    let ctx = CliContext::builder()
        .non_interactive(true)
        .project_dir(temp.path().to_path_buf())
        .build()
        .await
        .context("failed to create CLI context")?;

    // Remove one dependency
    let remove_cmd = WitCommand::Remove {
        package: "wasi:logging/logging".to_string(),
    };
    let result = remove_cmd
        .handle(&ctx)
        .await
        .context("remove command failed")?;

    if !result.is_success() {
        let (msg, _) = result.render();
        panic!("remove command should succeed, got error: {msg}");
    }

    // Verify removed from world.wit
    let content = tokio::fs::read_to_string(wit_dir.join("world.wit")).await?;
    assert!(
        !content.contains("import wasi:logging/logging"),
        "wasi:logging should be removed from world.wit"
    );
    assert!(
        content.contains("import wasi:config/store"),
        "wasi:config should remain in world.wit"
    );

    Ok(())
}

/// The names of the `.wasm` files directly under `dir`, sorted.
fn wasm_files(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.ends_with(".wasm") {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// A build writes `<name>-<version>.wasm`, or `<name>.wasm` for an unversioned
/// package, to the project root unless told where.
#[tokio::test]
async fn test_build_output_location() -> Result<()> {
    let _cwd = lock_cwd().await;
    let (temp, _wit_dir) = setup_test_project_with_world(
        r#"package test:component@1.0.0;

world example {
    import wasi:logging/logging@0.1.0-draft;
}
"#,
    )
    .await?;

    let ctx = CliContext::builder()
        .non_interactive(true)
        .project_dir(temp.path().to_path_buf())
        .build()
        .await
        .context("failed to create CLI context")?;

    // Fetch dependencies first (with timeout)
    let fetch_cmd = WitCommand::Fetch { clean: false };
    timeout(Duration::from_secs(60), fetch_cmd.handle(&ctx))
        .await
        .context("fetch timed out after 60s")?
        .context("fetch before build failed")?;

    // Build with default output (project root) - with timeout
    let build_cmd = WitCommand::Build { output_file: None };
    let result = timeout(Duration::from_secs(60), build_cmd.handle(&ctx))
        .await
        .context("build command timed out after 60s")?
        .context("build command failed")?;
    assert!(result.is_success(), "build command should succeed");

    assert_eq!(wasm_files(temp.path())?, ["component-1.0.0.wasm"]);

    // Build with custom output
    let custom_output = temp.path().join("custom").join("output.wasm");
    fs::create_dir_all(custom_output.parent().unwrap())?;

    let build_custom_cmd = WitCommand::Build {
        output_file: Some(custom_output.clone()),
    };
    let result = timeout(Duration::from_secs(60), build_custom_cmd.handle(&ctx))
        .await
        .context("build with custom output timed out after 60s")?
        .context("build with custom output failed")?;
    assert!(
        result.is_success(),
        "build with custom output should succeed"
    );

    // Verify custom location
    assert!(
        custom_output.exists(),
        "wasm file should exist at custom location"
    );
    assert_eq!(
        wasm_files(temp.path())?,
        ["component-1.0.0.wasm"],
        "a custom output should add nothing to the project root"
    );

    // Build an unversioned package
    fs::write(
        temp.path().join("wit").join("world.wit"),
        "package test:component;\n\nworld example {\n}\n",
    )?;
    let build_cmd = WitCommand::Build { output_file: None };
    let result = timeout(Duration::from_secs(60), build_cmd.handle(&ctx))
        .await
        .context("unversioned build timed out after 60s")?
        .context("unversioned build failed")?;
    assert!(result.is_success(), "unversioned build should succeed");
    assert_eq!(
        wasm_files(temp.path())?,
        ["component-1.0.0.wasm", "component.wasm"]
    );

    Ok(())
}

/// A WIT directory without a world is reported as that, not as a missing directory.
#[tokio::test]
async fn test_error_missing_world_wit() -> Result<()> {
    let _cwd = lock_cwd().await;
    let temp = TempDir::new()?;
    let wit_dir = temp.path().join("wit");
    tokio::fs::create_dir_all(&wit_dir).await?;

    // Don't create world.wit

    let ctx = CliContext::builder()
        .non_interactive(true)
        .project_dir(temp.path().to_path_buf())
        .build()
        .await
        .context("failed to create CLI context")?;

    // Try to add - should fail with helpful message
    let add_cmd = WitCommand::Add {
        package: "wasi:logging/logging@0.1.0-draft".to_string(),
    };
    let result = add_cmd
        .handle(&ctx)
        .await
        .context("add command execution failed")?;
    assert!(
        !result.is_success(),
        "add command should fail when world.wit missing"
    );

    let (msg, _) = result.render();
    assert!(
        msg.contains("No WIT file containing a world definition"),
        "error message should say that no world was found: {msg}"
    );

    Ok(())
}

/// A `wash` that reads packages from a registry of files and keeps its
/// directories to itself. It runs as a process because the registry comes from
/// `WKG_CONFIG_FILE`.
struct RegistryWash {
    home: TempDir,
}

impl RegistryWash {
    fn new() -> Result<Self> {
        let home = TempDir::new().context("failed to create temp dir")?;
        // Forward slashes, as in `setup_test_project_with_world`
        let root = home.path().join("registry");
        let root = root.to_string_lossy().replace('\\', "/");
        fs::write(
            home.path().join("wkg-config.toml"),
            format!(
                "[namespace_registries]\n\
                 updatetest = \"registry.test\"\n\
                 [registry.\"registry.test\"]\n\
                 type = \"local\"\n\
                 [registry.\"registry.test\".local]\n\
                 root = \"{root}\"\n"
            ),
        )?;
        Ok(Self { home })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    /// Writes `wit` as the whole WIT directory of `project`.
    fn write_wit(&self, project: &str, wit: &str) -> Result<()> {
        let wit_dir = self.path(project).join("wit");
        fs::create_dir_all(&wit_dir)?;
        fs::write(wit_dir.join("world.wit"), wit)?;
        Ok(())
    }

    /// Runs `wash wit <args>` in `project` and returns what it printed.
    async fn wit(&self, project: &str, args: &[&str]) -> Result<String> {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_wash"));
        command
            .arg("-C")
            .arg(self.path(project))
            .arg("wit")
            .args(args)
            .env("WKG_CONFIG_FILE", self.path("wkg-config.toml"))
            .current_dir(self.home.path())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        for (variable, dir) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_DATA_HOME", "data"),
            ("APPDATA", "config"),
            ("LOCALAPPDATA", "cache"),
        ] {
            command.env(variable, self.path(dir));
        }
        let output = timeout(Duration::from_secs(60), command.output())
            .await
            .with_context(|| format!("wash wit {args:?} timed out after 60s"))??;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        anyhow::ensure!(
            output.status.success(),
            "wash wit {args:?} failed: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(stdout)
    }

    /// Puts `updatetest:<name>` in the registry as `version`. The WIT itself
    /// names no version: an import that does is pinned to it, and only one that
    /// does not can move.
    async fn publish(&self, name: &str, version: &str) -> Result<()> {
        self.write_wit(
            name,
            &format!(
                "package updatetest:{name};\n\n\
                 interface values {{\n    get: func() -> u32;\n}}\n"
            ),
        )?;
        let dir = self.path("registry").join("updatetest").join(name);
        fs::create_dir_all(&dir)?;
        let file = dir.join(format!("{version}.wasm"));
        self.wit(name, &["build", "--output-file", &file.to_string_lossy()])
            .await?;
        Ok(())
    }

    /// The versions `project` has locked, as `<package> <version>`.
    async fn locked(&self, project: &str) -> Result<Vec<String>> {
        let lock = LockFile::load_from_path(self.path(project).join("wkg.lock"), true).await?;
        Ok(lock
            .packages
            .iter()
            .flat_map(|package| {
                package
                    .versions
                    .iter()
                    .map(move |locked| format!("{} {}", package.name, locked.version))
            })
            .collect())
    }
}

/// `wash wit update <package>` moves that package and leaves the rest of the
/// lock file alone; `wash wit update` moves everything.
#[tokio::test]
async fn test_selective_update_moves_only_the_named_package() -> Result<()> {
    let wash = RegistryWash::new()?;
    wash.publish("one", "1.0.0").await?;
    wash.publish("two", "1.0.0").await?;
    wash.write_wit(
        "app",
        "package test:component@0.1.0;\n\nworld example {\n    \
         import updatetest:one/values;\n    import updatetest:two/values;\n}\n",
    )?;
    wash.wit("app", &["fetch"]).await?;
    assert_eq!(
        wash.locked("app").await?,
        ["updatetest:one 1.0.0", "updatetest:two 1.0.0"]
    );

    wash.publish("one", "1.1.0").await?;
    wash.publish("two", "1.1.0").await?;
    let output = wash.wit("app", &["update", "updatetest:one"]).await?;
    assert_eq!(
        wash.locked("app").await?,
        ["updatetest:one 1.1.0", "updatetest:two 1.0.0"]
    );
    assert!(
        output.contains("Updating updatetest:one 1.0.0 -> 1.1.0"),
        "{output}"
    );
    assert!(!output.contains("updatetest:two"), "{output}");

    wash.wit("app", &["update"]).await?;
    assert_eq!(
        wash.locked("app").await?,
        ["updatetest:one 1.1.0", "updatetest:two 1.1.0"]
    );
    Ok(())
}
