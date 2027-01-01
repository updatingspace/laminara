//! The boundary between the interface and everything outside of it: which worlds
//! this player has, the profile, statistics and the last check before a start.
//! The interface receives finished answers and never sees tokens or groups.

use std::path::PathBuf;
use std::sync::Arc;

use laminara_core::CoreError;
use laminara_core::identity::{
    Activity, Announcement, Character, IdentityClient, IdentityError, PortalProject, SkinOrigin,
};
use laminara_core::proto::core::v1::FeatureModel;
use laminara_core::skins;

use crate::accounts;
use crate::commands::{self, BuildDto, BuildFeatures, DEMO, Failure};
use crate::setup::AppState;
use crate::universe::rules::{DEFAULT_MEMORY, PLAIN_MEMORY};
use crate::universe::skin::{self, Skin};

#[derive(Clone, PartialEq)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub title: String,
    pub destination: String,
    pub description: String,
    pub about: String,
    pub build: Option<String>,
    pub online: Option<i64>,
    pub memory: Vec<u32>,
    pub announcement: Option<Announcement>,
}

pub struct Catalogue {
    pub builds: Vec<BuildDto>,
    pub projects: Vec<Project>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    SignInAgain,
    Unavailable(String),
}

impl Trouble {
    pub fn message(self) -> String {
        match self {
            Trouble::SignInAgain => LOGIN_OVER.into(),
            Trouble::Unavailable(message) => message,
        }
    }
}

const SERVICE_UNAVAILABLE: &str =
    "Не удалось получить ответ от Universe. Проверь соединение и повтори попытку.";
pub(crate) const SLOW_DOWN: &str = "Слишком много запросов. Подожди немного и повтори попытку.";

fn trouble(context: &str, error: IdentityError) -> Trouble {
    tracing::warn!(%error, "{context}");
    match error {
        IdentityError::LoginRequired => Trouble::SignInAgain,
        IdentityError::SlowDown => Trouble::Unavailable(SLOW_DOWN.into()),
        IdentityError::AccessChanged => {
            Trouble::Unavailable("Доступ изменился. Обнови список миров.".into())
        }
        _ => Trouble::Unavailable(SERVICE_UNAVAILABLE.into()),
    }
}

const LOGIN_OVER: &str = "Сессия истекла. Подтверди вход заново.";

async fn pass(state: &AppState) -> Result<(IdentityClient, String), Trouble> {
    let Some(identity) = state.identity.clone() else {
        return Err(Trouble::Unavailable(SERVICE_UNAVAILABLE.into()));
    };
    match commands::fresh_access(state).await {
        Ok(Some(access)) => Ok((identity, access)),
        Ok(None) => Err(Trouble::SignInAgain),
        Err(error) => {
            tracing::warn!(%error, "вход не продлился");
            Err(match error {
                CoreError::App { code, .. } if code == "unauthenticated" => Trouble::SignInAgain,
                CoreError::Io(_) => Trouble::Unavailable(
                    "Не удалось прочитать сохранённый вход на этом устройстве. Повтори попытку."
                        .into(),
                ),
                _ => Trouble::Unavailable(SERVICE_UNAVAILABLE.into()),
            })
        }
    }
}

fn from_portal(project: PortalProject, has_features: bool) -> Project {
    let or_name = |text: String| {
        if text.trim().is_empty() {
            project.name.clone()
        } else {
            text
        }
    };
    let usable = project.memory.len() == 1 || project.memory.len() == 4;
    Project {
        title: or_name(project.title),
        destination: or_name(project.destination),
        memory: if usable && project.memory.iter().all(|&amount| amount > 0) {
            project.memory
        } else {
            advised(has_features)
        },
        id: project.id,
        name: project.name,
        description: project.description,
        about: project.about,
        build: project.build.filter(|build| !build.trim().is_empty()),
        online: project.online.filter(|&online| online >= 0),
        announcement: project.announcement,
    }
}

fn advised(has_features: bool) -> Vec<u32> {
    if has_features {
        DEFAULT_MEMORY.to_vec()
    } else {
        PLAIN_MEMORY.to_vec()
    }
}

/// A world is offered when both the portal and the build server allow it. An
/// empty portal list means no worlds, never "show everything".
fn merge(portal: Vec<PortalProject>, builds: Vec<BuildDto>) -> Catalogue {
    let open: Vec<BuildDto> = builds.into_iter().filter(|build| !build.locked).collect();
    let mut kept = Vec::new();
    let mut projects: Vec<Project> = Vec::new();
    for project in portal {
        if projects.iter().any(|known| known.id == project.id) {
            continue;
        }
        if let Some(build) = open.iter().find(|build| build.name == project.id) {
            kept.push(build.clone());
            projects.push(from_portal(project, build.has_features));
        }
    }
    Catalogue {
        builds: kept,
        projects,
    }
}

async fn portal_projects(
    state: &AppState,
    identity: &IdentityClient,
    access: &str,
    generation: u64,
) -> Result<Vec<PortalProject>, Trouble> {
    let mut result = identity.projects(access).await;
    if matches!(result, Err(IdentityError::LoginRequired)) {
        // Rotation invalidates the previous access immediately, even for
        // requests already in flight. Wait for the keeper, then retry once
        // only if this same login now has a different token.
        let current = {
            let _operation = state.auth.operation.lock().await;
            if state.auth.generation() != generation {
                return Err(Trouble::Unavailable(SERVICE_UNAVAILABLE.into()));
            }
            state.auth.access()
        };
        if let Some(current) = current.filter(|token| token != access) {
            result = identity.projects(&current).await;
        }
    }
    result.map_err(|error| trouble("каталог миров", error))
}

pub async fn catalogue(state: &AppState) -> Result<Catalogue, Trouble> {
    let generation = state.auth.generation();
    let (identity, access) = pass(state).await?;
    let portal = portal_projects(state, &identity, &access, generation).await?;
    let builds = if DEMO {
        demo_builds(&portal)
    } else {
        commands::list_builds(state)
            .await
            .map_err(Trouble::Unavailable)?
    };
    Ok(merge(portal, builds))
}

fn demo_builds(projects: &[PortalProject]) -> Vec<BuildDto> {
    projects
        .iter()
        .map(|project| BuildDto {
            name: project.id.clone(),
            minecraft: None,
            loader: None,
            install: commands::InstallState::Installed,
            has_features: project.memory.len() > 1,
            available: true,
            locked: false,
            lock_reason: None,
            server_address: String::new(),
        })
        .collect()
}

/// Repeats the access check for this start. No answer means no start.
pub async fn authorize(state: &AppState, project: &str) -> Result<(), Failure> {
    let identity = state.identity.as_ref().ok_or(SERVICE_UNAVAILABLE)?;
    let access = state.auth.access().ok_or(LOGIN_OVER)?;
    let result = if DEMO {
        identity.authorize_launch(&access, project).await
    } else {
        let digest = state
            .core
            .synced_manifest(project)
            .ok_or("Сначала обнови файлы сборки")?;
        identity.authorize_verified(&access, project, &digest).await
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::warn!(%error, "разрешение на вход в мир не получено");
            Err(match error {
                IdentityError::LoginRequired => Failure::from(LOGIN_OVER),
                IdentityError::Conflict => Failure {
                    message: "Сборка обновилась. Повтори запуск, чтобы проверить новые файлы."
                        .into(),
                    retry: true,
                },
                IdentityError::AccessChanged => {
                    Failure::from("Этот мир больше недоступен. Список миров обновлён.")
                }
                other => Failure {
                    message: if other == IdentityError::SlowDown {
                        SLOW_DOWN.into()
                    } else {
                        SERVICE_UNAVAILABLE.into()
                    },
                    retry: true,
                },
            })
        }
    }
}

pub async fn features(state: &AppState, project: &str) -> Result<BuildFeatures, String> {
    if DEMO {
        return Ok(BuildFeatures {
            model: Some(demo_features()),
            selection: state.core.build_settings(project).feature_selection,
        });
    }
    commands::build_features(state, project.to_string()).await
}

fn demo_features() -> FeatureModel {
    use crate::universe::rules::{BALANCE, TOGGLES};
    use laminara_core::proto::core::v1::{FeatureGroup, FeatureOption, SelectionType};
    FeatureModel {
        groups: vec![FeatureGroup {
            id: "extra".into(),
            selection: SelectionType::Multi as i32,
            options: TOGGLES
                .iter()
                .enumerate()
                .map(|(index, (id, _))| FeatureOption {
                    id: id.to_string(),
                    files: vec![format!("mods/{id}.jar")],
                    default_enabled: BALANCE & (1 << index) != 0,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }],
    }
}

#[derive(Clone)]
pub struct Player {
    pub characters: Option<Vec<Character>>,
    pub device_hint: Option<String>,
    pub skin: Skin,
    pub slim: bool,
    pub revision: u64,
    /// Address of the licensed skin, only for a confirmed matching account.
    pub licensed: Option<(String, bool)>,
    /// The profile was read, so an edit has a revision to build on.
    pub known: bool,
}

impl Player {
    pub fn unknown(alternate: bool) -> Self {
        Player {
            characters: None,
            device_hint: None,
            skin: skin::stand_in(alternate),
            slim: false,
            revision: 0,
            licensed: None,
            known: false,
        }
    }
}

async fn texture(link: &str) -> Option<Skin> {
    match skins::from_service(link).await {
        Ok(bytes) => skin::decode(&bytes),
        Err(error) => {
            tracing::warn!(%error, "текстура скина не загрузилась");
            None
        }
    }
}

fn checked_characters(characters: Option<Vec<Character>>, current: &str) -> Option<Vec<Character>> {
    let list = characters?;
    if list.len() > 3
        || (!list.is_empty() && !list.iter().any(|entry| entry.uuid == current))
        || list.iter().enumerate().any(|(i, entry)| {
            uuid::Uuid::parse_str(&entry.uuid).is_err()
                || entry.nickname.is_empty()
                || list[..i].iter().any(|prior| prior.uuid == entry.uuid)
        })
    {
        return None;
    }
    Some(list)
}

pub async fn characters(state: &AppState) -> Option<Vec<Character>> {
    let (_, uuid, _) = state.auth.identity()?;
    let (identity, access) = pass(state).await.ok()?;
    let id = state.core.installation_id().ok()?;
    let profile = identity
        .player_on_installation(&access, &id, crate::preload::VERSION)
        .await
        .ok()?;
    checked_characters(profile.characters, &uuid)
}

pub async fn player(state: &AppState) -> Player {
    let Some((_, uuid, _)) = state.auth.identity() else {
        return Player::unknown(false);
    };
    let mut player = Player::unknown(false);
    if let Ok((identity, access)) = pass(state).await {
        let result = match state.core.installation_id() {
            Ok(id) => {
                identity
                    .player_on_installation(&access, &id, crate::preload::VERSION)
                    .await
            }
            Err(_) => identity.player(&access).await,
        };
        match result {
            Ok(found) => {
                player.device_hint = found.device_hint().map(|device| match found.login_hint() {
                    Some(login) => format!("{device} · Вход {login}"),
                    None => device.to_owned(),
                });
                player.licensed = found
                    .licensed()
                    .map(|(link, slim)| (link.to_string(), slim));
                player.characters = checked_characters(found.characters, &uuid);
                player.slim = found.slim;
                player.revision = found.revision;
                player.known = true;
                if let Some(link) = &found.skin_url
                    && let Some(skin) = texture(link).await
                {
                    player.skin = skin;
                    remember_face(state, &uuid, &player.skin);
                    return player;
                }
            }
            Err(error) => {
                trouble("профиль игрока", error);
            }
        }
    }
    if !DEMO
        && let Ok(Some(link)) = state.core.player_skin(&uuid).await
        && let Some(skin) = texture(&link).await
    {
        player.skin = skin;
        remember_face(state, &uuid, &player.skin);
    }
    player
}

fn face_file(state: &AppState, uuid: &str) -> Option<PathBuf> {
    let plain = (1..=64).contains(&uuid.len())
        && uuid
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    plain.then(|| state.data_dir.join("faces").join(format!("{uuid}.png")))
}

pub fn remember_face(state: &AppState, uuid: &str, skin: &Skin) {
    let Some(file) = face_file(state, uuid) else {
        return;
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    let saved = skin::face(skin)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .map_err(std::io::Error::other)
        .and_then(|()| crate::universe::prefs::write_whole(&file, bytes.get_ref()));
    if let Err(error) = saved {
        tracing::warn!(%error, "портрет аккаунта не сохранился");
    }
}

/// The portrait seen last time. The list opens without a request per account.
pub fn known_face(state: &AppState, uuid: &str) -> Option<image::RgbaImage> {
    let bytes = std::fs::read(face_file(state, uuid)?).ok()?;
    let picture = image::load_from_memory(&bytes).ok()?.to_rgba8();
    (picture.dimensions() == (8, 8)).then_some(picture)
}

pub async fn activity(state: &AppState, project: &str) -> Result<Option<Activity>, Trouble> {
    let (identity, access) = pass(state).await?;
    match identity.activity(&access, project).await {
        Err(IdentityError::AccessChanged) => Ok(None),
        Err(error) => {
            trouble("статистика", error);
            Err(Trouble::Unavailable("Статистика сейчас недоступна.".into()))
        }
        Ok(activity) => Ok(activity),
    }
}

pub enum SkinSource {
    Licence(String, bool),
    File(PathBuf),
    Link(String),
    Nickname(String),
}

impl SkinSource {
    pub fn origin(&self) -> SkinOrigin {
        match self {
            SkinSource::Licence(..) => SkinOrigin::Linked,
            SkinSource::File(_) => SkinOrigin::File,
            SkinSource::Link(_) => SkinOrigin::Https,
            SkinSource::Nickname(_) => SkinOrigin::Nickname,
        }
    }
}

/// Reads a skin for a preview. `Some(slim)` when the source names the model.
pub async fn read_skin(source: SkinSource) -> Result<(Skin, Option<bool>), String> {
    const BAD_FILE: &str = "Нужен PNG 64 × 64 или 64 × 32 до 1 МБ.";
    const BAD_LINK: &str = "Нужна прямая HTTPS-ссылка на доступный PNG. Можно загрузить файл.";
    const BAD_NAME: &str = "Скин не найден или сервис недоступен.";
    let failed = |message: &'static str| {
        move |error: CoreError| {
            tracing::info!(%error, "скин не загрузился");
            message.to_string()
        }
    };
    match source {
        SkinSource::File(path) => {
            let read = move || {
                use std::io::Read;
                let mut bytes = Vec::new();
                std::fs::File::open(path)
                    .and_then(|file| {
                        file.take(skins::SKIN_BYTES as u64 + 1)
                            .read_to_end(&mut bytes)
                    })
                    .map_err(|_| BAD_FILE.to_string())?;
                skin::decode(&bytes).ok_or_else(|| BAD_FILE.to_string())
            };
            Ok((crate::auth::offload(read).await?, None))
        }
        SkinSource::Link(link) => {
            let bytes = skins::from_link(&link).await.map_err(failed(BAD_LINK))?;
            Ok((skin::decode(&bytes).ok_or(BAD_LINK)?, None))
        }
        SkinSource::Licence(link, slim) => {
            let bytes = skins::from_service(&link).await.map_err(failed(BAD_NAME))?;
            Ok((skin::decode(&bytes).ok_or(BAD_NAME)?, Some(slim)))
        }
        SkinSource::Nickname(name) => {
            if !skins::is_nickname(&name) {
                return Err("Проверь ник в Minecraft.".into());
            }
            #[cfg(feature = "demo")]
            {
                crate::universe::mock::PEOPLE
                    .iter()
                    .position(|person| person.eq_ignore_ascii_case(&name))
                    .map(|person| (skin::stand_in(person == 1), Some(person == 1)))
                    .ok_or_else(|| "В демо доступны Lumi и Rowan.".to_string())
            }
            #[cfg(not(feature = "demo"))]
            {
                let (bytes, slim) = skins::from_nickname(&name)
                    .await
                    .map_err(failed(BAD_NAME))?;
                Ok((skin::decode(&bytes).ok_or(BAD_NAME)?, Some(slim)))
            }
        }
    }
}

pub enum SkinSaved {
    Done { revision: u64 },
    Conflict,
}

pub async fn save_skin(
    state: &AppState,
    skin: &Skin,
    slim: bool,
    origin: SkinOrigin,
    revision: u64,
) -> Result<SkinSaved, String> {
    let (identity, access) = pass(state).await.map_err(Trouble::message)?;
    let png = skin::encode(skin).ok_or("Не удалось подготовить картинку.")?;
    match identity
        .save_skin(&access, origin, slim, &png, revision)
        .await
    {
        Ok(saved) => {
            if let Some((_, uuid, _)) = state.auth.identity() {
                remember_face(state, &uuid, skin);
            }
            Ok(SkinSaved::Done {
                revision: saved.revision,
            })
        }
        Err(IdentityError::Conflict) => Ok(SkinSaved::Conflict),
        Err(IdentityError::Refused(why)) => {
            tracing::warn!(%why, "сервис не принял скин");
            Err("Сервис не принял эту картинку. Попробуй другую.".into())
        }
        Err(error) => Err(trouble("сохранение скина", error).message()),
    }
}

/// Sign out of this UpdSpace ID on this device only. Keep the active character
/// until last so a failed local write does not strand a partially signed-out UI.
pub async fn sign_out(state: &Arc<AppState>) -> Result<(), String> {
    let active = state.auth.status().uuid.ok_or("Вход уже завершён")?;
    let mut characters = accounts::visible(state);
    if !characters.iter().any(|character| character.uuid == active) {
        return Err("Не удалось определить текущего персонажа".into());
    }
    characters.sort_by_key(|character| character.uuid == active);
    for character in characters {
        sign_out_character(state, character.uuid).await?;
    }
    Ok(())
}

async fn sign_out_character(state: &Arc<AppState>, uuid: String) -> Result<(), String> {
    let current = state
        .auth
        .identity()
        .is_some_and(|(_, active, _)| active == uuid);
    let access = if current {
        commands::fresh_access(state).await.ok().flatten()
    } else {
        stored_access(state, &uuid).await
    };
    accounts::remove_account(state, uuid).await?;
    // The login is gone from this device already. A failed call leaves the
    // server copy to expire on its own.
    if let (Some(identity), Some(access)) = (&state.identity, access)
        && let Err(error) = identity.revoke(&access).await
    {
        tracing::warn!(%error, "сервис не подтвердил отзыв входа");
    }
    Ok(())
}

async fn stored_access(state: &AppState, uuid: &str) -> Option<String> {
    state.identity.as_ref()?;
    let _operation = state.auth.operation.lock().await;
    let account = accounts::visible(state)
        .into_iter()
        .find(|account| account.uuid == uuid)?;
    let refresh = state.auth.load_refresh(&account.endpoint_id, uuid).await?;
    if DEMO {
        return Some(refresh.trim_end_matches("-r").to_string());
    }
    // Renewing puts the token into the shared transport, so put ours back.
    let credentials = state.core.credentials();
    let renewed = state.core.refresh(&refresh).await;
    state.core.restore_credentials(credentials);
    renewed.ok().map(|tokens| tokens.access)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_login_challenge_asks_for_a_new_sign_in() {
        let unavailable = IdentityError::Unavailable("503".into());
        assert_eq!(
            trouble("catalogue", unavailable).message(),
            SERVICE_UNAVAILABLE
        );
        assert_eq!(
            trouble("catalogue", IdentityError::SlowDown).message(),
            SLOW_DOWN
        );
        assert_eq!(
            trouble("catalogue", IdentityError::LoginRequired),
            Trouble::SignInAgain
        );
    }

    fn test_state(dir: &tempfile::TempDir, url: &str) -> AppState {
        use laminara_core::{Core, paths::LaminaraPaths};

        let config = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1, "endpoints": [{"id":"main", "baseUrl":url}],
            "serverPublicKeyHex": "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "installDir": dir.path().join("game")
        })).unwrap();
        let paths = LaminaraPaths {
            config_dir: dir.path().join("config"),
            data_dir: dir.path().join("data"),
        };
        AppState {
            core: Core::new(paths, config).unwrap(),
            identity: Some(IdentityClient::new(url).unwrap()),
            auth: Default::default(),
            sync_job: Default::default(),
            sync_jobs_started: Default::default(),
            game: Default::default(),
            game_log: Default::default(),
            face: Default::default(),
            log_dir: dir.path().into(),
            data_dir: dir.path().into(),
            authlib_jar: Default::default(),
            album: None,
            album_fault: None,
            #[cfg(feature = "demo")]
            demo: crate::universe::mock::Service::start(),
        }
    }

    fn signed_in(state: &AppState, expiry: i64) -> u64 {
        use crate::auth::Session;
        use laminara_core::{account::GameSession, state::Account};
        state.auth.set_session(Session {
            account: Account {
                uuid: "id".into(),
                name: "Player".into(),
                endpoint_id: "main".into(),
            },
            access: zeroize::Zeroizing::new("old".into()),
            access_expires_unix_nanos: expiry,
            game: GameSession {
                uuid: "id".into(),
                name: "Player".into(),
                access_token: "game".into(),
                client_token: "client".into(),
            },
        })
    }

    #[cfg(not(feature = "demo"))]
    #[tokio::test]
    async fn owner_login_switches_both_ways_without_a_second_browser_request() {
        use laminara_core::identity::{IssuedSession, LoginIntent};
        use serde_json::{Value, json};
        const FIRST: &str = "00000000-0000-3000-8000-000000000001";
        const SECOND: &str = "00000000-0000-3000-8000-000000000002";
        let session = |uuid: &str, name: &str| {
            json!({
                "account":{"uuid":uuid,"nickname":name,"owner_id":"a".repeat(32),"active_uuids":[FIRST,SECOND]},
                "launcher":{"access":name,"refresh":name,"expires_at_unix_ms":4102444800000_i64},
                "game":{"access_token":name,"client_token":"game"}
            })
        };
        let initial: IssuedSession = serde_json::from_value(session(FIRST, "First")).unwrap();
        let url = crate::universe::mock::session_api(move |path, headers, body| {
            if path.ends_with("/GetChallenge") {
                return (200, vec![]);
            }
            let input: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(input["installation_id"].as_str().unwrap().len(), 32);
            let player = headers["authorization"].strip_prefix("Bearer ").unwrap();
            let reply = match path {
                "/v1/me/player" => json!({"nickname":player,"characters":[
                    {"uuid":FIRST,"nickname":"First"},{"uuid":SECOND,"nickname":"Second"}
                ]}),
                "/v1/me/switch" => {
                    let target = input["character_uuid"].as_str().unwrap();
                    let next = match (player, target) {
                        ("First", SECOND) => session(SECOND, "Second"),
                        ("Second", FIRST) => session(FIRST, "First"),
                        (_, "unavailable") => return (403, vec![]),
                        _ => panic!("wrong character"),
                    };
                    json!({"status":"approved","session":next})
                }
                _ => panic!("unexpected request: {path}"),
            };
            (200, reply.to_string().into_bytes())
        });
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(test_state(&dir, &url));
        commands::adopt_session(&state, initial, LoginIntent::Owner)
            .await
            .unwrap();
        for (uuid, name) in [(SECOND, "Second"), (FIRST, "First")] {
            let roster = characters(&state).await.unwrap();
            assert_eq!(roster.len(), 2);
            assert!(
                roster
                    .iter()
                    .any(|entry| entry.uuid == uuid && entry.nickname == name)
            );
            assert_eq!(state.core.saved_accounts().len(), 1);
            let before = state.auth.identity();
            assert!(
                commands::switch_character(&state, "unavailable")
                    .await
                    .is_err()
            );
            assert_eq!(state.auth.identity(), before);
            commands::switch_character(&state, uuid).await.unwrap();
            assert_eq!(state.auth.status().username.as_deref(), Some(name));
            assert_eq!(state.auth.game_session().unwrap().uuid, uuid);
            assert_eq!(
                state.core.config().selected_account.as_ref().unwrap().uuid,
                uuid
            );
            assert_eq!(state.core.saved_accounts().len(), 1);
        }
    }

    #[cfg(not(feature = "demo"))]
    #[tokio::test]
    async fn restored_player_shows_the_installation_and_login_from_the_cabinet() {
        let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let url = crate::universe::mock::session_api(move |path, headers, body| {
            assert_eq!(path, "/v1/me/player");
            assert_eq!(headers["authorization"], "Bearer old");
            sent.send(serde_json::from_slice::<serde_json::Value>(body).unwrap())
                .unwrap();
            (
                200,
                br#"{"nickname":"Player","device_label":"19ce40","login_label":"06ab19"}"#.to_vec(),
            )
        });
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir, &url);
        signed_in(&state, i64::MAX);
        let player = player(&state).await;
        assert_eq!(player.device_hint.as_deref(), Some("19ce40 · Вход 06ab19"));
        let body = seen.try_recv().unwrap();
        assert_eq!(
            body["installation_id"],
            state.core.installation_id().unwrap()
        );
        assert_eq!(body["version"], crate::preload::VERSION);
    }

    #[cfg(not(feature = "demo"))]
    #[tokio::test]
    async fn activity_is_rate_limited_per_login_and_an_outage_never_signs_out() {
        use std::time::{Duration, Instant};
        let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let url = crate::universe::mock::session_api(move |path, headers, body| {
            assert_eq!(path, "/v1/session/activity");
            assert_eq!(headers["authorization"], "Bearer old");
            assert!(body.is_empty());
            sent.send(()).unwrap();
            (503, vec![])
        });
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir, &url);
        let generation = signed_in(&state, i64::MAX);
        let start = Instant::now();
        commands::record_activity(&state);
        commands::record_activity(&state);
        tokio::time::timeout(Duration::from_secs(3), seen.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            state
                .auth
                .activity_access(start + Duration::from_secs(299), 1)
                .is_none()
        );
        assert_eq!(
            state
                .auth
                .activity_access(start + Duration::from_secs(301), 1)
                .as_deref(),
            Some("old")
        );
        assert_eq!(generation, state.auth.generation());
        assert_eq!(pass(&state).await.unwrap().1, "old");
        assert!(seen.try_recv().is_err());
        signed_in(&state, 0);
        assert!(state.auth.activity_access(start, 1).is_none());
        signed_in(&state, i64::MAX);
        assert!(state.auth.activity_access(start, 1).is_some());
    }

    #[cfg(not(feature = "demo"))]
    #[tokio::test]
    async fn game_rotation_survives_a_local_write_failure() {
        use crate::auth::{AuthManager, SecretFile, Vault};
        use std::{fs, time::Duration};
        let url = crate::universe::mock::session_api(|route, _, body| {
            assert_eq!(route, "/v1/session/game-renew");
            let request = serde_json::from_slice::<serde_json::Value>(body).unwrap();
            match request["access_token"].as_str().unwrap() {
                "game" => (200, serde_json::json!({
                    "access_token": "rotated", "client_token": "client", "expires_at_unix_ms": i64::MAX
                }).to_string().into_bytes()),
                "rotated" => (204, vec![]),
                _ => panic!("unexpected game credential"),
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logins.json");
        let open = || AuthManager::new(Vault::File(Arc::new(SecretFile::new(path.clone()))));
        let mut state = test_state(&dir, &url);
        state.auth = open();
        let state = Arc::new(state);
        state
            .auth
            .store_game("main", "id", "game", "client")
            .await
            .unwrap();
        state
            .auth
            .store_refresh("main", "id", "launcher")
            .await
            .unwrap();
        let generation = signed_in(&state, i64::MAX);
        commands::spawn_token_keeper(state.clone(), generation);
        tokio::task::yield_now().await;
        fs::rename(&path, path.with_extension("saved")).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(commands::game_for_launch(&state).await.unwrap_err().retry);
        assert_eq!(state.auth.game_session().unwrap().access_token, "rotated");
        assert_eq!(
            state.auth.load_game("main", "id").await.unwrap().0,
            "rotated"
        );
        assert!(state.auth.load_game("other", "id").await.is_none());
        fs::remove_dir(&path).unwrap();
        fs::rename(path.with_extension("saved"), &path).unwrap();
        let reopened = open();
        tokio::time::timeout(Duration::from_secs(8), async {
            while reopened.load_game("main", "id").await.unwrap().0 != "rotated" {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            reopened.load_refresh("main", "id").await.unwrap(),
            "launcher"
        );
        assert_eq!(
            commands::game_for_launch(&state)
                .await
                .ok()
                .unwrap()
                .access_token,
            "rotated"
        );
    }

    #[tokio::test]
    async fn game_pair_rotates_only_on_expiry_and_reuses_the_retry_id_after_an_outage() {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        let keys = Arc::new(Mutex::new(Vec::new()));
        let collected = keys.clone();
        let url = crate::universe::mock::session_api(move |path, headers, body| {
            assert_eq!(path, "/v1/session/game-renew");
            assert_eq!(headers["authorization"], "Bearer old");
            let key = uuid::Uuid::parse_str(&headers["idempotency-key"]).unwrap();
            assert_eq!(key.get_version_num(), 4);
            assert_eq!(key.to_string(), headers["idempotency-key"]);
            let mut keys = collected.lock().unwrap();
            keys.push(key);
            let expected = if keys.len() <= 4 { "game" } else { "rotated" };
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(body).unwrap(),
                serde_json::json!({
                    "access_token": expected, "client_token": "client"
                })
            );
            match keys.len() {
                1 => (204, vec![]),
                2 | 3 => (503, vec![]),
                4 => (200, serde_json::json!({
                    "access_token": "rotated", "client_token": "client", "expires_at_unix_ms": i64::MAX
                }).to_string().into_bytes()),
                5 => (403, vec![]),
                _ => (404, vec![]),
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir, &url);
        signed_in(&state, i64::MAX);
        let attempt = || commands::game_for_launch(&state);
        assert_eq!(attempt().await.ok().unwrap().access_token, "game");
        assert!(attempt().await.unwrap_err().retry);
        assert_eq!(state.auth.game_session().unwrap().access_token, "game");
        assert_eq!(attempt().await.ok().unwrap().access_token, "rotated");
        assert_eq!(state.auth.game_session().unwrap().access_token, "rotated");
        assert_eq!(
            state.auth.load_game("main", "id").await.unwrap(),
            ("rotated".into(), "client".into())
        );
        assert!(!attempt().await.unwrap_err().retry);
        assert!(attempt().await.unwrap_err().retry);
        let keys = keys.lock().unwrap();
        assert_ne!(keys[0], keys[1]);
        assert_eq!(keys[1], keys[2]);
        assert_eq!(keys[2], keys[3]);
        assert_ne!(keys[3], keys[4]);
        let later = Instant::now() + Duration::from_secs(121);
        assert_ne!(
            keys.last().unwrap().to_string(),
            state.auth.game_renewal_id(later)
        );
    }

    #[tokio::test]
    async fn signing_out_clears_only_the_current_id_and_never_switches_to_a_legacy_user() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = test_state(&dir, "http://127.0.0.1:1");
        state.identity = None;
        let state = Arc::new(state);
        let owner = Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        for (uuid, owner_id) in [
            ("old", None),
            ("foreign", Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")),
            ("second", owner),
            ("id", owner),
        ] {
            state
                .core
                .remember_account(laminara_core::config::SelectedAccount {
                    uuid: uuid.into(),
                    name: uuid.into(),
                    endpoint_id: "main".into(),
                    owner_id: owner_id.map(str::to_owned),
                })
                .unwrap();
            state.auth.store_refresh("main", uuid, uuid).await.unwrap();
        }
        signed_in(&state, i64::MAX);
        assert_eq!(accounts::visible(&state).len(), 2);
        assert!(
            accounts::switch_account(&state, "foreign".into())
                .await
                .is_err()
        );
        assert!(
            accounts::remove_account(&state, "old".into())
                .await
                .is_err()
        );
        sign_out(&state).await.unwrap();
        assert!(accounts::visible(&state).is_empty());
        assert!(!commands::restore_session(&state).await.unwrap().signed_in);
        assert!(state.core.config().selected_account.is_none());
        assert_eq!(state.core.saved_accounts().len(), 2);
        for id in ["old", "foreign"] {
            assert_eq!(
                state.auth.load_refresh("main", id).await.as_deref(),
                Some(id)
            );
        }
        for id in ["id", "second"] {
            assert!(state.auth.load_refresh("main", id).await.is_none());
        }
    }

    #[cfg(not(feature = "demo"))]
    #[tokio::test]
    async fn vault_outage_during_restore_keeps_the_rotated_login() {
        use crate::auth::{AuthManager, SecretFile, Vault};
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logins.json");
        let unavailable = path.clone();
        let url = crate::universe::mock::session_api(move |route, _, body| {
            assert!(route.ends_with("/Refresh"));
            assert_eq!(body, b"\x0a\x03one");
            // Simulate storage becoming unavailable after the server rotates the login.
            fs::rename(&unavailable, unavailable.with_extension("saved")).unwrap();
            fs::create_dir(&unavailable).unwrap();
            let response =
                b"\x0a\x14\x0a\x03new\x10\xff\xff\xff\xff\xff\xff\xff\xff\x7f\x1a\x03two";
            (200, response.to_vec())
        });
        let mut state = test_state(&dir, &url);
        state.auth = AuthManager::new(Vault::File(Arc::new(SecretFile::new(path.clone()))));
        let state = Arc::new(state);
        state
            .core
            .remember_account(laminara_core::config::SelectedAccount {
                endpoint_id: "main".into(),
                name: "Player".into(),
                uuid: "id".into(),
                owner_id: None,
            })
            .unwrap();
        state
            .auth
            .store_game("main", "id", "game", "client")
            .await
            .unwrap();
        state.auth.store_refresh("main", "id", "one").await.unwrap();
        let restored = commands::restore_session(&state).await.unwrap();
        assert!(restored.signed_in);
        assert_eq!(state.auth.access().as_deref(), Some("new"));
        fs::remove_dir(&path).unwrap();
        fs::rename(path.with_extension("saved"), &path).unwrap();
        assert_eq!(
            state
                .auth
                .try_load_refresh("main", "id")
                .await
                .unwrap()
                .as_deref(),
            Some("two")
        );
        assert_eq!(state.auth.game_session().unwrap().access_token, "game");
        // A fresh vault sees only disk state. The keeper must retry without a network call.
        let reopened = AuthManager::new(Vault::File(Arc::new(SecretFile::new(path))));
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while state.auth.needs_secret_save() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            reopened
                .try_load_refresh("main", "id")
                .await
                .unwrap()
                .as_deref(),
            Some("two")
        );
        assert_eq!(
            reopened.try_load_game("main", "id").await.unwrap(),
            Some(("game".into(), "client".into()))
        );
    }

    #[cfg(not(feature = "demo"))]
    #[tokio::test]
    async fn vault_read_failure_is_not_an_expired_login() {
        use crate::auth::{AuthManager, SecretFile, Vault};
        let dir = tempfile::tempdir().unwrap();
        let mut state = test_state(&dir, "http://127.0.0.1:1");
        state.auth = AuthManager::new(Vault::File(Arc::new(SecretFile::new(dir.path().into()))));
        state
            .core
            .remember_account(laminara_core::config::SelectedAccount {
                endpoint_id: "main".into(),
                name: "Player".into(),
                uuid: "id".into(),
                owner_id: None,
            })
            .unwrap();
        let state = Arc::new(state);
        let failure = commands::restore_session(&state).await.err().unwrap();
        assert!(failure.retry);
        assert!(failure.message.contains("хранилище"));
        assert!(!state.auth.status().signed_in);
        assert_eq!(state.core.saved_accounts().len(), 1);
    }

    #[cfg(not(feature = "demo"))]
    #[tokio::test]
    async fn vault_retry_does_not_restore_a_revoked_login() {
        let dir = tempfile::tempdir().unwrap();
        let url = crate::universe::mock::session_api(move |route, _, _| {
            assert!(route.ends_with("/Refresh"));
            (401, br#"{"code":"unauthenticated"}"#.to_vec())
        });
        let state = Arc::new(test_state(&dir, &url));
        state
            .core
            .remember_account(laminara_core::config::SelectedAccount {
                endpoint_id: "main".into(),
                name: "Player".into(),
                uuid: "id".into(),
                owner_id: None,
            })
            .unwrap();
        state
            .auth
            .store_game("main", "id", "game", "client")
            .await
            .unwrap();
        state.auth.store_refresh("main", "id", "one").await.unwrap();
        let failure = commands::restore_session(&state).await.err().unwrap();
        assert!(!failure.retry);
        assert!(
            failure.message.contains("Подтверди вход заново"),
            "{}",
            failure.message
        );
        assert!(!state.auth.status().signed_in);
        assert!(!state.auth.needs_secret_save());
    }

    #[cfg(not(feature = "demo"))]
    #[tokio::test]
    async fn an_open_launcher_recovers_after_a_refresh_outage() {
        use std::time::{SystemTime, UNIX_EPOCH};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let down = br#"{"code":"unavailable"}"#.as_slice();
            let revoked = br#"{"code":"unauthenticated"}"#.as_slice();
            // RefreshResponse with access="new", expiry=i64::MAX and refresh="two".
            let renewed = b"\x0a\x14\x0a\x03new\x10\xff\xff\xff\xff\xff\xff\xff\xff\x7f\x1a\x03two";
            for (status, token, body) in [
                (503, "one", down),
                (503, "one", down),
                (200, "one", renewed.as_slice()),
                (401, "old", revoked),
                (200, "new", br#"{"projects":[]}"#),
                (401, "two", revoked),
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let refresh = line.contains("/Refresh ");
                assert!(refresh || line.contains("/v1/me/projects "));
                let mut bearer = false;
                while line != "\r\n" {
                    line.clear();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    bearer |= line
                        .trim()
                        .eq_ignore_ascii_case(&format!("authorization: Bearer {token}"));
                }
                if refresh {
                    let mut request = [0; 5];
                    stream.read_exact(&mut request).await.unwrap();
                    assert_eq!(&request[2..], token.as_bytes());
                } else {
                    assert!(bearer);
                }
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.write_all(body).await.unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir, &url);
        state.auth.store_refresh("main", "id", "one").await.unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        let generation = signed_in(&state, now + 30_000_000_000);
        let during_grace = pass(&state).await.map(|(_, access)| access);
        state.auth.update_access("old".into(), 0);
        let expired = pass(&state).await.map(|(_, access)| access);
        assert_eq!(expired, Err(Trouble::Unavailable(SERVICE_UNAVAILABLE.into())));
        assert_eq!(during_grace.as_deref(), Ok("old"));
        let (first, second) = tokio::join!(pass(&state), pass(&state));
        let (identity, access) = first.unwrap();
        assert_eq!(access, "new");
        assert_eq!(second.unwrap().1, "new");
        assert_eq!(state.auth.generation(), generation);
        assert!(
            portal_projects(&state, &identity, "old", generation)
                .await
                .unwrap()
                .is_empty()
        );
        state.auth.update_access("new".into(), now + 30_000_000_000);
        assert!(matches!(pass(&state).await, Err(Trouble::SignInAgain)));
        server.await.unwrap();
    }

    fn build(name: &str, locked: bool) -> BuildDto {
        let mut build = demo_builds(&[portal(name)]).remove(0);
        build.locked = locked;
        build
    }

    fn portal(id: &str) -> PortalProject {
        serde_json::from_value(serde_json::json!({"id": id, "name": id.to_uppercase()})).unwrap()
    }

    fn ids(catalogue: &Catalogue) -> Vec<&str> {
        catalogue
            .projects
            .iter()
            .map(|project| project.id.as_str())
            .collect()
    }

    #[test]
    fn a_world_needs_consent_of_both_services() {
        let builds = || {
            vec![
                build("aef", false),
                build("vanilla", false),
                build("dev", true),
            ]
        };
        let both = merge(vec![portal("aef"), portal("dev"), portal("gone")], builds());
        assert_eq!(ids(&both), ["aef"]);
        assert_eq!(both.builds.len(), 1);
        assert!(merge(vec![], builds()).projects.is_empty());
    }

    #[test]
    fn missing_texts_and_odd_advice_get_safe_values() {
        let mut odd = portal("aef");
        odd.memory = vec![4, 5];
        odd.online = Some(-1);
        odd.build = Some(" ".into());
        let project = from_portal(odd, true);
        assert_eq!(project.memory, DEFAULT_MEMORY);
        assert_eq!(project.destination, "AEF");
        assert_eq!((project.online, project.build), (None, None));
    }
}
