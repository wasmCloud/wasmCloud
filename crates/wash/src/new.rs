//! Functions for creating new projects from git repositories

use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;

use anyhow::{Context as _, bail};
use tokio::process::Command;
use tracing::{debug, error, info, instrument};

/// Extract a specific subfolder from the cloned template
///
/// The subfolder must name a directory inside `source_dir`: a path that is
/// absolute, climbs out with `..`, or resolves outside the clone through a
/// symlink the repository carries is refused, so a template cannot point the
/// copy at the user's own files.
#[instrument(level = "debug", skip_all)]
pub(crate) async fn extract_subfolder(
    source_dir: &Path,
    output_dir: &Path,
    subfolder: &str,
) -> anyhow::Result<()> {
    let relative = Path::new(subfolder);
    if !relative
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        bail!("subfolder '{subfolder}' must be a relative path inside the repository");
    }
    let subfolder_path = source_dir.join(relative);

    if tokio::fs::metadata(&subfolder_path).await.is_err() {
        bail!("Subfolder '{subfolder}' does not exist in cloned repository");
    }

    let root = tokio::fs::canonicalize(source_dir)
        .await
        .context("failed to resolve cloned repository path")?;
    let resolved = tokio::fs::canonicalize(&subfolder_path)
        .await
        .context("failed to resolve subfolder path")?;
    if !resolved.starts_with(&root) {
        bail!("subfolder '{subfolder}' resolves outside the cloned repository");
    }

    let metadata = tokio::fs::metadata(&resolved)
        .await
        .context("failed to read subfolder metadata")?;

    if !metadata.is_dir() {
        bail!("subfolder '{subfolder}' is not a directory");
    }

    info!(subfolder = %subfolder, "extracting subfolder");

    // Links under the subfolder may point anywhere inside the clone, such as
    // a WIT package shared between templates, so the clone root bounds them.
    copy_tree_within(&root, &resolved, output_dir).await?;

    info!(subfolder, "successfully extracted subfolder",);
    Ok(())
}

/// Clone a repository from a git URL
///
/// NOTE: This requires the `git` command to be available in the system PATH.
#[instrument(level = "debug", skip_all)]
pub(crate) async fn clone_template(
    url: &str,
    output_dir: &Path,
    git_ref: Option<&str>,
) -> anyhow::Result<()> {
    debug!(url, output_dir = %output_dir.display(), git_ref, "cloning repository");

    info!(url, "cloning git repository");
    let output_dir_str = output_dir.to_string_lossy();
    let mut clone_args = vec!["clone"];
    // When no ref is requested, a shallow clone is enough and much faster.
    // When a ref is requested it may be a commit SHA that isn't at the tip
    // of the default branch, so the full history is fetched and resolved by
    // the checkout below.
    if git_ref.is_none() {
        clone_args.extend(["--depth", "1"]);
    }
    clone_args.extend([url, &output_dir_str]);
    run_git(clone_args, None, "git clone failed").await?;

    if let Some(git_ref) = git_ref {
        info!("Using git reference: {}", git_ref);
        run_git(
            ["checkout", git_ref],
            Some(output_dir),
            "git checkout failed",
        )
        .await?;
    }

    info!(output_dir = %output_dir.display(), "Successfully cloned repository");

    // Remove .git directory to avoid confusion
    let git_dir = output_dir.join(".git");
    if git_dir.exists() {
        debug!("Removing .git directory from cloned repository");
        tokio::fs::remove_dir_all(&git_dir)
            .await
            .context("failed to remove .git directory")?;
    }

    Ok(())
}

async fn run_git<I, S>(
    args: I,
    current_dir: Option<&Path>,
    failure_message: &str,
) -> anyhow::Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut cmd = Command::new("git");
    cmd.args(args);
    // Prevent git from prompting for credentials, which would hang in non-interactive environments.
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(current_dir) = current_dir {
        cmd.current_dir(current_dir);
    }

    let output = cmd
        .output()
        .await
        .with_context(|| format!("failed to execute git command: {failure_message}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        error!(stderr = %stderr, failure_message);
        bail!("{failure_message}: {stderr}");
    }
}

/// Recursively copy the directory `src` into `dst`.
///
/// `src` is a template fetched from somewhere else, so its symlinks are not
/// trusted. A link that resolves to a file or directory inside `src` is copied
/// as the content it points to; a link that resolves outside `src`, or that
/// does not resolve at all, is an error, since following it would copy
/// whatever file on this machine it names (an SSH key, a credentials file)
/// into the new project. `src` itself must not be a symlink.
pub(crate) async fn copy_dir_recursive(src: &Path, dst: &Path) -> anyhow::Result<()> {
    let src_metadata = tokio::fs::symlink_metadata(src)
        .await
        .with_context(|| format!("failed to read source path: {}", src.display()))?;
    if src_metadata.file_type().is_symlink() {
        bail!("source directory {} is a symlink", src.display());
    }
    let root = tokio::fs::canonicalize(src)
        .await
        .with_context(|| format!("failed to resolve source path: {}", src.display()))?;
    copy_tree_within(&root, &root, dst).await
}

/// The most files and directories one template copy may create. Directory
/// links can name the same content many times over, so a template that fans
/// links out level after level would otherwise fill the disk.
const MAX_TEMPLATE_ENTRIES: usize = 100_000;

/// State shared across one recursive template copy.
struct CopyState {
    /// The canonical directories being copied above the current one, so a
    /// link back to one of them is refused instead of recursing forever.
    ancestors: Vec<PathBuf>,
    /// The most entries this copy may create.
    max_entries: usize,
    /// Entries still allowed before the copy is refused.
    remaining: usize,
}

/// Copy the canonical directory `src` into `dst`, following only symlinks
/// that resolve inside the canonical directory `root`.
async fn copy_tree_within(root: &Path, src: &Path, dst: &Path) -> anyhow::Result<()> {
    copy_tree_limited(root, src, dst, MAX_TEMPLATE_ENTRIES).await
}

/// [`copy_tree_within`] with an explicit entry limit.
async fn copy_tree_limited(
    root: &Path,
    src: &Path,
    dst: &Path,
    max_entries: usize,
) -> anyhow::Result<()> {
    let mut state = CopyState {
        ancestors: Vec::new(),
        max_entries,
        remaining: max_entries,
    };
    copy_dir_within(root, src, dst, &mut state).await
}

/// Copy one directory level. The boxing allows async recursion.
fn copy_dir_within<'a>(
    root: &'a Path,
    src: &'a Path,
    dst: &'a Path,
    state: &'a mut CopyState,
) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
    Box::pin(async move {
        let src_metadata = tokio::fs::metadata(src)
            .await
            .with_context(|| format!("failed to read source path: {}", src.display()))?;

        if !src_metadata.is_dir() {
            bail!("Source is not a directory: {src}", src = src.display());
        }

        tokio::fs::create_dir_all(dst)
            .await
            .with_context(|| format!("failed to create directory: {}", dst.display()))?;

        state.ancestors.push(src.to_path_buf());

        let mut entries = tokio::fs::read_dir(src)
            .await
            .with_context(|| format!("failed to read directory: {}", src.display()))?;

        while let Some(entry) = entries
            .next_entry()
            .await
            .context("failed to read directory entry")?
        {
            let path = entry.path();
            let name = entry.file_name();
            let dst_path = dst.join(&name);

            // Skip .git directories
            if name == ".git" {
                debug!("Skipping .git directory");
                continue;
            }

            let file_type = entry
                .file_type()
                .await
                .context("failed to read entry file type")?;

            let (path, is_dir) = if file_type.is_symlink() {
                let Ok(target) = tokio::fs::canonicalize(&path).await else {
                    bail!(
                        "template contains a symlink at {} that does not resolve",
                        path.display()
                    );
                };
                if !target.starts_with(root) {
                    bail!(
                        "template contains a symlink at {} that points outside the template",
                        path.display()
                    );
                }
                let is_dir = tokio::fs::metadata(&target)
                    .await
                    .with_context(|| {
                        format!("failed to read symlink target: {}", target.display())
                    })?
                    .is_dir();
                if is_dir && state.ancestors.contains(&target) {
                    bail!(
                        "template contains a symlink at {} that loops back to {}",
                        path.display(),
                        target.display()
                    );
                }
                (target, is_dir)
            } else {
                (path, file_type.is_dir())
            };

            let Some(remaining) = state.remaining.checked_sub(1) else {
                bail!(
                    "template has more than {} files and directories",
                    state.max_entries
                );
            };
            state.remaining = remaining;

            if is_dir {
                copy_dir_within(root, &path, &dst_path, state).await?;
            } else {
                tokio::fs::copy(&path, &dst_path).await.with_context(|| {
                    format!(
                        "failed to copy file {} to {}",
                        path.display(),
                        dst_path.display()
                    )
                })?;
            }
        }

        state.ancestors.pop();
        Ok(())
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{clone_template, extract_subfolder};
    #[cfg(unix)]
    use super::{copy_dir_recursive, copy_tree_limited};
    use tokio::process::Command;

    async fn run_git_in_repo(repo: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .await
            .expect("git command should run");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn current_commit(repo: &Path) -> String {
        String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(repo)
                .output()
                .await
                .expect("rev-parse should run")
                .stdout,
        )
        .expect("commit should be utf-8")
        .trim()
        .to_string()
    }

    async fn init_test_repo() -> (tempfile::TempDir, PathBuf, String, String) {
        let tempdir = tempfile::tempdir().expect("tempdir should be created");
        let repo = tempdir.path().join("template");
        tokio::fs::create_dir(&repo)
            .await
            .expect("repo directory should be created");

        run_git_in_repo(&repo, &["init", "-b", "main"]).await;
        run_git_in_repo(&repo, &["config", "user.name", "test"]).await;
        run_git_in_repo(&repo, &["config", "user.email", "test@example.com"]).await;

        // Prevent git from rewriting line endings on Windows where
        // `core.autocrlf=true` is the default, so cloned file contents
        // match the bytes we committed.
        tokio::fs::write(repo.join(".gitattributes"), "* -text\n")
            .await
            .expect(".gitattributes should be written");
        run_git_in_repo(&repo, &["add", ".gitattributes"]).await;
        run_git_in_repo(&repo, &["commit", "-m", "gitattributes"]).await;

        let readme = repo.join("README.md");
        tokio::fs::write(&readme, "first\n")
            .await
            .expect("first revision should be written");
        run_git_in_repo(&repo, &["add", "README.md"]).await;
        run_git_in_repo(&repo, &["commit", "-m", "first"]).await;

        let first_commit = current_commit(&repo).await;
        run_git_in_repo(&repo, &["tag", "v1.0.0"]).await;

        tokio::fs::write(&readme, "second\n")
            .await
            .expect("second revision should be written");
        run_git_in_repo(&repo, &["commit", "-am", "second"]).await;

        let second_commit = current_commit(&repo).await;
        run_git_in_repo(&repo, &["branch", "feature/test-ref"]).await;

        (tempdir, repo, first_commit, second_commit)
    }

    #[tokio::test]
    async fn clone_template_supports_commit_refs() {
        let (_tempdir, repo, first_commit, second_commit) = init_test_repo().await;
        let clone_dir = repo
            .parent()
            .expect("repo should have parent")
            .join("clone-by-commit");

        clone_template(&repo.to_string_lossy(), &clone_dir, Some(&first_commit))
            .await
            .expect("cloning by commit SHA should succeed");

        let readme = tokio::fs::read_to_string(clone_dir.join("README.md"))
            .await
            .expect("cloned README should exist");
        assert_eq!(readme, "first\n");
        assert_ne!(first_commit, second_commit);
        assert!(!clone_dir.join(".git").exists());
    }

    #[tokio::test]
    async fn clone_template_supports_branch_refs() {
        let (_tempdir, repo, _first_commit, _second_commit) = init_test_repo().await;
        let clone_dir = repo
            .parent()
            .expect("repo should have parent")
            .join("clone-by-branch");

        clone_template(
            &repo.to_string_lossy(),
            &clone_dir,
            Some("feature/test-ref"),
        )
        .await
        .expect("cloning by branch should succeed");

        let readme = tokio::fs::read_to_string(clone_dir.join("README.md"))
            .await
            .expect("cloned README should exist");
        assert_eq!(readme, "second\n");
        assert!(!clone_dir.join(".git").exists());
    }

    #[tokio::test]
    async fn clone_template_supports_tag_refs() {
        let (_tempdir, repo, first_commit, _second_commit) = init_test_repo().await;
        let clone_dir = repo
            .parent()
            .expect("repo should have parent")
            .join("clone-by-tag");

        clone_template(&repo.to_string_lossy(), &clone_dir, Some("v1.0.0"))
            .await
            .expect("cloning by tag should succeed");

        let readme = tokio::fs::read_to_string(clone_dir.join("README.md"))
            .await
            .expect("cloned README should exist");
        assert_eq!(readme, "first\n");
        assert_eq!(first_commit.len(), 40);
        assert!(!clone_dir.join(".git").exists());
    }

    #[tokio::test]
    async fn clone_template_without_ref_clones_default_branch_tip() {
        let (_tempdir, repo, _first_commit, _second_commit) = init_test_repo().await;
        let clone_dir = repo
            .parent()
            .expect("repo should have parent")
            .join("clone-no-ref");

        clone_template(&repo.to_string_lossy(), &clone_dir, None)
            .await
            .expect("cloning without a ref should succeed");

        let readme = tokio::fs::read_to_string(clone_dir.join("README.md"))
            .await
            .expect("cloned README should exist");
        assert_eq!(readme, "second\n");
        assert!(!clone_dir.join(".git").exists());
    }

    #[tokio::test]
    async fn extract_subfolder_copies_a_nested_directory() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("repo");
        std::fs::create_dir_all(source.join("templates/hello/src")).unwrap();
        std::fs::write(source.join("templates/hello/src/lib.rs"), "fn main() {}").unwrap();
        let output = tempdir.path().join("out");

        extract_subfolder(&source, &output, "templates/hello")
            .await
            .expect("a subfolder inside the repository is extracted");

        assert_eq!(
            std::fs::read_to_string(output.join("src/lib.rs")).unwrap(),
            "fn main() {}"
        );
    }

    #[tokio::test]
    async fn extract_subfolder_refuses_paths_outside_the_repository() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("repo");
        std::fs::create_dir_all(source.join("templates")).unwrap();
        std::fs::create_dir_all(tempdir.path().join("outside")).unwrap();
        let absolute = tempdir.path().join("outside");

        for subfolder in [
            "../outside",
            "templates/../../outside",
            absolute.to_str().unwrap(),
        ] {
            let output = tempdir.path().join("out");
            let err = extract_subfolder(&source, &output, subfolder)
                .await
                .expect_err(subfolder);
            assert!(
                err.to_string()
                    .contains("relative path inside the repository"),
                "{subfolder}: {err}"
            );
            assert!(!output.exists(), "{subfolder}: nothing is copied");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extract_subfolder_refuses_a_symlink_that_leaves_the_repository() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("repo");
        let outside = tempdir.path().join("victim");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "s3cret").unwrap();
        std::os::unix::fs::symlink(&outside, source.join("templates")).unwrap();
        let output = tempdir.path().join("out");

        let err = extract_subfolder(&source, &output, "templates")
            .await
            .expect_err("a symlinked subfolder pointing outside is refused");

        assert!(
            err.to_string().contains("outside the cloned repository"),
            "{err}"
        );
        assert!(!output.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_dir_recursive_refuses_symlinks() {
        let tempdir = tempfile::tempdir().unwrap();
        let victim = tempdir.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("id_rsa"), "PRIVATE KEY").unwrap();

        for (name, target) in [("key", victim.join("id_rsa")), ("home", victim.clone())] {
            let source = tempdir.path().join(format!("template-{name}"));
            std::fs::create_dir_all(source.join("nested")).unwrap();
            std::fs::write(source.join("README.md"), "hi").unwrap();
            std::os::unix::fs::symlink(&target, source.join("nested").join(name)).unwrap();
            let output = tempdir.path().join(format!("out-{name}"));

            let err = copy_dir_recursive(&source, &output)
                .await
                .expect_err("a template carrying a symlink is refused");

            assert!(err.to_string().contains("symlink"), "{name}: {err}");
            assert!(
                !output.join("nested").join(name).exists(),
                "{name}: the link target is not copied"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_dir_recursive_copies_symlinks_that_stay_inside() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("template");
        std::fs::create_dir_all(source.join("shared/wit")).unwrap();
        std::fs::create_dir_all(source.join("app")).unwrap();
        std::fs::write(source.join("LICENSE"), "MIT").unwrap();
        std::fs::write(source.join("shared/wit/world.wit"), "package a:b;").unwrap();
        std::os::unix::fs::symlink("../LICENSE", source.join("app/LICENSE")).unwrap();
        std::os::unix::fs::symlink("../shared/wit", source.join("app/wit")).unwrap();
        let output = tempdir.path().join("out");

        copy_dir_recursive(&source, &output)
            .await
            .expect("links inside the template are copied");

        let license = output.join("app/LICENSE");
        assert!(!license.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(license).unwrap(), "MIT");
        let wit = output.join("app/wit");
        assert!(!wit.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::read_to_string(wit.join("world.wit")).unwrap(),
            "package a:b;"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_dir_recursive_refuses_broken_and_looping_symlinks() {
        let tempdir = tempfile::tempdir().unwrap();
        for (name, target, message) in [
            ("broken", "missing", "does not resolve"),
            ("loop", "..", "loops back"),
        ] {
            let source = tempdir.path().join(format!("template-{name}"));
            std::fs::create_dir_all(source.join("nested")).unwrap();
            std::os::unix::fs::symlink(target, source.join("nested").join(name)).unwrap();
            let output = tempdir.path().join(format!("out-{name}"));

            let err = copy_dir_recursive(&source, &output).await.expect_err(name);

            assert!(err.to_string().contains(message), "{name}: {err}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_dir_recursive_refuses_a_symlinked_source() {
        let tempdir = tempfile::tempdir().unwrap();
        let victim = tempdir.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("id_rsa"), "PRIVATE KEY").unwrap();
        let source = tempdir.path().join("template");
        std::os::unix::fs::symlink(&victim, &source).unwrap();
        let output = tempdir.path().join("out");

        let err = copy_dir_recursive(&source, &output)
            .await
            .expect_err("a symlinked source is refused");

        assert!(err.to_string().contains("is a symlink"), "{err}");
        assert!(!output.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extract_subfolder_follows_links_within_the_repository() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("repo");
        std::fs::create_dir_all(source.join("templates/real")).unwrap();
        std::fs::create_dir_all(source.join("wit")).unwrap();
        std::fs::write(source.join("wit/world.wit"), "package a:b;").unwrap();
        std::os::unix::fs::symlink("../../wit", source.join("templates/real/wit")).unwrap();
        std::os::unix::fs::symlink("real", source.join("templates/hello")).unwrap();
        let output = tempdir.path().join("out");

        extract_subfolder(&source, &output, "templates/hello")
            .await
            .expect("a symlinked subfolder inside the repository is extracted");

        assert_eq!(
            std::fs::read_to_string(output.join("wit/world.wit")).unwrap(),
            "package a:b;"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_dir_recursive_refuses_symlink_fan_out() {
        let tempdir = tempfile::tempdir().unwrap();
        let source = tempdir.path().join("template");
        // Four levels of ten links each name 10^4 directories.
        for level in 0..4 {
            let dir = source.join(format!("d{level}"));
            std::fs::create_dir_all(&dir).unwrap();
            for link in 0..10 {
                std::os::unix::fs::symlink(
                    format!("../d{}", level + 1),
                    dir.join(link.to_string()),
                )
                .unwrap();
            }
        }
        std::fs::create_dir_all(source.join("d4")).unwrap();
        let output = tempdir.path().join("out");

        let root = std::fs::canonicalize(&source).unwrap();
        let err = copy_tree_limited(&root, &root, &output, 1_000)
            .await
            .expect_err("a template that expands past the limit is refused");

        assert!(err.to_string().contains("more than"), "{err}");
    }
}
