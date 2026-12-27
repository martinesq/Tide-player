//! Widevine-protected SoundCloud tracks: the app can't decrypt them, so a hidden webview in a
//! child process (`tide-rust --drm-player <profile>`) plays each one, while the audio engine
//! runs a silent source of the same length (`Silence`) and stays in charge of the transport.
//! The child lives only while its track does. Commands go down its stdin and events come back
//! on its stdout, a JSON object per line.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

pub const FLAG: &str = "--drm-player";

/// Players playing now.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// A protected track is playing: the engine's own silence means nothing.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed) > 0
}

/* ---------------------------------------------------------------- silence */

const RATE: u32 = 44_100;

/// As long as the protected track, and silent.
pub struct Silence {
    total: u64,
    left: u64,
}

impl Silence {
    pub fn new(duration_ms: u64) -> Self {
        let total = duration_ms * u64::from(RATE) / 1000 * 2;
        Self { total, left: total }
    }
}

impl Iterator for Silence {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        self.left = self.left.checked_sub(1)?;
        Some(0.0)
    }
}

impl rodio::Source for Silence {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> rodio::ChannelCount {
        rodio::ChannelCount::new(2).unwrap()
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        rodio::SampleRate::new(RATE).unwrap()
    }
    fn total_duration(&self) -> Option<Duration> {
        Some(Duration::from_nanos(self.total / 2 * 1_000_000_000 / u64::from(RATE)))
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        let at = (pos.as_millis() as u64 * u64::from(RATE) / 1000 * 2).min(self.total);
        self.left = self.total - at;
        Ok(())
    }
}

/* ----------------------------------------------------------------- parent */

#[derive(Default, Clone)]
pub struct State {
    /// The page is up, and whether this webview can decrypt Widevine.
    pub boot: Option<bool>,
    /// Enough has loaded to play.
    pub ready: bool,
    /// Where it is (s).
    pub time: f64,
    pub error: Option<String>,
    /// The process has ended.
    pub gone: bool,
    /// What the Spotify player last said about its page.
    pub page: Value,
    /// Spotify's sign-in page and the code to type there, when the player asks for a sign-in.
    pub login: Option<(String, String)>,
}

impl State {
    fn take(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return };
        if v["boot"] == true {
            self.boot = Some(v["widevine"] == true);
        }
        self.ready |= v["ready"] == true;
        if v["page"].is_object() {
            self.page = v["page"].clone();
        }
        if let Some(url) = v["login"]["url"].as_str() {
            self.login = Some((url.to_owned(), v["login"]["code"].as_str().unwrap_or_default().to_owned()));
        }
        if let Some(t) = v["time"].as_f64() {
            self.time = t;
        }
        if let Some(e) = v["error"].as_str() {
            self.error = Some(e.to_owned());
        }
        if let Some(url) = v["blocked"].as_str() {
            log::info!("spotify blocked: {url}");
        }
        if let Some(step) = v["trace"].as_str() {
            log::info!("spotify audio: {step}");
        }
    }
}

pub struct Player {
    child: Child,
    stdin: ChildStdin,
    state: Arc<Mutex<State>>,
    /// It's the one playing (see `active`).
    engaged: bool,
}

impl Player {
    pub fn spawn(profile_dir: &Path) -> anyhow::Result<Self> {
        Self::spawn_as(FLAG, profile_dir)
    }

    /// A player of another kind, with the same protocol (see `crate::spotify_native`).
    pub fn spawn_as(flag: &str, profile_dir: &Path) -> anyhow::Result<Self> {
        let mut cmd = Command::new(std::env::current_exe()?);
        crate::proxy::pass_to(&mut cmd);
        let mut child = cmd.arg(flag).arg(profile_dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else { anyhow::bail!("no pipes to the player") };
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::Builder::new().name("drm".into()).spawn(move || {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                shared.lock().unwrap().take(&line);
            }
            shared.lock().unwrap().gone = true;
        })?;
        Ok(Self { child, stdin, state, engaged: false })
    }

    /// This one plays now.
    pub fn engage(&mut self) {
        if !std::mem::replace(&mut self.engaged, true) {
            ACTIVE.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn send(&mut self, command: Value) {
        // A child that's gone shows in `state`.
        let _ = writeln!(self.stdin, "{command}").and_then(|_| self.stdin.flush());
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// Until `done` says so, the player fails, or `limit` passes.
    pub async fn wait(&self, limit: Duration, done: impl Fn(&State) -> bool) -> anyhow::Result<()> {
        let started = std::time::Instant::now();
        loop {
            let state = self.state();
            if let Some(e) = state.error {
                anyhow::bail!("the protected-track player failed: {e}");
            }
            if done(&state) {
                return Ok(());
            }
            anyhow::ensure!(!state.gone, "the protected-track player closed (is WebView2 installed?)");
            anyhow::ensure!(started.elapsed() < limit, "the protected-track player didn't answer");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.engaged {
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/* ------------------------------------------------------------------ child */

/// Entry point of the child process.
pub fn child_main(profile_dir: PathBuf) {
    if let Err(e) = run(profile_dir) {
        println!("{}", serde_json::json!({ "error": format!("{e:#}") }));
    }
}

fn run(profile_dir: PathBuf) -> anyhow::Result<()> {
    use tao::event::Event;
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use wry::{WebContext, WebViewBuilder};

    let mut event_loop = EventLoopBuilder::<Option<String>>::with_user_event().build();
    // Never shown: it only carries the webview that plays.
    let window = tao::window::WindowBuilder::new().with_title("Tide").with_visible(false).build(&event_loop)?;
    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let _ = proxy.send_event(Some(line));
        }
        // The app closed, or died.
        let _ = proxy.send_event(None);
    });

    // A secure origin, which the decryption APIs require.
    let page = if cfg!(windows) { "http://tide.localhost/" } else { "tide://localhost/" };
    let mut context = WebContext::new(Some(profile_dir));
    let builder = crate::proxy::webview(WebViewBuilder::new_with_web_context(&mut context), false)
        .with_custom_protocol("tide".into(), |_, request| {
            let (mime, body): (&str, &'static [u8]) = match request.uri().path() {
                "/hls.mjs" => ("text/javascript", include_bytes!("../assets/drm/hls.mjs")),
                _ => ("text/html", include_bytes!("../assets/drm/index.html")),
            };
            wry::http::Response::builder().header("Content-Type", mime).body(body.into()).unwrap_or_default()
        })
        .with_ipc_handler(|request| println!("{}", request.body()))
        .with_url(page);
    let webview = crate::login::build_in(builder, &window)?;

    use tao::platform::run_return::EventLoopExtRunReturn;
    event_loop.run_return(|event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            // A JSON object is a JavaScript expression as it is.
            Event::UserEvent(Some(command)) => {
                let _ = webview.evaluate_script(&format!("window.tide && window.tide({command})"));
            }
            Event::UserEvent(None) => *flow = ControlFlow::Exit,
            _ => {}
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use rodio::Source;

    use super::*;

    #[test]
    fn silence_lasts_as_long_as_the_track_and_seeks() {
        let mut s = Silence::new(2000);
        assert_eq!(s.total_duration(), Some(Duration::from_secs(2)));
        assert_eq!(s.by_ref().count(), 2 * 2 * RATE as usize);
        s.try_seek(Duration::from_millis(1500)).unwrap();
        assert_eq!(s.count(), RATE as usize);
    }

    #[test]
    fn the_players_lines_are_read_into_its_state() {
        let mut state = State::default();
        for line in [r#"{"boot":true,"widevine":true}"#, r#"{"ready":true}"#, r#"{"time":3.5}"#, "noise"] {
            state.take(line);
        }
        assert_eq!((state.boot, state.ready, state.time, state.error), (Some(true), true, 3.5, None));
    }
}
