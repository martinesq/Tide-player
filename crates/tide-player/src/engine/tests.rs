use super::*;
use tide_core::catalog::Track;

#[test]
fn narration_levels_quiet_clips_and_limits_peaks() {
    let mut speech = [0.08, -0.08];
    level_narration(&mut speech);
    assert!((speech[0] - 0.1585).abs() < 1e-5);
    assert_eq!(speech[0], -speech[1]);

    let mut quiet = [0.01; 1024];
    quiet[0] = -0.75;
    level_narration(&mut quiet);
    assert_eq!(quiet[1], 0.04);
    assert!((-1.0..-0.8).contains(&quiet[0]));
}

#[test]
fn narration_preserves_silence_and_loud_clips() {
    level_narration(&mut []);
    for mut clip in [[0.0; 2], [0.95, -0.3]] {
        let original = clip;
        level_narration(&mut clip);
        assert_eq!(clip, original);
    }
}

fn track(id: &str) -> Track {
    Track {
        uri: format!("spotify:track:{id}"),
        title: id.into(),
        artist_names: "Artist".into(),
        playable: true,
        ..Default::default()
    }
}

fn artist_track(id: &str, artist: &str) -> Track {
    let mut t = track(id);
    t.artists = vec![tide_core::catalog::ArtistRef {
        uri: format!("spotify:artist:{artist}"),
        name: artist.into(),
    }];
    t
}

#[test]
fn blocked_artists_are_skipped_everywhere() {
    let mut q = QueueModel::new();
    q.set_blocked_artists(vec!["spotify:artist:a".into()]);
    let tracks = vec![
        artist_track("1", "a"),
        artist_track("2", "b"),
        artist_track("3", "a"),
        artist_track("4", "c"),
    ];
    q.set_context("Mix".into(), "spotify:playlist:1".into(), tracks, 1);
    q.add_to_queue(artist_track("q1", "a"));
    q.add_to_queue(artist_track("q2", "c"));
    let up: Vec<_> = q.upcoming(10).into_iter().map(|u| u.track.title).collect();
    assert_eq!(up, ["q2", "4"]);
    assert_eq!(q.next_track(true).unwrap().title, "q2");
    assert_eq!(q.next_track(true).unwrap().title, "4");
    assert!(q.next_track(true).is_none());
    assert_eq!(q.previous_track().unwrap().title, "2");
    assert!(q.previous_track().is_none());
    q.set_single(artist_track("5", "b"));
    assert_eq!(q.append_autoplay(vec![artist_track("x", "a"), artist_track("y", "b")]), 1);
    assert_eq!(q.next_track(true).unwrap().title, "y");
    q.set_blocked_artists(vec![]);
    q.set_context("Mix".into(), "spotify:playlist:1".into(), vec![artist_track("1", "a"), artist_track("2", "b")], 0);
    assert_eq!(q.next_track(true).unwrap().title, "2");
}

#[test]
fn dj_auto_skip_applies_to_start_paging_and_rewind() {
    let mut q = QueueModel::new();
    let mut voice = track("intro");
    voice.narration = Some(tide_core::dj::Clip::from_mp3(vec![], "Hello".into()));
    q.skip_dj_speech = true;
    let set = vec![voice.clone(), voice.clone(), track("a")];
    q.set_context("DJ".into(), tide_core::dj::URI.into(), set.clone(), 0);
    let old = q.revision;
    q.set_context("DJ".into(), tide_core::dj::URI.into(), set, 0);
    q.append_dj(old, vec![track("stale")]);
    assert_eq!(q.current_track().unwrap().title, "a");
    assert!(q.previous_track().is_none());
    q.append_dj(q.revision, vec![voice, track("b")]);
    assert_eq!(q.upcoming(10).len(), 1);
    assert_eq!(q.next_track(true).unwrap().title, "b");
    assert_eq!(q.previous_track().unwrap().title, "a");
    q.skip_dj_speech = false;
    assert_eq!(q.next_track(true).unwrap().title, "intro");
}

#[test]
fn dj_pages_keep_order_and_restore_playback_options() {
    let mut q = QueueModel::new();
    q.repeat = RepeatMode::Track;
    q.set_shuffle(true);
    q.auto_advance = false;
    q.set_context("DJ".into(), tide_core::dj::URI.into(), vec![track("speech"), track("a")], 0);
    assert!(q.auto_advance && !q.shuffle);
    assert_eq!(q.repeat, RepeatMode::Off);
    let revision = q.revision;
    q.append_dj(revision, vec![track("b")]);
    q.append_dj(revision, vec![track("stale")]);
    assert_eq!(q.current_track().unwrap().title, "speech");
    assert_eq!(q.select_upcoming(0).unwrap().title, "a");
    assert_eq!(q.next_track(true).unwrap().title, "b");
    assert!(q.next_track(true).is_none());
    q.set_single(track("other"));
    q.append_dj(q.revision, vec![track("stale")]);
    assert_eq!(q.context_tracks.len(), 1);
    assert!(q.shuffle && !q.auto_advance);
    assert_eq!(q.repeat, RepeatMode::Track);
}

#[test]
fn license_restricted_is_only_403() {
    let status = |code| SpotifyError::Status {
        status: code,
        body: String::new(),
    };
    assert!(license_restricted(&status(403)));
    assert!(!license_restricted(&status(401)));
    assert!(!license_restricted(&status(429)));
    assert!(!license_restricted(&SpotifyError::MissingToken));
}

#[test]
fn context_next_previous_and_repeat() {
    let mut q = QueueModel::new();
    let tracks: Vec<Track> = (0..3).map(|i| track(&i.to_string())).collect();
    q.set_context("ctx".into(), "spotify:playlist:p".into(), tracks, 0);
    assert_eq!(q.next_track(true).unwrap().uri, "spotify:track:1");
    assert_eq!(q.next_track(true).unwrap().uri, "spotify:track:2");
    assert!(q.next_track(true).is_none());
    q.repeat = RepeatMode::Context;
    assert_eq!(q.next_track(true).unwrap().uri, "spotify:track:0");
    assert_eq!(q.previous_track().unwrap().uri, "spotify:track:2");
    assert_eq!(q.previous_track().unwrap().uri, "spotify:track:1");
    let up = q.upcoming(10);
    assert_eq!(up.len(), 3);
    assert_eq!(up[0].track.uri, "spotify:track:2");
    assert_eq!(up[1].track.uri, "spotify:track:0");
    assert_eq!(up[2].track.uri, "spotify:track:1");
}

#[test]
fn user_queue_wins_over_context() {
    let mut q = QueueModel::new();
    q.set_context("ctx".into(), "c".into(), vec![track("a"), track("b")], 0);
    q.play_next(track("q1"));
    q.add_to_queue(track("q2"));
    let up = q.upcoming(10);
    assert_eq!(up[0].track.title, "q1");
    assert_eq!(up[1].track.title, "q2");
    assert_eq!(up[2].track.title, "b");
    assert_eq!(q.next_track(true).unwrap().title, "q1");
    assert_eq!(q.next_track(true).unwrap().title, "q2");
    assert_eq!(q.next_track(true).unwrap().title, "b");
    assert_eq!(q.context_index, 1);
}

#[test]
fn shuffle_visits_every_track_once() {
    let mut q = QueueModel::new();
    q.set_shuffle(true);
    let tracks: Vec<Track> = (0..8).map(|i| track(&i.to_string())).collect();
    q.set_context("ctx".into(), "c".into(), tracks, 3);
    let mut seen = vec![3usize];
    for _ in 0..7 {
        let t = q.next_track(true).unwrap();
        let idx: usize = t.title.parse().unwrap();
        assert!(!seen.contains(&idx), "duplicate {idx}");
        seen.push(idx);
    }
    assert!(q.next_track(true).is_none());
    seen.sort();
    assert_eq!(seen, (0..8).collect::<Vec<_>>());
}

#[test]
fn select_upcoming_user_and_context() {
    let mut q = QueueModel::new();
    q.set_context("ctx".into(), "c".into(), vec![track("a"), track("b"), track("c")], 0);
    q.add_to_queue(track("u"));
    let up = q.upcoming(10);
    assert_eq!(up.len(), 3); // u, b, c (context index 0 => next b)
    let picked = q.select_upcoming(0).unwrap();
    assert_eq!(picked.title, "u");
    assert!(q.up_next.is_empty());
    let picked = q.select_upcoming(1).unwrap(); // after removal upcoming = b, c
    assert_eq!(picked.title, "c");
    assert_eq!(q.context_index, 2);
}

#[test]
fn autoplay_continues_after_context_end() {
    let mut q = QueueModel::new();
    q.set_context("ctx".into(), "spotify:playlist:p".into(), vec![track("a"), track("b")], 0);
    assert_eq!(q.next_track(true).unwrap().title, "b");
    assert!(q.next_track(true).is_none());
    assert_eq!(q.append_autoplay(vec![track("x"), track("y")]), 2);
    assert_eq!(q.append_autoplay(vec![track("x"), track("z")]), 1);
    let up = q.upcoming(10);
    assert_eq!(up.len(), 3);
    assert_eq!(up[0].track.title, "x");
    assert!(matches!(up[0].source, UpcomingSource::Autoplay(0)));
    assert_eq!(q.next_track(true).unwrap().title, "x");
    assert_eq!(q.current_track().unwrap().title, "x");
    assert_eq!(q.next_track(true).unwrap().title, "y");
    assert_eq!(q.previous_track().unwrap().title, "x");
    assert_eq!(q.previous_track().unwrap().title, "b");
    assert_eq!(q.current_track().unwrap().title, "b");
    assert_eq!(q.next_track(true).unwrap().title, "x");
    assert_eq!(q.next_track(true).unwrap().title, "y");
    assert_eq!(q.next_track(true).unwrap().title, "z");
    assert!(q.next_track(true).is_none());
}

#[test]
fn shuffle_then_autoplay_keeps_context_order_intact() {
    let mut q = QueueModel::new();
    q.set_shuffle(true);
    let tracks: Vec<Track> = (0..4).map(|i| track(&i.to_string())).collect();
    q.set_context("ctx".into(), "spotify:playlist:p".into(), tracks, 0);
    for _ in 0..3 {
        assert!(q.next_track(true).is_some());
    }
    assert!(q.next_track(true).is_none());
    assert_eq!(q.append_autoplay(vec![track("x"), track("y")]), 2);
    let up = q.upcoming(10);
    assert_eq!(up.len(), 2);
    assert_eq!(up[0].track.title, "x");
    assert!(matches!(up[0].source, UpcomingSource::Autoplay(0)));
    assert_eq!(q.next_track(true).unwrap().title, "x");
    assert_eq!(q.next_track(true).unwrap().title, "y");
    assert!(q.next_track(true).is_none());
}

#[test]
fn select_upcoming_autoplay_track() {
    let mut q = QueueModel::new();
    q.set_context("ctx".into(), "spotify:playlist:p".into(), vec![track("a")], 0);
    q.append_autoplay(vec![track("x"), track("y"), track("z")]);
    let up = q.upcoming(10);
    assert_eq!(up[0].track.title, "x");
    assert_eq!(up[1].track.title, "y");
    let picked = q.select_upcoming(1).unwrap();
    assert_eq!(picked.title, "y");
    assert_eq!(q.current_track().unwrap().title, "y");
    assert_eq!(q.next_track(true).unwrap().title, "z");
    assert_eq!(q.previous_track().unwrap().title, "y");
}
