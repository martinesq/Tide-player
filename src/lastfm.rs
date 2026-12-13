//! Last.fm scrobbling: "now playing" when a song starts, and a scrobble once it has
//! played half its length or 4 minutes (Last.fm's rule; songs under 30 s don't count).
//!
//! Sign-in is Last.fm's desktop flow: get a token, let the user allow Tide in the
//! browser, then trade the token for a session key (kept in Credential Manager).
//! Scrobbles that can't be sent (offline, Last.fm down) wait in `lastfm_queue.json`
//! and go out with the next one.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use crate::scrobble_store::{Credentials, QueueFile, Vault};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tide's Last.fm service: it holds the API key and signs the calls.
const WORKER: &str = "https://lastfm.sfg545.dev";
const VAULT: &str = "lastfm";
/// Queued plays taken per round; the service gets them one request each.
const BATCH: usize = 50;
/// How long to wait for the user to allow access in the browser.
const SIGN_IN_WAIT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scrobble {
    pub artist: String,
    pub track: String,
    pub album: Option<String>,
    /// Seconds.
    pub duration: Option<u32>,
    /// Unix seconds when the song started playing.
    pub timestamp: i64,
}

struct Session {
    name: String,
    key: String,
}

struct State {
    session: Option<Arc<Session>>,
    data_dir: PathBuf,
    queue: Vec<Scrobble>,
    credentials: Arc<dyn Credentials>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State { session: None, data_dir: PathBuf::new(), queue: Vec::new(), credentials: Arc::new(Vault) }));
/// One send at a time, so a queued scrobble never goes out twice.
static SENDING: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

/// Load the saved session and any scrobbles still waiting to be sent.
pub fn init(data_dir: &Path) {
    *STATE.lock().unwrap() = load_state(data_dir, Arc::new(Vault));
}

fn load_state(data_dir: &Path, credentials: Arc<dyn Credentials>) -> State {
    let session = credentials.get(VAULT, data_dir).and_then(|b| {
        let s = String::from_utf8(b).ok()?;
        let (name, key) = s.split_once('\n')?;
        if name.trim().is_empty() || key.trim().is_empty() {
            return None;
        }
        Some(Arc::new(Session { name: name.to_owned(), key: key.to_owned() }))
    });
    let queue = match QueueFile(data_dir.join("lastfm_queue.json")).restore(session.as_ref().map(|s| s.name.as_str())) {
        Ok(queue) => queue,
        Err(e) => {
            log::warn!("last.fm: couldn't restore queued plays: {e:#}");
            Vec::new()
        }
    };
    State { session, data_dir: data_dir.to_owned(), queue, credentials }
}

/// The signed-in Last.fm user.
pub fn user() -> Option<String> {
    STATE.lock().unwrap().session.as_ref().map(|s| s.name.clone())
}

pub fn sign_out() {
    disconnect(&mut STATE.lock().unwrap());
}

fn disconnect(st: &mut State) {
    st.queue.clear();
    persist_queue(st);
    st.session = None;
    st.credentials.delete(VAULT, &st.data_dir);
}

/// Save a new login and return its queue. Runs without `STATE` held, since the keyring
/// can wait on an unlock prompt.
fn save_session(data_dir: &Path, credentials: &dyn Credentials, session: &Session) -> anyhow::Result<Vec<Scrobble>> {
    anyhow::ensure!(!session.name.trim().is_empty() && !session.key.trim().is_empty(), "last.fm: incomplete session");
    // Drop any ownerless queue before startup could recover it with the new credentials.
    let queue = QueueFile(data_dir.join("lastfm_queue.json")).prepare(&session.name)?;
    credentials.set(VAULT, data_dir, format!("{}\n{}", session.name, session.key).as_bytes())?;
    Ok(queue)
}

fn use_session(st: &mut State, session: Session, queue: Vec<Scrobble>) {
    // A same-account reconnect keeps the live queue, including unsaved changes.
    if st.session.as_ref().is_none_or(|old| old.name != session.name) {
        st.queue = queue;
    }
    st.session = Some(Arc::new(session));
}

fn is_current(st: &State, session: &Arc<Session>) -> bool {
    st.session.as_ref().is_some_and(|current| Arc::ptr_eq(current, session))
}

/// Ask the user to allow Tide on last.fm (in their browser) and wait until they do.
/// Returns the account name.
pub async fn sign_in(http: &reqwest::Client) -> anyhow::Result<String> {
    let token = call(http, "auth.getToken", &[], None, false).await?;
    let page = token["authorizationUrl"].as_str().filter(|u| u.starts_with("https://www.last.fm/")).ok_or_else(|| anyhow::anyhow!("no authorization page from Last.fm"))?;
    open_browser(page);
    let token = token["token"].as_str().ok_or_else(|| anyhow::anyhow!("no token from Last.fm"))?.to_owned();
    let t0 = std::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        match call(http, "auth.getSession", &[("token", &token)], None, false).await {
            Ok(v) => {
                let name = v["session"]["name"].as_str().unwrap_or_default().to_owned();
                let key = v["session"]["key"].as_str().ok_or_else(|| anyhow::anyhow!("no session key from Last.fm"))?.to_owned();
                let session = Session { name: name.clone(), key };
                let (data_dir, credentials) = {
                    let st = STATE.lock().unwrap();
                    (st.data_dir.clone(), st.credentials.clone())
                };
                let queue = save_session(&data_dir, credentials.as_ref(), &session)?;
                use_session(&mut STATE.lock().unwrap(), session, queue);
                log::info!("last.fm: signed in as {name}");
                return Ok(name);
            }
            // 14: not allowed yet.
            Err(e) if code(&e) == Some(14) && t0.elapsed() < SIGN_IN_WAIT => {}
            Err(e) if code(&e) == Some(14) => anyhow::bail!(crate::tr!("settings-lastfm-not-allowed")),
            Err(e) => return Err(e),
        }
    }
}

pub fn now_playing(http: &reqwest::Client, s: &Scrobble) -> impl Future<Output = ()> + Send + 'static {
    let (http, s) = (http.clone(), s.clone());
    now_playing_with(&STATE, move |session| async move { send_now_playing(&http, &s, &session).await })
}

fn now_playing_with<F: Future<Output = anyhow::Result<()>> + Send>(state: &Mutex<State>, send: impl FnOnce(Arc<Session>) -> F + Send) -> impl Future<Output = ()> + Send {
    let session = state.lock().unwrap().session.clone();
    async move {
        let Some(session) = session else { return };
        if !is_current(&state.lock().unwrap(), &session) {
            log::debug!("last.fm: skipping now playing from a replaced session");
            return;
        }
        match send(session).await {
            Ok(()) => log::debug!("last.fm: now playing sent"),
            Err(e) => log::warn!("last.fm: now playing failed: {e:#}"),
        }
    }
}

async fn send_now_playing(http: &reqwest::Client, s: &Scrobble, session: &Session) -> anyhow::Result<()> {
    let duration = s.duration.map(|d| d.to_string());
    let mut params = vec![("artist", s.artist.as_str()), ("track", s.track.as_str())];
    if let Some(album) = &s.album {
        params.push(("album", album));
    }
    if let Some(d) = &duration {
        params.push(("duration", d));
    }
    call(http, "track.updateNowPlaying", &params, Some(&session.key), true).await.map(|_| ())
}

/// Scrobble `s`, along with any earlier ones still waiting.
pub fn scrobble(http: &reqwest::Client, s: Scrobble) -> impl Future<Output = ()> + Send + 'static {
    let http = http.clone();
    scrobble_with(&STATE, &SENDING, s, move |batch, session| {
        let http = http.clone();
        async move { send_batch(&http, &batch, &session.key).await }
    })
}

/// Capture the session now, before the returned future is spawned or waits its turn.
fn scrobble_with<F: Future<Output = anyhow::Result<Value>> + Send>(
    state: &Mutex<State>,
    sending: &tokio::sync::Mutex<()>,
    s: Scrobble,
    mut send: impl FnMut(Vec<Scrobble>, Arc<Session>) -> F + Send,
) -> impl Future<Output = ()> + Send {
    let session = state.lock().unwrap().session.clone();
    async move {
        let Some(session) = session else { return };
        {
            let mut st = state.lock().unwrap();
            if !is_current(&st, &session) {
                log::debug!("last.fm: ignoring work from a replaced session");
                return;
            }
            st.queue.push(s);
            persist_queue(&st);
        }
        // Persist even while another request owns the transport lock.
        let _sending = sending.lock().await;
        loop {
            let batch: Vec<Scrobble> = {
                let st = state.lock().unwrap();
                if !is_current(&st, &session) {
                    log::debug!("last.fm: skipping queued work from a replaced session");
                    return;
                }
                st.queue.iter().take(BATCH).cloned().collect()
            };
            if batch.is_empty() {
                break;
            }
            let count = batch.len();
            let result = send(batch, session.clone()).await;
            let mut st = state.lock().unwrap();
            // Check and apply the result under one lock, including revoked keys.
            if !is_current(&st, &session) {
                log::debug!("last.fm: ignoring a response from a replaced session");
                return;
            }
            match result {
                Ok(v) => {
                    // Only what went out; the rest is tried again on the next round.
                    let sent = v["sent"].as_u64().map_or(count, |n| (n as usize).min(count));
                    log::info!("last.fm: scrobbled {sent} of {count}");
                    st.queue.drain(..sent);
                    persist_queue(&st);
                }
                // 9: the session was revoked on last.fm.
                Err(e) if code(&e) == Some(9) => {
                    log::warn!("last.fm: session no longer valid; signing out");
                    disconnect(&mut st);
                    break;
                }
                // Offline or Last.fm trouble (11, 16, 29): keep them for next time.
                Err(e) => {
                    log::warn!("last.fm: scrobble failed, keeping {count} for later: {e:#}");
                    break;
                }
            }
        }
    }
}

async fn send_batch(http: &reqwest::Client, batch: &[Scrobble], sk: &str) -> anyhow::Result<Value> {
    for (sent, s) in batch.iter().enumerate() {
        let (duration, timestamp) = (s.duration.map(|d| d.to_string()), s.timestamp.to_string());
        let mut params = vec![("artist", s.artist.as_str()), ("track", s.track.as_str()), ("timestamp", timestamp.as_str())];
        if let Some(album) = &s.album {
            params.push(("album", album));
        }
        if let Some(d) = &duration {
            params.push(("duration", d));
        }
        match call(http, "track.scrobble", &params, Some(sk), true).await {
            Ok(_) => {}
            Err(e) if sent == 0 => return Err(e),
            Err(_) => return Ok(serde_json::json!({ "sent": sent })),
        }
    }
    Ok(serde_json::json!({ "sent": batch.len() }))
}

fn persist_queue(st: &State) {
    if let Some(session) = &st.session
        && let Err(e) = QueueFile(st.data_dir.join("lastfm_queue.json")).save(&session.name, &st.queue)
    {
        log::warn!("last.fm: couldn't save queued plays: {e:#}");
    }
}

/// Last.fm's error number, from an error `call` returned.
fn code(e: &anyhow::Error) -> Option<u64> {
    e.downcast_ref::<ApiError>().map(|e| e.0)
}

#[derive(Debug)]
struct ApiError(u64, String);

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Last.fm error {}: {}", self.0, self.1)
    }
}

impl std::error::Error for ApiError {}

/// The route and body Tide's service takes for a Last.fm method.
fn request(method: &str, params: &[(&str, &str)], sk: Option<&str>) -> (&'static str, Value) {
    let get = |name: &str| params.iter().find(|p| p.0 == name).map_or("", |p| p.1);
    let track = || serde_json::json!({ "title": get("track"), "artist": get("artist"), "album": get("album"), "albumArtist": "", "duration": get("duration").parse::<u64>().unwrap_or(0) });
    match method {
        "auth.getToken" => ("/auth/token", serde_json::json!({})),
        "auth.getSession" => ("/auth/session", serde_json::json!({ "token": get("token") })),
        "track.updateNowPlaying" => ("/now-playing", serde_json::json!({ "sessionKey": sk, "track": track() })),
        _ => ("/scrobble", serde_json::json!({ "sessionKey": sk, "track": track(), "timestamp": get("timestamp").parse::<i64>().unwrap_or(0) })),
    }
}

async fn call(http: &reqwest::Client, method: &str, params: &[(&str, &str)], sk: Option<&str>, _post: bool) -> anyhow::Result<Value> {
    let (route, body) = request(method, params, sk);
    let res = http.post(format!("{WORKER}{route}")).header("content-type", "application/json").body(body.to_string()).timeout(Duration::from_secs(20)).send().await?;
    let status = res.status().as_u16();
    let mut v: Value = serde_json::from_str(&res.text().await?).unwrap_or_default();
    if !(200..300).contains(&status) {
        // 9: the session is no longer good. 14: not allowed yet, so sign-in keeps asking.
        let code = if method == "auth.getSession" { 14 } else if status == 401 { 9 } else { 16 };
        return Err(ApiError(code, v["error"].as_str().unwrap_or("request failed").to_owned()).into());
    }
    if method == "auth.getSession" {
        v = serde_json::json!({ "session": { "name": v["user"], "key": v["sessionKey"] } });
    }
    Ok(v)
}

fn open_browser(url: &str) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{HSTRING, w};
        ShellExecuteW(None, w!("open"), &HSTRING::from(url), None, None, SW_SHOWNORMAL);
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

#[cfg(test)]
mod race_tests {
    crate::scrobble_tests::service_tests!(scrobble_with, key, "lastfm_queue.json", 9, Value::Null, false,
        Scrobble {}
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scrobble_goes_out_as_the_service_takes_it() {
        let (route, body) = request("track.scrobble", &[("artist", "A"), ("track", "T"), ("timestamp", "7"), ("duration", "200")], Some("k"));
        assert_eq!(route, "/scrobble");
        assert_eq!(body, serde_json::json!({ "sessionKey": "k", "timestamp": 7, "track": { "title": "T", "artist": "A", "album": "", "albumArtist": "", "duration": 200 } }));
    }
}
