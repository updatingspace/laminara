//! The boundary between the interface and everything outside of it: which worlds
//! this player has, the profile, statistics and the last check before a start.
//! The interface receives finished answers and never sees tokens or groups.

use std::path::PathBuf;
use std::sync::Arc;

use laminara_core::CoreError;
use laminara_core::identity::{
    Activity, Announcement, IdentityClient, IdentityError, PortalProject, SkinOrigin,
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

const ID_DOWN: &str = "UpdSpace ID сейчас не отвечает. Попробуй ещё раз.";

fn trouble(context: &str, error: IdentityError) -> Trouble {
    tracing::warn!(%error, "{context}");
    match error {
        IdentityError::LoginRequired => Trouble::SignInAgain,
        _ => Trouble::Unavailable(ID_DOWN.into()),
    }
}

const LOGIN_OVER: &str = "Сессия истекла. Подтверди вход заново.";

async fn pass(state: &AppState) -> Result<(IdentityClient, String), Trouble> {
    let Some(identity) = state.identity.clone() else {
        return Err(Trouble::Unavailable(ID_DOWN.into()));
    };
    match commands::fresh_access(state).await {
        Ok(Some(access)) => Ok((identity, access)),
        Ok(None) => Err(Trouble::SignInAgain),
        Err(error) => {
            tracing::warn!(%error, "вход не продлился");
            Err(if error.server_unreachable() {
                Trouble::Unavailable(ID_DOWN.into())
            } else {
                Trouble::SignInAgain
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

pub async fn catalogue(state: &AppState) -> Result<Catalogue, Trouble> {
    let (identity, access) = pass(state).await?;
    let portal = identity
        .projects(&access)
        .await
        .map_err(|error| trouble("каталог миров", error))?;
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
    let identity = state.identity.as_ref().ok_or(ID_DOWN)?;
    let access = state.auth.access().ok_or(LOGIN_OVER)?;
    let result = if DEMO {
        identity.authorize_launch(&access, project).await
    } else {
        let digest = state.core.synced_manifest(project)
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
                    message: "Сборка обновилась. Повтори запуск, чтобы проверить новые файлы.".into(),
                    retry: true,
                },
                IdentityError::AccessChanged => {
                    Failure::from("Этот мир больше недоступен. Список миров обновлён.")
                }
                _ => Failure {
                    message: ID_DOWN.into(),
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

pub async fn player(state: &AppState) -> Player {
    let Some((_, uuid, _)) = state.auth.identity() else {
        return Player::unknown(false);
    };
    let mut player = Player::unknown(false);
    if let Ok((identity, access)) = pass(state).await {
        match identity.player(&access).await {
            Ok(found) => {
                player.licensed = found
                    .licensed()
                    .map(|(link, slim)| (link.to_string(), slim));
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

/// Ends one login on this device. The portal session and other accounts stay.
pub async fn sign_out(state: &Arc<AppState>, uuid: String) -> Result<(), String> {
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
    let account = state
        .core
        .saved_accounts()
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
