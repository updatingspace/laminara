pub mod layout;
pub mod swap;

use crate::proto::core::v1::{LauncherArtifact, LauncherArtifactKind, LauncherRelease, Platform};

pub use layout::{InstallLayout, detect, staging_dir};

pub fn relaunch_target(layout: &InstallLayout) -> PathBuf {
    let Some(target) = layout.target() else {
        return PathBuf::new();
    };
    if let InstallLayout::MacBundle { .. } = layout {
        let macos = target.join("Contents/MacOS");
        if let Ok(entries) = std::fs::read_dir(&macos) {
            if let Some(binary) = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .find(|p| p.is_file())
            {
                return binary;
            }
        }
    }
    target.to_path_buf()
}

/// The set of releases this build follows. It is a part of every signed release.
pub const CHANNEL: &str = env!("UU_UPDATE_CHANNEL");
/// The packager reads this exact label from the binary before archiving.
pub const DISTRIBUTION: &str = concat!("Universe/channel/", env!("UU_UPDATE_CHANNEL"), "/");

/// Why the launcher cannot be confirmed as current. None of these is ever
/// treated as "nothing to update".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateTrouble {
    #[error("the update server is unreachable: {0}")]
    Unreachable(String),
    #[error("the update server failed: {0}")]
    ServerFailed(String),
    #[error("the server has no signed release")]
    NotPublished,
    #[error("preview membership required")]
    PreviewDenied,
    #[error("the release signature is not trusted")]
    Untrusted,
    #[error("the server answered with the channel {0:?}")]
    WrongChannel(String),
    #[error("release {version} has no package for this system")]
    NoPackage { version: String },
    #[error("release {version} cannot replace this installation: {reason}")]
    Managed { version: String, reason: String },
    #[error("release {version} ships an installer only")]
    Installer { version: String },
    #[error("the download was cut: {0}")]
    Interrupted(String),
    #[error("the server does not serve the package: {0}")]
    Missing(String),
    #[error("the package does not match its checksum")]
    Damaged,
    #[error("the disk refused: {0}")]
    Storage(String),
    #[error("the new version was not installed: {0}")]
    Install(String),
}

impl From<CoreError> for UpdateTrouble {
    fn from(error: CoreError) -> Self {
        match error {
            // The server did answer, only not with a release.
            CoreError::Transport(why) if why.starts_with("http ") => Self::ServerFailed(why),
            CoreError::Transport(why) => Self::Unreachable(why),
            CoreError::NoEndpoint => Self::Unreachable("no endpoint".into()),
            CoreError::App { code, .. }
                if CHANNEL == "preview"
                    && matches!(code.as_str(), "permission_denied" | "unauthenticated") =>
            {
                Self::PreviewDenied
            }
            CoreError::App { code, .. }
                if matches!(code.as_str(), "unavailable" | "deadline_exceeded") =>
            {
                Self::Unreachable(code)
            }
            CoreError::Untrusted => Self::Untrusted,
            CoreError::Io(why) => Self::Storage(why),
            other => Self::ServerFailed(other.to_string()),
        }
    }
}

/// The answer of a signed release about this installation.
#[derive(Debug, Clone)]
pub enum Verdict {
    Current,
    Newer(Box<Package>),
}

#[derive(Debug, Clone)]
pub struct Package {
    pub version: String,
    pub artifact: LauncherArtifact,
    pub layout: InstallLayout,
}

impl Package {
    /// The same bytes under the same version.
    pub fn matches(&self, other: &Package) -> bool {
        self.version == other.version && self.artifact == other.artifact
    }

    pub fn target(&self) -> Result<&Path, UpdateTrouble> {
        self.layout
            .target()
            .ok_or_else(|| UpdateTrouble::Install("no place to install".into()))
    }
}

/// Reads a release whose signature has been checked already.
pub fn judge(
    release: &LauncherRelease,
    current: &str,
    platform: Platform,
    layout: InstallLayout,
) -> Result<Verdict, UpdateTrouble> {
    if !well_formed(&release.version) {
        return Err(UpdateTrouble::NotPublished);
    }
    if !is_newer(&release.version, current) {
        return Ok(Verdict::Current);
    }
    let version = release.version.clone();
    let Some(artifact) = artifact_for(release, platform, &layout) else {
        return Err(UpdateTrouble::NoPackage { version });
    };
    if let InstallLayout::Managed { reason } = &layout {
        let reason = reason.clone();
        return Err(UpdateTrouble::Managed { version, reason });
    }
    if artifact.kind == LauncherArtifactKind::Installer as i32 {
        return Err(UpdateTrouble::Installer { version });
    }
    Ok(Verdict::Newer(Box::new(Package {
        version,
        artifact: artifact.clone(),
        layout,
    })))
}

fn well_formed(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| {
            part.parse::<u32>()
                .is_ok_and(|number| number.to_string() == *part)
        })
}

pub fn artifact_for<'a>(
    release: &'a LauncherRelease,
    platform: Platform,
    layout: &InstallLayout,
) -> Option<&'a LauncherArtifact> {
    let wanted_kind = match layout {
        InstallLayout::AppImage { .. } => LauncherArtifactKind::AppImage,
        InstallLayout::MacBundle { .. } => LauncherArtifactKind::AppBundleTarGz,
        _ => LauncherArtifactKind::RawExecutable,
    };
    release
        .artifacts
        .iter()
        .find(|artifact| {
            artifact.platform == platform as i32 && artifact.kind == wanted_kind as i32
        })
        .or_else(|| {
            release.artifacts.iter().find(|artifact| {
                artifact.platform == platform as i32
                    && artifact.kind == LauncherArtifactKind::Installer as i32
            })
        })
}

pub fn stage_payload(
    artifact: &LauncherArtifact,
    downloaded: &Path,
    staging: &Path,
) -> Result<PathBuf, CoreError> {
    if artifact.kind != LauncherArtifactKind::AppBundleTarGz as i32 {
        return Ok(downloaded.to_path_buf());
    }
    let unpacked = staging.join("bundle");
    let _ = std::fs::remove_dir_all(&unpacked);
    std::fs::create_dir_all(&unpacked)
        .map_err(|e| CoreError::Launch(format!("create staging: {e}")))?;

    let file = std::fs::File::open(downloaded)
        .map_err(|e| CoreError::Launch(format!("open update: {e}")))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    unpack_within(&mut archive, &unpacked)?;

    let bundle = std::fs::read_dir(&unpacked)
        .map_err(|e| CoreError::Launch(format!("read staging: {e}")))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.is_dir() && path.extension().is_some_and(|ext| ext == "app"))
        .ok_or_else(|| CoreError::Launch("release archive has no .app bundle".into()))?;
    let _ = std::fs::remove_file(downloaded);
    Ok(bundle)
}

fn unpack_within<R: std::io::Read>(
    archive: &mut tar::Archive<R>,
    dest: &Path,
) -> Result<(), CoreError> {
    let entries = archive
        .entries()
        .map_err(|e| CoreError::Launch(format!("read bundle: {e}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| CoreError::Launch(format!("read bundle entry: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| CoreError::Launch(format!("bundle entry path: {e}")))?
            .into_owned();
        if path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        }) {
            return Err(CoreError::Launch(format!(
                "bundle entry escapes the target: {}",
                path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(mode) = entry.header().mode() {
                entry.set_preserve_permissions(false);
                entry
                    .unpack_in(dest)
                    .map_err(|e| CoreError::Io(format!("unpack bundle entry: {e}")))?;
                let target = dest.join(&path);
                if target.is_file() {
                    let keep = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
                    let _ =
                        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(keep));
                }
                continue;
            }
        }
        entry
            .unpack_in(dest)
            .map_err(|e| CoreError::Io(format!("unpack bundle entry: {e}")))?;
    }
    Ok(())
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    compare(candidate, current) > 0
}

pub fn compare(a: &str, b: &str) -> i32 {
    let part = |value: &str, index: usize| -> i64 {
        value
            .trim_start_matches('v')
            .split('.')
            .nth(index)
            .and_then(|piece| piece.split(['-', '+']).next())
            .and_then(|piece| piece.parse::<i64>().ok())
            .unwrap_or(0)
    };
    for index in 0..3 {
        let (left, right) = (part(a, index), part(b, index));
        if left != right {
            return if left < right { -1 } else { 1 };
        }
    }
    0
}

use crate::error::{CoreError, describe};
use crate::transport::Transport;
use std::path::{Path, PathBuf};

/// Keep one verified Linux payload across restarts, including when two
/// portable copies live in different directories. Never cache private Preview.
pub(crate) async fn obtain_artifact(
    transport: &Transport,
    base_url: &str,
    artifact: &LauncherArtifact,
    staging: &Path,
    data_dir: &Path,
    on_bytes: impl Fn(u64, u64) + Send + Sync,
) -> Result<PathBuf, UpdateTrouble> {
    if CHANNEL != "stable"
        || artifact.platform != Platform::Linux as i32
        || artifact.kind != LauncherArtifactKind::RawExecutable as i32
    {
        return download_artifact(transport, base_url, artifact, staging, on_bytes).await;
    }

    let cache = data_dir.join("updates").join("stable-linux");
    let staged = staging.join("verified-linux");
    let cached = cache.clone();
    let target = staged.clone();
    let expected = artifact.clone();
    if tokio::task::spawn_blocking(move || copy_verified(&cached, &target, &expected))
        .await
        .is_ok_and(|result| result.is_ok())
    {
        tracing::info!("используем проверенное обновление Linux с диска");
        return Ok(staged);
    }
    let file = download_artifact(transport, base_url, artifact, staging, on_bytes).await?;
    let source = file.clone();
    let expected = artifact.clone();
    if !tokio::task::spawn_blocking(move || copy_verified(&source, &cache, &expected))
        .await
        .is_ok_and(|result| result.is_ok())
    {
        tracing::warn!("не удалось сохранить локальную копию обновления Linux");
    }
    Ok(file)
}

fn copy_verified(source: &Path, dest: &Path, artifact: &LauncherArtifact) -> std::io::Result<()> {
    use std::io::{ErrorKind, Read, Write};
    let invalid = || std::io::Error::from(ErrorKind::InvalidData);
    let object = artifact.object.as_ref().ok_or_else(invalid)?;
    let hash = object.hash.as_ref().ok_or_else(invalid)?;
    let meta = source.symlink_metadata()?;
    if !meta.is_file()
        || meta.len() != object.size
        || hash.algo != crate::proto::core::v1::HashAlgo::Blake3 as i32
    {
        return Err(invalid());
    }
    let parent = dest.parent().ok_or_else(invalid)?;
    std::fs::create_dir_all(parent)?;
    let mut draft = tempfile::NamedTempFile::new_in(parent)?;
    let mut input = std::fs::File::open(source)?.take(object.size.saturating_add(1));
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0; 65536];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        draft.write_all(&buf[..n])?;
    }
    if hasher.count() != object.size || hasher.finalize().as_bytes().as_slice() != hash.value {
        return Err(invalid());
    }
    draft.as_file().sync_all()?;
    draft.persist(dest).map_err(|error| error.error)?;
    Ok(())
}

pub async fn download_artifact(
    transport: &Transport,
    base_url: &str,
    artifact: &LauncherArtifact,
    staging: &Path,
    on_bytes: impl Fn(u64, u64) + Send + Sync,
) -> Result<PathBuf, UpdateTrouble> {
    use futures::StreamExt;
    use std::io::Write;

    let malformed = || UpdateTrouble::ServerFailed("release artifact has no object".into());
    let object = artifact.object.as_ref().ok_or_else(malformed)?;
    let hash = object.hash.as_ref().ok_or_else(malformed)?;
    let expected = hex::encode(&hash.value);
    let key = crate::manifest::object_key(hash.algo, &hash.value)?;
    let name = Path::new(&artifact.file_name)
        .file_name()
        .filter(|name| *name == artifact.file_name.as_str())
        .ok_or_else(|| UpdateTrouble::ServerFailed("bad package name".into()))?;
    let storage = |what: &str, e: std::io::Error| UpdateTrouble::Storage(format!("{what}: {e}"));

    std::fs::create_dir_all(staging).map_err(|e| storage("create staging", e))?;
    let dest = staging.join(name);
    let _ = std::fs::remove_file(&dest);

    let url = format!("{}/objects/{}", base_url.trim_end_matches('/'), key);
    let request = if CHANNEL == "preview" {
        let token = transport
            .access_token()
            .filter(|value| !value.is_empty())
            .ok_or(UpdateTrouble::PreviewDenied)?;
        // Private packages stream directly from the API. Never forward a
        // session to a redirect target, even on the same host.
        crate::transport::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| UpdateTrouble::Interrupted(describe(&e)))?
            .get(&url)
            .bearer_auth(token)
    } else {
        transport.client().get(&url)
    };
    let response = request
        .send()
        .await
        .map_err(|e| UpdateTrouble::Interrupted(describe(&e)))?;
    if !response.status().is_success() {
        return Err(UpdateTrouble::Missing(format!(
            "http {}",
            response.status().as_u16()
        )));
    }

    let limit = object.size;
    let mut file = std::fs::File::create(&dest).map_err(|e| storage("create package", e))?;
    let mut hasher = blake3::Hasher::new();
    let mut done = 0u64;
    let mut stream = response.bytes_stream();
    on_bytes(0, limit);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| UpdateTrouble::Interrupted(describe(&e)))?;
        hasher.update(&chunk);
        done += chunk.len() as u64;
        if done > limit {
            drop(file);
            let _ = std::fs::remove_file(&dest);
            return Err(UpdateTrouble::Damaged);
        }
        file.write_all(&chunk)
            .map_err(|e| storage("write package", e))?;
        on_bytes(done, limit);
    }
    file.sync_all().map_err(|e| storage("write package", e))?;
    drop(file);

    if done != limit || hasher.finalize().to_hex().to_string() != expected {
        let _ = std::fs::remove_file(&dest);
        return Err(UpdateTrouble::Damaged);
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::core::v1::{Hash, ObjectRef};

    fn artifact(platform: Platform, kind: LauncherArtifactKind, name: &str) -> LauncherArtifact {
        LauncherArtifact {
            platform: platform as i32,
            kind: kind as i32,
            object: Some(ObjectRef {
                hash: Some(Hash {
                    algo: 1,
                    value: vec![1, 2, 3],
                }),
                size: 10,
            }),
            file_name: name.into(),
        }
    }

    #[tokio::test]
    async fn only_preview_authenticates_the_download_and_refuses_redirects() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let transport = Transport::new(crate::transport::default_http_client());
        let mut item = artifact(
            Platform::WindowsX64,
            LauncherArtifactKind::Installer,
            "test.exe",
        );
        let object = item.object.as_mut().unwrap();
        object.hash = Some(Hash {
            algo: crate::proto::core::v1::HashAlgo::Blake3 as i32,
            value: blake3::hash(b"payload").as_bytes().to_vec(),
        });
        object.size = 7;
        let fetch = || download_artifact(&transport, &base, &item, dir.path(), |_, _| {});
        if CHANNEL == "preview" {
            assert_eq!(fetch().await.unwrap_err(), UpdateTrouble::PreviewDenied);
        }
        transport.set_access_token(Some("tester".into()));
        for redirect in [false, true] {
            if redirect && CHANNEL != "preview" {
                break;
            }
            let serve = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut header = String::new();
                while reader.read_line(&mut header).await.unwrap() > 0 {
                    if header.ends_with("\r\n\r\n") {
                        break;
                    }
                }
                assert_eq!(
                    header
                        .to_ascii_lowercase()
                        .contains("authorization: bearer tester\r\n"),
                    CHANNEL == "preview"
                );
                let response = if redirect {
                    "HTTP/1.1 302 Found\r\nLocation: /external\r\nContent-Length: 0\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\npayload"
                };
                reader
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            };
            let (_, result) = tokio::join!(serve, fetch());
            if redirect {
                assert_eq!(
                    result.unwrap_err(),
                    UpdateTrouble::Missing("http 302".into())
                );
            } else {
                assert_eq!(std::fs::read(result.unwrap()).unwrap(), b"payload");
            }
        }
    }

    #[tokio::test]
    async fn linux_update_reuses_only_verified_bytes_across_install_locations() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("UpdatingUniverse");
        let cache = data.join("updates/stable-linux");
        let transport = Transport::new(crate::transport::default_http_client());
        let mut item = artifact(
            Platform::Linux,
            LauncherArtifactKind::RawExecutable,
            "UpdatingUniverse-linux",
        );
        let object = item.object.as_mut().unwrap();
        object.size = 7;
        object.hash = Some(Hash {
            algo: crate::proto::core::v1::HashAlgo::Blake3 as i32,
            value: blake3::hash(b"payload").as_bytes().to_vec(),
        });
        let first = temp.path().join("Downloads/.laminara-update");
        let second = temp.path().join("bin/.laminara-update");
        if CHANNEL == "preview" {
            std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
            std::fs::write(&cache, b"payload").unwrap();
            assert_eq!(
                obtain_artifact(
                    &transport,
                    "http://127.0.0.1:1",
                    &item,
                    &first,
                    &data,
                    |_, _| {}
                )
                .await
                .unwrap_err(),
                UpdateTrouble::PreviewDenied
            );
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 2048];
            assert!(stream.read(&mut buf).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\npayload")
                .await
                .unwrap();
        };
        let (_, downloaded) = tokio::join!(
            serve,
            obtain_artifact(&transport, &base, &item, &first, &data, |_, _| {})
        );
        std::fs::remove_file(downloaded.unwrap()).unwrap();
        drop(listener);
        let reopened = Transport::default();
        let reused = obtain_artifact(&reopened, &base, &item, &second, &data, |_, _| {
            panic!("network transfer")
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&reused).unwrap(), b"payload");
        std::fs::write(&cache, b"corrupt").unwrap();
        assert!(
            obtain_artifact(&reopened, &base, &item, &first, &data, |_, _| {})
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&reused).unwrap(), b"payload");
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(
            !is_newer("0.1.0", "0.2.0"),
            "downgrades must never be offered"
        );
        assert!(is_newer("v1.2.3", "1.2.2"));
    }

    #[test]
    fn installer_only_release_never_masquerades_as_a_portable_build() {
        let release = LauncherRelease {
            artifacts: vec![artifact(
                Platform::WindowsX64,
                LauncherArtifactKind::Installer,
                "setup.exe",
            )],
            ..Default::default()
        };
        let portable = InstallLayout::Portable {
            target: "/c/laminara.exe".into(),
        };
        let picked = artifact_for(&release, Platform::WindowsX64, &portable).unwrap();
        assert_eq!(
            picked.kind,
            LauncherArtifactKind::Installer as i32,
            "an installer may only be reported, never swapped"
        );
    }

    #[test]
    fn a_bundle_release_is_not_offered_to_a_portable_install() {
        let release = LauncherRelease {
            artifacts: vec![artifact(
                Platform::MacOsArm64,
                LauncherArtifactKind::AppBundleTarGz,
                "Laminara.app.tar.gz",
            )],
            ..Default::default()
        };
        let portable = InstallLayout::Portable {
            target: "/Users/p/laminara".into(),
        };
        assert!(
            artifact_for(&release, Platform::MacOsArm64, &portable).is_none(),
            "a tarball must never be renamed over a loose binary"
        );
    }

    #[test]
    fn artifact_matches_the_installed_layout() {
        let release = LauncherRelease {
            artifacts: vec![
                artifact(
                    Platform::Linux,
                    LauncherArtifactKind::RawExecutable,
                    "laminara-linux",
                ),
                artifact(
                    Platform::Linux,
                    LauncherArtifactKind::AppImage,
                    "Laminara.AppImage",
                ),
                artifact(
                    Platform::WindowsX64,
                    LauncherArtifactKind::RawExecutable,
                    "laminara.exe",
                ),
            ],
            ..Default::default()
        };

        let portable = InstallLayout::Portable {
            target: "/home/p/laminara".into(),
        };
        assert_eq!(
            artifact_for(&release, Platform::Linux, &portable)
                .unwrap()
                .file_name,
            "laminara-linux"
        );

        let appimage = InstallLayout::AppImage {
            target: "/home/p/Laminara.AppImage".into(),
        };
        assert_eq!(
            artifact_for(&release, Platform::Linux, &appimage)
                .unwrap()
                .file_name,
            "Laminara.AppImage"
        );

        assert_eq!(
            artifact_for(&release, Platform::WindowsX64, &portable)
                .unwrap()
                .file_name,
            "laminara.exe"
        );
        assert!(artifact_for(&release, Platform::MacOsArm64, &portable).is_none());
    }

    fn release(version: &str, artifacts: Vec<LauncherArtifact>) -> LauncherRelease {
        LauncherRelease {
            version: version.into(),
            artifacts,
            ..Default::default()
        }
    }

    fn bundle() -> InstallLayout {
        InstallLayout::MacBundle {
            target: "/Users/p/Universe.app".into(),
        }
    }

    #[test]
    fn only_a_signed_equal_or_older_release_confirms_the_version() {
        let mac = || {
            vec![artifact(
                Platform::MacOsArm64,
                LauncherArtifactKind::AppBundleTarGz,
                "U.app.tar.gz",
            )]
        };
        let ask = |version: &str, artifacts, layout| {
            judge(
                &release(version, artifacts),
                "2.7.0",
                Platform::MacOsArm64,
                layout,
            )
        };
        for version in ["2.7.0", "2.6.9"] {
            assert!(matches!(
                ask(version, vec![], bundle()),
                Ok(Verdict::Current)
            ));
        }
        // Any newer version is required, whatever `minimum_version` says.
        match ask("2.7.1", mac(), bundle()) {
            Ok(Verdict::Newer(package)) => assert_eq!(package.version, "2.7.1"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            ask("2.7.1", vec![], bundle()).unwrap_err(),
            UpdateTrouble::NoPackage {
                version: "2.7.1".into()
            }
        );
        assert!(matches!(
            ask(
                "2.7.1",
                vec![artifact(
                    Platform::MacOsArm64,
                    LauncherArtifactKind::Installer,
                    "U.dmg"
                )],
                bundle()
            ),
            Err(UpdateTrouble::Installer { .. })
        ));
        assert!(matches!(
            ask(
                "2.7.1",
                vec![artifact(
                    Platform::MacOsArm64,
                    LauncherArtifactKind::RawExecutable,
                    "u"
                )],
                InstallLayout::Managed {
                    reason: "app translocation".into()
                }
            ),
            Err(UpdateTrouble::Managed { .. })
        ));
        for broken in [
            "",
            "latest",
            "2.7",
            "2.7.x",
            "+9.0.0",
            "2.07.1",
            "2.7.4294967296",
        ] {
            assert_eq!(
                ask(broken, mac(), bundle()).unwrap_err(),
                UpdateTrouble::NotPublished,
                "{broken}"
            );
        }
    }

    #[test]
    fn a_changed_package_is_noticed_under_the_same_version() {
        let package = |byte| {
            let mut artifact = artifact(
                Platform::MacOsArm64,
                LauncherArtifactKind::AppBundleTarGz,
                "U.app.tar.gz",
            );
            artifact
                .object
                .as_mut()
                .unwrap()
                .hash
                .as_mut()
                .unwrap()
                .value = vec![byte];
            Package {
                version: "2.7.1".into(),
                artifact,
                layout: bundle(),
            }
        };
        assert!(package(1).matches(&package(1)));
        assert!(!package(1).matches(&package(2)));
    }
}
