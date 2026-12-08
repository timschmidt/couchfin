# Everything Couchfin does

- Home screen: Continue Watching, Next Up, Favourites, your libraries, and the latest items
  in each library
- **A menu for every title** (the Menu key, OK on an episode, or "Show options" on a show's
  page): play or resume, add to Favourites, mark watched or unwatched, go to the series, and
  remove it from Continue Watching or History
- Libraries in three views, remembered per library: **Grid** (posters), **List** (poster,
  details and description) or **Showcase**, laid out like Netflix: the focused title's
  backdrop and details fill the top, over rows of landscape cards (Continue watching, Newly
  added, Top rated, Not watched yet, one row per genre, then everything). Press Up from the
  top row for the Search button and the Filter ▾, Sort ▾ and View ▾ menus
- Filter a library to what you haven't watched, what's in progress, what you have watched,
  your favourites, or one genre
- Sort each library A–Z, by date added, year or rating. A–Z works across scripts the way phone
  contact lists do: Chinese titles sort by pinyin among the Latin ones (北京 under B), Korean
  titles follow in 가나다 order under ㄱ–ㅎ, Japanese kana under あ–わ, digits under #.
  Press Right at the end of a row for the A–Z rail and jump straight to a letter
- Posters and backdrops are kept on disk (`~/.cache/couchfin/images`, up to 400 MB), so
  pages fill in at once after a restart; a picture is downloaded again only when it changes
  on the server
- Search inside a library (the Search button, or just start typing on a library page). It
  matches romanised titles too: "zmlx" finds 咱们裸熊, "sarang" finds 사랑
- A series page with seasons and episodes
- A movie page with cast & crew (open someone to see everything they're in), "More like this",
  and the trailer (a trailer file on the server, or YouTube through
  [yt-dlp](https://github.com/yt-dlp/yt-dlp) when it is installed)
- Resume or start over
- Watch progress is reported to Jellyfin, so it stays in sync with your other devices
- **Subtitles you can switch while the video plays**: press ↑ for a large on-screen menu
  (↓ for audio). External subtitle files get readable names (`中文`, `English · SDH`,
  `Study · 日本語`) instead of file names
- **Up next**: when the end credits start, a card counts down to the next episode (Play now,
  or Cancel to watch the credits); both the card and autoplay can be switched off
- **Each show remembers its subtitle**: switch once during an episode, and the next episodes
  start with the same one
- **A control bar** on OK during playback: play/pause, seek, subtitles, audio, next episode.
  Press ▲ for the timeline: move with ◀ ▶ (faster while held) and OK jumps there, with a
  preview picture of each moment when the server has made them (Jellyfin "trickplay" images)
- **Skip intro / Skip credits**: a button appears during intros, recaps and credits, and OK
  skips them (during the credits it plays the next episode). Needs a server that knows where
  they are, such as one with the [Intro Skipper](https://github.com/intro-skipper/intro-skipper) plugin
- **Subtitle size, height and timing** from the control bar's **Aa** button; size and height
  are kept for the next video
- **Two subtitles at once** (optional, Settings → Playback → Second subtitle): while watching,
  the subtitle menu (▲) lists every track with a **Bottom** and a **Top** column, so any track
  can go on either line — Simplified over Traditional Chinese, Japanese over English, two
  tracks in the same language. Each show remembers its pair
- **Server conversion**: videos the device can't play smoothly by itself are converted to
  H.264 by Jellyfin.
  Only RealVideo and AV1 above 720p are converted automatically on a Raspberry Pi; choose
  Always or Never in Settings → Playback
- **Screensaver**: a slideshow of backdrops with the clock after a few idle minutes, or a
  dim **night clock** that drifts around a black screen
- **Profiles** (opt-in): everyone who signs in is remembered; a profile button on Home
  switches between them without signing in again, and a profile can be locked with a PIN
- **Search** with an on-screen keyboard built for the remote (or just type on a keyboard)
- **Settings** page in the style of Kodi: remote buttons during playback, sounds, size and account. ▲ ▼ move,
  ◀ ▶ switch between the category and option panels, OK flips a switch or opens a list of
  choices, so moving around never changes a setting by accident
- **Soft interface sounds** when you move, select and go back (generated in code; can be
  turned off)
- **Next episode plays by itself** after a 10-second countdown; any key stops it
- Picks subtitle and audio tracks from your Jellyfin language settings or your own ordered list
- Finds Jellyfin servers on your network by itself; sign in with Quick Connect (no typing),
  or with a user name and password on screen (on-screen keyboard or a real one). When no
  server answers, it asks for the address
- **Remote setup** (Settings → Remote): a drawn remote asks for each button once, so remotes
  that send odd keys (Select, Android Back, Homepage, media keys) work; needs the
  `couchfin-remote` helper (included in the `.deb`)
- **Mouse and keyboard** for a PC or laptop: click any card, row or button, right-click to go
  back, scroll with the wheel, F11 for full screen
- Chooses the best mpv video path for each codec on the Raspberry Pi (see
  [docs/raspberry-pi.md](raspberry-pi.md))
- **Wi-Fi** (Settings → Wi-Fi, where NetworkManager runs): networks in range, saved ones
  join with OK, a new one asks for its password on the on-screen keyboard
- **WireGuard VPN** (Settings → VPN, where NetworkManager runs): add a tunnel by pasting its
  `.conf` on a phone or computer (a page on the local network, shown with a QR code), turn it
  on or off, and optionally connect it before Jellyfin when Couchfin starts
- **Screen mirroring** (Home → Apps, where a Miracast sink daemon runs, such as the Anker Nebula
  port's `nebula-miracast`): a Windows PC (Win+K) or an Android phone (Cast, Smart View) shows
  its screen by Wi-Fi Direct, played by mpv with the device's hardware decoder; Back ends it
- `COUCHFIN_MPV` chooses the mpv binary (a build with the platform's hardware decoders, say)
