use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use ed25519_dalek::VerifyingKey;
use tokio_util::sync::CancellationToken;

use crate::account::{self, GameSession};
use crate::config::{ClientConfig, EndpointConfig};
use crate::endpoint::{EndpointPool, EndpointStatus};
use crate::error::CoreError;
use crate::launch::profile::LaunchProfile;
use crate::launch::{extract_natives, game_command, LaunchInputs};
use crate::manifest::{verify_and_decode, VerifiedManifest};
use crate::paths::LaminaraPaths;
use crate::proto::api::v1::{ProfileSummary, Tokens};
use crate::proto::core::v1::{LauncherRelease, ObjectRef};
use crate::sync::{self, SyncOutcome, SyncProgress};
use crate::transport::Transport;
use crate::update::{self, Package, UpdateTrouble, Verdict};

pub struct Account {
    pub uuid: String,
    pub name: String,
    pub endpoint_id: String,
}

pub struct LoginResult {
    pub account: Account,
    pub tokens: Tokens,
    pub session: GameSession,
    pub machine: Option<crate::proto::api::v1::MachineVerdict>,
}

fn report_context() -> (std::collections::HashMap<String, String>, i64) {
    let mut details = std::collections::HashMap::new();
    details.insert("launcher".to_string(), env!("LAMINARA_VERSION").to_string());
    details.insert(
        "platform".to_string(),
        crate::platform::current().as_str_name().to_string(),
    );
    details.insert("os".to_string(), crate::machine::os_version());
    let happened_at_unix_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as i64)
        .unwrap_or_default();
    (details, happened_at_unix_nanos)
}

const MAX_PICTURE_BYTES: u64 = 4 << 20;
const MANIFEST_ATTEMPTS: u32 = 3;
const MANIFEST_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(1);
const MANIFEST_RETRY_LONGEST: std::time::Duration = std::time::Duration::from_secs(4);

const RELEASE_CHECK: std::time::Duration = std::time::Duration::from_secs(20);

pub struct Core {
    paths: LaminaraPaths,
    config: ArcSwap<ClientConfig>,
    transport: Transport,
    pool: EndpointPool,
    verifying_keys: Vec<VerifyingKey>,
    client_token: String,
    machine_salt: Option<[u8; 32]>,
    machine_facts: tokio::sync::OnceCell<Arc<crate::machine::MachineFacts>>,
    synced: std::sync::Mutex<Option<(String, String)>>,
    game_views: std::sync::Mutex<std::collections::HashMap<u32, sync::approved::GameView>>,
    manifests: std::sync::Mutex<std::collections::HashMap<String, Arc<VerifiedManifest>>>,
}

impl Core {
    pub async fn account_policy(&self) -> Result<crate::proto::api::v1::AccountPolicy, CoreError> {
        match self.pool.account_policy().await {
            Err(CoreError::App { code, .. }) if code == "unimplemented" => Ok(Default::default()),
            result => result,
        }
    }

    pub fn credentials(&self) -> (Option<String>, Option<String>) {
        (
            self.transport.access_token(),
            self.transport.machine_ticket(),
        )
    }

    pub fn restore_credentials(&self, credentials: (Option<String>, Option<String>)) {
        self.transport.set_access_token(credentials.0);
        self.transport.set_machine_ticket(credentials.1);
        self.manifests.lock().unwrap().clear();
    }

    pub fn new(paths: LaminaraPaths, config: ClientConfig) -> Result<Core, CoreError> {
        let verifying_keys = config.verifying_keys()?;
        let transport = Transport::default();
        let pool = EndpointPool::new(transport.clone(), config.endpoints.clone());
        let client_token = account::ensure_client_token(&paths.config_dir.join("client-token"))?;
        let machine_salt = crate::machine::parse_salt(&config.hwid_salt_hex);
        Ok(Core {
            paths,
            config: ArcSwap::from_pointee(config),
            transport,
            pool,
            verifying_keys,
            client_token,
            machine_salt,
            machine_facts: tokio::sync::OnceCell::new(),
            synced: std::sync::Mutex::new(None),
            game_views: Default::default(),
            manifests: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    pub fn config(&self) -> Arc<ClientConfig> {
        self.config.load_full()
    }

    pub fn current_base_url(&self) -> Option<String> {
        self.pool.current_base_url()
    }

    pub async fn probe_endpoints(&self) -> Vec<EndpointStatus> {
        self.pool.probe().await
    }

    async fn machine_facts(&self) -> Option<Arc<crate::machine::MachineFacts>> {
        let salt = self.machine_salt?;
        Some(
            self.machine_facts
                .get_or_init(|| async move {
                    Arc::new(crate::machine::MachineFacts::collect(&salt).await)
                })
                .await
                .clone(),
        )
    }

    pub async fn login(
        &self,
        username: &str,
        password: &str,
        two_factor_code: &str,
    ) -> Result<LoginResult, CoreError> {
        let facts = self.machine_facts().await;
        let response = self
            .pool
            .login(
                username.to_string(),
                password.to_string(),
                two_factor_code.to_string(),
                facts,
                env!("LAMINARA_VERSION").to_string(),
            )
            .await?;
        let tokens = response.tokens.ok_or_else(|| CoreError::App {
            code: "login".into(),
            message: "response missing tokens".into(),
        })?;
        let base = self.pool.current_base_url().ok_or(CoreError::NoEndpoint)?;
        self.transport.set_machine_ticket(
            response
                .machine
                .as_ref()
                .map(|verdict| verdict.machine_ticket.clone()),
        );
        let session = account::authenticate(
            &self.transport,
            &base,
            username,
            password,
            two_factor_code,
            &self.client_token,
        )
        .await?;
        self.transport.set_access_token(Some(tokens.access.clone()));
        let account = Account {
            uuid: session.uuid.clone(),
            name: session.name.clone(),
            endpoint_id: self.pool.id_for(&base).unwrap_or_default(),
        };
        Ok(LoginResult {
            account,
            tokens,
            session,
            machine: response.machine,
        })
    }

    pub async fn report_machine(&self) -> Result<(), CoreError> {
        let Some(facts) = self.machine_facts().await else {
            return Ok(());
        };
        let verdict = self
            .pool
            .report_machine(facts, env!("LAMINARA_VERSION").to_string())
            .await?;
        self.transport
            .set_machine_ticket(verdict.map(|verdict| verdict.machine_ticket));
        Ok(())
    }

    pub async fn player_skin(&self, uuid: &str) -> Result<Option<String>, CoreError> {
        let base = self.pool.current_base_url().ok_or(CoreError::NoEndpoint)?;
        account::head::skin_url(&self.transport, &base, uuid).await
    }

    pub async fn player_face(&self, skin_url: &str) -> Result<String, CoreError> {
        account::head::face_from_skin(&self.transport, skin_url).await
    }

    pub async fn report_crash(
        &self,
        build: String,
        build_version: String,
        loader: String,
        exit_code: i32,
        log: String,
    ) -> Result<String, CoreError> {
        let (details, happened_at_unix_nanos) = report_context();
        let response = self
            .pool
            .report_crash(crate::proto::api::v1::CrashReport {
                build,
                build_version,
                loader,
                exit_code,
                log,
                details,
                happened_at_unix_nanos,
            })
            .await?;
        if !response.accepted {
            return Err(CoreError::App {
                code: "crash".into(),
                message: response.message,
            });
        }
        Ok(response.message)
    }

    pub async fn report_launcher_log(&self, log: String) -> Result<String, CoreError> {
        let (details, happened_at_unix_nanos) = report_context();
        let response = self
            .pool
            .report_launcher_log(crate::proto::api::v1::LauncherLogReport {
                log,
                details,
                happened_at_unix_nanos,
            })
            .await?;
        if !response.accepted {
            return Err(CoreError::App {
                code: "launcher-log".into(),
                message: response.message,
            });
        }
        Ok(response.message)
    }

    pub async fn refresh(&self, refresh: &str) -> Result<Tokens, CoreError> {
        let attempt = self.refresh_attempt(refresh)?;
        let tokens = self
            .pool
            .refresh_attempt(refresh.to_string(), Some(attempt))
            .await?;
        self.transport.set_access_token(Some(tokens.access.clone()));
        Ok(tokens)
    }

    pub fn sign_out(&self) {
        self.restore_credentials((None, None));
    }

    pub fn saved_accounts(&self) -> Vec<crate::config::SelectedAccount> {
        self.config().accounts()
    }

    /// Independent of the machine key, game client token and release telemetry.
    pub fn installation_id(&self) -> Result<String, CoreError> {
        self.private_id("universe-installation-id")
    }

    // Only a retry of the same credential from the same local installation
    // produces the same ID. The private key never leaves the config directory.
    fn refresh_attempt(&self, refresh: &str) -> Result<String, CoreError> {
        let local = self.private_id("universe-refresh-key").map_err(|error| {
            match error {
                CoreError::Config(_) => CoreError::Io("invalid local refresh key".into()),
                other => other,
            }
        })?;
        let key = blake3::derive_key("Updating Universe launcher refresh v1", local.as_bytes());
        Ok(blake3::keyed_hash(&key, refresh.as_bytes())
            .to_hex()
            .to_string())
    }

    fn private_id(&self, filename: &str) -> Result<String, CoreError> {
        use std::io::{ErrorKind, Write};
        let path = self.paths.config_dir.join(filename);
        let read = || -> Result<String, CoreError> {
            let id = std::fs::read_to_string(&path)?;
            if !crate::identity::valid_opaque_id(&id) {
                return Err(CoreError::Config("invalid installation identifier".into()));
            }
            Ok(id)
        };
        if path.try_exists()? {
            return read();
        }
        let id = hex::encode(rand::random::<[u8; 16]>());
        let mut draft = tempfile::NamedTempFile::new_in(&self.paths.config_dir)?;
        draft.write_all(id.as_bytes())?;
        draft.as_file().sync_all()?;
        match draft.persist_noclobber(&path) {
            Ok(_) => Ok(id),
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => read(),
            Err(error) => Err(error.error.into()),
        }
    }

    pub fn remember_account(
        &self,
        account: crate::config::SelectedAccount,
    ) -> Result<(), CoreError> {
        self.remember_replacing(account, &[])
    }

    /// Commit the new selection and discard obsolete entries in one config write.
    pub fn remember_replacing(
        &self,
        account: crate::config::SelectedAccount,
        obsolete: &[String],
    ) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.retain_selection();
        next.saved_accounts.retain(|saved| {
            saved.uuid != account.uuid
                && !(account.owner_id.is_some()
                    && saved.owner_id == account.owner_id
                    && saved.endpoint_id == account.endpoint_id
                    && obsolete.contains(&saved.uuid))
        });
        next.saved_accounts.push(account.clone());
        next.selected_account = Some(account);
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        self.manifests.lock().unwrap().clear();
        Ok(())
    }

    pub fn forget_account(&self, uuid: &str) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.retain_selection();
        next.saved_accounts.retain(|saved| saved.uuid != uuid);
        if next
            .selected_account
            .as_ref()
            .is_some_and(|account| account.uuid == uuid)
        {
            next.selected_account = None;
        }
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    /// The endpoint in use, or the first one before any reply.
    pub fn current_endpoint_id(&self) -> Option<String> {
        self.pool
            .current_base_url()
            .and_then(|base| self.pool.id_for(&base))
            .or_else(|| Some(self.config.load().endpoints.first()?.id.clone()))
    }

    pub fn base_url_for(&self, endpoint_id: &str) -> Option<String> {
        self.config
            .load()
            .endpoints
            .iter()
            .find(|e| e.id == endpoint_id)
            .map(|e| e.base_url.clone())
    }

    pub async fn refresh_session(
        &self,
        base_url: &str,
        access_token: &str,
        client_token: &str,
    ) -> Result<GameSession, CoreError> {
        account::refresh(&self.transport, base_url, access_token, client_token).await
    }

    pub async fn news(&self) -> Result<Vec<crate::proto::api::v1::NewsItem>, CoreError> {
        self.pool.news().await
    }

    pub async fn list_profiles(&self) -> Result<Vec<ProfileSummary>, CoreError> {
        self.pool.list_profiles().await
    }

    pub async fn picture(&self, object: &ObjectRef) -> Result<Vec<u8>, CoreError> {
        let hash = object
            .hash
            .as_ref()
            .ok_or_else(|| CoreError::Sync("у картинки сборки нет хеша".into()))?;
        if object.size > MAX_PICTURE_BYTES {
            return Err(CoreError::Sync(format!(
                "картинка сборки весит {} байт, больше допустимого",
                object.size
            )));
        }
        let key = crate::manifest::object_key(hash.algo, &hash.value)?;
        let base = self.current_base_url().ok_or(CoreError::NoEndpoint)?;
        let url = format!("{}/objects/{}", base.trim_end_matches('/'), key);
        let body = self
            .transport
            .authorize(self.transport.client().get(&url))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| CoreError::Transport(crate::error::describe(&e)))?
            .bytes()
            .await
            .map_err(|e| CoreError::Transport(crate::error::describe(&e)))?;
        if body.len() as u64 != object.size
            || blake3::hash(&body).as_bytes() != hash.value.as_slice()
        {
            return Err(CoreError::Sync("картинка сборки пришла испорченной".into()));
        }
        Ok(body.to_vec())
    }

    pub async fn verified_manifest(
        &self,
        profile: &str,
    ) -> Result<Arc<VerifiedManifest>, CoreError> {
        let mut attempt = 0;
        let response = loop {
            attempt += 1;
            match self.pool.get_manifest(profile.to_string()).await {
                Ok(response) => break response,
                Err(error @ CoreError::Transport(_)) if attempt < MANIFEST_ATTEMPTS => {
                    tracing::warn!(%profile, attempt, %error, "манифест не дошёл, прошу ещё раз");
                    tokio::time::sleep(crate::backoff::pause(
                        attempt,
                        MANIFEST_RETRY_FIRST,
                        MANIFEST_RETRY_LONGEST,
                    ))
                    .await;
                }
                Err(error) => return Err(error),
            }
        };
        let verified = Arc::new(verify_and_decode(
            &self.verifying_keys,
            &response.manifest,
            &response.signature,
        )?);
        if let Ok(mut cache) = self.manifests.lock() {
            cache.insert(profile.to_string(), verified.clone());
        }
        Ok(verified)
    }

    fn cached_manifest(&self, profile: &str) -> Option<Arc<VerifiedManifest>> {
        self.manifests.lock().ok()?.get(profile).cloned()
    }

    pub fn synced_manifest(&self, profile: &str) -> Option<String> {
        let synced = self.synced.lock().ok()?;
        let (name, digest) = synced.as_ref()?;
        (name == profile).then(|| digest.clone())
    }

    pub fn profile_dir(&self, profile: &str) -> PathBuf {
        self.config.load().install_dir.join(profile)
    }

    fn state_dir(&self, profile: &str) -> PathBuf {
        self.profile_dir(profile).join(".laminara")
    }

    fn cas_dir(&self) -> PathBuf {
        let install_dir = self.config.load().install_dir.clone();
        let shared = self.paths.data_dir.join("objects");
        if same_volume(&install_dir, &self.paths.data_dir) {
            shared
        } else {
            install_dir.join(".laminara-cas")
        }
    }

    /// Asks for the signed release and compares it with this installation.
    /// An empty, unsigned or missing answer is an error, not "up to date".
    pub async fn check_release(&self, current: &str) -> Result<Verdict, UpdateTrouble> {
        let asked = self.pool.check_update(current.to_string());
        let response = tokio::time::timeout(RELEASE_CHECK, asked)
            .await
            .map_err(|_| UpdateTrouble::Unreachable("no answer in time".into()))??;
        if response.release.is_empty() {
            return Err(UpdateTrouble::NotPublished);
        }
        let release: LauncherRelease = crate::manifest::verify_signed(
            &self.verifying_keys,
            &response.release,
            &response.signature,
        )
        .map_err(|_| UpdateTrouble::Untrusted)?;
        if release.channel != update::CHANNEL {
            return Err(UpdateTrouble::WrongChannel(release.channel));
        }
        update::judge(
            &release,
            current,
            crate::platform::current(),
            update::detect(),
        )
    }

    /// Downloads into the folder next to the application and checks the hash.
    pub async fn download_release(
        &self,
        package: &Package,
        on_bytes: impl Fn(u64, u64) + Send + Sync,
    ) -> Result<PathBuf, UpdateTrouble> {
        let base = self
            .pool
            .current_base_url()
            .ok_or_else(|| UpdateTrouble::Unreachable("no endpoint".into()))?;
        let staging = update::staging_dir(package.target()?);
        update::obtain_artifact(
            &self.transport,
            &base,
            &package.artifact,
            &staging,
            &self.paths.data_dir,
            on_bytes,
        )
        .await
    }

    pub async fn collect_garbage(&self) -> Result<u64, CoreError> {
        let cas_dir = self.cas_dir();
        let install_dir = self.config.load().install_dir.clone();
        offload(move || sync::gc_cas(&cas_dir, &install_dir)).await
    }

    pub async fn verify_installed(&self, profile: &str) -> Result<Vec<String>, CoreError> {
        let profile_dir = self.profile_dir(profile);
        let state_dir = self.state_dir(profile);
        offload(move || Ok(sync::verify_contents(&profile_dir, &state_dir))).await
    }

    /// One final repair if a managed mod changed after the initial sync.
    /// Use exactly the signed revision shown to the player. Server admission
    /// will still reject it if a newer publication raced the download.
    pub async fn verify_before_launch(&self, profile: &str) -> Result<Vec<String>, CoreError> {
        let broken = self.verify_installed(profile).await?;
        if broken.is_empty()
            || !sync::approved::is_aef(&self.profile_dir(profile))
            || !broken
                .iter()
                .all(|path| sync::approved::is_managed_mod(path))
        {
            return Ok(broken);
        }
        let manifest = self.cached_manifest(profile).ok_or(CoreError::Untrusted)?;
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(&manifest.canonical));
        if self.synced_manifest(profile).as_ref() != Some(&digest) {
            return Err(CoreError::Untrusted);
        }
        self.sync_profile(profile, &manifest, CancellationToken::new(), |_| {})
            .await?;
        self.verify_installed(profile).await
    }

    pub async fn discard_broken(&self, profile: &str, deep: bool) -> Result<u64, CoreError> {
        let profile_dir = self.profile_dir(profile);
        let state_dir = self.state_dir(profile);
        let cas_dir = self.cas_dir();
        offload(move || {
            let broken = if deep {
                sync::verify_contents(&profile_dir, &state_dir)
            } else {
                sync::verify_installed(&profile_dir, &state_dir)
            };
            sync::discard_installed(&profile_dir, &state_dir, &cas_dir, &broken)
        })
        .await
    }

    pub async fn sync_profile(
        &self,
        profile: &str,
        manifest: &VerifiedManifest,
        cancel: CancellationToken,
        on_progress: impl Fn(SyncProgress) + Send + Sync,
    ) -> Result<SyncOutcome, CoreError> {
        let base = self.pool.current_base_url().ok_or(CoreError::NoEndpoint)?;
        let profile_dir = self.profile_dir(profile);
        let state_dir = self.state_dir(profile);
        let cas_dir = self.cas_dir();
        let parallel = manifest
            .manifest
            .fetch_tuning
            .as_ref()
            .map(|t| t.max_parallel as usize)
            .unwrap_or(0);
        let selection = self.build_settings(profile).feature_selection;
        use sha2::{Digest, Sha256};
        *self.synced.lock().unwrap() = None;
        let outcome = sync::sync(
            sync::SyncPlan {
                transport: &self.transport,
                base_url: &base,
                profile_dir: &profile_dir,
                state_dir: &state_dir,
                cas_dir: &cas_dir,
                manifest: &manifest.manifest,
                selection: &selection,
                max_parallel: parallel,
                cancel,
            },
            on_progress,
        )
        .await?;
        let digest = hex::encode(Sha256::digest(&manifest.canonical));
        *self.synced.lock().unwrap() = Some((profile.to_owned(), digest));
        Ok(outcome)
    }

    pub fn selected_mod(&self, profile: &str, path: &str) -> bool {
        let selection = self.build_settings(profile).feature_selection;
        self.cached_manifest(profile).is_some_and(|manifest| {
            sync::approved::selected(&manifest.manifest, &selection)
                .iter()
                .any(|file| file.path == path)
        })
    }

    pub async fn launch(
        &self,
        profile: &str,
        session: &GameSession,
        authlib_jar: &Path,
        client_version: &str,
        target: Option<&crate::launch::JoinTarget>,
        jvm_args: Vec<String>,
    ) -> Result<tokio::process::Child, CoreError> {
        let profile_dir = self.profile_dir(profile);
        let state_dir = profile_dir.join(".laminara");
        if sync::install_unfinished(&state_dir) {
            return Err(CoreError::Launch(
                "установка сборки не завершена; синхронизируйте её перед запуском".into(),
            ));
        }

        let mut launch_profile =
            LaunchProfile::load(&profile_dir.join(crate::launch::LAUNCH_PROFILE_NAME))?;

        let natives_dir = state_dir.join("natives").join(&launch_profile.platform_key);
        extract_natives(&launch_profile, &profile_dir, &natives_dir)?;

        let base = self.pool.current_base_url().ok_or(CoreError::NoEndpoint)?;
        let prefetch = account::prefetch(&self.transport, &base).await?;
        let yggdrasil_root = format!("{}/yggdrasil/", base.trim_end_matches('/'));

        let java_bin = java_binary(&profile_dir, &launch_profile);
        let game_dir = self.game_dir(profile);
        let jvm = self.effective_jvm(profile);

        let manifest = match self.cached_manifest(profile) {
            Some(manifest) => manifest,
            None => self.verified_manifest(profile).await?,
        };
        let selection = self.build_settings(profile).feature_selection;
        let mut extras = crate::features::resolve_extras(&manifest.manifest.features, &selection);
        extras.adopt_build(&manifest.manifest);
        extras.jvm_args.extend(jvm_args);
        if let Some(target) = target {
            crate::launch::join_directly(&launch_profile, &mut extras, target);
        }

        let authlib_jar = authlib_from(&profile_dir, authlib_jar)?;
        let view = if sync::approved::is_aef(&profile_dir) {
            use sha2::{Digest, Sha256};
            let digest = hex::encode(Sha256::digest(&manifest.canonical));
            if self.synced_manifest(profile).as_ref() != Some(&digest) {
                return Err(CoreError::Untrusted);
            }
            let root = profile_dir.clone();
            let game = game_dir.clone();
            let view = offload(move || {
                sync::approved::GameView::prepare(&root, &game, &manifest.manifest, &selection)
            })
            .await?;
            view.route_classpath(&mut launch_profile.classpath)?;
            view.route_classpath(&mut extras.classpath)?;
            view.route_classpath(&mut extras.classpath_first)?;
            Some(view)
        } else {
            None
        };
        let game_dir = view.as_ref().map_or(&game_dir, |view| &view.root);

        let mut command = game_command(&LaunchInputs {
            profile: &launch_profile,
            profile_dir: &profile_dir,
            game_dir,
            java_bin: &java_bin,
            natives_dir: &natives_dir,
            yggdrasil_root: &yggdrasil_root,
            authlib_jar: &authlib_jar,
            prefetch_b64: &prefetch,
            session,
            jvm_tuning: &jvm,
            extras: &extras,
            client_version,
        })?;

        if view.is_some() {
            for name in [
                "CLASSPATH",
                "JDK_JAVA_OPTIONS",
                "JAVA_TOOL_OPTIONS",
                "_JAVA_OPTIONS",
            ] {
                command.env_remove(name);
            }
        }
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = command
            .spawn()
            .map_err(|e| CoreError::Launch(format!("spawn java: {e}")))?;
        if let Some(mut view) = view {
            view.running(child.id());
            if let Some(id) = child.id() {
                self.game_views.lock().unwrap().insert(id, view);
            }
        }
        Ok(child)
    }

    /// Call after wait() succeeds. If the launcher stops first we must leave
    /// the running game's files in place, including the player's settings.
    pub async fn game_exited(&self, id: u32) {
        let view = self.game_views.lock().unwrap().remove(&id);
        if let Some(view) = view {
            let _ = tokio::task::spawn_blocking(move || view.finished()).await;
        }
    }

    pub fn game_dir(&self, profile: &str) -> PathBuf {
        self.config
            .load()
            .game_dir
            .clone()
            .unwrap_or_else(|| self.profile_dir(profile))
    }

    pub fn game_console(&self) -> bool {
        self.config.load().game_console
    }

    pub fn set_game_console(&self, enabled: bool) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.game_console = enabled;
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    pub fn set_endpoints(&self, endpoints: Vec<EndpointConfig>) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.endpoints = endpoints;
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    pub fn default_memory_mb(&self) -> u32 {
        self.config.load().default_memory_mb
    }

    pub fn install_dir(&self) -> PathBuf {
        self.config.load().install_dir.clone()
    }

    pub fn set_install_dir(&self, path: PathBuf) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        if !path.is_absolute() || !path.is_dir() {
            return Err(CoreError::Config("invalid games directory".into()));
        }
        tempfile::tempfile_in(&path)?;
        next.install_dir = path;
        next.game_dir = None;
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        *self.synced.lock().unwrap() = None;
        Ok(())
    }

    pub fn endpoints(&self) -> Vec<EndpointConfig> {
        self.config.load().endpoints.clone()
    }

    pub fn build_settings(&self, profile: &str) -> crate::config::BuildSettings {
        self.config
            .load()
            .build_settings
            .get(profile)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_build_memory(
        &self,
        profile: &str,
        max_memory_mb: Option<u32>,
    ) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        let entry = next.build_settings.entry(profile.to_string()).or_default();
        entry.max_memory_mb = max_memory_mb.map(|m| m.clamp(512, 1 << 20));
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    pub fn set_feature_selection(
        &self,
        profile: &str,
        selection: crate::features::FeatureSelection,
    ) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        let entry = next.build_settings.entry(profile.to_string()).or_default();
        entry.feature_selection = selection;
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    fn effective_jvm(&self, profile: &str) -> Vec<String> {
        let config = self.config.load();
        let memory = self
            .build_settings(profile)
            .max_memory_mb
            .unwrap_or(config.default_memory_mb);
        let mut jvm = vec![format!("-Xmx{memory}m")];
        jvm.extend(
            config
                .jvm_tuning
                .iter()
                .filter(|a| !a.starts_with("-Xmx") && !a.starts_with("-Xms"))
                .cloned(),
        );
        jvm
    }

    pub fn save_selection(
        &self,
        account: Option<crate::config::SelectedAccount>,
        profile: Option<String>,
    ) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        if account.is_some() {
            next.selected_account = account;
        }
        if profile.is_some() {
            next.selected_profile = profile;
        }
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }
}

async fn offload<T, F>(work: F) -> Result<T, CoreError>
where
    F: FnOnce() -> Result<T, CoreError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(e) => Err(CoreError::Io(e.to_string())),
    }
}

pub const AUTHLIB_INJECTOR_NAME: &str = "authlib-injector.jar";

fn authlib_from(profile_dir: &Path, fallback: &Path) -> Result<PathBuf, CoreError> {
    let shipped = profile_dir.join(AUTHLIB_INJECTOR_NAME);
    if shipped.is_file() {
        return Ok(shipped);
    }
    if fallback.is_file() {
        return Ok(fallback.to_path_buf());
    }
    Err(CoreError::Launch(format!(
        "в сборке нет {AUTHLIB_INJECTOR_NAME} — без него игра не сможет войти на сервер; положите его в сборку и опубликуйте её заново"
    )))
}

fn joined_within(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for segment in relative.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return None,
            _ if segment.contains('\\') => return None,
            _ => path.push(segment),
        }
    }
    if path == root {
        return None;
    }
    Some(path)
}

fn java_binary(profile_dir: &Path, profile: &LaunchProfile) -> PathBuf {
    if !profile.java_bin.is_empty() {
        if let Some(path) = joined_within(profile_dir, &profile.java_bin) {
            return path;
        }
    }
    let bin = profile_dir
        .join("runtime")
        .join(&profile.platform_key)
        .join("bin");
    if profile.platform_key.starts_with("windows") {
        bin.join("javaw.exe")
    } else {
        bin.join("java")
    }
}

fn same_volume(a: &Path, b: &Path) -> bool {
    let anchor = |path: &Path| {
        let mut current = path.to_path_buf();
        loop {
            if current.exists() {
                return Some(current);
            }
            if !current.pop() {
                return None;
            }
        }
    };
    let (Some(a), Some(b)) = (anchor(a), anchor(b)) else {
        return true;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(am), Ok(bm)) = (std::fs::metadata(&a), std::fs::metadata(&b)) {
            return am.dev() == bm.dev();
        }
        true
    }
    #[cfg(not(unix))]
    {
        a.components().next() == b.components().next()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::proto::core::v1::FilePolicy;

    fn test_core(tmp: &Path) -> Core {
        let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        Core::new(
            LaminaraPaths {
                config_dir: tmp.join("config"),
                data_dir: tmp.join("data"),
            },
            ClientConfig {
                schema_version: 1,
                endpoints: Vec::new(),
                server_public_key_hex: hex::encode(key.verifying_key().as_bytes()),
                trusted_public_keys_hex: Vec::new(),
                hwid_salt_hex: String::new(),
                install_dir: tmp.join("install"),
                game_dir: None,
                selected_account: None,
                saved_accounts: Vec::new(),
                selected_profile: None,
                jvm_tuning: Vec::new(),
                default_memory_mb: 4096,
                build_settings: std::collections::HashMap::new(),
                game_console: false,
            },
        )
        .unwrap()
    }

    #[test]
    fn changing_games_root_persists_and_requires_a_new_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        let original = core.profile_dir("AEF");
        std::fs::create_dir_all(&original).unwrap();
        let save = original.join("options.txt");
        std::fs::write(&save, b"personal").unwrap();
        *core.synced.lock().unwrap() = Some(("AEF".into(), "old".into()));
        assert!(core.set_install_dir(save.clone()).is_err());
        assert_eq!(core.synced_manifest("AEF").as_deref(), Some("old"));
        assert_eq!(core.game_dir("AEF"), original);

        let selected = tmp.path().join("Мои игры");
        std::fs::create_dir(&selected).unwrap();
        core.set_install_dir(selected.clone()).unwrap();
        assert_eq!(core.synced_manifest("AEF"), None);
        assert_eq!(core.game_dir("AEF"), selected.join("AEF"));
        assert_eq!(core.profile_dir("AEF"), selected.join("AEF"));
        assert_eq!(std::fs::read(save).unwrap(), b"personal");
        let saved = ClientConfig::load(&core.paths.config_file()).unwrap();
        assert_eq!(saved.install_dir, selected);
    }

    fn ledger_entry(hash: &str) -> sync::OwnedEntry {
        sync::OwnedEntry {
            object_hash: hash.to_string(),
            class: FilePolicy::Unspecified as i32,
            placement: sync::Placement::Hardlink,
            released: false,
            size: 0,
            algo: 0,
        }
    }

    #[tokio::test]
    async fn final_check_recovers_a_damaged_mod_from_the_configured_endpoint() {
        use crate::proto::api::v1::GetManifestResponse;
        use crate::proto::core::v1::{Hash, HashAlgo, Manifest, ManifestFile};
        use ed25519_dalek::{Signer, SigningKey};
        use prost::Message;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let tmp = tempfile::tempdir().unwrap();
        let mut core = test_core(tmp.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        core.pool = EndpointPool::new(
            core.transport.clone(),
            vec![EndpointConfig {
                id: "test".into(),
                base_url: url,
            }],
        );
        let payload = b"official";
        let hash = Hash {
            algo: HashAlgo::Blake3 as i32,
            value: blake3::hash(payload).as_bytes().to_vec(),
        };
        let key = crate::manifest::object_key(hash.algo, &hash.value).unwrap();
        let canonical = Manifest {
            modpack: "AEF".into(),
            loader: "neoforge".into(),
            files: vec![ManifestFile {
                path: "mods/base.jar".into(),
                object: Some(ObjectRef {
                    hash: Some(hash),
                    size: payload.len() as u64,
                }),
                policy: FilePolicy::Enforced as i32,
                ..Default::default()
            }],
            ..Default::default()
        }
        .encode_to_vec();
        let reply = GetManifestResponse {
            signature: SigningKey::from_bytes(&[7; 32])
                .sign(&canonical)
                .to_bytes()
                .to_vec(),
            manifest: canonical,
            ..Default::default()
        }
        .encode_to_vec();
        let selected = tmp.path().join("Мои игры");
        std::fs::create_dir(&selected).unwrap();
        core.set_install_dir(selected.clone()).unwrap();
        let cached = core.cas_dir().join(&key);
        let serve = tokio::spawn(async move {
            for i in 0..5 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(stream);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                if i == 0 {
                    assert!(line.contains("/GetManifest "));
                } else {
                    assert!(line.starts_with(&format!("GET /objects/{key} ")));
                }
                let mut size = 0usize;
                loop {
                    line.clear();
                    assert!(socket.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length: ")
                    {
                        size = length.trim().parse().unwrap();
                    }
                }
                socket.read_exact(&mut vec![0; size]).await.unwrap();
                let bytes = if i == 0 {
                    reply.as_slice()
                } else if i >= 3 {
                    b"damaged!"
                } else {
                    payload.as_slice()
                };
                let headers = format!("HTTP/1.1 200 OK\r\nContent-Type: application/proto\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len());
                socket.write_all(headers.as_bytes()).await.unwrap();
                socket.write_all(bytes).await.unwrap();
            }
        });
        let manifest = core.verified_manifest("AEF").await.unwrap();
        core.sync_profile("AEF", &manifest, CancellationToken::new(), |_| {})
            .await
            .unwrap();
        let profile = core.profile_dir("AEF");
        assert_eq!(profile, selected.join("AEF"));
        assert!(!tmp.path().join("install/AEF").exists());
        let installed = profile.join(sync::approved::catalogue_path("mods/base.jar"));
        assert_eq!(std::fs::read(&installed).unwrap(), payload);
        let extra = profile.join("mods/other.jar");
        std::fs::create_dir_all(extra.parent().unwrap()).unwrap();
        std::fs::write(&extra, b"personal").unwrap();
        for file in [&installed, &cached] {
            sync::set_mode(file, 0o644);
            std::fs::write(file, b"damaged!").unwrap();
            sync::set_mode(file, 0o444);
        }
        assert_eq!(core.verify_installed("AEF").await.unwrap().len(), 1);
        assert!(core.verify_before_launch("AEF").await.unwrap().is_empty());
        assert_eq!(std::fs::read(&installed).unwrap(), payload);
        assert_eq!(std::fs::read(&extra).unwrap(), b"personal");

        // A second repair gets two corrupt responses. Do not start the game.
        for file in [&installed, &cached] {
            sync::set_mode(file, 0o644);
            std::fs::remove_file(file).unwrap();
        }
        assert!(core.verify_before_launch("AEF").await.is_err());
        assert!(sync::install_unfinished(&core.state_dir("AEF")));
        assert!(!installed.exists());
        assert_eq!(std::fs::read(&extra).unwrap(), b"personal");
        tokio::time::timeout(std::time::Duration::from_secs(3), serve).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn unfinished_install_blocks_launch_before_loading_the_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        let state_dir = core.state_dir("test");
        std::fs::create_dir_all(&state_dir).unwrap();
        let marker = state_dir.join(sync::UNFINISHED_FILE);
        let session = GameSession {
            uuid: "00000000000000000000000000000001".into(),
            name: "Player".into(),
            access_token: "access".into(),
            client_token: "client".into(),
        };
        let authlib = tmp.path().join("authlib.jar");

        let error = core
            .launch("test", &session, &authlib, "test", None, Vec::new())
            .await
            .unwrap_err();
        assert!(
            matches!(error, CoreError::Launch(message) if message.starts_with("read profile:"))
        );

        for directory in [false, true] {
            if directory {
                std::fs::create_dir(&marker).unwrap();
            } else {
                std::fs::write(&marker, b"").unwrap();
            }
            let error = core
                .launch("test", &session, &authlib, "test", None, Vec::new())
                .await
                .unwrap_err();
            assert!(
                matches!(error, CoreError::Launch(message) if message.contains("установка сборки не завершена"))
            );
            assert!(marker.exists());
            assert!(!state_dir.join("natives").exists());
            if directory {
                std::fs::remove_dir(&marker).unwrap();
            } else {
                std::fs::remove_file(&marker).unwrap();
            }
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(state_dir.join("missing"), &marker).unwrap();
            let error = core
                .launch("test", &session, &authlib, "test", None, Vec::new())
                .await
                .unwrap_err();
            assert!(
                matches!(error, CoreError::Launch(message) if message.contains("установка сборки не завершена"))
            );
            assert!(std::fs::symlink_metadata(&marker).unwrap().is_symlink());
            assert!(!state_dir.join("natives").exists());
            std::fs::remove_file(&marker).unwrap();
        }

        let error = core
            .launch("test", &session, &authlib, "test", None, Vec::new())
            .await
            .unwrap_err();
        assert!(
            matches!(error, CoreError::Launch(message) if message.starts_with("read profile:"))
        );

        std::fs::remove_dir(&state_dir).unwrap();
        assert!(!sync::install_unfinished(&state_dir));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path(), &state_dir).unwrap();
            assert!(sync::install_unfinished(&state_dir));
            std::fs::remove_file(&state_dir).unwrap();
        }

        std::fs::write(&state_dir, b"not a directory").unwrap();
        let error = core
            .launch("test", &session, &authlib, "test", None, Vec::new())
            .await
            .unwrap_err();
        assert!(
            matches!(error, CoreError::Launch(message) if message.contains("установка сборки не завершена"))
        );
    }

    #[test]
    fn invalid_refresh_key_is_a_storage_error_and_is_not_replaced() {
        let home = tempfile::tempdir().unwrap();
        let core = test_core(home.path());
        let file = core.paths.config_dir.join("universe-refresh-key");
        std::fs::write(&file, "partial").unwrap();
        assert!(matches!(core.refresh_attempt("original"), Err(CoreError::Io(_))));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "partial");
    }

    #[test]
    fn refresh_attempt_is_local_and_changes_with_the_credential() {
        let first = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let core = test_core(first.path());
        let value = core.refresh_attempt("original").unwrap();
        assert_eq!(value.len(), 64);
        assert!(value == test_core(first.path()).refresh_attempt("original").unwrap());
        assert!(value != test_core(other.path()).refresh_attempt("original").unwrap());
        assert!(value != core.refresh_attempt("next").unwrap());
        assert!(
            core.private_id("universe-refresh-key").unwrap() != core.installation_id().unwrap()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = core.paths.config_dir.join("universe-refresh-key");
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn installation_id_is_private_to_the_install_and_outlives_restarts() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let core = test_core(first.path());
        let id = core.installation_id().unwrap();
        assert!(crate::identity::valid_opaque_id(&id));
        assert_ne!(id, core.client_token);
        assert_eq!(id, test_core(first.path()).installation_id().unwrap());
        assert_ne!(id, test_core(second.path()).installation_id().unwrap());
        let file = core.paths.config_dir.join("universe-installation-id");
        std::fs::write(&file, "broken").unwrap();
        assert!(core.installation_id().is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "broken");
    }

    #[test]
    fn saved_accounts_survive_restart_and_forgetting_preserves_other_accounts() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        core.set_endpoints(vec![EndpointConfig {
            id: "main".into(),
            base_url: "http://127.0.0.1:8099".into(),
        }])
        .unwrap();
        let account = |uuid: &str| crate::config::SelectedAccount {
            owner_id: None,
            endpoint_id: "main".into(),
            uuid: uuid.into(),
            name: uuid.into(),
        };
        core.remember_account(account("alice")).unwrap();
        core.remember_account(account("bob")).unwrap();
        core.remember_account(account("alice")).unwrap();
        let saved = ClientConfig::load(&core.paths.config_file()).unwrap();
        assert_eq!(saved.accounts().len(), 2);
        assert_eq!(saved.selected_account.unwrap().uuid, "alice");
        core.forget_account("bob").unwrap();
        assert_eq!(
            core.config().selected_account.as_ref().unwrap().uuid,
            "alice"
        );
        core.remember_account(account("bob")).unwrap();
        core.forget_account("bob").unwrap();
        let saved = ClientConfig::load(&core.paths.config_file()).unwrap();
        assert!(saved.selected_account.is_none());
        assert_eq!(saved.accounts(), vec![account("alice")]);
    }

    #[test]
    fn replacing_retired_characters_preserves_unrelated_logins_after_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        core.set_endpoints(
            ["main", "other"]
                .map(|id| EndpointConfig {
                    id: id.into(),
                    base_url: format!("https://{id}.example"),
                })
                .to_vec(),
        )
        .unwrap();
        let account =
            |uuid: &str, endpoint: &str, owner: Option<&str>| crate::config::SelectedAccount {
                owner_id: owner.map(str::to_owned),
                endpoint_id: endpoint.into(),
                uuid: uuid.into(),
                name: uuid.into(),
            };
        let keep = [
            account("legacy", "main", None),
            account("foreign", "main", Some("two")),
            account("elsewhere", "other", Some("one")),
            account("active", "main", Some("one")),
        ];
        for saved in &keep {
            core.remember_account(saved.clone()).unwrap();
        }
        core.remember_account(account("deleted", "main", Some("one")))
            .unwrap();
        let new = account("new", "main", Some("one"));
        core.remember_replacing(
            new.clone(),
            &["legacy", "foreign", "elsewhere", "deleted"].map(String::from),
        )
        .unwrap();
        let saved = ClientConfig::load(&core.paths.config_file()).unwrap();
        assert_eq!(
            saved.accounts(),
            [vec![new.clone()], keep.to_vec()].concat()
        );
        assert_eq!(saved.selected_account, Some(new));
    }

    #[test]
    fn failed_account_save_does_not_replace_active_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        std::fs::create_dir_all(core.paths.config_file()).unwrap();
        let result = core.remember_account(crate::config::SelectedAccount {
            owner_id: None,
            endpoint_id: "main".into(),
            uuid: "alice".into(),
            name: "Alice".into(),
        });
        assert!(result.is_err());
        assert!(core.config().selected_account.is_none());
        assert!(core.saved_accounts().is_empty());
    }

    #[test]
    fn credential_changes_can_restore_previous_transport_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        let previous = (Some("alice-access".into()), Some("alice-machine".into()));
        core.restore_credentials(previous.clone());
        let snapshot = core.credentials();
        core.restore_credentials((Some("bob-access".into()), Some("bob-machine".into())));
        core.restore_credentials(snapshot);
        assert_eq!(core.credentials(), previous);
        core.sign_out();
        assert_eq!(core.credentials(), (None, None));
    }

    fn write_ledger(profile: &Path, hashes: &[&str]) {
        let mut ledger: sync::Ledger = BTreeMap::new();
        for (index, hash) in hashes.iter().enumerate() {
            ledger.insert(format!("mods/file{index}.bin"), ledger_entry(hash));
        }
        sync::save_ledger(&profile.join(".laminara").join(sync::LEDGER_FILE), &ledger).unwrap();
    }

    #[test]
    fn java_path_stays_inside_the_profile() {
        let root = Path::new("/games/Adventure");
        assert_eq!(
            joined_within(root, "runtime/windows-x64/bin/javaw.exe"),
            Some(root.join("runtime/windows-x64/bin/javaw.exe"))
        );
        assert_eq!(joined_within(root, "../../../../usr/bin/java"), None);
        assert_eq!(joined_within(root, "runtime/../../evil/java"), None);
        assert_eq!(joined_within(root, r"..\windows\system32\java"), None);
        assert_eq!(joined_within(root, ""), None);
    }

    #[test]
    fn the_injector_that_came_with_the_build_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let fallback = tmp.path().join(AUTHLIB_INJECTOR_NAME);
        std::fs::write(&fallback, b"local").unwrap();

        assert_eq!(authlib_from(&profile, &fallback).unwrap(), fallback);

        let shipped = profile.join(AUTHLIB_INJECTOR_NAME);
        std::fs::write(&shipped, b"signed").unwrap();
        assert_eq!(authlib_from(&profile, &fallback).unwrap(), shipped);

        std::fs::remove_file(&shipped).unwrap();
        std::fs::remove_file(&fallback).unwrap();
        assert!(authlib_from(&profile, &fallback).is_err());
    }

    #[tokio::test]
    async fn offload_returns_the_worker_result() {
        let value = offload(|| Ok::<u8, CoreError>(7)).await;
        assert!(matches!(value, Ok(7)));
    }

    #[tokio::test]
    async fn offload_survives_a_panicking_worker() {
        let value: Result<u8, CoreError> = offload(|| panic!("worker failed")).await;
        assert!(matches!(value, Err(CoreError::Io(_))));
    }

    #[tokio::test]
    async fn verify_installed_accepts_read_only_and_reports_broken_immutables() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        let profile = core.profile_dir("Adventure");
        std::fs::create_dir_all(profile.join(".laminara")).unwrap();
        let expected = blake3::hash(b"intact").to_hex().to_string();
        write_ledger(&profile, &[&expected, &expected, "missing"]);

        for (name, contents) in [
            ("file0.bin", &b"intact"[..]),
            ("file1.bin", &b"broken"[..]),
        ] {
            let path = profile.join("mods").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
        }
        sync::set_mode(&profile.join("mods/file0.bin"), 0o444);
        sync::set_mode(&profile.join("mods/file1.bin"), 0o444);

        let mut broken = core.verify_installed("Adventure").await.unwrap();
        broken.sort();
        assert_eq!(
            broken,
            vec!["mods/file1.bin".to_string(), "mods/file2.bin".to_string(),]
        );
    }

    #[tokio::test]
    async fn collect_garbage_keeps_objects_named_by_a_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());

        let profile = core.profile_dir("Adventure");
        std::fs::create_dir_all(profile.join(".laminara")).unwrap();
        write_ledger(&profile, &["kept"]);

        let objects = tmp.path().join("data/objects/blake3/ab/cd");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::write(objects.join("kept"), b"kept").unwrap();
        std::fs::write(objects.join("dropped"), b"dropped").unwrap();

        let removed = core.collect_garbage().await.unwrap();

        assert_eq!(removed, 1);
        assert!(objects.join("kept").exists());
        assert!(!objects.join("dropped").exists());
    }
}
