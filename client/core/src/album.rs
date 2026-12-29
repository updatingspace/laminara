//! Reads the photo album from its own address, apart from the game files.

use std::time::Duration;

use ed25519_dalek::{Signature, VerifyingKey};
use url::Url;

use crate::identity::{is_loopback, safe_url};

const MANIFEST_BYTES: usize = 256 << 10;

/// Why the album could not be confirmed as current.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AlbumTrouble {
    #[error("the album is unreachable: {0}")]
    Unreachable(String),
    #[error("the album server failed: {0}")]
    ServerFailed(String),
    #[error("the album list is not trusted: {0}")]
    Untrusted(String),
    #[error("the photo {0} does not match the list")]
    Damaged(String),
    #[error("the download was cut: {0}")]
    Interrupted(String),
    #[error("the disk refused: {0}")]
    Storage(String),
}

/// The list carries a detached Ed25519 signature in `manifest.json.sig`. Only an
/// album on this computer may go without a key.
pub struct AlbumSource {
    base: Url,
    key: Option<VerifyingKey>,
    http: reqwest::Client,
}

impl AlbumSource {
    pub fn new(base: &str, public_key_hex: &str) -> Result<Self, String> {
        let mut base = safe_url(base.trim()).ok_or("the album address must use https")?;
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let key = match public_key_hex.trim() {
            "" if is_loopback(&base) => None,
            "" => return Err("the album needs a public key".into()),
            text => {
                let bytes: [u8; 32] = hex::decode(text)
                    .ok()
                    .and_then(|bytes| bytes.try_into().ok())
                    .ok_or("the album key is malformed")?;
                Some(VerifyingKey::from_bytes(&bytes).map_err(|error| error.to_string())?)
            }
        };
        let mut builder = reqwest::Client::builder()
            .use_rustls_tls()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20));
        if is_loopback(&base) {
            builder = builder.no_proxy();
        }
        Ok(Self {
            base,
            key,
            http: builder.build().map_err(|error| error.to_string())?,
        })
    }

    async fn fetch(
        &self,
        name: &str,
        limit: usize,
        on_bytes: impl Fn(u64),
    ) -> Result<Vec<u8>, AlbumTrouble> {
        let failed = |why: &str| AlbumTrouble::ServerFailed(format!("{name}: {why}"));
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| failed("bad address"))?
            .pop_if_empty()
            .push(name);
        let mut response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|error| AlbumTrouble::Unreachable(error.without_url().to_string()))?;
        if response.status().as_u16() != 200 {
            return Err(failed(&format!("http {}", response.status().as_u16())));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| AlbumTrouble::Interrupted(error.without_url().to_string()))?
        {
            if body.len() + chunk.len() > limit {
                return Err(failed("too large"));
            }
            body.extend_from_slice(&chunk);
            on_bytes(body.len() as u64);
        }
        Ok(body)
    }

    pub async fn manifest(&self) -> Result<Vec<u8>, AlbumTrouble> {
        let text = self.fetch("manifest.json", MANIFEST_BYTES, |_| {}).await?;
        if let Some(key) = &self.key {
            let signature = self.fetch("manifest.json.sig", 1024, |_| {}).await?;
            verify(key, &text, &signature).map_err(AlbumTrouble::Untrusted)?;
        }
        Ok(text)
    }

    pub async fn photo(
        &self,
        name: &str,
        limit: usize,
        on_bytes: impl Fn(u64),
    ) -> Result<Vec<u8>, AlbumTrouble> {
        self.fetch(name, limit, on_bytes).await
    }
}

fn verify(key: &VerifyingKey, text: &[u8], signature: &[u8]) -> Result<(), String> {
    let bytes: [u8; 64] = std::str::from_utf8(signature)
        .ok()
        .and_then(|text| hex::decode(text.trim()).ok())
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or("the album signature is malformed")?;
    key.verify_strict(text, &Signature::from_bytes(&bytes))
        .map_err(|_| "the album signature does not match".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn a_signature_covers_the_exact_text() {
        let signer = SigningKey::from_bytes(&[7; 32]);
        let signature = hex::encode(signer.sign(b"list").to_bytes());
        let key = signer.verifying_key();
        assert!(verify(&key, b"list", signature.as_bytes()).is_ok());
        assert!(verify(&key, b"lisT", signature.as_bytes()).is_err());
        assert!(verify(&key, b"list", b"").is_err());
    }

    #[test]
    fn a_remote_album_needs_a_key() {
        assert!(AlbumSource::new("https://static.example/album", "").is_err());
        assert!(AlbumSource::new("https://static.example/album", "zz").is_err());
        assert!(AlbumSource::new("http://static.example/album", "").is_err());
        assert!(AlbumSource::new("http://127.0.0.1:1/album", "").is_ok());
        let key = hex::encode(SigningKey::from_bytes(&[7; 32]).verifying_key().to_bytes());
        assert!(AlbumSource::new("https://static.example/album", &key).is_ok());
    }
}
