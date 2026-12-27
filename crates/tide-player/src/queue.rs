//! Which song comes next: the playing context, the queue, shuffle, repeat and autoplay.
use super::*;

/// Pure queue/context state machine, independent of audio I/O.
pub struct QueueModel {
    pub(crate) listening: listening::Listening,
    pub context_tracks: Vec<Track>,
    pub context_label: String,
    pub context_uri: String,
    pub context_index: usize,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub(crate) shuffle_order: Vec<usize>,
    pub(crate) shuffle_pos: usize,
    pub up_next: Vec<Track>,
    pub auto_advance: bool,
    pub(crate) autoplay_tracks: Vec<Track>,
    pub(crate) autoplay_next: usize,
    pub(crate) autoplay_current: Option<usize>,
    pub(crate) seen_uris: HashSet<String>,
    pub(crate) before_dj: Option<(bool, RepeatMode, bool)>,
    pub(crate) revision: u64,
    pub(crate) skip_dj_speech: bool,
    pub(crate) blocked_artists: HashSet<String>,
    pub(crate) mix_context: String,
    pub(crate) blends: HashMap<(String, String), Blend>,
    pub(crate) gapless: bool,
    pub(crate) crossfade_ms: u64,
}

impl Default for QueueModel {
    fn default() -> Self {
        Self {
            listening: Default::default(),
            context_tracks: Vec::new(),
            context_label: String::new(),
            context_uri: String::new(),
            context_index: 0,
            shuffle: false,
            repeat: RepeatMode::Off,
            shuffle_order: Vec::new(),
            shuffle_pos: 0,
            up_next: Vec::new(),
            auto_advance: true,
            autoplay_tracks: Vec::new(),
            autoplay_next: 0,
            autoplay_current: None,
            seen_uris: HashSet::new(),
            before_dj: None,
            revision: 0,
            skip_dj_speech: false,
            blocked_artists: HashSet::new(),
            mix_context: String::new(),
            blends: HashMap::new(),
            gapless: false,
            crossfade_ms: 0,
        }
    }
}

pub(crate) fn time_seed(extra: usize) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    nanos ^ ((extra as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)) ^ 0xA5A5_5A5A_1234_5678
}

pub(crate) fn shuffle_with_seed(rest: &mut [usize], mut seed: u64) {
    for i in (1..rest.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let j = (seed as usize) % (i + 1);
        rest.swap(i, j);
    }
}

impl QueueModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_blocked_artists(&mut self, artists: Vec<String>) {
        self.blocked_artists = artists.into_iter().collect();
    }

    pub(crate) fn is_blocked(&self, track: &Track) -> bool {
        self.listening.is_snoozed(&track.uri) || track
            .artists
            .iter()
            .any(|a| !a.uri.is_empty() && self.blocked_artists.contains(&a.uri))
    }

    pub fn set_context(&mut self, label: String, uri: String, tracks: Vec<Track>, start: usize) {
        if tracks.is_empty() { return; }
        self.replace_context(label, uri, tracks, start);
        self.reset_shuffle(self.context_index);
    }

    /// Restoring a session replaces the context too, but reuses its saved order.
    pub(crate) fn replace_context(&mut self, label: String, uri: String, tracks: Vec<Track>, start: usize) {
        let len = tracks.len();
        let mut start = start.min(len - 1);
        if uri == tide_core::dj::URI {
            if self.skip_dj_speech {
                start = (start..len).find(|i| tracks[*i].narration.is_none()).unwrap_or(start);
            }
            self.before_dj.get_or_insert((self.shuffle, self.repeat, self.auto_advance));
            self.shuffle = false;
            self.repeat = RepeatMode::Off;
            self.auto_advance = true;
        } else if let Some((shuffle, repeat, advance)) = self.before_dj.take() {
            self.shuffle = shuffle;
            self.repeat = repeat;
            self.auto_advance = advance;
        }
        self.listening.begin_context(&uri, &mut self.shuffle);
        self.revision = self.revision.wrapping_add(1);
        self.context_tracks = tracks;
        self.context_label = label;
        self.context_uri = uri;
        self.context_index = start;
        self.up_next.clear();
        self.autoplay_tracks.clear();
        self.autoplay_next = 0;
        self.autoplay_current = None;
        self.seen_uris.clear();
        for t in &self.context_tracks {
            if !t.uri.is_empty() {
                self.seen_uris.insert(t.uri.clone());
            }
        }
    }

    pub fn set_single(&mut self, track: Track) {
        self.set_context("Single".into(), String::new(), vec![track], 0);
    }

    pub(crate) fn append_dj(&mut self, revision: u64, tracks: Vec<Track>) {
        if self.context_uri != tide_core::dj::URI || self.revision != revision {
            return;
        }
        self.revision = self.revision.wrapping_add(1);
        // Keep a short rewind history without retaining hours of narration.
        let drop_count = self.context_index.saturating_sub(32);
        self.context_tracks.drain(..drop_count);
        self.context_index -= drop_count;
        self.context_tracks.extend(tracks);
    }

    /// Appends an autoplay continuation, skipping tracks already seen in this
    /// context/continuation. Returns the number of newly added tracks.
    pub fn append_autoplay(&mut self, tracks: Vec<Track>) -> usize {
        let mut added = 0;
        for t in tracks {
            if t.uri.is_empty() || self.is_blocked(&t) || !self.seen_uris.insert(t.uri.clone()) {
                continue;
            }
            self.autoplay_tracks.push(t);
            added += 1;
        }
        added
    }

    pub(crate) fn reset_shuffle(&mut self, first: usize) {
        self.shuffle_pos = 0;
        self.shuffle_order.clear();
        let len = self.context_tracks.len();
        if self.shuffle && len > 0 {
            self.shuffle_order.extend(0..len);
            self.shuffle_order.swap(0, first.min(len - 1));
            self.listening.reorder(&self.context_tracks, &mut self.shuffle_order);
        }
    }

    /// Reorder only the unplayed tail. Include the current context song as the
    /// fixed first element so Balanced can avoid immediately repeating its artist.
    pub(crate) fn set_shuffle_mode(&mut self, mode: ShuffleMode) {
        self.listening.mode = mode;
        if !self.shuffle { return; }
        if self.shuffle_order.len() != self.context_tracks.len() {
            self.reset_shuffle(self.context_index);
        } else {
            self.listening.reorder(&self.context_tracks, &mut self.shuffle_order[self.shuffle_pos..]);
        }
    }

    pub(crate) fn current_ref(&self) -> Option<&Track> {
        self.autoplay_current.and_then(|i| self.autoplay_tracks.get(i))
            .or_else(|| self.context_tracks.get(self.context_index))
    }

    pub fn current_track(&self) -> Option<Track> {
        self.current_ref().cloned()
    }

    pub fn set_shuffle(&mut self, on: bool) {
        self.listening.remember_shuffle(&self.context_uri, on);
        if self.shuffle == on {
            return;
        }
        self.shuffle = on;
        self.reset_shuffle(self.context_index);
    }

    pub fn toggle_shuffle(&mut self) {
        self.set_shuffle(!self.shuffle);
    }

    pub fn cycle_repeat(&mut self) -> RepeatMode {
        self.repeat = match self.repeat {
            RepeatMode::Off => RepeatMode::Context,
            RepeatMode::Context => RepeatMode::Track,
            RepeatMode::Track => RepeatMode::Off,
        };
        self.repeat
    }

    pub(crate) fn next_context_index(&mut self, _auto: bool) -> Option<usize> {
        let len = self.context_tracks.len();
        if len == 0 {
            return None;
        }
        if self.shuffle {
            if self.shuffle_order.len() != len {
                self.reset_shuffle(self.context_index.min(len - 1));
            }
            let mut n = self.shuffle_pos + 1;
            while n < self.shuffle_order.len() {
                let idx = self.shuffle_order[n];
                if idx < len {
                    self.shuffle_pos = n;
                    return Some(idx);
                }
                n += 1;
            }
            if self.repeat == RepeatMode::Context {
                let start = (time_seed(2) as usize) % len;
                self.reset_shuffle(start);
                return Some(start);
            }
            None
        } else {
            let n = self.context_index + 1;
            if n < len {
                Some(n)
            } else if self.repeat == RepeatMode::Context {
                Some(0)
            } else {
                None
            }
        }
    }

    /// Returns the next playable track, taking the user queue first.
    pub fn next_track(&mut self, auto: bool) -> Option<Track> {
        while !self.up_next.is_empty() {
            let track = self.up_next.remove(0);
            if track.is_playable() && !self.is_blocked(&track) {
                self.listening.manual = true;
                return Some(track);
            }
        }
        let len = self.context_tracks.len();
        for _ in 0..len.max(1) {
            let Some(idx) = self.next_context_index(auto) else {
                break;
            };
            self.context_index = idx;
            if let Some(track) = self.context_tracks.get(idx) {
                if track.is_playable()
                    && !self.is_blocked(track)
                    && !(self.skip_dj_speech && track.narration.is_some())
                {
                    self.autoplay_current = None;
                    self.listening.manual = false;
                    return Some(track.clone());
                }
            }
        }
        while self.autoplay_next < self.autoplay_tracks.len() {
            let idx = self.autoplay_next;
            self.autoplay_next += 1;
            if let Some(track) = self.autoplay_tracks.get(idx).cloned() {
                if track.is_playable() && !self.is_blocked(&track) {
                    self.autoplay_current = Some(idx);
                    self.listening.manual = false;
                    return Some(track);
                }
            }
        }
        None
    }

    /// What `next_track` is about to return. `None` also when that is up to chance, as when a
    /// shuffled context starts over.
    pub(crate) fn peek_next(&self) -> Option<&Track> {
        let plays = |t: &&Track| t.is_playable() && !self.is_blocked(t);
        if let Some(track) = self.up_next.iter().find(plays) {
            return Some(track);
        }
        let len = self.context_tracks.len();
        let wraps = self.repeat == RepeatMode::Context;
        let song = |i: usize| {
            self.context_tracks.get(i).filter(plays).filter(|t| !(self.skip_dj_speech && t.narration.is_some()))
        };
        let next = if self.shuffle {
            let next = self.shuffle_order.iter().skip(self.shuffle_pos + 1).find_map(|&i| song(i));
            if next.is_none() && wraps || self.shuffle_order.len() != len {
                return None;
            }
            next
        } else {
            let again = if wraps { 0..len.min(self.context_index + 1) } else { 0..0 };
            (self.context_index + 1..len).chain(again).find_map(song)
        };
        next.or_else(|| self.autoplay_tracks.iter().skip(self.autoplay_next).find(plays))
    }

    /// The song `current` is to be blended into, and how.
    pub(crate) fn next_blend(&self, current: &Track) -> Option<(&Track, Blend)> {
        if !self.auto_advance || self.repeat == RepeatMode::Track
            || self.blends.is_empty() || self.context_uri != self.mix_context {
            return None;
        }
        let next = self.peek_next().filter(|t| t.narration.is_none())?;
        let blend = self.blends.get(&(current.uri.clone(), next.uri.clone()))?;
        Some((next, *blend))
    }

    /// How `current` goes over into what follows it, with or without a mix made for the pair.
    pub(crate) fn next_transition(&self, current: &Track) -> Option<(&Track, Blend)> {
        if let Some(mix) = self.next_blend(current) {
            return Some(mix);
        }
        if !self.auto_advance || self.repeat == RepeatMode::Track || current.narration.is_some() {
            return None;
        }
        let next = self.peek_next().filter(|t| t.narration.is_none())?;
        if current.duration_ms == 0 {
            return None;
        }
        // Nobody wants speech faded into a song, and a jingle needs most of itself.
        let speech = [current, next].iter().any(|t| t.uri.starts_with("spotify:episode:"));
        let room = if next.duration_ms == 0 { current.duration_ms } else { current.duration_ms.min(next.duration_ms) };
        let length = self.crossfade_ms.min(room / 3);
        if length >= 500 && !speech && !self.preserve_album_transition(current, next) {
            let leave_ms = current.duration_ms - length;
            return Some((next, Blend { leave_ms, length_ms: length, speed: 1., ..Default::default() }));
        }
        self.gapless.then(|| (next, Blend::gapless(current.duration_ms)))
    }

    /// Advances to a song that already plays. The queue may have changed since it was chosen.
    pub(crate) fn advance_to(&mut self, uri: &str) {
        if self.peek_next().is_some_and(|t| t.uri == uri) {
            self.next_track(true);
        } else {
            let source = self.upcoming_refs().find(|(_, track)| track.uri == uri).map(|(s, _)| s);
            if let Some(source) = source { self.select_source(source); }
        }
    }

    /// Returns the previous track (caller handles >3s restart behavior itself).
    pub fn previous_track(&mut self) -> Option<Track> {
        if let Some(track) = self.previous_played() {
            return Some(track);
        }
        self.listening.manual = false;
        let len = self.context_tracks.len();
        if len == 0 {
            return None;
        }
        if let Some(mut cur) = self.autoplay_current {
            while cur > 0 {
                cur -= 1;
                if let Some(t) = self.autoplay_tracks.get(cur) {
                    if t.is_playable() && !self.is_blocked(t) {
                        self.autoplay_current = Some(cur);
                        self.autoplay_next = cur + 1;
                        return Some(t.clone());
                    }
                }
            }
            self.autoplay_current = None;
            self.autoplay_next = 0;
            if let Some(t) = self.context_tracks.get(self.context_index) {
                if t.is_playable() && !self.is_blocked(t) {
                    return Some(t.clone());
                }
            }
        }
        if self.shuffle {
            if self.shuffle_order.len() != len {
                self.reset_shuffle(self.context_index.min(len - 1));
                return None;
            }
            while self.shuffle_pos > 0 {
                self.shuffle_pos -= 1;
                let idx = self.shuffle_order[self.shuffle_pos];
                if let Some(t) = self.context_tracks.get(idx) {
                    if t.is_playable() && !self.is_blocked(t) {
                        self.context_index = idx;
                        return Some(t.clone());
                    }
                }
            }
            None
        } else if self.skip_dj_speech && self.before_dj.is_some() {
            let idx = (0..self.context_index).rev().find(|i| {
                let t = &self.context_tracks[*i];
                t.narration.is_none() && !self.is_blocked(t)
            })?;
            self.context_index = idx;
            self.context_tracks.get(idx).cloned()
        } else {
            if self.context_index > 0 {
                for idx in (0..self.context_index).rev() {
                    if let Some(t) = self.context_tracks.get(idx) {
                        if t.is_playable() && !self.is_blocked(t) {
                            self.context_index = idx;
                            return Some(t.clone());
                        }
                    }
                }
            }
            if self.repeat == RepeatMode::Context {
                for idx in (0..len).rev() {
                    if let Some(t) = self.context_tracks.get(idx) {
                        if t.is_playable() && !self.is_blocked(t) {
                            self.context_index = idx;
                            return Some(t.clone());
                        }
                    }
                }
            }
            None
        }
    }

    pub fn play_context_index(&mut self, idx: usize) -> Option<Track> {
        self.listening.manual = false;
        let track = self.context_tracks.get(idx)?.clone();
        self.context_index = idx;
        self.autoplay_current = None;
        if self.shuffle {
            self.reset_shuffle(idx);
        }
        Some(track)
    }

    pub fn add_to_queue(&mut self, track: Track) {
        self.up_next.push(track);
    }

    pub fn play_next(&mut self, track: Track) {
        self.up_next.insert(0, track);
    }

    /// Upcoming list: user queue first, then context order (respecting shuffle
    /// and repeat-context wrapping).
    pub fn upcoming(&self, limit: usize) -> Vec<UpcomingItem> {
        self.upcoming_refs().take(limit)
            .map(|(source, track)| UpcomingItem { source, track: track.clone() })
            .collect()
    }

    /// Inspect the upcoming order without copying track metadata. Only the
    /// bounded UI snapshot and the selected song need owned copies.
    pub(crate) fn upcoming_refs(&self) -> impl Iterator<Item = (UpcomingSource, &Track)> {
        let manual = self.up_next.iter().enumerate().map(|(i, t)| (UpcomingSource::UserQueue(i), t));
        let len = self.context_tracks.len();
        let shuffled = self.shuffle && self.shuffle_order.len() == len;
        let start = if shuffled { self.shuffle_pos } else { self.context_index } + 1;
        let wrap = match (self.repeat, shuffled) {
            (RepeatMode::Context, true) => len,
            (RepeatMode::Context, false) => start.min(len),
            _ => 0,
        };
        let context = (start..len).chain(0..wrap).filter_map(move |pos| {
            let index = if shuffled { self.shuffle_order[pos] } else { pos };
            let track = self.context_tracks.get(index)?;
            if self.skip_dj_speech && track.narration.is_some() { return None; }
            Some((UpcomingSource::Context(index), track))
        });
        let tail = if len > 0 && self.repeat != RepeatMode::Context { self.autoplay_tracks.len() } else { 0 };
        let autoplay = (self.autoplay_next..tail).map(|i| (UpcomingSource::Autoplay(i), &self.autoplay_tracks[i]));
        manual.chain(context).chain(autoplay).filter(|(_, t)| !self.is_blocked(t))
    }

    /// Reorders an item inside the current upcoming snapshot. Tracks can move
    /// within the user queue, the context order or the autoplay tail.
    pub fn move_upcoming(&mut self, from: usize, to: usize) -> bool {
        if from == to {
            return false;
        }
        let source = |i| self.upcoming_refs().nth(i).map(|(s, _)| s);
        let (Some(a), Some(b)) = (source(from), source(to)) else {
            return false;
        };
        match (a, b) {
            (UpcomingSource::UserQueue(fi), UpcomingSource::UserQueue(ti)) => {
                if fi >= self.up_next.len() || ti >= self.up_next.len() {
                    return false;
                }
                let track = self.up_next.remove(fi);
                self.up_next.insert(ti, track);
                true
            }
            (UpcomingSource::Context(fi), UpcomingSource::Context(ti)) => {
                if fi == ti {
                    return false;
                }
                if self.shuffle {
                    let Some(fp) = self.shuffle_order.iter().position(|x| *x == fi) else {
                        return false;
                    };
                    let Some(tp) = self.shuffle_order.iter().position(|x| *x == ti) else {
                        return false;
                    };
                    if fp <= self.shuffle_pos || tp <= self.shuffle_pos {
                        return false;
                    }
                    let idx = self.shuffle_order.remove(fp);
                    self.shuffle_order.insert(tp, idx);
                    true
                } else {
                    if fi >= self.context_tracks.len()
                        || ti >= self.context_tracks.len()
                        || fi == self.context_index
                        || ti == self.context_index
                    {
                        return false;
                    }
                    let current = self.context_index;
                    let track = self.context_tracks.remove(fi);
                    self.context_tracks.insert(ti, track);
                    let mut c = current;
                    if fi < c {
                        c -= 1;
                    }
                    if ti <= c {
                        c += 1;
                    }
                    self.context_index = c.min(self.context_tracks.len().saturating_sub(1));
                    true
                }
            }
            (UpcomingSource::Autoplay(fi), UpcomingSource::Autoplay(ti)) => {
                if fi >= self.autoplay_tracks.len()
                    || ti >= self.autoplay_tracks.len()
                    || fi == ti
                    || self.autoplay_current == Some(fi)
                    || self.autoplay_current == Some(ti)
                {
                    return false;
                }
                let track = self.autoplay_tracks.remove(fi);
                self.autoplay_tracks.insert(ti, track);
                if let Some(cur) = self.autoplay_current {
                    let mut c = cur;
                    if fi < c {
                        c -= 1;
                    }
                    if ti <= c {
                        c += 1;
                    }
                    self.autoplay_current = Some(c);
                }
                true
            }
            _ => false,
        }
    }

    /// Selects an item from the current upcoming snapshot by index.
    pub fn select_upcoming(&mut self, upcoming_index: usize) -> Option<Track> {
        let (source, _) = self.upcoming_refs().nth(upcoming_index)?;
        self.select_source(source)
    }

    /// Removes one upcoming context track without disturbing the current track.
    pub fn remove_context_upcoming(&mut self, index: usize) -> bool {
        if index >= self.context_tracks.len()
            || (self.autoplay_current.is_none() && index == self.context_index)
        {
            return false;
        }
        self.context_tracks.remove(index);
        if index < self.context_index {
            self.context_index -= 1;
        }
        if !self.shuffle_order.is_empty() {
            if let Some(pos) = self.shuffle_order.iter().position(|&i| i == index) {
                self.shuffle_order.remove(pos);
                if pos < self.shuffle_pos {
                    self.shuffle_pos -= 1;
                }
            }
            for i in &mut self.shuffle_order {
                if *i > index {
                    *i -= 1;
                }
            }
            if !self.shuffle_order.is_empty() {
                self.shuffle_pos = self.shuffle_pos.min(self.shuffle_order.len() - 1);
            } else {
                self.shuffle_pos = 0;
            }
        }
        true
    }

    /// Removes all upcoming context tracks, leaving only the current track in the context.
    pub fn clear_context_upcoming(&mut self) -> bool {
        if self.context_tracks.len() <= 1 || self.context_index >= self.context_tracks.len() {
            return false;
        }
        let current = self.context_tracks.swap_remove(self.context_index);
        self.context_tracks.clear();
        self.context_tracks.push(current);
        self.context_index = 0;
        self.reset_shuffle(0);
        true
    }

    /// Removes one upcoming autoplay track without disturbing a currently playing autoplay track.
    pub fn remove_autoplay(&mut self, index: usize) -> bool {
        if index >= self.autoplay_tracks.len() || self.autoplay_current == Some(index) {
            return false;
        }
        self.autoplay_tracks.remove(index);
        if index < self.autoplay_next {
            self.autoplay_next -= 1;
        }
        if let Some(cur) = self.autoplay_current.as_mut() {
            if index < *cur {
                *cur -= 1;
            }
        }
        true
    }

    /// Clears all upcoming autoplay tracks beyond the current playback position.
    pub fn clear_autoplay(&mut self) -> bool {
        if self.autoplay_next >= self.autoplay_tracks.len() {
            return false;
        }
        self.autoplay_tracks.truncate(self.autoplay_next);
        true
    }

    pub(crate) fn select_source(&mut self, source: UpcomingSource) -> Option<Track> {
        match source {
            UpcomingSource::UserQueue(i) => {
                if i < self.up_next.len() {
                    let track = self.up_next.remove(i);
                    self.listening.manual = true;
                    Some(track)
                } else {
                    None
                }
            }
            UpcomingSource::Context(idx) => self.play_context_index(idx),
            UpcomingSource::Autoplay(idx) => {
                if idx >= self.autoplay_tracks.len() {
                    return None;
                }
                self.autoplay_current = Some(idx);
                self.autoplay_next = idx + 1;
                self.listening.manual = false;
                self.autoplay_tracks.get(idx).cloned()
            }
        }
    }
}
