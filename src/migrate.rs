//! Moving over from the Electron Tide, asked once: its preferences, pinned songs and play
//! history, from its profile (`%APPDATA%\tide`). That profile is only ever read, and no
//! cookie, token or sign-in of it is kept.
//!
//! Tide keeps most of it in `localStorage` (Chromium's LevelDB), the rest in a few JSON
//! files. `TIDE_OLD_PROFILE=<dir>` points a test run at a made-up profile.

mod leveldb;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use crate::model::{Link, Thumb, Track};
use crate::tidelib::Play;

/// In the data folder once the question is settled.
const MARKER: &str = "migrated-from-tide";

/// The `localStorage` keys read. No other is kept: Tide's also hold sign-in tokens.
const KEYS: [&str; 14] = [
    "orchard:user-preferences",
    "orchard:pinned-tracks",
    "orchard:replay-events",
    "orchard:playback-state",
    "orchard:source-mode",
    "orchard:font-family",
    "orchard:perf-mode",
    "orchard:listening-party-name",
    "om:theme",
    "om:lyric-style",
    "om:lyric-offsets",
    "om:time-left",
    "om:rail",
    "tide:background",
];

static SETTINGS: OnceLock<HashMap<String, String>> = OnceLock::new();
/// Imported, and not yet saved with the app's settings.
static PENDING: AtomicBool = AtomicBool::new(false);

/// A setting brought over in this run, which goes before the saved one.
pub fn get(key: &str) -> Option<String> {
    SETTINGS.get()?.get(key).cloned()
}

/// The app has saved its settings, the imported ones among them: don't ask again. Until
/// then a crash asks again, and importing twice adds nothing twice.
pub fn saved(data_dir: &Path) {
    if PENDING.swap(false, Ordering::Relaxed) {
        mark(data_dir);
    }
}

fn mark(data_dir: &Path) {
    if let Err(e) = std::fs::write(data_dir.join(MARKER), "") {
        log::warn!("migration marker: {e}");
    }
}

fn old_profile() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("TIDE_OLD_PROFILE") {
        return Some(d.into());
    }
    // Test and development runs never read the real one.
    if cfg!(test) || std::env::var_os("YTM_DATA_DIR").is_some() || std::env::var_os("YTM_BACKGROUND").is_some() {
        return None;
    }
    // Electron's `userData`: the app's name under the system's settings folder.
    Some(directories::BaseDirs::new()?.config_dir().join("tide"))
}

/// What the old profile holds, as read.
#[derive(Default)]
struct Old {
    local: HashMap<String, String>,
    session: Value,
    launch: Value,
    memory: Value,
    graphics: Value,
    network: Value,
    soundcloud: Value,
}

impl Old {
    fn read(dir: &Path) -> Self {
        let json = |name: &str| std::fs::read(dir.join(name)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let local = leveldb::read(&dir.join("Local Storage").join("leveldb"), |k| local_key(k).is_some_and(|k| KEYS.contains(&k.as_str())));
        Self {
            local: local.into_iter().filter_map(|(k, v)| Some((local_key(&k)?, chromium_string(&v)?))).collect(),
            session: json("session-state.json"),
            launch: json("launch-preferences.json"),
            memory: json("memory-trim-preferences.json"),
            graphics: json("graphics-mode.json"),
            network: json("network-preferences.json"),
            soundcloud: json("soundcloud-settings.json"),
        }
    }

    fn text(&self, key: &str) -> Option<&str> {
        self.local.get(key).map(String::as_str)
    }

    fn json(&self, key: &str) -> Value {
        self.text(key).and_then(|v| serde_json::from_str(v).ok()).unwrap_or_default()
    }
}

/// A string as Chromium stores it: a byte for the encoding, then the text.
fn chromium_string(b: &[u8]) -> Option<String> {
    let (&kind, rest) = b.split_first()?;
    match kind {
        0 => Some(String::from_utf16_lossy(&rest.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect::<Vec<_>>())),
        1 => Some(rest.iter().map(|&b| b as char).collect()),
        _ => None,
    }
}

/// The page's own key in a `localStorage` record's: `_file://\0<key>`.
fn local_key(raw: &[u8]) -> Option<String> {
    let rest = raw.strip_prefix(b"_file://")?;
    chromium_string(rest.get(rest.iter().position(|&b| b == 0)? + 1..)?)
}

/// At start, before the settings are read: if there's an old profile and it was never
/// asked, ask, and bring it over. `current` reads the saved settings.
pub fn run(data_dir: &Path, current: &dyn Fn(&str) -> Option<String>) {
    if data_dir.join(MARKER).exists() {
        return;
    }
    let Some(dir) = old_profile().filter(|d| d.join("Local Storage").is_dir()) else { return };
    if let Err(e) = std::fs::create_dir_all(data_dir) {
        log::warn!("migration: {e}");
        return;
    }
    let answer = rfd::MessageDialog::new()
        .set_title(crate::tr!("migrate-title"))
        .set_description(crate::tr!("migrate-ask"))
        .set_buttons(rfd::MessageButtons::YesNo)
        .show();
    if answer != rfd::MessageDialogResult::Yes {
        mark(data_dir);
        return;
    }
    let old = Old::read(&dir);
    if old.local.is_empty() {
        // Nothing marked: it asks again next time.
        rfd::MessageDialog::new().set_title(crate::tr!("migrate-title")).set_description(crate::tr!("migrate-failed")).show();
        return;
    }
    crate::tidelib::init(data_dir);
    let kept = crate::tidelib::import(pins(&old), plays(&old));
    system(&old, data_dir);
    let _ = SETTINGS.set(settings(&old, current));
    PENDING.store(kept, Ordering::Relaxed);
}

/// The two settings this app keeps in files of their own; both apply from the next start.
fn system(old: &Old, data_dir: &Path) {
    if old.graphics["graphicsMode"] == "integrated"
        && let Err(e) = crate::renderer::set_integrated(data_dir, true)
    {
        log::warn!("graphics mode: {e}");
    }
    // Only over the default: a proxy set here stays.
    if old.network["proxyMode"] == "direct"
        && crate::proxy::load(data_dir) == crate::proxy::Setting::System
        && let Err(e) = crate::proxy::save(data_dir, &crate::proxy::Setting::Off)
    {
        log::warn!("proxy mode: {e:#}");
    }
}

/// Tide's settings under this app's keys, in the forms it saves them.
fn settings(old: &Old, current: &dyn Fn(&str) -> Option<String>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut set = |key: &str, value: String| {
        out.insert(key.to_owned(), value);
    };
    let flag = |on: bool| if on { "1" } else { "0" }.to_owned();
    let prefs = old.json("orchard:user-preferences");

    for (theirs, ours) in [
        ("autoplayEnabled", "autoplay"),
        ("closeToTrayEnabled", "close_to_tray"),
        ("crossfadeEnabled", "crossfade"),
        ("discordRpcEnabled", "discord_enabled"),
        ("volumeNormalizationEnabled", "normalize"),
        ("immersiveBackgroundsEnabled", "anim_bg"),
    ] {
        if let Some(on) = prefs[theirs].as_bool() {
            set(ours, flag(on));
        }
    }
    if let Some(gain) = prefs["volume"].as_f64() {
        // Tide's volume is the gain itself; the logarithmic slider's position is its cube root.
        let log = current("log_volume").is_none_or(|v| v == "1");
        let gain = gain.clamp(0.0, 1.0) as f32;
        set("volume", if log { gain.cbrt() } else { gain }.to_string());
        set("log_volume", flag(log));
    }
    match prefs["repeatMode"].as_str() {
        Some("off") => set("repeat", "off".into()),
        Some("queue") => set("repeat", "all".into()),
        Some("one") => set("repeat", "one".into()),
        _ => {}
    }
    if let Some(secs) = prefs["crossfadeSeconds"].as_f64() {
        set("crossfade_secs", (secs.round() as u32).to_string());
    }
    // Here skipping is on or off: only Tide's "skip automatically" is on.
    if let Some(mode) = prefs["sponsorBlockMode"].as_str() {
        set("sponsorblock", flag(mode == "auto"));
    }
    match prefs["themePreference"].as_str() {
        Some(mode @ ("dark" | "system")) => set("appearance", mode.into()),
        Some("oled") => {
            set("appearance", "dark".into());
            set("flat_bg", "1".into());
            set("flat_color", "#000000".into());
        }
        _ => {}
    }
    match prefs["accentColorSource"].as_str() {
        Some("artwork") => set("custom_accent", String::new()),
        Some("custom") => {
            if let Some(hex) = prefs["customAccentColor"].as_str().filter(|h| crate::preset::hex(h).is_some()) {
                set("custom_accent", hex.into());
            }
        }
        _ => {}
    }
    if let Some(scale) = prefs["uiScale"].as_f64().filter(|s| *s != 1.0) {
        set("zoom", scale.clamp(0.85, 1.5).to_string());
    }

    let theme = |id: &str| crate::preset::all().iter().any(|p| p.id == id);
    match old.text("om:theme") {
        Some("") => set("theme", crate::preset::DEFAULT_ID.into()),
        Some(id) if theme(id) => set("theme", id.into()),
        _ => {}
    }
    if let Some(id) = old.text("om:lyric-style").filter(|id| theme(id)) {
        set("lyric_look", id.into());
    }
    for (theirs, ours) in [("om:time-left", "time_left"), ("om:rail", "sidebar_collapsed")] {
        if let Some(v) = old.text(theirs) {
            set(ours, flag(v == "1"));
        }
    }
    if let Some(mode) = old.soundcloud["mode"].as_str().or_else(|| old.text("orchard:source-mode")).filter(|m| matches!(*m, "ytm" | "sc" | "both")) {
        set("source", mode.into());
    }
    if let Some(font) = old.text("orchard:font-family").filter(|f| !f.is_empty()) {
        set("font", font.into());
    }
    if let Some(name) = old.text("orchard:listening-party-name") {
        set("jam_name", name.into());
    }
    let background = old.json("tide:background");
    if let Some(speed) = background["speed"].as_f64() {
        set("bg_speed", format!("{speed:.2}"));
    }
    if let Some(percent) = background["brightness"].as_f64() {
        set("bg_brightness", format!("{:.2}", percent / 100.0));
    }

    if old.launch["startAtLogin"] == true {
        set("autostart", if old.launch["startInTray"] == true { "tray" } else { "window" }.into());
    }
    if let Some(on) = old.memory["enabled"].as_bool() {
        set("trim", flag(on));
    }
    if let Some(secs) = old.memory["intervalSeconds"].as_u64() {
        set("trim_secs", secs.to_string());
    }

    if prefs["performanceModeEnabled"] == true || old.text("orchard:perf-mode") == Some("1") {
        // What Settings › Performance mode sets, and what it brings back when turned off.
        set("perf_prev", "1|11101".into());
        set("anim_speed", "off".into());
        for key in ["anim_bg", "glass_on", "reactive_bg", "visualizer", "smooth_scroll"] {
            set(key, "0".into());
        }
    }

    // Tide's offsets are per song, added to the clock; here they're per song and source,
    // taken off it. What was already set here stays.
    let theirs = old.json("om:lyric-offsets");
    if let Some(theirs) = theirs.as_object().filter(|o| !o.is_empty()) {
        let mut ours: HashMap<String, f32> = current("lyric_song_offsets").and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
        for (id, secs) in theirs.iter().filter_map(|(id, v)| Some((id, v.as_f64()?))) {
            for source in crate::lyrics::Provider::ALL {
                ours.entry(format!("{id}|{}", source.key())).or_insert(-secs as f32);
            }
        }
        set("lyric_song_offsets", serde_json::to_string(&ours).unwrap_or_default());
    }

    // The queue it was left on, unless this app has one of its own.
    if current("session").is_none_or(|s| s.is_empty())
        && prefs["playbackStatePersistenceEnabled"] != false
        && let Some(session) = session(old)
    {
        set("session", session);
    }
    out
}

/// The song and queue Tide was on, as this app saves its own (stopped at the start).
fn session(old: &Old) -> Option<String> {
    let mut state = old.session["orchard:playback-state"].clone();
    if let Some(s) = state.as_str() {
        state = serde_json::from_str(s).ok()?;
    }
    if state.is_null() {
        state = old.json("orchard:playback-state");
    }
    let active = track(&state["activeTrack"])?;
    let mut queue: Vec<Track> = state["queue"].as_array().into_iter().flatten().filter_map(track).collect();
    let index = queue.iter().position(|t| t.id == active.id).unwrap_or_else(|| {
        queue.insert(0, active);
        0
    });
    Some(json!({"queue": queue, "index": index, "position_ms": 0, "duration_ms": 0}).to_string())
}

fn pins(old: &Old) -> Vec<Track> {
    old.json("orchard:pinned-tracks").as_array().into_iter().flatten().filter_map(track).collect()
}

/// Replay's plays: `{ track, playedAt (ms), listenedSeconds }`.
fn plays(old: &Old) -> Vec<Play> {
    old.json("orchard:replay-events")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some(Play { at: e["playedAt"].as_u64()? / 1000, secs: e["listenedSeconds"].as_f64().unwrap_or(0.0).round() as u32, measured: false, track: track(&e["track"])? })
        })
        .collect()
}

/// A track as Tide stores it. Replay's have less than the others.
fn track(v: &Value) -> Option<Track> {
    let text = |k: &str| v[k].as_str().filter(|s| !s.is_empty());
    let id = text("id")?;
    let ids = v["artistBrowseIds"].as_array();
    let artists: Vec<Link> = v["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().or(a["name"].as_str()))
        .enumerate()
        .map(|(i, name)| Link { name: name.to_owned(), id: ids.and_then(|ids| ids.get(i)?.as_str()).map(str::to_owned) })
        .collect();
    let artists = if artists.is_empty() { text("artist").map(|name| Link { name: name.to_owned(), id: None }).into_iter().collect() } else { artists };
    // "3:25", when the seconds aren't given.
    let clock = || text("duration")?.split(':').try_fold(0u32, |all, part| all.checked_mul(60)?.checked_add(part.trim().parse().ok()?));
    let thumbs = text("thumbnail").map(|url| {
        // A video's frame is 4:3 or 16:9 by its name; covers are square.
        let (width, height) = match url.contains("i.ytimg.com") {
            true if ["hq720", "maxres", "mqdefault"].iter().any(|n| url.contains(n)) => (1280, 720),
            true => (480, 360),
            false => (544, 544),
        };
        Thumb { url: crate::model::sized(url, 544), width, height }
    });
    Some(Track {
        id: id.to_owned(),
        title: text("title").unwrap_or(id).to_owned(),
        artists,
        album: text("album").map(|name| Link { name: name.to_owned(), id: text("albumId").map(str::to_owned) }),
        duration: v["durationSeconds"].as_f64().map(|s| s.round() as u32).filter(|s| *s > 0).or_else(clock),
        thumbs: thumbs.into_iter().collect(),
        video: v["mediaKind"] == "video",
        explicit: v["explicit"] == true,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up profile, written the way Chromium and Tide write theirs.
    fn profile(dir: &Path, local: &[(&str, &str)]) {
        let db = dir.join("Local Storage").join("leveldb");
        std::fs::create_dir_all(&db).unwrap();
        let writes: Vec<(Vec<u8>, Vec<u8>)> = local
            .iter()
            .map(|(k, v)| {
                let value = if v.is_ascii() { [&[1], v.as_bytes()].concat() } else { std::iter::once(0).chain(v.encode_utf16().flat_map(u16::to_le_bytes)).collect() };
                ([&b"_file://\0\x01"[..], k.as_bytes()].concat(), value)
            })
            .collect();
        let writes: Vec<(&[u8], Option<&[u8]>)> = writes.iter().map(|(k, v)| (&k[..], Some(&v[..]))).collect();
        std::fs::write(db.join("000003.log"), leveldb::tests::log_file(1, &writes)).unwrap();
    }

    #[test]
    fn an_old_profile_is_read_and_left_as_it_was() {
        let dir = std::env::temp_dir().join(format!("tide-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefs = r##"{"volume":0.125,"repeatMode":"queue","autoplayEnabled":false,"crossfadeSeconds":8,"sponsorBlockMode":"button","themePreference":"oled","accentColorSource":"custom","customAccentColor":"#ff8800","uiScale":1.2}"##;
        let pinned = r#"[{"id":"vid1","title":"Canción","artists":["Uno","Dos"],"artistBrowseIds":["UC1"],"album":"Disco","albumId":"MPRE1","duration":"3:25","thumbnail":"https://lh3.googleusercontent.com/x=w120-h120-l90-rj"},{"title":"no id"}]"#;
        let replay = r#"[{"playedAt":1700000000500,"listenedSeconds":61.4,"track":{"id":"sc:5","title":"T","artist":"A","durationSeconds":90,"mediaKind":"audio"}},{"track":{}}]"#;
        profile(
            &dir,
            &[
                ("orchard:user-preferences", prefs),
                ("orchard:pinned-tracks", pinned),
                ("orchard:replay-events", replay),
                ("om:theme", "apple-music"),
                ("om:lyric-style", "not-a-theme"),
                ("om:lyric-offsets", r#"{"vid1":0.5}"#),
                ("orchard_supabase_session", "a token that stays where it is"),
            ],
        );
        std::fs::write(dir.join("launch-preferences.json"), r#"{"startAtLogin":true,"startInTray":true}"#).unwrap();
        std::fs::write(dir.join("session-state.json"), r#"{"orchard:playback-state":{"activeTrack":{"id":"b","title":"B"},"queue":[{"id":"a","title":"A"},{"id":"b","title":"B"}]}}"#).unwrap();
        let bytes = || {
            let mut files: Vec<PathBuf> = [dir.clone(), dir.join("Local Storage/leveldb")].iter().flat_map(|d| std::fs::read_dir(d).unwrap().flatten().map(|e| e.path())).filter(|p| p.is_file()).collect();
            files.sort();
            files.into_iter().map(|p| (std::fs::read(&p).unwrap(), p)).collect::<Vec<_>>()
        };
        let before = bytes();

        let old = Old::read(&dir);
        assert!(!old.local.contains_key("orchard_supabase_session"));
        let got = settings(&old, &|k| (k == "lyric_song_offsets").then(|| r#"{"vid1|lrclib-synced":2.0}"#.to_owned()));
        for (key, value) in [
            ("volume", "0.5"),
            ("log_volume", "1"),
            ("repeat", "all"),
            ("autoplay", "0"),
            ("crossfade_secs", "8"),
            ("sponsorblock", "0"),
            ("appearance", "dark"),
            ("flat_bg", "1"),
            ("custom_accent", "#ff8800"),
            ("zoom", "1.2"),
            ("theme", "apple-music"),
            ("autostart", "tray"),
        ] {
            assert_eq!(got.get(key).map(String::as_str), Some(value), "{key}");
        }
        assert!(!got.contains_key("lyric_look") && !got.contains_key("close_to_tray"));
        let offsets: HashMap<String, f32> = serde_json::from_str(&got["lyric_song_offsets"]).unwrap();
        assert_eq!(offsets["vid1|lrclib-synced"], 2.0);
        assert!(offsets.values().filter(|v| **v == -0.5).count() == crate::lyrics::Provider::ALL.len() - 1);
        let session: Value = serde_json::from_str(&got["session"]).unwrap();
        assert_eq!((session["index"].as_u64(), session["queue"].as_array().unwrap().len()), (Some(1), 2));
        // A queue already saved here isn't replaced.
        assert!(!settings(&old, &|k| (k == "session").then(|| "{}".to_owned())).contains_key("session"));

        let pinned = pins(&old);
        assert_eq!(pinned.len(), 1);
        let t = &pinned[0];
        assert_eq!((t.title.as_str(), t.artist_line().as_str(), t.duration), ("Canción", "Uno, Dos", Some(205)));
        assert_eq!((t.first_artist_id(), t.album.as_ref().and_then(|a| a.id.as_deref())), (Some("UC1"), Some("MPRE1")));
        assert!(t.thumbs[0].url.contains("w544-h544"));
        let played = plays(&old);
        assert_eq!(played.len(), 1);
        assert_eq!((played[0].at, played[0].secs, played[0].track.id.as_str(), played[0].track.duration), (1_700_000_000, 61, "sc:5", Some(90)));

        assert_eq!(bytes(), before, "the old profile is only read");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A profile Chromium itself wrote (a `.ldb` table and a log), with the made-up data of
    /// the page in the report: `TIDE_OLD_PROFILE=<user-data-dir>/Default`.
    #[test]
    #[ignore]
    fn reads_a_profile_chromium_wrote() {
        let old = Old::read(Path::new(&std::env::var("TIDE_OLD_PROFILE").expect("TIDE_OLD_PROFILE")));
        let got = settings(&old, &|_| None);
        assert_eq!((got["volume"].as_str(), got["repeat"].as_str(), got["sidebar_collapsed"].as_str(), got["time_left"].as_str()), ("0.5", "one", "1", "1"));
        // Set, then removed.
        assert!(!got.contains_key("theme"));
        let pinned = pins(&old);
        assert_eq!((pinned.len(), pinned[149].title.as_str(), pinned[0].artist_line().as_str()), (150, "Canción inventada 149", "Artista Ñ"));
        assert_eq!(plays(&old).len(), 150);
    }

    #[test]
    fn performance_mode_comes_over() {
        let old = Old { local: [("orchard:perf-mode".to_owned(), "1".to_owned())].into(), ..Default::default() };
        let got = settings(&old, &|_| None);
        assert_eq!((got["anim_speed"].as_str(), got["glass_on"].as_str(), got["perf_prev"].as_str()), ("off", "0", "1|11101"));
    }
}
