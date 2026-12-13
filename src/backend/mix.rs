//! Songs measured for "Best mix" and smart crossfade: their audio fetched as playback
//! fetches it, then analysed one at a time on a thread of its own, behind the rest.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{Backend, Found, PREFETCH_SONG_WAIT, Resp};
use crate::analysis::{self, Analysis, job};
use crate::audio::AudioCmd;
use crate::model::Track;
use crate::stream::Shared;
use crate::transition::{self, Plan, Style};

/// What the UI knows of the two songs that the planner needs.
#[derive(Clone, Copy)]
pub struct Mixing {
    /// Speech or a concert: left whole.
    pub whole: bool,
    /// The next track of the same album.
    pub album: bool,
    /// The crossfade length set.
    pub seconds: f64,
}

/// The latest "Best mix" and transition asked for: older ones stop.
static MIX: AtomicU64 = AtomicU64::new(0);
static TRANSITION: AtomicU64 = AtomicU64::new(0);

/// Runs `f` on a thread of its own, below everything else's priority.
async fn quietly<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
    // One at a time: the decoded song and the model are memory we'd rather pay once.
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().name("analysis".into()).spawn(move || {
        #[cfg(windows)]
        // SAFETY: lowers this thread's own priority.
        unsafe {
            use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
        let _ = tx.send(f());
    })?;
    rx.await?
}

impl Backend {
    /// Measures each of `songs` (the queue's id, and the music video it is when its song
    /// plays instead), answering one by one. A newer call ends this one; none, too.
    pub(super) async fn measure_songs(&self, ticket: u64, songs: Vec<(String, Option<Track>)>) {
        MIX.fetch_max(ticket, Ordering::Relaxed);
        for (id, song_of) in songs {
            if MIX.load(Ordering::Relaxed) != ticket {
                return;
            }
            let analysis = match self.measured(&id, song_of.as_ref()).await {
                Ok(a) => Some(Box::new(a)),
                Err(e) => {
                    log::info!("analysing {id}: {e:#}");
                    None
                }
            };
            let _ = self.tx.send(Resp::Measured { ticket, id, analysis });
            self.wake();
        }
    }

    /// The id of what plays for queue song `id`.
    async fn playing_version(&self, id: &str, song_of: Option<&Track>) -> String {
        self.song_version(id, song_of, PREFETCH_SONG_WAIT).await.map_or_else(|| id.to_owned(), |song| song.id)
    }

    async fn measured(&self, id: &str, song_of: Option<&Track>) -> anyhow::Result<Analysis> {
        let id = self.playing_version(id, song_of).await;
        if let Some(a) = analysis::load(&self.data_dir, &id) {
            return Ok(a);
        }
        // What the song playing still needs comes first.
        let playing = self.current.lock().unwrap().as_ref().map(|(_, s)| s.clone());
        while playing.as_ref().is_some_and(|s| s.filling()) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let (shared, ours) = self.stream_of(&id).await?;
        let analysis = self.analyse(id, shared.clone(), false).await;
        if ours {
            shared.cancel();
        }
        analysis
    }

    /// Song `id`'s stream: the one playing or fetched ahead, or (true) its own.
    async fn stream_of(&self, id: &str) -> anyhow::Result<(Arc<Shared>, bool)> {
        for slot in [&self.current, &self.prefetched] {
            let held = slot.lock().unwrap().as_ref().filter(|(held, _)| held == id).map(|(_, s)| s.clone());
            if let Some(s) = held {
                return Ok((s, false));
            }
        }
        let found = self.find_stream(id).await?;
        if let Found::Url(_, s) = &found {
            anyhow::ensure!(Duration::from_millis(s.duration_ms) <= job::LONGEST, "too long to analyse");
        }
        Ok((self.start_stream(id, found, false), true))
    }

    async fn analyse(&self, id: String, shared: Arc<Shared>, deep: bool) -> anyhow::Result<Analysis> {
        let dir = self.data_dir.clone();
        quietly(move || {
            let a = job::measure(&shared, deep)?;
            // A download that broke off gives part of a song: not worth keeping.
            let whole = shared.duration_ms as f64 / 1000.0 - 5.0;
            anyhow::ensure!(shared.error().is_none() && a.duration >= whole, "the song didn't download whole");
            analysis::save(&dir, &id, &a);
            Ok(a)
        })
        .await
    }

    /// `measured` for a transition: with the beat model's say.
    async fn measured_deep(&self, id: &str, shared: &Arc<Shared>) -> anyhow::Result<Analysis> {
        match analysis::load(&self.data_dir, id) {
            Some(a) if a.model_checked => Ok(a),
            _ => self.analyse(id.to_owned(), shared.clone(), true).await,
        }
    }

    /// Plans how what's playing (play `generation`) gives way to `next`, and tells the
    /// player. Without a plan the plain crossfade stands.
    pub(super) async fn plan_transition(&self, generation: u64, next: String, song_of: Option<Track>, mixing: Mixing) -> anyhow::Result<()> {
        let ticket = TRANSITION.fetch_add(1, Ordering::Relaxed) + 1;
        let stale = || TRANSITION.load(Ordering::Relaxed) != ticket || self.audio.status.wanted_gen.load(Ordering::Relaxed) != generation;
        // Whatever was planned was for another next song.
        self.audio.send(AudioCmd::Plan { generation, plan: None });
        if next.is_empty() || stale() {
            return Ok(());
        }
        let Some((current_id, current)) = self.current.lock().unwrap().clone() else { return Ok(()) };
        // A podcast feed's file plays to its real end.
        if current.feed {
            return Ok(());
        }
        current.finished().await;
        anyhow::ensure!(current.is_complete(), "the song playing isn't all in memory");
        let Some(duration) = self.audio.status.duration().map(|d| d.as_secs_f64()) else { return Ok(()) };
        if stale() {
            return Ok(());
        }
        let plan = if mixing.whole {
            Plan::gapless(duration)
        } else {
            let a = self.measured_deep(&current_id, &current).await?;
            if stale() {
                return Ok(());
            }
            // Fetched ahead as a skip would have it, so it plays from the same buffer.
            self.prefetch(next.clone(), song_of.clone()).await?;
            let next = self.playing_version(&next, song_of.as_ref()).await;
            let (upcoming, ours) = self.stream_of(&next).await?;
            let b = self.measured_deep(&next, &upcoming).await;
            if ours {
                upcoming.cancel();
            }
            let b = b?;
            let Some(mut plan) = transition::plan(&a, &b, duration, b.duration, mixing.album, mixing.seconds) else { return Ok(()) };
            if matches!(plan.style, Style::Blend | Style::Filter) && !stale() {
                let (shared, start, fade) = (current.clone(), plan.start, plan.fade);
                match quietly(move || job::vocals(&shared, start, fade)).await {
                    Ok(v) => plan.vocals = v,
                    Err(e) => log::warn!("vocal model: {e:#}"),
                }
            }
            plan
        };
        if !stale() {
            log::debug!("transition: {:?} from {:.1} s over {:.1} s, next from {:.1} s at {}", plan.style, plan.start, plan.fade, plan.cue, plan.rate);
            self.audio.send(AudioCmd::Plan { generation, plan: Some(Box::new(plan)) });
        }
        Ok(())
    }
}
