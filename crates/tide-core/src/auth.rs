use crate::error::SpotifyError;
use crate::login::{load_stored_session, persist_rotation, session_path, SessionTurn};
use crate::util::{now_ms, percent_encode};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use serde_json::{json, Value};
use std::env;
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

const CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";

/// Opaque Spotify access token (`BQ...`), kept out of logs/debug output.
#[derive(Clone)]
pub struct AccessToken(pub String);

impl AccessToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Load from `SPOTIFY_ACCESS_TOKEN`, or the longest `Bearer BQ...` token in
    /// `SPOTIFY_TOKEN_FILE`. Kept for probe/debug workflows.
    pub fn from_env() -> Result<Self, SpotifyError> {
        if let Ok(t) = env::var("SPOTIFY_ACCESS_TOKEN") {
            let t = t.trim().to_string();
            if !t.is_empty() {
                return Ok(Self(t));
            }
        }
        if let Ok(path) = env::var("SPOTIFY_TOKEN_FILE") {
            let text = fs::read_to_string(path)?;
            let mut best: Option<String> = None;
            for line in text.lines() {
                let candidate = if let Some(pos) = line.find("Bearer ") {
                    Some(line[pos + 7..].trim())
                } else {
                    let trimmed = line.trim();
                    if trimmed.starts_with("BQ") {
                        Some(trimmed)
                    } else {
                        None
                    }
                };
                if let Some(t) = candidate {
                    if best.as_ref().map(|b| t.len() > b.len()).unwrap_or(true) {
                        best = Some(t.to_string());
                    }
                }
            }
            if let Some(t) = best {
                return Ok(Self(t));
            }
        }
        Err(SpotifyError::MissingToken)
    }

    /// Explicit token from env/file if present, otherwise refresh via the local
    /// official-client DPoP-bound refresh token (`dbrts`).
    pub async fn resolve() -> Result<Self, SpotifyError> {
        if let Ok(t) = Self::from_env() {
            return Ok(t);
        }
        let dbrts = Dbrts::load_default()?;
        let refreshed = refresh_with_dpop(&dbrts).await?;
        Ok(Self(refreshed.access_token))
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AccessToken(<redacted, len={}>)", self.0.len())
    }
}

/// Plain protobuf structure of `%LOCALAPPDATA%\Spotify\dbrts`.
#[derive(Clone)]
pub struct Dbrts {
    pub refresh_token: String,
    pub pem_private_key: String,
    pub nonce: String,
    pub username: String,
}

impl fmt::Debug for Dbrts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Dbrts(<redacted: user_len={} refresh_len={} pem_len={} nonce_len={}>)",
            self.username.len(),
            self.refresh_token.len(),
            self.pem_private_key.len(),
            self.nonce.len()
        )
    }
}

impl Dbrts {
    pub fn load_default() -> Result<Self, SpotifyError> {
        let path = if let Ok(p) = env::var("SPOTIFY_DBRTS") {
            PathBuf::from(p)
        } else {
            let local = env::var("LOCALAPPDATA")
                .map_err(|_| SpotifyError::Io(std::io::Error::other("LOCALAPPDATA unset")))?;
            PathBuf::from(local).join("Spotify").join("dbrts")
        };
        Self::load_path(&path)
    }

    pub fn load_path(path: &std::path::Path) -> Result<Self, SpotifyError> {
        let bytes = fs::read(path)?;
        Self::parse(&bytes)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, SpotifyError> {
        let outer = parse_fields(bytes)?;
        let item = bytes_field(&outer, 1)?;
        let item_fields = parse_fields(item)?;

        let refresh_msg = parse_fields(bytes_field(&item_fields, 1)?)?;
        let refresh_token = string_field(&refresh_msg, 1)?;

        let dpop = parse_fields(bytes_field(&item_fields, 2)?)?;
        let key_wrap = parse_fields(bytes_field(&dpop, 1)?)?;
        let pem_private_key = string_field(&key_wrap, 1)?;
        let nonce = string_field(&dpop, 2)?;
        let username = string_field(&item_fields, 3)?;

        Ok(Self {
            refresh_token,
            pem_private_key,
            nonce,
            username,
        })
    }
}

/// Result of a DPoP refresh. `Debug` redacts the token/nonce.
pub struct RefreshedToken {
    pub access_token: String,
    pub expires_in: u64,
    pub token_type: String,
    pub new_nonce: Option<String>,
    pub new_refresh_token: Option<String>,
}

impl fmt::Debug for RefreshedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RefreshedToken(<redacted len={} expires_in={}>)",
            self.access_token.len(),
            self.expires_in
        )
    }
}

async fn dpop_refresh(
    dbrts: &Dbrts,
    initial_nonce: Option<&str>,
) -> Result<RefreshedToken, SpotifyError> {
    let (status, headers, body) = post_token(dbrts, initial_nonce).await?;
    let mut used_nonce = initial_nonce.map(|s| s.to_string());
    let (status, headers, body) =
        if status == 400 && body.get("error").and_then(|e| e.as_str()) == Some("use_dpop_nonce") {
            let nonce = header_value(&headers, "dpop-nonce").ok_or_else(|| {
                SpotifyError::Status {
                    status,
                    body: "use_dpop_nonce without dpop-nonce header".into(),
                }
            })?;
            used_nonce = Some(nonce.clone());
            post_token(dbrts, Some(&nonce)).await?
        } else {
            (status, headers, body)
        };
    if status != 200 {
        let msg = body
            .get("error_description")
            .or_else(|| body.get("error"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| serde_json::to_string(&body).unwrap_or_default());
        return Err(SpotifyError::Status {
            status,
            body: format!("token refresh failed: {msg}"),
        });
    }
    let access_token = body
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| SpotifyError::Status {
            status,
            body: "missing access_token".into(),
        })?
        .to_string();
    let new_nonce = header_value(&headers, "dpop-nonce").or(used_nonce);
    Ok(RefreshedToken {
        access_token,
        expires_in: body.get("expires_in").and_then(|v| v.as_u64()).unwrap_or(0),
        token_type: body
            .get("token_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        new_nonce,
        new_refresh_token: body
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    })
}

/// Refreshes a standard (non-DPoP) OAuth refresh token, e.g. one obtained via
/// the device authorization flow.
pub async fn refresh_plain(refresh_token: &str) -> Result<RefreshedToken, SpotifyError> {
    let client = crate::proxy::client_builder()
        .user_agent(crate::client::SPOTIFY_USER_AGENT)
        .build()?;
    let body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}",
        percent_encode(refresh_token),
        CLIENT_ID
    );
    let resp = client
        .post(TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await?;
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await?;
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        json!({ "raw": String::from_utf8_lossy(&bytes).to_string() })
    });
    if status != 200 {
        let msg = json
            .get("error_description")
            .or_else(|| json.get("error"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string());
        return Err(SpotifyError::Status {
            status,
            body: format!("token refresh failed: {msg}"),
        });
    }
    let access_token = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| SpotifyError::Status {
            status,
            body: "missing access_token".into(),
        })?
        .to_string();
    Ok(RefreshedToken {
        access_token,
        expires_in: json.get("expires_in").and_then(|v| v.as_u64()).unwrap_or(0),
        token_type: json
            .get("token_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        new_nonce: None,
        new_refresh_token: json
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    })
}

pub async fn refresh_with_dpop(dbrts: &Dbrts) -> Result<RefreshedToken, SpotifyError> {
    dpop_refresh(dbrts, Some(&dbrts.nonce)).await
}

struct SessionState {
    access_token: String,
    /// Unix milliseconds when the current token expires. `u64::MAX` means no
    /// known expiry (env-provided token).
    expires_at_ms: u64,
    nonce: String,
    /// Standard OAuth refresh token from the device login flow, when present.
    refresh_token: String,
    /// The login of the desktop app, when that one is used.
    dbrts: Option<Dbrts>,
    /// Our own login, for when the one of the desktop app turns out not to work.
    fallback: Option<crate::login::StoredSession>,
}

impl SessionState {
    fn is_fresh(&self) -> bool {
        !self.access_token.is_empty()
            && (self.expires_at_ms == u64::MAX || self.expires_at_ms.saturating_sub(now_ms()) > 60_000)
    }
    fn use_stored(&mut self, stored: crate::login::StoredSession) {
        self.access_token = stored.access_token;
        self.expires_at_ms = stored.expires_at_ms;
        self.refresh_token = stored.refresh_token;
        self.dbrts = None;
    }
}

struct SessionInner {
    username: std::sync::Mutex<Option<String>>,
    persist_standard: bool,
    state: tokio::sync::Mutex<SessionState>,
}

/// Shared, auto-refreshing Spotify access token source.
///
/// Supports both the desktop DPoP-bound refresh token in `dbrts` and a
/// standard refresh token obtained through the OAuth device login flow
/// (`%LOCALAPPDATA%\tide\session.json`). Every `ApiClient` that holds
/// one session shares the same token state, so loader, image and audio workers
/// all benefit from a single refresh and retry transparently (both before
/// expiry and on an unexpected HTTP 401).
#[derive(Clone)]
pub struct AuthSession {
    inner: Arc<SessionInner>,
}

impl fmt::Debug for AuthSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AuthSession(<redacted>)")
    }
}

impl AuthSession {
    /// Builds a session from `SPOTIFY_ACCESS_TOKEN`, `SPOTIFY_TOKEN_FILE`, a
    /// persisted device-login session, or the local desktop `dbrts` refresh
    /// token (in that order).
    pub async fn from_default() -> Result<Self, SpotifyError> {
        let dbrts = Dbrts::load_default().ok();
        let stored = load_stored_session();
        let stored_username = stored
            .as_ref()
            .and_then(|s| s.username.clone())
            .or_else(|| {
                dbrts
                    .as_ref()
                    .map(|d| d.username.clone())
                    .filter(|u| !u.is_empty())
            });
        let env_username = dbrts
            .as_ref()
            .map(|d| d.username.clone())
            .filter(|u| !u.is_empty())
            .or_else(|| stored.as_ref().and_then(|s| s.username.clone()));
        if let Ok(token) = AccessToken::from_env() {
            let state = SessionState {
                access_token: token.0,
                expires_at_ms: u64::MAX,
                nonce: String::new(),
                refresh_token: stored
                    .as_ref()
                    .map(|s| s.refresh_token.clone())
                    .unwrap_or_default(),
                dbrts,
                fallback: None,
            };
            return Ok(Self {
                inner: Arc::new(SessionInner {
                    username: std::sync::Mutex::new(env_username),
                    persist_standard: stored.is_some(),
                    state: tokio::sync::Mutex::new(state),
                }),
            });
        }
        // A desktop DPoP session for the same account is preferred over a
        // device-flow bearer session: Spotify rate-limits `/playplay/v1/key`
        // licenses for the latter with HTTP 429 even after token refresh.
        let same_account = matches!(
            (
                stored.as_ref().and_then(|s| s.username.as_deref()),
                dbrts.as_ref().map(|d| d.username.as_str()),
            ),
            (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() && a.eq_ignore_ascii_case(b)
        );
        if same_account {
            if let Some(dbrts) = dbrts.clone() {
                if let Ok(session) = Self::from_dbrts(dbrts).await {
                    return Ok(session);
                }
                // If the desktop refresh fails, fall back to the stored
                // device-flow session below when one is available.
            }
        }
        if let Some(stored) = stored {
            let state = SessionState {
                access_token: stored.access_token,
                expires_at_ms: stored.expires_at_ms,
                nonce: String::new(),
                refresh_token: stored.refresh_token,
                dbrts: None,
                fallback: None,
            };
            let session = Self {
                inner: Arc::new(SessionInner {
                    username: std::sync::Mutex::new(stored_username.clone()),
                    persist_standard: true,
                    state: tokio::sync::Mutex::new(state),
                }),
            };
            match session.token().await {
                Ok(token) => {
                    if session.username().is_none() {
                        if let Some(username) = crate::login::fetch_current_username(&token).await {
                            if let Ok(mut g) = session.inner.username.lock() {
                                *g = Some(username.clone());
                            }
                            if let Some(mut persisted) = load_stored_session() {
                                if persisted.username.is_none() {
                                    persisted.username = Some(username);
                                    let _ = crate::login::save_stored_session(&persisted);
                                }
                            }
                        }
                    }
                    return Ok(session);
                }
                Err(err) => {
                    // The desktop login may belong to someone else, so only use
                    // it when Spotify has ended the stored session. A timeout
                    // or a server error says nothing about the account.
                    if dbrts.is_none() || !login_rejected(&err) {
                        return Err(err);
                    }
                }
            }
        }
        let dbrts = dbrts.ok_or(SpotifyError::MissingToken)?;
        Self::from_dbrts(dbrts).await
    }

    /// The saved login, without asking Spotify whether it still works: the first request finds
    /// out. `None` when it takes more to tell which account to use.
    pub fn saved() -> Option<Self> {
        if AccessToken::from_env().is_ok() {
            return None;
        }
        let stored = load_stored_session()?;
        // A sign-in whose name Spotify didn't answer for is still a sign-in (`from_default` takes it too).
        let username = stored.username.clone().filter(|u| !u.is_empty()).unwrap_or_default();
        // As in `from_default`, the login of the desktop app goes first for the same account.
        let dbrts = Dbrts::load_default().ok().filter(|d| d.username.eq_ignore_ascii_case(&username));
        Some(Self::from_saved(stored, username, dbrts))
    }

    fn from_saved(stored: crate::login::StoredSession, username: String, dbrts: Option<Dbrts>) -> Self {
        let mut state = SessionState {
            access_token: String::new(),
            expires_at_ms: 0,
            nonce: dbrts.as_ref().map(|d| d.nonce.clone()).unwrap_or_default(),
            refresh_token: String::new(),
            dbrts,
            fallback: None,
        };
        if state.dbrts.is_some() {
            state.fallback = Some(stored);
        } else {
            state.use_stored(stored);
        }
        Self {
            inner: Arc::new(SessionInner {
                username: std::sync::Mutex::new(Some(username)),
                persist_standard: true,
                state: tokio::sync::Mutex::new(state),
            }),
        }
    }

    async fn from_dbrts(dbrts: Dbrts) -> Result<Self, SpotifyError> {
        let nonce = dbrts.nonce.clone();
        let dbrts_username = (!dbrts.username.is_empty()).then(|| dbrts.username.clone());
        let session = Self {
            inner: Arc::new(SessionInner {
                username: std::sync::Mutex::new(dbrts_username),
                persist_standard: false,
                state: tokio::sync::Mutex::new(SessionState {
                    access_token: String::new(),
                    expires_at_ms: 0,
                    nonce,
                    refresh_token: String::new(),
                    dbrts: Some(dbrts),
                    fallback: None,
                }),
            }),
        };
        session.refresh().await?;
        Ok(session)
    }

    pub fn username(&self) -> Option<String> {
        self.inner
            .username
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Forces a refresh and returns the new access token.
    pub async fn refresh(&self) -> Result<String, SpotifyError> {
        let mut state = self.inner.state.lock().await;
        self.refresh_locked(&mut state).await
    }

    async fn refresh_locked(&self, state: &mut SessionState) -> Result<String, SpotifyError> {
        if let Some(cached) = state.dbrts.clone() {
            match self.refresh_desktop(state, cached).await {
                Err(_) if state.fallback.is_some() => {
                    let stored = state.fallback.take().expect("checked above");
                    state.use_stored(stored);
                    if state.is_fresh() {
                        return Ok(state.access_token.clone());
                    }
                }
                result => {
                    if result.is_ok() {
                        state.fallback = None;
                    }
                    return result;
                }
            }
        }
        if !state.refresh_token.is_empty() {
            let _turn = if self.inner.persist_standard { SessionTurn::take(&session_path()).await } else { None };
            // Another process may have refreshed this sign-in while we waited: use its result.
            if self.inner.persist_standard {
                if let Some(saved) = load_stored_session().filter(|s| s.refresh_token != state.refresh_token && !s.refresh_token.is_empty()) {
                    state.use_stored(saved);
                    if state.is_fresh() {
                        return Ok(state.access_token.clone());
                    }
                }
            }
            let previous = state.refresh_token.clone();
            let refreshed = refresh_plain(&previous).await?;
            if let Some(new_refresh) = refreshed.new_refresh_token {
                if !new_refresh.is_empty() {
                    state.refresh_token = new_refresh;
                }
            }
            let lifetime_ms = refreshed.expires_in.saturating_mul(1000);
            state.expires_at_ms = now_ms().saturating_add(lifetime_ms.max(60_000));
            state.access_token = refreshed.access_token;
            if self.inner.persist_standard {
                persist_rotation(
                    &previous,
                    &state.refresh_token,
                    &state.access_token,
                    state.expires_at_ms,
                )?;
            }
        }
        Ok(state.access_token.clone())
    }

    async fn refresh_desktop(&self, state: &mut SessionState, cached: Dbrts) -> Result<String, SpotifyError> {
        // The official desktop app refreshes/rotates the DPoP session in
        // `dbrts`. Reload it before every refresh so an already running
        // Tide does not keep using a stale refresh token or nonce.
        let fresh = Dbrts::load_default().ok().filter(|fresh| {
            let old = cached.username.trim();
            let new = fresh.username.trim();
            new.is_empty() || old.is_empty() || old.eq_ignore_ascii_case(new)
        });
        let dbrts = fresh.as_ref().unwrap_or(&cached);
        let nonce = if fresh.is_some() && !dbrts.nonce.is_empty() {
            dbrts.nonce.clone()
        } else if state.nonce.is_empty() {
            dbrts.nonce.clone()
        } else {
            state.nonce.clone()
        };
        let refreshed = dpop_refresh(dbrts, Some(&nonce)).await?;
        if let Some(new_nonce) = refreshed.new_nonce {
            if !new_nonce.is_empty() {
                state.nonce = new_nonce;
            }
        }
        let lifetime_ms = refreshed.expires_in.saturating_mul(1000);
        state.expires_at_ms = now_ms().saturating_add(lifetime_ms.max(60_000));
        state.access_token = refreshed.access_token;
        Ok(state.access_token.clone())
    }

    /// Returns a valid access token, refreshing shortly before expiry.
    pub async fn token(&self) -> Result<String, SpotifyError> {
        let mut state = self.inner.state.lock().await;
        if state.is_fresh() {
            return Ok(state.access_token.clone());
        }
        if state.dbrts.is_some() || !state.refresh_token.is_empty() {
            return self.refresh_locked(&mut state).await;
        }
        if state.access_token.is_empty() {
            return Err(SpotifyError::MissingToken);
        }
        Ok(state.access_token.clone())
    }

    /// Called after an HTTP 401. Refreshes only if another task has not already
    /// replaced `failed_token`.
    pub async fn refresh_after_unauthorized(&self, failed_token: &str) -> Result<String, SpotifyError> {
        let mut state = self.inner.state.lock().await;
        if state.access_token != failed_token && !state.access_token.is_empty() {
            return Ok(state.access_token.clone());
        }
        if state.dbrts.is_some() || !state.refresh_token.is_empty() {
            return self.refresh_locked(&mut state).await;
        }
        Ok(state.access_token.clone())
    }
}

/// Whether Spotify itself refused a refresh token, as opposed to the request
/// failing on the way.
pub fn login_rejected(err: &SpotifyError) -> bool {
    matches!(err, SpotifyError::Status { status: 400 | 401 | 403, .. })
}

async fn post_token(
    dbrts: &Dbrts,
    nonce: Option<&str>,
) -> Result<(u16, reqwest::header::HeaderMap, Value), SpotifyError> {
    let proof = make_dpop_proof(&dbrts.pem_private_key, nonce)?;
    let body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}",
        percent_encode(&dbrts.refresh_token),
        CLIENT_ID
    );
    let client = crate::proxy::client_builder()
        .user_agent(crate::client::SPOTIFY_USER_AGENT)
        .build()?;
    let resp = client
        .post(TOKEN_URL)
        .header("DPoP", proof)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await?;
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = resp.bytes().await?;
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        json!({ "raw": String::from_utf8_lossy(&bytes).to_string() })
    });
    Ok((status, headers, json))
}

fn header_value(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// ES256 DPoP JWT per RFC 9449. Signature converted from DER to raw R||S.
pub fn make_dpop_proof(pem_private_key: &str, nonce: Option<&str>) -> Result<String, SpotifyError> {
    let rng = SystemRandom::new();
    let pkcs8_der = decode_pem_or_der(pem_private_key)?;
    let key_pair = EcdsaKeyPair::from_pkcs8(
        &ECDSA_P256_SHA256_ASN1_SIGNING,
        &pkcs8_der,
        &rng,
    )
    .map_err(|e| SpotifyError::Io(std::io::Error::other(format!("dpop key: {e}"))))?;
    let public = key_pair.public_key().as_ref();
    let (x, y) = if public.len() == 65 && public[0] == 4 {
        (&public[1..33], &public[33..65])
    } else if public.len() == 64 {
        (&public[0..32], &public[32..64])
    } else {
        return Err(SpotifyError::Io(std::io::Error::other(format!(
            "unexpected EC public key length {}",
            public.len()
        ))));
    };
    let jwk = json!({
        "kty": "EC",
        "crv": "P-256",
        "x": URL_SAFE_NO_PAD.encode(x),
        "y": URL_SAFE_NO_PAD.encode(y),
    });
    let header = json!({ "typ": "dpop+jwt", "alg": "ES256", "jwk": jwk });

    let mut random = [0u8; 16];
    use ring::rand::SecureRandom;
    rng.fill(&mut random)
        .map_err(|_| SpotifyError::Io(std::io::Error::other("dpop rng")))?;
    let jti: String = random.iter().map(|b| format!("{:02x}", b)).collect();
    let iat = now_ms() / 1000;
    let mut claims = json!({
        "jti": jti,
        "htm": "POST",
        "htu": TOKEN_URL,
        "iat": iat,
    });
    if let Some(n) = nonce {
        if !n.is_empty() {
            claims["nonce"] = json!(n);
        }
    }
    let hb = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?);
    let pb = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?);
    let signing_input = format!("{hb}.{pb}");
    let sig = key_pair
        .sign(&rng, signing_input.as_bytes())
        .map_err(|_| SpotifyError::Io(std::io::Error::other("dpop sign")))?;
    let raw = der_ecdsa_to_raw(sig.as_ref())?;
    let sb = URL_SAFE_NO_PAD.encode(raw);
    Ok(format!("{hb}.{pb}.{sb}"))
}

fn decode_pem_or_der(input: &str) -> Result<Vec<u8>, SpotifyError> {
    if !input.contains("-----BEGIN") {
        return Ok(input.as_bytes().to_vec());
    }
    let mut b64 = String::new();
    for line in input.lines() {
        let l = line.trim();
        if l.starts_with("-----") {
            continue;
        }
        b64.push_str(l);
    }
    STANDARD
        .decode(b64.as_bytes())
        .map_err(|e| SpotifyError::Io(std::io::Error::other(format!("dpop pem: {e}"))))
}

fn der_ecdsa_to_raw(der: &[u8]) -> Result<Vec<u8>, SpotifyError> {
    // SEQUENCE { INTEGER r, INTEGER s } -> fixed 32-byte big-endian r || s.
    if der.len() < 8 || der[0] != 0x30 {
        return Err(SpotifyError::Io(std::io::Error::other("bad DER signature")));
    }
    let mut pos = 2usize;
    if der[1] & 0x80 != 0 {
        pos += (der[1] & 0x7f) as usize;
    }
    let mut out = Vec::with_capacity(64);
    for _ in 0..2 {
        if pos + 2 > der.len() || der[pos] != 0x02 {
            return Err(SpotifyError::Io(std::io::Error::other("bad DER integer")));
        }
        let len = der[pos + 1] as usize;
        pos += 2;
        if pos + len > der.len() {
            return Err(SpotifyError::Io(std::io::Error::other("DER length")));
        }
        let v = &der[pos..pos + len];
        let v = if v.len() == 33 && v[0] == 0 { &v[1..] } else { v };
        if v.len() > 32 {
            return Err(SpotifyError::Io(std::io::Error::other("DER integer too long")));
        }
        out.extend(std::iter::repeat(0).take(32 - v.len()));
        out.extend_from_slice(v);
        pos += len;
    }
    Ok(out)
}

// --- minimal protobuf wire parser for dbrts ---
enum FieldValue<'a> {
    Varint,
    Bytes(&'a [u8]),
}

struct Field<'a> {
    num: u32,
    value: FieldValue<'a>,
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64, SpotifyError> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= buf.len() {
            return Err(SpotifyError::Io(std::io::Error::other("protobuf: eof")));
        }
        let c = buf[*pos];
        *pos += 1;
        v |= ((c & 0x7f) as u64) << shift;
        if c & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
        if shift > 63 {
            return Err(SpotifyError::Io(std::io::Error::other("protobuf: varint")));
        }
    }
}

fn parse_fields(buf: &[u8]) -> Result<Vec<Field<'_>>, SpotifyError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let num = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        let value = match wire {
            0 => {
                read_varint(buf, &mut pos)?;
                FieldValue::Varint
            }
            1 => {
                if pos + 8 > buf.len() {
                    return Err(SpotifyError::Io(std::io::Error::other("protobuf: fixed64")));
                }
                let v = &buf[pos..pos + 8];
                pos += 8;
                FieldValue::Bytes(v)
            }
            2 => {
                let len = read_varint(buf, &mut pos)? as usize;
                if pos + len > buf.len() {
                    return Err(SpotifyError::Io(std::io::Error::other("protobuf: len")));
                }
                let v = &buf[pos..pos + len];
                pos += len;
                FieldValue::Bytes(v)
            }
            5 => {
                if pos + 4 > buf.len() {
                    return Err(SpotifyError::Io(std::io::Error::other("protobuf: fixed32")));
                }
                let v = &buf[pos..pos + 4];
                pos += 4;
                FieldValue::Bytes(v)
            }
            _ => return Err(SpotifyError::Io(std::io::Error::other("protobuf: wire"))),
        };
        out.push(Field { num, value });
    }
    Ok(out)
}

fn bytes_field<'a>(fields: &'a [Field<'a>], num: u32) -> Result<&'a [u8], SpotifyError> {
    for f in fields {
        if f.num == num {
            if let FieldValue::Bytes(b) = &f.value {
                return Ok(b);
            }
        }
    }
    Err(SpotifyError::Io(std::io::Error::other(format!(
        "protobuf: missing bytes field {num}"
    ))))
}

fn string_field(fields: &[Field<'_>], num: u32) -> Result<String, SpotifyError> {
    let b = bytes_field(fields, num)?;
    String::from_utf8(b.to_vec())
        .map_err(|_| SpotifyError::Io(std::io::Error::other("protobuf: utf8")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(status: u16) -> SpotifyError {
        SpotifyError::Status { status, body: String::new() }
    }

    #[test]
    fn only_a_refusal_from_spotify_ends_the_login() {
        assert!(login_rejected(&status(400)));
        assert!(login_rejected(&status(401)));
        assert!(login_rejected(&status(403)));
        for code in [0, 408, 429, 500, 502, 503] {
            assert!(!login_rejected(&status(code)), "{code}");
        }
        let io = std::io::Error::other("offline");
        assert!(!login_rejected(&SpotifyError::Io(io)));
        assert!(!login_rejected(&SpotifyError::MissingToken));
    }

    fn stored(expires_at_ms: u64) -> crate::login::StoredSession {
        crate::login::StoredSession { access_token: "own".into(), refresh_token: "again".into(), expires_at_ms, ..Default::default() }
    }

    #[tokio::test]
    async fn a_saved_login_is_used_without_asking() {
        let session = AuthSession::from_saved(stored(now_ms() + 600_000), "mira".into(), None);
        assert_eq!(session.username().as_deref(), Some("mira"));
        assert_eq!(session.token().await.unwrap(), "own");
    }

    #[tokio::test]
    async fn our_own_login_steps_in_for_the_one_of_the_desktop_app() {
        // Its key cannot be read, so this fails before anything is sent.
        let desktop = Dbrts { username: "mira".into(), refresh_token: "x".into(), pem_private_key: "no key".into(), nonce: "n".into() };
        let session = AuthSession::from_saved(stored(now_ms() + 600_000), "mira".into(), Some(desktop));
        assert_eq!(session.token().await.unwrap(), "own");
        let state = session.inner.state.lock().await;
        assert!(state.dbrts.is_none() && state.fallback.is_none() && state.refresh_token == "again");
    }
}
