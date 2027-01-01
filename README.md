<div align="center">
  <img src="assets/icon/icon.png" alt="Tide logo" width="128">

# Tide

**A native desktop client for YouTube Music, SoundCloud and Spotify.**

[![Latest release](https://img.shields.io/github/v/release/martinesq/Tide-player?display_name=tag&sort=semver&include_prereleases)](https://github.com/martinesq/Tide-player/releases)
[![Platforms](https://img.shields.io/badge/platforms-Windows-informational)](https://github.com/martinesq/Tide-player/releases)

[Download](https://github.com/martinesq/Tide-player/releases) · [Report an issue](https://github.com/martinesq/Tide-player/issues)

<img src="screenshots/home.png" alt="Tide's Home" width="800">
</div>

Tide 5 is written in Rust: one window, with no Electron. WebView2 is used only to sign in to YouTube Music and SoundCloud and to play SoundCloud's protected tracks. Spotify uses no web player: Tide plays it with its own engine. Tide is unofficial and is not affiliated with or endorsed by YouTube, Google, SoundCloud or Spotify.

## Features

* YouTube Music, SoundCloud and Spotify, or all at once in Tide Mix; the song and its queue stay as you go from one to another
* Spotify: your library, search, likes, playlists and synced lyrics
* Best Mix queue sorting and beat-matched smart crossfade, analysed on your computer
* Listening parties, Tide Connect (control from your phone)
* Synced lyrics, SoundCloud comments as the song reaches them
* Ten-band equalizer, Last.fm, ListenBrainz, Discord Rich Presence
* Your own colours and gradients, themes and app icons

## Install

Get `tide-rust-setup-<version>.exe` from [Releases](https://github.com/martinesq/Tide-player/releases). The installer is not signed, so Windows may warn you.

If Tide 4 (Electron) is installed, the installer removes the program and keeps your data. On first launch Tide offers to import your settings, pins and history; sign in again.

## Build

```bash
cargo build --release
```

Copy `assets/models/*.onnx` to `target/release/models/`. The installer is built with Inno Setup: `iscc installer\tide-rust.iss`.

## Credits and licence

* Tide is a fork of [Orchard](https://github.com/sfg5453/orchard) by SFG545, AGPL-3.0-or-later. Code ported from it keeps that licence ([LICENSE-AGPL](LICENSE-AGPL)).
* The native app is built on ytm-rs by grapedjuice, GPL-3.0 ([LICENSE](LICENSE)), and has been modified from it.
* The Spotify engine (`crates/`) comes from [Mystify](https://github.com/Angelydapeely56/Mystify), MIT ([licence](crates/MYSTIFY-LICENSE.txt)), and has been modified from it.
* The data in `crates/tide-core/src/playplay/data` comes from [SpotiRip-Lossless](https://github.com/mcbabel/SpotiRip-Lossless), CC BY-NC-SA 4.0: non-commercial use only ([notice](crates/tide-core/src/playplay/data/NOTICE.md)).
* Modifications Copyright © 2026 martinesq.

This program is distributed without any warranty.

The Electron version is kept in the [`electron`](https://github.com/martinesq/Tide-player/tree/electron) branch.
