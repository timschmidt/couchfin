# Changelog

All notable changes are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## Unreleased

- Hardware-decoded video can go zero-copy to the compositor where the device's session says
  which codecs are safe for it: `COUCHFIN_ZEROCOPY` names mpv's hwdec, and
  `COUCHFIN_ZEROCOPY_CODECS` lists `codec:max-bit-depth` (Anker Nebula: `v4l2request`,
  `h264:8,hevc:10,mpeg2video:8`). Those play with `--vo=dmabuf-wayland`, the rest take mpv.conf's
  hwdec instead of `auto-safe`. On the Nebula this is hardware decoding with the right colours at
  the least CPU (1080p H.264 ~38 % of one core, 4K HEVC ~48 %); before, playback there was
  software (`auto-safe` doesn't include the V4L2 request decoders) and mpv's own GL output
  showed hardware frames with a red cast.
- Screen mirroring: lower and steadier latency. The player probes only 0.05 s (the daemon now
  starts the stream at a key frame with its parameters), selects the sound explicitly (mpv left
  GNOME Network Displays' audio off, and then timed the picture by a clock that started half a
  second late), plays zero-copy where available, and catches up after Wi-Fi stalls: over its
  IPC socket it watches the backlog (newest demuxed time minus the playing position) and plays
  at 1.15x (1.25x past 0.8 s, pitch kept) until it is under 0.2 s. Measured on the Anker
  Nebula from arrival to screen: 0.19 s over USB; over Wi-Fi Direct 0.29 s median, 0.37 s at
  most (was 0.49 s, up to 1.8 s). Software decoding, if it comes to that, uses four slice
  threads.
- Screen mirroring is on the sign-in screen too (next to Wi-Fi): it needs no server or
  network. The player reads the daemon's MPEG-TS from `udp://127.0.0.1` (the daemon unwraps
  the RTP), probes long enough to find the stream when it joins between key frames, asks for
  key frames twice, keeps the hardware decoder through the errors before the first one, and
  has a little audio buffer. Checked on the Anker Nebula: 1080p30 from a test source, hardware
  decoded at ~23 % CPU, no UDP overruns or audio underruns, ended cleanly by the source.
- On the Anker Nebula Capsule II, "auto" conversion asks the server for 720p H.264 only for
  videos above 720p that the S905X can't decode in hardware and its four Cortex-A53 cores
  can't keep up with (AV1, 10-bit H.264, 12-bit HEVC or VP9, RealVideo); H.264, HEVC and VP9
  up to 10-bit, MPEG-2 and VC-1 (WMV3 too) play directly, up to 4K.
- Home → Apps → Screen mirroring, where a Miracast sink daemon runs (`/run/nebula-miracast.sock`,
  the Anker Nebula port's `nebula-miracast`): waits for a phone or computer to connect by
  Wi-Fi Direct (Windows: Win+K; Android: Cast or Smart View), says what to do while waiting,
  and plays the screen with mpv at low latency (RTP/MPEG-TS), asking the source for a key
  frame once the picture is up. Back ends it.
- `COUCHFIN_MPV` sets the mpv binary to run.
- Settings → VPN, where NetworkManager runs: WireGuard tunnels. OK turns the tunnel on or
  off; "Connect before Jellyfin" brings it up when Couchfin starts, before the server is
  contacted. "Add a configuration" serves a one-page form on the local network at an address
  with a random token, shown on screen with a QR code: paste the `.conf` from a phone or
  computer, and it is imported into NetworkManager (`nmcli connection import`, not started
  automatically). The tunnel can be removed again from the same page.
- Settings → Wi-Fi, where NetworkManager manages a Wi-Fi device: lists the networks in range
  (strongest first, saved ones marked), joins saved and open networks with OK, and asks for a
  new network's password with the on-screen keyboard (shown as typed: it's entered key by
  key with the remote). The sign-in screen has a Wi-Fi button too, for a first start without
  a network; joining returns to sign-in and looks for servers on the new network. With no
  network at all, the first start offers Wi-Fi instead of asking for a server address.
- Settings → Projector, on projectors with a light-engine driver in sysfs (the Anker Nebula
  Capsule II's `nebula-mcu`): automatic and manual keystone, automatic focus, focusing with
  ◀ ▶, focus compensation while warming up, picture orientation, colour temperature,
  brightness mode, the HDMI input and the battery level.
- Projector → HDMI input asks first ("Stay here" is the default): the light engine has no
  command to switch back, so coming back restarts the projector: Bluetooth on the remote
  twice (into the projector's own speaker mode and out), or turning it off and on.

## [Unreleased]

## [0.5.0] - 2026-12-04

### Added

- `.deb` packages for `amd64` and `arm64` with every release: Couchfin, the remote helper
  (enabled), an app menu entry and the icon, pulling in mpv. Installs on Debian 12,
  Ubuntu 24.04, Raspberry Pi OS (bookworm) and newer
- Sign in on screen: **Sign in with a password** (user name and password, with an on-screen
  keyboard or a real one) and **Change server** under the Quick Connect code. When no server
  answers on the network, Couchfin asks for its address instead of pointing at the terminal
- Mouse support for PCs and laptops: click a card, row or button to open it, right-click to go
  back, scroll with the wheel. F11 switches between a window and full screen
- Settings → Remote: a drawn remote asks you to press each button once, and buttons that
  reach Couchfin as something else (Select for OK, Android Back, Homepage, Menu, media keys)
  are turned into the keys Couchfin and mpv understand. Needs the new `couchfin-remote`
  helper (contrib/couchfin-remote.service), which changes buttons only while Couchfin is
  open. The playback button choices moved from Playback to this category
- `COUCHFIN_LOG_KEYS=1` prints every key Couchfin receives, to see what a remote sends
- Up next: when an episode's end credits start (or 30 s before the end, without credit
  markers), a card counts down to the next episode, with Play now and Cancel. Settings →
  Playback has switches for the card and for autoplay
- A show remembers the subtitle you switch to while watching (or turning subtitles off) and
  starts its next episodes with it, even when their tracks are in another order
- Hooks: shell commands run when a video starts, when the screensaver starts and when it
  ends (`"hooks"` in the config), for example to wake the TV over HDMI-CEC
- A menu for every title (the Menu key, OK on an episode, or "Show options" on a show's
  page): play or resume, start over, Favourites, mark watched or unwatched, go to the series,
  remove from Continue Watching or from History. Removing a half-watched title forgets its
  resume point on the server; a show's next episode is hidden on this device (Jellyfin can't
  hide Next Up episodes); a title taken off History stays marked as watched
- Favourites: a heart on favourite posters and a Favourites row on Home
- Movie page: cast & crew (OK opens everything with that person), More like this, and a
  Trailer button (trailer files on the server, or YouTube trailers through yt-dlp)
- Library Filter menu: not watched, in progress, watched, favourites, or a genre
- Skip intro / recap / preview / credits from Jellyfin media segments (10.10+, for example
  with the Intro Skipper plugin). During the credits the button plays the next episode
- Control bar timeline: ▲ from the buttons, ◀ ▶ to move (faster while held), OK to jump; shows
  Jellyfin's trickplay preview pictures when the server has them
- Control bar "Aa" panel: subtitle size, height and timing. Size and height are saved
  (`subScale`, `subPos`)
- Server conversion: Jellyfin converts videos the device can't play smoothly to H.264 (HLS).
  On a Raspberry Pi that is RealVideo and AV1 above 720p (10-bit H.264 plays well enough
  without it, and a conversion takes a while to start on a NAS without a GPU). Settings →
  Playback → Server conversion: Automatic, Always, Never. The conversion is stopped when you
  stop watching
- Screensaver: backdrops of random titles with the clock (Settings → Display; off, or after
  5–30 minutes; 10 by default), or a Night clock (Settings → Display → Screensaver style):
  a dim clock and date on black that moves every minute so nothing burns in, dimmer from
  10 pm to 6 am, and needs no server. Settings → Display → Preview screensaver shows it at once (without
  running the screensaver hooks, so the TV isn't put to sleep)
- Second subtitle: Settings → Playback → Second subtitle (on / off). While watching, the
  subtitle menu (▲) lists every track with a Bottom and a Top column: any track can go on
  either line, whatever its language, and each show remembers its pair.
  `secondarySubtitlePrefs` in config.json picks the top line for a show's first episode, as an ordered list
- Profiles (Settings → Account → Profiles, off by default): every sign-in is remembered (each
  as its own device, so they stay signed in), and a profile button on Home opens "Who's
  watching?" to switch between them without signing in again, or add one with Quick Connect.
  A profile can have a 4-digit PIN, asked before anyone switches to it (kept on the TV only)

- Library views: Grid, List (poster, details, description) and Showcase (the focused
  title's backdrop fills the screen with its details, over rows of posters). Switch with the
  View buttons (Up from the top row); the choice is remembered per library and for History
- Image cache on disk (`~/.cache/couchfin/images`, 400 MB cap, least recently used removed
  first). Image URLs carry Jellyfin's image tag, so a changed picture is fetched again
- Posters are requested at 280×420 (was 168×252) so they stay sharp at larger sizes
- Library header: Search button plus Sort ▾ and View ▾ dropdown menus, each sized to its label
- Settings: ◀ ▶ only move between the panels; OK flips On/Off switches or opens a list of
  choices (▲ ▼ to choose, OK to pick, Back to cancel), so browsing can't change a value
- A stronger focus border: a blue halo outside and a white line inside the picture
- The header no longer shows the Jellyfin user name next to the clock (it is in Settings → Account)
- Showcase view is now Netflix-style: banner over the focused title's backdrop, and rows of
  16:9 cards (Continue watching, Newly added, Top rated, Not watched yet, genres, all titles)
- Library sorting (A–Z, newly added, year, rating), remembered per library. A–Z orders
  Chinese by pinyin among Latin titles, then Korean (ㄱ–ㅎ), Japanese kana (あ–わ); digits go
  under #. An A–Z rail (Right at the end of a row) jumps to a letter
- Search inside a library: instant, and matches pinyin / romanised titles and initials
- List view posters are bigger
- Settings → Display → Size (Standard / Large / Extra large) scales text and posters for
  small TVs or far-away couches; library grids and showcase rows fit as many columns as the
  size allows and stretch posters to fill the row
- Pictures on the Apps row: an `icon` per app (file or installed icon name), found
  automatically by app name when unset, with a coloured name tile as the fallback

### Fixed

- A slow server no longer keeps the screen black for up to 20 s after a video, nor holds
  up the player's controls while it starts
- Subtitles going away as a video stops are no longer remembered as "subtitles off"
- mpv's log really holds its warnings now (mpv prints them on standard output, which was
  thrown away)
- With Quick Connect switched off on the server, the sign-in screen no longer asks for a new
  code over and over; it says so and offers the password sign-in
- A remote's single play/pause button now pauses as well as plays (it reaches mpv as
  "Play", which only resumed)
- A video that stops on its own now says why: mpv's warnings and errors go to its log (it
  ran fully silent before), the log moved to `~/.local/state/couchfin/` so a reboot doesn't
  wipe it, the previous video's log is kept as `mpv.log.1`, and Couchfin notes how each
  video ended

## [0.4.0] - 2026-12-02

### Added

- Home screen banner: the focused item's backdrop, title, year, running time, rating, genres
  and description. The backdrop loads once focus rests, so fast scrolling stays smooth
- Movie page: backdrop, poster, details, description; Play / Resume / Start over and
  Mark watched / unwatched

### Changed

- Control bar buttons are icons (drawn as shapes, no font needed); the focused one is named
  underneath

### Fixed

From a code review by Codex:

- The access token no longer appears on mpv's command line (visible to other local users):
  mpv starts idle and gets the stream over its private IPC socket
- mpv's socket, input.conf, control-bar script and log live in a private per-user folder
  (`$XDG_RUNTIME_DIR/couchfin`), not in shared `/tmp`
- `config.json` (it holds the token) is created owner-only
- Changing `--server` forgets the old sign-in instead of sending its token to the new server
- mpv could fire `file-loaded` before Couchfin connected, skipping subtitles and track choice
- A failed IPC write no longer skips the stop report and clean-up
- Slow replies can no longer replace a page you've already left (home, library, series,
  history, search, movie page)
- Crashes: Left from lower search results, OK with no search results, OK on an empty row
- External subtitles are matched by file, not by title (an embedded track can share a title)
- Images that failed to load are retried on the next visit
- The home banner could stay blank after coming back to the home screen
- Movies opened from a library now show their description and genres
- Shows with many seasons: the season list scrolls
- Library grids no longer copy the whole library on every key press
- Continue Watching compares dates as instants (Jellyfin varies the fraction digits)
- Titles with `{` or `\` show correctly in the control bar
- Raspberry Pi mpv settings only apply on a Raspberry Pi under Wayland; other Linux machines
  get mpv's defaults (fixes playback under X11)
- Removed an `INFO` key binding mpv doesn't know (it logged "Unknown key" on every start)
- History page (header button): everything you've played, newest first, marked
  "Today", "Yesterday" or the date

### Changed

- "Continue Watching" now also holds the next episode of each show, ordered by when you last
  watched it, one card per show. The separate "Next Up" row is gone
- Episodes in poster-shaped slots (search, history) show the show's poster

## [0.3.0] - 2026-12-02

### Added

- Control bar during playback (OK or Menu): title, progress, « 10 s, play/pause, 30 s »,
  subtitles, audio, next episode, stop. Hides after 6 seconds unless paused
- Remote buttons during playback are configurable (`playerKeys`, Settings → Playback):
  control bar, subtitle/audio menus, cycle tracks, volume, seek, play/pause, chapters
- Settings page in the style of Kodi: categories on the left, options on the right
- Interface sounds for move, select and back, synthesised in code; on/off and volume in Settings
- "Search" and "Settings" buttons in the home screen header (↑ from the top row)
- Optional "Apps" row on the home screen (`apps` in config.json): launch other programs,
  for example to hand the TV over to Kodi or a YouTube app in a kiosk setup

## [0.2.0] - 2026-12-02

### Added

- Search: on-screen keyboard for the remote, results as you type. Open it with ↑ on the
  top row of the home screen, or by typing a letter on a keyboard
- Subtitle and audio menus during playback (↑ / ↓), using mpv's track menu in a TV-sized font
- The next episode plays by itself after a 10-second countdown; any key stops it
- `COUCHFIN_KEYS` replays key presses at start-up, for scripted UI tests and screenshots

### Changed

- Subtitle names: "study" becomes "Study · 日本語"; numbers are only added when two names clash

## [0.1.0] - 2026-12-02

First public release.

### Added

- Home screen with Continue Watching, Next Up, libraries and the latest items per library
- Library grid and series page (seasons and episodes)
- Resume / start over, and next episode when one ends
- Playback in mpv with per-codec hardware decoding choices for the Raspberry Pi
- Switch subtitles (↑) and audio (↓) while the video plays, with readable track names
- Subtitle and audio preferences from the Jellyfin profile or `config.json`
- Server discovery on the local network, Quick Connect, and `--user` password sign-in
- Progress reporting to Jellyfin

[Unreleased]: https://github.com/chengkangzai/couchfin/compare/v0.5.0...HEAD
[0.5.0]: https://github.com/chengkangzai/couchfin/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/chengkangzai/couchfin/releases/tag/v0.4.0
[0.3.0]: https://github.com/chengkangzai/couchfin/releases/tag/v0.3.0
[0.2.0]: https://github.com/chengkangzai/couchfin/releases/tag/v0.2.0
[0.1.0]: https://github.com/chengkangzai/couchfin/releases/tag/v0.1.0
