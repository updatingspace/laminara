//! Downloads of skin pictures the player asked for.

use std::time::Duration;

use base64::Engine;
use serde::Deserialize;
use url::Url;

use crate::error::CoreError;
use crate::identity::is_loopback;

pub const SKIN_BYTES: usize = 1 << 20;
const PROFILE_BYTES: usize = 64 << 10;
const TIMEOUT: Duration = Duration::from_secs(9);
const NAME_API: &str = "https://api.minecraftservices.com/minecraft/profile/lookup/name/";
const SESSION_API: &str = "https://sessionserver.mojang.com/session/minecraft/profile/";

fn failed(message: impl ToString) -> CoreError {
    CoreError::App {
        code: "skin".into(),
        message: message.to_string(),
    }
}

async fn fetch(url: Url, limit: usize) -> Result<Vec<u8>, CoreError> {
    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT);
    if is_loopback(&url) {
        builder = builder.no_proxy();
    }
    let client = builder.build().map_err(failed)?;
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|error| failed(error.without_url()))?;
    if response.status().as_u16() != 200 {
        return Err(failed(format!("http {}", response.status().as_u16())));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| failed(error.without_url()))?
    {
        if body.len() + chunk.len() > limit {
            return Err(failed("reply is too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// An address typed by the player: HTTPS without credentials or redirects.
pub async fn from_link(raw: &str) -> Result<Vec<u8>, CoreError> {
    let url = Url::parse(raw.trim()).map_err(failed)?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err(failed("only https links are accepted"));
    }
    fetch(url, SKIN_BYTES).await
}

/// A texture named by the profile service or by Laminara itself.
pub async fn from_service(raw: &str) -> Result<Vec<u8>, CoreError> {
    let mut url = Url::parse(raw).map_err(failed)?;
    if url.scheme() == "http" && url.host_str() == Some("textures.minecraft.net") {
        url.set_scheme("https").map_err(|()| failed("bad link"))?;
    }
    if url.scheme() != "https" && !is_loopback(&url) {
        return Err(failed("only https textures are accepted"));
    }
    fetch(url, SKIN_BYTES).await
}

pub fn is_nickname(name: &str) -> bool {
    (3..=16).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[derive(Deserialize)]
struct Named {
    id: String,
}

#[derive(Deserialize)]
struct Profile {
    properties: Vec<Property>,
}

#[derive(Deserialize)]
struct Property {
    name: String,
    value: String,
}

fn skin_of(profile: &[u8]) -> Option<(String, bool)> {
    let profile: Profile = serde_json::from_slice(profile).ok()?;
    let property = profile
        .properties
        .into_iter()
        .find(|property| property.name == "textures")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(property.value.trim())
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    let skin = value.get("textures")?.get("SKIN")?;
    let slim = skin
        .pointer("/metadata/model")
        .and_then(|model| model.as_str())
        == Some("slim");
    Some((skin.get("url")?.as_str()?.to_string(), slim))
}

/// The public skin of a Minecraft account. It says nothing about ownership.
pub async fn from_nickname(name: &str) -> Result<(Vec<u8>, bool), CoreError> {
    if !is_nickname(name) {
        return Err(failed("not a Minecraft nickname"));
    }
    let found = fetch(
        Url::parse(&format!("{NAME_API}{name}")).map_err(failed)?,
        PROFILE_BYTES,
    )
    .await?;
    let id = serde_json::from_slice::<Named>(&found).map_err(failed)?.id;
    if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(failed("unexpected profile id"));
    }
    let profile = fetch(
        Url::parse(&format!("{SESSION_API}{id}")).map_err(failed)?,
        PROFILE_BYTES,
    )
    .await?;
    let (url, slim) = skin_of(&profile).ok_or_else(|| failed("the profile has no skin"))?;
    Ok((from_service(&url).await?, slim))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nicknames_follow_minecraft_rules() {
        assert!(is_nickname("MHF_Chest"));
        for bad in ["ab", "seventeen_letters", "имя", "a/b", "../x"] {
            assert!(!is_nickname(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn links_with_credentials_or_plain_http_never_leave() {
        for bad in [
            "http://example.com/a.png",
            "https://a:b@example.com/a.png",
            "file:///x",
            "nope",
        ] {
            assert!(from_link(bad).await.is_err(), "{bad}");
        }
    }
}
