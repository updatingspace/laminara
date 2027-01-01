use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use std::sync::Arc;

use futures::future::join_all;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use laminara_core::CoreError;
use laminara_core::features::FeatureSelection;
use laminara_core::gamelog::GameLine;
use laminara_core::identity::{
    DeviceSession, IdentityClient, IdentityError, IssuedSession, LoginIntent,
};
use laminara_core::launch::{JoinTarget, LAUNCH_PROFILE_NAME};
use laminara_core::proto::core::v1::FeatureModel;
use laminara_core::slp;
use laminara_core::sync::SyncProgress;

use crate::auth::{AuthStatus, Session};
use crate::console;
use crate::setup::{AppState, SyncJob};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InstallState {
    Installed,
    Outdated,
    Missing,
}

#[derive(Clone)]
pub struct BuildDto {
    pub name: String,
    pub minecraft: Option<String>,
    pub loader: Option<String>,
    pub install: InstallState,
    pub has_features: bool,
    pub available: bool,
    pub locked: bool,
    pub lock_reason: Option<String>,
    pub server_address: String,
}

pub enum SyncEvent {
    Started,
    Progress(SyncProgress),
    Finished,
}

pub async fn current_endpoint(state: &AppState) -> Option<String> {
    let statuses = state.core.probe_endpoints().await;
    let current = statuses
        .iter()
        .position(|status| status.is_current)
        .unwrap_or(0);
    statuses.into_iter().nth(current).map(|status| status.id)
}

const INVALID_CREDENTIALS: &str = "invalid credentials";

const LOGIN_SERVER_DOWN: &str = "Сервер входа сейчас недоступен. Попробуй позже";
const GAME_RUNNING: &str = "Сначала закрой игру";
const SIGN_IN_AGAIN: &str = "Сессия истекла. Подтверди вход заново.";
/// Invented accounts from the in-process service.
pub const DEMO: bool = cfg!(feature = "demo");

pub(crate) async fn refuse_while_playing(state: &AppState) -> Result<(), String> {
    if state.game.lock().await.is_some() {
        return Err(GAME_RUNNING.into());
    }
    Ok(())
}

fn player_message(error: &laminara_core::CoreError) -> String {
    use laminara_core::CoreError;
    match error {
        CoreError::App { code, .. } if code == "unauthenticated" => {
            "Сессия истекла. Подтверди вход заново".into()
        }
        CoreError::App { message, .. } => {
            for (sentinel, russian) in [
                (INVALID_CREDENTIALS, "Неверный логин или пароль"),
                (
                    "too many attempts",
                    "Слишком много попыток. Подожди несколько минут",
                ),
                ("session expired", "Сессия истекла. Подтверди вход заново"),
                ("broken pipe", LOGIN_SERVER_DOWN),
                ("connection reset", LOGIN_SERVER_DOWN),
                ("connection refused", LOGIN_SERVER_DOWN),
                ("i/o timeout", LOGIN_SERVER_DOWN),
            ] {
                if message.to_lowercase().contains(sentinel) {
                    return russian.into();
                }
            }
            if message.trim().is_empty() {
                return "Не удалось выполнить запрос. Попробуй ещё раз".into();
            }
            message.clone()
        }
        CoreError::NoEndpoint | CoreError::Transport(_) => {
            "Сервер не отвечает. Проверь подключение к интернету".into()
        }
        CoreError::Untrusted => "Подпись сборки не совпала — скачай лаунчер заново".into(),
        CoreError::Sync(_) => "Не удалось установить сборку. Что именно — в логе лаунчера".into(),
        CoreError::Launch(_) => "Не удалось запустить игру. Что именно — в логе лаунчера".into(),
        CoreError::Config(_) | CoreError::Io(_) => {
            "Ошибка на этом компьютере. Что именно — в логе лаунчера".into()
        }
        CoreError::Cancelled => "Загрузка отменена".into(),
    }
}

#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub retry: bool,
}

impl Failure {
    fn retryable(message: String) -> Self {
        Failure {
            message,
            retry: true,
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure {
            message,
            retry: false,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Failure::from(message.to_string())
    }
}

pub(crate) fn player_error(context: &str, error: laminara_core::CoreError) -> String {
    tracing::error!("{context}: {error}");
    player_message(&error)
}

fn now_unix_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or_default()
}

/// Called only on a user action, opening a session or running a game. No RPC
/// waits on this request, and its failure never changes the active login.
pub fn record_activity(state: &AppState) {
    let Some(identity) = state.identity.clone().filter(|_| !DEMO) else {
        return;
    };
    let Some(access) = state.auth.activity_access(Instant::now(), now_unix_nanos()) else {
        return;
    };
    crate::runtime::get().spawn(async move {
        if let Err(error) = identity.record_activity(&access).await {
            tracing::debug!(%error, "активность лаунчера не подтверждена");
        }
    });
}

const TOKEN_REFRESH_LEAD: i64 = 60_000_000_000;
const FIRST_RETRY_PAUSE: Duration = Duration::from_secs(5);
const LONGEST_RETRY_PAUSE: Duration = Duration::from_secs(120);

/// Timers stand still while the computer sleeps, so a token may be over long
/// before the keeper wakes up. The caller holds the account operation.
async fn renew_if_stale(state: &AppState) -> Result<(), CoreError> {
    let stale = state
        .auth
        .access_expiry()
        .is_some_and(|expiry| expiry - now_unix_nanos() <= TOKEN_REFRESH_LEAD);
    if stale && !DEMO {
        renew(state).await
    } else {
        Ok(())
    }
}

async fn renew(state: &AppState) -> Result<(), CoreError> {
    let Some((endpoint_id, uuid, _)) = state.auth.identity() else {
        return Ok(());
    };
    let Some(refresh) = state
        .auth
        .try_load_refresh(&endpoint_id, &uuid)
        .await
        .map_err(CoreError::Io)?
    else {
        return Err(CoreError::App {
            code: "unauthenticated".into(),
            message: "no stored login".into(),
        });
    };
    let tokens = state.core.refresh(&refresh).await?;
    state
        .auth
        .keep_refresh(&endpoint_id, &uuid, &tokens.refresh)
        .await;
    state
        .auth
        .update_access(tokens.access, tokens.access_expires_unix_nanos);
    Ok(())
}

fn retryable_renewal(error: &CoreError) -> bool {
    error.server_unreachable() || matches!(error, CoreError::Io(_))
}

/// The keeper must still see the failure and back off. Foreground requests
/// may use the remaining lifetime of an access token during a brief outage.
async fn renew_for_request(state: &AppState) -> Result<(), CoreError> {
    match renew_if_stale(state).await {
        Err(error)
            if retryable_renewal(&error)
                && state
                    .auth
                    .access_expiry()
                    .is_some_and(|expiry| expiry > now_unix_nanos()) =>
        {
            tracing::warn!(%error, "продление отложено, текущий вход ещё действует");
            Ok(())
        }
        result => result,
    }
}

/// The access token for a protected call, renewed first when it is about to end.
pub(crate) async fn fresh_access(state: &AppState) -> Result<Option<String>, CoreError> {
    let _operation = state.auth.operation.lock().await;
    renew_for_request(state).await?;
    Ok(state.auth.access())
}

pub(crate) fn spawn_token_keeper(state: Arc<AppState>, generation: u64) {
    tokio::spawn(async move {
        let mut retry_pause = Duration::ZERO;
        let mut failures = 0u32;
        let mut save_attempts = 0u32;
        loop {
            let wait = {
                if state.auth.generation() != generation {
                    return;
                }
                let Some(expiry) = state.auth.access_expiry() else {
                    return;
                };
                (expiry - now_unix_nanos() - TOKEN_REFRESH_LEAD).max(1_000_000_000) as u64
            };
            let mut delay = if retry_pause.is_zero() {
                Duration::from_nanos(wait)
            } else {
                retry_pause
            };
            let save_requested = state.auth.save_requested.notified();
            // Storage retries do not rotate a valid token or count as player activity.
            if state.auth.needs_secret_save() && retry_pause.is_zero() {
                save_attempts = save_attempts.saturating_add(1);
                delay = delay.min(laminara_core::backoff::pause(
                    save_attempts,
                    FIRST_RETRY_PAUSE,
                    LONGEST_RETRY_PAUSE,
                ));
            } else {
                save_attempts = 0;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {},
                _ = save_requested => continue,
            }

            let _operation = state.auth.operation.lock().await;
            if state.auth.generation() != generation {
                return;
            }
            if state.auth.needs_secret_save() {
                state.auth.retry_secret_save().await;
            }
            match renew_if_stale(&state).await {
                Ok(()) => {
                    retry_pause = Duration::ZERO;
                    failures = 0;
                }
                Err(e) if retryable_renewal(&e) => {
                    failures += 1;
                    retry_pause = laminara_core::backoff::pause(
                        failures,
                        FIRST_RETRY_PAUSE,
                        LONGEST_RETRY_PAUSE,
                    );
                    tracing::warn!("вход не продлился, повтор через {retry_pause:?}: {e}");
                }
                Err(e) => {
                    tracing::warn!("token keeper stopping: {e}");
                    return;
                }
            }
        }
    });
}

pub async fn begin_login(
    state: &AppState,
    identity: &IdentityClient,
    intent: LoginIntent,
) -> Result<DeviceSession, IdentityError> {
    let id = state.core.installation_id().map_err(|error| {
        tracing::warn!(%error, "не удалось прочитать идентификатор установки");
        IdentityError::Unavailable("installation identifier unavailable".into())
    })?;
    if intent == LoginIntent::Owner {
        return identity.begin_owner_login(&id).await;
    }
    if intent == LoginIntent::SignIn {
        return identity.begin_on_installation(&id, None).await;
    }
    // Keep the bearer valid until the server has bound this request.
    let _operation = state.auth.operation.lock().await;
    renew_for_request(state)
        .await
        .map_err(|error| match error {
            CoreError::App { code, .. } if code == "unauthenticated" => {
                IdentityError::LoginRequired
            }
            _ => IdentityError::Unavailable("refresh unavailable".into()),
        })?;
    let access = state.auth.access().ok_or(IdentityError::LoginRequired)?;
    identity.begin_on_installation(&id, Some(&access)).await
}

/// Takes the session the identity service issued after the browser confirmation.
/// The previous login stays active until every step has succeeded.
pub async fn adopt_session(
    state: &Arc<AppState>,
    issued: IssuedSession,
    intent: LoginIntent,
) -> Result<(), String> {
    let _operation = state.auth.operation.lock().await;
    save_session(state, issued, intent, false).await
}

/// Keep the old credentials and selection until the new pair has been saved.
/// The first identified profile request completes the switch on the server.
pub async fn switch_character(state: &Arc<AppState>, uuid: &str) -> Result<(), String> {
    let _operation = state.auth.operation.lock().await;
    crate::accounts::require_idle(state).await?;
    let identity = state.identity.as_ref().ok_or("Сервис входа недоступен.")?;
    let id = state
        .core
        .installation_id()
        .map_err(|_| "Не удалось определить устройство.")?;
    renew_for_request(state)
        .await
        .map_err(|error| player_error("switch character", error))?;
    let access = state.auth.access().ok_or("Подтверди вход в UpdSpace ID.")?;
    let issued = identity
        .switch_character(&access, &id, uuid)
        .await
        .map_err(|error| match error {
            IdentityError::LoginRequired => "Вход истёк. Войди в UpdSpace ID заново.",
            IdentityError::AccessChanged => {
                "Персонаж недоступен. Открой список персонажей ещё раз."
            }
            IdentityError::SlowDown => crate::service::SLOW_DOWN,
            _ => "Не удалось сменить персонажа. Проверь соединение и повтори попытку.",
        })?;
    let access = issued.launcher.access.clone();
    let result = save_session(state, issued, LoginIntent::AddAccount, true).await;
    if result.is_err() {
        let _ = identity.revoke(&access).await;
    }
    result
}

async fn save_session(
    state: &Arc<AppState>,
    issued: IssuedSession,
    intent: LoginIntent,
    switching: bool,
) -> Result<(), String> {
    crate::accounts::require_idle(state).await?;
    let uuid = issued.account.uuid.clone();
    let name = issued.account.nickname.clone();
    let active = state.auth.identity();
    let selected = state.core.config().selected_account.clone();
    if let Some((_, current, _)) = &active
        && selected
            .as_ref()
            .is_none_or(|account| &account.uuid != current)
    {
        return Err("Текущий персонаж изменился. Повтори вход.".into());
    }
    let endpoint_id = state
        .core
        .current_endpoint_id()
        .ok_or("Адрес игрового сервиса не настроен")?;
    let mut saved = state.core.saved_accounts();
    saved.retain(|account| account.endpoint_id == endpoint_id);
    let mut obsolete = crate::accounts::validate_login(
        selected.as_ref().filter(|_| active.is_some()),
        &saved,
        &issued.account,
        intent,
    )?;

    if switching && let Some((_, current, _)) = active {
        obsolete.push(current);
    }
    let change = crate::auth::CredentialChange::new(&state.core);
    state
        .core
        .restore_credentials((Some(issued.launcher.access.clone()), None));
    if !DEMO {
        state
            .core
            .report_machine()
            .await
            .map_err(|e| player_error("report machine", e))?;
    }
    let game = issued.game_session();
    state
        .auth
        .store_login(&endpoint_id, &issued.launcher.refresh, &game)
        .await
        .map_err(|error| not_saved("login", error))?;
    state
        .core
        .remember_replacing(
            laminara_core::config::SelectedAccount {
                owner_id: issued.account.owner_id.clone(),
                endpoint_id: endpoint_id.clone(),
                uuid: uuid.clone(),
                name: name.clone(),
            },
            &obsolete,
        )
        .map_err(|error| player_error("remember account", error))?;
    let generation = state.auth.set_session(Session {
        account: laminara_core::Account {
            uuid,
            name,
            endpoint_id: endpoint_id.clone(),
        },
        access: Zeroizing::new(issued.launcher.access),
        access_expires_unix_nanos: issued.launcher.expires_at_unix_ms.saturating_mul(1_000_000),
        game,
    });
    change.commit();
    for stale in obsolete {
        if state
            .auth
            .clear_account(&endpoint_id, &stale)
            .await
            .is_err()
        {
            tracing::warn!("could not clear a retired character's local credentials");
        }
    }
    *state.face.lock().await = None;
    console::lock(&state.game_log).begin("");
    if !DEMO {
        spawn_token_keeper(state.clone(), generation);
    }
    tracing::info!("signed in through the identity service");
    Ok(())
}

fn not_saved(what: &str, error: String) -> String {
    tracing::error!("{what} was not saved: {error}");
    "Не удалось сохранить вход в хранилище системы. Попробуй ещё раз.".into()
}

/// Accounts of the demonstration live in memory and have nothing to renew.
async fn restore_demo(
    state: &AppState,
    account: laminara_core::config::SelectedAccount,
) -> Result<AuthStatus, String> {
    let secrets = (
        state
            .auth
            .load_refresh(&account.endpoint_id, &account.uuid)
            .await,
        state
            .auth
            .load_game(&account.endpoint_id, &account.uuid)
            .await,
    );
    let (Some(refresh), Some((access_token, client_token))) = secrets else {
        return Err(SIGN_IN_AGAIN.into());
    };
    state
        .core
        .remember_account(account.clone())
        .map_err(|error| player_error("select account", error))?;
    state.auth.set_session(Session {
        access: Zeroizing::new(refresh.trim_end_matches("-r").to_string()),
        access_expires_unix_nanos: i64::MAX,
        game: laminara_core::account::GameSession {
            uuid: account.uuid.clone(),
            name: account.name.clone(),
            access_token,
            client_token,
        },
        account: laminara_core::Account {
            uuid: account.uuid,
            name: account.name,
            endpoint_id: account.endpoint_id,
        },
    });
    *state.face.lock().await = None;
    Ok(state.auth.status())
}

pub async fn restore_session(state: &Arc<AppState>) -> Result<AuthStatus, Failure> {
    let _operation = state.auth.operation.lock().await;
    if state.auth.status().signed_in {
        return Ok(state.auth.status());
    }
    let Some(account) = state.core.config().selected_account.clone() else {
        return Ok(state.auth.status());
    };
    restore_account(state, account, false).await
}

pub(crate) async fn restore_account(
    state: &Arc<AppState>,
    account: laminara_core::config::SelectedAccount,
    strict: bool,
) -> Result<AuthStatus, Failure> {
    if DEMO {
        return restore_demo(state, account).await.map_err(Failure::from);
    }
    let change = crate::auth::CredentialChange::new(&state.core);
    state.core.sign_out();
    let storage_error = |error: String| {
        tracing::warn!("login storage unavailable: {error}");
        Failure::retryable(
            "Не удалось прочитать вход. Проверь системное хранилище и повтори попытку.".into(),
        )
    };
    let Some((access, client)) = state
        .auth
        .try_load_game(&account.endpoint_id, &account.uuid)
        .await
        .map_err(storage_error)?
    else {
        return Err("Сохранённый вход недоступен. Подтверди вход заново.".into());
    };
    let Some(base) = state.core.base_url_for(&account.endpoint_id) else {
        return Err("Сервер сохранённого аккаунта больше не настроен".into());
    };

    let mut launcher_access = String::new();
    let mut launcher_access_expires = 0i64;
    if let Some(refresh) = state
        .auth
        .try_load_refresh(&account.endpoint_id, &account.uuid)
        .await
        .map_err(storage_error)?
    {
        match state.core.refresh(&refresh).await {
            Ok(tokens) => {
                state
                    .auth
                    .keep_refresh(&account.endpoint_id, &account.uuid, &tokens.refresh)
                    .await;
                launcher_access = tokens.access;
                launcher_access_expires = tokens.access_expires_unix_nanos;
            }
            Err(e) if !strict && e.server_unreachable() => {
                tracing::warn!("launcher session refresh unavailable: {e}")
            }
            Err(e) => return Err(player_error("launcher session refresh", e).into()),
        }
    }
    if strict && launcher_access.is_empty() {
        return Err("Сессия истекла. Подтверди вход заново.".into());
    }

    if let Err(e) = state.core.report_machine().await {
        if strict || !e.server_unreachable() {
            tracing::warn!("machine check failed during restore: {e:?}");
            return Err(player_error("restore machine", e).into());
        }
        tracing::warn!("сервер не ответил на проверку машины, вход сохраняю: {e}");
    }

    // Universe validates its bound game credential at launch. Refreshing via
    // Yggdrasil on every startup would rotate even a working pair.
    let restored = if state.identity.is_some() {
        Ok(laminara_core::account::GameSession {
            uuid: account.uuid.clone(),
            name: account.name.clone(),
            access_token: access.clone(),
            client_token: client.clone(),
        })
    } else {
        state.core.refresh_session(&base, &access, &client).await
    };
    match restored {
        Ok(session) => {
            if session.uuid != account.uuid {
                return Err("Сервер вернул другой аккаунт. Подтверди вход заново.".into());
            }
            tracing::info!("session restored for {}", session.name);
            if state.identity.is_none() {
                state
                    .auth
                    .store_game(
                        &account.endpoint_id,
                        &session.uuid,
                        &session.access_token,
                        &session.client_token,
                    )
                    .await
                    .map_err(|error| {
                        tracing::warn!("restored game token save failed: {error}");
                        "Не удалось сохранить игровой вход в хранилище системы".to_string()
                    })?;
            }
            state
                .core
                .remember_account(laminara_core::config::SelectedAccount {
                    owner_id: account.owner_id.clone(),
                    endpoint_id: account.endpoint_id.clone(),
                    uuid: session.uuid.clone(),
                    name: session.name.clone(),
                })
                .map_err(|error| player_error("select account", error))?;
            let generation = state.auth.set_session(Session {
                account: laminara_core::Account {
                    uuid: session.uuid.clone(),
                    name: session.name.clone(),
                    endpoint_id: account.endpoint_id.clone(),
                },
                access: Zeroizing::new(launcher_access),
                access_expires_unix_nanos: launcher_access_expires,
                game: session,
            });
            spawn_token_keeper(state.clone(), generation);
        }
        Err(e) if !strict && e.server_unreachable() => {
            tracing::warn!("сервер не отвечает, вход восстановлен из сохранённого: {e}");
            let generation = state.auth.set_session(Session {
                account: laminara_core::Account {
                    uuid: account.uuid.clone(),
                    name: account.name.clone(),
                    endpoint_id: account.endpoint_id.clone(),
                },
                access: Zeroizing::new(launcher_access),
                access_expires_unix_nanos: launcher_access_expires,
                game: laminara_core::account::GameSession {
                    uuid: account.uuid.clone(),
                    name: account.name.clone(),
                    access_token: access,
                    client_token: client,
                },
            });
            spawn_token_keeper(state.clone(), generation);
        }
        Err(e) => return Err(player_error("session restore", e).into()),
    }
    change.commit();
    *state.face.lock().await = None;
    console::lock(&state.game_log).begin("");
    Ok(state.auth.status())
}

pub async fn open_external(url: String) -> Result<(), String> {
    let lower = url.to_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err("only http and https links can be opened".into());
    }
    open_in_system(Opened::Link(&url)).map_err(|e| {
        tracing::error!("open external link: {e}");
        "Не удалось открыть ссылку в браузере".to_string()
    })
}

pub(crate) enum Opened<'a> {
    Link(&'a str),
    Folder(&'a Path),
}

pub(crate) fn open_in_system(target: Opened<'_>) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    let (program, prefix) = ("xdg-open", None::<&str>);
    #[cfg(target_os = "macos")]
    let (program, prefix) = ("/usr/bin/open", None::<&str>);
    #[cfg(target_os = "windows")]
    let (program, prefix) = match target {
        Opened::Link(_) => ("rundll32.exe", Some("url.dll,FileProtocolHandler")),
        Opened::Folder(_) => ("explorer.exe", None),
    };
    let argument: OsString = match target {
        Opened::Link(url) => url.into(),
        Opened::Folder(path) => path.into(),
    };

    laminara_core::process::async_command(program)
        .args(prefix)
        .arg(argument)
        .spawn()
        .map(|_| ())
}

pub async fn list_builds(state: &AppState) -> Result<Vec<BuildDto>, String> {
    let _operation = state.auth.operation.lock().await;
    let profiles = state
        .core
        .list_profiles()
        .await
        .map_err(|e| player_error("list profiles", e))?;
    let mine = laminara_core::platform::current();
    let build_dirs: Vec<PathBuf> = profiles
        .iter()
        .map(|profile| state.core.profile_dir(&profile.name))
        .collect();
    let installed: Vec<bool> = crate::auth::offload(move || {
        Ok(build_dirs
            .iter()
            .map(|dir| {
                dir.join(LAUNCH_PROFILE_NAME).exists()
                    && !laminara_core::sync::install_unfinished(&dir.join(".laminara"))
            })
            .collect())
    })
    .await?;

    Ok(profiles
        .into_iter()
        .zip(installed)
        .map(|(profile, installed)| BuildDto {
            name: profile.name,
            minecraft: if profile.minecraft_version.trim().is_empty() {
                None
            } else {
                Some(profile.minecraft_version)
            },
            loader: if profile.loader.trim().is_empty() {
                None
            } else {
                Some(profile.loader)
            },
            install: if installed {
                InstallState::Installed
            } else {
                InstallState::Missing
            },
            has_features: profile.has_features,
            available: profile.platforms.is_empty() || profile.platforms.contains(&(mine as i32)),
            locked: profile.locked,
            lock_reason: if profile.lock_reason.trim().is_empty() {
                None
            } else {
                Some(profile.lock_reason)
            },
            server_address: profile.server_address.trim().to_string(),
        })
        .collect())
}

pub async fn sync_profile(
    state: &AppState,
    profile: String,
    on_event: impl Fn(SyncEvent) + Send + Sync + 'static,
) -> Result<(), Failure> {
    let operation = state.auth.operation.lock().await;
    let cancel = CancellationToken::new();
    let _slot = claim_sync(state, &profile, &cancel)?;
    drop(operation);
    tracing::info!("sync started for {profile}");
    on_event(SyncEvent::Started);

    let on_event = Arc::new(on_event);
    match run_sync(state, &profile, on_event.clone(), cancel).await {
        Ok(outcome) => {
            tracing::info!(
                "sync finished for {profile}: downloaded={} linked={} skipped={} pruned={}",
                outcome.downloaded,
                outcome.linked,
                outcome.skipped,
                outcome.pruned
            );
            on_event(SyncEvent::Finished);
            Ok(())
        }
        Err(err) => {
            let failure = match err {
                CoreError::Cancelled => {
                    tracing::info!("sync of {profile} cancelled by the player");
                    Failure::from(player_message(&err))
                }
                err => {
                    tracing::error!("sync failed for {profile}: {err}");
                    sync_failure(&err)
                }
            };
            Err(failure)
        }
    }
}

fn sync_failure(error: &CoreError) -> Failure {
    if error.server_unreachable() {
        Failure::retryable(
            "Загрузка прервалась: сервер не отвечает или пропала связь. Нажми «Повторить», скачанное не потеряется"
                .into(),
        )
    } else {
        Failure::from(player_message(error))
    }
}

struct SyncSlot<'a> {
    state: &'a AppState,
    id: u64,
}

impl Drop for SyncSlot<'_> {
    fn drop(&mut self) {
        let mut slot = self
            .state
            .sync_job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref().is_some_and(|job| job.id == self.id) {
            *slot = None;
        }
    }
}

fn claim_sync<'a>(
    state: &'a AppState,
    build: &str,
    token: &CancellationToken,
) -> Result<SyncSlot<'a>, Failure> {
    let mut slot = state
        .sync_job
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(job) = slot.as_ref() {
        return Err(Failure::from(format!(
            "Уже идёт загрузка сборки «{}»",
            job.build
        )));
    }
    let id = state
        .sync_jobs_started
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *slot = Some(SyncJob {
        id,
        build: build.to_string(),
        token: token.clone(),
    });
    Ok(SyncSlot { state, id })
}

pub(crate) fn refuse_while_syncing(state: &AppState) -> Result<(), String> {
    let slot = state
        .sync_job
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match slot.as_ref() {
        Some(job) => Err(format!(
            "Идёт загрузка сборки «{}», дождись её конца",
            job.build
        )),
        None => Ok(()),
    }
}

async fn run_sync(
    state: &AppState,
    profile: &str,
    on_event: Arc<impl Fn(SyncEvent) + Send + Sync + 'static>,
    cancel: CancellationToken,
) -> Result<laminara_core::sync::SyncOutcome, laminara_core::CoreError> {
    let manifest = tokio::select! {
        _ = cancel.cancelled() => return Err(CoreError::Cancelled),
        manifest = state.core.verified_manifest(profile) => manifest?,
    };
    state
        .core
        .sync_profile(profile, &manifest, cancel, move |progress: SyncProgress| {
            on_event(SyncEvent::Progress(progress))
        })
        .await
}

pub async fn repair_build(state: &AppState, profile: String) -> Result<u64, String> {
    let _operation = state.auth.operation.lock().await;
    refuse_while_syncing(state)?;
    refuse_while_playing(state).await?;
    tracing::info!("checking every file of {profile}");
    let discarded = state
        .core
        .discard_broken(&profile, true)
        .await
        .map_err(|e| player_error(&format!("checking files of {profile}"), e))?;
    tracing::info!("{profile}: discarded {discarded} file(s) that no longer match the manifest");
    Ok(discarded)
}

pub fn cancel_sync(state: &AppState) {
    let slot = state
        .sync_job
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(job) = slot.as_ref() {
        job.token.cancel();
    }
}

/// What the chosen world adds to a start.
#[derive(Clone, Default)]
pub struct LaunchPlan {
    /// World to join at once and to return to from the in-game menu.
    pub target: Option<JoinTarget>,
    /// `None` leaves Iris alone: the build has no shader switch.
    pub shaders: Option<bool>,
    pub pack: Option<String>,
}

/// The caller holds the account operation lock and has refreshed launcher access.
pub(crate) async fn game_for_launch(
    state: &AppState,
) -> Result<laminara_core::account::GameSession, Failure> {
    let mut game = state.auth.game_session().ok_or(SIGN_IN_AGAIN)?;
    let Some(identity) = &state.identity else {
        return Ok(game);
    };
    let access = state
        .auth
        .access()
        .filter(|token| !token.is_empty())
        .ok_or(SIGN_IN_AGAIN)?;
    if state.auth.needs_game_save() {
        state.auth.retry_secret_save().await;
        if state.auth.needs_game_save() {
            return Err(Failure::retryable(
                "Не удалось сохранить вход на устройстве. Повтори запуск.".into(),
            ));
        }
    }
    let operation = state.auth.game_renewal_id(Instant::now());
    let mut result = identity.renew_game(&access, &game, &operation).await;
    if matches!(result, Err(IdentityError::Unavailable(_))) {
        // The server might have committed the rotation before losing the response.
        tokio::time::sleep(Duration::from_millis(300)).await;
        result = identity.renew_game(&access, &game, &operation).await;
    }
    match result {
        Ok(Some(token)) => {
            let (endpoint, _, _) = state.auth.identity().ok_or(SIGN_IN_AGAIN)?;
            game.access_token = token;
            state.auth.keep_rotated_game(&endpoint, &game)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "не удалось сохранить обновлённый игровой вход");
                    Failure::retryable("Не удалось сохранить вход на устройстве. Повтори запуск.".into())
                })?;
        }
        Ok(None) => state.auth.finish_game_renewal(&game),
        Err(IdentityError::LoginRequired) => return Err(SIGN_IN_AGAIN.into()),
        Err(IdentityError::AccessChanged) => return Err(
            "Игровой вход больше не действует. Выйди из UpdSpace ID на этом устройстве и войди снова.".into()
        ),
        Err(_) => {
            return Err(Failure::retryable("Не удалось проверить игровой вход. Повтори запуск.".into()));
        }
    }
    Ok(game)
}

pub async fn launch(
    state: &Arc<AppState>,
    profile: String,
    plan: LaunchPlan,
) -> Result<u64, Failure> {
    let _operation = state.auth.operation.lock().await;
    let mut running = state.game.lock().await;
    if running.is_some() {
        return Err("Игра уже запущена".into());
    }
    if !state.auth.status().signed_in {
        return Err(SIGN_IN_AGAIN.into());
    }
    let authlib = state.authlib_jar.clone();

    renew_for_request(state)
        .await
        .map_err(|e| player_error("renew before a start", e))?;
    state
        .core
        .report_machine()
        .await
        .map_err(|e| player_error("report machine", e))?;

    let broken = state
        .core
        .verify_before_launch(&profile)
        .await
        .map_err(|e| player_error(&format!("integrity check failed for {profile}"), e))?;
    if !broken.is_empty() {
        tracing::error!(
            "integrity check failed for {profile}: {} file(s), first: {:?}",
            broken.len(),
            broken.first()
        );
        let discarded = state
            .core
            .discard_broken(&profile, true)
            .await
            .map_err(|e| player_error(&format!("discarding broken files of {profile}"), e))?;
        tracing::info!("discarded {discarded} broken file(s) of {profile}");
        return Err(Failure::retryable(format!(
            "Файлы сборки повреждены ({}) и удалены. Нажми «Повторить», чтобы скачать их заново",
            broken.len()
        )));
    }
    if let Some(enabled) = plan.shaders {
        let game_dir = state.core.game_dir(&profile);
        let library = crate::universe::shaders::library(&state.data_dir);
        let prepared = crate::auth::offload(move || {
            crate::universe::shaders::prepare(&game_dir, &library, plan.pack.as_deref(), enabled)
                .map_err(|error| error.to_string())
        });
        if let Err(error) = prepared.await {
            tracing::warn!(%error, "настройка шейдеров не записалась, игра возьмёт прежнюю");
        }
    }
    let game_dir = state.core.game_dir(&profile);
    let profile_dir = state.core.profile_dir(&profile);
    let isolated = laminara_core::sync::approved::is_aef(&profile_dir);
    let selected = state
        .core
        .selected_mod(&profile, "mods/universe-dusk-0.1.0.jar");
    let early = crate::auth::offload(move || {
        let drawn = if isolated {
            crate::universe::early::prepare_isolated(&game_dir, &profile_dir, selected)
                .map_err(|error| format!("Не удалось настроить загрузку игры: {error}"))?
        } else {
            crate::universe::early::prepare(&game_dir).unwrap_or_else(|error| {
                tracing::warn!(%error, "экран загрузки не настроился, игра покажет обычный");
                false
            })
        };
        Ok(crate::universe::early::jvm_args(
            drawn,
            crate::universe::reduced::motion(),
        ))
    })
    .await?;
    renew_for_request(state)
        .await
        .map_err(|e| player_error("renew before a start", e))?;
    let game = game_for_launch(state).await?;
    crate::service::authorize(state, &profile).await?;
    tracing::info!("launching {profile}");

    let child = state
        .core
        .launch(
            &profile,
            &game,
            &authlib,
            env!("LAMINARA_VERSION"),
            plan.target.as_ref(),
            early,
        )
        .await
        .map_err(|e| player_error(&format!("launch failed for {profile}"), e))?;

    let game = console::watch(state.clone(), &profile, child);
    let session = game.session;
    *running = Some(game);
    drop(running);

    if state.core.game_console() {
        crate::ui::open_game_console();
    }
    Ok(session)
}

pub fn crash_preview(state: &AppState, session: u64) -> Option<Vec<GameLine>> {
    let log = console::lock(&state.game_log);
    (log.session() == session).then(|| preview_lines(&log))
}

fn preview_lines(log: &laminara_core::gamelog::GameLog) -> Vec<GameLine> {
    // Keep the full console local. Omit whole lines instead of guessing where a
    // possibly quoted value ends. The user can review the rest before copying.
    let mut lines = log.tail(40);
    for line in &mut lines {
        let lower = line.text.to_ascii_lowercase();
        let private = [
            "[chat]",
            "token",
            "authorization",
            "cookie",
            "bearer ",
            "password",
            "secret",
            "device_code",
            "user_code",
            "--username",
            "--uuid",
            "setting user:",
            "session id",
            "sessionid",
            "https://",
            "http://",
            "/users/",
            "/home/",
            r"\users\",
            "x-universe-admission",
        ];
        if private.iter().any(|needle| lower.contains(needle)) {
            line.text = "[Строка с личными данными скрыта]".into();
        }
    }
    let mut remaining = crate::setup::REPORT_LOG_BYTES;
    let mut keep = 0;
    for line in lines.iter().rev() {
        let Some(left) = remaining.checked_sub(line.text.len() + 1) else {
            break;
        };
        remaining = left;
        keep += 1;
    }
    lines.drain(..lines.len() - keep);
    lines
}

pub async fn send_launcher_log(state: &AppState) -> Result<String, String> {
    let path = crate::logging::log_file(&state.log_dir);
    let log = crate::logging::tail(&path, crate::setup::REPORT_LOG_BYTES).map_err(|error| {
        tracing::warn!(%error, path = %path.display(), "журнал лаунчера не прочитался");
        "Журнал лаунчера не прочитался".to_string()
    })?;
    state
        .core
        .report_launcher_log(log)
        .await
        .map_err(|e| player_error("launcher log report", e))
}

pub async fn open_launcher_logs(state: &AppState) -> Result<(), String> {
    open_in_system(Opened::Folder(&state.log_dir)).map_err(|error| {
        tracing::error!(%error, "папка журнала лаунчера не открылась");
        "Не удалось открыть папку с журналом".to_string()
    })
}

pub async fn open_game_logs(state: &AppState) -> Result<(), String> {
    let build = console::lock(&state.game_log).build().to_string();
    if build.is_empty() {
        return Err("Игра ещё не запускалась".into());
    }
    let game_dir = state.core.game_dir(&build);
    let logs = game_dir.join("logs");
    let folder = if logs.is_dir() { logs } else { game_dir };
    open_in_system(Opened::Folder(&folder)).map_err(|error| {
        tracing::error!(%error, folder = %folder.display(), "папка журналов не открылась");
        "Не удалось открыть папку с журналами".to_string()
    })
}

pub async fn stop(state: &AppState) -> Result<(), String> {
    if let Some(game) = state.game.lock().await.as_ref() {
        game.token.cancel();
    }
    Ok(())
}

pub async fn collect_garbage(state: &AppState) -> Result<u64, String> {
    refuse_while_syncing(state)?;
    let removed = state
        .core
        .collect_garbage()
        .await
        .map_err(|e| player_error("collect garbage", e))?;
    tracing::info!("cas gc removed {removed} object(s)");
    Ok(removed)
}

pub fn set_game_console(state: &AppState, enabled: bool) -> Result<(), String> {
    state
        .core
        .set_game_console(enabled)
        .map_err(|e| player_error("set game console", e))
}

pub async fn set_install_dir(state: &AppState, path: PathBuf) -> Result<(), String> {
    let _operation = state.auth.operation.lock().await;
    crate::accounts::require_idle(state).await?;
    state.core.set_install_dir(path).map_err(|error| {
        tracing::warn!(%error, "не удалось сменить папку игр");
        "Не удалось сохранить папку. Выбери папку с доступом на запись.".to_string()
    })
}

pub fn set_build_memory(state: &AppState, profile: &str, gib: u32) -> Result<(), String> {
    state
        .core
        .set_build_memory(profile, Some(gib.saturating_mul(1024)))
        .map_err(|e| player_error("set build memory", e))
}

pub struct BuildFeatures {
    pub model: Option<FeatureModel>,
    pub selection: FeatureSelection,
}

pub async fn build_features(state: &AppState, profile: String) -> Result<BuildFeatures, String> {
    let _operation = state.auth.operation.lock().await;
    let manifest = state
        .core
        .verified_manifest(&profile)
        .await
        .map_err(|e| player_error("verify manifest", e))?;
    Ok(BuildFeatures {
        model: manifest.manifest.features.clone(),
        selection: state.core.build_settings(&profile).feature_selection,
    })
}

#[derive(Clone, Copy, Default)]
pub struct ServerPlayers {
    pub online: i64,
}

pub struct PlayerCounts {
    pub per_build: HashMap<String, ServerPlayers>,
}

pub async fn player_counts(state: &AppState) -> Result<Option<PlayerCounts>, String> {
    if DEMO {
        return Ok(None);
    }
    let operation = state.auth.operation.lock().await;
    let profiles = state
        .core
        .list_profiles()
        .await
        .map_err(|e| player_error("list profiles", e))?;
    drop(operation);
    let with_address: Vec<(String, String)> = profiles
        .into_iter()
        .filter(|p| !p.server_address.trim().is_empty())
        .map(|p| (p.name, p.server_address.trim().to_string()))
        .collect();

    if with_address.is_empty() {
        return Ok(None);
    }

    let mut addresses: Vec<String> = with_address.iter().map(|(_, addr)| addr.clone()).collect();
    addresses.sort();
    addresses.dedup();

    let pinged = join_all(addresses.into_iter().map(|addr| async move {
        let status = slp::ping(&slp::split_address(&addr).0, slp::split_address(&addr).1).await;
        (addr, status)
    }))
    .await;

    let by_address: HashMap<String, ServerPlayers> = pinged
        .into_iter()
        .filter_map(|(addr, status)| status.map(|s| (addr, ServerPlayers { online: s.online })))
        .collect();

    if by_address.is_empty() {
        return Ok(None);
    }

    let mut per_build = HashMap::new();
    for (name, addr) in &with_address {
        if let Some(&players) = by_address.get(addr) {
            per_build.insert(name.clone(), players);
        }
    }
    Ok(Some(PlayerCounts { per_build }))
}

pub async fn report_crash(
    state: &AppState,
    build: String,
    build_version: String,
    loader: String,
    exit_code: i32,
    session: u64,
    preview: String,
) -> Result<String, String> {
    let _operation = state.auth.operation.lock().await;
    if console::lock(&state.game_log).session() != session {
        return Err("Журнал этой игры уже сменился новым запуском".into());
    }
    state
        .core
        .report_crash(build, build_version, loader, exit_code, preview)
        .await
        .map_err(|err| player_error("crash report", err))
}

#[cfg(test)]
mod crash_preview_tests {
    use super::*;
    use laminara_core::gamelog::{GameLog, Stream};

    #[test]
    fn crash_preview_is_a_bounded_snapshot_without_hidden_history() {
        let mut game = GameLog::default();
        game.begin("AEF");
        game.record(Stream::Out, "old line not shown".into());
        for idx in 0..40 {
            game.record(Stream::Err, format!("sample {idx}"))
        }
        let view = preview_lines(&game);
        game.record(Stream::Out, "new line after review".into());
        assert_eq!(view.len(), 40);
        assert_eq!(view.first().unwrap().text, "sample 0");
        assert_eq!(view.last().unwrap().text, "sample 39");
        for _ in 0..40 {
            game.record(Stream::Err, "ы".repeat(4096))
        }
        let bytes: usize = preview_lines(&game)
            .iter()
            .map(|line| line.text.len() + 1)
            .sum();
        assert!(bytes > 0 && bytes <= crate::setup::REPORT_LOG_BYTES);
    }

    #[test]
    fn crash_preview_omits_sensitive_lines_and_preserves_local_log() {
        let mut game = GameLog::default();
        game.begin("AEF");
        let examples = [
            "--AcCeSsToKeN hidden",
            "Cookie: hidden",
            "AUTHORIZATION: Bearer hidden",
            "[CHAT] hidden",
            "https://example.invalid/?code=hidden",
            "X-Universe-Admission: hidden",
            r"C:\Users\hidden\mods",
            "/Users/hidden/Library",
            "/home/hidden/config",
        ];
        for line in examples {
            game.record(Stream::Out, line.into())
        }
        game.record(
            Stream::Err,
            "java.lang.IllegalStateException at startup".into(),
        );
        let view = preview_lines(&game);
        assert!(view.iter().all(|line| !line.text.contains("hidden")));
        assert!(view.last().unwrap().text.contains("IllegalStateException"));
        assert!(game.tail_text(2048).contains(examples[0]));
    }
}
