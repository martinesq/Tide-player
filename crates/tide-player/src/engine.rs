//! The thread that loads, decodes and plays, and carries out the commands.
use super::*;

#[cfg(test)]
pub(crate) mod blends;
#[cfg(test)]
mod tests;

pub(crate) struct AutoplayJob {
    pub(crate) key: (String, String),
    pub(crate) rx: Receiver<Result<Vec<Track>, String>>,
}

/// The song that is to be mixed into the end of the current one.
pub(crate) struct ComingSong {
    pub(crate) track: Track,
    pub(crate) blend: Blend,
    pub(crate) stage: ComingStage,
}

pub(crate) enum ComingStage {
    /// Waits for its time, or for the download.
    Fetching,
    Opening(Receiver<Result<(u32, StreamDecoder), String>>),
    /// The output has it. Holds the format label, format number and sample rate.
    Ready(String, u32, u32),
    /// The current song ends the normal way.
    Failed,
}

pub(crate) struct Engine {
    pub(crate) sessions: listening::Sessions,
    pub(crate) pause_on_disconnect: bool,
    pub(crate) reopening_output: bool,
    pub(crate) sleep_gain: f32,
    pub(crate) sleep_at_end: bool,
    pub(crate) output: Option<String>,
    pub(crate) shared: Arc<Mutex<Arc<PlayerState>>>,
    pub(crate) rx: Receiver<PlayerCommand>,
    pub(crate) loader: Loader,
    /// The download behind the current track, if it did not come from the cache.
    pub(crate) active: Option<Arc<Load>>,
    pub(crate) cache: AudioCache,
    pub(crate) queue: QueueModel,
    pub(crate) state: PlayerState,
    pub(crate) player: Option<AudioOutput>,
    pub(crate) pending: Option<Track>,
    pub(crate) pending_seek: Option<u64>,
    pub(crate) transfer_sync: Option<(Instant, u64, String)>,
    pub(crate) stop_requested: bool,
    pub(crate) autoplay: Option<AutoplayJob>,
    pub(crate) autoplay_suppress: Option<(String, String)>,
    pub(crate) eq: Arc<EqShared>,
    /// The pending track was chosen by playback finishing, not by a user action.
    pub(crate) pending_auto: bool,
    pub(crate) auto_skips: u8,
    pub(crate) dj_levels: Vec<f32>,
    pub(crate) device_losses: Vec<Instant>,
    pub(crate) coming: Option<ComingSong>,
    pub(crate) bypassed_from: Option<String>,
    pub(crate) preview: Option<preview::Preview>,
    /// The preview paused the main output and has not resumed it yet.
    pub(crate) preview_holds_main: bool,
}

impl Engine {
    pub(crate) fn new(
        shared: Arc<Mutex<Arc<PlayerState>>>,
        rx: Receiver<PlayerCommand>,
        loader: Loader,
        cache: AudioCache,
        eq: Arc<EqShared>,
    ) -> Self {
        let state = PlayerState {
            auto_advance: true,
            ..Default::default()
        };
        Self {
            output: None,
            sessions: Default::default(),
            pause_on_disconnect: false,
            reopening_output: false,
            sleep_gain: 1.,
            sleep_at_end: false,
            shared,
            rx,
            loader,
            active: None,
            cache,
            queue: QueueModel::new(),
            state,
            player: None,
            pending: None,
            pending_seek: None,
            transfer_sync: None,
            stop_requested: false,
            autoplay: None,
            autoplay_suppress: None,
            eq,
            pending_auto: false,
            auto_skips: 0,
            dj_levels: Vec::new(),
            device_losses: Vec::new(),
            coming: None,
            bypassed_from: None,
            preview: None,
            preview_holds_main: false,
        }
    }

    pub(crate) fn can_autoplay(&self) -> bool {
        !self.sleep_at_end && self.sessions.once.is_none() && self.queue.before_dj.is_none()
            && self.queue.auto_advance && self.queue.repeat == RepeatMode::Off
    }

    /// Playback context used for autoplay resolution: the real context URI,
    /// or the track itself for single-track playback.
    pub(crate) fn autoplay_seed(&self) -> Option<(String, String)> {
        let seed = self.state.now_playing.as_ref()?;
        if !seed.uri.starts_with("spotify:track:") {
            return None;
        }
        let context = if self.queue.context_uri.is_empty() {
            seed.uri.clone()
        } else {
            self.queue.context_uri.clone()
        };
        if !context.starts_with("spotify:") || tide_core::local_files::is_local_uri(&context) {
            return None;
        }
        let context = if context == catalog::COLLECTION_TRACKS_URI {
            catalog::LIKED_SONGS_URI.to_string()
        } else {
            context
        };
        Some((context, seed.uri.clone()))
    }

    /// Fetch the autoplay continuation in the background while the last
    /// context track is still playing, so the transition stays gapless.
    pub(crate) fn maybe_prefetch_autoplay(&mut self) {
        if !self.can_autoplay() || self.queue.upcoming_refs().next().is_some() {
            return;
        }
        let Some((context, recent)) = self.autoplay_seed() else {
            return;
        };
        let key = (context.clone(), recent.clone());
        if self.autoplay_suppress.as_ref() == Some(&key) {
            return;
        }
        if self.autoplay.as_ref().is_some_and(|j| j.key == key) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (sp, api) = (self.loader.sp.clone(), self.loader.api.clone());
        self.loader.spawn(async move {
            let res = catalog::load_autoplay(&sp, &api, &context, &recent)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
        self.autoplay = Some(AutoplayJob { key, rx });
    }

    /// Moves a finished autoplay prefetch into the queue while the last context
    /// track is still playing. This makes manual Next work at the end and lets
    /// `upcoming` show the continuation immediately.
    pub(crate) fn absorb_autoplay(&mut self) {
        let fetched = match self.autoplay.as_ref() {
            Some(job) => Some((job.key.clone(), job.rx.try_recv())),
            None => None,
        };
        let Some((key, res)) = fetched else {
            return;
        };
        match res {
            Ok(Ok(tracks)) => {
                self.autoplay = None;
                if self.queue.append_autoplay(tracks) > 0 {
                    self.sync_queue_state();
                    self.publish();
                    if self.state.playing && self.queue.auto_advance {
                        self.prefetch_next();
                    }
                }
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                self.autoplay = None;
                self.autoplay_suppress = Some(key);
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    pub(crate) fn empty_next(&mut self) {
        self.state.empty_next_serial = self.state.empty_next_serial.wrapping_add(1);
        self.publish();
    }

    /// Manual Next at the end of a context: fetch/attach autoplay and start it.
    pub(crate) fn next_from_autoplay(&mut self) -> bool {
        if !self.can_autoplay() || self.autoplay_seed().is_none() {
            self.empty_next();
            return false;
        }
        self.state.playing = false;
        self.state.paused = false;
        self.state.audio_loading = true;
        self.state.format_label = "Finding more music…".into();
        self.state.stream_format = None;
        self.state.sample_rate = 0;
        self.publish();
        self.fade_player();
        self.player = None;
        self.maybe_prefetch_autoplay();
        if let Some(tracks) = self.wait_for_autoplay() {
            if self.stop_requested || self.pending.is_some() {
                return true;
            }
            if self.queue.append_autoplay(tracks) > 0 {
                if let Some(t) = self.queue.next_track(true) {
                    self.sync_queue_state();
                    self.pending = Some(t);
                    self.pending_seek = None;
                    self.pending_auto = false;
                    self.auto_skips = 0;
                    return true;
                }
            }
        }
        if self.pending.is_some() || self.stop_requested || self.state.paused {
            return true;
        }
        self.state.audio_loading = false;
        self.state.format_label.clear();
        self.state.stream_format = None;
        self.state.sample_rate = 0;
        self.empty_next();
        true
    }

    /// Waits for the prefetched autoplay batch while keeping player commands
    /// responsive. Returns `None` on stop/context change/error.
    pub(crate) fn wait_for_autoplay(&mut self) -> Option<Vec<Track>> {
        let started = Instant::now();
        loop {
            while let Ok(cmd) = self.rx.try_recv() {
                match cmd {
                    PlayerCommand::SetPaused(true) | PlayerCommand::TogglePause => {
                        self.autoplay = None;
                        self.park_paused(self.state.position_ms);
                        return None;
                    }
                    PlayerCommand::Stop => {
                        self.pending = None;
                        self.pending_seek = None;
                        self.stop_requested = true;
                        self.state.playing = false;
                        self.state.paused = false;
                        self.state.audio_loading = false;
                        self.state.position_ms = 0;
                        self.state.format_label.clear();
                        self.state.stream_format = None;
                        self.state.sample_rate = 0;
                        self.autoplay = None;
                        self.publish();
                        return None;
                    }
                    other => {
                        let changes = self.apply_meta_command(other);
                        if changes {
                            self.autoplay = None;
                            self.state.audio_loading = false;
                            self.state.format_label.clear();
                            self.state.stream_format = None;
                            self.state.sample_rate = 0;
                            return None;
                        }
                    }
                }
            }
            let result = match self.autoplay.as_ref() {
                Some(job) => match job.rx.try_recv() {
                    Ok(res) => Some(res),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => {
                        Some(Err("autoplay worker stopped".to_string()))
                    }
                },
                None => return None,
            };
            if let Some(res) = result {
                self.autoplay = None;
                return match res {
                    Ok(tracks) if !tracks.is_empty() => Some(tracks),
                    _ => None,
                };
            }
            if started.elapsed() > Duration::from_secs(20) {
                self.autoplay = None;
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(crate) fn prefetch_uri(&mut self, uri: &str) {
        if uri.is_empty()
            || tide_core::local_files::is_local_uri(uri)
            || self.cache.open(uri).is_some()
        {
            return;
        }
        if self.state.is_playing()
            && self.state.now_playing.as_ref().is_some_and(|t| t.uri == uri)
        {
            return;
        }
        self.loader.open(uri, false);
    }

    /// Warm the shared in-memory/disk cache for the next queue item in the
    /// background so auto-advance can start without a network round trip.
    pub(crate) fn prefetch_next(&mut self) {
        if !crate::prefetch_on() || !self.queue.auto_advance || self.queue.repeat == RepeatMode::Track {
            return;
        }
        let Some(uri) = self
            .queue
            .upcoming_refs()
            .take(4)
            .find(|(_, t)| t.narration.is_none())
            .filter(|(_, t)| t.duration_ms <= 10 * 60 * 1000)
            .map(|(_, track)| track.uri.clone())
        else {
            return;
        };
        self.prefetch_uri(&uri);
    }

    pub(crate) fn publish(&self) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        *g = Arc::new(self.state.clone());
    }

    pub(crate) fn sync_queue_state(&mut self) {
        self.state.context_uri = self.queue.context_uri.clone();
        self.state.context_label = self.queue.context_label.clone();
        self.state.context_len = self.queue.context_tracks.len();
        self.state.context_revision = self.queue.revision;
        self.state.context_index = self.queue.context_index;
        self.state.shuffle = self.queue.shuffle;
        self.state.repeat = self.queue.repeat;
        self.state.auto_advance = self.queue.auto_advance;
        self.state.upcoming = Arc::new(self.queue.upcoming(64));
        self.state.queued_count = self.queue.up_next.len();
        self.state.queued_duration_ms = self.queue.up_next.iter().fold(0u64, |ms, track| ms.saturating_add(track.duration_ms));
        self.state.can_undo = self.sessions.can_undo();
        self.refresh_duration();
    }

    pub(crate) fn fade_player(&mut self) {
        // The next track can load while the old one fades out.
        let next = self.pending.as_ref().filter(|t| t.narration.is_none());
        if let Some(uri) = next.map(|t| t.uri.clone()) {
            self.start_load(&uri);
        }
        if self.state.ab_repeat_available || self.state.ab_repeat != AbRepeat::Off {
            self.state.ab_repeat_available = false;
            self.state.ab_repeat.clear();
            self.publish();
        }
        if let Some(player) = self.player.take() {
            player.fade_out(Duration::from_millis(190));
        }
        self.end_blend();
    }

    /// How long the player bar shows for a song: cut at the point where a mix takes over, so
    /// the outgoing song's scale ends when the incoming one starts, while its tail blends under.
    pub(crate) fn display_duration(&self, track: &Track, full: u64) -> u64 {
        if full == 0 || self.sleep_at_end || self.sessions.once.is_some() || self.state.ab_repeat != AbRepeat::Off
            || !self.queue.current_ref().is_some_and(|c| c.uri == track.uri) {
            return full;
        }
        self.queue.next_blend(track).map_or(full, |(_, blend)| blend.leave_ms.clamp(1, full))
    }

    /// The length the bar should show now, when it differs from the one it has.
    pub(crate) fn shown_duration(&self) -> Option<u64> {
        let track = self.state.now_playing.as_ref()?;
        let full = if track.duration_ms == 0 {
            self.player.as_ref().map_or(0, |p| p.total_ms())
        } else {
            track.duration_ms
        };
        let shown = self.display_duration(track, full);
        (shown > 0 && shown != self.state.duration_ms).then_some(shown)
    }

    /// Keeps the shown length equal to the transition the queue would take from here.
    pub(crate) fn refresh_duration(&mut self) -> bool {
        if let Some(shown) = self.shown_duration() {
            self.state.duration_ms = shown;
            return true;
        }
        false
    }

    /// Starts downloading a track that is neither local nor cached.
    pub(crate) fn start_load(&mut self, uri: &str) {
        self.release_load(Some(uri));
        if self.active.is_none()
            && uri.starts_with("spotify:")
            && !tide_core::local_files::is_local_uri(uri)
            && self.cache.open(uri).is_none()
        {
            self.active = Some(self.loader.open(uri, true));
        }
    }

    /// Stops the current track's download unless it is `keep`.
    pub(crate) fn release_load(&mut self, keep: Option<&str>) {
        if let Some(load) = self.active.take() {
            if keep == Some(load.uri.as_str()) && !load.is_done() {
                self.active = Some(load);
            } else {
                self.loader.cancel(&load);
            }
        }
    }

    /// Opens a finished download. A file that does not play is deleted, so the
    /// track is fetched again instead of failing every time.
    pub(crate) fn open_cached(&self, uri: &str) -> Option<(u32, StreamDecoder)> {
        let (format, file) = self.cache.open(uri)?;
        self.cache.touch(uri);
        match cached_decoder(uri, file) {
            Ok(decoder) => {
                Some((format, decoder))
            }
            Err(e) => {
                eprintln!("dropping broken cache entry {uri}: {e}");
                self.cache.remove(uri);
                self.cache.remove_pin(uri);
                None
            }
        }
    }

    /// Waits for a download to become playable while commands keep working.
    /// `None` means another command took over.
    pub(crate) fn wait_for_load(
        &mut self,
        load: &Load,
    ) -> Option<Result<Loaded, SpotifyError>> {
        loop {
            if self.drain_during_load() {
                return None;
            }
            if let Some(res) = load.wait(Duration::from_millis(15)) {
                return Some(res);
            }
        }
    }

    /// Picks the track after one that cannot be played. Only for tracks the
    /// player chose itself: a track the user picked should report its error.
    pub(crate) fn skip_broken(&mut self, auto: bool) -> Option<Track> {
        if !auto || !self.queue.auto_advance || self.auto_skips >= MAX_AUTO_SKIPS {
            return None;
        }
        let next = self.queue.next_track(true)?;
        self.auto_skips += 1;
        self.sync_queue_state();
        Some(next)
    }

    /// Forgets the coming song once the output that was to play it is gone.
    pub(crate) fn end_blend(&mut self) {
        self.coming = None;
        self.bypassed_from = None;
        self.state.mixing_from = None;
        if self.state.mixing {
            self.state.mixing = false;
            self.publish();
        }
    }

    /// Gets the next song ready for its blend, and takes it back when that is no longer wanted.
    pub(crate) fn prepare_blend(&mut self, pos: u64) {
        let Some(player) = &self.player else { return };
        if self.state.mixing || self.bypassed_from.is_some() {
            return;
        }
        let wanted = self.state.now_playing.as_ref()
            .filter(|_| !self.sleep_at_end && self.state.ab_repeat == AbRepeat::Off && self.sessions.once.is_none())
            .and_then(|current| self.queue.next_transition(current))
            // At `leave_ms` itself the output is just about to begin. A gapless song waits for the
            // last sample, which may come later than the catalog says.
            .filter(|(_, blend)| (pos <= blend.leave_ms || blend.is_gapless()) && blend.leave_ms.saturating_sub(pos) <= BLEND_FETCH_MS);
        let same = match (&mut self.coming, &wanted) {
            (Some(coming), Some((track, blend))) if coming.track.uri == track.uri => {
                if coming.blend == *blend {
                    true
                } else if matches!(coming.stage, ComingStage::Fetching | ComingStage::Opening(_))
                    || matches!(coming.stage, ComingStage::Ready(..)) && player.update_blend(*blend, false)
                {
                    coming.blend = *blend;
                    true
                } else {
                    false
                }
            }
            (None, None) => true,
            _ => false,
        };
        if !same {
            let wanted = wanted.map(|(track, blend)| (track.clone(), blend));
            if !player.drop_next() {
                // It began just now, and runs to its end.
                return;
            }
            self.coming = None;
            if let Some((track, blend)) = wanted {
                self.prefetch_uri(&track.uri);
                self.coming = Some(ComingSong { track, blend, stage: ComingStage::Fetching });
            }
        }
        let (Some(coming), Some(player)) = (&mut self.coming, &self.player) else { return };
        match &coming.stage {
            ComingStage::Fetching if coming.blend.leave_ms.saturating_sub(pos) <= BLEND_OPEN_MS => {
                let uri = coming.track.uri.clone();
                let cached = self.cache.open(&uri).or_else(|| self.cache.open(&known_relink(&uri)?));
                if cached.is_none() && !tide_core::local_files::is_local_uri(&uri) {
                    return;
                }
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let opened = match cached {
                        Some((format, file)) => cached_decoder(&uri, file).map(|audio| (format, audio)),
                        None => tide_core::local_files::path_for_uri(&uri)
                            .ok_or_else(|| "local file is not registered".to_string())
                            .and_then(|path| local_decoder(&uri, &path))
                            .map(|audio| (100, audio)),
                    };
                    let _ = tx.send(opened);
                });
                coming.stage = ComingStage::Opening(rx);
            }
            ComingStage::Opening(rx) => match rx.try_recv() {
                Ok(Ok((format, audio))) => {
                    let rate = audio.sample_rate();
                    let label = Self::audio_format_label(format, rate);
                    coming.stage = if player.blend_into(audio, coming.track.duration_ms, coming.blend) {
                        ComingStage::Ready(label, format, rate)
                    } else {
                        ComingStage::Failed
                    };
                }
                Err(TryRecvError::Empty) => {}
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => coming.stage = ComingStage::Failed,
            },
            _ => {}
        }
    }

    /// Keeps up with a blend in the output. `true` when the incoming song has become the current one.
    pub(crate) fn follow_blend(&mut self) -> bool {
        let Some(player) = &self.player else { return false };
        let coming = if player.take_handover() { self.coming.take() } else { None };
        let mixing = player.is_mixing();
        if self.bypassed_from.is_some() {
            if mixing {
                return false;
            }
            self.bypassed_from = None;
        }
        let mut changed = self.state.mixing != mixing;
        if !mixing && self.state.mixing {
            // A seek ended it, and the way there may lead to it once more.
            self.coming = None;
            self.state.mixing_from = None;
        }
        self.state.mixing = mixing;
        let handed_over = coming.is_some();
        if let Some(ComingSong { track, blend, stage: ComingStage::Ready(format_label, format, sample_rate) }) = coming {
            // A plain crossfade is no mix that could be edited.
            self.state.mixing_from = self.state.now_playing.as_ref()
                .filter(|a| mixing && self.queue.blends.contains_key(&(a.uri.clone(), track.uri.clone())))
                .map(|a| (a.uri.clone(), blend));
            self.queue.advance_to(&track.uri);
            self.state.from_context = self.queue.started(&track, false);
            self.auto_skips = 0;
            self.state.playback_generation = self.state.playback_generation.wrapping_add(1);
            self.state.finished_serial = self.state.finished_serial.wrapping_add(1);
            self.state.position_ms = player.position_ms();
            self.state.now_playing = Some(track.clone());
            let full = if track.duration_ms == 0 { player.total_ms() } else { track.duration_ms };
            self.state.duration_ms = self.display_duration(&track, full);
            self.state.ab_repeat.clear();
            self.state.ab_repeat_available = self.state.ab_output_available(self.state.duration_ms);
            self.state.format_label = format_label;
            self.state.stream_format = Some(format);
            self.state.sample_rate = sample_rate;
            self.state.error = None;
            self.sync_queue_state();
            changed = true;
        }
        if changed {
            self.publish();
        }
        handed_over
    }

    pub(crate) fn fail(&mut self, message: String) {
        self.state.ab_repeat_available = false;
        self.state.ab_repeat.clear();
        self.state.audio_loading = false;
        self.state.playing = false;
        self.state.paused = false;
        self.state.error = Some(message);
        self.state.error_serial = self.state.error_serial.wrapping_add(1);
        self.player = None;
        self.publish();
    }

    /// Takes a track queued by a command received while the previous load was
    /// in flight. Returns `false` when loading should stop.
    pub(crate) fn take_loaded_pending(&mut self, track: &mut Track, auto: &mut bool) -> bool {
        match self.pending.take() {
            Some(next) => {
                *auto = self.pending_auto;
                self.pending_auto = false;
                *track = next;
                true
            }
            None => false,
        }
    }

    pub(crate) fn start_pending(&mut self, mut track: Track) {
        // Load/decrypt/decode with command draining between blocking stages.
        let mut auto = self.pending_auto;
        self.pending_auto = false;
        'load: loop {
            if !track.is_playable() {
                if let Some(next) = self.skip_broken(auto) {
                    track = next;
                    continue 'load;
                }
                self.fail("This song is not available.".into());
                return;
            }
            track = self.begin_track(track);
            self.release_load(Some(&track.uri));
            if let Some(clip) = &track.narration {
                match clip.decode() {
                    Ok(audio) => {
                        let window = (audio.sample_rate as usize / 40 * audio.channels as usize).max(1);
                        self.dj_levels = audio.samples.chunks(window).map(|samples| {
                            let energy = samples.iter().map(|s| s*s).sum::<f32>() / samples.len() as f32;
                            (energy.sqrt() * 5.).min(1.)
                        }).collect();
                        self.play_audio(track, 101, audio)
                    }
                    Err(_) => {
                        if let Some(next) = self.queue.next_track(true) {
                            self.sync_queue_state();
                            track = next;
                            continue 'load;
                        }
                        self.fail("DJ voice unavailable".into());
                    }
                }
                return;
            }
            if tide_core::local_files::is_local_uri(&track.uri) {
                self.state.format_label = "Decoding local file…".into();
                self.state.stream_format = None;
                self.state.sample_rate = 0;
                self.publish();
                let decoded = match tide_core::local_files::path_for_uri(&track.uri) {
                    Some(path) => local_decoder(&track.uri, &path),
                    None => Err("local file is not registered (run local-scan)".into()),
                };
                if self.drain_during_load() {
                    if self.take_loaded_pending(&mut track, &mut auto) {
                        continue 'load;
                    }
                    return;
                }
                match decoded {
                    Ok(audio) => self.play_stream(track, 100, audio),
                    Err(e) => {
                        // A moved or deleted file must not stop the queue.
                        if let Some(next) = self.skip_broken(auto) {
                            track = next;
                            continue 'load;
                        }
                        self.fail(format!("Decode error: {e}"))
                    }
                }
                return;
            }
            let mut opened: Option<Result<(u32, StreamDecoder), SpotifyError>> =
                self.open_cached(&track.uri).map(Ok);
            if opened.is_none() {
                self.start_load(&track.uri);
                // Finished between the two checks above.
                opened = self.open_cached(&track.uri).map(Ok);
            }
            let load = self.active.clone();
            let interrupted = match (&opened, load) {
                (None, Some(load)) => match self.wait_for_load(&load) {
                    Some(res) => {
                        opened = Some(match res {
                            Ok(Loaded::Cached(uri)) => self.open_cached(&uri).map(Ok).unwrap_or_else(|| {
                                Err(SpotifyError::Io(std::io::Error::other(
                                    "cache entry is not playable",
                                )))
                            }),
                            Ok(Loaded::Stream(format, audio)) => match StreamDecoder::growing(audio) {
                                Ok(mut decoder) => {
                                    decoder.loudness = decoder.loudness.or_else(|| known_loudness(&track.uri));
                                    Ok((format, decoder))
                                }
                                Err(e) => {
                                    // The stream cannot be decoded; stop feeding it.
                                    self.release_load(None);
                                    self.cache.remove(&track.uri);
                                    self.cache.remove_pin(&track.uri);
                                    self.fail(format!("Decode error: {e}"));
                                    return;
                                }
                            },
                            Err(e) => Err(e),
                        });
                        false
                    }
                    None => true,
                },
                _ => self.drain_during_load(),
            };
            if interrupted {
                if self.take_loaded_pending(&mut track, &mut auto) {
                    continue 'load;
                }
                // A paused load goes on so that resuming is quick.
                if self.stop_requested {
                    self.release_load(None);
                }
                return;
            }
            match opened {
                Some(Ok((format, decoder))) => self.play_stream(track, format, decoder),
                Some(Err(e)) => {
                    // A license-restricted track must not halt auto-advance:
                    // skip it and try the following queue/autoplay entry.
                    if license_restricted(&e) {
                        if let Some(next) = self.skip_broken(auto) {
                            track = next;
                            continue 'load;
                        }
                    }
                    self.fail(format!("Playback error: {e}"));
                }
                None => {
                    if let Some(next) = self.skip_broken(auto) {
                        track = next;
                        continue 'load;
                    }
                    self.fail("Playback error: this track cannot be played".into());
                }
            }
            return;
        }
    }

    pub(crate) fn audio_format_label(format: u32, sample_rate: u32) -> String {
        let label = match format {
            0 => "Ogg Vorbis 96 kbps",
            1 => "Ogg Vorbis 160 kbps",
            2 => "Ogg Vorbis 320 kbps",
            16 => "FLAC 16-bit",
            22 => "FLAC 24-bit",
            100 => "Local file",
            101 => "Spotify DJ",
            _ => "Audio",
        };
        if sample_rate > 0 {
            format!("{} · {:.1} kHz", label, sample_rate as f32 / 1000.0)
        } else {
            label.to_string()
        }
    }

    pub(crate) fn play_stream(&mut self, track: Track, format: u32, audio: StreamDecoder) {
        let sample_rate = audio.sample_rate();
        let output = AudioOutput::play_decoder(
            audio, track.duration_ms, self.output.as_deref(), self.eq.clone(), self.state.volume * self.sleep_gain, &stream_title(&track),
        );
        self.start_output(output, track.duration_ms, format, sample_rate);
    }

    pub(crate) fn start_output(&mut self, output: Result<AudioOutput, String>, duration_ms: u64, format: u32, sample_rate: u32) {
        let player = match output {
            Ok(p) => p,
            Err(e) => {
                if self.pause_on_disconnect && e.contains("audio output device unavailable") {
                    self.park_output(self.pending_seek.unwrap_or(self.state.position_ms));
                    return;
                }
                self.fail(format!("Audio output error: {e}"));
                return;
            }
        };
        let duration_ms = if duration_ms == 0 { player.total_ms() } else { duration_ms };
        let shown_ms = self
            .state
            .now_playing
            .as_ref()
            .map(|track| self.display_duration(track, duration_ms))
            .filter(|ms| *ms > 0)
            .unwrap_or(duration_ms);
        self.auto_skips = 0;
        self.state.audio_loading = false;
        self.state.playing = true;
        self.state.paused = false;
        self.state.position_ms = 0;
        self.state.duration_ms = shown_ms;
        // Actual playable outputs share the existing seek API, regardless of source.
        // Spoken DJ transitions are not tracks, and unknown/short durations cannot form A/B.
        self.state.ab_repeat_available = self.state.ab_output_available(duration_ms);
        self.state.format_label = Self::audio_format_label(format, sample_rate);
        self.state.stream_format = Some(format);
        self.state.sample_rate = sample_rate;
        self.state.audio_backend = player.backend();
        self.state.error = None;
        if let Some((at, base, uri)) = self.transfer_sync.take() {
            if self.state.now_playing.as_ref().is_some_and(|t| t.uri == uri)
                && self.pending_seek.unwrap_or(0) == base
            {
                self.pending_seek = Some(
                    base.saturating_add(at.elapsed().as_millis() as u64)
                        .min(duration_ms),
                );
            }
        }
        if let Some(ms) = self.pending_seek.take() {
            let target = ms.min(duration_ms);
            let _ = player.seek_ms(target);
            self.state.position_ms = target;
        }
        if let Some(track) = &self.state.now_playing {
            self.state.from_context = self.queue.started(track, self.sessions.once.is_some());
        }
        self.publish();
        self.player = Some(player);
        self.run_active(duration_ms);
        self.end_blend();
    }

    pub(crate) fn begin_track(&mut self, track: Track) -> Track {
        let reopening = std::mem::take(&mut self.reopening_output)
            && self.state.now_playing.as_ref().is_some_and(|t| t.uri == track.uri);
        if !reopening {
            self.state.playback_generation = self.state.playback_generation.wrapping_add(1);
        }
        self.state.ab_repeat_available = false;
        self.state.ab_repeat.clear();
        self.dj_levels.clear();
        self.state.dj_level = 0.;
        self.state.now_playing = Some(track.clone());
        // Not before: until here the clip that ends can still be heard.
        self.state.clip = self.sessions.in_clip();
        self.state.from_context = self.sessions.once.is_none() && self.queue.from_context();
        self.state.audio_loading = true;
        self.state.playing = false;
        self.state.paused = false;
        self.state.position_ms = self.pending_seek.unwrap_or_default().min(track.duration_ms);
        self.state.duration_ms = self.display_duration(&track, track.duration_ms);
        self.state.error = None;
        self.state.format_label.clear();
        self.state.stream_format = None;
        self.state.sample_rate = 0;
        self.stop_requested = false;
        self.publish();
        track
    }

    /// Drains commands while a track is loading. Returns `true` if the current
    /// load was superseded by a new playback request or a stop.
    pub(crate) fn drain_during_load(&mut self) -> bool {
        let mut interrupted = false;
        // The track that was paused before it started.
        let mut held: Option<Track> = None;
        while let Ok(cmd) = self.rx.try_recv() {
            self.before_command(&cmd);
            match cmd {
                PlayerCommand::Next => {
                    if self.apply_meta_command(PlayerCommand::Next) {
                        held = None;
                        interrupted = true;
                    } else {
                        self.empty_next();
                    }
                }
                // Pausing a track that has not started yet keeps it from
                // starting; pressing again continues.
                PlayerCommand::TogglePause | PlayerCommand::SetPaused(false)
                    if held.is_some() =>
                {
                    self.pending = held.take();
                    self.pending_auto = false;
                    self.state.paused = false;
                    self.state.audio_loading = true;
                }
                PlayerCommand::TogglePause | PlayerCommand::SetPaused(true) => {
                    held = self.pending.take().or_else(|| self.state.now_playing.clone());
                    self.state.now_playing = held.clone();
                    self.state.duration_ms = held.as_ref().map_or(0, |t| t.duration_ms);
                    self.state.playing = false;
                    self.state.paused = true;
                    self.state.audio_loading = false;
                    self.state.position_ms = self.pending_seek.unwrap_or_default();
                    interrupted = true;
                }
                PlayerCommand::Stop => {
                    self.pending = None;
                    self.pending_seek = None;
                    self.autoplay = None;
                    self.state.audio_loading = false;
                    self.state.playing = false;
                    self.state.paused = false;
                    self.stop_requested = true;
                    self.publish();
                    interrupted = true;
                }
                PlayerCommand::SeekMs(ms) => {
                    self.pending_seek = Some(ms);
                }
                other => {
                    if self.apply_meta_command(other) {
                        held = None;
                        interrupted = true;
                    }
                }
            }
        }
        if interrupted {
            self.publish();
        }
        interrupted
    }

    /// Applies commands that don't need an active audio stream. Returns true if
    /// the command changed playback context / requested a new track.
    pub(crate) fn apply_meta_command(&mut self, cmd: PlayerCommand) -> bool {
        if matches!(&cmd, PlayerCommand::PlayContext { .. } | PlayerCommand::PlayTrack(_)
            | PlayerCommand::PlayOnce(_) | PlayerCommand::PlayClip { .. } | PlayerCommand::Transfer { .. } | PlayerCommand::Restore { .. }
            | PlayerCommand::Next | PlayerCommand::Previous | PlayerCommand::PlayUpcoming(_)
            | PlayerCommand::ResumeSession(_) | PlayerCommand::Stop) {
            self.reopening_output = false;
        }
        if !matches!(&cmd, PlayerCommand::Transfer { .. } | PlayerCommand::SetSleepGain(_)) {
            self.transfer_sync = None;
        }
        match cmd {
            PlayerCommand::PlayOnce(track) => {
                if !track.is_playable() {
                    self.fail("This song is not available.".into());
                    return false;
                }
                return self.play_once(track, None);
            }
            PlayerCommand::PlayClip { track, start_ms } => return self.play_once(track, Some(start_ms)),
            PlayerCommand::EndClips => return self.sessions.in_clip() && self.finish_once(),
            PlayerCommand::Undo => return self.undo(),
            PlayerCommand::ResumeSession(i) => return self.resume_session(i),
            PlayerCommand::SetSessionFile(path) => self.set_session_file(path),
            PlayerCommand::ClearSessions => self.clear_sessions(),
            PlayerCommand::SetRecentTracks(uris) => self.queue.listening.set_recent(uris),
            PlayerCommand::SetSnoozes(until) => return self.set_snoozes(until),
            PlayerCommand::SetSmartCrossfade(on) => self.queue.listening.smart_crossfade = on,
            PlayerCommand::SetPauseOnDisconnect(on) => {
                tide_audio::playback::protect_output(on);
                self.pause_on_disconnect = on;
            }
            PlayerCommand::SetSleepGain(gain) => {
                self.sleep_gain = gain.clamp(0., 1.);
                if let Some(player) = &self.player {
                    player.set_volume(self.state.volume * self.sleep_gain);
                }
            }
            PlayerCommand::SleepAtEnd(on) => {
                self.sleep_at_end = on;
                if self.refresh_duration() { self.publish(); }
            }
            PlayerCommand::SetShuffleMode(mode) => {
                if mode != self.queue.listening.mode {
                    self.queue.set_shuffle_mode(mode);
                    if self.queue.shuffle {
                        self.sync_queue_state();
                        self.publish();
                    }
                }
            }
            PlayerCommand::PreviewMix { songs, blend } => self.cue_preview(songs, blend, true),
            PlayerCommand::EditMix { context_uri, songs, blend, audition } => {
                self.edit_mix(context_uri, songs, blend, audition);
            }
            PlayerCommand::StopMixPreview => self.stop_preview(),
            PlayerCommand::HoldMixPreview => self.hold_preview(),
            PlayerCommand::Prefetch(uri) => self.prefetch_uri(&uri),
            PlayerCommand::SkipDjSpeech(skip) => {
                self.queue.skip_dj_speech = skip;
                self.sync_queue_state();
                self.publish();
            }
            PlayerCommand::AppendDj { revision, tracks } => {
                if self.queue.revision != revision || self.queue.before_dj.is_none() {
                    return false;
                }
                self.queue.append_dj(revision, tracks);
                self.sync_queue_state();
                self.publish();
                if self.player.is_none() && self.pending.is_none() && !self.state.paused
                    && !self.state.audio_loading && self.state.duration_ms > 0
                    && self.state.position_ms >= self.state.duration_ms {
                    return self.apply_meta_command(PlayerCommand::Next);
                }
            }
            PlayerCommand::ToggleShuffle | PlayerCommand::SetShuffle(_)
            | PlayerCommand::SetRepeat(_) | PlayerCommand::CycleRepeat | PlayerCommand::SetAutoAdvance(_)
                if self.queue.before_dj.is_some() => {}
            PlayerCommand::SetBlockedArtists(artists) => {
                self.queue.set_blocked_artists(artists);
                self.sync_queue_state();
                self.publish();
            }
            PlayerCommand::SetVolume(v) => {
                self.state.volume = v.clamp(0.0, 1.5);
                self.publish();
            }
            PlayerCommand::SetEqualizer { enabled, gains } => {
                self.eq.set(enabled, &gains);
            }
            PlayerCommand::ToggleShuffle => {
                self.queue.toggle_shuffle();
                self.sessions.save(&self.queue);
                self.sync_queue_state();
                self.publish();
            }
            PlayerCommand::SetShuffle(on) => {
                self.queue.set_shuffle(on);
                self.sessions.save(&self.queue);
                self.sync_queue_state();
                self.publish();
            }
            PlayerCommand::CycleRepeat => {
                self.queue.cycle_repeat();
                self.sync_queue_state();
                self.publish();
            }
            PlayerCommand::SetRepeat(mode) => {
                self.queue.repeat = mode;
                self.sync_queue_state();
                self.publish();
            }
            PlayerCommand::ClearQueue => self.remove_queued(None),
            PlayerCommand::ClearUpcoming => self.clear_upcoming(),
            PlayerCommand::ClearContextUpcoming => self.clear_context_upcoming(),
            PlayerCommand::ClearAutoplay => self.clear_autoplay(),
            PlayerCommand::RemoveQueued(i) => self.remove_queued(Some(i)),
            PlayerCommand::RemoveUpcoming(source) => self.remove_upcoming(source),
            PlayerCommand::SetOutput(id) => return self.change_output(id, false),
            PlayerCommand::DefaultOutputChanged(id) => return self.change_output(id, true),
            PlayerCommand::SetMix { context_uri, mut blends } => {
                // NaN equals nothing, so it would look like a change all the time.
                blends.values_mut().filter(|b| b.speed.is_nan()).for_each(|b| b.speed = 1.);
                self.queue.mix_context = context_uri;
                self.queue.blends = blends;
                if self.refresh_duration() {
                    self.publish();
                }
            }
            PlayerCommand::SetTransitions { gapless, crossfade_ms } => {
                self.queue.gapless = gapless;
                self.queue.crossfade_ms = crossfade_ms;
            }
            PlayerCommand::SetAutoAdvance(on) => {
                self.queue.auto_advance = on;
                self.state.auto_advance = on;
                self.refresh_duration();
                self.publish();
            }
            PlayerCommand::AddToQueue(t) => {
                if !t.is_playable() {
                    return false;
                }
                self.queue.add_to_queue(t);
                self.sync_queue_state();
                self.publish();
            }
            PlayerCommand::PlayNext(t) => {
                if !t.is_playable() {
                    return false;
                }
                self.queue.play_next(t);
                self.sync_queue_state();
                self.publish();
            }
            PlayerCommand::PlayContext {
                label,
                uri,
                tracks,
                start,
            } => {
                if tracks.is_empty() { return false; }
                let idx = start.min(tracks.len() - 1);
                if !tracks[idx].is_playable() {
                    self.fail("This song is not available.".into());
                    return false;
                }
                self.leave_context();
                self.queue.set_context(label, uri, tracks, start);
                self.autoplay = None;
                self.autoplay_suppress = None;
                self.auto_skips = 0;
                self.pending_auto = false;
                self.sync_queue_state();
                self.pending = self.queue.current_track();
                self.pending_seek = None;
                return true;
            }
            PlayerCommand::PlayTrack(t) => {
                if !t.is_playable() {
                    self.fail("This song is not available.".into());
                    return false;
                }
                self.leave_context();
                self.queue.set_single(t.clone());
                self.autoplay = None;
                self.autoplay_suppress = None;
                self.auto_skips = 0;
                self.pending_auto = false;
                self.sync_queue_state();
                self.pending = Some(t);
                self.pending_seek = None;
                return true;
            }
            PlayerCommand::Next => {
                self.state.skip_serial = self.state.skip_serial.wrapping_add(1);
                self.state.skipped_generation = self.state.playback_generation;
                if self.finish_once() { return true; }
                if let Some(t) = self.queue.next_track(false) {
                    self.sync_queue_state();
                    self.pending = Some(t);
                    self.pending_seek = None;
                    self.auto_skips = 0;
                    self.pending_auto = false;
                    return true;
                }
            }
            PlayerCommand::Previous => {
                if self.finish_once() { return true; }
                if let Some(t) = self.queue.previous_track() {
                    self.sync_queue_state();
                    self.pending = Some(t);
                    self.pending_seek = None;
                    self.auto_skips = 0;
                    self.pending_auto = false;
                    return true;
                }
            }
            PlayerCommand::PlayUpcoming(i) => {
                if let Some(t) = self.queue.select_upcoming(i) {
                    self.sessions.once = None;
                    self.sync_queue_state();
                    self.pending = Some(t);
                    self.pending_seek = None;
                    self.auto_skips = 0;
                    self.pending_auto = false;
                    return true;
                }
            }
            PlayerCommand::MoveUpcoming { from, to } => {
                if self.queue.move_upcoming(from, to) {
                    self.sync_queue_state();
                    self.publish();
                }
            }
            PlayerCommand::Stop => {
                self.pending = None;
                self.pending_seek = None;
                self.autoplay = None;
                self.stop_requested = true;
                self.state.ab_repeat_available = false;
                self.state.ab_repeat.clear();
                self.state.playing = false;
                self.state.paused = false;
                self.state.audio_loading = false;
                self.state.position_ms = 0;
                self.publish();
            }
            PlayerCommand::SetPaused(false) if !self.state.playing && !self.state.audio_loading => {
                self.pending = self.state.now_playing.clone();
                self.pending_auto = false;
                return self.pending.is_some();
            }
            PlayerCommand::TogglePause | PlayerCommand::SetPaused(_) => {
                // Handled by the active/idle loops.
            }
            PlayerCommand::SeekMs(_) | PlayerCommand::SetAbRepeat { .. } => {}
            PlayerCommand::Transfer { label, uri, tracks, index, position_ms, paused } => {
                if tracks.is_empty() {
                    return false;
                }
                self.state.playing = false;
                self.state.paused = paused;
                self.state.audio_loading = !paused;
                self.state.error = None;
                self.state.format_label.clear();
                self.state.stream_format = None;
                self.state.sample_rate = 0;
                self.apply_meta_command(PlayerCommand::Restore {
                    label, uri, tracks, index, position_ms, volume: self.state.volume,
                });
                self.pending = if paused { None } else { self.queue.current_track() };
                if !paused {
                    if let Some(uri) = self.queue.current_track().map(|t| t.uri) {
                        self.transfer_sync = Some((Instant::now(), position_ms, uri));
                    }
                }
                return true;
            }
            PlayerCommand::Restore {
                label,
                uri,
                tracks,
                index,
                position_ms,
                volume,
            } => {
                self.sessions.reset_return_points();
                self.queue.set_context(label, uri, tracks, index);
                self.queue.up_next.clear();
                self.autoplay = None;
                self.autoplay_suppress = None;
                self.auto_skips = 0;
                self.pending_auto = false;
                self.state.volume = volume.clamp(0.0, 1.5);
                self.state.position_ms = position_ms;
                self.state.now_playing = self.queue.current_track();
                self.state.from_context = true;
                self.state.duration_ms = self.state.now_playing.as_ref().map_or(0, |t| {
                    let full = if t.duration_ms == 0 { self.player.as_ref().map_or(0, |p| p.total_ms()) } else { t.duration_ms };
                    self.display_duration(t, full)
                });
                self.state.ab_repeat_available = false;
                self.state.ab_repeat.clear();
                self.refresh_duration();
                self.state.playback_generation = self.state.playback_generation.wrapping_add(1);
                self.pending_seek = (position_ms > 0).then_some(position_ms);
                self.sync_queue_state();
                self.publish();
            }
        }
        false
    }

    pub(crate) fn play_audio(&mut self, track: Track, format: u32, mut audio: DecodedAudio) {
        // Level DJ narration before master volume, outside music EQ/effects.
        level_narration(&mut audio.samples);
        let output = AudioOutput::play_owned(audio.samples, audio.sample_rate, audio.channels,
            self.output.as_deref(), Arc::new(EqShared::new()), self.state.volume * self.sleep_gain, &stream_title(&track));
        self.start_output(output, track.duration_ms, format, audio.sample_rate);
    }

    pub(crate) fn run_active(&mut self, mut duration_ms: u64) {
        let mut warmed = false;
        loop {
            // Drain pending commands.
            loop {
                let cmd = match self.rx.try_recv() {
                    Ok(cmd) => cmd,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.stop_preview();
                        self.fade_player();
                        return;
                    }
                };
                self.before_command(&cmd);
                if self.follow_blend() {
                    duration_ms = self
                        .state
                        .now_playing
                        .as_ref()
                        .map_or(duration_ms, |t| if t.duration_ms > 0 { t.duration_ms } else { self.player.as_ref().map_or(duration_ms, |p| p.total_ms()) });
                    warmed = false;
                }
                match cmd {
                    PlayerCommand::SetPaused(paused) => {
                        if let Some(player) = self.player.as_ref() {
                            if paused { player.pause(); } else { player.resume(); }
                            self.state.paused = paused;
                            self.state.playing = !paused;
                            self.publish();
                        }
                    }
                    PlayerCommand::TogglePause => {
                        let toggled = if let Some(player) = self.player.as_ref() {
                            Some(player.toggle_pause())
                        } else {
                            None
                        };
                        if let Some(running) = toggled {
                            self.state.paused = !running;
                            self.state.playing = running;
                            self.publish();
                        }
                    }
                    PlayerCommand::SetVolume(v) => {
                        self.state.volume = v.clamp(0.0, 1.5);
                        if let Some(player) = self.player.as_ref() {
                            player.set_volume(self.state.volume * self.sleep_gain);
                        }
                        self.publish();
                    }
                    PlayerCommand::SetAbRepeat { generation, action } => {
                        if generation == self.state.playback_generation && self.state.ab_repeat_available {
                            if let Some(player) = self.player.as_ref() {
                                let position = player.position_ms();
                                if self.state.ab_repeat.apply(action, position, duration_ms) {
                                    // Apply B immediately, even while paused. Don't toggle playback.
                                    if let Some((start, _)) = self.state.ab_repeat.bounds() {
                                        if player.seek_ms(start).is_ok() {
                                            self.state.position_ms = start;
                                        } else {
                                            self.state.ab_repeat.clear();
                                        }
                                    }
                                    self.refresh_duration();
                                    self.publish();
                                }
                            }
                        }
                    }
                    PlayerCommand::SeekMs(ms) => {
                        let target = self.state.ab_repeat.seek_target(ms.min(self.state.duration_ms).min(duration_ms));
                        if !self.sleep_at_end && self.sessions.once.is_none() && target == self.state.duration_ms
                            && target < duration_ms && self.state.ab_repeat == AbRepeat::Off {
                            if let Some((_, blend)) = self.state.now_playing.as_ref().and_then(|t| self.queue.next_blend(t)) {
                                if let Some(next) = self.queue.next_track(true) {
                                    self.pending = Some(next);
                                    self.pending_seek = Some(blend.enter_ms);
                                    self.sync_queue_state();
                                    self.fade_player();
                                    return;
                                }
                            }
                        }
                        if let Some(player) = self.player.as_ref() {
                            if player.seek_ms(target).is_err() && self.state.ab_repeat != AbRepeat::Off {
                                self.state.ab_repeat.clear();
                                self.refresh_duration();
                                self.publish();
                                continue;
                            }
                        }
                        self.state.position_ms = target;
                        self.publish();
                    }
                    PlayerCommand::Stop => {
                        self.stop_requested = true;
                        self.autoplay = None;
                        self.state.playing = false;
                        self.state.paused = false;
                        self.state.audio_loading = false;
                        self.state.position_ms = 0;
                        self.state.format_label.clear();
                        self.state.stream_format = None;
                        self.state.sample_rate = 0;
                        self.state.ab_repeat_available = false;
                        self.state.ab_repeat.clear();
                        self.publish();
                        self.fade_player();
                        self.release_load(None);
                        return;
                    }
                    PlayerCommand::Next => {
                        if self.apply_meta_command(PlayerCommand::Next) {
                            self.fade_player();
                            return;
                        } else if self.next_from_autoplay() {
                            return;
                        }
                    }
                    PlayerCommand::Previous => {
                        self.state.ab_repeat.clear();
                        if self.finish_once() {
                            self.fade_player();
                            return;
                        }
                        let pos = self
                            .player
                            .as_ref()
                            .map(|p| p.position_ms())
                            .unwrap_or(0);
                        if pos > 3000 {
                            if let Some(player) = self.player.as_ref() {
                                let _ = player.seek_ms(0);
                            }
                            self.state.position_ms = 0;
                            self.publish();
                        } else if let Some(t) = self.queue.previous_track() {
                            self.sync_queue_state();
                            self.pending = Some(t);
                            self.pending_seek = None;
                            self.auto_skips = 0;
                            self.pending_auto = false;
                            self.fade_player();
                            return;
                        } else {
                            if let Some(player) = self.player.as_ref() {
                                let _ = player.seek_ms(0);
                            }
                            self.state.position_ms = 0;
                            self.publish();
                        }
                    }
                    other => {
                        let changes_track = self.apply_meta_command(other);
                        if changes_track {
                            self.fade_player();
                            return;
                        }
                    }
                }
            }
            if self.stop_requested || self.pending.is_some() {
                self.fade_player();
                return;
            }
            if self.preview_tick() && self.preview.as_ref().is_some_and(|p| p.running) {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            self.absorb_autoplay();
            self.maybe_prefetch_autoplay();
            let Some(player) = self.player.as_ref() else {
                return;
            };
            let mut pos = player.position_ms();
            if self.follow_blend() {
                duration_ms = self
                    .state
                    .now_playing
                    .as_ref()
                    .map_or(duration_ms, |t| if t.duration_ms > 0 { t.duration_ms } else { self.player.as_ref().map_or(duration_ms, |p| p.total_ms()) });
                warmed = false;
                pos = self.state.position_ms;
            }
            self.prepare_blend(pos);
            let Some(player) = self.player.as_ref() else {
                return;
            };
            // Open the output again at the same place: now, or on the next press of play.
            if player.is_lost() {
                self.reopen_output(pos);
                return;
            }
            let finished = player.is_finished();
            if self.state.ab_repeat != AbRepeat::Off && player.stream_error().is_some() {
                self.state.ab_repeat.clear();
                self.state.ab_repeat_available = false;
                if let Some(shown) = self.shown_duration() {
                    self.state.duration_ms = shown;
                }
                self.publish();
            }
            if let Some(target) = self.state.ab_repeat.loop_target(pos, duration_ms, self.state.is_playing() && !self.sleep_at_end, finished) {
                if player.stream_error().is_none() && player.seek_ms(target).is_ok() {
                    player.resume();
                    self.state.position_ms = target;
                    self.publish();
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }
                // Failed loop seeks must not trap the player in a retry cycle.
                self.state.ab_repeat.clear();
                if let Some(shown) = self.shown_duration() {
                    self.state.duration_ms = shown;
                }
                self.publish();
            }
            if finished {
                if let Some(error) = player.stream_error() {
                    let interrupted = self.active.as_ref().and_then(|l| l.interrupted());
                    // A broken stream or cache file must not keep downloading.
                    self.release_load(None);
                    let error = match interrupted {
                        Some(reason) => format!("Playback error: {reason}"),
                        None => {
                            // Do not play the same broken file again next time.
                            if let Some(track) = &self.state.now_playing {
                                self.cache.remove(&track.uri);
                                self.cache.remove_pin(&track.uri);
                            }
                            format!("Decode error: {error}")
                        }
                    };
                    self.fail(error);
                    // Pressing play continues from here.
                    self.pending_seek = Some(pos);
                    return;
                }
                if self.sessions.once.is_some() {
                    self.state.finished_serial = self.state.finished_serial.wrapping_add(1);
                    self.player = None;
                    self.finish_once();
                    self.sleep_at_end = false;
                    return;
                }
                // The UI can be asleep or minimized. Prevent repeat or the next
                // song from starting even if it misses the last progress update.
                if self.sleep_at_end {
                    self.sleep_at_end = false;
                    self.state.finished_serial = self.state.finished_serial.wrapping_add(1);
                    self.player = None;
                    self.park_paused(duration_ms);
                    return;
                }
                // Repeat-one restarts in place.
                if self.queue.auto_advance && self.queue.repeat == RepeatMode::Track
                    && !self.state.now_playing.as_ref().is_some_and(|t| self.queue.listening.is_snoozed(&t.uri)) {
                    let _ = player.seek_ms(0);
                    player.resume();
                    self.state.position_ms = 0;
                    self.state.playing = true;
                    self.state.paused = false;
                    self.state.finished_serial = self.state.finished_serial.wrapping_add(1);
                    self.publish();
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                let next = if self.queue.auto_advance {
                    self.queue.next_track(true)
                } else {
                    None
                };
                let want_autoplay =
                    next.is_none() && self.can_autoplay() && self.autoplay_seed().is_some();
                self.state.ab_repeat_available = false;
                self.state.ab_repeat.clear();
                self.state.playing = false;
                self.state.paused = false;
                self.state.position_ms = duration_ms;
                self.state.duration_ms = duration_ms;
                self.state.finished_serial = self.state.finished_serial.wrapping_add(1);
                if want_autoplay {
                    self.state.audio_loading = true;
                    self.state.format_label = "Finding more music…".into();
                    self.state.stream_format = None;
                    self.state.sample_rate = 0;
                    self.publish();
                    self.player = None;
                    self.maybe_prefetch_autoplay();
                    if let Some(tracks) = self.wait_for_autoplay() {
                        if self.stop_requested || self.pending.is_some() {
                            return;
                        }
                        if self.queue.append_autoplay(tracks) > 0 {
                            if let Some(t) = self.queue.next_track(true) {
                                self.sync_queue_state();
                                self.pending = Some(t);
                                self.pending_auto = true;
                                return;
                            }
                        }
                    }
                    if self.pending.is_some() || self.stop_requested || self.state.paused {
                        return;
                    }
                    self.state.audio_loading = false;
                    self.state.format_label.clear();
                    self.state.stream_format = None;
                    self.state.sample_rate = 0;
                    self.publish();
                    return;
                }
                self.publish();
                if let Some(t) = next {
                    self.sync_queue_state();
                    self.pending = Some(t);
                    self.pending_auto = true;
                }
                self.player = None;
                return;
            }
            let mut changed = self.state.position_ms != pos;
            self.state.position_ms = pos;
            // If the next file was unavailable at the handover, the outgoing song continues.
            if pos > self.state.duration_ms && self.state.duration_ms < duration_ms {
                self.state.duration_ms = duration_ms;
                changed = true;
            } else if pos < self.state.duration_ms && self.state.duration_ms == duration_ms
                && !self.sleep_at_end && !self.queue.blends.is_empty()
                && self.state.ab_repeat == AbRepeat::Off && self.sessions.once.is_none()
            {
                if let Some((_, b)) = self.state.now_playing.as_ref().and_then(|t| self.queue.next_blend(t)) {
                    if pos <= b.leave_ms && b.leave_ms < duration_ms {
                        self.state.duration_ms = b.leave_ms.max(1);
                        changed = true;
                    }
                }
            }
            if !self.dj_levels.is_empty() {
                self.state.dj_level = self.dj_levels.get((pos / 25) as usize).copied().unwrap_or_default();
            }
            // Wait out rapid skips, then warm the next track early enough to
            // cover slower links (especially Linux/WSL) before this one ends.
            if !warmed && !self.sleep_at_end && !self.state.clip && self.state.playing && self.queue.auto_advance
                && self.queue.repeat != RepeatMode::Track
                && (pos >= 1500 || duration_ms.saturating_sub(pos) <= 12000) {
                warmed = true;
                self.prefetch_next();
            }
            if changed {
                self.publish();
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Continues on the device that is there now after the output was unplugged
    /// or reconfigured, while refusing to loop on a device that keeps vanishing.
    pub(crate) fn reopen_output(&mut self, position_ms: u64) {
        self.reopening_output = true;
        if self.pause_on_disconnect {
            self.park_output(position_ms);
            return;
        }
        const WINDOW: Duration = Duration::from_secs(15);
        self.player = None;
        self.pending_seek = Some(position_ms);
        self.device_losses.retain(|at| at.elapsed() < WINDOW);
        self.device_losses.push(Instant::now());
        if !self.state.playing {
            // Paused: the next resume opens the output again.
            return;
        }
        if self.device_losses.len() > 4 {
            self.fail("Audio output error: the output device keeps disconnecting".into());
            return;
        }
        // Mostly it was a restart, which takes the server a moment.
        if !cfg!(test) {
            std::thread::sleep(Duration::from_secs(1));
        }
        self.pending = self.state.now_playing.clone();
        self.pending_auto = false;
    }

    pub(crate) fn run(mut self) {
        loop {
            // Wait for work while idle.
            if self.player.is_none() && self.pending.is_none() {
                let command = if self.preview_tick() {
                    match self.rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(cmd) => cmd,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                } else {
                    let Ok(cmd) = self.rx.recv() else { return };
                    cmd
                };
                self.before_command(&command);
                match command {
                    PlayerCommand::TogglePause => {
                        if let Some(track) = self.state.now_playing.clone() {
                            self.pending = Some(track);
                        } else if let Some(track) = self.queue.current_track() {
                            self.pending = Some(track);
                        }
                        self.auto_skips = 0;
                        self.pending_auto = false;
                        continue;
                    }
                    PlayerCommand::SeekMs(ms) if self.state.paused => {
                        self.state.position_ms = ms.min(self.state.duration_ms);
                        self.pending_seek = Some(self.state.position_ms);
                        self.publish();
                        continue;
                    }
                    PlayerCommand::SeekMs(ms) => {
                        // If a track is loaded but currently idle (e.g. finished),
                        // restart it from the requested position.
                        if let Some(track) = self.state.now_playing.clone() {
                            self.pending = Some(track);
                            self.pending_seek = Some(ms);
                        }
                        self.auto_skips = 0;
                        self.pending_auto = false;
                        continue;
                    }
                    PlayerCommand::Next => {
                        // Advance the existing queue first; only ask autoplay for
                        // a continuation when the queue is exhausted.
                        let changes = self.apply_meta_command(PlayerCommand::Next);
                        if !changes {
                            let _ = self.next_from_autoplay();
                        }
                        continue;
                    }
                    cmd => {
                        let changes = self.apply_meta_command(cmd);
                        if !changes && self.pending.is_none() {
                            continue;
                        }
                    }
                }
            }
            // Start pending tracks; commands received during loading can queue
            // another pending track.
            while let Some(track) = self.pending.take() {
                self.stop_requested = false;
                self.start_pending(track);
            }
        }
    }
}

fn level_narration(samples: &mut [f32]) {
    // One gain per clip avoids pumping between words. Target -16 dBFS RMS,
    // with at most +12 dB of boost for very quiet recordings.
    const TARGET: f32 = 0.1585;
    let energy = samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
    if energy == 0.0 {
        return;
    }
    let rms = (energy / samples.len() as f64).sqrt() as f32;
    if rms >= TARGET {
        return;
    }
    let gain = (TARGET / rms).min(4.0);
    for sample in samples {
        let x = *sample * gain;
        // Soft-limit only the peaks above 80% of full scale.
        *sample = if x.abs() > 0.8 {
            x.signum() * (0.8 + 0.2 * ((x.abs() - 0.8) / 0.2).tanh())
        } else {
            x
        };
    }
}
