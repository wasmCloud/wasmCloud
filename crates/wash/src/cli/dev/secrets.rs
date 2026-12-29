//! `dev.secrets`: the component sends a placeholder, `wash dev` the value.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use tracing::warn;
use wash_runtime::config_source::{open_secret_file, source_file_path, warn_if_in_repo};
use wash_runtime::host::egress_credential::{
    CredentialError, EgressCredentialSource, EgressSecret, LeasedSource, MIN_SECRET_LEN,
    SecretBytes,
};
use zeroize::Zeroizing;

use crate::config::{
    DevSecret, DevVolume,
    dev_secrets::{ParsedSecret, Source, parse},
};

/// How often a `fromFile` value is read again, off the request path.
const FILE_REFRESH: Duration = Duration::from_secs(1);

/// The largest `fromFile` value read.
const MAX_FILE_LEN: u64 = 64 * 1024;

/// A dev secret: the environment variable that carries its placeholder, and
/// the secret the host substitutes for it.
pub(super) struct Minted {
    pub env: String,
    pub secret: EgressSecret,
}

/// The value is read once, when the session starts.
struct Captured(SecretBytes);

impl EgressCredentialSource for Captured {
    fn current(&self) -> Result<SecretBytes, CredentialError> {
        Ok(self.0.clone())
    }
}

fn captured(value: SecretBytes) -> anyhow::Result<Captured> {
    ensure!(
        value.len() >= MIN_SECRET_LEN,
        "the value is shorter than {MIN_SECRET_LEN} bytes"
    );
    Ok(Captured(value))
}

/// A stalled filesystem may never finish a read. Requests may use the last
/// successful refresh for at most this long.
const FILE_MAX_AGE: Duration = Duration::from_secs(5);

/// A `fromFile` value, leased from the last successful refresh.
struct Watched {
    lease: LeasedSource,
    path: PathBuf,
    max_age: Duration,
    /// The last refresh failed, revoked the value, and said so.
    revoked: AtomicBool,
    /// A request found the lease expired and said so.
    stall_reported: AtomicBool,
}

impl Watched {
    fn renew(&self, value: SecretBytes) {
        self.lease.renew(value, self.max_age);
        self.revoked.store(false, Ordering::Relaxed);
        self.stall_reported.store(false, Ordering::Relaxed);
    }

    fn revoke(&self) {
        self.revoked.store(true, Ordering::Relaxed);
        self.lease.revoke();
    }
}

impl EgressCredentialSource for Watched {
    fn current(&self) -> Result<SecretBytes, CredentialError> {
        let current = self.lease.current();
        // An expired lease that no refresh revoked means the refresh is stuck
        // in a read, so the watcher cannot say so itself.
        if current.is_err()
            && !self.revoked.load(Ordering::Relaxed)
            && !self.stall_reported.swap(true, Ordering::Relaxed)
        {
            warn!(path = %self.path.display(), max_age = ?self.max_age,
                "dev secret file has not been read within its lease; requests carrying it are refused");
        }
        current
    }
}

fn watch_file(
    path: &Path,
    project_dir: &Path,
    name: &str,
    every: Duration,
    max_age: Duration,
) -> anyhow::Result<Arc<Watched>> {
    let path = path.to_owned();
    let project_dir = project_dir.to_owned();
    let (file, canonical) = open_secret_file(&path, &project_dir)?;
    warn_if_in_repo(&canonical, Some(&project_dir), name);
    let source = Arc::new(Watched {
        lease: LeasedSource::default(),
        path: path.clone(),
        max_age,
        revoked: AtomicBool::new(false),
        stall_reported: AtomicBool::new(false),
    });
    source.renew(read_value(file, &canonical)?);
    let watched = Arc::downgrade(&source);
    let read = move || {
        open_secret_file(&path, &project_dir)
            .and_then(|(file, canonical)| read_value(file, &canonical))
    };
    std::thread::Builder::new()
        .name("wash-dev-secret".into())
        .spawn(move || {
            let mut readable = true;
            loop {
                std::thread::sleep(every);
                if watched.strong_count() == 0 {
                    return;
                }
                // Retry once: a symlink repointed, and its old target removed,
                // between resolving the path and opening it is a rotation,
                // not an unreadable file.
                let refreshed = read().or_else(|_| read());
                // A stalled read must not keep the old credential alive after shutdown.
                let Some(source) = watched.upgrade() else {
                    return;
                };
                match refreshed {
                    Ok(value) => {
                        source.renew(value);
                        readable = true;
                    }
                    Err(err) => {
                        source.revoke();
                        if readable {
                            warn!(path = %source.path.display(), err = %err,
                                "dev secret file is unreadable; requests carrying it are refused");
                        }
                        readable = false;
                    }
                }
            }
        })
        .context("could not start watching the file")?;
    Ok(source)
}

/// The file's value, without trailing whitespace. Errors never show it.
fn read_value(file: std::fs::File, path: &Path) -> anyhow::Result<SecretBytes> {
    let mut value = Zeroizing::new(Vec::new());
    file.take(MAX_FILE_LEN + 1)
        .read_to_end(&mut value)
        .with_context(|| format!("could not read `{}`", path.display()))?;
    ensure!(
        u64::try_from(value.len()).is_ok_and(|len| len <= MAX_FILE_LEN),
        "`{}` is larger than {MAX_FILE_LEN} bytes",
        path.display()
    );
    let value = SecretBytes::new(value.trim_ascii_end());
    ensure!(
        value.len() >= MIN_SECRET_LEN,
        "`{}` holds a value shorter than {MIN_SECRET_LEN} bytes",
        path.display()
    );
    Ok(value)
}

pub(super) fn mint(secrets: &[DevSecret], project_dir: &Path) -> anyhow::Result<Vec<Minted>> {
    parse(secrets)?
        .into_iter()
        .map(|entry| {
            let env = entry.env.to_owned();
            let secret = secret(entry, project_dir)
                .with_context(|| format!("invalid `dev.secrets` entry for `{env}`"))?;
            Ok(Minted { env, secret })
        })
        .collect()
}

/// Give each component the placeholders in place of the values.
pub(super) fn deliver(
    minted: &[Minted],
    environment: &mut HashMap<String, String>,
) -> anyhow::Result<()> {
    for m in minted {
        ensure!(
            !environment.contains_key(&m.env),
            "`{}` is set in both `workload.environment` and `dev.secrets`",
            m.env
        );
        environment.insert(m.env.clone(), m.secret.placeholder().to_string());
    }
    Ok(())
}

/// Refuse a component whose own environment replaces a placeholder it would
/// otherwise inherit from the workload.
pub(super) fn ensure_inherited(
    secrets: &[DevSecret],
    workload: &HashMap<String, String>,
    component: &HashMap<String, String>,
    name: &str,
) -> anyhow::Result<()> {
    for secret in secrets {
        ensure!(
            component.get(&secret.env) == workload.get(&secret.env),
            "`{}` is set in both `dev.components['{name}'].environment` and `dev.secrets`",
            secret.env
        );
    }
    Ok(())
}

/// Refuse a `dev.volumes` entry that would expose a `fromFile` secret. The host
/// refuses it too, but only once the build is done, and without naming the
/// secret.
pub(super) fn ensure_not_mounted(
    secrets: &[DevSecret],
    volumes: &[DevVolume],
    project_dir: &Path,
) -> anyhow::Result<()> {
    // Both spellings, so a symlink on either side cannot hide an overlap.
    let spellings = |path: &Path| {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        let canonical = path.canonicalize().unwrap_or_else(|_| absolute.clone());
        [absolute, canonical]
    };
    for secret in secrets {
        let Some(file) = &secret.from_file else {
            continue;
        };
        let files = spellings(&source_file_path(file, project_dir));
        for volume in volumes {
            let mounted = spellings(&volume.host_path);
            ensure!(
                !files
                    .iter()
                    .any(|f| mounted.iter().any(|m| f.starts_with(m) || m.starts_with(f))),
                "`dev.volumes` hostPath '{}' would expose the `dev.secrets` file for `{}`",
                volume.host_path.display(),
                secret.env
            );
        }
    }
    Ok(())
}

fn secret(entry: ParsedSecret<'_>, project_dir: &Path) -> anyhow::Result<EgressSecret> {
    let source: Arc<dyn EgressCredentialSource> = match entry.source {
        Source::Env(var) => {
            let value = std::env::var_os(var)
                .with_context(|| format!("`{var}` is not set in this shell"))?;
            Arc::new(captured(SecretBytes::new(value.into_encoded_bytes()))?)
        }
        Source::File(path) => watch_file(path, project_dir, entry.env, FILE_REFRESH, FILE_MAX_AGE)?,
    };
    entry.bind(source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wash_runtime::host::egress_credential::SecretRoute;

    const TEST_VALUE: &str = "synthetic-credential-0123456789";

    fn entry() -> DevSecret {
        DevSecret {
            env: "API_TOKEN".into(),
            from_file: Some("token".into()),
            destinations: vec!["https://api.github.com".into()],
            ..Default::default()
        }
    }

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_secret(&dir.path().join("token"), TEST_VALUE);
        dir
    }

    #[test]
    fn the_component_gets_a_placeholder_not_the_value() {
        let project = project();
        let minted = mint(&[entry()], project.path()).unwrap();
        let mut environment = HashMap::new();
        deliver(&minted, &mut environment).unwrap();

        let placeholder = &environment["API_TOKEN"];
        assert_eq!(placeholder, minted[0].secret.placeholder());
        assert_ne!(placeholder, TEST_VALUE);
    }

    #[test]
    fn a_workload_cannot_also_set_the_variable() {
        let project = project();
        let minted = mint(&[entry()], project.path()).unwrap();
        let mut environment = HashMap::from([("API_TOKEN".to_string(), "x".to_string())]);
        assert!(deliver(&minted, &mut environment).is_err());
    }

    #[test]
    fn a_component_cannot_replace_the_placeholder() {
        let project = project();
        let minted = mint(&[entry()], project.path()).unwrap();
        let mut workload = HashMap::new();
        deliver(&minted, &mut workload).unwrap();

        let inherited = workload.clone();
        assert!(ensure_inherited(&[entry()], &workload, &inherited, "sidecar").is_ok());
        let mut replaced = workload.clone();
        replaced.insert("API_TOKEN".into(), "x".into());
        let err = ensure_inherited(&[entry()], &workload, &replaced, "sidecar").unwrap_err();
        assert!(err.to_string().contains("sidecar"), "{err}");
    }

    #[test]
    fn entries_are_checked_before_the_session_starts() {
        let project = project();
        let refused = [
            DevSecret {
                destinations: vec!["*.github.com".into()],
                ..entry()
            },
            DevSecret {
                from_file: None,
                ..entry()
            },
            DevSecret {
                from_file: Some("missing".into()),
                ..entry()
            },
            DevSecret {
                from_env: Some("WASH_DEV_SECRET_THAT_IS_NOT_SET".into()),
                from_file: None,
                ..entry()
            },
            DevSecret {
                header: Some("host".into()),
                ..entry()
            },
            DevSecret {
                header: Some("x-api-key".into()),
                query: Some("key".into()),
                ..entry()
            },
        ];
        for name in ["", "A=B", "A\0B"] {
            assert!(
                mint(
                    &[DevSecret {
                        env: name.into(),
                        ..entry()
                    }],
                    project.path()
                )
                .is_err()
            );
        }
        for secret in refused {
            assert!(mint(std::slice::from_ref(&secret), project.path()).is_err());
        }
        assert!(
            mint(&[entry(), entry()], project.path()).is_err(),
            "duplicate env"
        );
    }

    fn write_secret(path: &Path, value: impl AsRef<[u8]>) {
        use std::io::Write as _;
        let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
        temp.write_all(value.as_ref()).unwrap();
        temp.persist(path).unwrap();
    }

    #[test]
    fn a_short_value_is_refused_when_the_session_starts() {
        assert!(captured(SecretBytes::new(b"short".to_vec())).is_err());
        assert!(captured(SecretBytes::new(vec![b'x'; MIN_SECRET_LEN])).is_ok());

        let dir = tempfile::tempdir().unwrap();
        write_secret(&dir.path().join("short"), "short\n");
        assert!(
            watch_file(
                Path::new("short"),
                dir.path(),
                "TOKEN",
                FILE_REFRESH,
                FILE_MAX_AGE
            )
            .is_err()
        );
        let large = vec![b'x'; usize::try_from(MAX_FILE_LEN).unwrap() + 1];
        write_secret(&dir.path().join("large"), large);
        assert!(
            watch_file(
                Path::new("large"),
                dir.path(),
                "TOKEN",
                FILE_REFRESH,
                FILE_MAX_AGE
            )
            .is_err()
        );
    }

    #[test]
    fn a_missing_variable_is_named() {
        let err = mint(
            &[DevSecret {
                from_env: Some("WASH_DEV_SECRET_THAT_IS_NOT_SET".into()),
                from_file: None,
                ..entry()
            }],
            Path::new("."),
        )
        .err()
        .unwrap();
        assert!(
            format!("{err:#}").contains("WASH_DEV_SECRET_THAT_IS_NOT_SET"),
            "{err:#}"
        );
    }

    #[test]
    fn a_refused_value_is_never_shown() {
        const SHORT: &str = "s3cr3t";
        const LARGE: &str = "l4rge-s3cr3t";
        let project = tempfile::tempdir().unwrap();
        write_secret(&project.path().join("short"), SHORT);
        write_secret(
            &project.path().join("large"),
            LARGE.repeat(usize::try_from(MAX_FILE_LEN).unwrap() / LARGE.len() + 1),
        );
        let refused_file = |name: &str| {
            mint(
                &[DevSecret {
                    from_file: Some(name.into()),
                    ..entry()
                }],
                project.path(),
            )
            .err()
            .unwrap()
        };

        for (name, err, value, reason) in [
            (
                "captured",
                captured(SecretBytes::new(SHORT.as_bytes().to_vec()))
                    .err()
                    .unwrap(),
                SHORT,
                "shorter than",
            ),
            ("short file", refused_file("short"), SHORT, "shorter than"),
            ("large file", refused_file("large"), LARGE, "larger than"),
        ] {
            for shown in [format!("{err:#}"), format!("{err:?}")] {
                assert!(shown.contains(reason), "{name}: {shown}");
                assert!(!shown.contains(value), "{name} shows its value");
            }
        }
    }

    #[test]
    fn a_file_value_expires_if_the_next_refresh_has_not_finished() {
        let dir = tempfile::tempdir().unwrap();
        write_secret(&dir.path().join("token"), "synthetic-credential");
        let source = watch_file(
            Path::new("token"),
            dir.path(),
            "TOKEN",
            Duration::from_secs(1),
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(source.current(), Err(CredentialError::Unavailable));
        assert!(source.stall_reported.load(Ordering::Relaxed));
    }

    #[test]
    fn a_file_source_is_refreshed_off_the_request_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        write_secret(&path, "one-0123456789abcdef\n");
        let source = watch_file(
            Path::new("token"),
            dir.path(),
            "TOKEN",
            Duration::from_millis(10),
            FILE_MAX_AGE,
        )
        .unwrap();
        assert_eq!(
            source.current().unwrap().as_bytes(),
            b"one-0123456789abcdef"
        );

        let eventually = |want: Result<&[u8], CredentialError>| {
            for _ in 0..500 {
                let got = source.current();
                if got
                    .as_ref()
                    .map(SecretBytes::as_bytes)
                    .map_err(Clone::clone)
                    == want
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("the file source never showed {want:?}");
        };
        write_secret(&path, "two-0123456789abcdef");
        eventually(Ok(b"two-0123456789abcdef"));
        std::fs::remove_file(&path).unwrap();
        eventually(Err(CredentialError::Unavailable));
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            let outside = tempfile::tempdir().unwrap();
            let other = outside.path().join("token");
            write_secret(&other, "outside-0123456789abcdef");
            symlink(other, &path).unwrap();
            assert!(open_secret_file(Path::new("token"), dir.path()).is_err());
            write_secret(&path, "three-0123456789abcdef");
            eventually(Ok(b"three-0123456789abcdef"));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            eventually(Err(CredentialError::Unavailable));
            write_secret(&path, "four-0123456789abcdef");
            eventually(Ok(b"four-0123456789abcdef"));
        }
    }

    #[test]
    fn a_volume_cannot_expose_a_file_secret() {
        let project = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let secrets = [DevSecret {
            env: "TOKEN".into(),
            from_env: None,
            from_file: Some("secrets/token".into()),
            ..entry()
        }];
        let volume = |host_path: PathBuf| DevVolume {
            host_path,
            guest_path: "/data".into(),
        };
        for exposing in [
            project.path().to_owned(),
            project.path().join("secrets"),
            project.path().join("secrets/token"),
        ] {
            let err =
                ensure_not_mounted(&secrets, &[volume(exposing)], project.path()).unwrap_err();
            assert!(err.to_string().contains("`TOKEN`"), "{err}");
        }
        assert!(
            ensure_not_mounted(
                &secrets,
                &[volume(elsewhere.path().to_owned())],
                project.path()
            )
            .is_ok()
        );
        assert!(
            ensure_not_mounted(
                &[DevSecret {
                    from_env: Some("TOKEN".into()),
                    from_file: None,
                    ..entry()
                }],
                &[volume(project.path().to_owned())],
                project.path()
            )
            .is_ok(),
            "a `fromEnv` secret has no file to expose"
        );
    }

    #[test]
    fn prefixes_and_routes_are_honoured() {
        let project = project();
        let minted = mint(
            &[DevSecret {
                placeholder_prefix: Some("ghp_".into()),
                routes: vec!["GET /repos".into(), "/search".into()],
                ..entry()
            }],
            project.path(),
        )
        .unwrap();
        assert!(minted[0].secret.placeholder().starts_with("ghp_wash_ph_"));
        assert_eq!(
            minted[0].secret.routes(),
            [
                SecretRoute::new(Some("GET".parse().unwrap()), "/repos").unwrap(),
                SecretRoute::new(None, "/search").unwrap(),
            ]
        );
    }

    #[test]
    fn entries_are_camel_case_with_snake_case_aliases() {
        let yaml = r#"
dev:
  secrets:
    - env: API_TOKEN
      fromEnv: GITHUB_TOKEN
      destinations: [https://api.github.com]
      header: x-api-key
      routes: [GET /repos]
      placeholderPrefix: ghp_
    - env: OTHER
      from_file: token.txt
      destinations: [api.example.com:8443]
      query: key
      placeholder_prefix: sk-
"#;
        let config: crate::config::Config = serde_saphyr::from_str(yaml).unwrap();
        let secrets = config.dev().secrets;
        assert_eq!(
            secrets[0],
            DevSecret {
                env: "API_TOKEN".into(),
                from_env: Some("GITHUB_TOKEN".into()),
                destinations: vec!["https://api.github.com".into()],
                header: Some("x-api-key".into()),
                routes: vec!["GET /repos".into()],
                placeholder_prefix: Some("ghp_".into()),
                ..Default::default()
            }
        );
        assert_eq!(secrets[1].from_file, Some(PathBuf::from("token.txt")));
        assert_eq!(secrets[1].query.as_deref(), Some("key"));
        assert_eq!(secrets[1].placeholder_prefix.as_deref(), Some("sk-"));

        for unknown in ["headers: [x-api-key]", "fromEnvironment: X"] {
            let yaml = format!(
                "dev:\n  secrets:\n    - env: A\n      destinations: [h]\n      {unknown}\n"
            );
            assert!(
                serde_saphyr::from_str::<crate::config::Config>(&yaml).is_err(),
                "{unknown}"
            );
        }
    }
}
