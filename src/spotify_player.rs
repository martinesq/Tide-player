//! Spotify's own web player in a hidden webview (`tide-rust --spotify-player <profile>`):
//! it plays, so what's heard is in the account's history like anywhere else. Commands go
//! down its stdin and its state comes back on stdout, a JSON object per line, as with
//! `crate::drm`. Ads play: nothing here skips or mutes them.

use std::io::BufRead;
use std::path::PathBuf;

use serde_json::{Value, json};

pub const FLAG: &str = "--spotify-player";

/// `https://open.spotify.com/{track,album,playlist,artist}/<id>` (or a `spotify:` URI) as the
/// web player's own path.
pub fn path(link: &str) -> Option<String> {
    let link = link.trim();
    let (kind, id) = match link.strip_prefix("spotify:") {
        Some(uri) => uri.split_once(':')?,
        None => {
            let rest = link.strip_prefix("https://open.spotify.com/")?;
            let rest = rest.split(['?', '#']).next()?;
            let mut parts = rest.split('/').filter(|p| !p.is_empty() && !p.starts_with("intl-"));
            (parts.next()?, parts.next()?)
        }
    };
    let id_ok = id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric());
    (matches!(kind, "track" | "album" | "playlist" | "artist") && id_ok).then(|| format!("/{kind}/{id}"))
}

/// A queue's song that Spotify sounds: `sp:<track id>`.
pub fn is_id(id: &str) -> bool {
    id.starts_with("sp:")
}

/// Where the player may go.
fn allowed(url: &str) -> bool {
    url == "about:blank"
        || url::Url::parse(url).ok().is_some_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| h == "spotify.com" || h.ends_with(".spotify.com")))
}

/// Runs in the page: reports what plays, and presses its buttons.
const SCRIPT: &str = r#"
(() => {
  if (window.top !== window || location.host !== 'open.spotify.com') return;
  const media = new Set();
  // The volume Tide asked for, given to every element the page makes.
  let level = null;
  // What the sound does in a song's first seconds, for Tide's log, each step as it happens:
  // ms since the song was asked for, `at` the element's own position.
  let from = -1e9;
  const mark = (what, m) => {
    const t = Math.round(performance.now() - from);
    if (t > 6000) return;
    const on = m ? ' #' + [...media].indexOf(m) + ' at ' + m.currentTime.toFixed(2) + ' vol ' + m.volume.toFixed(2) + (m.muted ? ' muted' : '') : '';
    window.ipc.postMessage(JSON.stringify({ trace: t + ' ' + what + on }));
  };
  // The song before is hushed, not paused, until the new one sounds: the web player is told
  // nothing but the page and the Play button, as by hand.
  const hushed = new Set();
  // Sources loaded so far (looping clips aside), and how many at the last song asked for.
  let loads = 0, opened = -1;
  const hush = () => media.forEach(m => { if (!m.muted) { m.muted = true; hushed.add(m); } });
  const unhush = () => { hushed.forEach(m => { m.muted = false; }); hushed.clear(); };
  const last = new WeakMap();
  setInterval(() => media.forEach(m => {
    const was = last.get(m) || 0;
    if (m.currentTime < was - 0.05) mark('BACK from ' + was.toFixed(2), m);
    last.set(m, m.currentTime);
  }), 30);
  const start = HTMLMediaElement.prototype.play;
  HTMLMediaElement.prototype.play = function () {
    if (level != null) this.volume = level;
    if (!media.has(this)) {
      media.add(this);
      // A new element's first source: its 'emptied' went by before anyone listened.
      if (!this.loop) loads++;
      this.addEventListener('playing', () => { if (loads !== opened) unhush(); post(); });
      this.addEventListener('emptied', () => { if (!this.loop) loads++; });
      this.addEventListener('pause', () => post());
      for (const type of ['playing', 'pause', 'waiting', 'stalled', 'seeking', 'seeked', 'emptied', 'ended']) this.addEventListener(type, () => mark(type, this));
    }
    mark('play()', this);
    return start.apply(this, arguments);
  };
  const q = s => document.querySelector(s);
  const click = s => { const e = q(s); if (e) e.click(); return !!e; };
  const secs = s => (q(s)?.textContent || '').split(':').reduce((a, b) => a * 60 + (+b || 0), 0);
  // Answers as the page draws it: polling is slowed down in a window nobody sees.
  const until = f => new Promise(done => {
    const now = f();
    if (now) return done(now);
    const seen = new MutationObserver(() => { const r = f(); if (r) end(r); });
    const end = r => { seen.disconnect(); clearTimeout(late); done(r); };
    const late = setTimeout(() => end(f()), 8000);
    seen.observe(document, { subtree: true, childList: true });
  });
  let note = '';
  let turn = 0;
  const pressed = {};
  const sounding = () => [...media].some(m => !m.paused);
  const seek = secs => {
    const bar = q('[data-testid="playback-progressbar"] input[type="range"]');
    if (!bar) { note = 'no encontré la barra'; return; }
    const to = Math.max(0, Math.min(+bar.max, secs * 1000));
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(bar, to);
    bar.dispatchEvent(new Event('input', { bubbles: true }));
    bar.dispatchEvent(new Event('change', { bubbles: true }));
  };
  window.tide = async c => {
    note = '';
    setTimeout(post, 80);
    if (c.open) {
      const mine = ++turn;
      from = performance.now();
      opened = loads;
      mark('open');
      // Ads play out: Tide asks again after (not with the ad block on: its ads never end).
      if (!window.tideAdblock && q('[data-testid="context-item-info-ad-subtitle"], [data-testid="ad-link"]')) return;
      // Asked again because nothing sounded: what's there is let through.
      if (c.retry) unhush(); else hush();
      // The page before stays up a moment: its Play button isn't this song's.
      const again = location.pathname.endsWith(c.open);
      const old = again ? '' : q('main h1')?.textContent;
      const asked = Date.now();
      // Nothing has played in this page yet: its first song takes longer to start by itself.
      const patience = media.size ? 2600 : 5000;
      // Already on its page, going there again would load it again.
      if (!again) {
        history.pushState({}, '', c.open);
        dispatchEvent(new PopStateEvent('popstate'));
      }
      // Going to a song's page starts it by itself, a second or two later: pressing Play too
      // loads it twice, heard as a loop. So Play is pressed only when that didn't happen.
      if (!again && c.open.startsWith('/track/')) {
        while (loads === opened && mine === turn && Date.now() - asked < patience) await new Promise(r => setTimeout(r, 50));
        if (mine !== turn) return;
        if (loads !== opened) { mark('by itself'); setTimeout(() => { if (mine === turn) unhush(); }, 3000); return; }
      }
      await new Promise(r => setTimeout(r, 150));
      const button = await until(() => (!old || q('main h1')?.textContent !== old || Date.now() - asked > 2500) && q('[data-testid="action-bar-row"] [data-testid="play-button"]'));
      if (mine !== turn) return;
      // Already on this very song, its button would pause it. Picked again, it starts over.
      if (again && sounding() && (c.same || navigator.mediaSession?.metadata?.title === q('main h1')?.textContent)) { mark('same song'); unhush(); if (!c.retry) seek(0); }
      else if (button) { mark('click ' + (button.getAttribute('aria-label') || '').split(' ')[0]); button.click(); }
      else note = 'no encontré el botón de reproducir';
      // Never left silent.
      setTimeout(() => { if (mine === turn) unhush(); }, 3000);
    }
    // Asked again before the page caught up, a second press would undo the first.
    const want = c.pause ? 'pause' : c.play ? 'play' : '';
    if (want && (want === 'pause') === sounding() && !(Date.now() - pressed[want] < 1500)) {
      delete pressed[want === 'pause' ? 'play' : 'pause'];
      pressed[want] = Date.now();
      if (!click('[data-testid="control-button-playpause"]')) note = 'no encontré pausa';
    }
    if (c.like != null) {
      const heart = q('[data-testid="now-playing-widget"] button[aria-checked]');
      if (!heart) note = 'no encontré el like';
      else if ((heart.getAttribute('aria-checked') === 'true') !== c.like) heart.click();
    }
    if (c.volume != null) { level = c.volume; media.forEach(m => { m.volume = level; }); }
    if (c.seek != null) seek(c.seek);
  };
  let second = -1, stamp = 0;
  // The element the song is on: its clock is exact, the page's counter whole seconds and late.
  let main = null;
  function post() {
    if (level != null) media.forEach(m => { if (Math.abs(m.volume - level) > 0.001) m.volume = level; });
    const meta = navigator.mediaSession?.metadata;
    const at = secs('[data-testid="playback-position"]');
    if (at !== second) { second = at; stamp = Date.now(); }
    const like = q('[data-testid="now-playing-widget"] button[aria-checked]');
    // Muted by the page itself, not hushed by Tide: the song's canvas, a clip of a few seconds.
    main = [...media].find(m => !m.paused && !m.loop && (!m.muted || hushed.has(m))) || main;
    window.ipc.postMessage(JSON.stringify({ boot: true, widevine: true, page: {
      signedIn: !q('[data-testid="login-button"]'),
      at: location.pathname,
      ready: !!q('[data-testid="control-button-playpause"], [data-testid="play-button"]'),
      art: [...(meta?.artwork || [])].sort((a, b) => parseInt(b.sizes) - parseInt(a.sizes))[0]?.src || '',
      title: meta?.title || '',
      artist: meta?.artist || '',
      position: at,
      stamp,
      ms: main ? Math.round(main.currentTime * 1000) : null,
      now: Date.now(),
      duration: secs('[data-testid="playback-duration"]'),
      playing: sounding(),
      media: media.size,
      liked: like ? like.getAttribute('aria-checked') === 'true' : null,
      ad: !!q('[data-testid="context-item-info-ad-subtitle"], [data-testid="ad-link"]'),
      note: note || window.tideAdNote || '',
    } }));
  }
  setInterval(post, 100);
})();
"#;

pub fn child_main(profile_dir: PathBuf) {
    if let Err(e) = run(profile_dir) {
        println!("{}", json!({ "error": format!("{e:#}") }));
    }
}

fn run(profile_dir: PathBuf) -> anyhow::Result<()> {
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::platform::run_return::EventLoopExtRunReturn;
    use wry::{WebContext, WebViewBuilder};

    let mut event_loop = EventLoopBuilder::<Option<String>>::with_user_event().build();
    let window = tao::window::WindowBuilder::new()
        .with_title("Tide · Spotify")
        .with_inner_size(tao::dpi::LogicalSize::new(1100.0, 760.0))
        .with_visible(false)
        .build(&event_loop)?;
    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let _ = proxy.send_event(Some(line));
        }
        let _ = proxy.send_event(None);
    });
    let adblock = std::fs::read_to_string(profile_dir.with_file_name("adblock")).is_ok_and(|on| on.trim() == "1");
    let script = format!("window.tideAdblock = {adblock};\n{}\n{SCRIPT}", crate::spotify_adblock::JS);
    // --disable-gpu: the page is never looked at, and its GPU process cost some 100 MB.
    let mut context = WebContext::new(Some(profile_dir));
    let builder = crate::proxy::webview_with(WebViewBuilder::new_with_web_context(&mut context), false, "--disable-background-timer-throttling --disable-renderer-backgrounding --disable-backgrounding-occluded-windows --blink-settings=imagesEnabled=false --disable-gpu")
        .with_initialization_script(script)
        .with_navigation_handler(|url| allowed(&url))
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_ipc_handler(|request| println!("{}", request.body()))
        .with_url("about:blank");
    let builder = if adblock {
        builder.with_request_blocker(|url| {
            let block = crate::spotify_adblock::blocks(url);
            if block {
                println!("{}", json!({ "blocked": url }));
            }
            block
        })
    } else {
        builder
    };
    let webview = crate::login::build_in(builder, &window)?;

    event_loop.run_return(|event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(Some(line)) => {
                let Ok(command) = serde_json::from_str::<Value>(&line) else { return };
                // The saved sign-in, then the player.
                if let Some(sp_dc) = command["cookie"].as_str() {
                    let cookie = wry::cookie::Cookie::build(("sp_dc", sp_dc.to_owned())).domain(".spotify.com").path("/").secure(true).http_only(true).build();
                    if let Err(e) = webview.set_cookie(&cookie).and_then(|_| webview.load_url("https://open.spotify.com/")) {
                        println!("{}", json!({ "error": e.to_string() }));
                    }
                } else if let Some(show) = command["show"].as_bool() {
                    window.set_visible(show);
                } else {
                    let _ = webview.evaluate_script(&format!("window.tide && window.tide({command})"));
                }
            }
            Event::UserEvent(None) => *flow = ControlFlow::Exit,
            // Closing only hides it: the music goes on.
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => window.set_visible(false),
            _ => {}
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{allowed, path};

    #[test]
    fn only_spotify_links_are_opened() {
        let id = "37i9dQZF1DXcBWIGoYBM5M";
        assert_eq!(path(&format!("https://open.spotify.com/intl-es/playlist/{id}?si=x")), Some(format!("/playlist/{id}")));
        assert_eq!(path(&format!("spotify:track:{id}")), Some(format!("/track/{id}")));
        for bad in ["https://evil.com/track/37i9dQZF1DXcBWIGoYBM5M", "https://open.spotify.com/track/../x", "https://open.spotify.com/user/abc", ""] {
            assert_eq!(path(bad), None, "{bad}");
        }
        assert!(allowed("https://open.spotify.com/track/x") && allowed("https://accounts.spotify.com/login"));
        assert!(!allowed("https://spotify.com.evil.com/") && !allowed("http://open.spotify.com/"));
    }
}
