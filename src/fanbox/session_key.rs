//! The key FANBOX asks a session to register before it sends posts. The
//! session proves it holds the key by signing a challenge (ECDSA P-256 with
//! SHA-256). The caller keeps the key and decides when one is registered; no
//! key is registered here on its own.
use super::{client::*, parse::malformed};
use crate::{PixivError, PixivErrorKind};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde_json::{Value, json};

/// The longest challenge signed; one is a short token.
const CHALLENGE_LIMIT: usize = 4096;

/// What a request of the exchange sends besides its signature.
#[derive(Clone, Copy, PartialEq)]
enum Exchange {
    Register,
    Prove,
}

impl FanboxApi {
    /// A new key for [`FanboxApi::register_session_key`]: a secret, to be kept
    /// like the session itself.
    pub async fn create_session_key(&self) -> Result<String, PixivError> {
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .map(|key| STANDARD.encode(key.as_ref()))
            .map_err(|_| key_error())
    }

    /// Registers `key` for this session, which must belong to `user_id`.
    /// Returns the session FANBOX replaced this one with, if it did, once that
    /// one is known to belong to the same account.
    pub async fn register_session_key(
        &self,
        key: String,
        user_id: String,
    ) -> Result<Option<String>, PixivError> {
        self.exchange(Exchange::Register, &key, &user_id).await
    }

    /// Proves that this session, which must belong to `user_id`, holds the
    /// registered `key`. Returns a replaced session like
    /// [`FanboxApi::register_session_key`].
    pub async fn prove_session_key(
        &self,
        key: String,
        user_id: String,
    ) -> Result<Option<String>, PixivError> {
        self.exchange(Exchange::Prove, &key, &user_id).await
    }

    async fn exchange(
        &self,
        exchange: Exchange,
        key: &str,
        user_id: &str,
    ) -> Result<Option<String>, PixivError> {
        if self.accepts_invalid_certs() {
            return Err(invalid("A session key needs verified connections"));
        }
        let key = key_pair(key)?;
        let started = self.session();
        let mut session = started.clone();
        let csrf = self.page_of(&mut session, user_id).await?;
        let challenge = self
            .session_post("pop.createChallenge", json!({}), &csrf, &mut session)
            .await?;
        let mut answer = json!({
            "signature": sign(&key, challenge["challenge"].as_str().ok_or_else(malformed)?)?,
            "returnTo": "https://www.fanbox.cc/",
        });
        let endpoint = match exchange {
            Exchange::Register => {
                answer["publicKey"] = public_key(&key);
                "pop.registerKey"
            }
            Exchange::Prove => "pop.verifySignature",
        };
        self.session_post(endpoint, answer, &csrf, &mut session)
            .await?;
        if session == started {
            return Ok(None);
        }
        self.page_of(&mut session, user_id).await?;
        Ok(Some(session))
    }

    /// The CSRF token of `session`, once it is known to belong to `user_id`.
    async fn page_of(&self, session: &mut String, user_id: &str) -> Result<String, PixivError> {
        let page = self.session_page(session).await?;
        match page.account {
            Some(account) if account.user_id == user_id => {}
            _ => return Err(PixivError::http_status(401, String::new())),
        }
        Ok(page.csrf)
    }
}

fn key_error() -> PixivError {
    PixivError::new(
        PixivErrorKind::InvalidEndpoint,
        "The FANBOX session key cannot be used".into(),
    )
}

fn key_pair(key: &str) -> Result<EcdsaKeyPair, PixivError> {
    let key = STANDARD.decode(key).map_err(|_| key_error())?;
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &key, &SystemRandom::new())
        .map_err(|_| key_error())
}

/// The signature of `challenge`, whose characters stand for one byte each.
fn sign(key: &EcdsaKeyPair, challenge: &str) -> Result<String, PixivError> {
    let bytes = challenge
        .chars()
        .map(|char| u8::try_from(u32::from(char)))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|_| malformed())?;
    if bytes.is_empty() || bytes.len() > CHALLENGE_LIMIT {
        return Err(malformed());
    }
    key.sign(&SystemRandom::new(), &bytes)
        .map(|signature| URL_SAFE_NO_PAD.encode(signature))
        .map_err(|_| key_error())
}

/// The public half as a JWK, the form WebCrypto exports.
fn public_key(key: &EcdsaKeyPair) -> Value {
    // 0x04, then both coordinates.
    let (x, y) = key.public_key().as_ref()[1..].split_at(32);
    json!({
        "kty": "EC",
        "crv": "P-256",
        "x": URL_SAFE_NO_PAD.encode(x),
        "y": URL_SAFE_NO_PAD.encode(y),
        "ext": true,
        "key_ops": ["verify"],
    })
}

/// The session a `Set-Cookie` header of FANBOX's API replaces the current one
/// with; none for another cookie, one that is taken away, or one that is not
/// kept to FANBOX over secure connections.
pub(super) fn replaced_session(header: &str) -> Option<String> {
    let mut parts = header.split(';').map(str::trim);
    let session = normalize_session(parts.next()?.strip_prefix("FANBOXSESSID=")?).ok()?;
    let mut secure = false;
    for part in parts {
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        match name.trim().to_ascii_lowercase().as_str() {
            "secure" => secure = true,
            "domain"
                if !matches!(
                    value.trim().trim_start_matches('.'),
                    "fanbox.cc" | "api.fanbox.cc"
                ) =>
            {
                return None;
            }
            "max-age" if value.trim().parse::<i64>().map_or(true, |age| age <= 0) => return None,
            _ => {}
        }
    }
    (secure && session != "deleted").then_some(session)
}
