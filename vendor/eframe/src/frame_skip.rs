//! Patched: a frame that looks just like the one on screen isn't drawn or presented, so a
//! pointer moving over nothing costs no GPU. OpenGL only.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use egui::epaint::Primitive;

#[derive(Default)]
struct State {
    /// What this frame's paint callbacks will draw, as told by [`note`].
    keys: Vec<u8>,
    noted: usize,
    shown: HashMap<egui::ViewportId, (u64, Instant)>,
    painted: u32,
    skipped: u32,
    since: Option<Instant>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static HIDDEN: AtomicBool = AtomicBool::new(false);

/// While set, nobody can see the window: frames are drawn only when they must be.
pub fn set_hidden(on: bool) {
    HIDDEN.store(on, Ordering::Relaxed);
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(STATE.lock().unwrap().get_or_insert_with(State::default))
}

/// Call once for every paint callback added, with everything that changes what it draws.
/// A frame with a callback nobody noted is always drawn.
pub fn note(key: &str) {
    with(|s| {
        s.keys.extend_from_slice(key.as_bytes());
        s.noted += 1;
    });
}

/// Forgets what was noted, for frames that aren't shown.
pub(crate) fn reset() {
    with(|s| {
        s.keys.clear();
        s.noted = 0;
    });
}

/// Whether this frame is the one already on screen. `must` draws it anyway.
pub(crate) fn unchanged(viewport: egui::ViewportId, primitives: &[egui::ClippedPrimitive], window: impl std::hash::Hash, must: bool) -> bool {
    let mut h = DefaultHasher::new();
    window.hash(&mut h);
    let mut callbacks = 0;
    for p in primitives {
        let r = p.clip_rect;
        [r.min.x, r.min.y, r.max.x, r.max.y].map(f32::to_bits).hash(&mut h);
        match &p.primitive {
            Primitive::Mesh(m) => {
                m.texture_id.hash(&mut h);
                m.indices.hash(&mut h);
                for v in &m.vertices {
                    ([v.pos.x, v.pos.y, v.uv.x, v.uv.y].map(f32::to_bits), v.color).hash(&mut h);
                }
            }
            Primitive::Callback(c) => {
                callbacks += 1;
                [c.rect.min.x, c.rect.min.y, c.rect.max.x, c.rect.max.y].map(f32::to_bits).hash(&mut h);
            }
        }
    }
    with(|s| {
        s.keys.hash(&mut h);
        let unknown = callbacks > s.noted;
        s.keys.clear();
        s.noted = 0;
        let hash = h.finish();
        // Drawn again after a second in any case, should the window have lost its picture.
        let hidden = HIDDEN.load(Ordering::Relaxed) && viewport == egui::ViewportId::ROOT;
        let same = !must && (hidden || !unknown && s.shown.get(&viewport).is_some_and(|(was, at)| *was == hash && at.elapsed() < Duration::from_secs(1)));
        if same {
            s.skipped += 1;
        } else {
            s.painted += 1;
            s.shown.insert(viewport, (hash, Instant::now()));
        }
        let since = *s.since.get_or_insert_with(Instant::now);
        if since.elapsed() >= Duration::from_secs(5) {
            if std::env::var_os("YTM_FPS_LOG").is_some() {
                log::warn!("frames drawn {}, skipped {}", s.painted, s.skipped);
            }
            (s.painted, s.skipped, s.since) = (0, 0, None);
        }
        same
    })
}
