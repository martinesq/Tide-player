/*
 * Copyright (C) 2026 SFG545
 *
 * This file is part of Orchard.
 *
 * Orchard is free software: you can redistribute it and/or modify it under the
 * terms of the GNU Affero General Public License as published by the Free
 * Software Foundation, either version 3 of the License, or (at your option) any
 * later version.
 *
 * Orchard is distributed in the hope that it will be useful, but WITHOUT ANY
 * WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A
 * PARTICULAR PURPOSE. See the GNU Affero General Public License for more
 * details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with Orchard. If not, see <https://www.gnu.org/licenses/>.
 */

const socket = io({ transports: ['websocket'] });
const qs = new URLSearchParams(location.search), token = qs.get('token') || '';
const appUrl = 'orchard-connect://pair?server=' + encodeURIComponent(location.origin) + '&token=' + encodeURIComponent(token);
const state = { approved: false, browserPairing: !token || qs.get('browser') === '1', latest: null };
const els = {
  browserPair: document.getElementById('browser-pair'),
  openApp: document.getElementById('open-app'),
  artwork: document.getElementById('artwork'),
  status: document.getElementById('status'),
  title: document.getElementById('title'),
  artist: document.getElementById('artist'),
  play: document.getElementById('play'),
  seek: document.getElementById('seek'),
  elapsed: document.getElementById('elapsed'),
  duration: document.getElementById('duration'),
  volume: document.getElementById('volume'),
  lyrics: document.getElementById('lyrics'),
  queue: document.getElementById('queue'),
  results: document.getElementById('results'),
  search: document.getElementById('search'),
  searchForm: document.getElementById('search-form')
};

els.openApp.href = appUrl;
els.openApp.hidden = !token;
els.browserPair.hidden = !token;
els.openApp.parentElement.hidden = !token;

function deviceName() {
  const platform = navigator.userAgentData?.platform || navigator.platform || 'Phone';
  return 'Phone - ' + platform;
}

function fmt(seconds) {
  const value = Math.max(0, Math.floor(Number(seconds) || 0));
  return Math.floor(value / 60) + ':' + String(value % 60).padStart(2, '0');
}

function send(type, value) {
  if (!state.approved) return;
  socket.emit('connect:command', { type, value });
}

function activeLyric(lines = [], currentTime = 0) {
  let index = -1;
  lines.forEach((line, lineIndex) => {
    if (typeof line.startTime === 'number' && line.startTime <= currentTime + 0.12) index = lineIndex;
  });
  return index;
}

function renderLyrics(snapshot) {
  const lyrics = snapshot.lyrics || {};
  const lines = Array.isArray(lyrics.lines) ? lyrics.lines.slice(0, 80) : [];
  const active = lyrics.mode === 'synced' ? activeLyric(lines, snapshot.playback?.currentTime) : -1;
  els.lyrics.innerHTML = '';
  if (!lines.length) {
    els.lyrics.innerHTML = '<p class="meta">No Lyrics :/</p>';
    return;
  }
  lines.slice(Math.max(0, active - 3), active >= 0 ? active + 7 : 10).forEach((line, offset) => {
    const row = document.createElement('p');
    row.className = 'lyric-line' + (active >= 0 && Math.max(0, active - 3) + offset === active ? ' active' : '');
    row.textContent = line.text || '';
    els.lyrics.appendChild(row);
  });
}

function renderQueue(queue = []) {
  els.queue.innerHTML = '';
  if (!queue.length) {
    els.queue.innerHTML = '<p class="meta">Queue is empty.</p>';
    return;
  }
  queue.slice(0, 20).forEach((track, index) => {
    const row = document.createElement('div');
    row.className = 'queue-row';
    row.innerHTML = '<div class="item-copy"><strong></strong><span></span></div><div class="row-actions"><button type="button" data-action="play">Play</button><button type="button" data-action="remove">Remove</button></div>';
    row.querySelector('strong').textContent = track.title || 'Untitled';
    row.querySelector('span').textContent = track.artist || track.subtitle || '';
    row.querySelector('[data-action="play"]').addEventListener('click', () => send('play-queue-index', index));
    row.querySelector('[data-action="remove"]').addEventListener('click', () => send('remove-queue-index', index));
    els.queue.appendChild(row);
  });
}

function renderState(snapshot) {
  state.latest = snapshot;
  const track = snapshot.track || {};
  const playback = snapshot.playback || {};
  els.title.textContent = track.title || 'Nothing playing';
  els.artist.textContent = track.artist || 'Open Tide on your desktop.';
  els.artwork.src = track.artwork || '';
  els.artwork.style.visibility = track.artwork ? 'visible' : 'hidden';
  els.play.textContent = playback.isPlaying ? 'Pause' : 'Play';
  els.seek.max = Math.max(1, Math.floor(playback.duration || 1));
  els.seek.value = Math.max(0, Math.floor(playback.currentTime || 0));
  els.elapsed.textContent = fmt(playback.currentTime);
  els.duration.textContent = fmt(playback.duration);
  els.volume.value = Math.max(0, Math.min(1, Number(playback.volume) || 0));
  renderLyrics(snapshot);
  renderQueue(snapshot.queue || []);
}

function renderResults(items = []) {
  els.results.innerHTML = '';
  if (!items.length) {
    els.results.innerHTML = '<p class="meta">No songs found.</p>';
    return;
  }
  items.slice(0, 12).forEach((track) => {
    const row = document.createElement('div');
    row.className = 'result-row';
    row.innerHTML = '<div class="item-copy"><strong></strong><span></span></div><button type="button">Play</button>';
    row.querySelector('strong').textContent = track.title || 'Untitled';
    row.querySelector('span').textContent = track.artist || track.subtitle || '';
    row.querySelector('button').addEventListener('click', () => send('play-track', track));
    els.results.appendChild(row);
  });
}

function readReply(response = {}) {
  return response.data || response;
}

function requestPairing() {
  const deviceToken = localStorage.getItem('orchard-connect-token') || '';
  // Reaching this page without a token means the address was typed or copied
  // without the ?token= part, which is not the same thing as an expired link.
  if (!token && !deviceToken) {
    els.status.textContent = 'This device is not paired. Scan the QR code in Tide, or copy the camera link from Settings - it must include the token.';
    return;
  }

  els.status.textContent = 'Waiting for desktop approval';
  socket.emit('connect:hello', { token, deviceToken, name: deviceName() }, (response = {}) => {
    const payload = readReply(response);
    if (payload.status === 'approved') {
      state.approved = true;
      els.status.textContent = 'Connected';
      renderState(payload.state || {});
    } else if (payload.status === 'expired') {
      els.status.textContent = token
        ? 'Pairing link expired. Refresh the QR code in Tide.'
        : 'This device is no longer paired. Scan a new QR code in Tide.';
    } else if (payload.status === 'pending') {
      els.status.textContent = 'Approve this device in Tide.';
    }
  });
}

socket.on('connect', () => {
  if (state.browserPairing) requestPairing();
  else els.status.textContent = 'Open Tide Connect to pair.';
});

socket.on('connect:approved', ({ deviceToken, state: snapshot }) => {
  localStorage.setItem('orchard-connect-token', deviceToken);
  state.approved = true;
  els.status.textContent = 'Connected';
  renderState(snapshot || {});
});

socket.on('connect:state', renderState);
socket.on('connect:rejected', () => { els.status.textContent = 'Pairing rejected'; });
socket.on('connect:revoked', () => {
  localStorage.removeItem('orchard-connect-token');
  state.approved = false;
  els.status.textContent = 'Access revoked';
});
socket.on('connect:search-results', ({ results = [] } = {}) => renderResults(results));
socket.on('disconnect', () => {
  state.approved = false;
  els.status.textContent = 'Disconnected';
});

els.play.addEventListener('click', () => send('play-pause'));
els.browserPair.addEventListener('click', () => {
  state.browserPairing = true;
  requestPairing();
});
document.querySelector('[data-command="previous"]').addEventListener('click', () => send('previous'));
document.querySelector('[data-command="next"]').addEventListener('click', () => send('next'));
els.volume.addEventListener('input', () => send('volume', Number(els.volume.value)));
els.seek.addEventListener('change', () => send('seek', Number(els.seek.value)));
els.searchForm.addEventListener('submit', (event) => {
  event.preventDefault();
  const query = els.search.value.trim();
  if (!query || !state.approved) return;
  els.results.innerHTML = '<p class="meta">Searching...</p>';
  socket.emit('connect:search', { query, requestId: String(Date.now()) });
});
