//! EdDSA (Ed25519) JWT SSO verification against a cached remote JWKS endpoint.
//!
//! Enabled only when `ATLAS_SSO_JWKS_URL`, `ATLAS_SSO_ISSUER`, `ATLAS_SSO_AUDIENCE`,
//! and `ATLAS_SSO_ALLOWED_SUBS` are all configured (fails closed otherwise).
//! Verified tokens receive a read-only `media` + `media:search` service principal.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;
use tokio::sync::RwLock;

use crate::config::SsoConfig;

const JWKS_TTL: Duration = Duration::from_secs(300);
const JWKS_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);
const CLOCK_SKEW_SECS: i64 = 30;

#[derive(Default)]
pub struct SsoVerifier {
    inner: Option<ConfiguredSso>,
}

struct ConfiguredSso {
    jwks_url: String,
    issuer: String,
    audience: String,
    allowed_subs: HashSet<String>,
    http: reqwest::Client,
    cache: RwLock<JwksCache>,
}

#[derive(Default)]
struct JwksCache {
    keys: HashMap<String, Vec<u8>>,
    fetched_at: Option<Instant>,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    kid: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AudClaim {
    One(String),
    Many(Vec<String>),
}

impl AudClaim {
    fn contains(&self, expected: &str) -> bool {
        match self {
            Self::One(s) => s == expected,
            Self::Many(list) => list.iter().any(|s| s == expected),
        }
    }
}

#[derive(Deserialize)]
struct JwtClaims {
    iss: String,
    aud: AudClaim,
    sub: String,
    exp: i64,
    #[serde(default)]
    nbf: Option<i64>,
}

#[derive(Deserialize)]
struct JwksResponse {
    keys: Vec<JwkEntry>,
}

#[derive(Deserialize)]
struct JwkEntry {
    kty: String,
    crv: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    key_use: Option<String>,
    kid: Option<String>,
    x: Option<String>,
}

impl SsoVerifier {
    pub fn from_config(cfg: Option<&SsoConfig>) -> Self {
        let Some(cfg) = cfg else {
            return Self::default();
        };
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        Self {
            inner: Some(ConfiguredSso {
                jwks_url: cfg.jwks_url.clone(),
                issuer: cfg.issuer.clone(),
                audience: cfg.audience.clone(),
                allowed_subs: cfg.allowed_subs.iter().cloned().collect(),
                http,
                cache: RwLock::new(JwksCache::default()),
            }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Verifies an EdDSA JWT and returns the validated `sub` claim.
    pub async fn verify_jwt(&self, token: &str, now: DateTime<Utc>) -> Option<String> {
        let sso = self.inner.as_ref()?;
        let (header_b64, payload_b64, sig_b64) = split_jwt(token)?;

        let header: JwtHeader = decode_json_part(header_b64)?;
        if header.alg != "EdDSA" {
            return None;
        }

        let claims: JwtClaims = decode_json_part(payload_b64)?;
        let now_ts = now.timestamp();
        if claims.iss != sso.issuer
            || !claims.aud.contains(&sso.audience)
            || !sso.allowed_subs.contains(&claims.sub)
            || claims.exp + CLOCK_SKEW_SECS <= now_ts
        {
            return None;
        }
        if let Some(nbf) = claims.nbf
            && nbf > now_ts + CLOCK_SKEW_SECS
        {
            return None;
        }

        let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64).ok()?;
        let pub_bytes = sso.lookup_key(header.kid.as_deref()).await?;

        let signing_input = format!("{header_b64}.{payload_b64}");
        UnparsedPublicKey::new(&ED25519, &pub_bytes)
            .verify(signing_input.as_bytes(), &sig_bytes)
            .ok()?;

        Some(claims.sub)
    }
}

impl ConfiguredSso {
    async fn lookup_key(&self, kid: Option<&str>) -> Option<Vec<u8>> {
        let now = Instant::now();
        {
            let guard = self.cache.read().await;
            let fresh = guard
                .fetched_at
                .is_some_and(|t| now.saturating_duration_since(t) < JWKS_TTL);
            if fresh && let Some(key) = select_key(&guard.keys, kid) {
                return Some(key);
            }
        }

        // Refresh JWKS if stale or unknown kid (respecting cooldown for unknown kids).
        let should_fetch = {
            let guard = self.cache.read().await;
            match guard.fetched_at {
                None => true,
                Some(t) => {
                    let age = now.saturating_duration_since(t);
                    age >= JWKS_TTL
                        || (select_key(&guard.keys, kid).is_none() && age >= JWKS_REFRESH_COOLDOWN)
                }
            }
        };

        if should_fetch {
            match self.fetch_jwks().await {
                Ok(keys) => {
                    let mut guard = self.cache.write().await;
                    guard.keys = keys;
                    guard.fetched_at = Some(Instant::now());
                }
                Err(e) => {
                    tracing::warn!("sso: failed to refresh JWKS from {}: {e}", self.jwks_url);
                }
            }
        }

        let guard = self.cache.read().await;
        select_key(&guard.keys, kid)
    }

    async fn fetch_jwks(&self) -> Result<HashMap<String, Vec<u8>>, String> {
        let resp = self
            .http
            .get(&self.jwks_url)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let body: JwksResponse = resp.json().await.map_err(|e| e.to_string())?;
        Ok(parse_jwks_entries(body.keys))
    }
}

fn select_key(keys: &HashMap<String, Vec<u8>>, kid: Option<&str>) -> Option<Vec<u8>> {
    match kid {
        Some(k) => keys.get(k).cloned(),
        None if keys.len() == 1 => keys.values().next().cloned(),
        None => None,
    }
}

fn parse_jwks_entries(entries: Vec<JwkEntry>) -> HashMap<String, Vec<u8>> {
    let mut out = HashMap::new();
    for entry in entries {
        if entry.kty != "OKP" || entry.crv.as_deref() != Some("Ed25519") {
            continue;
        }
        if let Some(ref alg) = entry.alg
            && alg != "EdDSA"
        {
            continue;
        }
        if let Some(ref u) = entry.key_use
            && u != "sig"
        {
            continue;
        }
        let (Some(kid), Some(x)) = (entry.kid, entry.x) else {
            continue;
        };
        if let Ok(bytes) = URL_SAFE_NO_PAD.decode(x)
            && bytes.len() == 32
        {
            out.insert(kid, bytes);
        }
    }
    out
}

fn split_jwt(token: &str) -> Option<(&str, &str, &str)> {
    let mut parts = token.split('.');
    let h = parts.next()?;
    let p = parts.next()?;
    let s = parts.next()?;
    if parts.next().is_some() || h.is_empty() || p.is_empty() || s.is_empty() {
        return None;
    }
    Some((h, p, s))
}

fn decode_json_part<T: serde::de::DeserializeOwned>(part: &str) -> Option<T> {
    let bytes = URL_SAFE_NO_PAD.decode(part).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn make_verifier_with_key(kid: &str, pub_bytes: &[u8]) -> SsoVerifier {
        let mut keys = HashMap::new();
        keys.insert(kid.to_string(), pub_bytes.to_vec());
        let mut allowed_subs = HashSet::new();
        allowed_subs.insert("user_123".to_string());
        SsoVerifier {
            inner: Some(ConfiguredSso {
                jwks_url: "https://issuer.example/.well-known/jwks.json".into(),
                issuer: "https://issuer.example".into(),
                audience: "atlas".into(),
                allowed_subs,
                http: reqwest::Client::new(),
                cache: RwLock::new(JwksCache {
                    keys,
                    fetched_at: Some(Instant::now()),
                }),
            }),
        }
    }

    fn sign_jwt(
        kp: &Ed25519KeyPair,
        header: serde_json::Value,
        claims: serde_json::Value,
    ) -> String {
        let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
        let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
        let signing_input = format!("{h}.{p}");
        let sig = kp.sign(signing_input.as_bytes());
        let s = URL_SAFE_NO_PAD.encode(sig.as_ref());
        format!("{signing_input}.{s}")
    }

    #[tokio::test]
    async fn verifies_valid_eddsa_jwt_and_rejects_bad_claims_or_sig() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let verifier = make_verifier_with_key("k1", kp.public_key().as_ref());
        let now = Utc::now();
        let exp = now.timestamp() + 900;

        // Valid string aud
        let good = sign_jwt(
            &kp,
            serde_json::json!({"alg": "EdDSA", "typ": "JWT", "kid": "k1"}),
            serde_json::json!({"iss": "https://issuer.example", "aud": "atlas", "sub": "user_123", "exp": exp}),
        );
        assert_eq!(
            verifier.verify_jwt(&good, now).await.as_deref(),
            Some("user_123")
        );

        // Valid array aud
        let good_arr = sign_jwt(
            &kp,
            serde_json::json!({"alg": "EdDSA", "kid": "k1"}),
            serde_json::json!({"iss": "https://issuer.example", "aud": ["other", "atlas"], "sub": "user_123", "exp": exp}),
        );
        assert_eq!(
            verifier.verify_jwt(&good_arr, now).await.as_deref(),
            Some("user_123")
        );

        // Tampered signature
        let tampered = format!("{good}A");
        assert!(verifier.verify_jwt(&tampered, now).await.is_none());

        // Wrong alg
        let wrong_alg = sign_jwt(
            &kp,
            serde_json::json!({"alg": "HS256", "kid": "k1"}),
            serde_json::json!({"iss": "https://issuer.example", "aud": "atlas", "sub": "user_123", "exp": exp}),
        );
        assert!(verifier.verify_jwt(&wrong_alg, now).await.is_none());

        // Expired beyond skew
        let expired = sign_jwt(
            &kp,
            serde_json::json!({"alg": "EdDSA", "kid": "k1"}),
            serde_json::json!({"iss": "https://issuer.example", "aud": "atlas", "sub": "user_123", "exp": now.timestamp() - 60}),
        );
        assert!(verifier.verify_jwt(&expired, now).await.is_none());

        // Wrong aud
        let wrong_aud = sign_jwt(
            &kp,
            serde_json::json!({"alg": "EdDSA", "kid": "k1"}),
            serde_json::json!({"iss": "https://issuer.example", "aud": "orin", "sub": "user_123", "exp": exp}),
        );
        assert!(verifier.verify_jwt(&wrong_aud, now).await.is_none());

        // Wrong sub
        let wrong_sub = sign_jwt(
            &kp,
            serde_json::json!({"alg": "EdDSA", "kid": "k1"}),
            serde_json::json!({"iss": "https://issuer.example", "aud": "atlas", "sub": "other_user", "exp": exp}),
        );
        assert!(verifier.verify_jwt(&wrong_sub, now).await.is_none());

        // Disabled verifier fails closed
        assert!(
            SsoVerifier::default()
                .verify_jwt(&good, now)
                .await
                .is_none()
        );
    }
}
