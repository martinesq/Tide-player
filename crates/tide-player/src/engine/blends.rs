use super::*;

const CONTEXT: &str = "spotify:playlist:p";

fn blend(leave_ms: u64) -> Blend {
    Blend {
        leave_ms, enter_ms: 500, length_ms: 800, speed: 1.,
        volume: VolumeBlend::Smooth, eq: EqBlend::None, filter: FilterBlend::None,
        ..Default::default()
    }
}
fn pairs(tracks: &[Track]) -> HashMap<(String, String), Blend> {
    tracks.windows(2).map(|t| ((t[0].uri.clone(), t[1].uri.clone()), blend(1500))).collect()
}
fn mix(tracks: &[Track]) -> PlayerCommand {
    PlayerCommand::SetMix { context_uri: CONTEXT.into(), blends: pairs(tracks) }
}
fn track(id: &str) -> Track {
    Track { uri: format!("spotify:track:{id}"), title: id.into(), playable: true, ..Default::default() }
}

#[test]
fn a_blend_needs_auto_advance_its_context_and_a_known_pair() {
    let tracks: Vec<Track> = ["a", "b", "c", "d"].map(track).into();
    let a = tracks[0].clone();
    let queue = || {
        let mut q = QueueModel::new();
        q.set_context("Mix".into(), CONTEXT.into(), tracks.clone(), 0);
        q.mix_context = CONTEXT.into();
        q.blends = pairs(&tracks);
        q
    };
    let next = |q: &QueueModel, current: &Track| q.next_blend(current).map(|(t, _)| t.title.clone());
    let mut q = queue();
    assert_eq!(next(&q, &a).as_deref(), Some("b"));
    assert_eq!(next(&q, &tracks[1]), None, "not the current song");
    q.auto_advance = false;
    assert_eq!(next(&q, &a), None);
    q.auto_advance = true;
    q.repeat = RepeatMode::Track;
    assert_eq!(next(&q, &a), None);
    q.repeat = RepeatMode::Context;
    assert_eq!(next(&q, &a).as_deref(), Some("b"));
    q.mix_context = "spotify:playlist:other".into();
    assert_eq!(next(&q, &a), None);
    let mut q = queue();
    q.blends.clear();
    assert_eq!(next(&q, &a), None);
    let mut q = queue();
    q.play_next(track("x"));
    assert_eq!(next(&q, &a), None, "the user queue comes first");
    q.blends.insert((a.uri.clone(), "spotify:track:x".into()), blend(1500));
    assert_eq!(next(&q, &a).as_deref(), Some("x"));
    let mut q = queue();
    q.context_tracks[1].playable = false;
    assert_eq!(next(&q, &a), None, "c comes next, and nothing is known about that");
    q.blends.insert((a.uri.clone(), tracks[2].uri.clone()), blend(1500));
    assert_eq!(next(&q, &a).as_deref(), Some("c"));
}

#[test]
fn the_queue_knows_what_comes_next() {
    for shuffle in [false, true] {
        for repeat in [RepeatMode::Off, RepeatMode::Context] {
            let mut q = QueueModel::new();
            q.repeat = repeat;
            q.set_shuffle(shuffle);
            let mut tracks: Vec<Track> = ["a", "b", "c", "d", "e", "f"].map(track).into();
            tracks[2].playable = false;
            tracks[4].artists = vec![catalog::ArtistRef { uri: "spotify:artist:x".into(), name: "X".into() }];
            q.set_blocked_artists(vec!["spotify:artist:x".into()]);
            q.set_context("Mix".into(), CONTEXT.into(), tracks.clone(), 1);
            q.add_to_queue(tracks[2].clone());
            q.add_to_queue(track("queued"));
            q.append_autoplay(vec![track("more"), tracks[4].clone(), track("and more")]);
            for _ in 0..12 {
                let expected = q.peek_next().map(|t| t.title.clone());
                let wraps = shuffle && repeat == RepeatMode::Context && expected.is_none();
                let next = q.next_track(true).map(|t| t.title);
                assert!(wraps || next == expected, "{next:?} instead of {expected:?}");
            }
        }
    }
}

#[test]
fn the_queue_follows_a_song_that_already_plays() {
    let mut q = QueueModel::new();
    let tracks: Vec<Track> = ["a", "b", "c"].map(track).into();
    q.set_context("Mix".into(), CONTEXT.into(), tracks.clone(), 0);
    q.advance_to(&tracks[1].uri);
    assert_eq!(q.context_index, 1);
    // Queued while c was already mixed in.
    q.play_next(track("x"));
    q.advance_to(&tracks[2].uri);
    assert_eq!((q.context_index, q.peek_next().unwrap().title.as_str()), (2, "x"));
}

/// Four local songs of three seconds, and a player that is neither heard nor signed in.
fn play(start: usize) -> (Player, Vec<Track>) {
    static SONGS: std::sync::LazyLock<Vec<Track>> = std::sync::LazyLock::new(|| {
        let dir = std::env::current_exe().unwrap().with_extension("songs");
        for name in ["HOME", "XDG_DATA_HOME", "LOCALAPPDATA", "SPOTIFY_DBRTS"] {
            std::env::set_var(name, &dir);
        }
        std::env::set_var("SPOTIFY_ACCESS_TOKEN", "none");
        std::env::set_var("TIDE_FIXTURE", &dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files: Vec<_> = ["a", "b", "c", "d"].map(|title| {
            let path = dir.join(format!("{title}.wav"));
            let mut wav = b"RIFF\xa4\xbb\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
            wav.extend([8000u32, 16_000].map(u32::to_le_bytes).concat());
            wav.extend(b"\x02\0\x10\0data\x80\xbb\0\0");
            wav.extend((0..24_000).flat_map(|n| ((n % 80 - 40) as i16 * 200).to_le_bytes()));
            std::fs::write(&path, wav).unwrap();
            tide_core::local_files::LocalFile {
                uri: format!("spotify:local:x:x:{title}:3"), path, title: title.into(),
                artist: String::new(), album: String::new(), duration_ms: 3000,
            }
        }).into();
        tide_core::local_files::save_registry(&files).unwrap();
        files.iter().map(|f| f.as_track()).collect()
    });
    let tracks = SONGS.clone();
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let session = rt.block_on(AuthSession::from_default()).unwrap();
    let player = Player::spawn_with(session, AudioCache::new(std::env::current_exe().unwrap().with_extension("no-cache"), 0));
    player.play_context("Mix".into(), CONTEXT.into(), tracks.clone(), start);
    until(&player, "the start", |s| s.playing);
    assert_eq!(player.snapshot().audio_backend, "silent lab output");
    (player, tracks)
}
fn until(player: &Player, what: &str, done: impl Fn(&PlayerState) -> bool) -> Arc<PlayerState> {
    let start = Instant::now();
    loop {
        let state = player.snapshot();
        if done(&state) {
            return state;
        }
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(start.elapsed() < Duration::from_secs(10), "waited in vain: {what}, {} at {} of {}, playing {}, loading {}, mixing {}", title(&state), state.position_ms, state.duration_ms, state.playing, state.audio_loading, state.mixing);
        std::thread::sleep(Duration::from_millis(1));
    }
}
fn title(state: &PlayerState) -> &str {
    &state.now_playing.as_ref().unwrap().title
}

#[test]
fn changing_shuffle_style_updates_the_audible_queue_without_restarting() {
    let (player, tracks) = play(0);
    player.set_shuffle(true);
    let before = until(&player, "shuffle", |s| s.shuffle && s.playing);
    // Fresh must move the currently next song to the end and show the
    // new order before the user presses Next, with no change to playback.
    let recent = before.upcoming[0].track.uri.clone();
    player.send(PlayerCommand::SetRecentTracks(vec![recent.clone()]));
    player.send(PlayerCommand::SetShuffleMode(ShuffleMode::Fresh));
    let changed = until(&player, "fresh order", |s| {
        assert!(s.playing && !s.audio_loading);
        assert_eq!(s.playback_generation, before.playback_generation);
        s.upcoming.last().is_some_and(|i| i.track.uri == recent)
    });
    assert_eq!(title(&changed), tracks[0].title);
    assert!(changed.position_ms >= before.position_ms);
    let expected = &changed.upcoming[0].track.uri;
    player.next();
    let next = until(&player, "new next song", |s| s.playing && s.playback_generation != before.playback_generation);
    assert_eq!(&next.now_playing.as_ref().unwrap().uri, expected);
    assert_eq!(next.playback_generation, before.playback_generation + 1);
}

#[test]
fn sleep_at_end_prevents_handover_and_repeat_without_a_ui_tick() {
    let (player, tracks) = play(0);
    player.send(mix(&tracks[..2]));
    let before = until(&player, "shortened song", |s| s.duration_ms == 1500);
    player.send(PlayerCommand::SleepAtEnd(true));
    until(&player, "restored full length", |s| s.duration_ms == 3000);
    player.send(PlayerCommand::SleepAtEnd(false));
    until(&player, "re-enabled mix", |s| s.duration_ms == 1500);
    player.send(PlayerCommand::SleepAtEnd(true));
    player.send(PlayerCommand::SetTransitions { gapless: true, crossfade_ms: 1000 });
    player.set_repeat(RepeatMode::Track);
    player.seek_ms(2850);
    let after = until(&player, "sleep at EOF", |s| s.paused && !s.playing);
    assert_eq!(after.finished_serial, before.finished_serial + 1);
    assert_eq!(title(&after), "a");
    assert_eq!(after.position_ms, 3000);
    assert_eq!(after.upcoming[0].track.title, "b");
    assert_eq!(after.repeat, RepeatMode::Track);
}

#[test]
fn routing_a_paused_player_does_not_resume_or_count_another_play() {
    let (player, _) = play(0);
    player.seek_ms(700);
    player.send(PlayerCommand::SetPaused(true));
    let paused = until(&player, "paused", |s| s.paused && s.position_ms >= 700);
    player.send(PlayerCommand::SetOutput(Some("headphones".into())));
    player.send(PlayerCommand::SetVolume(0.33));
    let rerouted = until(&player, "processed output change", |s| s.volume == 0.33);
    assert!(rerouted.paused && !rerouted.playing);
    player.send(PlayerCommand::SetPaused(false));
    let resumed = until(&player, "resumed after reroute", |s| s.playing);
    assert_eq!(resumed.playback_generation, paused.playback_generation);
    assert!(resumed.position_ms >= 700);
}

#[test]
fn play_once_returns_to_the_interrupted_song_and_preserves_the_queue() {
    let (player, tracks) = play(0);
    player.play_next(tracks[3].clone());
    player.set_repeat(RepeatMode::Track);
    player.seek_ms(900);
    until(&player, "the original position", |s| s.position_ms >= 900);
    player.send(PlayerCommand::PlayOnce(tracks[2].clone()));
    let once = until(&player, "the one-off track", |s| title(s) == "c" && s.playing);
    assert!(!once.from_context);
    player.seek_ms(2900);
    let back = until(&player, "the original song", |s| title(s) == "a" && s.playing);
    assert!(back.position_ms >= 900 && back.from_context);
    assert_eq!(back.upcoming[0].track.title, "d");
    assert_eq!(back.repeat, RepeatMode::Track);
    player.next();
    let manual = until(&player, "the manually queued track", |s| title(s) == "d" && s.playing);
    assert_eq!(manual.skipped_generation, back.playback_generation);
    assert_eq!(manual.skip_serial, 1);
    assert!(!manual.from_context);
    player.previous();
    let previous = until(&player, "actual previous", |s| title(s) == "a" && s.playing);
    assert_eq!(previous.upcoming[0].track.title, "d");
}

#[test]
fn preview_does_not_replace_the_queue_or_resume_a_paused_song() {
    let (player, tracks) = play(0);
    player.set_repeat(RepeatMode::Track);
    player.set_shuffle(true);
    player.send(PlayerCommand::SetPaused(true));
    let before = until(&player, "paused", |s| s.paused && s.shuffle && s.repeat == RepeatMode::Track);
    let preview = || PlayerCommand::PreviewMix {
        songs: [1, 2].map(|i| (tracks[i].uri.clone(), tracks[i].duration_ms)),
        blend: blend(100),
    };
    player.send(preview());
    let during = until(&player, "overlap", |s| s.mix_preview.is_some_and(|p| p > 0.1));
    assert_eq!(title(&during), "a");
    assert_eq!(during.playback_generation, before.playback_generation);
    assert_eq!(during.finished_serial, before.finished_serial);
    assert!(during.paused && during.shuffle && during.repeat == RepeatMode::Track);
    player.send(PlayerCommand::StopMixPreview);
    let after = until(&player, "stop preview", |s| s.mix_preview.is_none());
    assert!(after.paused && !after.playing);
    assert_eq!(after.context_revision, before.context_revision);
    assert_eq!(after.upcoming.iter().map(|u| &u.track.uri).collect::<Vec<_>>(),
        before.upcoming.iter().map(|u| &u.track.uri).collect::<Vec<_>>());
    player.send(PlayerCommand::SetPaused(false));
    until(&player, "playing", |s| s.is_playing());
    player.send(preview());
    let overlap = until(&player, "another preview", |s| s.mix_preview.is_some_and(|p| p > 0.1));
    let done = until(&player, "automatic stop", |s| s.mix_preview.is_none() && s.position_ms > overlap.position_ms);
    assert_eq!(title(&done), "a");
    assert_eq!(done.playback_generation, before.playback_generation);
}

#[test]
fn live_drafts_follow_the_audible_pair_after_the_bar_changes_song() {
    let (player, tracks) = play(0);
    player.send(mix(&tracks[..2]));
    let before = until(&player, "overlap", |s| s.mixing && s.position_ms >= 600);
    let edit = |blend, audition| PlayerCommand::EditMix {
        context_uri: CONTEXT.into(), songs: [0, 1].map(|i| (tracks[i].uri.clone(), tracks[i].duration_ms)),
        blend, audition,
    };
    // The UI can already have scheduled B -> C. A -> B is still editable.
    player.send(mix(&tracks[1..]));
    let changed = Blend { enter_ms: 900, loop_ms: 100, filter: FilterBlend::HighPass, ..blend(1500) };
    player.send(edit(Some(changed), true));
    let after = until(&player, "live timing", |s| {
        assert!(s.mix_preview.is_none());
        s.mixing_from.as_ref().is_some_and(|(a, b)| a == &tracks[0].uri && *b == changed) && s.position_ms >= 1000
    });
    assert_eq!(title(&after), "b");
    assert_eq!(before.playback_generation, after.playback_generation);
    assert_eq!(before.finished_serial, after.finished_serial);
    assert_eq!(after.duration_ms, 1500);
    player.send(edit(Some(blend(1500)), false));
    until(&player, "discard", |s| s.mixing_from.as_ref().is_some_and(|(_, b)| *b == blend(1500)));
    player.send(edit(None, true));
    let dry = until(&player, "no transition", |s| !s.mixing);
    assert!(dry.mixing_from.is_none() && dry.mix_preview.is_none() && dry.is_playing());
    assert_eq!(dry.playback_generation, before.playback_generation);
    player.send(edit(Some(blend(1500)), false));
    let restored = until(&player, "discard no transition", |s| s.mixing && s.position_ms > dry.position_ms);
    assert!(restored.mix_preview.is_none() && restored.is_playing());
    assert_eq!(restored.playback_generation, before.playback_generation);
}

#[test]
fn editing_an_audition_keeps_its_clock_and_main_transport() {
    let (player, tracks) = play(0);
    let edit = |b| PlayerCommand::EditMix {
        context_uri: CONTEXT.into(), songs: [1, 2].map(|i| (tracks[i].uri.clone(), tracks[i].duration_ms)),
        blend: Some(b), audition: true,
    };
    let b = Blend { length_ms: 2000, ..blend(500) };
    player.send(edit(b));
    let started = until(&player, "audition", |s| s.mix_preview.is_some_and(|p| p > 0.15));
    let before = started.mix_preview.unwrap();
    for i in 1..=12 {
        player.send(edit(Blend { enter_ms: b.enter_ms + i * 10, loop_ms: 100, ..b }));
    }
    until(&player, "continued audition", |s| {
        assert!(s.mix_preview.is_some_and(|p| p + 0.001 >= before), "restarted: {:?}", s.mix_preview);
        assert_eq!(s.position_ms, started.position_ms);
        s.mix_preview.unwrap() > before + 0.1
    });
    player.send(PlayerCommand::StopMixPreview);
    let resumed = until(&player, "resume", |s| s.mix_preview.is_none() && s.position_ms > started.position_ms);
    assert!(resumed.is_playing());
    assert_eq!(resumed.playback_generation, started.playback_generation);
}

#[test]
fn seeking_to_the_end_of_the_mix_scale_cues_the_next_song() {
    let (player, tracks) = play(0);
    player.send(mix(&tracks));
    let shortened = until(&player, "the shortened scale", |s| s.duration_ms == 1500);
    player.seek_ms(shortened.duration_ms);
    let next = until(&player, "the incoming song", |s| title(s) == "b" && s.playing && !s.audio_loading);
    assert_eq!(next.playback_generation, shortened.playback_generation + 1);
    assert!((500..800).contains(&next.position_ms), "{}", next.position_ms);
}

#[test]
fn songs_without_a_mix_crossfade_or_follow_without_a_pause() {
    let (player, _) = play(0);
    player.send(PlayerCommand::SetTransitions { gapless: true, crossfade_ms: 800 });
    let after = until(&player, "the crossfade", |s| {
        assert!(!s.audio_loading && s.duration_ms == 3000, "the seek bar keeps the length of the song");
        title(s) == "b"
    });
    assert!(after.mixing && after.mixing_from.is_none() && after.position_ms < 700, "{}", after.position_ms);
    player.send(PlayerCommand::SetTransitions { gapless: true, crossfade_ms: 0 });
    let next = until(&player, "the next song", |s| {
        assert!(!s.audio_loading);
        title(s) == "c"
    });
    assert!(!next.mixing && next.position_ms < 300, "{}", next.position_ms);
    assert_eq!(next.playback_generation, after.playback_generation + 1);
}

#[test]
fn transitions_leave_out_speech_repeat_one_and_mixed_pairs() {
    let song = |uri: &str, duration_ms| Track { uri: uri.into(), title: uri.into(), playable: true, duration_ms, ..Default::default() };
    let (a, b, talk) = (song("spotify:track:a", 180_000), song("spotify:track:b", 9_000), song("spotify:episode:e", 180_000));
    let mut q = QueueModel::new();
    q.set_context(String::new(), CONTEXT.into(), vec![a.clone(), b.clone(), talk], 0);
    assert!(q.next_transition(&a).is_none(), "both are off");
    (q.gapless, q.crossfade_ms) = (true, 5_000);
    let (next, blend) = q.next_transition(&a).unwrap();
    assert_eq!((next.title.as_str(), blend.leave_ms, blend.length_ms), ("spotify:track:b", 177_000, 3_000));
    q.next_track(true);
    assert!(q.next_transition(&b).unwrap().1.is_gapless(), "a podcast comes next");
    q.repeat = RepeatMode::Track;
    assert!(q.next_transition(&b).is_none());
    q.repeat = RepeatMode::Off;
    q.set_context(String::new(), CONTEXT.into(), vec![a.clone(), b.clone()], 0);
    q.mix_context = CONTEXT.into();
    q.blends.insert((a.uri.clone(), b.uri.clone()), blend_of_a_mix());
    assert_eq!(q.next_transition(&a).unwrap().1, blend_of_a_mix());
}
fn blend_of_a_mix() -> Blend {
    blend(1500)
}

#[test]
fn a_blend_cuts_the_outgoing_scale_and_hands_over_at_its_start() {
    let (player, tracks) = play(0);
    player.send(mix(&tracks[..2]));
    let before = until(&player, "the shortened first song", |s| {
        assert!(!s.audio_loading && title(s) == "a");
        s.duration_ms == 1500
    });
    assert!(before.position_ms < 1500, "{}", before.position_ms);
    let after = until(&player, "the blend", |s| {
        assert!(!s.audio_loading && s.playing);
        if title(s) != "b" {
            return false;
        }
        assert!(s.mixing, "handed over without a blend");
        true
    });
    assert!((500..1500).contains(&after.position_ms), "{}", after.position_ms);
    assert_eq!(after.playback_generation, before.playback_generation + 1);
    assert_eq!(after.finished_serial, before.finished_serial + 1);
    assert_eq!((after.context_index, after.upcoming.len(), after.duration_ms), (1, 2, 3000));
    assert_eq!(after.format_label, "Local file · 8.0 kHz");
    assert!(after.ab_repeat_available);
    until(&player, "the end of the blend", |s| {
        assert!(!s.audio_loading && title(s) == "b");
        !s.mixing
    });
    // Nothing is known about b and c.
    let end = until(&player, "the next song", |s| {
        assert!(!s.mixing);
        title(s) == "c" && s.playing
    });
    assert_eq!(end.playback_generation, after.playback_generation + 1);
    assert_eq!(end.finished_serial, after.finished_serial + 1);
}

#[test]
fn a_seek_another_output_or_next_leaves_a_blend_cleanly() {
    let (player, tracks) = play(0);
    player.send(mix(&tracks));
    until(&player, "the blend", |s| s.mixing);
    player.seek_ms(200);
    let state = until(&player, "the seek", |s| !s.mixing);
    assert!(title(&state) == "b" && state.position_ms < 1500, "{} at {}", title(&state), state.position_ms);
    until(&player, "the blend again", |s| s.mixing);
    until(&player, "the handover", |s| title(s) == "c" && s.mixing);
    player.send(PlayerCommand::SetOutput(Some("Speakers".into())));
    let state = until(&player, "the other output", |s| !s.mixing && s.playing && !s.audio_loading);
    assert!(title(&state) == "c" && state.position_ms >= 500 && state.position_ms < 2500, "{} at {}", title(&state), state.position_ms);
    player.next();
    let state = until(&player, "next", |s| title(s) == "d" && s.playing);
    assert!(!state.mixing && state.position_ms < 1500);
}

#[test]
fn a_blend_can_be_called_off_until_it_begins() {
    let (player, tracks) = play(0);
    // It is ready by then.
    let ready = |player: &Player| until(player, "a second", |s| s.position_ms > 1000);
    let no_blend = |player: &Player, next: &str| {
        let state = until(player, "the next song", |s| {
            assert!(!s.mixing);
            title(s) == next && s.playing
        });
        assert!(state.position_ms < 500, "from its start");
    };
    player.send(mix(&tracks));
    ready(&player);
    player.send(PlayerCommand::SetMix { context_uri: CONTEXT.into(), blends: HashMap::new() });
    no_blend(&player, "b");
    // A file that is not there.
    let mut gone = tracks[2].clone();
    gone.uri.push('x');
    player.play_next(gone.clone());
    player.send(mix(&[tracks[1].clone(), gone, tracks[3].clone()]));
    ready(&player);
    until(&player, "the end", |s| {
        assert!(!s.mixing);
        s.position_ms > 2500 && s.duration_ms == 3000
    });
    player.send(PlayerCommand::ClearQueue);
    no_blend(&player, "c");
    player.send(mix(&tracks));
    ready(&player);
    let generation = player.snapshot().playback_generation;
    player.send(PlayerCommand::SetAbRepeat { generation, action: AbRepeatAction::SetStart });
    no_blend(&player, "d");
}

pub(crate) fn engine() -> (Engine, Sender<PlayerCommand>) {
    let (tx, rx) = mpsc::channel();
    let dir = std::env::temp_dir().join(format!("tide-engine-{}", std::process::id()));
    let cache = AudioCache::new(dir, 1 << 20);
    let loader = Loader::new(ApiClient::new("test"), cache.clone()).unwrap();
    let engine = Engine::new(Default::default(), rx, loader, cache, Arc::new(EqShared::new()));
    (engine, tx)
}

/// A track that is loading and will never arrive.
fn loading() -> (Engine, Sender<PlayerCommand>, Arc<Load>) {
    let (mut engine, tx) = engine();
    let tracks = vec![track("a"), track("b")];
    engine.queue.set_context("list".into(), "spotify:album:x".into(), tracks, 0);
    engine.begin_track(track("a"));
    let load = engine.loader.stalled("spotify:track:a");
    engine.active = Some(load.clone());
    (engine, tx, load)
}

#[test]
fn commands_work_while_a_download_hangs() {
    let (mut engine, tx, load) = loading();
    tx.send(PlayerCommand::Next).unwrap();
    let start = Instant::now();
    assert!(engine.wait_for_load(&load).is_none());
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(engine.pending.as_ref().unwrap().title, "b");

    let (mut engine, tx, load) = loading();
    tx.send(PlayerCommand::Stop).unwrap();
    assert!(engine.wait_for_load(&load).is_none());
    assert!(engine.stop_requested && engine.pending.is_none());
    engine.release_load(None);
    assert!(load.is_done());
}

#[test]
fn a_snooze_only_advances_the_song_that_is_actually_loading() {
    let (mut engine, tx, load) = loading();
    tx.send(PlayerCommand::SetSnoozes([(track("a").uri, u64::MAX)].into())).unwrap();
    assert!(engine.wait_for_load(&load).is_none());
    assert_eq!(engine.pending.unwrap().title, "b");

    let (mut engine, tx, load) = loading();
    tx.send(PlayerCommand::Next).unwrap();
    tx.send(PlayerCommand::SetSnoozes([(track("a").uri, u64::MAX)].into())).unwrap();
    assert!(engine.wait_for_load(&load).is_none());
    assert_eq!(engine.pending.unwrap().title, "b");
    assert_eq!(engine.state.skip_serial, 1);
}

#[test]
fn explicit_pause_interrupts_both_song_and_autoplay_waits() {
    let (mut e, tx, load) = loading();
    tx.send(PlayerCommand::SetPaused(true)).unwrap();
    assert!(e.wait_for_load(&load).is_none());
    assert!(e.state.paused && !e.state.audio_loading && e.pending.is_none());

    let (mut e, tx) = engine();
    let (_keep, rx) = mpsc::channel();
    e.autoplay = Some(AutoplayJob { key: ("context".into(), "song".into()), rx });
    e.state.audio_loading = true;
    tx.send(PlayerCommand::SetPaused(true)).unwrap();
    assert!(e.wait_for_autoplay().is_none());
    assert!(e.state.paused && !e.state.audio_loading && e.pending.is_none());
    assert!(e.autoplay.is_none());
}

#[test]
fn pausing_a_loading_track_holds_it_and_pausing_again_continues() {
    let (mut engine, tx, load) = loading();
    engine.pending_seek = Some(5000);
    tx.send(PlayerCommand::TogglePause).unwrap();
    assert!(engine.wait_for_load(&load).is_none());
    assert!(engine.pending.is_none());
    assert!(engine.state.paused && !engine.state.audio_loading);
    assert_eq!(engine.state.position_ms, 5000);
    assert_eq!(engine.pending_seek, Some(5000));
    assert!(!load.is_done(), "the download goes on");

    // Next and pause in one go: the new track is the one that is held.
    let (mut engine, tx, load) = loading();
    tx.send(PlayerCommand::Next).unwrap();
    tx.send(PlayerCommand::TogglePause).unwrap();
    assert!(engine.wait_for_load(&load).is_none());
    assert!(engine.pending.is_none() && engine.state.paused);
    assert_eq!(engine.state.now_playing.as_ref().unwrap().title, "b");

    // Two quick presses cancel each other out.
    let (mut engine, tx, load) = loading();
    tx.send(PlayerCommand::TogglePause).unwrap();
    tx.send(PlayerCommand::TogglePause).unwrap();
    assert!(engine.wait_for_load(&load).is_none());
    assert_eq!(engine.pending.as_ref().unwrap().title, "a");
    assert!(!engine.state.paused);
}

#[test]
fn switching_tracks_drops_only_the_old_download() {
    let (mut engine, _tx, load) = loading();
    engine.release_load(Some("spotify:track:a"));
    assert!(!load.is_done() && engine.active.is_some());
    engine.release_load(Some("spotify:track:b"));
    assert!(load.is_done() && engine.active.is_none());
}

#[test]
fn a_broken_cache_entry_is_removed() {
    let (engine, _tx) = engine();
    engine.cache.put("spotify:track:broken", 2, &[9; 500]).unwrap();
    assert!(engine.open_cached("spotify:track:broken").is_none());
    assert!(engine.cache.open("spotify:track:broken").is_none());
    let _ = std::fs::remove_dir_all(engine.cache.dir());
}

#[test]
fn a_broken_stream_releases_its_download() {
    let (mut engine, _tx) = engine();
    engine.queue.set_context(
        "list".into(),
        "spotify:album:x".into(),
        vec![track("a")],
        0,
    );
    let audio = tide_audio::GrowingAudio::in_memory();
    audio
        .push(&vec![9; tide_audio::growing::START_BYTES as usize])
        .unwrap();
    let load = engine.loader.stalled("spotify:track:a");
    load.ready(2, audio);
    engine.active = Some(load);
    engine.start_pending(track("a"));
    assert!(engine.active.is_none());
    assert!(engine
        .state
        .error
        .as_deref()
        .is_some_and(|e| e.contains("unrecognized cached audio")));
}

#[test]
fn a_lost_output_resumes_at_the_same_place() {
    let (mut engine, _tx) = engine();
    engine.begin_track(track("a"));
    engine.state.playing = true;
    engine.reopen_output(42_000);
    assert_eq!(engine.pending.take().unwrap().title, "a");
    assert_eq!(engine.pending_seek, Some(42_000));
    for _ in 0..4 {
        engine.state.playing = true;
        engine.reopen_output(42_000);
    }
    assert!(engine.state.error.is_some() && !engine.state.playing);

    // A paused track stays paused.
    engine.device_losses.clear();
    engine.pending = None;
    engine.state.playing = false;
    engine.reopen_output(1_000);
    assert!(engine.pending.is_none());
}

#[test]
fn only_automatic_tracks_are_skipped_when_broken() {
    let (mut engine, _tx) = engine();
    engine.queue.auto_advance = true;
    let tracks = vec![track("a"), track("b")];
    engine.queue.set_context("list".into(), "spotify:album:x".into(), tracks, 0);
    assert!(engine.skip_broken(false).is_none());
    assert_eq!(engine.skip_broken(true).unwrap().title, "b");
}
