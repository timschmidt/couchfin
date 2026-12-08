//! Minimal async Jellyfin client: server discovery, login (Quick Connect or password),
//! browsing, playback info and progress reporting.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

pub const TICKS: f64 = 10_000_000.0; // Jellyfin ticks per second
const CLIENT: &str = "Couchfin";
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub token: String,
    #[serde(default, rename = "userId")]
    pub user_id: String,
    #[serde(default, rename = "userName")]
    pub user_name: String,
    #[serde(default, rename = "deviceId")]
    pub device_id: String,
    /// Ordered subtitle preferences (first match wins). Each entry matches a track's language
    /// (`en`, `zh`, `jpn`…), a word in its title, or a `.tag.` in its file name (`.forced.`).
    /// Empty = use the Jellyfin user's "preferred subtitle language" setting.
    #[serde(default, rename = "subtitlePrefs", skip_serializing_if = "Vec::is_empty")]
    pub subtitle_prefs: Vec<String>,
    /// A second subtitle shown at the top of the picture (for example Japanese over Chinese),
    /// in order of preference; empty = only one subtitle.
    #[serde(default, rename = "secondarySubtitlePrefs", skip_serializing_if = "Vec::is_empty")]
    pub secondary_subtitle_prefs: Vec<String>,
    /// Settings → Playback → Second subtitle. Unset: on when `secondarySubtitlePrefs` is set
    /// (how it was switched on before). Which track goes on top is chosen while watching.
    #[serde(default, rename = "secondSubtitle", skip_serializing_if = "Option::is_none")]
    pub second_subtitle: Option<bool>,
    /// Ordered audio language preferences. Empty = the Jellyfin user's audio language setting.
    #[serde(default, rename = "audioPrefs", skip_serializing_if = "Vec::is_empty")]
    pub audio_prefs: Vec<String>,
    /// Interface sounds (move / select / back).
    #[serde(default = "yes")]
    pub sounds: bool,
    /// Interface sound volume, 0.0–1.0.
    #[serde(default = "default_sound_volume", rename = "soundVolume")]
    pub sound_volume: f32,
    /// What each remote button does during playback.
    #[serde(default, rename = "playerKeys")]
    pub player_keys: PlayerKeys,
    /// Extra apps shown in an "Apps" row on the home screen (for kiosk setups).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<AppLauncher>,
    /// Size of text and pictures (Settings → Display): 1.0, 1.2 or 1.4.
    #[serde(default = "one", rename = "uiScale")]
    pub ui_scale: f32,
    /// How each library is sorted ("name", "added", "year" or "rating"), by library id.
    #[serde(default, rename = "librarySorts", skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub library_sorts: std::collections::BTreeMap<String, String>,
    /// How each library is shown ("grid", "list" or "showcase"), by library id. Chosen with
    /// the View buttons at the top of a library.
    /// "Continue watching" cards removed on this TV: the next episode's id. Jellyfin has no way
    /// to hide a Next Up episode, so this list is kept here; a card comes back when you watch on.
    #[serde(default, rename = "hiddenNextUp", skip_serializing_if = "Vec::is_empty")]
    pub hidden_next_up: Vec<String>,
    /// Everyone who has signed in on this device, for Settings → Account → Switch user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<Account>,
    /// Profiles: a button on Home to switch between saved users (Settings → Account).
    #[serde(default)]
    pub profiles: bool,
    /// "Up next" card during an episode's end credits, counting down to the next episode.
    #[serde(default = "yes", rename = "upNext")]
    pub up_next: bool,
    /// The next episode starts by itself (after the credits countdown, or when one ends).
    #[serde(default = "yes")]
    pub autoplay: bool,
    /// The subtitle chosen during a show's episode, by series id: used for its next episodes.
    #[serde(default, rename = "seriesSubtitles", skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub series_subs: std::collections::BTreeMap<String, SubPick>,
    /// The same for the second (top) subtitle.
    #[serde(default, rename = "seriesTopSubtitles", skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub series_top_subs: std::collections::BTreeMap<String, SubPick>,
    /// Shell commands run on events, for wiring Couchfin to the rest of the box (an HDMI-CEC
    /// script, lights…): "play" (a video starts), "screensaver" (it starts), "wake" (a key
    /// press ends it). Run with `sh -c`, without waiting.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub hooks: std::collections::BTreeMap<String, String>,
    /// Minutes without a key press before the screensaver starts (0 = never).
    #[serde(default = "ten", rename = "screensaverMinutes")]
    pub screensaver_min: u32,
    /// What the screensaver shows: "backdrops" (random titles) or "clock" (a dim night clock).
    #[serde(default = "backdrops", rename = "screensaverStyle")]
    pub screensaver_style: String,
    /// When the server converts a video for this device: "auto" (only what it can't play
    /// smoothly), "always" or "never".
    #[serde(default = "auto", rename = "serverConversion")]
    pub server_conversion: String,
    /// Subtitle size (1.0 = as made) and height (100 = bottom) from the control bar.
    #[serde(default = "one", rename = "subScale")]
    pub sub_scale: f32,
    #[serde(default = "hundred", rename = "subPos")]
    pub sub_pos: i32,
    #[serde(default, rename = "libraryViews", skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub library_views: std::collections::BTreeMap<String, String>,
    /// The WireGuard tunnel (a NetworkManager connection, vpn.rs) Settings → VPN works with.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vpn: String,
    /// Bring `vpn` up before talking to the Jellyfin server.
    #[serde(default, rename = "vpnFirst")]
    pub vpn_first: bool,
}

fn one() -> f32 {
    1.0
}

fn ten() -> u32 {
    10
}
fn auto() -> String {
    "auto".into()
}
fn hundred() -> i32 {
    100
}
fn backdrops() -> String {
    "backdrops".into()
}
fn yes() -> bool {
    true
}
fn default_sound_volume() -> f32 {
    0.3
}

/// Remote buttons during playback → action ids from `player::ACTIONS`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlayerKeys {
    pub up: String,
    pub down: String,
    pub left: String,
    pub right: String,
    pub ok: String,
}

impl Default for PlayerKeys {
    fn default() -> Self {
        PlayerKeys {
            up: "subtitles".into(),
            down: "audio".into(),
            left: "seek-back".into(),
            right: "seek-forward".into(),
            ok: "controls".into(),
        }
    }
}

/// An entry in the home screen's "Apps" row: `command` runs with `sh -c` when chosen.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AppLauncher {
    pub name: String,
    pub command: String,
    /// Picture for the tile: a file path (PNG, JPEG or SVG) or an installed icon name such as
    /// "kodi". Unset means: look for an installed icon named after the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

impl AppLauncher {
    /// The icon file to show for this app, if one can be found.
    pub fn icon_path(&self) -> Option<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if let Some(icon) = self.icon.as_deref().filter(|i| i.contains('/')) {
            let p = match (icon.strip_prefix("~/"), &home) {
                (Some(rest), Some(h)) => h.join(rest),
                _ => PathBuf::from(icon),
            };
            return p.is_file().then_some(p);
        }
        let names: Vec<String> = match self.icon.as_deref() {
            Some(n) => vec![n.to_string()],
            None => vec![self.name.to_lowercase().replace(' ', "-"), self.name.to_lowercase().replace(' ', "")],
        };
        // our own folder first, then the freedesktop icon theme folders, biggest first
        let mut dirs = vec![Config::config_dir().join("couchfin/icons")];
        let mut data_dirs: Vec<PathBuf> = home.iter().map(|h| h.join(".local/share")).collect();
        let xdg = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
        let xdg = if xdg.is_empty() { "/usr/local/share:/usr/share".to_string() } else { xdg };
        data_dirs.extend(xdg.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
        for d in &data_dirs {
            for size in ["scalable", "512x512", "256x256", "192x192", "128x128", "96x96", "64x64", "48x48"] {
                dirs.push(d.join("icons/hicolor").join(size).join("apps"));
            }
        }
        dirs.push(PathBuf::from("/usr/share/pixmaps"));
        for dir in &dirs {
            for n in &names {
                for ext in ["svg", "png", "jpg"] {
                    let p = dir.join(format!("{n}.{ext}"));
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
        None
    }
}

/// A subtitle the viewer chose for a show, remembered so the next episodes use it too. Tracks
/// are recognised by name and language, since their order can change between episodes.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SubPick {
    /// subtitles were turned off
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub off: bool,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub lang: String,
    /// a subtitle file next to the video (not one inside it)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external: bool,
}

/// A saved sign-in on this server.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Account {
    #[serde(rename = "userId")]
    pub user_id: String,
    #[serde(rename = "userName")]
    pub user_name: String,
    pub token: String,
    /// Each user signs in as its own device: Jellyfin ends the earlier sign-in when a new one
    /// arrives from the same device id.
    #[serde(default, rename = "deviceId")]
    pub device_id: String,
    /// Profile lock: a hash of the 4-digit PIN asked before switching to this user (empty =
    /// none). A light lock against the wrong person picking a profile, kept on this device only.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pin: String,
}

impl Account {
    pub fn pin_hash(&self, pin: &str) -> String {
        // FNV-1a over user id + PIN: keeps the PIN itself out of the file
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self.user_id.bytes().chain(pin.bytes()) {
            h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
        }
        format!("{h:016x}")
    }
}

impl Default for Config {
    fn default() -> Self {
        // an empty JSON object gets every serde default
        serde_json::from_str("{}").expect("defaults")
    }
}

impl Config {
    /// Whether a second subtitle can go on top (Settings → Playback → Second subtitle).
    pub fn second_sub_on(&self) -> bool {
        self.second_subtitle.unwrap_or(!self.secondary_subtitle_prefs.is_empty())
    }

    /// Adds (or refreshes) the current sign-in in `accounts`.
    pub fn remember_account(&mut self) {
        if self.token.is_empty() || self.user_id.is_empty() {
            return;
        }
        let a = Account {
            user_id: self.user_id.clone(),
            user_name: self.user_name.clone(),
            token: self.token.clone(),
            device_id: self.device_id.clone(),
            pin: String::new(),
        };
        match self.accounts.iter_mut().find(|x| x.user_id == a.user_id) {
            Some(x) => *x = Account { pin: std::mem::take(&mut x.pin), ..a },
            None => self.accounts.push(a),
        }
    }

    /// Makes a saved account the current one.
    pub fn use_account(&mut self, a: &Account) {
        self.user_id = a.user_id.clone();
        self.user_name = a.user_name.clone();
        self.token = a.token.clone();
        if !a.device_id.is_empty() {
            self.device_id = a.device_id.clone();
        }
    }

    /// A device id for signing in one more user, so the users already signed in stay so.
    pub fn new_device_id(&self) -> String {
        let base = self.device_id.split("~u").next().unwrap_or("couchfin").to_string();
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros());
        format!("{base}~u{:x}", n & 0xff_ffff)
    }

    fn config_dir() -> PathBuf {
        match std::env::var_os("XDG_CONFIG_HOME") {
            Some(d) if !d.is_empty() => PathBuf::from(d),
            _ => PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".config"),
        }
    }
    pub fn path() -> PathBuf {
        Self::config_dir().join("couchfin/config.json")
    }
    pub fn load() -> Config {
        let p = Self::path();
        // one-time migration from the project's pre-release name
        let old = Self::config_dir().join("jellytv/config.json");
        if !p.exists() && old.exists() {
            let _ = std::fs::create_dir_all(p.parent().unwrap());
            let _ = std::fs::copy(&old, &p);
        }
        let mut c: Config = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        if c.device_id.is_empty() {
            c.device_id = format!("couchfin-{}", gethostname::gethostname().to_string_lossy());
        }
        c
    }
    pub fn save(&self) -> Result<()> {
        if cfg!(test) {
            return Ok(()); // tests never touch the real config file
        }
        let p = Self::path();
        std::fs::create_dir_all(p.parent().unwrap())?;
        let tmp = p.with_extension("tmp");
        // the file holds the access token: owner-only, from the moment it exists
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        {
            use std::io::Write;
            let mut f = opts.open(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?; // if tmp already existed
            }
            f.write_all(&serde_json::to_vec_pretty(self)?)?;
        }
        std::fs::rename(tmp, p)?;
        Ok(())
    }
}

/// One tile in the UI, flattened from a Jellyfin item.
#[derive(Clone, Debug, Default)]
pub struct Item {
    pub id: String,
    pub kind: String, // Episode, Series, Movie, Season, CollectionFolder, BoxSet, Folder...
    pub title: String,
    pub subtitle: String,
    pub name: String,
    pub overview: String,
    pub image: String, // URL ("" = none)
    pub progress: f32,
    pub played: bool,
    pub unplayed: i32,
    pub series_id: String,
    pub collection_type: String,
    pub runtime_min: i32,
    pub index: i32,
    /// When this user last played it (RFC 3339), "" if never.
    pub last_played: String,
    /// Large background image URL ("" = none): the item's own, or its show's.
    pub backdrop: String,
    /// "2019 · 1 h 52 min · PG-13 · Drama, Comedy" (whatever is known).
    pub meta: String,
    /// Jellyfin's sort title ("matrix" for "The Matrix"); falls back to the name.
    pub sort_name: String,
    pub year: i32,
    pub rating: f32,
    /// When it was added to the library (RFC 3339).
    pub added: String,
    pub genres: Vec<String>,
    /// A landscape (16:9) picture for wide cards: the item's Thumb, else its backdrop.
    pub thumb: String,
    pub favorite: bool,
    /// how much of a show has been watched, 0–100
    pub played_pct: f32,
}

/// Someone in the cast or crew.
#[derive(Clone, Debug, Default)]
pub struct Person {
    pub id: String,
    pub name: String,
    /// the character played, or the job ("Director")
    pub role: String,
    pub image: String,
}

/// What a movie page shows below its buttons.
#[derive(Clone, Debug, Default)]
pub struct Extras {
    pub people: Vec<Person>,
    pub similar: Vec<Item>,
    /// trailers stored next to the movie (played from the server)
    pub local_trailers: Vec<Item>,
    /// trailers on the web (YouTube): (name, URL)
    pub remote_trailers: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct Shelf {
    pub title: String,
    pub wide: bool,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug)]
pub struct SubTrack {
    pub url: String,
    pub title: String,
    pub lang: String,
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct Playback {
    pub id: String,
    pub media_source_id: String,
    pub url: String,
    pub subs: Vec<SubTrack>,
    pub title: String,
    pub series: String,
    pub resume_sec: f64,
    pub runtime_sec: f64,
    pub video_codec: String,
    pub bit_depth: i64,
    pub subtitle_prefs: Vec<String>,
    /// The subtitle picked in an earlier episode of this show; wins over `subtitle_prefs`.
    pub remembered_sub: Option<SubPick>,
    /// the top subtitle's preferences, for a show's first episode (empty = none)
    pub secondary_prefs: Vec<String>,
    /// a second subtitle can be shown on top (chosen in the player's subtitle picker)
    pub second_sub: bool,
    /// the top subtitle picked in an earlier episode of this show
    pub remembered_top: Option<SubPick>,
    pub audio_prefs: Vec<String>,
    /// Jellyfin user setting: "Default", "Always", "OnlyForced", "None", "Smart".
    pub subtitle_mode: String,
    /// A web video (a YouTube trailer) played through yt-dlp: nothing is reported to Jellyfin.
    pub web: bool,
    /// Intro, recap, credits… as Jellyfin knows them (needs a segment provider on the server,
    /// such as the Intro Skipper plugin); empty if none.
    pub segments: Vec<Segment>,
    /// Seek preview pictures, if the server made them.
    pub trickplay: Option<Trickplay>,
    pub height: i64,
    /// audio tracks: (Jellyfin stream index, language)
    pub audio_streams: Vec<(i64, String)>,
    /// Set when the server is converting the video (HLS); the session to stop afterwards.
    pub play_session_id: String,
}

/// A part of a video that can be skipped.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Segment {
    /// Intro, Recap, Preview, Outro or Commercial
    pub kind: String,
    pub start: f64,
    pub end: f64,
}

/// Jellyfin's seek preview pictures: thumbnails `interval_ms` apart, packed `cols` × `rows` to
/// a JPEG tile.
#[derive(Clone, Debug)]
pub struct Trickplay {
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
    pub count: u32,
    pub interval_ms: u32,
}

impl Playback {
    /// A web video (trailer) by URL.
    pub fn web(title: String, url: String) -> Playback {
        Playback {
            id: String::new(),
            media_source_id: String::new(),
            url,
            subs: vec![],
            title,
            series: String::new(),
            resume_sec: 0.0,
            runtime_sec: 0.0,
            // yt-dlp is asked for H.264 (see player), which the Pi decodes in hardware
            video_codec: "h264".into(),
            bit_depth: 8,
            subtitle_prefs: vec![],
            remembered_sub: None,
            secondary_prefs: vec![],
            second_sub: false,
            remembered_top: None,
            audio_prefs: vec![],
            subtitle_mode: "None".into(),
            web: true,
            segments: vec![],
            trickplay: None,
            height: 1080,
            audio_streams: vec![],
            play_session_id: String::new(),
        }
    }
}

#[derive(Clone)]
pub struct Jellyfin {
    http: reqwest::Client,
    pub cfg: Config,
}

// Image sizes are chosen to match the on-screen card size at 1280x720 so the Pi never
// decodes or scales more pixels than it draws.
// Image sizes asked of the server: big enough for the Extra large size setting, so pictures
// stay sharp at every size. They are cached on disk, so the size costs little after the first view.
pub const WIDE_W: u32 = 400;
pub const WIDE_H: u32 = 225;
pub const POSTER_W: u32 = 280;
pub const POSTER_H: u32 = 420;
pub const BACKDROP_W: u32 = 960;
pub const BACKDROP_H: u32 = 540;

/// Year, running time, age rating and genres, joined with " · ".
pub fn meta_line(v: &Value) -> String {
    let mut parts: Vec<String> = vec![];
    if let Some(y) = i(v, "ProductionYear") {
        parts.push(y.to_string());
    }
    let mins = (i(v, "RunTimeTicks").unwrap_or(0) as f64 / TICKS / 60.0).round() as i64;
    if mins >= 60 {
        parts.push(format!("{} h {:02} min", mins / 60, mins % 60));
    } else if mins > 0 {
        parts.push(format!("{mins} min"));
    }
    let rating = s(v, "OfficialRating");
    if !rating.is_empty() {
        parts.push(rating);
    }
    if let Some(c) = v.get("CommunityRating").and_then(Value::as_f64) {
        parts.push(format!("★ {c:.1}"));
    }
    let genres: Vec<&str> =
        v["Genres"].as_array().map(|g| g.iter().filter_map(Value::as_str).take(3).collect()).unwrap_or_default();
    if !genres.is_empty() {
        parts.push(genres.join(", "));
    }
    parts.join("  ·  ")
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}
fn i(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(Value::as_i64)
}

impl Jellyfin {
    pub fn new(cfg: Config) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .pool_max_idle_per_host(8)
            .build()
            .expect("http client");
        Jellyfin { http, cfg }
    }

    pub fn server(&self) -> &str {
        self.cfg.server.trim_end_matches('/')
    }

    fn auth(&self) -> String {
        let host = gethostname::gethostname().to_string_lossy().to_string();
        let mut h = format!(
            r#"MediaBrowser Client="{CLIENT}", Device="{host}", DeviceId="{}", Version="{VERSION}""#,
            self.cfg.device_id
        );
        if !self.cfg.token.is_empty() {
            h.push_str(&format!(r#", Token="{}""#, self.cfg.token));
        }
        h
    }

    /// Checks there is a Jellyfin server at the configured address; returns its name.
    pub async fn server_name(&self) -> Result<String> {
        let r = self
            .http
            .get(format!("{}/System/Info/Public", self.server()))
            .timeout(std::time::Duration::from_secs(8))
            .send()
            .await
            .context("no answer")?;
        if !r.status().is_success() {
            anyhow::bail!("not a Jellyfin server (HTTP {})", r.status().as_u16());
        }
        let v: Value = r.json().await.context("not a Jellyfin server")?;
        Ok(s(&v, "ServerName"))
    }

    pub async fn get(&self, path: &str, q: &[(&str, &str)]) -> Result<Value> {
        let r = self
            .http
            .get(format!("{}{}", self.server(), path))
            .query(q)
            .header("Authorization", self.auth())
            .send()
            .await
            .with_context(|| format!("GET {path}"))?;
        let st = r.status();
        if !st.is_success() {
            return Err(anyhow!("GET {path}: HTTP {st}"));
        }
        let b = r.bytes().await?;
        Ok(if b.is_empty() { Value::Null } else { serde_json::from_slice(&b)? })
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        let r = self
            .http
            .post(format!("{}{}", self.server(), path))
            .header("Authorization", self.auth())
            .json(&body)
            .send()
            .await
            .with_context(|| format!("POST {path}"))?;
        let st = r.status();
        if !st.is_success() {
            return Err(anyhow!("POST {path}: HTTP {st}"));
        }
        let b = r.bytes().await?;
        Ok(if b.is_empty() { Value::Null } else { serde_json::from_slice(&b)? })
    }

    pub async fn image_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let r = self.http.get(url).send().await?;
        if !r.status().is_success() {
            return Err(anyhow!("image HTTP {}", r.status()));
        }
        Ok(r.bytes().await?.to_vec())
    }

    // ---- auth ---------------------------------------------------------------
    pub async fn logged_in(&self) -> Result<bool> {
        if self.cfg.token.is_empty() || self.cfg.user_id.is_empty() {
            return Ok(false);
        }
        match self.get(&format!("/Users/{}", self.cfg.user_id), &[]).await {
            Ok(_) => Ok(true),
            Err(e) if e.to_string().contains("401") => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Returns (code to show, secret to poll with).
    pub async fn quick_connect_start(&self) -> Result<(String, String)> {
        let d = self.post("/QuickConnect/Initiate", json!({})).await?;
        Ok((s(&d, "Code"), s(&d, "Secret")))
    }

    pub async fn quick_connect_poll(&mut self, secret: &str) -> Result<bool> {
        let d = self.get("/QuickConnect/Connect", &[("secret", secret)]).await?;
        if !d.get("Authenticated").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(false);
        }
        let a = self.post("/Users/AuthenticateWithQuickConnect", json!({ "Secret": secret })).await?;
        self.cfg.token = s(&a, "AccessToken");
        self.cfg.user_id = s(&a["User"], "Id");
        self.cfg.user_name = s(&a["User"], "Name");
        // the caller saves it, once it knows the sign-in is still wanted
        Ok(true)
    }

    /// Username + password login (for headless setup; on the TV, Quick Connect is easier).
    pub async fn login_password(&mut self, user: &str, password: &str) -> Result<()> {
        let a = self.post("/Users/AuthenticateByName", json!({ "Username": user, "Pw": password })).await?;
        self.cfg.token = s(&a, "AccessToken");
        self.cfg.user_id = s(&a["User"], "Id");
        self.cfg.user_name = s(&a["User"], "Name");
        self.cfg.remember_account();
        self.cfg.save()
    }

    /// The Jellyfin user's own playback preferences (Settings → Playback in the web UI).
    async fn user_prefs(&self) -> (Vec<String>, Vec<String>, String) {
        let Ok(u) = self.get(&format!("/Users/{}", self.cfg.user_id), &[]).await else {
            return (vec![], vec![], String::new());
        };
        let c = &u["Configuration"];
        let one = |k: &str| {
            let v = s(c, k);
            if v.is_empty() { vec![] } else { vec![v] }
        };
        (one("SubtitleLanguagePreference"), one("AudioLanguagePreference"), s(c, "SubtitleMode"))
    }

    // ---- browsing -----------------------------------------------------------
    /// `tag` is Jellyfin's version of the image: it changes when the picture does, so a URL
    /// with a tag can be cached for good.
    pub fn image_url(&self, id: &str, kind: &str, w: u32, h: u32, tag: &str) -> String {
        format!(
            "{}/Items/{id}/Images/{kind}?fillWidth={w}&fillHeight={h}&quality=82&format=Jpg&tag={tag}",
            self.server()
        )
    }

    /// The item's own backdrop, else its show's (episodes, seasons).
    fn backdrop_url(&self, v: &Value) -> String {
        let has_own = v["BackdropImageTags"].as_array().is_some_and(|a| !a.is_empty());
        let parent = s(v, "ParentBackdropItemId");
        let first = |k: &str| v[k].as_array().and_then(|a| a.first()).and_then(Value::as_str).unwrap_or("").to_string();
        let (id, tag) = if has_own {
            (s(v, "Id"), first("BackdropImageTags"))
        } else if !parent.is_empty() && v["ParentBackdropImageTags"].as_array().is_some_and(|a| !a.is_empty()) {
            (parent, first("ParentBackdropImageTags"))
        } else {
            return String::new();
        };
        format!(
            "{}/Items/{id}/Images/Backdrop?fillWidth={BACKDROP_W}&fillHeight={BACKDROP_H}&quality=80&format=Jpg&tag={tag}",
            self.server()
        )
    }

    pub fn item(&self, v: &Value, wide: bool) -> Item {
        let kind = s(v, "Type");
        let id = s(v, "Id");
        let tags = &v["ImageTags"];
        let has = |k: &str| tags.get(k).is_some();
        let tag = |k: &str| tags.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let first = |k: &str| v[k].as_array().and_then(|a| a.first()).and_then(Value::as_str).unwrap_or("").to_string();
        let image = if wide {
            if kind == "Episode" && has("Primary") {
                self.image_url(&id, "Primary", WIDE_W, WIDE_H, &tag("Primary"))
            } else if !s(v, "ParentThumbItemId").is_empty() {
                self.image_url(&s(v, "ParentThumbItemId"), "Thumb", WIDE_W, WIDE_H, &s(v, "ParentThumbImageTag"))
            } else if has("Thumb") {
                self.image_url(&id, "Thumb", WIDE_W, WIDE_H, &tag("Thumb"))
            } else if !s(v, "ParentBackdropItemId").is_empty() {
                self.image_url(
                    &s(v, "ParentBackdropItemId"),
                    "Backdrop",
                    WIDE_W,
                    WIDE_H,
                    &first("ParentBackdropImageTags"),
                )
            } else if has("Primary") {
                self.image_url(&id, "Primary", WIDE_W, WIDE_H, &tag("Primary"))
            } else {
                String::new()
            }
        } else if kind == "Episode" && !s(v, "SeriesId").is_empty() && v.get("SeriesPrimaryImageTag").is_some() {
            // a poster-shaped slot: the show's poster reads better than a cropped episode still
            self.image_url(&s(v, "SeriesId"), "Primary", POSTER_W, POSTER_H, &s(v, "SeriesPrimaryImageTag"))
        } else if has("Primary") {
            self.image_url(&id, "Primary", POSTER_W, POSTER_H, &tag("Primary"))
        } else if !s(v, "SeriesId").is_empty() && v.get("SeriesPrimaryImageTag").is_some() {
            self.image_url(&s(v, "SeriesId"), "Primary", POSTER_W, POSTER_H, &s(v, "SeriesPrimaryImageTag"))
        } else {
            String::new()
        };
        let ud = &v["UserData"];
        let run = i(v, "RunTimeTicks").unwrap_or(0) as f64;
        let pos = i(ud, "PlaybackPositionTicks").unwrap_or(0) as f64;
        let name = s(v, "Name");
        let (title, subtitle) = if kind == "Episode" {
            let se = match (i(v, "ParentIndexNumber"), i(v, "IndexNumber")) {
                (Some(a), Some(b)) => format!("S{a}:E{b} "),
                _ => String::new(),
            };
            let series = s(v, "SeriesName");
            (if series.is_empty() { name.clone() } else { series }, format!("{se}{name}"))
        } else {
            let y = i(v, "ProductionYear").map(|y| y.to_string()).unwrap_or_default();
            (name.clone(), y)
        };
        let sort_name = Some(s(v, "SortName")).filter(|x| !x.is_empty()).unwrap_or_else(|| name.clone());
        let thumb = if has("Thumb") {
            self.image_url(&id, "Thumb", WIDE_W, WIDE_H, &tag("Thumb"))
        } else if !first("BackdropImageTags").is_empty() {
            self.image_url(&id, "Backdrop", WIDE_W, WIDE_H, &first("BackdropImageTags"))
        } else {
            String::new()
        };
        let genres = v["Genres"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        Item {
            id,
            kind,
            title,
            subtitle,
            name,
            overview: s(v, "Overview"),
            image,
            progress: if run > 0.0 { (pos / run) as f32 } else { 0.0 },
            played: ud.get("Played").and_then(Value::as_bool).unwrap_or(false),
            unplayed: i(ud, "UnplayedItemCount").unwrap_or(0) as i32,
            series_id: s(v, "SeriesId"),
            collection_type: s(v, "CollectionType"),
            runtime_min: (run / TICKS / 60.0).round() as i32,
            index: i(v, "IndexNumber").unwrap_or(0) as i32,
            last_played: s(ud, "LastPlayedDate"),
            backdrop: self.backdrop_url(v),
            meta: meta_line(v),
            sort_name,
            year: i(v, "ProductionYear").unwrap_or(0) as i32,
            rating: v.get("CommunityRating").and_then(Value::as_f64).unwrap_or(0.0) as f32,
            added: s(v, "DateCreated"),
            genres,
            thumb,
            favorite: ud.get("IsFavorite").and_then(Value::as_bool).unwrap_or(false),
            played_pct: ud.get("PlayedPercentage").and_then(Value::as_f64).unwrap_or(0.0) as f32,
        }
    }

    fn items(&self, d: &Value, wide: bool) -> Vec<Item> {
        let arr = d.get("Items").unwrap_or(d);
        arr.as_array().map(|a| a.iter().map(|v| self.item(v, wide)).collect()).unwrap_or_default()
    }

    pub async fn home(&self) -> Result<Vec<Shelf>> {
        let uid = self.cfg.user_id.clone();
        let fields = "PrimaryImageAspectRatio,Overview,Genres";
        let q_resume = [("userId", uid.as_str()), ("limit", "24"), ("mediaTypes", "Video"), ("fields", fields)];
        let q_next = [("userId", uid.as_str()), ("limit", "24"), ("fields", fields), ("enableResumable", "false")];
        let q_views = [("userId", uid.as_str())];
        let q_hist = [
            ("userId", uid.as_str()),
            ("recursive", "true"),
            ("includeItemTypes", "Episode,Movie"),
            ("sortBy", "DatePlayed"),
            ("sortOrder", "Descending"),
            ("limit", "60"),
        ];
        let (resume, nextup, views, hist, favs) = tokio::try_join!(
            self.get("/UserItems/Resume", &q_resume),
            self.get("/Shows/NextUp", &q_next),
            self.get("/UserViews", &q_views),
            self.get("/Items", &q_hist),
            self.favourites(),
        )?;
        let mut shelves = vec![];
        let mut next = self.items(&nextup, true);
        next.retain(|n| !self.cfg.hidden_next_up.contains(&n.id));
        let cont = continue_watching(self.items(&resume, true), next, &self.items(&hist, true));
        if !cont.is_empty() {
            shelves.push(Shelf { title: CONTINUE.into(), wide: true, items: cont });
        }
        if !favs.is_empty() {
            shelves.push(Shelf { title: FAVOURITES.into(), wide: false, items: favs });
        }
        let views_v = self.items(&views, true);
        // "Latest in <library>" shelves, fetched concurrently.
        let latest = futures_join_all(
            views_v.iter().filter(|v| v.collection_type == "tvshows" || v.collection_type == "movies").map(|v| {
                let this = self.clone();
                let (vid, vname, uid) = (v.id.clone(), v.title.clone(), uid.clone());
                async move {
                    let d = this
                        .get(
                            "/Items/Latest",
                            &[("userId", &uid), ("parentId", &vid), ("limit", "20"), ("fields", "Overview,Genres")],
                        )
                        .await?;
                    Ok::<_, anyhow::Error>(Shelf {
                        title: format!("Latest in {vname}"),
                        wide: false,
                        items: this.items(&d, false),
                    })
                }
            }),
        )
        .await;
        if !views_v.is_empty() {
            shelves.push(Shelf { title: "Libraries".into(), wide: true, items: views_v });
        }
        let mut apps: Vec<Item> = Vec::new();
        if crate::mirror::available() {
            // built in where a mirroring service runs (the Anker Nebula port's nebula-miracast)
            apps.push(Item {
                id: "mirror".into(),
                kind: "Mirror".into(),
                title: "Screen mirroring".into(),
                overview: "Show a phone's or computer's screen here (Miracast: Cast on Windows with Win+K, \
                           Cast or Smart View on Android)."
                    .into(),
                ..Default::default()
            });
        }
        apps.extend(self.cfg.apps.iter().enumerate().map(|(n, a)| Item {
            id: n.to_string(),
            kind: "App".into(),
            title: a.name.clone(),
            image: a.icon_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            ..Default::default()
        }));
        if !apps.is_empty() {
            shelves.push(Shelf { title: "Apps".into(), wide: true, items: apps });
        }
        for l in latest.into_iter().flatten() {
            if !l.items.is_empty() {
                shelves.push(l);
            }
        }
        Ok(shelves)
    }

    /// Movies, shows and episodes marked as favourites, newest first.
    pub async fn favourites(&self) -> Result<Vec<Item>> {
        let uid = self.cfg.user_id.clone();
        let d = self
            .get(
                "/Items",
                &[
                    ("userId", uid.as_str()),
                    ("recursive", "true"),
                    ("filters", "IsFavorite"),
                    ("includeItemTypes", "Movie,Series,Episode,BoxSet"),
                    ("sortBy", "DateCreated"),
                    ("sortOrder", "Descending"),
                    ("limit", "40"),
                    ("fields", "Overview,Genres"),
                ],
            )
            .await?;
        Ok(self.items(&d, false))
    }

    /// Random movies and shows that have a backdrop, for the screensaver.
    pub async fn random_backdrops(&self, n: usize) -> Result<Vec<Item>> {
        let uid = self.cfg.user_id.clone();
        let limit = n.to_string();
        let d = self
            .get(
                "/Items",
                &[
                    ("userId", uid.as_str()),
                    ("recursive", "true"),
                    ("includeItemTypes", "Movie,Series"),
                    ("imageTypes", "Backdrop"),
                    ("sortBy", "Random"),
                    ("limit", &limit),
                ],
            )
            .await?;
        Ok(self.items(&d, false).into_iter().filter(|i| !i.backdrop.is_empty()).collect())
    }

    /// Everything this user has played, most recent first.
    pub async fn history(&self) -> Result<Vec<Item>> {
        let uid = self.cfg.user_id.clone();
        let d = self
            .get(
                "/Items",
                &[
                    ("userId", uid.as_str()),
                    ("recursive", "true"),
                    ("includeItemTypes", "Episode,Movie"),
                    ("sortBy", "DatePlayed"),
                    ("sortOrder", "Descending"),
                    ("limit", "200"),
                    ("fields", "Overview,Genres"),
                ],
            )
            .await?;
        Ok(self.items(&d, false).into_iter().filter(|i| was_played(&i.last_played)).collect())
    }

    pub async fn library(&self, view: &Item) -> Result<Vec<Item>> {
        let uid = self.cfg.user_id.clone();
        let types = match view.collection_type.as_str() {
            "tvshows" => Some("Series"),
            "movies" => Some("Movie"),
            _ => None,
        };
        let d = match types {
            Some(t) => {
                self.get(
                    "/Items",
                    &[
                        ("userId", &uid),
                        ("parentId", &view.id),
                        ("recursive", "true"),
                        ("includeItemTypes", t),
                        ("sortBy", "SortName"),
                        ("sortOrder", "Ascending"),
                        ("limit", "5000"),
                        // RecursiveItemCount also makes Jellyfin fill in a show's PlayedPercentage
                        ("fields", "Overview,Genres,SortName,DateCreated,RecursiveItemCount"),
                    ],
                )
                .await?
            }
            None => {
                self.get(
                    "/Items",
                    &[
                        ("userId", &uid),
                        ("parentId", &view.id),
                        ("sortBy", "SortName"),
                        ("fields", "Overview,Genres,SortName,DateCreated"),
                    ],
                )
                .await?
            }
        };
        Ok(self.items(&d, false))
    }

    pub async fn series(&self, series_id: &str) -> Result<(Item, Vec<Item>)> {
        let uid = self.cfg.user_id.clone();
        let (p_info, p_seasons) = (format!("/Items/{series_id}"), format!("/Shows/{series_id}/Seasons"));
        let q = [("userId", uid.as_str())];
        let (info, seasons) = tokio::try_join!(self.get(&p_info, &q), self.get(&p_seasons, &q))?;
        Ok((self.item(&info, false), self.items(&seasons, false)))
    }

    pub async fn episodes(&self, series_id: &str, season_id: &str) -> Result<Vec<Item>> {
        let uid = self.cfg.user_id.clone();
        let d = self
            .get(
                &format!("/Shows/{series_id}/Episodes"),
                &[("userId", &uid), ("seasonId", season_id), ("fields", "Overview")],
            )
            .await?;
        Ok(self.items(&d, true))
    }

    /// Movies, shows and episodes whose name matches `term`.
    pub async fn search(&self, term: &str) -> Result<Vec<Item>> {
        let uid = self.cfg.user_id.clone();
        let d = self
            .get(
                "/Items",
                &[
                    ("userId", uid.as_str()),
                    ("searchTerm", term),
                    ("recursive", "true"),
                    ("includeItemTypes", "Movie,Series,Episode"),
                    ("limit", "40"),
                    ("fields", "Overview,Genres"),
                ],
            )
            .await?;
        Ok(self.items(&d, false))
    }

    pub async fn set_favorite(&self, id: &str, fav: bool) -> Result<()> {
        let url = format!("{}/UserFavoriteItems/{id}?userId={}", self.server(), self.cfg.user_id);
        let r = if fav { self.http.post(url) } else { self.http.delete(url) };
        let st = r.header("Authorization", self.auth()).send().await?.status();
        if !st.is_success() {
            return Err(anyhow!("favourite: HTTP {st}"));
        }
        Ok(())
    }

    /// Changes this user's data for an item (resume point, last played date…). Fields left out
    /// stay as they are.
    pub async fn set_user_data(&self, id: &str, data: Value) -> Result<()> {
        self.post(&format!("/UserItems/{id}/UserData?userId={}", self.cfg.user_id), data).await?;
        Ok(())
    }

    /// Takes an item off "Continue watching": forgets where you stopped (the watched flag stays).
    pub async fn clear_resume(&self, id: &str) -> Result<()> {
        self.set_user_data(id, json!({ "PlaybackPositionTicks": 0 })).await
    }

    /// Takes an item off History while keeping it watched. Jellyfin can't clear the date, so it
    /// is set to the earliest date there is, which Couchfin treats as "never".
    pub async fn forget_played_date(&self, id: &str) -> Result<()> {
        self.set_user_data(id, json!({ "LastPlayedDate": NEVER })).await
    }

    /// Marks an item watched or unwatched.
    pub async fn set_played(&self, id: &str, played: bool) -> Result<()> {
        let path = format!("/UserPlayedItems/{id}?userId={}", self.cfg.user_id);
        let r = if played {
            self.http.post(format!("{}{path}", self.server()))
        } else {
            self.http.delete(format!("{}{path}", self.server()))
        };
        let st = r.header("Authorization", self.auth()).send().await?.status();
        if !st.is_success() {
            return Err(anyhow!("mark played: HTTP {st}"));
        }
        Ok(())
    }

    pub async fn get_item(&self, id: &str) -> Result<Item> {
        let uid = self.cfg.user_id.clone();
        let d = self.get(&format!("/Items/{id}"), &[("userId", &uid), ("fields", "Overview,Genres")]).await?;
        Ok(self.item(&d, true))
    }

    /// Cast, similar titles and trailers for a title's page.
    pub async fn extras(&self, id: &str) -> Result<Extras> {
        let uid = self.cfg.user_id.clone();
        let (p_item, p_similar, p_local) =
            (format!("/Items/{id}"), format!("/Items/{id}/Similar"), format!("/Items/{id}/LocalTrailers"));
        let q_user = [("userId", uid.as_str())];
        let q_similar = [("userId", uid.as_str()), ("limit", "16"), ("fields", "Overview,Genres")];
        let (full, similar, local) =
            tokio::join!(self.get(&p_item, &q_user), self.get(&p_similar, &q_similar), self.get(&p_local, &q_user));
        let full = full?;
        let people = full["People"]
            .as_array()
            .map(|a| {
                a.iter()
                    .take(24)
                    .map(|p| {
                        let kind = s(p, "Type");
                        let role = s(p, "Role");
                        let tag = s(p, "PrimaryImageTag");
                        Person {
                            id: s(p, "Id"),
                            name: s(p, "Name"),
                            role: if !role.is_empty() && kind == "Actor" { role } else { kind },
                            image: if tag.is_empty() {
                                String::new()
                            } else {
                                self.image_url(&s(p, "Id"), "Primary", 200, 300, &tag)
                            },
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let remote_trailers = full["RemoteTrailers"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| (s(t, "Name"), s(t, "Url")))
                    .filter(|(_, u)| u.starts_with("https://"))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // "Trailer" before "TV spot" and "Featurette"
        let mut remote_trailers = remote_trailers;
        remote_trailers.sort_by_key(|(n, _)| !n.to_lowercase().contains("trailer"));
        Ok(Extras {
            people,
            similar: similar.map(|d| self.items(&d, false)).unwrap_or_default(),
            local_trailers: local.map(|d| self.items(&d, false)).unwrap_or_default(),
            remote_trailers,
        })
    }

    /// Everything in the library with this person in it, newest first.
    pub async fn person_items(&self, person_id: &str) -> Result<Vec<Item>> {
        let uid = self.cfg.user_id.clone();
        let d = self
            .get(
                "/Items",
                &[
                    ("userId", uid.as_str()),
                    ("personIds", person_id),
                    ("recursive", "true"),
                    ("includeItemTypes", "Movie,Series"),
                    ("sortBy", "ProductionYear,SortName"),
                    ("sortOrder", "Descending"),
                    ("fields", "Overview,Genres,SortName,DateCreated"),
                ],
            )
            .await?;
        Ok(self.items(&d, false))
    }

    pub async fn next_episode(&self, id: &str) -> Result<Option<Item>> {
        let uid = self.cfg.user_id.clone();
        let it = self.get(&format!("/Items/{id}"), &[("userId", &uid)]).await?;
        if s(&it, "Type") != "Episode" {
            return Ok(None);
        }
        let d = self
            .get(
                &format!("/Shows/{}/Episodes", s(&it, "SeriesId")),
                &[("userId", &uid), ("startItemId", id), ("limit", "2")],
            )
            .await?;
        Ok(self.items(&d, true).into_iter().nth(1))
    }

    // ---- playback -----------------------------------------------------------
    pub async fn playback(&self, id: &str) -> Result<Playback> {
        let uid = self.cfg.user_id.clone();
        let p_item = format!("/Items/{id}");
        let q = [("userId", uid.as_str()), ("fields", "MediaSources,MediaStreams,Trickplay")];
        let p_seg = format!("/MediaSegments/{id}");
        let (it, (user_subs, user_audio, subtitle_mode), seg) =
            tokio::join!(self.get(&p_item, &q), self.user_prefs(), self.get(&p_seg, &[]));
        let it = it?;
        // servers before 10.10 have no segments: that is not an error
        let segments = seg
            .ok()
            .and_then(|d| d["Items"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .map(|g| Segment {
                kind: s(g, "Type"),
                start: i(g, "StartTicks").unwrap_or(0) as f64 / TICKS,
                end: i(g, "EndTicks").unwrap_or(0) as f64 / TICKS,
            })
            .filter(|g| g.end - g.start >= 1.0 && g.kind != "Unknown")
            .collect();
        let ms = it["MediaSources"].get(0).ok_or_else(|| anyhow!("no media source"))?;
        let msid = s(ms, "Id");
        let container = {
            let c = s(ms, "Container");
            if c.is_empty() { "mkv".to_string() } else { c.split(',').next().unwrap().to_string() }
        };
        let tok = &self.cfg.token;
        let url =
            format!("{}/Videos/{id}/stream.{container}?static=true&mediaSourceId={msid}&api_key={tok}", self.server());
        let mut subs = vec![];
        let mut video_codec = String::new();
        let mut bit_depth = 8;
        let mut height = 0;
        let mut audio_streams = vec![];
        for st in ms["MediaStreams"].as_array().cloned().unwrap_or_default() {
            match s(&st, "Type").as_str() {
                "Video" if video_codec.is_empty() => {
                    video_codec = s(&st, "Codec").to_lowercase();
                    bit_depth = i(&st, "BitDepth").unwrap_or(8);
                    height = i(&st, "Height").unwrap_or(0);
                }
                "Audio" => audio_streams.push((i(&st, "Index").unwrap_or(0), s(&st, "Language"))),
                "Subtitle" if st.get("IsExternal").and_then(Value::as_bool).unwrap_or(false) => {
                    let idx = i(&st, "Index").unwrap_or(0);
                    let codec = s(&st, "Codec").to_lowercase();
                    let codec = if codec.is_empty() { "srt".into() } else { codec };
                    subs.push(SubTrack {
                        url: format!(
                            "{}/Videos/{id}/{msid}/Subtitles/{idx}/0/Stream.{codec}?api_key={tok}",
                            self.server()
                        ),
                        title: s(&st, "Title"),
                        lang: s(&st, "Language"),
                        path: s(&st, "Path"),
                    });
                }
                _ => {}
            }
        }
        let ud = &it["UserData"];
        let trickplay = trickplay_info(&it["Trickplay"], &msid);
        Ok(Playback {
            id: id.to_string(),
            media_source_id: msid,
            url,
            subs,
            title: s(&it, "Name"),
            series: s(&it, "SeriesName"),
            resume_sec: i(ud, "PlaybackPositionTicks").unwrap_or(0) as f64 / TICKS,
            runtime_sec: i(&it, "RunTimeTicks").unwrap_or(0) as f64 / TICKS,
            video_codec,
            bit_depth,
            remembered_sub: None,
            subtitle_prefs: if self.cfg.subtitle_prefs.is_empty() {
                user_subs
            } else {
                self.cfg.subtitle_prefs.clone()
            },
            secondary_prefs: self.cfg.secondary_subtitle_prefs.clone(),
            second_sub: self.cfg.second_sub_on(),
            remembered_top: None,
            audio_prefs: if self.cfg.audio_prefs.is_empty() { user_audio } else { self.cfg.audio_prefs.clone() },
            web: false,
            subtitle_mode,
            segments,
            trickplay,
            height,
            audio_streams,
            play_session_id: String::new(),
        })
    }

    /// Asks the server to convert the video to H.264 (HLS, at most `max_height` lines) and
    /// points `p` at the converted stream. Text subtitles stay separate files, so they can
    /// still be switched while playing.
    pub async fn convert(&self, p: &mut Playback, max_height: i64) -> Result<()> {
        let uid = self.cfg.user_id.clone();
        // the audio track the viewer prefers: only one goes through the conversion
        let audio = p
            .audio_prefs
            .iter()
            .find_map(|want| {
                p.audio_streams.iter().find(|(_, l)| crate::player::lang_key(l) == crate::player::lang_key(want))
            })
            .map(|a| a.0);
        let text_subs: Vec<Value> = ["srt", "subrip", "ass", "ssa", "vtt", "webvtt"]
            .iter()
            .map(|f| json!({ "Format": f, "Method": "External" }))
            .collect();
        let body = json!({
            "UserId": uid,
            "MediaSourceId": p.media_source_id,
            "MaxStreamingBitrate": 12_000_000,
            "AudioStreamIndex": audio,
            // no subtitle burned into the picture: text subtitles come as files, switchable in mpv
            "SubtitleStreamIndex": -1,
            "EnableDirectPlay": false,
            "EnableDirectStream": false,
            "EnableTranscoding": true,
            "AllowVideoStreamCopy": false,
            "AllowAudioStreamCopy": true,
            "DeviceProfile": {
                "Name": "Couchfin",
                "MaxStreamingBitrate": 12_000_000,
                "DirectPlayProfiles": [],
                "TranscodingProfiles": [{
                    "Container": "ts", "Type": "Video", "VideoCodec": "h264",
                    "AudioCodec": "aac,ac3,mp3", "Protocol": "hls", "Context": "Streaming",
                    "MaxAudioChannels": "6", "BreakOnNonKeyFrames": false
                }],
                "SubtitleProfiles": text_subs,
            },
        });
        let d = self.post(&format!("/Items/{}/PlaybackInfo?userId={uid}", p.id), body).await?;
        let ms = d["MediaSources"].get(0).ok_or_else(|| anyhow!("no media source"))?;
        let url = s(ms, "TranscodingUrl");
        if url.is_empty() {
            return Err(anyhow!("the server can't convert this video"));
        }
        let tok = &self.cfg.token;
        let mut full = format!("{}{url}&MaxHeight={max_height}", self.server());
        if !url.contains("ApiKey=") && !url.contains("api_key=") {
            full.push_str(&format!("&api_key={tok}"));
        }
        // subtitles inside the file now come as separate files too
        for st in ms["MediaStreams"].as_array().cloned().unwrap_or_default() {
            let delivery = s(&st, "DeliveryUrl");
            let is_file = st.get("IsExternal").and_then(Value::as_bool).unwrap_or(false);
            if s(&st, "Type") == "Subtitle"
                && s(&st, "DeliveryMethod") == "External"
                && !is_file
                && !delivery.is_empty()
            {
                let sep = if delivery.contains('?') { '&' } else { '?' };
                p.subs.push(SubTrack {
                    url: format!("{}{delivery}{sep}api_key={tok}", self.server()),
                    title: s(&st, "Title"),
                    lang: s(&st, "Language"),
                    path: String::new(),
                });
            }
        }
        p.url = full;
        p.play_session_id = s(&d, "PlaySessionId");
        // what mpv will now get
        p.video_codec = "h264".into();
        p.bit_depth = 8;
        p.height = p.height.min(max_height);
        Ok(())
    }

    /// Tells the server to stop converting (it would otherwise keep going for a while).
    pub async fn stop_conversion(&self, p: &Playback) {
        if p.play_session_id.is_empty() {
            return;
        }
        let url = format!(
            "{}/Videos/ActiveEncodings?deviceId={}&playSessionId={}",
            self.server(),
            self.cfg.device_id,
            p.play_session_id
        );
        if let Err(e) = self.http.delete(url).header("Authorization", self.auth()).send().await {
            eprintln!("stop conversion: {e:#}");
        }
    }

    /// One JPEG tile of seek preview pictures.
    pub async fn trickplay_tile(&self, p: &Playback, t: &Trickplay, tile: u32) -> Result<Vec<u8>> {
        let url = format!(
            "{}/Videos/{}/Trickplay/{}/{tile}.jpg?mediaSourceId={}",
            self.server(),
            p.id,
            t.width,
            p.media_source_id
        );
        let r = self.http.get(url).header("Authorization", self.auth()).send().await?;
        if !r.status().is_success() {
            return Err(anyhow!("trickplay tile: HTTP {}", r.status()));
        }
        Ok(r.bytes().await?.to_vec())
    }

    pub async fn report(&self, kind: &str, p: &Playback, pos_sec: f64, paused: bool) {
        if p.web {
            return;
        }
        let path = match kind {
            "start" => "/Sessions/Playing",
            "progress" => "/Sessions/Playing/Progress",
            _ => "/Sessions/Playing/Stopped",
        };
        let body = json!({
            "ItemId": p.id, "MediaSourceId": p.media_source_id,
            "PositionTicks": (pos_sec * TICKS) as i64, "IsPaused": paused,
            "PlayMethod": if p.play_session_id.is_empty() { "DirectPlay" } else { "Transcode" },
            "PlaySessionId": p.play_session_id, "CanSeek": true,
        });
        if let Err(e) = self.post(path, body).await {
            eprintln!("report {kind}: {e:#}"); // best effort: never break playback over it
        }
    }
}

/// The trickplay set closest to 320 px wide (Jellyfin's default size) for a media source.
fn trickplay_info(t: &Value, msid: &str) -> Option<Trickplay> {
    let sets = t.get(msid).or_else(|| t.as_object()?.values().next())?.as_object()?;
    let (_, v) = sets.iter().min_by_key(|(w, _)| (w.parse::<i64>().unwrap_or(0) - 320).abs())?;
    let n = |k: &str| i(v, k).unwrap_or(0) as u32;
    let info = Trickplay {
        width: n("Width"),
        height: n("Height"),
        cols: n("TileWidth"),
        rows: n("TileHeight"),
        count: n("ThumbnailCount"),
        interval_ms: n("Interval"),
    };
    (info.width > 0 && info.height > 0 && info.cols > 0 && info.rows > 0 && info.interval_ms > 0).then_some(info)
}

pub const CONTINUE: &str = "Continue Watching";
pub const FAVOURITES: &str = "Favourites";
const NEVER: &str = "0001-01-01T00:00:00Z";

/// A LastPlayedDate that means the item was played ("" and year 1 mean it wasn't, or that it
/// was taken off History).
pub fn was_played(date: &str) -> bool {
    !date.is_empty() && !date.starts_with("0001-")
}

/// One "Continue Watching" row: episodes and movies in progress plus the next episode of each
/// show, ordered by when you last watched that show, one card per show.
pub fn continue_watching(resume: Vec<Item>, next_up: Vec<Item>, history: &[Item]) -> Vec<Item> {
    use std::collections::{HashMap, HashSet};
    // Jellyfin's timestamps vary in fractional precision, so compare instants, not strings
    let when = |t: &str| chrono::DateTime::parse_from_rfc3339(t).map(|d| d.timestamp_micros()).unwrap_or(i64::MIN);
    let mut show_last: HashMap<&str, i64> = HashMap::new();
    for h in history.iter().filter(|h| was_played(&h.last_played)) {
        let key = if h.series_id.is_empty() { h.id.as_str() } else { h.series_id.as_str() };
        let t = when(&h.last_played);
        let e = show_last.entry(key).or_insert(t);
        *e = (*e).max(t);
    }
    // (when, is_resume, item)
    let mut all: Vec<(i64, bool, Item)> = vec![];
    for r in resume {
        all.push((when(&r.last_played), true, r));
    }
    for n in next_up {
        let t = show_last.get(n.series_id.as_str()).copied().unwrap_or(i64::MIN);
        all.push((t, false, n));
    }
    all.sort_by_key(|(t, resume, _)| std::cmp::Reverse((*t, *resume)));
    let mut seen = HashSet::new();
    all.into_iter()
        .filter(|(_, _, it)| seen.insert(if it.series_id.is_empty() { it.id.clone() } else { it.series_id.clone() }))
        .map(|(_, _, it)| it)
        .collect()
}

/// A Jellyfin server found on the local network.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub name: String,
    pub address: String,
}

/// Parses a reply to Jellyfin's UDP discovery probe.
pub fn parse_discovery(reply: &[u8]) -> Option<Found> {
    let v: Value = serde_json::from_slice(reply).ok()?;
    let address = s(&v, "Address").trim_end_matches('/').to_string();
    if address.is_empty() {
        return None;
    }
    Some(Found { name: s(&v, "Name"), address })
}

/// Broadcasts Jellyfin's discovery probe (UDP 7359) and collects replies for `wait`.
pub async fn discover(wait: std::time::Duration) -> Vec<Found> {
    let mut found: Vec<Found> = vec![];
    let Ok(sock) = tokio::net::UdpSocket::bind("0.0.0.0:0").await else { return found };
    if sock.set_broadcast(true).is_err()
        || sock.send_to(b"Who is JellyfinServer?", "255.255.255.255:7359").await.is_err()
    {
        return found;
    }
    let deadline = tokio::time::Instant::now() + wait;
    let mut buf = [0u8; 2048];
    while let Ok(Ok((n, _))) = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await {
        if let Some(f) = parse_discovery(&buf[..n])
            && !found.contains(&f)
        {
            found.push(f);
        }
    }
    found
}

/// Tiny join_all so we don't pull in the `futures` crate for one call.
async fn futures_join_all<F, T>(futs: impl IntoIterator<Item = F>) -> Vec<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handles: Vec<_> = futs.into_iter().map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(v) = h.await {
            out.push(v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn pin_survives_a_new_sign_in() {
        let mut c = Config { user_id: "u1".into(), user_name: "CK".into(), token: "t1".into(), ..Default::default() };
        c.remember_account();
        let hash = c.accounts[0].pin_hash("1234");
        c.accounts[0].pin = hash.clone();
        assert_ne!(hash, c.accounts[0].pin_hash("1235"));
        c.token = "t2".into(); // signed in again
        c.remember_account();
        assert_eq!(c.accounts.len(), 1);
        assert_eq!(c.accounts[0].token, "t2");
        assert_eq!(c.accounts[0].pin, hash);
    }

    use super::*;
    fn it(id: &str, series: &str, last: &str) -> Item {
        Item { id: id.into(), series_id: series.into(), last_played: last.into(), ..Default::default() }
    }

    #[test]
    fn next_episode_follows_the_show_you_just_watched() {
        // Just finished E9 of show A (no longer resumable): its next episode leads the row,
        // ahead of an older in-progress episode of show B.
        let history = [it("a9", "A", "2026-12-02T03:30:00Z"), it("b2", "B", "2026-12-01T10:00:00Z")];
        let resume = vec![it("b2", "B", "2026-12-01T10:00:00Z")];
        let next = vec![it("a10", "A", ""), it("c1", "C", "")];
        let ids: Vec<String> = continue_watching(resume, next, &history).into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["a10", "b2", "c1"]);
    }

    #[test]
    fn timestamps_compare_as_instants_not_text() {
        // as text "…00.1Z" > "…00.11Z", but 0.1 s is earlier than 0.11 s
        let history = [it("a1", "A", "2026-12-02T03:30:00.1Z"), it("b1", "B", "2026-12-02T03:30:00.11Z")];
        let next = vec![it("a2", "A", ""), it("b2", "B", "")];
        let ids: Vec<String> = continue_watching(vec![], next, &history).into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["b2", "a2"]);
    }

    #[test]
    fn one_card_per_show_prefers_the_resume_point() {
        let history = [it("a3", "A", "2026-12-02T03:30:00Z")];
        let resume = vec![it("a3", "A", "2026-12-02T03:30:00Z")];
        let next = vec![it("a4", "A", "")];
        let ids: Vec<String> = continue_watching(resume, next, &history).into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["a3"]);
    }

    #[test]
    fn trickplay_picks_the_set_nearest_320_px() {
        let t = json!({ "ms1": {
            "160": { "Width": 160, "Height": 90, "TileWidth": 10, "TileHeight": 10, "ThumbnailCount": 50, "Interval": 10000 },
            "320": { "Width": 320, "Height": 180, "TileWidth": 10, "TileHeight": 10, "ThumbnailCount": 50, "Interval": 10000 }
        }});
        let info = trickplay_info(&t, "ms1").unwrap();
        assert_eq!((info.width, info.height, info.count, info.interval_ms), (320, 180, 50, 10000));
        assert!(trickplay_info(&json!({}), "ms1").is_none());
        assert!(trickplay_info(&Value::Null, "ms1").is_none());
    }

    #[test]
    fn meta_line_joins_what_is_known() {
        let v = serde_json::json!({"ProductionYear": 2019, "RunTimeTicks": 67_200_000_000i64, "OfficialRating": "PG-13",
            "CommunityRating": 7.84, "Genres": ["Drama", "Comedy", "Romance", "Music"]});
        assert_eq!(meta_line(&v), "2019  ·  1 h 52 min  ·  PG-13  ·  ★ 7.8  ·  Drama, Comedy, Romance");
        assert_eq!(meta_line(&serde_json::json!({"RunTimeTicks": 14_400_000_000i64})), "24 min");
    }

    #[test]
    fn discovery_reply_parses() {
        let r = br#"{"Address":"http://10.0.0.5:8096/","Id":"abc","Name":"Living room","EndpointAddress":null}"#;
        assert_eq!(
            parse_discovery(r),
            Some(Found { name: "Living room".into(), address: "http://10.0.0.5:8096".into() })
        );
        assert_eq!(parse_discovery(b"garbage"), None);
    }
}
