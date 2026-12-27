//! Local audio files: folder scanning, `spotify:local:` URI registry and
//! conversion to playable [`Track`] values. Decoding itself lives in
//! `tide-audio::decode_file` (Symphonia: MP3/AAC/FLAC/Ogg/WAV).

use crate::catalog::{AlbumRef, ArtistRef, Track};
use crate::error::SpotifyError;
use crate::user_data::data_dir;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

const AUDIO_EXTS: &[&str] = &["mp3", "flac", "ogg", "oga", "wav", "m4a", "aac"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalFile {
    pub uri: String,
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
}

impl LocalFile {
    pub fn as_track(&self) -> Track {
        let artists = if self.artist.is_empty() {
            Vec::new()
        } else {
            vec![ArtistRef {
                uri: String::new(),
                name: self.artist.clone(),
            }]
        };
        Track {
            uri: self.uri.clone(),
            title: self.title.clone(),
            artists,
            artist_names: if self.artist.is_empty() {
                "Unknown artist".into()
            } else {
                self.artist.clone()
            },
            album: if self.album.is_empty() {
                None
            } else {
                Some(AlbumRef {
                    uri: String::new(),
                    name: self.album.clone(),
                })
            },
            duration_ms: self.duration_ms,
            art: Default::default(),
            color: None,
            playable: true,
            explicit: false,
            track_number: 0,
            disc_number: 0,
            playcount: None,
            added_at: String::new(),
            narration: None,
        }
    }
}

pub fn registry_path() -> PathBuf {
    data_dir().join("local_files.json")
}

pub fn load_registry_from(path: &Path) -> Vec<LocalFile> {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn load_registry() -> Vec<LocalFile> {
    load_registry_from(&registry_path())
}

pub fn save_registry_to(path: &Path, files: &[LocalFile]) -> Result<(), SpotifyError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(files)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn save_registry(files: &[LocalFile]) -> Result<(), SpotifyError> {
    save_registry_to(&registry_path(), files)
}

fn enc_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn path_hash(path: &Path) -> String {
    let mut h = DefaultHasher::new();
    path.to_string_lossy().hash(&mut h);
    format!("{:08x}", h.finish() as u32)
}

fn parse_stem(stem: &str) -> (String, String) {
    if let Some((artist, title)) = stem.split_once(" - ") {
        let artist = artist.trim();
        let title = title.trim();
        if !artist.is_empty() && !title.is_empty() {
            return (artist.to_string(), title.to_string());
        }
    }
    ("Local Files".to_string(), stem.trim().to_string())
}

fn make_uri(artist: &str, album: &str, title: &str, duration_ms: u64) -> String {
    format!(
        "spotify:local:{}:{}:{}:{}",
        enc_component(artist),
        enc_component(album),
        enc_component(title),
        duration_ms
    )
}

/// Whether the name is that of a format [`scan_and_register`] takes.
pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| AUDIO_EXTS.iter().any(|x| ext.eq_ignore_ascii_case(x)))
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() { continue; }
        #[cfg(windows)]
        if kind.is_dir() {
            use std::os::windows::fs::MetadataExt;
            // Do not descend into directory junctions (including loops).
            if entry.metadata().is_ok_and(|m| m.file_attributes() & 0x400 != 0) { continue; }
        }
        if kind.is_dir() {
            collect_files(&path, out);
        } else if is_audio_file(&path) {
            out.push(path);
        }
    }
}

/// The tags of a file, and where it has none its name and folder. `known` is the
/// uri it had before: history and queues refer to it, so new tags do not change it.
fn local_file_from_path(path: &Path, known: Option<&String>, existing: &HashSet<String>) -> LocalFile {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string();
    let info = tide_audio::probe_info(path).unwrap_or_default();
    let (artist, title) = match (info.artist.is_empty(), info.title.is_empty()) {
        (false, false) => (info.artist, info.title),
        (true, true) => parse_stem(&stem),
        (true, false) => (parse_stem(&stem).0, info.title),
        (false, true) => (info.artist, parse_stem(&stem).1),
    };
    let album = if info.album.is_empty() {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("Local Files")
            .to_string()
    } else {
        info.album
    };
    let duration_ms = info.duration_ms;
    let mut uri = known.cloned().unwrap_or_else(|| make_uri(&artist, &album, &title, duration_ms));
    if existing.contains(&uri) {
        uri = format!("{uri}:{}", path_hash(path));
    }
    LocalFile {
        uri,
        path: path.to_path_buf(),
        title,
        artist,
        album,
        duration_ms,
    }
}

/// Scans `folders` recursively, replaces registry entries for those folders and
/// persists the merged registry. Returns the complete updated registry. Single
/// audio files may stand among the folders.
pub fn scan_and_register(folders: &[PathBuf]) -> Result<Vec<LocalFile>, SpotifyError> {
    let existing = scan(load_registry(), folders)?;
    save_registry(&existing)?;
    Ok(existing)
}

fn scan(mut existing: Vec<LocalFile>, folders: &[PathBuf]) -> Result<Vec<LocalFile>, SpotifyError> {
    let mut paths: Vec<PathBuf> = Vec::new();
    // A single file that is gone is no reason to fail. On a disconnected drive it stays known.
    let folders: Vec<&PathBuf> = folders
        .iter()
        .filter(|p| !is_audio_file(p) || p.exists() || p.parent().is_some_and(Path::exists))
        .collect();
    for &folder in &folders {
        if is_audio_file(folder) && !folder.is_dir() {
            if folder.is_file() {
                paths.push(folder.clone())
            }
            continue;
        }
        // A disconnected drive should not erase the previous index.
        fs::read_dir(folder)?;
        collect_files(folder, &mut paths);
    }
    paths.sort();
    paths.dedup();
    let known: HashMap<PathBuf, String> = existing.iter().map(|f| (f.path.clone(), f.uri.clone())).collect();
    // Remove old entries that belong to the rescanned folders.
    existing.retain(|f| {
        !folders
            .iter()
            .any(|folder| f.path.starts_with(folder))
    });
    let mut ids: HashSet<_> = existing.iter().map(|f| f.uri.clone()).collect();
    for path in paths {
        let entry = local_file_from_path(&path, known.get(&path), &ids);
        ids.insert(entry.uri.clone());
        existing.push(entry);
    }
    existing.sort_by(|a, b| {
        a.artist
            .to_lowercase()
            .cmp(&b.artist.to_lowercase())
            .then_with(|| a.album.to_lowercase().cmp(&b.album.to_lowercase()))
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
    Ok(existing)
}

pub fn path_for_uri(uri: &str) -> Option<PathBuf> {
    load_registry()
        .into_iter()
        .find(|f| f.uri == uri)
        .map(|f| f.path)
}

pub fn all_tracks() -> Vec<Track> {
    load_registry().iter().map(LocalFile::as_track).collect()
}

/// Probe embedded artwork only on a caller-selected local path.
pub fn embedded_cover(path: &Path) -> Option<Vec<u8>> {
    tide_audio::local::probe_embedded_cover(path)
}

/// Read an optional bounded user-provided local lyric sidecar using the
/// guarded local-artwork file policy. No network or folder scan. Comes as UTF-8.
pub fn lyric_sidecar(path: &Path) -> Option<(bool, Vec<u8>)> {
    let (timed, bytes) = tide_audio::local::read_lyric_sidecar(path)?;
    Some((timed, tide_audio::text::decode(&bytes).into_bytes()))
}

/// True for local-file URIs handled without any Spotify network request.
pub fn is_local_uri(uri: &str) -> bool {
    uri.starts_with("spotify:local:")
}

/// True for local-file URIs or `file://` paths.
pub fn is_playable_local(uri: &str) -> bool {
    is_local_uri(uri) || uri.starts_with("file://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_artist_title_and_makes_uri() {
        let (artist, title) = parse_stem("Daft Punk - Instant Crush");
        assert_eq!(artist, "Daft Punk");
        assert_eq!(title, "Instant Crush");
        assert_eq!(parse_stem("Untitled"), ("Local Files".into(), "Untitled".into()));
        assert_eq!(
            make_uri("A B", "Alb", "T:1", 1234),
            "spotify:local:A%20B:Alb:T%3A1:1234"
        );
        assert!(is_local_uri("spotify:local:A:Alb:T:1234"));
    }

    #[test]
    fn tags_come_before_the_file_name() {
        let frame = |id: &[u8], text: &[u8]| [id, &(text.len() as u32 + 1).to_be_bytes(), &[0, 0, 0], text].concat();
        let tagged = |tag: Vec<u8>| {
            let samples = [0u8; 1600];
            let mut wav = [b"ID3\x03\0\0\0\0\0".as_slice(), &[tag.len() as u8], &tag].concat();
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data");
            wav.extend_from_slice(&(samples.len() as u32).to_le_bytes());
            wav.extend_from_slice(&samples);
            wav
        };
        let dir = std::env::temp_dir().join(format!("tide-local-tags-{}", std::process::id())).join("Folder");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Someone - Something.wav");
        let read = |tag, known: Option<&String>| {
            fs::write(&path, tagged(tag)).unwrap();
            local_file_from_path(&path, known, &HashSet::new())
        };
        let names = |f: &LocalFile| [f.artist.clone(), f.title.clone(), f.album.clone()];

        let plain = read(vec![], None);
        assert_eq!(names(&plain), ["Someone", "Something", "Folder"]);
        let title = read(frame(b"TIT2", b"Real title"), None);
        assert_eq!(names(&title), ["Someone", "Real title", "Folder"]);
        let full = [frame(b"TIT2", b"Title"), frame(b"TPE1", b"Artist"), frame(b"TALB", b"Album")].concat();
        let full = read(full, Some(&plain.uri));
        assert_eq!(names(&full), ["Artist", "Title", "Album"]);
        assert_eq!((full.uri, full.duration_ms), (plain.uri, 100), "the history still finds it");
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn lyrics_in_windows_1251_are_read() {
        let dir = std::env::temp_dir().join(format!("tide-local-lyrics-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let audio = dir.canonicalize().unwrap().join("song.mp3");
        fs::write(&audio, b"").unwrap();
        fs::write(audio.with_extension("lrc"), b"[00:01.00]\xc3\xf0\xf3\xef\xef\xe0 \xea\xf0\xee\xe2\xe8").unwrap();
        // A verbatim path, which canonicalize gives on Windows, is refused.
        #[cfg(windows)]
        let audio = dir.join("song.mp3");
        let (timed, bytes) = lyric_sidecar(&audio).unwrap();
        let lyrics = crate::lyrics::parse_lrc(timed, &bytes).unwrap();
        assert_eq!((lyrics.lines[0].start_ms, lyrics.lines[0].words.as_str()), (1000, "Группа крови"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_files_are_scanned_among_folders() {
        let dir = std::env::temp_dir().join(format!("tide-local-single-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let folder = dir.join("Folder");
        let [inside, single, other] = [folder.join("in.mp3"), dir.join("Someone - Single.MP3"), dir.join("other.mp3")];
        fs::create_dir_all(&folder).unwrap();
        for path in [&inside, &single, &other] {
            fs::write(path, b"").unwrap();
        }
        let paths = |files: &[LocalFile]| {
            let mut all: Vec<_> = files.iter().map(|f| f.path.clone()).collect();
            all.sort();
            all
        };

        let wanted = [folder.clone(), single.clone()];
        let found = scan(vec![], &wanted).unwrap();
        assert_eq!(paths(&found), paths(&scan(found.clone(), &wanted).unwrap()), "nothing comes twice");
        assert_eq!(paths(&found), [inside.clone(), single.clone()], "and its neighbour is left alone");

        // Deleted, and the folder is still scanned.
        fs::remove_file(&single).unwrap();
        assert_eq!(paths(&scan(found.clone(), &wanted).unwrap()), [inside.clone()]);
        // With its whole drive gone it stays known.
        let away = LocalFile { path: dir.join("away").join("x.mp3"), ..found[0].clone() };
        let kept = scan(vec![away.clone()], &[away.path.clone()]).unwrap();
        assert_eq!(paths(&kept), [away.path]);
        assert!(scan(vec![], &[dir.join("missing")]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_roundtrip() {
        let dir = std::env::temp_dir().join(format!("tide-local-test-{}", std::process::id()));
        let path = dir.join("local_files.json");
        let _ = fs::remove_dir_all(&dir);
        let files = vec![LocalFile {
            uri: "spotify:local:A:Alb:T:100".into(),
            path: PathBuf::from("C:/music/a.mp3"),
            title: "T".into(),
            artist: "A".into(),
            album: "Alb".into(),
            duration_ms: 100,
        }];
        save_registry_to(&path, &files).unwrap();
        let loaded = load_registry_from(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].uri, "spotify:local:A:Alb:T:100");
        let _ = fs::remove_dir_all(&dir);
    }
}
