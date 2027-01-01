//! Client side of the proposed UpdSpace ID contract (see UNIVERSE.md).
//!
//! The launcher never sees a password, an OAuth code or a cookie. It holds the
//! `device_code` in memory only and receives a ready launcher and game session.

use std::fmt;
use std::time::Duration;

use base64::Engine;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::account::GameSession;

const BODY_LIMIT: usize = 2 << 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const LONGEST_ATTEMPT: u64 = 900;
const SLOWEST_POLL: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    /// No address, no connection, a 5xx or a reply that breaks the contract.
    Unavailable(String),
    LoginRequired,
    AccessChanged,
    /// The stored revision is newer than the one the player edited.
    Conflict,
    SlowDown,
    Refused(String),
}

impl fmt::Display for IdentityError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(why) => write!(out, "service unavailable: {why}"),
            Self::LoginRequired => out.write_str("login required"),
            Self::AccessChanged => out.write_str("access changed"),
            Self::Conflict => out.write_str("revision conflict"),
            Self::SlowDown => out.write_str("polling too fast"),
            Self::Refused(why) => write!(out, "refused: {why}"),
        }
    }
}

impl std::error::Error for IdentityError {}

type Result<T> = std::result::Result<T, IdentityError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginIntent {
    Owner,
    SignIn,
    AddAccount,
}

#[derive(Clone, Deserialize)]
pub struct DeviceSession {
    pub device_code: String,
    pub verification_uri: String,
    pub comparison_code: String,
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_interval() -> u64 {
    2
}

#[derive(Clone, Deserialize)]
pub struct IssuedAccount {
    pub uuid: String,
    pub nickname: String,
    #[serde(default)]
    pub owner_id: Option<String>,
    /// Full, owner-scoped roster at browser approval. Older servers omit it.
    #[serde(default)]
    pub active_uuids: Option<Vec<String>>,
}

pub fn valid_opaque_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Clone, Deserialize)]
pub struct IssuedLauncher {
    pub access: String,
    pub refresh: String,
    pub expires_at_unix_ms: i64,
}

#[derive(Clone, Deserialize)]
pub struct IssuedGame {
    pub access_token: String,
    pub client_token: String,
}

#[derive(Clone, Deserialize)]
pub struct IssuedSession {
    pub account: IssuedAccount,
    pub launcher: IssuedLauncher,
    pub game: IssuedGame,
}

impl IssuedSession {
    pub fn game_session(&self) -> GameSession {
        GameSession {
            uuid: self.account.uuid.clone(),
            name: self.account.nickname.clone(),
            access_token: self.game.access_token.clone(),
            client_token: self.game.client_token.clone(),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeviceResult {
    Pending,
    Denied,
    Cancelled,
    Expired,
    Approved { session: Box<IssuedSession> },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Announcement {
    pub title: String,
    #[serde(default)]
    pub when: Option<String>,
    pub message: String,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub show_until_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PortalProject {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub destination: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub about: String,
    #[serde(default)]
    pub build: Option<String>,
    #[serde(default)]
    pub online: Option<i64>,
    #[serde(default)]
    pub memory: Vec<u32>,
    #[serde(default)]
    pub announcement: Option<Announcement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LinkedMinecraft {
    pub nickname: String,
    #[serde(default)]
    pub skin_url: Option<String>,
    #[serde(default)]
    pub slim: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Character {
    pub uuid: String,
    pub nickname: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PortalPlayer {
    /// Absent on older servers, empty until this installation has owner consent.
    #[serde(default)]
    pub characters: Option<Vec<Character>>,
    pub nickname: String,
    #[serde(default)]
    pub device_label: Option<String>,
    #[serde(default)]
    pub login_label: Option<String>,
    #[serde(default)]
    pub skin_url: Option<String>,
    #[serde(default)]
    pub slim: bool,
    #[serde(default)]
    pub linked_minecraft: Option<LinkedMinecraft>,
    #[serde(default)]
    pub revision: u64,
}

impl PortalPlayer {
    /// Display only. The cabinet shows the same six characters for this installation.
    pub fn device_hint(&self) -> Option<&str> {
        Self::suffix(&self.device_label)
    }

    pub fn login_hint(&self) -> Option<&str> {
        Self::suffix(&self.login_label)
    }

    fn suffix(value: &Option<String>) -> Option<&str> {
        value.as_deref().filter(|label| {
            label.len() == 6
                && label
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
    }

    /// A licensed skin is offered only for a confirmed link with the same nickname.
    pub fn licensed(&self) -> Option<(&str, bool)> {
        let link = self.linked_minecraft.as_ref()?;
        if link.nickname != self.nickname {
            return None;
        }
        Some((link.skin_url.as_deref()?, link.slim))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Activity {
    pub minutes: u32,
    pub distance_km: u32,
    pub achievements: u32,
    pub last_seven_days_minutes: [u32; 7],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkinOrigin {
    Linked,
    File,
    Https,
    Nickname,
}

#[derive(Deserialize)]
struct Projects {
    projects: Vec<PortalProject>,
}

#[derive(Serialize)]
struct SkinUpdate<'a> {
    source: SkinOrigin,
    slim: bool,
    png: &'a str,
}

#[derive(Clone)]
pub struct IdentityClient {
    base: Url,
    /// The only site that may ask the player to confirm a login.
    approval: Option<url::Origin>,
    http: reqwest::Client,
}

pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(name)) => name == "localhost",
        None => false,
    }
}

/// HTTPS everywhere. Plain HTTP is accepted for a stand on this computer only.
pub fn safe_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    match url.scheme() {
        "https" => Some(url),
        "http" if is_loopback(&url) => Some(url),
        _ => None,
    }
}

fn unavailable(error: impl fmt::Display) -> IdentityError {
    IdentityError::Unavailable(error.to_string())
}

impl IdentityClient {
    pub fn new(base: &str) -> Result<Self> {
        let mut base = safe_url(base.trim())
            .ok_or_else(|| unavailable("the identity address must use https"))?;
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let mut builder = reqwest::Client::builder()
            .http1_only()
            .use_rustls_tls()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(6))
            .timeout(REQUEST_TIMEOUT);
        if is_loopback(&base) {
            builder = builder.no_proxy();
        }
        Ok(Self {
            base,
            approval: None,
            http: builder.build().map_err(unavailable)?,
        })
    }

    /// Accepts confirmation pages of this site only: scheme, host and port.
    pub fn approve_at(mut self, site: &str) -> Result<Self> {
        let url = safe_url(site.trim())
            .filter(|url| url.path() == "/" && url.query().is_none() && url.fragment().is_none())
            .ok_or_else(|| unavailable("the confirmation site must be an https origin"))?;
        self.approval = Some(url.origin());
        Ok(self)
    }

    fn confirmation_page(&self, raw: &str) -> Option<Url> {
        safe_url(raw)
            .filter(|page| page.scheme() == "https" || is_loopback(&self.base))
            .filter(|page| {
                self.approval
                    .as_ref()
                    .is_none_or(|site| *site == page.origin())
            })
    }

    fn endpoint(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(segments);
        }
        url
    }

    async fn receive(&self, request: reqwest::RequestBuilder) -> Result<(u16, Vec<u8>)> {
        let mut response = request
            .send()
            .await
            .map_err(|error| unavailable(error.without_url()))?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| unavailable(error.without_url()))?
        {
            if body.len() + chunk.len() > BODY_LIMIT {
                return Err(unavailable("reply is too large"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((status, body))
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<(u16, Vec<u8>)> {
        Self::checked(self.receive(request).await?)
    }

    fn checked((status, body): (u16, Vec<u8>)) -> Result<(u16, Vec<u8>)> {
        match status {
            200..=299 => Ok((status, body)),
            401 => Err(IdentityError::LoginRequired),
            403 | 404 => Err(IdentityError::AccessChanged),
            409 | 412 => Err(IdentityError::Conflict),
            429 => Err(IdentityError::SlowDown),
            400..=499 => Err(IdentityError::Refused(format!("http {status}"))),
            _ => Err(unavailable(format!("http {status}"))),
        }
    }

    async fn json<T: DeserializeOwned>(&self, request: reqwest::RequestBuilder) -> Result<T> {
        let (_, body) = self.send(request).await?;
        serde_json::from_slice(&body).map_err(|_| unavailable("unexpected reply"))
    }

    pub async fn begin(&self, intent: LoginIntent) -> Result<DeviceSession> {
        self.begin_request(intent, None, None).await
    }

    pub async fn begin_owner_login(&self, installation_id: &str) -> Result<DeviceSession> {
        if !valid_opaque_id(installation_id) {
            return Err(unavailable("invalid installation identifier"));
        }
        match self
            .begin_request(LoginIntent::Owner, Some(installation_id), None)
            .await
        {
            Err(IdentityError::Refused(reason)) if reason == "http 400" => {
                self.begin_on_installation(installation_id, None).await
            }
            result => result,
        }
    }

    pub async fn switch_character(
        &self,
        access: &str,
        installation_id: &str,
        uuid: &str,
    ) -> Result<IssuedSession> {
        let request = self
            .http
            .post(self.endpoint(&["v1", "me", "switch"]))
            .bearer_auth(access)
            .json(&serde_json::json!({
                "installation_id": installation_id,
                "character_uuid": uuid,
            }));
        let reply: DeviceResult = self.json(request).await?;
        match reply {
            DeviceResult::Approved { session }
                if session.account.uuid == uuid
                    && session.account.active_uuids.is_some()
                    && !session.launcher.access.is_empty()
                    && !session.launcher.refresh.is_empty()
                    && !session.game.access_token.is_empty()
                    && !session.game.client_token.is_empty() =>
            {
                Ok(*session)
            }
            _ => Err(unavailable("invalid character switch reply")),
        }
    }

    /// A character may only be added to an already authenticated installation.
    pub async fn begin_on_installation(
        &self,
        installation_id: &str,
        active_access: Option<&str>,
    ) -> Result<DeviceSession> {
        if !valid_opaque_id(installation_id) {
            return Err(unavailable("invalid installation identifier"));
        }
        let intent = match active_access {
            Some("") => return Err(IdentityError::LoginRequired),
            Some(_) => LoginIntent::AddAccount,
            None => LoginIntent::SignIn,
        };
        self.begin_request(intent, Some(installation_id), active_access)
            .await
    }

    async fn begin_request(
        &self,
        intent: LoginIntent,
        installation_id: Option<&str>,
        active_access: Option<&str>,
    ) -> Result<DeviceSession> {
        let mut body = serde_json::json!({ "intent": intent });
        if let Some(id) = installation_id {
            body["installation_id"] = id.into();
        }
        let mut request = self
            .http
            .post(self.endpoint(&["v1", "device-sessions"]))
            .json(&body);
        if let Some(access) = active_access {
            request = request.bearer_auth(access);
        }
        let mut session: DeviceSession = match self.json(request).await {
            Err(IdentityError::LoginRequired) if active_access.is_some() => {
                return Err(IdentityError::LoginRequired);
            }
            Err(IdentityError::AccessChanged | IdentityError::LoginRequired) => {
                return Err(unavailable("device sessions are not served here"));
            }
            other => other?,
        };
        if session.device_code.is_empty() || session.comparison_code.is_empty() {
            return Err(unavailable("incomplete login request"));
        }
        let page = self
            .confirmation_page(&session.verification_uri)
            .ok_or_else(|| unavailable("the confirmation page is on another site"))?;
        session.verification_uri = page.into();
        session.expires_in = session.expires_in.clamp(1, LONGEST_ATTEMPT);
        session.interval = session.interval.clamp(1, SLOWEST_POLL);
        Ok(session)
    }

    pub async fn result(&self, device_code: &str) -> Result<DeviceResult> {
        self.json(
            self.http
                .post(self.endpoint(&["v1", "device-sessions", "result"]))
                .json(&serde_json::json!({ "device_code": device_code })),
        )
        .await
    }

    pub async fn cancel(&self, device_code: &str) -> Result<()> {
        self.send(
            self.http
                .post(self.endpoint(&["v1", "device-sessions", "cancel"]))
                .json(&serde_json::json!({ "device_code": device_code })),
        )
        .await
        .map(drop)
    }

    pub async fn record_activity(&self, access: &str) -> Result<()> {
        self.send(
            self.http
                .post(self.endpoint(&["v1", "session", "activity"]))
                .bearer_auth(access),
        )
        .await
        .map(drop)
    }

    /// Validate the game credentials immediately before starting the game.
    /// Only an expired token is rotated. A retry must reuse the operation ID.
    pub async fn renew_game(
        &self,
        access: &str,
        game: &GameSession,
        operation: &str,
    ) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Replacement {
            access_token: String,
            client_token: String,
            expires_at_unix_ms: i64,
        }
        let request = self
            .http
            .post(self.endpoint(&["v1", "session", "game-renew"]))
            .bearer_auth(access)
            .header("Idempotency-Key", operation)
            .json(&serde_json::json!({
                "access_token": game.access_token,
                "client_token": game.client_token,
            }));
        let (status, body) = self.receive(request).await?;
        match status {
            204 => Ok(None),
            200 => {
                let next: Replacement = serde_json::from_slice(&body)
                    .map_err(|_| unavailable("unexpected game renewal reply"))?;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                if next.client_token != game.client_token
                    || next.access_token.is_empty()
                    || next.access_token.len() > 256
                    || next.access_token.contains(['\n', '\r'])
                    || next.expires_at_unix_ms <= now
                {
                    return Err(unavailable("invalid game renewal reply"));
                }
                Ok(Some(next.access_token))
            }
            401 => Err(IdentityError::LoginRequired),
            403 => Err(IdentityError::AccessChanged),
            429 => Err(IdentityError::SlowDown),
            _ => Err(unavailable(format!("game renewal http {status}"))),
        }
    }

    pub async fn authorize_verified(
        &self,
        access: &str,
        project: &str,
        digest: &str,
    ) -> Result<()> {
        self.send(
            self.http
                .post(self.endpoint(&["v1", "projects", project, "launch"]))
                .header("X-Universe-Platform", crate::platform::current() as u32)
                .header("X-Universe-Manifest", digest)
                .bearer_auth(access),
        )
        .await
        .map(drop)
    }

    /// Ends one launcher login. Other logins and the portal session stay.
    pub async fn revoke(&self, access: &str) -> Result<()> {
        self.send(
            self.http
                .post(self.endpoint(&["v1", "session", "revoke"]))
                .bearer_auth(access),
        )
        .await
        .map(drop)
    }

    pub async fn projects(&self, access: &str) -> Result<Vec<PortalProject>> {
        let reply: Projects = self
            .json(
                self.http
                    .get(self.endpoint(&["v1", "me", "projects"]))
                    .bearer_auth(access),
            )
            .await?;
        Ok(reply.projects)
    }

    /// Upgrade a saved session without a new approval or a lifetime extension.
    pub async fn player_on_installation(
        &self,
        access: &str,
        installation_id: &str,
        version: &str,
    ) -> Result<PortalPlayer> {
        if !valid_opaque_id(installation_id) {
            return self.player(access).await;
        }
        let request = self
            .http
            .post(self.endpoint(&["v1", "me", "player"]))
            .bearer_auth(access)
            .json(&serde_json::json!({
                "installation_id": installation_id,
                "platform": std::env::consts::OS,
                "version": version,
            }));
        let reply = self.receive(request).await?;
        // A previous API only accepts GET. Keep the profile readable on a
        // conflicting installation too, without trying to move its binding.
        if matches!(reply.0, 404 | 405 | 409) {
            return self.player(access).await;
        }
        let (_, body) = Self::checked(reply)?;
        serde_json::from_slice(&body).map_err(|_| unavailable("unexpected reply"))
    }

    pub async fn player(&self, access: &str) -> Result<PortalPlayer> {
        self.json(
            self.http
                .get(self.endpoint(&["v1", "me", "player"]))
                .bearer_auth(access),
        )
        .await
    }

    pub async fn activity(&self, access: &str, project: &str) -> Result<Option<Activity>> {
        let request = self
            .http
            .get(self.endpoint(&["v1", "projects", project, "activity"]))
            .bearer_auth(access);
        let (status, body) = self.send(request).await?;
        if status == 204 {
            return Ok(None);
        }
        serde_json::from_slice(&body).map_err(|_| unavailable("unexpected reply"))
    }

    pub async fn save_skin(
        &self,
        access: &str,
        source: SkinOrigin,
        slim: bool,
        png: &[u8],
        revision: u64,
    ) -> Result<PortalPlayer> {
        let png = base64::engine::general_purpose::STANDARD.encode(png);
        self.json(
            self.http
                .put(self.endpoint(&["v1", "me", "skin"]))
                .bearer_auth(access)
                .header("If-Match", format!("\"{revision}\""))
                .json(&SkinUpdate {
                    source,
                    slim,
                    png: &png,
                }),
        )
        .await
    }

    /// The service repeats the access check for this one start.
    pub async fn authorize_launch(&self, access: &str, project: &str) -> Result<()> {
        self.send(
            self.http
                .post(self.endpoint(&["v1", "projects", project, "launch"]))
                .bearer_auth(access),
        )
        .await
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_is_allowed_only_on_this_computer() {
        assert!(safe_url("https://id.example.com").is_some());
        assert!(safe_url("http://127.0.0.1:18146").is_some());
        assert!(safe_url("http://localhost:1").is_some());
        assert!(safe_url("http://id.example.com").is_none());
        assert!(safe_url("http://127.0.0.1.example.com").is_none());
        assert!(safe_url("https://user:pass@example.com").is_none());
        assert!(safe_url("file:///etc/hosts").is_none());
    }

    #[test]
    fn only_the_configured_site_may_confirm_a_login() {
        let client = IdentityClient::new("https://api.example.com")
            .unwrap()
            .approve_at("https://portal.example.com")
            .unwrap();
        let accepts = |page: &str| client.confirmation_page(page).is_some();
        assert!(accepts("https://portal.example.com/universe/approve/a"));
        assert!(accepts("https://portal.example.com:443/universe/approve/a"));
        assert!(!accepts(
            "https://portal.example.com:8443/universe/approve/a"
        ));
        assert!(!accepts("https://portal.example.com.evil.example/a"));
        assert!(!accepts("https://api.example.com/a"));
        assert!(!accepts("http://portal.example.com/a"));
        for site in [
            "https://portal.example.com/path",
            "http://portal.example.com",
            "",
        ] {
            let client = IdentityClient::new("https://api.example.com").unwrap();
            assert!(client.approve_at(site).is_err(), "{site}");
        }
    }

    #[test]
    fn a_project_id_cannot_change_the_path() {
        let client = IdentityClient::new("https://id.example.com/api").unwrap();
        assert_eq!(
            client
                .endpoint(&["v1", "projects", "../me", "launch"])
                .as_str(),
            "https://id.example.com/api/v1/projects/..%2Fme/launch"
        );
    }

    #[test]
    fn device_hint_only_displays_the_public_suffix() {
        let mut player: PortalPlayer = serde_json::from_str(r#"{"nickname":"Rowan"}"#).unwrap();
        assert_eq!(player.device_hint(), None);
        for invalid in [
            "",
            "abc",
            "aa\nabc",
            "abcdef0123456789abcdef0123456789",
            "xyz123",
        ] {
            player.device_label = Some(invalid.into());
            assert_eq!(player.device_hint(), None);
        }
        player.device_label = Some("01a3bc".into());
        assert_eq!(player.device_hint(), Some("01a3bc"));
    }

    #[test]
    fn licence_needs_a_link_the_same_name_and_a_skin() {
        let mut player = PortalPlayer {
            characters: None,
            device_label: None,
            login_label: None,
            nickname: "Rowan".into(),
            skin_url: None,
            slim: false,
            linked_minecraft: Some(LinkedMinecraft {
                nickname: "Rowan".into(),
                skin_url: Some("https://t.example/s.png".into()),
                slim: true,
            }),
            revision: 1,
        };
        assert!(player.licensed().is_some());
        player.nickname = "Other".into();
        assert!(player.licensed().is_none());
        player.nickname = "Rowan".into();
        player.linked_minecraft.as_mut().unwrap().skin_url = None;
        assert!(player.licensed().is_none());
    }
}
