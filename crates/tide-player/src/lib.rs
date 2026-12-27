//! Self-contained background player service: context/queue/shuffle/repeat state,
//! audio fetching/caching/decoding and output. UI layers only send commands and
//! read immutable snapshots.

mod ab_repeat;
mod engine;
mod listening;
mod loader;
mod preview;
mod queue;
use engine::Engine;
pub use queue::QueueModel;
use queue::{shuffle_with_seed, time_seed};
pub use listening::{SessionInfo, ShuffleMode};
pub use ab_repeat::{AbRepeat, AbRepeatAction, MIN_AB_GAP_MS};

use loader::{Load, Loaded, Loader};
use tide_audio::{DecodedAudio, Loudness, Player as AudioOutput, StreamDecoder};
pub use tide_audio::{EQ_BANDS, EQ_FREQUENCIES, EQ_MAX_DB};
pub use tide_audio::{Blend, Curve, CurvePoint, EqBlend, FilterBlend, VolumeBlend};
pub use tide_audio::{eq::{EqConfig, EqEffect, EqShared, BASIC, PRO_FREQ}, Spectrum};
use tide_core::catalog::{self, Track};
use tide_core::{ApiClient, AudioCache, AuthSession, SpClient, SpotifyError};

/// How many consecutive license-restricted tracks auto-advance may skip before
/// stopping with the last error.
const MAX_AUTO_SKIPS: u8 = 8;

/// How long before a blend the next song is fetched, and how long before its decoder starts.
const BLEND_FETCH_MS: u64 = 20_000;
const BLEND_OPEN_MS: u64 = 8_000;

/// What mixers show next to the volume of the stream.
fn stream_title(track: &Track) -> String {
    match track.artist_names.as_str() {
        "" => track.title.clone(),
        artists => format!("{artists} - {}", track.title),
    }
}

fn license_restricted(err: &SpotifyError) -> bool {
    matches!(err, SpotifyError::Status { status, .. } if *status == 403)
}

/// Typical tracks are decoded from memory so disk contention cannot stall the
/// playback worker; long files above the limit stay file-backed.
const CACHE_MEMORY_LIMIT: u64 = 64 * 1024 * 1024;

fn cached_decoder(uri: &str, mut file: std::fs::File) -> Result<StreamDecoder, String> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
    if len <= CACHE_MEMORY_LIMIT {
        let mut bytes = Vec::with_capacity(len as usize);
        if file.read_to_end(&mut bytes).is_ok() {
            let bytes = Arc::new(bytes);
            let mut decoder = StreamDecoder::audio(bytes.clone())?;
            decoder.loudness = decoder.loudness.or_else(|| measured(uri, || StreamDecoder::audio(bytes)));
            return Ok(decoder);
        }
        if file.seek(SeekFrom::Start(0)).is_err() {
            return Err("audio cache seek failed".into());
        }
    }
    StreamDecoder::cached(file)
}

fn local_decoder(uri: &str, path: &std::path::Path) -> Result<StreamDecoder, String> {
    let mut decoder = StreamDecoder::file(path)?;
    decoder.loudness = measured(uri, || StreamDecoder::file(path));
    Ok(decoder)
}

fn known_loudness(uri: &str) -> Option<Loudness> {
    let known = |uri: &str| tide_core::spclient::loudness(uri);
    known(uri).or_else(|| known(&known_relink(uri)?))
}

/// How loud a song is that does not say so itself. Measured once per run of the app.
fn measured(uri: &str, open: impl FnOnce() -> Result<StreamDecoder, String>) -> Option<Loudness> {
    known_loudness(uri).or_else(|| {
        let loudness = Loudness::measure(open().ok()?)?;
        tide_core::spclient::remember_loudness(uri, loudness);
        Some(loudness)
    })
}

fn relinked_uris() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, String>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn known_relink(uri: &str) -> Option<String> {
    relinked_uris().lock().ok()?.get(uri).cloned()
}

async fn resolve_track_uri(sp: &SpClient, uri: &str) -> String {
    if !uri.starts_with("spotify:track:") {
        return uri.to_string();
    }
    if let Some(resolved) = known_relink(uri) {
        return resolved;
    }
    let resolved = sp.resolved_track_uri(uri).await;
    if let Some(resolved) = resolved {
        if let Ok(mut guard) = relinked_uris().lock() {
            guard.insert(uri.to_string(), resolved.clone());
            guard.insert(resolved.clone(), resolved.clone());
        }
        return resolved;
    }
    uri.to_string()
}
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RepeatMode {
    Off,
    Context,
    Track,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpcomingSource {
    /// Index in the user queue (`play next` / `add to queue`).
    UserQueue(usize),
    /// Index in the active playback context.
    Context(usize),
    /// Index in the autoplay continuation appended after the context.
    Autoplay(usize),
}

#[derive(Clone, Debug)]
pub struct UpcomingItem {
    pub source: UpcomingSource,
    pub track: Track,
}

/// Whether the engine loads the next track while the current one plays. Spotify limits the
/// licenses asked for in a short time, and each preloaded track asks for one: the Spotify
/// player turns this off, so each track asks only when it starts.
static PREFETCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_prefetch(on: bool) {
    PREFETCH.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn prefetch_on() -> bool {
    PREFETCH.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone)]
pub struct PlayerState {
    pub now_playing: Option<Track>,
    pub context_uri: String,
    pub context_label: String,
    pub context_len: usize,
    pub context_revision: u64,
    pub context_index: usize,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub auto_advance: bool,
    pub audio_loading: bool,
    pub playing: bool,
    pub paused: bool,
    /// Two songs sound, one going over into the other.
    pub mixing: bool,
    /// Once the bar shows B, A is still audible and its transition is editable.
    pub mixing_from: Option<(String, Blend)>,
    /// Progress of a temporary editor audition, independent of the queue and seek bar.
    pub mix_preview: Option<f32>,
    pub position_ms: u64,
    /// Changes on every track start, even for two occurrences of the same URI.
    pub playback_generation: u64,
    pub ab_repeat: AbRepeat,
    /// The current output supports the existing seek path.
    pub ab_repeat_available: bool,
    pub duration_ms: u64,
    pub volume: f32,
    pub finished_serial: u64,
    /// Manual Next reached the end without a playable continuation.
    pub empty_next_serial: u64,
    pub error_serial: u64,
    pub error: Option<String>,
    pub format_label: String,
    /// Audio format number of the stream that is playing, when known.
    pub stream_format: Option<u32>,
    /// Sample rate in Hz of the stream that is playing, or 0 when unknown.
    pub sample_rate: u32,
    /// What the last track was played through. Empty before the first one.
    pub audio_backend: &'static str,
    pub dj_level: f32,
    pub upcoming: Arc<Vec<UpcomingItem>>,
    pub sessions: Arc<Vec<SessionInfo>>,
    pub can_undo: bool,
    /// What plays is only a part of a song that someone is trying out.
    pub clip: bool,
    pub queued_count: usize,
    pub queued_duration_ms: u64,
    pub output_lost_serial: u64,
    pub skip_serial: u64,
    pub skipped_generation: u64,
    /// False for manual queue entries, play once, and autoplay.
    pub from_context: bool,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            now_playing: None,
            context_uri: String::new(),
            context_label: String::new(),
            context_len: 0,
            context_revision: 0,
            context_index: 0,
            shuffle: false,
            repeat: RepeatMode::Off,
            auto_advance: true,
            audio_loading: false,
            playing: false,
            paused: false,
            mixing: false,
            mixing_from: None,
            mix_preview: None,
            position_ms: 0,
            playback_generation: 0,
            ab_repeat: AbRepeat::Off,
            ab_repeat_available: false,
            duration_ms: 0,
            volume: 0.8,
            finished_serial: 0,
            empty_next_serial: 0,
            error_serial: 0,
            error: None,
            format_label: String::new(),
            stream_format: None,
            sample_rate: 0,
            audio_backend: "",
            dj_level: 0.,
            upcoming: Arc::new(Vec::new()),
            sessions: Arc::new(Vec::new()),
            can_undo: false,
            clip: false,
            queued_count: 0,
            queued_duration_ms: 0,
            output_lost_serial: 0,
            skip_serial: 0,
            skipped_generation: 0,
            from_context: false,
        }
    }
}

impl PlayerState {
    pub fn is_playing(&self) -> bool {
        self.playing && !self.paused && self.now_playing.is_some()
    }

    fn ab_output_available(&self, duration_ms: u64) -> bool {
        duration_ms >= MIN_AB_GAP_MS && self.now_playing.as_ref().is_some_and(|t| t.narration.is_none())
    }

    pub fn is_context_active(&self, uri: &str) -> bool {
        self.context_uri == uri && self.now_playing.is_some()
    }
}

/// Commands accepted by the player service.
pub enum PlayerCommand {
    PlayContext {
        label: String,
        uri: String,
        tracks: Vec<Track>,
        start: usize,
    },
    PlayTrack(Track),
    PlayOnce(Track),
    /// Like `PlayOnce`, but from the middle of a song. Clips can follow each other, and what
    /// they interrupted comes back after the last one.
    PlayClip { track: Track, start_ms: u64 },
    EndClips,
    SetShuffleMode(ShuffleMode),
    SetSmartCrossfade(bool),
    SetPauseOnDisconnect(bool),
    /// Temporary multiplier, independent of the user's saved volume.
    SetSleepGain(f32),
    /// Let the current song play to its natural end without a handover.
    SleepAtEnd(bool),
    /// Track URI to expiration in Unix seconds.
    SetSnoozes(HashMap<String, u64>),
    /// Most recent first.
    SetRecentTracks(Vec<String>),
    /// Index from UpcomingSource::UserQueue, including hidden entries.
    RemoveQueued(usize),
    Undo,
    ResumeSession(usize),
    SetSessionFile(Option<std::path::PathBuf>),
    ClearSessions,
    Prefetch(String),
    TogglePause,
    SetPaused(bool),
    Transfer {
        label: String,
        uri: String,
        tracks: Vec<Track>,
        index: usize,
        position_ms: u64,
        paused: bool,
    },
    Next,
    Previous,
    SeekMs(u64),
    SetAbRepeat { generation: u64, action: AbRepeatAction },
    SetVolume(f32),
    SetEqualizer {
        enabled: bool,
        gains: [f32; EQ_BANDS],
    },
    ToggleShuffle,
    SetShuffle(bool),
    CycleRepeat,
    SetRepeat(RepeatMode),
    SetAutoAdvance(bool),
    /// How songs without a mix of their own follow each other: without a pause, or faded over
    /// this long.
    SetTransitions { gapless: bool, crossfade_ms: u64 },
    /// How the songs of a context go over into each other, by the uris of the outgoing and the
    /// incoming one. An empty map turns it off.
    SetMix { context_uri: String, blends: HashMap<(String, String), Blend> },
    PreviewMix { songs: [(String, u64); 2], blend: Blend },
    /// Update an audible pair in place. Discard restores the saved blend without
    /// starting another audition.
    EditMix {
        context_uri: String,
        songs: [(String, u64); 2],
        blend: Option<Blend>,
        audition: bool,
    },
    StopMixPreview,
    /// Silence a preview while a control is being dragged; release is played later.
    HoldMixPreview,
    SetBlockedArtists(Vec<String>),
    SetOutput(Option<String>),
    /// The system default changed while the user was following it.
    DefaultOutputChanged(Option<String>),
    ClearQueue,
    /// Clears all upcoming tracks (user queue, remaining context, and autoplay continuation).
    ClearUpcoming,
    /// Clears remaining context tracks after the current track.
    ClearContextUpcoming,
    /// Clears upcoming autoplay recommendations.
    ClearAutoplay,
    /// Removes a single upcoming entry from the user queue, context, or autoplay tail.
    RemoveUpcoming(UpcomingSource),
    PlayNext(Track),
    AddToQueue(Track),
    /// Plays the item at this index of the published `upcoming` snapshot.
    PlayUpcoming(usize),
    /// Moves a track within the user queue, context order or autoplay tail.
    MoveUpcoming { from: usize, to: usize },
    AppendDj { revision: u64, tracks: Vec<Track> },
    SkipDjSpeech(bool),
    Stop,
    /// Replaces the context/volume without starting playback (used for restore).
    Restore {
        label: String,
        uri: String,
        tracks: Vec<Track>,
        index: usize,
        position_ms: u64,
        volume: f32,
    },
}

/// A handle to the background player service.
#[derive(Clone)]
pub struct Player {
    eq: Arc<EqShared>,
    tx: Sender<PlayerCommand>,
    shared: Arc<Mutex<Arc<PlayerState>>>,
}

impl Player {
    pub fn outputs() -> Vec<(String, String)> {
        AudioOutput::outputs()
    }
    pub fn spawn(session: AuthSession) -> Self {
        Self::spawn_with(session, AudioCache::default_dir())
    }

    pub fn spawn_with(session: AuthSession, cache: AudioCache) -> Self {
        let (tx, rx) = mpsc::channel::<PlayerCommand>();
        let shared = Arc::new(Mutex::new(Arc::new(PlayerState::default())));
        let shared2 = shared.clone();
        let eq = Arc::new(EqShared::new());
        let output_eq = eq.clone();
        std::thread::spawn(move || {
            // The formats an account may play say nothing about the next one.
            tide_core::spclient::reset_format_access();
            let loader = match Loader::new(ApiClient::from_session(&session), cache.clone()) {
                Ok(loader) => loader,
                Err(e) => {
                    eprintln!("player runtime: {e}");
                    return;
                }
            };
            let sp = loader.sp.clone();
            loader.spawn(async move { sp.warm_up().await });
            let engine = Engine::new(shared2, rx, loader, cache, output_eq);
            engine.run();
        });
        Self { tx, shared, eq }
    }

    /// Brings every song to this loudness in LUFS. `None` plays them as they are.
    pub fn set_level(&self, lufs: Option<f32>) {
        self.eq.set_level(lufs);
    }

    /// Cheap snapshot of the full player state.
    pub fn snapshot(&self) -> Arc<PlayerState> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn send(&self, cmd: PlayerCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn play_context(&self, label: String, uri: String, tracks: Vec<Track>, start: usize) {
        self.send(PlayerCommand::PlayContext {
            label,
            uri,
            tracks,
            start,
        });
    }

    pub fn play_track(&self, track: Track) {
        self.send(PlayerCommand::PlayTrack(track));
    }

    pub fn prefetch(&self, uri: &str) {
        if !uri.is_empty() {
            self.send(PlayerCommand::Prefetch(uri.to_string()));
        }
    }

    pub fn toggle_pause(&self) {
        self.send(PlayerCommand::TogglePause);
    }

    pub fn next(&self) {
        self.send(PlayerCommand::Next);
    }

    pub fn previous(&self) {
        self.send(PlayerCommand::Previous);
    }

    pub fn seek_ms(&self, ms: u64) {
        self.send(PlayerCommand::SeekMs(ms));
    }

    pub fn set_volume(&self, volume: f32) {
        self.send(PlayerCommand::SetVolume(volume));
    }

    pub fn equalizer(&self) -> &EqShared {
        &self.eq
    }

    pub fn toggle_shuffle(&self) {
        self.send(PlayerCommand::ToggleShuffle);
    }

    pub fn set_shuffle(&self, on: bool) {
        self.send(PlayerCommand::SetShuffle(on));
    }

    pub fn cycle_repeat(&self) {
        self.send(PlayerCommand::CycleRepeat);
    }

    pub fn set_repeat(&self, mode: RepeatMode) {
        self.send(PlayerCommand::SetRepeat(mode));
    }

    pub fn set_auto_advance(&self, on: bool) {
        self.send(PlayerCommand::SetAutoAdvance(on));
    }

    pub fn set_blocked_artists(&self, artists: Vec<String>) {
        self.send(PlayerCommand::SetBlockedArtists(artists));
    }

    pub fn play_next(&self, track: Track) {
        self.send(PlayerCommand::PlayNext(track));
    }

    pub fn add_to_queue(&self, track: Track) {
        self.send(PlayerCommand::AddToQueue(track));
    }

    pub fn play_upcoming(&self, index: usize) {
        self.send(PlayerCommand::PlayUpcoming(index));
    }

    pub fn move_upcoming(&self, from: usize, to: usize) {
        self.send(PlayerCommand::MoveUpcoming { from, to });
    }

    pub fn stop(&self) {
        self.send(PlayerCommand::Stop);
    }
}
