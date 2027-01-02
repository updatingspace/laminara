//! AEF. The directory scanned by NeoForge is never the player's mods directory.
use super::*;
use std::fs;

const CATALOGUE: &str = ".universe-approved";
const LAUNCH_PREFIX: &str = "launch-";
const PREFERENCES_EXTENSION: &str = "preferences";

pub fn is_aef(profile: &Path) -> bool {
    profile
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("AEF"))
}

pub(super) fn is_mod(path: &str) -> bool {
    path.split('/')
        .next()
        .is_some_and(|part| part.eq_ignore_ascii_case("mods"))
}

pub(crate) fn catalogue_path(path: &str) -> String {
    format!("{CATALOGUE}/{path}")
}

pub(crate) fn is_managed_mod(path: &str) -> bool {
    path.strip_prefix(CATALOGUE)
        .is_some_and(|tail| tail.starts_with("/mods/"))
}

pub(super) fn check_catalogue(manifest: &Manifest) -> Result<(), CoreError> {
    if !manifest.loader.eq_ignore_ascii_case("neoforge")
        || !manifest.modpack.eq_ignore_ascii_case("AEF")
    {
        return Err(CoreError::Untrusted);
    }
    for file in &manifest.files {
        if file
            .path
            .split('/')
            .next()
            .is_some_and(|part| part.eq_ignore_ascii_case(CATALOGUE))
        {
            return Err(CoreError::Untrusted);
        }
        if is_mod(&file.path)
            && (file.policy != FilePolicy::Enforced as i32
                || !file.path.strip_prefix("mods/").is_some_and(|name| {
                    !name.contains('/') && name.to_ascii_lowercase().ends_with(".jar")
                }))
        {
            return Err(CoreError::Untrusted);
        }
    }
    Ok(())
}

pub(crate) fn selected<'a>(
    manifest: &'a Manifest,
    selection: &FeatureSelection,
) -> Vec<&'a ManifestFile> {
    let optional = features::optional_paths(&manifest.features);
    let (_, active) = features::resolve_active(&manifest.features, selection);
    manifest
        .files
        .iter()
        .filter(|file| {
            is_mod(&file.path) && (!optional.contains(&file.path) || active.contains(&file.path))
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct GameView {
    running: bool,
    preferences: Vec<Preference>,
    pub(crate) root: PathBuf,
    links: Vec<(PathBuf, PathBuf)>,
    mods: Vec<(String, i32, String, u64)>,
}

/// Files such as options.txt and servers.dat are often replaced by rename.
/// Keep an independent copy and reconcile only if the original did not change.
#[derive(Debug)]
struct Preference {
    path: PathBuf,
    target: PathBuf,
    original: Option<blake3::Hash>,
}

// The launcher may exit before Java. Keep the original fingerprints outside
// the launch directory so the next run can apply the same conflict checks.
#[derive(Serialize, Deserialize)]
struct PendingPreferences {
    pid: u32,
    game: PathBuf,
    originals: BTreeMap<String, Option<[u8; 32]>>,
}

impl PendingPreferences {
    fn save(view: &GameView, pid: u32) -> Result<(), CoreError> {
        let Some(first) = view.preferences.first() else {
            return Ok(());
        };
        let game = first
            .target
            .parent()
            .ok_or(CoreError::Untrusted)?
            .to_owned();
        let mut originals = BTreeMap::new();
        for pref in &view.preferences {
            let name = pref
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or(CoreError::Untrusted)?;
            originals.insert(name.to_owned(), pref.original.map(|hash| *hash.as_bytes()));
        }
        let bytes = serde_json::to_vec(&Self {
            pid,
            game,
            originals,
        })
        .map_err(|error| CoreError::Launch(error.to_string()))?;
        crate::privatefile::write(&view.preferences_path(), &bytes)?;
        Ok(())
    }

    fn recover(state: &Path, game: &Path, names: &[&str]) -> Result<(), CoreError> {
        for entry in fs::read_dir(state)? {
            let record = entry?.path();
            if record.extension().and_then(|ext| ext.to_str()) != Some(PREFERENCES_EXTENSION) {
                continue;
            }
            let root = record.with_extension("");
            let Some(id) = root
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(LAUNCH_PREFIX))
            else {
                continue;
            };
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                continue;
            }
            if let Err(error) = Self::restore(&record, &root, game, names) {
                tracing::warn!(%error, "не удалось восстановить настройки прошлого запуска");
            }
        }
        Ok(())
    }

    fn restore(record: &Path, root: &Path, game: &Path, names: &[&str]) -> Result<(), CoreError> {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

        let pending: Self = serde_json::from_reader(safety::read_private(record)?)
            .map_err(|error| CoreError::Launch(error.to_string()))?;
        if pending.game != game {
            return Ok(());
        }
        let pid = Pid::from_u32(pending.pid);
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing(),
        );
        if system.process(pid).is_some() {
            return Ok(());
        }
        // Only restore names validated against the current signed manifest.
        for &name in names {
            let Some(original) = pending.originals.get(name) else {
                continue;
            };
            let pref = Preference {
                path: root.join(name),
                target: game.join(name),
                original: original.map(blake3::Hash::from_bytes),
            };
            safety::check_parents(root, &pref.path, false)?;
            pref.finish_or_warn();
        }
        safety::remove_file(record)?;
        Ok(())
    }
}

impl Preference {
    fn fingerprint(file: &Path) -> Result<Option<blake3::Hash>, CoreError> {
        if safety::regular_metadata(file)?.is_none() {
            return Ok(None);
        }
        let mut hash = blake3::Hasher::new();
        hash.update_reader(safety::read_file(file)?)?;
        Ok(Some(hash.finalize()))
    }

    fn stage(path: PathBuf, target: PathBuf) -> Result<Self, CoreError> {
        let original = Self::fingerprint(&target)?;
        if original.is_some() {
            let mut input = safety::read_file(&target)?;
            std::io::copy(&mut input, &mut fs::File::create_new(&path)?)?;
            if Self::fingerprint(&path)? != original {
                return Err(CoreError::Launch(
                    "Настройки изменились при запуске. Повтори попытку.".into(),
                ));
            }
        }
        Ok(Self {
            path,
            target,
            original,
        })
    }

    fn finish_or_warn(&self) {
        if let Err(error) = self.finish() {
            tracing::warn!(%error, path = %self.path.display(), "копия настройки оставлена в папке игры");
        }
    }

    fn finish(&self) -> Result<(), CoreError> {
        let Some(current) = Self::fingerprint(&self.path)? else {
            return Ok(());
        };
        if Some(current) != self.original {
            let parent = self.target.parent().ok_or(CoreError::Untrusted)?;
            safety::create_root(parent)?;
            let mut source = safety::read_private(&self.path)?;
            let mut staged = tempfile::NamedTempFile::new_in(parent)?;
            std::io::copy(&mut source, &mut staged)?;
            staged.as_file().sync_all()?;
            if Self::fingerprint(staged.path())? != Some(current)
                || Self::fingerprint(&self.target)? != self.original
            {
                return Err(CoreError::Launch(
                    "Настройки изменены вне игры. Сохранены обе копии.".into(),
                ));
            }
            if self.original.is_some() {
                staged.persist(&self.target).map_err(|e| e.error)?;
            } else {
                staged
                    .persist_noclobber(&self.target)
                    .map_err(|e| e.error)?;
            }
        }
        safety::remove_file(&self.path)?;
        Ok(())
    }
}

#[cfg(unix)]
fn share_directory(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn share_directory(target: &Path, link: &Path) -> std::io::Result<()> {
    if std::os::windows::fs::symlink_dir(target, link).is_ok() {
        return Ok(());
    }
    // Standard user without the symlink privilege. The script is constant;
    // no path or project name is ever interpreted as a shell command.
    let system = std::env::var_os("SystemRoot")
        .ok_or_else(|| std::io::Error::other("SystemRoot missing"))?;
    let shell = Path::new(&system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let status = crate::process::command(shell)
        .env("UU_JUNCTION_PATH", link)
        .env("UU_JUNCTION_TARGET", target)
        .args(["-NonInteractive", "-NoProfile", "-Command",
               "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:UU_JUNCTION_PATH -Target $env:UU_JUNCTION_TARGET | Out-Null"])
        .status()?;
    if !status.success() || !same_file(link, target) {
        return Err(std::io::Error::other(
            "Не удалось подключить папку данных игры",
        ));
    }
    Ok(())
}

impl GameView {
    fn preferences_path(&self) -> PathBuf {
        self.root.with_extension(PREFERENCES_EXTENSION)
    }

    pub(crate) fn running(&mut self, pid: Option<u32>) {
        self.running = true;
        if let Some(pid) = pid {
            if let Err(error) = PendingPreferences::save(self, pid) {
                tracing::warn!(%error, "не удалось записать данные для восстановления настроек");
            }
        }
    }

    pub(crate) fn finished(mut self) {
        self.running = false;
    }

    pub(crate) fn prepare(
        profile: &Path,
        game: &Path,
        manifest: &Manifest,
        selection: &FeatureSelection,
    ) -> Result<Self, CoreError> {
        crate::manifest::validate(manifest)?;
        check_catalogue(manifest)?;
        let state = profile.join(".laminara");
        safety::create_root(&state)?;
        safety::create_root(game)?;
        let game = std::path::absolute(game)?;
        let draft = tempfile::Builder::new()
            .prefix(LAUNCH_PREFIX)
            .tempdir_in(&state)?;
        let mods = draft.path().join("mods");
        fs::create_dir(&mods)?;
        let mut files = Vec::new();
        for file in selected(manifest, selection) {
            let object = file.object.as_ref().ok_or(CoreError::Untrusted)?;
            let hash = object.hash.as_ref().ok_or(CoreError::Untrusted)?;
            let expected = hex::encode(&hash.value);
            let source = profile.join(catalogue_path(&file.path));
            safety::check_parents(profile, &source, false)?;
            let mut reader = safety::read_file(&source)?;
            let dest = draft.path().join(&file.path);
            let mut output = fs::File::create_new(&dest)?;
            std::io::copy(&mut reader, &mut output)?;
            drop(output);
            if !file_matches(&dest, hash.algo, &expected, Some(object.size))? {
                return Err(CoreError::Untrusted);
            }
            set_mode(&dest, 0o444);
            files.push((file.path.clone(), hash.algo, expected, object.size));
        }
        if files.is_empty() {
            return Err(CoreError::Untrusted);
        }
        let mut view = Self {
            root: std::path::absolute(draft.keep())?,
            running: false,
            preferences: vec![],
            links: vec![],
            mods: files,
        };
        // Only explicitly writable, top-level paths may be shared. Never walk
        // the user's game directory to construct the classpath or the mod list.
        let mut names = Vec::new();
        for entry in manifest
            .user_writable
            .iter()
            .map(String::as_str)
            .chain(["shaderpacks/"])
        {
            let name = entry.trim_end_matches('/');
            validate_manifest_path(name)?;
            if name.contains('/') || is_mod(name) || name.eq_ignore_ascii_case(CATALOGUE) {
                return Err(CoreError::Untrusted);
            }
            let target = game.join(name);
            let link = view.root.join(name);
            if view.links.iter().any(|(path, _)| path == &link) {
                continue;
            }
            if entry.ends_with('/') {
                safety::create_root(&target)?;
                share_directory(&target, &link)?;
                view.links.push((link, target));
            } else {
                names.push(name);
            }
        }
        PendingPreferences::recover(&state, &game, &names)?;
        for name in names {
            view.preferences
                .push(Preference::stage(view.root.join(name), game.join(name))?);
        }
        Ok(view)
    }

    pub(crate) fn route_classpath(&self, entries: &mut [String]) -> Result<(), CoreError> {
        for entry in entries {
            validate_manifest_path(entry)?;
            if is_mod(entry) {
                if !self.mods.iter().any(|(name, ..)| name == entry) {
                    return Err(CoreError::Untrusted);
                }
                *entry = self.root.join(&*entry).to_string_lossy().into_owned();
            }
        }
        Ok(())
    }
}

impl Drop for GameView {
    fn drop(&mut self) {
        if self.running {
            return;
        }
        if !fs::symlink_metadata(&self.root).is_ok_and(|m| m.is_dir() && !safety::is_link(&m)) {
            return;
        }
        // Never recursively delete a directory to which the game had access.
        // Preserve any changed or newly created file, including replacement links.
        for pref in &self.preferences {
            pref.finish_or_warn();
        }
        let _ = safety::remove_file(&self.preferences_path());
        for (link, target) in &self.links {
            if fs::symlink_metadata(link).is_ok_and(|m| safety::is_link(&m))
                && same_file(link, target)
            {
                #[cfg(windows)]
                let _ = fs::remove_dir(link);
                #[cfg(unix)]
                let _ = fs::remove_file(link);
            }
        }
        for (name, algo, hash, size) in &self.mods {
            let path = self.root.join(name);
            if safety::check_parents(&self.root, &path, false).is_ok()
                && file_matches(&path, *algo, hash, Some(*size)).unwrap_or(false)
            {
                let _ = safety::remove_file(&path);
            }
        }
        let _ = fs::remove_dir(self.root.join("mods"));
        if fs::remove_dir(&self.root).is_err() {
            tracing::warn!(path = %self.root.display(), "игра оставила новые файлы, каталог сохранён");
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::launch::{game_command, profile::LaunchProfile, LaunchInputs};
    use crate::proto::core::v1::{
        FeatureGroup, FeatureModel, FeatureOption, ObjectRef, SelectionType,
    };
    use ed25519_dalek::{Signer, SigningKey};
    use prost::Message;

    fn signed(cas: &Path) -> Manifest {
        signed_with_base(cas, b"official")
    }

    fn signed_with_base(cas: &Path, base: &[u8]) -> Manifest {
        let files = [("base", base), ("extra", b"approved".as_slice())]
            .into_iter()
            .map(|(name, bytes)| {
                let hash = Hash {
                    algo: HashAlgo::Blake3 as i32,
                    value: blake3::hash(bytes).as_bytes().to_vec(),
                };
                let object = cas.join(object_key(hash.algo, &hash.value).unwrap());
                fs::create_dir_all(object.parent().unwrap()).unwrap();
                if !object.exists() {
                    fs::write(&object, bytes).unwrap();
                    set_mode(&object, 0o444);
                }
                ManifestFile {
                    path: format!("mods/{name}.jar"),
                    object: Some(ObjectRef {
                        hash: Some(hash),
                        size: bytes.len() as u64,
                    }),
                    policy: FilePolicy::Enforced as i32,
                    ..Default::default()
                }
            })
            .collect();
        let manifest = Manifest {
            files,
            loader: "neoforge".into(),
            modpack: "AEF".into(),
            user_writable: vec!["config/".into(), "options.txt".into(), "saves/".into()],
            features: Some(FeatureModel {
                groups: vec![FeatureGroup {
                    id: "client".into(),
                    selection: SelectionType::Multi as i32,
                    options: vec![FeatureOption {
                        id: "extra".into(),
                        files: vec!["mods/extra.jar".into()],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }),
            ..Default::default()
        };
        let key = SigningKey::from_bytes(&[7; 32]);
        let canonical = manifest.encode_to_vec();
        let signature = key.sign(&canonical).to_bytes();
        crate::manifest::verify_and_decode(&[key.verifying_key()], &canonical, &signature)
            .unwrap()
            .manifest
    }

    async fn install(
        profile: &Path,
        cas: &Path,
        manifest: &Manifest,
        selection: &FeatureSelection,
    ) {
        let outcome = sync(
            SyncPlan {
                transport: &Transport::default(),
                base_url: "http://127.0.0.1:1",
                profile_dir: profile,
                state_dir: &profile.join(".laminara"),
                cas_dir: cas,
                manifest,
                selection,
                max_parallel: 1,
                cancel: CancellationToken::new(),
            },
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(outcome.downloaded, 0);
    }

    async fn probe(profile: &Path, view: &GameView, expected: &str) {
        let binary = profile.join("probe");
        fs::write(
            &binary,
            r#"#!/bin/sh
set -eu
while [ "$1" != "-cp" ]; do shift; done
test "$2" -ef mods/base.jar
while [ "$1" != "--gameDir" ]; do shift; done
test "$2" -ef .
for f in "$2"/mods/*.jar; do printf "%s\n" "${f##*/}"; done
"#,
        )
        .unwrap();
        set_mode(&binary, 0o700);
        let mut launch: LaunchProfile = serde_json::from_value(serde_json::json!({
            "mainClass":"test.Test","javaComponent":"java","javaMajor":21,
            "os":"linux","arch":"x64","platformKey":"linux","assetIndex":"1",
            "clientJar":"client.jar","classpath":["mods/base.jar"],"runtime":"test"
        }))
        .unwrap();
        view.route_classpath(&mut launch.classpath).unwrap();
        let mut command = game_command(&LaunchInputs {
            profile: &launch,
            profile_dir: profile,
            game_dir: &view.root,
            java_bin: &binary,
            natives_dir: &profile.join("natives"),
            yggdrasil_root: "http://127.0.0.1:1/",
            authlib_jar: &profile.join("authlib.jar"),
            prefetch_b64: "test",
            session: &crate::account::GameSession {
                uuid: "test".into(),
                name: "test".into(),
                access_token: "test".into(),
                client_token: "test".into(),
            },
            jvm_tuning: &[],
            extras: &crate::features::LaunchExtras::default(),
            client_version: "test",
        })
        .unwrap();
        let result = command.output().await.unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8(result.stdout).unwrap(), expected);
    }

    #[tokio::test]
    async fn aef_reopens_the_verified_catalogue_in_a_new_process() {
        const ROOT: &str = "LAMINARA_TEST_REOPEN_AEF";
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let profile = root.join("AEF");
            let manifest = signed(&root.join("fixture"));
            install(
                &profile,
                &root.join("empty-cache"),
                &manifest,
                &FeatureSelection::default(),
            )
            .await;
            assert_eq!(
                fs::read(profile.join(catalogue_path("mods/base.jar"))).unwrap(),
                b"official"
            );
            assert_eq!(
                fs::read(profile.join("mods/base.jar")).unwrap(),
                b"personal"
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("AEF");
        let cas = root.path().join("cas");
        install(&profile, &cas, &signed(&cas), &FeatureSelection::default()).await;
        fs::create_dir_all(profile.join("mods")).unwrap();
        fs::write(profile.join("mods/base.jar"), b"personal").unwrap();
        fs::remove_file(profile.join(".laminara").join(LEDGER_FILE)).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("aef_reopens_the_verified_catalogue_in_a_new_process")
            .env(ROOT, root.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(profile.join(".laminara").join(LEDGER_FILE).exists());
    }

    #[tokio::test]
    async fn isolated_game_uses_only_selected_catalogue_jars_and_repairs_modified_content() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("AEF");
        let cas = root.path().join("cas");
        let state = profile.join(".laminara");
        fs::create_dir_all(profile.join("mods")).unwrap();
        fs::create_dir_all(&state).unwrap();
        let manifest = signed(&cas);
        let selection = FeatureSelection::default();
        let mut manual = selection.clone();
        manual
            .selected
            .insert("client".into(), vec!["extra".into()]);

        // A legacy ledger claims a file that has since been replaced by the player.
        fs::write(profile.join("mods/base.jar"), b"personal").unwrap();
        fs::write(profile.join("mods/unlisted.jar"), b"unknown").unwrap();
        fs::write(profile.join("options.txt"), b"settings").unwrap();
        std::os::unix::fs::symlink("base.jar", profile.join("mods/other.jar")).unwrap();
        save_ledger(
            &state.join(LEDGER_FILE),
            &Ledger::from([(
                "mods/base.jar".into(),
                OwnedEntry {
                    class: FilePolicy::Enforced as i32,
                    object_hash: blake3::hash(b"former").to_hex().to_string(),
                    placement: Placement::Copy,
                    released: false,
                    size: 6,
                    algo: HashAlgo::Blake3 as i32,
                },
            )]),
        )
        .unwrap();
        assert!(verify_contents(&profile, &state).is_empty());
        assert!(discard_installed(&profile, &state, &cas, &["mods/base.jar".into()]).is_err());
        install(&profile, &cas, &manifest, &manual).await;
        let view = GameView::prepare(&profile, &profile, &manifest, &manual).unwrap();
        probe(&profile, &view, "base.jar\nextra.jar\n").await;
        assert_eq!(
            fs::read(view.root.join("mods/base.jar")).unwrap(),
            b"official"
        );
        assert_eq!(
            fs::read(view.root.join("options.txt")).unwrap(),
            b"settings"
        );
        fs::write(view.root.join("saves/world"), b"progress").unwrap();
        let mut cp = ["mods/base.jar".to_owned()];
        view.route_classpath(&mut cp).unwrap();
        assert_eq!(Path::new(&cp[0]), view.root.join("mods/base.jar"));
        assert!(view
            .route_classpath(&mut ["mods/unlisted.jar".into()])
            .is_err());
        assert!(view.route_classpath(&mut ["mods/*".into()]).is_err());
        let stale = view.root.join("mods/after-start.jar");
        fs::write(&stale, b"preserve").unwrap();
        drop(view);
        assert_eq!(fs::read(&stale).unwrap(), b"preserve");
        assert_eq!(fs::read(profile.join("saves/world")).unwrap(), b"progress");

        let installed = profile.join(catalogue_path("mods/base.jar"));
        set_mode(&installed, 0o644);
        fs::write(&installed, b"replaced").unwrap();
        set_mode(&installed, 0o444);
        assert!(GameView::prepare(&profile, &profile, &manifest, &manual).is_err());
        install(&profile, &cas, &manifest, &selection).await;
        let view = GameView::prepare(&profile, &profile, &manifest, &selection).unwrap();
        probe(&profile, &view, "base.jar\n").await;
        assert_eq!(fs::read(&installed).unwrap(), b"official");
        assert!(view
            .route_classpath(&mut ["mods/extra.jar".into()])
            .is_err());
        assert_eq!(
            fs::read(profile.join("mods/base.jar")).unwrap(),
            b"personal"
        );
        assert_eq!(
            fs::read(profile.join("mods/unlisted.jar")).unwrap(),
            b"unknown"
        );
        assert!(profile.join("mods/other.jar").is_symlink());
    }

    #[tokio::test]
    async fn renamed_settings_survive_exit_and_a_fresh_launch() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("AEF");
        let game = temp.path().join("separate game");
        let cas = temp.path().join("cache");
        let manifest = signed(&cas);
        let selection = FeatureSelection::default();
        install(&profile, &cas, &manifest, &selection).await;
        let mut first = GameView::prepare(&profile, &game, &manifest, &selection).unwrap();
        let old = first.root.clone();
        first.running(Some(std::process::id()));
        let record = first.preferences_path();
        assert!(record.is_file());
        fs::write(old.join("new"), b"fov:90").unwrap();
        fs::rename(old.join("new"), old.join("options.txt")).unwrap();
        fs::write(old.join("config/sound.toml"), b"ambient=false").unwrap();
        fs::write(old.join("saves/inventory"), b"items").unwrap();
        first.finished();
        assert!(!old.exists());
        assert!(!record.exists());
        let next = GameView::prepare(&profile, &game, &manifest, &selection).unwrap();
        assert_eq!(fs::read(next.root.join("options.txt")).unwrap(), b"fov:90");
        assert_eq!(
            fs::read(next.root.join("config/sound.toml")).unwrap(),
            b"ambient=false"
        );
        assert_eq!(
            fs::read(next.root.join("saves/inventory")).unwrap(),
            b"items"
        );
        fs::write(next.root.join("new"), b"fov:70").unwrap();
        fs::rename(next.root.join("new"), next.root.join("options.txt")).unwrap();
        next.finished();
        assert_eq!(fs::read(game.join("options.txt")).unwrap(), b"fov:70");
    }

    #[tokio::test]
    async fn narrator_choice_survives_launcher_exit_pack_update_and_preset_change() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("AEF");
        let cas = temp.path().join("cache");
        let manifest = signed(&cas);
        let mut selection = FeatureSelection::default();
        install(&profile, &cas, &manifest, &selection).await;
        let mut first = GameView::prepare(&profile, &profile, &manifest, &selection).unwrap();
        let root = first.root.clone();
        let record = first.preferences_path();
        let mut child = std::process::Command::new("sh")
            .current_dir(&root)
            .args(["-c", "cat > new && mv new options.txt"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        first.running(Some(child.id()));
        drop(first);

        // Minecraft can finish saving after the launcher has already closed.
        let options = "version:3955\nonboardAccessibility:false\nnarrator:0\nlang:ru_ru\n";
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), options.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(!profile.join("options.txt").exists());
        let manifest = signed_with_base(&cas, b"updated");
        selection
            .selected
            .insert("client".into(), vec!["extra".into()]);
        install(&profile, &cas, &manifest, &selection).await;
        let next = GameView::prepare(&profile, &profile, &manifest, &selection).unwrap();
        assert_eq!(
            fs::read(next.root.join("mods/base.jar")).unwrap(),
            b"updated"
        );
        assert!(next.root.join("mods/extra.jar").is_file());
        assert!(!record.exists());
        assert_eq!(
            fs::read_to_string(next.root.join("options.txt")).unwrap(),
            options
        );
        next.finished();
        assert_eq!(
            fs::read_to_string(profile.join("options.txt")).unwrap(),
            options
        );
    }

    #[tokio::test]
    async fn conflicts_and_a_running_game_are_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("AEF");
        let cas = temp.path().join("cache");
        let manifest = signed(&cas);
        let selection = FeatureSelection::default();
        install(&profile, &cas, &manifest, &selection).await;
        let original = profile.join("options.txt");
        fs::write(&original, b"initial").unwrap();
        let first = GameView::prepare(&profile, &profile, &manifest, &selection).unwrap();
        let updated = first.root.join("options.txt");
        fs::write(&updated, b"game").unwrap();
        fs::write(&original, b"changed outside").unwrap();
        first.finished();
        assert_eq!(fs::read(&updated).unwrap(), b"game");
        assert_eq!(fs::read(&original).unwrap(), b"changed outside");
        let mut next = GameView::prepare(&profile, &profile, &manifest, &selection).unwrap();
        next.running(Some(std::process::id()));
        let root = next.root.clone();
        let record = next.preferences_path();
        drop(next);
        fs::write(root.join("options.txt"), b"still playing").unwrap();
        let other = GameView::prepare(&profile, &profile, &manifest, &selection).unwrap();
        assert!(record.is_file());
        assert_eq!(
            fs::read(other.root.join("options.txt")).unwrap(),
            b"changed outside"
        );
        assert!(root.join("mods/base.jar").is_file());
        assert!(root.join("saves").is_dir());
        assert_eq!(
            fs::read(root.join("options.txt")).unwrap(),
            b"still playing"
        );
        assert_eq!(fs::read(updated).unwrap(), b"game");
    }

    #[tokio::test]
    async fn recovery_respects_external_edits_and_rejects_replaced_links() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("AEF");
        let game = temp.path().join("separate game");
        let cas = temp.path().join("cache");
        let mut manifest = signed(&cas);
        manifest
            .user_writable
            .extend(["servers.dat".into(), "optionsof.txt".into()]);
        let selection = FeatureSelection::default();
        install(&profile, &cas, &manifest, &selection).await;
        fs::create_dir(&game).unwrap();
        fs::write(game.join("options.txt"), "onboardAccessibility:true").unwrap();
        fs::write(game.join("servers.dat"), b"old").unwrap();
        let mut view = GameView::prepare(&profile, &game, &manifest, &selection).unwrap();
        let root = view.root.clone();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        view.running(Some(child.id()));
        drop(view);
        fs::write(root.join("options.txt"), "onboardAccessibility:false").unwrap();
        fs::write(root.join("servers.dat"), b"game").unwrap();
        fs::write(game.join("servers.dat"), b"external").unwrap();
        std::os::unix::fs::symlink(game.join("servers.dat"), root.join("optionsof.txt")).unwrap();
        child.wait().unwrap();

        let next = GameView::prepare(&profile, &game, &manifest, &selection).unwrap();
        assert_eq!(
            fs::read_to_string(next.root.join("options.txt")).unwrap(),
            "onboardAccessibility:false"
        );
        assert_eq!(
            fs::read(next.root.join("servers.dat")).unwrap(),
            b"external"
        );
        assert_eq!(fs::read(root.join("servers.dat")).unwrap(), b"game");
        assert!(!game.join("optionsof.txt").exists());
        assert!(root.join("optionsof.txt").is_symlink());
    }

    #[test]
    fn catalogue_rejects_non_enforced_mods_and_untrusted_output_paths() {
        let root = tempfile::tempdir().unwrap();
        let mut manifest = signed(root.path());
        manifest.files[0].policy = FilePolicy::UserWritable as i32;
        assert!(check_catalogue(&manifest).is_err());
        manifest.files[0].policy = FilePolicy::Enforced as i32;
        for path in [
            "mods/subdir/a.jar",
            ".universe-approved/mods/other.jar",
            "Mods/unchecked.jar",
        ] {
            manifest.files[0].path = path.into();
            assert!(check_catalogue(&manifest).is_err());
        }
    }

    #[tokio::test]
    async fn an_unmanaged_link_cannot_be_used_as_an_official_mod() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("AEF");
        let cas = root.path().join("cas");
        let manifest = signed(&cas);
        let selection = FeatureSelection::default();
        install(&profile, &cas, &manifest, &selection).await;
        let source = profile.join(catalogue_path("mods/base.jar"));
        let user = root.path().join("personal.jar");
        fs::write(&user, b"official").unwrap();
        fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink(&user, &source).unwrap();
        assert!(GameView::prepare(&profile, &profile, &manifest, &selection).is_err());
        assert_eq!(fs::read(user).unwrap(), b"official");
    }
}

#[cfg(all(test, windows))]
#[test]
fn shared_data_directory_on_windows_does_not_require_symlink_privileges() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("игрок & test");
    fs::create_dir(&data).unwrap();
    let link = dir.path().join("game folder");
    share_directory(&data, &link).unwrap();
    fs::write(link.join("settings"), b"saved").unwrap();
    fs::remove_dir(&link).unwrap();
    assert_eq!(fs::read(data.join("settings")).unwrap(), b"saved");
}
