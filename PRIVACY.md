# Privacy

Tide has no accounts of its own and collects nothing about you. It only talks to the services below, and only for the features that need them:

- **YouTube Music and Google** (`music.youtube.com`, `youtube.com`, `youtubei.googleapis.com`, `googlevideo.com`, `googleusercontent.com`, `accounts.google.com`) for browsing, playback, likes, playlists, uploads and sign-in. Your sign-in cookie stays on your PC, in Credential Manager, Keychain or your keyring.
- **SoundCloud** (`soundcloud.com`, `api-v2.soundcloud.com`, `sndcdn.com`), only when you use it, for sign-in, browsing, playback, comments and likes. Your sign-in stays on your PC.
- **Better Lyrics** (`lyrics-api.boidu.dev`) and **BiniLyrics** (`lrc.red`) receive the song's title, artist and length to find synced lyrics.
- **Unison** (`unison.betterlyrics.org`) receives the song's YouTube ID, title, artist, album and length to find synced lyrics, and the lyric lines when you turn on translation or romanization.
- **LRCLIB** (`lrclib.net`) receives the song's title and artist, and for Spotify songs also the album and length, to find lyrics. **NetEase** (`music.163.com`) receives the title and artist too, only if you turn it on as a lyrics source; it's off by default.
- **Google Translate** (`translate.googleapis.com`, `clients5.google.com`) receives lyric lines that Better Lyrics couldn't translate or romanize.
- **SponsorBlock** (`sponsor.ajay.app`) receives the first four characters of a hash of the video's ID, to find non-music parts of music videos to skip. It never sees which video is playing.
- **Last.fm** (`ws.audioscrobbler.com`), only after you connect your Last.fm account, receives the songs you play (title, artist, album and when you played them).
- **ListenBrainz** (`api.listenbrainz.org`), only after you connect your ListenBrainz account, receives the songs you play (title, artist, album, length, YouTube Music link and when you played them).
- **Spotify** (`spotify.com`, `spotifycdn.com`, `scdn.co`), only when you use it, for sign-in, your library, search, playback, likes and playlist changes, which are made in your Spotify account. Tide plays the songs itself, with no web player: it asks Spotify for each song you play, so Spotify can see which ones you request. Songs you play are kept in a cache on your PC (up to 512 MB). You sign in on Spotify's website, in your browser, with a code Tide shows; Tide never sees your password. It is also used by **Transfer from Spotify**, to read the playlists you pick, and with **Animated covers** on and signed in to Spotify, to find the Canvas of songs Apple Music has no clip for (their title and artist are sent). Your Spotify sign-in stays on your PC, encrypted by Windows.
- **Listening Party** server (`party.sfg545.dev`, run by Orchard's author), only while you're in a party, receives the room code, the name you show in the room, the queue, the history (up to 30 songs) and the play state. No audio and no account details go through it.
- **Shazam** (`amp.shazam.com`, run by Apple), only when you use **Recognize song** (experimental), receives a fingerprint of up to 12 seconds of what your computer is playing (the peaks of its sound, which can't be played back), with a random ID and a fixed placeholder location, not yours. The recording itself never leaves your computer. What Shazam names is then looked up on YouTube Music in a signed-out search, and opened as a search in the app, which is signed in like any other search you make.
- **GitHub** (`github.com`, `api.github.com`) to check for and download app updates (you can turn this off in **Settings › About › Updates**), and to download `yt-dlp` when an age-restricted song is played on an account without Premium.
- **Discord**, through the Discord app on your PC, when **Show what I'm playing on Discord** is on.
- **AirPlay speakers on your local network**, only when **Settings › Playback › Find speakers on your network** is on: the app looks for them (mDNS), and the one you pick in Play on receives the music you play, the app's name and your PC's network address. Nothing leaves your local network.

The app itself sends no analytics, telemetry or crash reports.
