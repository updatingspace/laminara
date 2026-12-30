//! The way to the main window. Every start asks for the signed release and the
//! current album first. Only this module can make a [`Ready`], and the main
//! window, the sign-in and the saved session are created from it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use laminara_core::album::AlbumTrouble;
use laminara_core::update::{self, Package, UpdateTrouble, Verdict, swap};

use crate::auth::offload;
use crate::diagnostics::{self, Outcome as ResultCode, Stage as Step};
use crate::setup::AppState;
use crate::universe::album::{self, Album, Progress};

pub const VERSION: &str = env!("UNIVERSE_RELEASE");
const UPDATED_TO: &str = "LAMINARA_UPDATED_TO";
const HANDOFF_CHANNEL: &str = "UNIVERSE_HANDOFF_CHANNEL";
const HANDOFF: &str = "UNIVERSE_HANDOFF";
/// How long the new version may take to show that it runs.
const FIRST_SIGN: Duration = Duration::from_secs(30);
/// Releases may change while one is being downloaded, but not forever.
const ROUNDS: usize = 4;

/// The application has passed the startup checks.
pub struct Ready(());

pub enum Outcome {
    Ready(Ready),
    /// The new version is running, this one has to leave.
    Replaced,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Trouble {
    #[error("{0}")]
    App(#[from] UpdateTrouble),
    #[error("{0}")]
    Media(#[from] AlbumTrouble),
    #[error("the album address is wrong: {0}")]
    MediaAddress(String),
    #[error("the update to {wanted} left the version at {VERSION}")]
    StillOld { wanted: String },
    #[error("the new version did not start: {0}")]
    NotStarted(String),
    #[error("another window is updating the launcher")]
    Busy,
    #[error("closed by the player")]
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    App,
    Media,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    Waiting,
    Checking,
    Loading {
        done: u64,
        total: Option<u64>,
        /// Number of the current file and of all files, for a set.
        file: Option<(usize, usize)>,
    },
    Verifying,
    Installing {
        version: String,
    },
    Restarting,
    Done {
        updated: bool,
    },
}

/// Lets the window close at any moment without leaving half an application.
#[derive(Default)]
pub struct Stop {
    wanted: AtomicBool,
    swap: Mutex<()>,
}

impl Stop {
    fn requested(&self) -> bool {
        self.wanted.load(Ordering::SeqCst)
    }

    fn hold(&self) -> MutexGuard<'_, ()> {
        self.swap.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for a replacement in progress and allows no other. The guard has
    /// to live until the process ends.
    pub fn close(&self) -> MutexGuard<'_, ()> {
        self.wanted.store(true, Ordering::SeqCst);
        self.hold()
    }
}

/// `first` is true once per process: a release that this very process was
/// started for, and still is not, must not be installed in a circle.
pub(crate) async fn run(
    state: &AppState,
    first: bool,
    stop: &Arc<Stop>,
    report: impl Fn(Part, Stage) + Send + Sync + 'static,
) -> Result<Outcome, Trouble> {
    let report = Arc::new(report);
    // Closed builds can only check for releases after sign-in, before play.
    if !crate::commands::DEMO && update::CHANNEL != "preview" {
        let expected = first.then(|| std::env::var(UPDATED_TO).ok()).flatten();
        let progress = report.clone();
        if application(state, expected, stop, move |part, stage| {
            progress(part, stage)
        })
        .await?
        {
            return Ok(Outcome::Replaced);
        }
    }
    report(
        Part::App,
        Stage::Done {
            updated: std::env::var(UPDATED_TO).as_deref() == Ok(VERSION),
        },
    );
    match media(state, report.as_ref()).await {
        Err(Trouble::Media(AlbumTrouble::Unreachable(_) | AlbumTrouble::Interrupted(_))) => {
            // Album::open can always use the images embedded in the binary.
            report(Part::Media, Stage::Done { updated: false });
        }
        other => other?,
    }
    if stop.requested() {
        return Err(Trouble::Closed);
    }
    Ok(Outcome::Ready(Ready(())))
}

fn storage(error: std::io::Error) -> UpdateTrouble {
    UpdateTrouble::Storage(error.to_string())
}

// Keep a separate marker per installed version and channel. A failed
// handover must not clear the obligation for the version we return to.
fn pending_file(dir: &Path) -> PathBuf {
    dir.join(format!("pending-update-{}-{VERSION}", update::CHANNEL))
}

fn release_policy(
    dir: &Path,
    result: Result<Verdict, UpdateTrouble>,
) -> Result<Option<Verdict>, UpdateTrouble> {
    let pending = pending_file(dir);
    match &result {
        Ok(Verdict::Current) => match std::fs::remove_file(pending) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(storage(error)),
        },
        Ok(Verdict::Newer(_))
        | Err(
            UpdateTrouble::NoPackage { .. }
            | UpdateTrouble::Managed { .. }
            | UpdateTrouble::Installer { .. },
        ) => {
            // The marker itself is the record, including after an interrupted write.
            match std::fs::File::create_new(pending) {
                Ok(file) => file.sync_all().map_err(storage)?,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(storage(error)),
            }
        }
        Err(error) => {
            let outage = match error {
                UpdateTrouble::Unreachable(why) => !why.starts_with("decode:"),
                UpdateTrouble::ServerFailed(why) => matches!(
                    why.strip_prefix("http ")
                        .and_then(|status| status.split_whitespace().next()),
                    Some("502" | "503" | "504")
                ),
                _ => false,
            };
            if outage && update::CHANNEL == "stable" && !pending.try_exists().map_err(storage)? {
                tracing::warn!("проверка версии недоступна, известных обновлений нет");
                return Ok(None);
            }
        }
    }
    result.map(Some)
}

/// True when the new version has taken over.
async fn application(
    state: &AppState,
    expected: Option<String>,
    stop: &Arc<Stop>,
    report: impl Fn(Part, Stage) + Send + Sync + 'static,
) -> Result<bool, Trouble> {
    for _ in 0..ROUNDS {
        report(Part::App, Stage::Checking);
        let lock = Lock::take(&state.data_dir)?;
        let package =
            match release_policy(&state.data_dir, state.core.check_release(VERSION).await)? {
                None | Some(Verdict::Current) => return Ok(false),
                Some(Verdict::Newer(package)) => package,
            };
        if expected.as_ref() == Some(&package.version) {
            return Err(Trouble::StillOld {
                wanted: package.version.clone(),
            });
        }
        tracing::info!(version = %package.version, "есть новая версия лаунчера");
        let loaded = state
            .core
            .download_release(&package, |done, total| {
                report(
                    Part::App,
                    Stage::Loading {
                        done,
                        total: Some(total).filter(|&total| total > 0),
                        file: None,
                    },
                );
            })
            .await;
        if let Err(error @ (UpdateTrouble::Interrupted(_) | UpdateTrouble::Storage(_))) = loaded {
            diagnostics::result(
                &state.data_dir,
                &package.version,
                Step::Update,
                update_code(&error),
            );
            return Err(error.into());
        }
        // The set may have changed on the server while it was on the way.
        report(Part::App, Stage::Verifying);
        match release_policy(&state.data_dir, state.core.check_release(VERSION).await)? {
            Some(Verdict::Newer(now)) if now.matches(&package) => {}
            _ => continue,
        }
        let version = package.version.clone();
        let file = loaded.inspect_err(|error| {
            diagnostics::result(&state.data_dir, &version, Step::Update, update_code(error));
        })?;
        let installed = install(
            *package,
            file,
            stop.clone(),
            state.data_dir.clone(),
            lock,
            report,
        )
        .await;
        let code = match &installed {
            Ok(()) => Some(ResultCode::Ok),
            Err(Trouble::Closed | Trouble::Busy) => None,
            Err(Trouble::App(error)) => Some(update_code(error)),
            Err(_) => Some(ResultCode::InstallError),
        };
        if let Some(code) = code {
            diagnostics::result(&state.data_dir, &version, Step::Update, code);
        }
        installed?;
        return Ok(true);
    }
    Err(UpdateTrouble::ServerFailed("the release changes all the time".into()).into())
}

pub(crate) async fn before_play(
    state: &AppState,
    stop: &Arc<Stop>,
    report: impl Fn(Stage) + Send + Sync + 'static,
) -> Result<bool, Trouble> {
    if crate::commands::DEMO {
        return Ok(false);
    }
    let expected = if update::CHANNEL == "preview" {
        crate::commands::fresh_access(state)
            .await
            .map_err(UpdateTrouble::from)?
            .filter(|token| !token.is_empty())
            .ok_or(UpdateTrouble::PreviewDenied)?;
        std::env::var(UPDATED_TO).ok()
    } else {
        None
    };
    let running = state.game.lock().await;
    if running.is_some() {
        return Err(Trouble::Busy);
    }
    application(state, expected, stop, move |_, stage| report(stage)).await
}

fn update_code(error: &UpdateTrouble) -> ResultCode {
    match error {
        UpdateTrouble::Interrupted(_)
        | UpdateTrouble::Unreachable(_)
        | UpdateTrouble::ServerFailed(_) => ResultCode::Network,
        UpdateTrouble::Storage(_) => ResultCode::Storage,
        UpdateTrouble::Damaged | UpdateTrouble::Untrusted | UpdateTrouble::WrongChannel(_) => {
            ResultCode::Verification
        }
        _ => ResultCode::InstallError,
    }
}

async fn install(
    package: Package,
    file: PathBuf,
    stop: Arc<Stop>,
    data_dir: PathBuf,
    lock: Lock,
    report: impl Fn(Part, Stage) + Send + Sync + 'static,
) -> Result<(), Trouble> {
    let staging = update::staging_dir(package.target()?);
    let (artifact, room) = (package.artifact.clone(), staging.clone());
    let staged = blocking(move || {
        update::stage_payload(&artifact, &file, &room).map_err(|error| match error {
            laminara_core::CoreError::Io(why) => UpdateTrouble::Storage(why).into(),
            other => UpdateTrouble::Install(other.to_string()).into(),
        })
    })
    .await?;
    report(
        Part::App,
        Stage::Installing {
            version: package.version.clone(),
        },
    );
    blocking(move || {
        // Closing the window must wait for either a confirmed handoff or a
        // restored executable. Do not leave an async cancellation point here.
        let _whole = stop.hold();
        if stop.requested() {
            return Err(Trouble::Closed);
        }
        swap::apply(&package.layout, &staged)
            .map_err(|error| UpdateTrouble::Install(error.to_string()))?;
        let _ = std::fs::remove_dir_all(staging);
        // The replacement needs its own update check before the main window.
        drop(lock);
        report(Part::App, Stage::Restarting);
        hand_over(&data_dir, &package, &stop)
    })
    .await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Trouble> + Send + 'static,
) -> Result<T, Trouble> {
    offload(move || Ok(work()))
        .await
        .unwrap_or_else(|error| Err(UpdateTrouble::Install(error).into()))
}

/// Starts the new version and leaves only after it shows a sign of life.
/// Otherwise the previous version returns to its place.
fn hand_over(data_dir: &Path, package: &Package, stop: &Stop) -> Result<(), Trouble> {
    let program = update::relaunch_target(&package.layout);
    let name = sign_name();
    let sign = sign_file(data_dir, &name);
    tracing::info!(version = %package.version, "запускаю новую версию");
    let mut command = laminara_core::process::command(&program);
    if diagnostics::enabled() {
        command.env(diagnostics::OBSERVED, "1");
    }
    let started = command
        .env(UPDATED_TO, &package.version)
        .env(HANDOFF, &name)
        .env(HANDOFF_CHANNEL, update::CHANNEL)
        .spawn();
    let mut child = match started {
        Ok(child) => child,
        Err(error) => {
            let failure = take_back(package, error.to_string());
            diagnostics::result(
                data_dir,
                &package.version,
                Step::Launch,
                ResultCode::StartupError,
            );
            return Err(failure);
        }
    };
    let since = Instant::now();
    let mut code = ResultCode::StartupError;
    let why = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                code = ResultCode::Crash;
                break format!("it ended with {status}");
            }
            Ok(None) => {}
            Err(error) => break error.to_string(),
        }
        match std::fs::read(&sign) {
            Ok(bytes) if bytes == package.version.as_bytes() => {
                let _ = std::fs::remove_file(&sign);
                diagnostics::result(data_dir, &package.version, Step::Launch, ResultCode::Ok);
                return Ok(());
            }
            // Older children create the file before writing the version.
            // A prefix can wait for completion but can never confirm the swap.
            Ok(bytes) if package.version.as_bytes().starts_with(&bytes) => {}
            Ok(_) => break "the application reported a different version".into(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => break error.to_string(),
        }
        if stop.requested() {
            break "the launcher closed before startup confirmation".into();
        }
        if since.elapsed() > FIRST_SIGN {
            code = ResultCode::Timeout;
            break "no sign of life".into();
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&sign);
    let failure = take_back(package, why);
    Err(if stop.requested() {
        Trouble::Closed
    } else {
        diagnostics::result(data_dir, &package.version, Step::Launch, code);
        failure
    })
}

fn take_back(package: &Package, why: String) -> Trouble {
    match swap::restore(&package.layout) {
        Ok(()) => tracing::warn!(%why, "новая версия не запустилась, вернула прежнюю"),
        Err(error) => tracing::error!(%why, %error, "прежняя версия не вернулась на место"),
    }
    Trouble::NotStarted(why)
}

fn sign_name() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_nanos())
        .unwrap_or_default();
    format!(
        "{}-{now}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    )
}

fn sign_file(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join(format!("started-{name}"))
}

// Older launchers send only the version. An ordinary launch has no handoff.
fn expected_build(version: Option<&str>, channel: Option<&str>) -> bool {
    version == Some(VERSION) && channel.is_none_or(|value| value == update::CHANNEL)
}

pub(crate) fn unexpected_replacement() -> bool {
    std::env::var_os(HANDOFF).is_some()
        && !expected_build(
            std::env::var(UPDATED_TO).ok().as_deref(),
            std::env::var(HANDOFF_CHANNEL).ok().as_deref(),
        )
}

/// Tells the version that started this one that the window system works.
pub(crate) fn announce(data_dir: &Path) {
    let Ok(name) = std::env::var(HANDOFF) else {
        return;
    };
    let plain = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-');
    if plain
        && let Err(error) =
            laminara_core::privatefile::write(&sign_file(data_dir, &name), VERSION.as_bytes())
    {
        tracing::warn!(%error, "прежняя версия не узнает о запуске новой");
    }
}

/// The main window is open: the version kept for a way back is not needed.
pub(crate) fn confirmed(_: &Ready) {
    swap::discard_backup(&update::detect());
}

async fn media(
    state: &AppState,
    report: &(impl Fn(Part, Stage) + Send + Sync),
) -> Result<(), Trouble> {
    if let Some(fault) = &state.album_fault {
        return Err(Trouble::MediaAddress(fault.clone()));
    }
    let mut updated = false;
    // Without an address the album of the package is the current one.
    if let Some(source) = &state.album {
        report(Part::Media, Stage::Checking);
        let current = Album::open(&state.data_dir);
        updated = album::refresh(source, &state.data_dir, &current, |progress| {
            report(
                Part::Media,
                match progress {
                    Progress::Loading {
                        done,
                        total,
                        file,
                        files,
                    } => Stage::Loading {
                        done,
                        total,
                        file: Some((file, files)),
                    },
                    Progress::Verifying => Stage::Verifying,
                },
            );
        })
        .await?
        .is_some();
    }
    report(Part::Media, Stage::Done { updated });
    Ok(())
}

/// One update at a time, also across two running copies.
struct Lock(#[allow(dead_code)] std::fs::File);

impl Lock {
    fn take(data_dir: &Path) -> Result<Self, Trouble> {
        let storage = |error: std::io::Error| UpdateTrouble::Storage(error.to_string());
        let file = std::fs::File::create(data_dir.join("update.lock")).map_err(storage)?;
        match file.try_lock() {
            Ok(()) => Ok(Lock(file)),
            Err(std::fs::TryLockError::WouldBlock) => Err(Trouble::Busy),
            Err(std::fs::TryLockError::Error(error)) => Err(storage(error).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_matches_the_version_and_channel_including_legacy_parents() {
        assert!(expected_build(Some(VERSION), None));
        assert!(expected_build(Some(VERSION), Some(update::CHANNEL)));
        assert!(!expected_build(Some(VERSION), Some("other")));
        assert!(!expected_build(Some("different"), None));
        assert!(!expected_build(None, None));
    }

    #[cfg(unix)]
    fn installed_script(dir: &Path, script: &str) -> Package {
        let target = dir.join("launcher");
        std::fs::write(&target, b"working").unwrap();
        let layout = update::InstallLayout::Portable { target };
        let staged = dir.join("next");
        std::fs::write(&staged, format!("#!/bin/sh\n{script}\n")).unwrap();
        swap::apply(&layout, &staged).unwrap();
        Package {
            version: "2.8.0".into(),
            artifact: Default::default(),
            layout,
        }
    }

    #[cfg(unix)]
    #[test]
    fn handoff_rejects_a_different_version_and_restores_the_launcher() {
        let root = tempfile::tempdir().unwrap();
        let package = installed_script(
            root.path(),
            r#"printf '2.7.9' > "${0%/*}/started-$UNIVERSE_HANDOFF"
exec /bin/sleep 2"#,
        );
        let result = hand_over(root.path(), &package, &Stop::default());
        assert!(matches!(result, Err(Trouble::NotStarted(_))));
        assert_eq!(
            std::fs::read(root.path().join("launcher")).unwrap(),
            b"working"
        );
        diagnostics::assert_launch(root.path(), &package.version, ResultCode::StartupError);
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            1 + usize::from(diagnostics::enabled())
        );
    }

    #[cfg(unix)]
    #[test]
    fn closing_during_handoff_restores_the_launcher() {
        let root = tempfile::tempdir().unwrap();
        let package = installed_script(root.path(), "exec /bin/sleep 2");
        let stop = Stop::default();
        stop.wanted.store(true, Ordering::SeqCst);
        let result = hand_over(root.path(), &package, &stop);
        assert_eq!(result, Err(Trouble::Closed));
        assert!(!root.path().join("launcher-diagnostics").exists());
        assert_eq!(
            std::fs::read(root.path().join("launcher")).unwrap(),
            b"working"
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_requires_the_expected_version_and_a_running_window() {
        let root = tempfile::tempdir().unwrap();
        let package = installed_script(
            root.path(),
            r#"sign="${0%/*}/started-$UNIVERSE_HANDOFF"
: > "$sign"
/bin/sleep 0.12
printf '2.' > "$sign"
/bin/sleep 0.12
printf '8.0' >> "$sign"
exec /bin/sleep 1"#,
        );
        hand_over(root.path(), &package, &Stop::default()).unwrap();
        assert_eq!(
            std::fs::read(root.path().join("launcher.old")).unwrap(),
            b"working"
        );
        diagnostics::assert_launch(root.path(), &package.version, ResultCode::Ok);
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            2 + usize::from(diagnostics::enabled())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_the_update_future_cannot_leave_a_failed_replacement() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().to_path_buf();
        let target = data.join("launcher");
        std::fs::write(&target, b"working").unwrap();
        let staging = update::staging_dir(&target);
        std::fs::create_dir(&staging).unwrap();
        let file = staging.join("download");
        std::fs::write(&file, b"#!/bin/sh\nexec /bin/sleep 2\n").unwrap();
        let package = Package {
            version: "2.8.0".into(),
            artifact: Default::default(),
            layout: update::InstallLayout::Portable {
                target: target.clone(),
            },
        };
        let lock = Lock::take(&data).unwrap();
        let stop = Arc::new(Stop::default());
        let (ready, wait) = tokio::sync::oneshot::channel();
        let signal = Mutex::new(Some(ready));
        let work = tokio::spawn(install(
            package,
            file,
            stop.clone(),
            data,
            lock,
            move |_, stage| {
                if matches!(stage, Stage::Restarting) {
                    signal.lock().unwrap().take().unwrap().send(()).unwrap();
                }
            },
        ));
        wait.await.unwrap();
        work.abort();
        let _closed = stop.close();
        assert_eq!(std::fs::read(target).unwrap(), b"working");
        assert!(Lock::take(root.path()).is_ok());
    }

    #[test]
    fn an_outage_only_allows_play_before_a_known_update() {
        let data = tempfile::tempdir().unwrap();
        let dir = data.path();
        let offline = || Err(UpdateTrouble::Unreachable("timeout".into()));
        let can_skip = update::CHANNEL == "stable";
        assert_eq!(matches!(release_policy(dir, offline()), Ok(None)), can_skip);
        let unavailable = Err(UpdateTrouble::ServerFailed(
            "http 503 Service Unavailable".into(),
        ));
        assert_eq!(
            matches!(release_policy(dir, unavailable), Ok(None)),
            can_skip
        );
        assert!(release_policy(dir, Err(UpdateTrouble::PreviewDenied)).is_err());
        assert!(release_policy(dir, Err(UpdateTrouble::ServerFailed("http 403".into()))).is_err());
        assert!(
            release_policy(
                dir,
                Err(UpdateTrouble::Unreachable("decode: malformed".into()))
            )
            .is_err()
        );
        assert!(release_policy(dir, Err(UpdateTrouble::Untrusted)).is_err());
        assert!(release_policy(dir, Err(UpdateTrouble::WrongChannel("preview".into()))).is_err());
        assert!(release_policy(dir, Err(UpdateTrouble::NotPublished)).is_err());
        let newer = Verdict::Newer(Box::new(Package {
            version: "99.0.0".into(),
            artifact: Default::default(),
            layout: update::InstallLayout::Managed {
                reason: "test".into(),
            },
        }));
        assert!(matches!(
            release_policy(dir, Ok(newer)),
            Ok(Some(Verdict::Newer(_)))
        ));
        // Reopening the directory simulates the next process after a failed download.
        let reopened = dir.canonicalize().unwrap();
        assert!(release_policy(&reopened, offline()).is_err());
        assert!(release_policy(&reopened, Err(UpdateTrouble::Damaged)).is_err());
        assert!(release_policy(&reopened, offline()).is_err());
        release_policy(&reopened, Ok(Verdict::Current)).unwrap();
        assert_eq!(matches!(release_policy(dir, offline()), Ok(None)), can_skip);
        let installer = UpdateTrouble::Installer {
            version: "99.0.0".into(),
        };
        assert!(release_policy(dir, Err(installer)).is_err());
        assert!(release_policy(dir, offline()).is_err());
    }

    #[test]
    fn a_second_copy_does_not_update_at_the_same_time() {
        let dir = tempfile::tempdir().unwrap();
        let first = Lock::take(dir.path()).unwrap();
        assert_eq!(Lock::take(dir.path()).err(), Some(Trouble::Busy));
        drop(first);
        assert!(Lock::take(dir.path()).is_ok());
    }

    #[test]
    fn closing_waits_for_a_replacement_and_forbids_the_next() {
        let stop = Arc::new(Stop::default());
        let held = stop.hold();
        let other = stop.clone();
        let closing = std::thread::spawn(move || {
            let _guard = other.close();
            Instant::now()
        });
        while !stop.requested() {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(30));
        let released = Instant::now();
        drop(held);
        assert!(closing.join().unwrap() >= released);
    }
}
