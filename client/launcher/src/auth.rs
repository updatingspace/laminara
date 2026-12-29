use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use keyring::Entry;
use laminara_core::account::GameSession;
use laminara_core::secrets::{delete_password, read_password};
use laminara_core::state::Account;
use zeroize::Zeroizing;

pub const ACTIVITY_INTERVAL: Duration = Duration::from_secs(300);

pub struct Session {
    pub account: Account,
    pub access: Zeroizing<String>,
    pub access_expires_unix_nanos: i64,
    pub game: GameSession,
}

pub(crate) async fn offload<T, F>(work: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(message)) => Err(message),
        Err(e) => Err(e.to_string()),
    }
}

async fn load_secret(
    what: &str,
    work: impl Future<Output = Result<Option<String>, String>>,
) -> Option<String> {
    match work.await {
        Ok(value) => value,
        Err(e) => {
            tracing::warn!("{what} unavailable: {e}");
            None
        }
    }
}

/// Where login secrets rest. Each application has its own name in the system
/// store, so this launcher never touches logins of another one.
#[derive(Clone)]
pub enum Vault {
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    System(String),
    /// A file only this user of the computer can read. The macOS keychain ties
    /// an entry to the exact build unless Apple has signed it, and asks for the
    /// password of the computer after every update.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    File(Arc<SecretFile>),
    /// For the demonstration build and tests: nothing outlives the process.
    #[cfg_attr(not(any(test, feature = "demo")), allow(dead_code))]
    Memory(Arc<Mutex<HashMap<String, String>>>),
}

pub struct SecretFile {
    path: PathBuf,
    turn: Mutex<()>,
}

impl SecretFile {
    pub fn new(path: PathBuf) -> Self {
        SecretFile {
            path,
            turn: Mutex::new(()),
        }
    }

    fn read(&self, replace_damaged: bool) -> Result<BTreeMap<String, String>, String> {
        let text = match std::fs::read(&self.path) {
            Ok(text) => Zeroizing::new(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BTreeMap::new());
            }
            Err(error) => return Err(error.to_string()),
        };
        match serde_json::from_slice(&text) {
            Ok(secrets) => Ok(secrets),
            Err(_) if replace_damaged => {
                tracing::warn!("файл входов повреждён, сохраняю новый вход");
                Ok(BTreeMap::new())
            }
            Err(_) => Err("the login file is damaged".into()),
        }
    }

    fn change(&self, edit: impl FnOnce(&mut BTreeMap<String, String>)) -> Result<(), String> {
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        // A transient read failure must never replace other characters' logins.
        let mut secrets = self.read(true)?;
        edit(&mut secrets);
        let text = Zeroizing::new(serde_json::to_vec(&secrets).map_err(|e| e.to_string())?);
        self.write(&text).map_err(|error| error.to_string())
    }

    /// The draft is closed to others from its first byte.
    fn write(&self, text: &[u8]) -> std::io::Result<()> {
        laminara_core::privatefile::write(&self.path, text)
    }

    fn get(&self, name: &str) -> Result<Option<String>, String> {
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(self.read(false)?.remove(name))
    }
}

impl Default for Vault {
    fn default() -> Self {
        Vault::Memory(Arc::default())
    }
}

impl Vault {
    async fn store(&self, name: String, secret: String) -> Result<(), String> {
        match self {
            Vault::System(service) => {
                let entry = Entry::new(service, &name).map_err(|e| e.to_string())?;
                offload(move || entry.set_password(&secret).map_err(|e| e.to_string())).await
            }
            Vault::File(file) => {
                let file = file.clone();
                offload(move || {
                    file.change(|secrets| {
                        secrets.insert(name, secret);
                    })
                })
                .await
            }
            Vault::Memory(map) => {
                map.lock().unwrap().insert(name, secret);
                Ok(())
            }
        }
    }

    async fn load(&self, name: String) -> Result<Option<String>, String> {
        match self {
            Vault::System(service) => {
                let entry = Entry::new(service, &name).map_err(|e| e.to_string())?;
                offload(move || read_password(entry)).await
            }
            Vault::File(file) => {
                let file = file.clone();
                offload(move || file.get(&name)).await
            }
            Vault::Memory(map) => Ok(map.lock().unwrap().get(&name).cloned()),
        }
    }

    async fn delete(&self, name: String) -> Result<(), String> {
        match self {
            Vault::System(service) => {
                let entry = Entry::new(service, &name).map_err(|e| e.to_string())?;
                offload(move || delete_password(entry)).await
            }
            Vault::File(file) => {
                let file = file.clone();
                offload(move || {
                    file.change(|secrets| {
                        secrets.remove(&name);
                    })
                })
                .await
            }
            Vault::Memory(map) => {
                map.lock().unwrap().remove(&name);
                Ok(())
            }
        }
    }
}

#[derive(Default)]
pub struct AuthManager {
    vault: Vault,
    /// A rotation invalidates the previous secret immediately. If the vault
    /// fails to write, never send its obsolete token again during this run.
    pending_secrets: Mutex<HashMap<String, Zeroizing<String>>>,
    pub(crate) save_requested: tokio::sync::Notify,
    pending_game: Mutex<Option<(Instant, String)>>,
    last_activity: Mutex<Option<Instant>>,
    pub operation: tokio::sync::Mutex<()>,
    session: Mutex<Option<Session>>,
    generation: AtomicU64,
}

pub struct CredentialChange<'a> {
    core: &'a laminara_core::Core,
    previous: Option<(Option<String>, Option<String>)>,
}

impl<'a> CredentialChange<'a> {
    pub fn new(core: &'a laminara_core::Core) -> Self {
        Self {
            core,
            previous: Some(core.credentials()),
        }
    }

    pub fn commit(mut self) {
        self.previous = None;
    }
}

impl Drop for CredentialChange<'_> {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            self.core.restore_credentials(previous);
        }
    }
}

#[derive(Clone)]
pub struct AuthStatus {
    pub signed_in: bool,
    pub username: Option<String>,
    pub uuid: Option<String>,
}

impl AuthManager {
    pub fn new(vault: Vault) -> Self {
        AuthManager {
            vault,
            ..AuthManager::default()
        }
    }

    fn entry(endpoint_id: &str, uuid: &str) -> String {
        format!("{endpoint_id}:{uuid}")
    }

    fn game_entry(endpoint_id: &str, uuid: &str) -> String {
        format!("{endpoint_id}:{uuid}:yggdrasil")
    }

    async fn save_secret(&self, key: String, value: &str) -> Result<(), String> {
        self.vault.store(key.clone(), value.into()).await?;
        self.pending_secrets.lock().unwrap().remove(&key);
        Ok(())
    }

    async fn read_secret(&self, key: String) -> Result<Option<String>, String> {
        if let Some(value) = self.pending_secrets.lock().unwrap().get(&key) {
            return Ok(Some(value.to_string()));
        }
        self.vault.load(key).await
    }

    pub async fn store_refresh(
        &self,
        endpoint_id: &str,
        uuid: &str,
        refresh: &str,
    ) -> Result<(), String> {
        self.save_secret(Self::entry(endpoint_id, uuid), refresh)
            .await
    }

    fn defer_save(&self, key: String, secret: String) {
        self.pending_secrets
            .lock()
            .unwrap()
            .insert(key, Zeroizing::new(secret));
        self.save_requested.notify_waiters();
    }

    pub async fn keep_refresh(&self, endpoint_id: &str, uuid: &str, refresh: &str) {
        if let Err(e) = self.store_refresh(endpoint_id, uuid, refresh).await {
            self.defer_save(Self::entry(endpoint_id, uuid), refresh.into());
            tracing::warn!("refresh token save failed: {e}");
        }
    }

    pub fn needs_game_save(&self) -> bool {
        self.identity().is_some_and(|(endpoint, uuid, _)| {
            self.pending_secrets
                .lock()
                .unwrap()
                .contains_key(&Self::game_entry(&endpoint, &uuid))
        })
    }

    pub fn needs_secret_save(&self) -> bool {
        self.identity().is_some_and(|(endpoint, uuid, _)| {
            let pending = self.pending_secrets.lock().unwrap();
            pending.contains_key(&Self::entry(&endpoint, &uuid))
                || pending.contains_key(&Self::game_entry(&endpoint, &uuid))
        })
    }

    /// The caller holds the account operation lock. Never re-save a signed-out login.
    pub async fn retry_secret_save(&self) {
        let Some((endpoint, uuid, _)) = self.identity() else {
            return;
        };
        for key in [
            Self::entry(&endpoint, &uuid),
            Self::game_entry(&endpoint, &uuid),
        ] {
            let value = self.pending_secrets.lock().unwrap().get(&key).cloned();
            if let Some(value) = value
                && let Err(error) = self.save_secret(key, &value).await
            {
                tracing::warn!(%error, "повторное сохранение входа отложено");
            }
        }
    }

    pub async fn load_refresh(&self, endpoint_id: &str, uuid: &str) -> Option<String> {
        load_secret("refresh token", self.try_load_refresh(endpoint_id, uuid)).await
    }

    pub async fn try_load_refresh(
        &self,
        endpoint_id: &str,
        uuid: &str,
    ) -> Result<Option<String>, String> {
        self.read_secret(Self::entry(endpoint_id, uuid)).await
    }

    pub async fn store_login(
        &self,
        endpoint_id: &str,
        refresh: &str,
        game: &GameSession,
    ) -> Result<(), String> {
        let pair = format!("{}\n{}", game.access_token, game.client_token);
        self.change_login(endpoint_id, &game.uuid, Some((refresh.into(), pair)))
            .await
    }

    pub async fn clear_account(&self, endpoint_id: &str, uuid: &str) -> Result<(), String> {
        self.change_login(endpoint_id, uuid, None).await
    }

    async fn change_login(
        &self,
        endpoint_id: &str,
        uuid: &str,
        login: Option<(String, String)>,
    ) -> Result<(), String> {
        let refresh = Self::entry(endpoint_id, uuid);
        let game = Self::game_entry(endpoint_id, uuid);
        if let Vault::File(file) = &self.vault {
            // Both records share a file. Never persist half of a new login.
            let file = file.clone();
            let keys = (refresh.clone(), game.clone());
            offload(move || {
                file.change(|secrets| match login {
                    Some((token, pair)) => {
                        secrets.insert(keys.0, token);
                        secrets.insert(keys.1, pair);
                    }
                    None => {
                        secrets.remove(&keys.0);
                        secrets.remove(&keys.1);
                    }
                })
            })
            .await?;
        } else if let Some((token, pair)) = login {
            self.save_secret(refresh, &token).await?;
            return self.save_secret(game, &pair).await;
        } else {
            self.vault.delete(refresh.clone()).await?;
            self.pending_secrets.lock().unwrap().remove(&refresh);
            self.vault.delete(game.clone()).await?;
        }
        let mut pending = self.pending_secrets.lock().unwrap();
        pending.remove(&refresh);
        pending.remove(&game);
        Ok(())
    }

    pub async fn store_game(
        &self,
        endpoint_id: &str,
        uuid: &str,
        access: &str,
        client: &str,
    ) -> Result<(), String> {
        self.save_secret(
            Self::game_entry(endpoint_id, uuid),
            &format!("{access}\n{client}"),
        )
        .await
    }

    /// A successful server rotation makes the previous game token obsolete
    /// immediately. Keep the new pair even if persistence has to be retried.
    pub async fn keep_rotated_game(
        &self,
        endpoint: &str,
        game: &GameSession,
    ) -> Result<(), String> {
        self.finish_game_renewal(game);
        let key = Self::game_entry(endpoint, &game.uuid);
        let pair = format!("{}\n{}", game.access_token, game.client_token);
        if let Err(error) = self.save_secret(key.clone(), &pair).await {
            self.defer_save(key, pair);
            return Err(error);
        }
        Ok(())
    }

    pub async fn load_game(&self, endpoint_id: &str, uuid: &str) -> Option<(String, String)> {
        match self.try_load_game(endpoint_id, uuid).await {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("game session secret unavailable: {error}");
                None
            }
        }
    }

    pub async fn try_load_game(
        &self,
        endpoint_id: &str,
        uuid: &str,
    ) -> Result<Option<(String, String)>, String> {
        let raw = self
            .read_secret(Self::game_entry(endpoint_id, uuid))
            .await?;
        Ok(raw.and_then(|raw| {
            let (access, client) = raw.split_once('\n')?;
            Some((access.to_string(), client.to_string()))
        }))
    }

    pub fn access(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .map(|session| session.access.to_string())
    }

    pub fn set_session(&self, session: Session) -> u64 {
        *self.pending_game.lock().unwrap() = None;
        *self.last_activity.lock().unwrap() = None;
        *self.session.lock().unwrap() = Some(session);
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn clear_session(&self) {
        *self.session.lock().unwrap() = None;
        *self.pending_game.lock().unwrap() = None;
        *self.last_activity.lock().unwrap() = None;
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn access_expiry(&self) -> Option<i64> {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.access_expires_unix_nanos)
    }

    pub fn update_access(&self, token: String, expires_unix_nanos: i64) {
        if let Some(session) = self.session.lock().unwrap().as_mut() {
            session.access = Zeroizing::new(token);
            session.access_expires_unix_nanos = expires_unix_nanos;
        }
    }

    pub fn status(&self) -> AuthStatus {
        match self.session.lock().unwrap().as_ref() {
            Some(session) => AuthStatus {
                signed_in: true,
                username: Some(session.account.name.clone()),
                uuid: Some(session.account.uuid.clone()),
            },
            None => AuthStatus {
                signed_in: false,
                username: None,
                uuid: None,
            },
        }
    }

    pub fn game_session(&self) -> Option<GameSession> {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.game.clone())
    }

    /// Keep a retry tied to the same login and game pair across failed starts.
    /// Game renewal and session changes hold the account operation lock.
    pub fn game_renewal_id(&self, now: Instant) -> String {
        let mut pending = self.pending_game.lock().unwrap();
        if let Some((started, id)) = &*pending
            && now.duration_since(*started) < Duration::from_secs(120)
        {
            return id.clone();
        }
        let id = uuid::Uuid::new_v4().to_string();
        *pending = Some((now, id.clone()));
        id
    }

    pub fn finish_game_renewal(&self, game: &GameSession) {
        if let Some(session) = self.session.lock().unwrap().as_mut() {
            session.game = game.clone();
        }
        *self.pending_game.lock().unwrap() = None;
    }

    /// Never rotate or extend a login merely to report activity.
    pub fn activity_access(&self, now: Instant, unix_nanos: i64) -> Option<String> {
        let session = self.session.lock().unwrap();
        let current = session.as_ref()?;
        if current.access.is_empty() || current.access_expires_unix_nanos <= unix_nanos {
            return None;
        }
        let mut last = self.last_activity.lock().unwrap();
        if last.is_some_and(|sent| now.duration_since(sent) < ACTIVITY_INTERVAL) {
            return None;
        }
        *last = Some(now);
        Some(current.access.to_string())
    }

    pub fn identity(&self) -> Option<(String, String, String)> {
        self.session.lock().unwrap().as_ref().map(|s| {
            (
                s.account.endpoint_id.clone(),
                s.account.uuid.clone(),
                s.account.name.clone(),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rotation_during_a_vault_failure_keeps_the_new_secret_for_this_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logins.json");
        let auth = AuthManager::new(Vault::File(Arc::new(SecretFile::new(path.clone()))));
        auth.store_refresh("main", "alice", "old").await.unwrap();
        let saved = path.with_extension("saved");
        std::fs::rename(&path, &saved).unwrap();
        std::fs::create_dir(&path).unwrap();
        auth.keep_refresh("main", "alice", "new").await;
        assert_eq!(
            auth.load_refresh("main", "alice").await.as_deref(),
            Some("new")
        );
        assert!(auth.load_refresh("other", "alice").await.is_none());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(saved, &path).unwrap();
        assert_eq!(
            auth.load_refresh("main", "alice").await.as_deref(),
            Some("new")
        );
        auth.keep_refresh("main", "alice", "next").await;
        assert_eq!(
            auth.load_refresh("main", "alice").await.as_deref(),
            Some("next")
        );
        auth.clear_account("main", "alice").await.unwrap();
        assert!(auth.load_refresh("main", "alice").await.is_none());
    }

    #[tokio::test]
    async fn a_new_login_and_sign_out_supersede_deferred_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logins.json");
        let auth = AuthManager::new(Vault::File(Arc::new(SecretFile::new(path.clone()))));
        let game = GameSession {
            uuid: "alice".into(),
            name: "Alice".into(),
            access_token: "game".into(),
            client_token: "client".into(),
        };
        let defer_both = || {
            auth.defer_save(AuthManager::entry("main", "alice"), "obsolete".into());
            auth.defer_save(
                AuthManager::game_entry("main", "alice"),
                "obsolete\nclient".into(),
            );
        };
        auth.store_refresh("main", "bob", "untouched")
            .await
            .unwrap();
        defer_both();
        auth.store_login("main", "valid", &game).await.unwrap();
        assert_eq!(auth.load_refresh("main", "alice").await.unwrap(), "valid");
        assert_eq!(auth.load_game("main", "alice").await.unwrap().0, "game");
        defer_both();
        auth.clear_account("main", "alice").await.unwrap();
        assert!(auth.load_refresh("main", "alice").await.is_none());
        assert!(auth.load_game("main", "alice").await.is_none());
        assert_eq!(auth.load_refresh("main", "bob").await.unwrap(), "untouched");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn leaving_one_account_keeps_the_secrets_of_another() {
        let auth = AuthManager::default();
        for uuid in ["alice", "bob"] {
            auth.store_refresh("main", uuid, uuid).await.unwrap();
            auth.store_game("main", uuid, "game", "client")
                .await
                .unwrap();
        }
        auth.clear_account("main", "alice").await.unwrap();
        assert!(auth.load_refresh("main", "alice").await.is_none());
        assert!(auth.load_game("main", "alice").await.is_none());
        assert_eq!(
            auth.load_refresh("main", "bob").await.as_deref(),
            Some("bob")
        );
        assert!(auth.load_game("main", "bob").await.is_some());
    }

    #[tokio::test]
    async fn the_login_file_is_private_and_outlives_the_launcher() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("logins.json");
        let open = || AuthManager::new(Vault::File(Arc::new(SecretFile::new(path.clone()))));
        let auth = open();
        assert!(auth.load_refresh("main", "alice").await.is_none());
        for uuid in ["alice", "bob"] {
            auth.store_refresh("main", uuid, uuid).await.unwrap();
        }
        auth.store_game("main", "bob", "game", "client")
            .await
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let again = open();
        again.clear_account("main", "alice").await.unwrap();
        assert!(again.load_refresh("main", "alice").await.is_none());
        assert_eq!(
            again.load_refresh("main", "bob").await.as_deref(),
            Some("bob")
        );
        assert!(again.load_game("main", "bob").await.is_some());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);

        // A damaged file costs a new sign-in, not the launcher.
        std::fs::write(&path, b"{").unwrap();
        assert!(again.load_refresh("main", "bob").await.is_none());
        again.store_refresh("main", "bob", "new").await.unwrap();
        assert_eq!(
            again.load_refresh("main", "bob").await.as_deref(),
            Some("new")
        );
    }

    fn core(path: &std::path::Path) -> laminara_core::Core {
        let config = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1, "endpoints": [],
            "serverPublicKeyHex": "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "installDir": path.join("game")
        })).unwrap();
        laminara_core::Core::new(
            laminara_core::paths::LaminaraPaths {
                config_dir: path.join("config"),
                data_dir: path.join("data"),
            },
            config,
        )
        .unwrap()
    }

    #[test]
    fn failed_or_cancelled_change_restores_both_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let core = core(directory.path());
        let previous = (Some("alice-access".into()), Some("alice-machine".into()));
        core.restore_credentials(previous.clone());
        {
            let _change = CredentialChange::new(&core);
            core.sign_out();
            core.restore_credentials((Some("bob-access".into()), Some("bob-machine".into())));
        }
        assert_eq!(core.credentials(), previous);
    }

    #[test]
    fn successful_change_keeps_new_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let core = core(directory.path());
        core.restore_credentials((Some("alice-access".into()), Some("alice-machine".into())));
        let change = CredentialChange::new(&core);
        let next = (Some("bob-access".into()), Some("bob-machine".into()));
        core.restore_credentials(next.clone());
        change.commit();
        assert_eq!(core.credentials(), next);
    }
}
