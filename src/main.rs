//! Couchfin — remote-first Jellyfin front-end (Slint UI + external mpv).
//!
//! Threading model: Slint owns the main thread and all `!Send` models. Network + JPEG
//! decoding run on a tokio runtime; results hop back with `slint::invoke_from_event_loop`
//! and are applied to the single `App` stored in a thread-local.

#![allow(clippy::needless_range_loop)] // windowed models index parallel collections by position

mod api;
mod collate;
mod imgcache;
mod mirror;
mod player;
mod projector;
mod remote;
mod signin;
mod sound;
mod vpn;
mod wifi;

use api::{Item, Jellyfin, Shelf as ApiShelf};
use slint::{Image, Model, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Semaphore;

slint::include_modules!();

// ----- layout constants (must match ui/app.slint) -----------------------------------------
const SCREEN_W: f32 = 1280.0;
const MARGIN: f32 = 48.0;
const GAP: f32 = 18.0;

/// Settings → Display → Size. Text and pictures are multiplied by it; the number of
/// columns follows from how many fit across the 1280-wide screen.
static SCALE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3f80_0000); // 1.0
fn sc() -> f32 {
    f32::from_bits(SCALE.load(std::sync::atomic::Ordering::Relaxed))
}
fn set_scale(s: f32) {
    SCALE.store(s.clamp(0.8, 2.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
}
/// Sizes chosen in Settings: (label, factor).
/// Settings → Display → Screensaver: (label, minutes; 0 = off).
const SAVER_MINS: [(&str, u32); 5] =
    [("Off", 0), ("After 5 minutes", 5), ("After 10 minutes", 10), ("After 20 minutes", 20), ("After 30 minutes", 30)];
/// Settings → Display → Screensaver style: (config value, label).
const SAVER_STYLES: [(&str, &str); 2] = [("backdrops", "Backdrops"), ("clock", "Night clock")];

/// Where the night clock sits at its `step`-th move, as a fraction of the room left around it
/// (0 = against the left/top edge, 1 = against the right/bottom): never right at an edge (TVs
/// often crop a little), and never in one place for long (nothing burns in).
fn clock_spot(step: usize) -> (f32, f32) {
    let h = (step as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let a = ((h >> 20) % 1000) as f32 / 999.0;
    let b = ((h >> 40) % 1000) as f32 / 999.0;
    (0.08 + 0.84 * a, 0.08 + 0.84 * b)
}

/// The night clock is dimmer late at night.
fn clock_dim(hour: u32) -> f32 {
    if !(6..22).contains(&hour) { 0.35 } else { 0.6 }
}

/// Settings → Playback → Server conversion: (config value, label).
const CONVERSIONS: [(&str, &str); 3] = [("auto", "Automatic"), ("always", "Always"), ("never", "Never")];
const SIZES: [(&str, f32); 3] = [("Standard", 1.0), ("Large", 1.2), ("Extra large", 1.4)];
/// Interface sound volumes: (label, level).
const VOLUMES: [(&str, f32); 3] = [("Quiet", 0.15), ("Medium", 0.3), ("Loud", 0.6)];

fn wide_w() -> f32 {
    288.0 * sc()
}
fn poster_w() -> f32 {
    168.0 * sc()
}
fn label_h() -> f32 {
    46.0 * sc()
}
/// home rows keep posters a little smaller than the grid, so a whole row fits under the banner
fn home_poster_w() -> f32 {
    poster_w().min(200.0)
}
fn shelf_h(wide: bool) -> f32 {
    (if wide { 162.0 * sc() } else { home_poster_w() * 1.5 }) + label_h() + 44.0 * sc() + 12.0
}
/// how many cards of `card_w` (plus `gap`) fit in `width`
fn fit(width: f32, card_w: f32, gap: f32) -> usize {
    (((width + gap) / (card_w + gap)).floor() as usize).max(1)
}
fn grid_cols() -> usize {
    fit(SCREEN_W - 2.0 * MARGIN, poster_w(), GAP + 8.0)
}
/// grid posters widen to fill the row exactly
fn grid_poster_w() -> f32 {
    (SCREEN_W - 2.0 * MARGIN + GAP + 8.0) / grid_cols() as f32 - (GAP + 8.0)
}
fn grid_row_h() -> f32 {
    grid_poster_w() * 1.5 + label_h() + 24.0
}
fn list_row_h() -> f32 {
    196.0 * sc() + 10.0
}
/// Showcase cards are landscape (16:9), like Netflix's
fn show_card_w() -> f32 {
    240.0 * sc()
}
fn show_row_h() -> f32 {
    34.0 * sc() + show_card_w() * 9.0 / 16.0 + label_h() + 16.0
}
fn res_cols() -> usize {
    fit(SCREEN_W - 492.0 - 8.0, poster_w(), GAP)
}
fn res_row_h() -> f32 {
    252.0 * sc() + label_h() + 24.0
}
fn ep_row_h() -> f32 {
    150.0 * sc() + 8.0
}

/// How a library is sorted. Chosen per library with the Sort button in its header.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sort {
    /// A–Z across scripts (see collate.rs); the only order with a letter rail
    Name,
    Added,
    Year,
    Rating,
}

impl Sort {
    const ALL: [Sort; 4] = [Sort::Name, Sort::Added, Sort::Year, Sort::Rating];

    fn id(self) -> &'static str {
        match self {
            Sort::Name => "name",
            Sort::Added => "added",
            Sort::Year => "year",
            Sort::Rating => "rating",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Sort::Name => "A–Z",
            Sort::Added => "Newly added",
            Sort::Year => "Year",
            Sort::Rating => "Rating",
        }
    }

    fn from_id(s: &str) -> Sort {
        Sort::ALL.into_iter().find(|v| v.id() == s).unwrap_or(Sort::Name)
    }
}

/// Sorts a library and returns its letter index: (letter, first position) for A–Z order.
fn sort_items(items: &mut [Item], sort: Sort) -> Vec<(String, usize)> {
    match sort {
        Sort::Name => {
            items.sort_by_cached_key(|it| {
                let k = collate::sort_key(&it.sort_name);
                (k.section, k.key, it.year)
            });
            let mut letters: Vec<(String, usize)> = vec![];
            for (i, it) in items.iter().enumerate() {
                let l = collate::sort_key(&it.sort_name).letter;
                if letters.last().is_none_or(|x| x.0 != l) {
                    letters.push((l, i));
                }
            }
            return letters;
        }
        Sort::Added => items.sort_by(|a, b| b.added.cmp(&a.added)),
        Sort::Year => items.sort_by(|a, b| b.year.cmp(&a.year).then_with(|| a.sort_name.cmp(&b.sort_name))),
        Sort::Rating => items.sort_by(|a, b| b.rating.total_cmp(&a.rating).then_with(|| b.year.cmp(&a.year))),
    }
    vec![]
}

/// A Showcase row, Netflix style: "Newly added", "Top rated", one per genre, then everything.
#[derive(Clone, Debug)]
struct ShowRow {
    title: String,
    /// positions in the library's items
    idx: Vec<usize>,
    /// focused card
    col: usize,
}

fn build_rows(items: &[Item], sort: Sort, history: bool) -> Vec<ShowRow> {
    let row = |title: &str, idx: Vec<usize>| ShowRow { title: title.into(), idx, col: 0 };
    let all: Vec<usize> = (0..items.len()).collect();
    if history {
        return vec![row("Recently watched", all)];
    }
    let mut rows = vec![];
    let going: Vec<usize> =
        all.iter().copied().filter(|&i| items[i].progress > 0.01 && items[i].progress < 0.99).collect();
    if !going.is_empty() {
        rows.push(row("Continue watching", going));
    }
    let mut by = |title: &str, key: &dyn Fn(&Item) -> (bool, String)| {
        let mut v: Vec<usize> = all.iter().copied().filter(|&i| key(&items[i]).0).collect();
        v.sort_by_cached_key(|&i| std::cmp::Reverse(key(&items[i]).1));
        v.truncate(24);
        if v.len() >= 3 {
            rows.push(row(title, v));
        }
    };
    by("Newly added", &|it| (!it.added.is_empty(), it.added.clone()));
    by("Top rated", &|it| (it.rating > 0.0, format!("{:06.2}", it.rating)));
    let unwatched = |it: &Item| !it.played && (it.kind != "Series" || it.unplayed > 0);
    by("Not watched yet", &|it| (unwatched(it), it.added.clone()));
    // genres, most common first; each row newest first
    let mut count: std::collections::HashMap<&str, usize> = Default::default();
    for it in items {
        for g in &it.genres {
            *count.entry(g.as_str()).or_default() += 1;
        }
    }
    let mut genres: Vec<(&str, usize)> = count.into_iter().filter(|g| g.1 >= 3).collect();
    genres.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    for (g, _) in genres.into_iter().take(10) {
        let mut v: Vec<usize> = all.iter().copied().filter(|&i| items[i].genres.iter().any(|x| x == g)).collect();
        v.sort_by_key(|&i| std::cmp::Reverse(items[i].year));
        v.truncate(30);
        rows.push(row(g, v));
    }
    rows.push(row(&format!("All titles · {}", sort.label()), all));
    rows
}

/// A library page's Filter choices: (id, label). Genres come from the library itself, most
/// common first.
fn filter_options(all: &[Item]) -> Vec<(String, String)> {
    let mut o: Vec<(String, String)> = [
        ("all", "All"),
        ("unwatched", "Not watched"),
        ("progress", "In progress"),
        ("watched", "Watched"),
        ("favorites", "Favourites"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    let mut count: std::collections::HashMap<&str, usize> = Default::default();
    for it in all {
        for g in &it.genres {
            *count.entry(g.as_str()).or_default() += 1;
        }
    }
    let mut genres: Vec<(&str, usize)> = count.into_iter().collect();
    genres.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    o.extend(genres.into_iter().take(30).map(|(g, _)| (format!("g:{g}"), g.to_string())));
    o
}

/// Whether a title is shown under the filter `id`.
fn passes(it: &Item, id: &str) -> bool {
    let in_progress = it.progress > 0.01 && it.progress < 0.95;
    match id {
        "unwatched" => !it.played && (it.kind != "Series" || it.unplayed > 0),
        "watched" => it.played,
        // a show counts as in progress once some of it has been watched
        "progress" => in_progress || (it.kind == "Series" && it.played_pct > 0.0 && it.played_pct < 100.0),
        "favorites" => it.favorite,
        g => g.strip_prefix("g:").is_none_or(|g| it.genres.iter().any(|x| x == g)),
    }
}

/// What a library page shows under filter `id`, from everything loaded: (titles, filter in
/// force). When nothing matches any more, the filter is dropped rather than leave an empty page.
fn refilter(all: &[Item], id: &str) -> (Vec<Item>, String) {
    let shown: Vec<Item> = all.iter().filter(|it| passes(it, id)).cloned().collect();
    if shown.is_empty() { (all.to_vec(), "all".into()) } else { (shown, id.into()) }
}

/// Where the remote is on a library page.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Zone {
    Items,
    /// header buttons: 0 Search, 1 Filter, 2 Sort, 3 View
    Bar(usize),
    /// a header dropdown open: (1 Filter / 2 Sort / 3 View, highlighted option)
    Menu(usize, usize),
    /// the A–Z rail, on this letter
    Rail(usize),
}

/// A library page's search: looks through the library already loaded, so it is instant and can
/// match romanised text ("bj" finds 北京).
#[derive(Clone, Debug)]
struct Scope {
    title: String,
    items: Vec<Item>,
}

/// How a library page is laid out. Chosen per library with the View buttons in its header.
#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    /// rows of posters
    Grid,
    /// one item per row: poster, details and description
    List,
    /// the focused item's backdrop fills the screen, with its details and rows of posters
    Showcase,
}

impl View {
    const ALL: [View; 3] = [View::Grid, View::List, View::Showcase];

    fn id(self) -> &'static str {
        match self {
            View::Grid => "grid",
            View::List => "list",
            View::Showcase => "showcase",
        }
    }

    fn label(self) -> &'static str {
        match self {
            View::Grid => "Grid",
            View::List => "List",
            View::Showcase => "Showcase",
        }
    }

    fn from_id(s: &str) -> View {
        View::ALL.into_iter().find(|v| v.id() == s).unwrap_or(View::Grid)
    }

    fn cols(self) -> usize {
        match self {
            View::Grid => grid_cols(),
            // Showcase moves through rows of its own (see ShowRow)
            View::List | View::Showcase => 1,
        }
    }
}
const KB_COLS: usize = 6;
const SEARCH_KEYS: &[&str] = &[
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w",
    "x", "y", "z", "1", "2", "3", "4", "5", "6", "7", "8", "9", "0", "space", "del", "clear",
];

static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static IMG_SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
/// Mirror of `App::search_seq` readable from tokio tasks (for search debouncing).
static SEARCH_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(test)]
thread_local!(static HOOKS_RUN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) });

/// mirrors `App::login_gen` for the Quick Connect poll, which runs off the UI thread
static LOGIN_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app(f: impl FnOnce(&mut App)) {
    APP.with(|a| {
        if let Some(app) = a.borrow_mut().as_mut() {
            f(app)
        }
    });
}

/// Run `fut` on tokio, then `then(app, result)` back on the UI thread.
/// The app's state around a window: models wired to the UI, nothing loaded yet. Shared by
/// `main` and the tests (which use Slint's headless testing backend).
fn new_app(ui: &AppWindow, cfg: api::Config, fullscreen: bool) -> App {
    let shelves_model = Rc::new(VecModel::<Shelf>::default());
    let grid_model = Rc::new(VecModel::<Card>::default());
    let ep_model = Rc::new(VecModel::<Card>::default());
    let season_model = Rc::new(VecModel::<Card>::default());
    let search_model = Rc::new(VecModel::<Card>::default());
    ui.set_search_results(ModelRc::from(search_model.clone()));
    ui.set_shelves(ModelRc::from(shelves_model.clone()));
    let show_rows_model = Rc::new(VecModel::<Shelf>::default());
    ui.set_show_rows(ModelRc::from(show_rows_model.clone()));
    ui.set_grid_items(ModelRc::from(grid_model.clone()));
    ui.set_episodes(ModelRc::from(ep_model.clone()));
    ui.set_seasons(ModelRc::from(season_model.clone()));
    let cfg_sounds = (cfg.sounds, cfg.sound_volume);
    App {
        ui: ui.clone_strong(),
        api: Jellyfin::new(cfg),
        epoch: 0,
        stack: vec![],
        page: Page::Home,
        shelves: vec![],
        shelf_cols: vec![],
        focus_row: 0,
        shelf_models: vec![],
        shelves_model,
        show_models: vec![],
        settings_pick: 0,
        show_rows_model,
        grid_model,
        grid_window: (usize::MAX, 0),
        ep_model,
        ep_window: (usize::MAX, 0),
        season_model,
        images: HashMap::new(),
        inflight: HashMap::new(),
        chooser: None,
        playing: false,
        fullscreen,
        search_model,
        search_seq: 0,
        header_focus: None,
        status_timer: slint::Timer::default(),
        countdown_timer: slint::Timer::default(),
        sounds: sound::Sounds::new(cfg_sounds.0, cfg_sounds.1),
        nav_gen: 0,
        hero_url: String::new(),
        hero_shown: false,
        hero_timer: slint::Timer::default(),
        backdrops: HashMap::new(),
        idle_timer: slint::Timer::default(),
        login_return: None,
        saver_gen: 0,
        picker: None,
        pin: None,
        login_gen: 0,
        saver: None,
        saver_timer: slint::Timer::default(),
        wizard: None,
        remote_tx: None,
        remote_saving: None,
        remote_last: std::time::Instant::now(),
        remote_timer: slint::Timer::default(),
        remote_map: vec![],
        saver_preview: false,
        signin: None,
        wifi_nets: vec![],
        wifi_scanning: false,
        wifi_now: None,
        wifi_from_login: false,
        vpn_tunnels: vec![],
        vpn_busy: false,
        notice: None,
        login_focus: 0,
        wheel: (0.0, 0.0),
    }
}

/// A message over everything. While it's open, `stop` ends what it's waiting for.
struct Notice {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

/// `text` as a QR code image, black on white with a quiet zone, 6 pixels a module.
/// What a mirroring source sees this machine as: the device's model (as the device tree
/// names it, "Anker Nebula Capsule II"), else the host name. Wi-Fi Direct allows 32 bytes.
fn mirror_name() -> String {
    let model = std::fs::read_to_string("/proc/device-tree/model").unwrap_or_default();
    let model = model.trim_end_matches('\0').trim();
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let name = if !model.is_empty() {
        model
    } else if !host.trim().is_empty() {
        host.trim()
    } else {
        "Couchfin"
    };
    let mut n = String::new();
    for c in name.chars() {
        if n.len() + c.len_utf8() > 32 {
            break;
        }
        n.push(c);
    }
    n
}

fn qr_image(text: &str) -> slint::Image {
    let Ok(code) = qrcode::QrCode::new(text.as_bytes()) else { return slint::Image::default() };
    let w = code.width();
    let colors = code.to_colors();
    let (scale, quiet) = (6usize, 4usize);
    let side = (w + 2 * quiet) * scale;
    let mut buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(side as u32, side as u32);
    let px = buf.make_mut_slice();
    for y in 0..side {
        for x in 0..side {
            let (mx, my) = ((x / scale).wrapping_sub(quiet), (y / scale).wrapping_sub(quiet));
            let dark = mx < w && my < w && colors[my * w + mx] == qrcode::Color::Dark;
            let v = if dark { 0 } else { 255 };
            px[y * side + x] = slint::Rgb8Pixel { r: v, g: v, b: v };
        }
    }
    slint::Image::from_rgb8(buf)
}

/// Whether Settings → VPN applies here (NetworkManager runs; asked once). Never in tests.
fn vpn_present() -> bool {
    static PRESENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !cfg!(test) && *PRESENT.get_or_init(vpn::available)
}

/// Whether Settings → Wi-Fi applies here (asked once: it runs nmcli). Never in tests, so they
/// don't depend on the machine running them.
fn wifi_present() -> bool {
    static PRESENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !cfg!(test) && *PRESENT.get_or_init(wifi::present)
}

fn spawn<T: Send + 'static>(
    fut: impl std::future::Future<Output = T> + Send + 'static,
    then: impl FnOnce(&mut App, T) + Send + 'static,
) {
    // tests run without a runtime: nothing is fetched, and no reply ever arrives
    let Some(rt) = RT.get() else { return };
    rt.spawn(async move {
        let r = fut.await;
        let _ = slint::invoke_from_event_loop(move || with_app(|a| then(a, r)));
    });
}

// ----- navigation state ----------------------------------------------------------------------
#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // one Page lives at a time; boxing buys nothing
enum Page {
    Home,
    Grid {
        title: String,
        /// remembers the chosen view: a library id, or "history"
        key: String,
        /// what is shown: `all` narrowed by `filter`, in `sort` order
        items: Vec<Item>,
        all: Vec<Item>,
        /// a filter id (see `filter_options`); "all" shows everything
        filter: String,
        focus: usize,
        view: View,
        sort: Sort,
        /// A–Z rail entries: (letter, first item); empty unless sorted by name
        letters: Vec<(String, usize)>,
        zone: Zone,
        /// Showcase rows (built when Showcase is first shown) and the focused one
        rows: Vec<ShowRow>,
        row: usize,
    },
    Series {
        series: Item,
        seasons: Vec<Item>,
        season: usize,
        eps: Vec<Item>,
        ep: usize,
        pane: u8,
    },
    /// a movie's page: backdrop, poster, details and buttons; cast and similar titles below
    Detail {
        item: Item,
        /// the focused button
        focus: usize,
        extras: Rc<api::Extras>,
        /// 0 buttons, 1 cast, 2 more like this
        zone: u8,
        cast: usize,
        sim: usize,
    },
    /// pane 0 = category list, 1 = options of `cat`, 2 = a choice list open over them
    Settings {
        cat: usize,
        focus: usize,
        pane: u8,
    },
    /// area 0 = on-screen keyboard, 1 = results
    Search {
        query: String,
        results: Vec<Item>,
        area: u8,
        kb: usize,
        res: usize,
        /// searching inside one library instead of the whole server
        scope: Option<Rc<Scope>>,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum DetailAction {
    Play { resume: bool },
    SetPlayed(bool),
    Favorite(bool),
    Trailer,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SettingId {
    Key(u8),
    Conversion,
    SecondSub,
    Screensaver,
    SaverStyle,
    SaverPreview,
    SwitchUser,
    UpNext,
    Autoplay,
    Profiles,
    Pin,
    Size,
    Sounds,
    Volume,
    SignOut,
    Info,
    RemoteSetup,
    RemoteReset,
    // Settings → Projector (projector.rs)
    AutoKeystone,
    Keystone,
    AutoFocus,
    FocusAdjust,
    ThermalFocus,
    Projection,
    ColorTemp,
    ImageMode,
    HdmiInput,
    // Settings → Wi-Fi (wifi.rs)
    Wifi,
    // Settings → VPN (vpn.rs)
    Vpn,
    VpnFirst,
    VpnAdd,
    VpnRemove,
}

#[derive(Clone, Copy, PartialEq)]
enum ImgSlot {
    Shelf(usize, usize),
    /// Showcase row, card
    Show(usize, usize),
    Grid(usize),
    Episode(usize),
    Backdrop,
    Chooser,
    Search(usize),
    Hero,
    DetailBackdrop,
    DetailPoster,
    DetailCast(usize),
    DetailSimilar(usize),
}

struct Chooser {
    item: Item,
    from: From,
    options: Vec<(String, ChooserAction)>,
    focus: usize,
    /// Seconds left before the next episode starts by itself (None = no countdown).
    countdown: Option<u32>,
}

/// Seconds the "next episode" dialog waits before playing it.
const AUTOPLAY_SECS: u32 = 10;

/// What the PIN pad is for.
#[derive(Clone, PartialEq)]
enum PinMode {
    /// switching to saved account `n`
    Unlock(usize),
    /// choosing a PIN for the current profile, then typing it again
    Set,
    Confirm(String),
}

struct PinPad {
    mode: PinMode,
    digits: String,
    cur: u8,
}

#[derive(Debug, PartialEq)]
enum PinStep {
    Typing,
    /// four digits entered (the pad is cleared for the next try)
    Done(String),
    Cancel,
}

impl PinPad {
    /// ▲ ▼ pick the digit at the cursor, OK (or ▶) takes it, ◀ / Delete removes the last one,
    /// number keys type directly; Back with nothing typed cancels.
    fn press(&mut self, k: &str) -> PinStep {
        let k = k.strip_prefix("char:").unwrap_or(k);
        match k {
            "up" => self.cur = (self.cur + 1) % 10,
            "down" => self.cur = (self.cur + 9) % 10,
            "ok" | "right" => {
                self.digits.push(char::from(b'0' + self.cur));
                self.cur = 0;
            }
            d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => {
                self.digits.push_str(d);
                self.cur = 0;
            }
            "left" | "back" | "delete" if !self.digits.is_empty() => {
                self.digits.pop();
                self.cur = 0;
            }
            "back" | "home" => return PinStep::Cancel,
            _ => {}
        }
        if self.digits.len() < 4 {
            return PinStep::Typing;
        }
        self.cur = 0;
        PinStep::Done(std::mem::take(&mut self.digits))
    }
}

/// A profile's colour: the same name always gets the same one.
fn profile_tint(name: &str) -> slint::Color {
    const TINTS: [u32; 8] = [0x7c5cff, 0x2f81f7, 0x2ea043, 0xd29922, 0xdb6d28, 0xcf4fa0, 0x1f9e9e, 0xa371f7];
    let h = name.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    let c = TINTS[h as usize % TINTS.len()];
    slint::Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

fn profile_initial(name: &str) -> String {
    name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default()
}

#[derive(Clone)]
enum ChooserAction {
    Play {
        resume: bool,
    },
    OpenSeries(String),
    /// the title's own page (a show's seasons, a movie's details)
    Open,
    Favorite(bool),
    SetPlayed(bool),
    RemoveContinue,
    RemoveHistory,
    Close,
}

/// Which row a title's menu was opened from: decides the "Remove from …" choices.
#[derive(Clone, Copy, Default)]
struct From {
    continue_row: bool,
    history: bool,
}

struct App {
    ui: AppWindow,
    api: Jellyfin,
    epoch: u64, // bumps on every page render; stale image results are dropped
    stack: Vec<Page>,
    page: Page,
    // home
    shelves: Vec<ApiShelf>,
    shelf_cols: Vec<usize>,
    focus_row: usize,
    shelf_models: Vec<Rc<VecModel<Card>>>,
    shelves_model: Rc<VecModel<Shelf>>,
    /// highlighted option in an open Settings choice list
    settings_pick: usize,
    /// library Showcase rows
    show_models: Vec<Rc<VecModel<Card>>>,
    show_rows_model: Rc<VecModel<Shelf>>,
    // windowed list models
    grid_model: Rc<VecModel<Card>>,
    grid_window: (usize, usize),
    ep_model: Rc<VecModel<Card>>,
    ep_window: (usize, usize),
    season_model: Rc<VecModel<Card>>,
    // images
    images: HashMap<String, Image>,
    inflight: HashMap<String, Vec<(u64, ImgSlot, usize)>>,
    chooser: Option<Chooser>,
    playing: bool,
    fullscreen: bool,
    search_model: Rc<VecModel<Card>>,
    search_seq: u64,             // bumps on every query change; stale results are dropped
    header_focus: Option<usize>, // home page header: Some(0) = Search, Some(1) = Settings
    status_timer: slint::Timer,
    countdown_timer: slint::Timer,
    sounds: sound::Sounds,
    // home banner
    /// Bumped on every page change; replies to requests made before it are dropped.
    nav_gen: u64,
    hero_url: String,
    /// the banner is actually showing `hero_url`'s picture (not just waiting for it)
    hero_shown: bool,
    hero_timer: slint::Timer,
    /// Backdrops are large (960×540), so they get their own small cache.
    backdrops: HashMap<String, Image>,
    /// starts the screensaver when no key has been pressed for a while
    idle_timer: slint::Timer,
    /// Adding a user from Settings: Back on the Quick Connect screen returns to this one.
    login_return: Option<api::Account>,
    /// the "Who's watching?" picker: the focused profile
    picker: Option<usize>,
    pin: Option<PinPad>,
    /// bumps on every key press: a screensaver request from before it is dropped
    saver_gen: u64,
    /// bumps when a Quick Connect wait is abandoned, so its late result is ignored
    login_gen: u64,
    saver: Option<Saver>,
    saver_timer: slint::Timer,
    /// Settings → Remote: the button-learning screen, while it's open
    wizard: Option<remote::Wizard>,
    /// commands to the couchfin-remote helper for the open wizard
    remote_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// the mapping being saved, until the helper confirms it
    remote_saving: Option<Vec<remote::Button>>,
    /// when the wizard last heard a button (it closes itself after a quiet minute)
    remote_last: std::time::Instant,
    remote_timer: slint::Timer,
    /// the helper's saved mapping, as last seen
    remote_map: Vec<remote::Button>,
    /// the screensaver was started from Settings to have a look: no hooks (the TV stays on)
    saver_preview: bool,
    /// signing in with a password, or typing the server's address
    signin: Option<signin::SignIn>,
    /// Settings → Wi-Fi: the last scan, and whether one is running
    wifi_nets: Vec<wifi::Net>,
    wifi_scanning: bool,
    wifi_now: Option<String>,
    /// Wi-Fi settings were opened from the sign-in screen: Back (or joining) returns there
    wifi_from_login: bool,
    /// Settings → VPN: NetworkManager's WireGuard tunnels, and whether nmcli is busy with one
    vpn_tunnels: Vec<vpn::Tunnel>,
    vpn_busy: bool,
    /// a message over everything (Settings → VPN's import address); OK or Back closes it
    notice: Option<Notice>,
    /// the sign-in page's buttons: 0 = password, 1 = change server
    login_focus: usize,
    /// mouse wheel movement not yet turned into a ▲ ▼ step
    wheel: (f32, f32),
}

/// The screensaver: backdrops of random titles, one after another.
struct Saver {
    items: Vec<Item>,
    next: usize,
    /// which of the two picture slots is showing (they cross-fade)
    front_b: bool,
}

/// Seconds each screensaver picture stays.
const SAVER_SECS: u64 = 12;

/// "Today", "Yesterday", or "2 Dec" for a Jellyfin LastPlayedDate.
fn played_label(rfc3339: &str) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(rfc3339) else { return String::new() };
    let day = t.with_timezone(&chrono::Local).date_naive();
    let today = chrono::Local::now().date_naive();
    match (today - day).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        _ => day.format("%-d %b").to_string(),
    }
}

fn fmt_time(sec: f64) -> String {
    let s = sec as i64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// A steady colour per app name, so app tiles are told apart even without an icon.
fn app_tint(name: &str) -> slint::Color {
    const PALETTE: [u32; 6] = [0x2b4c7e, 0x6b2d5c, 0x1f6f5c, 0x7a4a1c, 0x4b3f8f, 0x255d7a];
    let h = name.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    let c = PALETTE[h as usize % PALETTE.len()];
    slint::Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

impl App {
    fn card(&self, it: &Item, pos: usize) -> Card {
        let img = self.images.get(&it.image).cloned();
        Card {
            id: it.id.clone().into(),
            title: it.title.clone().into(),
            subtitle: it.subtitle.clone().into(),
            has_img: img.is_some(),
            img: img.unwrap_or_default(),
            // the list view's details line: the subtitle (year, "S1:E2", when watched…) unless
            // the details already start with it
            meta: if it.subtitle.is_empty() || it.meta.starts_with(&it.subtitle) {
                it.meta.clone()
            } else if it.meta.is_empty() {
                it.subtitle.clone()
            } else {
                format!("{} · {}", it.subtitle, it.meta)
            }
            .into(),
            overview: it.overview.clone().into(),
            app: matches!(it.kind.as_str(), "App" | "Mirror"),
            tint: if matches!(it.kind.as_str(), "App" | "Mirror") { app_tint(&it.title) } else { Default::default() },
            progress: it.progress,
            played: it.played,
            unplayed: it.unplayed,
            favorite: it.favorite,
            pos: pos as i32,
        }
    }

    fn status(&mut self, msg: impl Into<SharedString>) {
        let msg = msg.into();
        eprintln!("[status] {msg}");
        self.ui.set_status(msg);
        let weak = self.ui.as_weak();
        self.status_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(4), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_status("".into());
            }
        });
    }

    // ---------------------------------------------------------------- images
    fn want_image(&mut self, url: &str, slot: ImgSlot, idx_hint: usize) {
        if url.is_empty() {
            return;
        }
        if let Some(img) = self.images.get(url).or_else(|| self.backdrops.get(url)).cloned() {
            self.apply_image(slot, idx_hint, url, img);
            return;
        }
        // app icons are local files (PNG/SVG with transparency): load them right here
        if url.starts_with('/') {
            match Image::load_from_path(std::path::Path::new(url)) {
                Ok(img) => {
                    self.images.insert(url.to_string(), img.clone());
                    self.apply_image(slot, idx_hint, url, img);
                }
                Err(e) => eprintln!("[apps] can't load icon {url}: {e:?}"),
            }
            return;
        }
        let epoch = self.epoch;
        let entry = self.inflight.entry(url.to_string()).or_default();
        let first = entry.is_empty();
        entry.push((epoch, slot, idx_hint));
        if !first {
            return;
        }
        let api = self.api.clone();
        let url_s = url.to_string();
        spawn(
            async move {
                // the disk cache first: no server round trip, and no waiting for a network slot
                let u = url_s.clone();
                let cached = tokio::task::spawn_blocking(move || imgcache::read(&u)).await.ok().flatten();
                let (bytes, fresh) = match cached {
                    Some(b) => (Some(b), false),
                    None => {
                        let _permit = IMG_SEM.get().unwrap().clone().acquire_owned().await;
                        (api.image_bytes(&url_s).await.ok(), true)
                    }
                };
                let u = url_s.clone();
                let buf = match bytes {
                    Some(bytes) => tokio::task::spawn_blocking(move || {
                        let Ok(img) = image::load_from_memory(&bytes) else {
                            if !fresh {
                                imgcache::forget(&u); // damaged file: fetch it again next time
                            }
                            return None;
                        };
                        if fresh {
                            imgcache::write(&u, &bytes);
                        }
                        let rgb = img.to_rgb8();
                        let (w, h) = rgb.dimensions();
                        Some(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(rgb.as_raw(), w, h))
                    })
                    .await
                    .ok()
                    .flatten(),
                    None => None,
                };
                (url_s, buf)
            },
            |app, (url, buf)| {
                // failed (network, HTTP, decode): forget it, so the next visit tries again
                let Some(buf) = buf else {
                    app.inflight.remove(&url);
                    return;
                };
                let img = Image::from_rgb8(buf);
                if url.contains("/Images/Backdrop") {
                    if app.backdrops.len() >= 24 {
                        app.backdrops.clear(); // ~1.5 MB each
                    }
                    app.backdrops.insert(url.clone(), img.clone());
                } else {
                    if app.images.len() > 800 {
                        app.images.clear(); // crude cap (~280 MB of decoded posters); the disk cache refills fast
                    }
                    app.images.insert(url.clone(), img.clone());
                }
                for (epoch, slot, idx) in app.inflight.remove(&url).unwrap_or_default() {
                    if epoch == app.epoch {
                        app.apply_image(slot, idx, &url, img.clone());
                    }
                }
            },
        );
    }

    fn apply_image(&mut self, slot: ImgSlot, _idx: usize, url: &str, img: Image) {
        let set = |m: &VecModel<Card>, i: usize| {
            if let Some(mut c) = m.row_data(i) {
                c.img = img.clone();
                c.has_img = true;
                m.set_row_data(i, c);
            }
        };
        match slot {
            ImgSlot::Shelf(r, c) => {
                if let Some(m) = self.shelf_models.get(r)
                    && self.shelves.get(r).and_then(|s| s.items.get(c)).map(|i| i.image.as_str()) == Some(url)
                {
                    set(m, c);
                }
            }
            ImgSlot::Show(r, c) => {
                if let Some(m) = self.show_models.get(r) {
                    set(m, c);
                }
            }
            ImgSlot::Grid(pos) => {
                let (lo, _) = self.grid_window;
                if pos >= lo {
                    set(&self.grid_model, pos - lo);
                }
            }
            ImgSlot::Episode(pos) => {
                let (lo, _) = self.ep_window;
                if pos >= lo {
                    set(&self.ep_model, pos - lo);
                }
            }
            ImgSlot::Search(pos) => set(&self.search_model, pos),
            ImgSlot::Hero => {
                if self.hero_url == url {
                    self.ui.set_hero_backdrop(img);
                    self.ui.set_hero_has_backdrop(true);
                    self.hero_shown = true;
                }
            }
            ImgSlot::DetailBackdrop => self.ui.set_detail_backdrop(img),
            ImgSlot::DetailCast(i) => {
                if let Some(m) = self.ui.get_detail_cast().as_any().downcast_ref::<VecModel<Card>>() {
                    set(m, i);
                }
            }
            ImgSlot::DetailSimilar(i) => {
                if let Some(m) = self.ui.get_detail_similar().as_any().downcast_ref::<VecModel<Card>>() {
                    set(m, i);
                }
            }
            ImgSlot::DetailPoster => {
                self.ui.set_detail_poster(img);
                self.ui.set_detail_has_poster(true);
            }
            ImgSlot::Backdrop => self.ui.set_series_backdrop(img),
            ImgSlot::Chooser => {
                let mut c = self.ui.get_chooser_card();
                c.img = img;
                c.has_img = true;
                self.ui.set_chooser_card(c);
            }
        }
    }

    // ---------------------------------------------------------------- home
    fn load_home(&mut self) {
        let (api, nav) = (self.api.clone(), self.nav_gen);
        spawn(async move { api.home().await }, move |app, r| match r {
            _ if app.nav_gen != nav || !matches!(app.page, Page::Home) || app.ui.get_page() == "login" => {} // you've moved on
            Ok(shelves) => app.show_home(shelves),
            Err(e) => app.status(format!("Couldn't load home: {e:#}")),
        });
    }

    fn show_home(&mut self, shelves: Vec<ApiShelf>) {
        eprintln!(
            "[home] {} shelves: {}",
            shelves.len(),
            shelves.iter().map(|s| format!("{}({})", s.title, s.items.len())).collect::<Vec<_>>().join(", ")
        );
        self.epoch += 1;
        // keep the focused item if it still exists
        let prev_id = self
            .shelves
            .get(self.focus_row)
            .and_then(|s| s.items.get(*self.shelf_cols.get(self.focus_row).unwrap_or(&0)))
            .map(|i| i.id.clone());
        let prev_title = self.shelves.get(self.focus_row).map(|s| s.title.clone());
        self.shelves = shelves;
        self.shelf_cols = vec![0; self.shelves.len()];
        self.focus_row = 0;
        if let Some(t) = prev_title
            && let Some(r) = self.shelves.iter().position(|s| s.title == t)
        {
            self.focus_row = r;
            if let Some(id) = prev_id
                && let Some(c) = self.shelves[r].items.iter().position(|i| i.id == id)
            {
                self.shelf_cols[r] = c;
            }
        }
        self.shelf_models.clear();
        let mut rows = vec![];
        let mut y = 0.0;
        for (ri, s) in self.shelves.iter().enumerate() {
            let m =
                Rc::new(VecModel::from(s.items.iter().enumerate().map(|(i, it)| self.card(it, i)).collect::<Vec<_>>()));
            rows.push(Shelf {
                title: s.title.clone().into(),
                wide: s.wide,
                items: ModelRc::from(m.clone()),
                col: self.shelf_cols[ri] as i32,
                y,
                scroll_x: 0.0,
            });
            self.shelf_models.push(m);
            y += shelf_h(s.wide);
        }
        self.shelves_model.set_vec(rows);
        self.page = Page::Home;
        self.stack.clear();
        self.ui.set_page("home".into());
        self.update_home_scroll();
        for (ri, s) in self.shelves.clone().iter().enumerate() {
            for (ci, it) in s.items.iter().enumerate().take(12) {
                self.want_image(&it.image, ImgSlot::Shelf(ri, ci), ci);
            }
        }
    }

    /// Shows `it` in the home banner. Text changes at once; the backdrop loads once focus
    /// has rested for a moment, so scrolling quickly never waits on big images.
    fn set_hero(&mut self, it: &Item) {
        let (title, subtitle) = match it.kind.as_str() {
            "Episode" => (it.title.clone(), it.subtitle.clone()),
            _ => (it.title.clone(), String::new()),
        };
        self.ui.set_hero_title(title.into());
        self.ui.set_hero_subtitle(subtitle.into());
        let meta = match it.kind.as_str() {
            "CollectionFolder" | "UserView" | "Folder" | "BoxSet" => "Library".to_string(),
            "App" | "Mirror" => "App".to_string(),
            _ => it.meta.clone(),
        };
        self.ui.set_hero_meta(meta.into());
        self.ui.set_hero_overview(it.overview.clone().into());
        if it.backdrop == self.hero_url && self.hero_shown {
            return;
        }
        self.hero_url = it.backdrop.clone();
        self.hero_shown = false;
        self.ui.set_hero_has_backdrop(false);
        if it.backdrop.is_empty() {
            self.hero_timer.stop();
            return;
        }
        if let Some(img) = self.backdrops.get(&it.backdrop).cloned() {
            self.ui.set_hero_backdrop(img);
            self.ui.set_hero_has_backdrop(true);
            self.hero_shown = true;
            return;
        }
        let url = it.backdrop.clone();
        self.hero_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(220), move || {
            with_app(|a| {
                if a.hero_url == url {
                    a.want_image(&url, ImgSlot::Hero, 0);
                }
            })
        });
    }

    fn update_home_scroll(&mut self) {
        let r = self.focus_row;
        if let Some(mut row) = self.shelves_model.row_data(r) {
            let s = &self.shelves[r];
            let step = (if s.wide { wide_w() } else { home_poster_w() }) + GAP;
            let col = self.shelf_cols[r];
            let visible = ((SCREEN_W - 2.0 * MARGIN) / step).floor() as usize;
            let max_first = s.items.len().saturating_sub(visible);
            let first = col.saturating_sub(1).min(max_first);
            row.col = col as i32;
            row.scroll_x = first as f32 * step;
            let y = row.y;
            self.shelves_model.set_row_data(r, row);
            self.ui.set_focus_row(r as i32);
            self.ui.set_home_scroll((y - 8.0).max(0.0));
            let hero = s.items.get(col).cloned();
            // prefetch images around the focus
            let urls: Vec<_> =
                s.items.iter().enumerate().skip(first).take(visible + 4).map(|(i, it)| (i, it.image.clone())).collect();
            for (i, u) in urls {
                self.want_image(&u, ImgSlot::Shelf(r, i), i);
            }
            if let Some(it) = hero {
                self.set_hero(&it);
            }
        }
    }

    fn home_key(&mut self, k: &str) -> bool {
        // no rows (the home request failed, or this user has nothing yet): the header still
        // works, and OK on nothing tries again
        if self.shelves.is_empty() && self.header_focus.is_none() {
            match k {
                "up" => {
                    self.header_focus = Some(0);
                    self.ui.set_header_focus(0);
                }
                "ok" => self.load_home(),
                _ => {}
            }
            return true;
        }
        if let Some(h) = self.header_focus {
            let nh = match k {
                "left" => Some(h.saturating_sub(1)),
                "right" => Some((h + 1).min(if self.api.cfg.profiles { 3 } else { 2 })),
                "down" => None,
                "ok" => {
                    match h {
                        0 => self.open_search(String::new()),
                        1 => self.open_history(),
                        2 => self.open_settings(),
                        _ => self.open_profiles(),
                    }
                    return true;
                }
                _ => Some(h),
            };
            self.header_focus = nh;
            self.ui.set_header_focus(nh.map_or(-1, |n| n as i32));
            if nh.is_none() {
                self.ui.set_focus_row(self.focus_row as i32); // focus back on the shelves
            }
            return true;
        }
        let r = self.focus_row;
        match k {
            "up" if r == 0 => {
                self.header_focus = Some(0);
                self.ui.set_header_focus(0);
                self.ui.set_focus_row(-1); // only one thing looks focused
                return true;
            }
            "up" if r > 0 => self.focus_row -= 1,
            "down" if r + 1 < self.shelves.len() => self.focus_row += 1,
            "left" if self.shelf_cols[r] > 0 => self.shelf_cols[r] -= 1,
            "right" if self.shelf_cols[r] + 1 < self.shelves[r].items.len() => self.shelf_cols[r] += 1,
            "ok" => {
                if let Some(it) = self.shelves[r].items.get(self.shelf_cols[r]).cloned() {
                    self.open(it);
                }
                return true;
            }
            "refresh" | "home" => {
                self.load_home();
                return true;
            }
            _ => return false,
        }
        // previous row keeps its col; just re-mark focus on old row
        if let Some(mut row) = self.shelves_model.row_data(r) {
            row.col = self.shelf_cols[r] as i32;
            self.shelves_model.set_row_data(r, row);
        }
        self.update_home_scroll();
        true
    }

    // ---------------------------------------------------------------- open/dispatch
    fn open(&mut self, it: Item) {
        match it.kind.as_str() {
            "Series" => self.open_series(it, None),
            "Season" => {
                let sid = it.series_id.clone();
                let season_id = it.id.clone();
                let (api, nav) = (self.api.clone(), self.nav_gen);
                spawn(async move { api.get_item(&sid).await }, move |app, r| {
                    if let (Ok(series), true) = (r, app.nav_gen == nav) {
                        app.open_series(series, Some(season_id));
                    }
                });
            }
            "Movie" | "Video" | "MusicVideo" => self.open_detail(it),
            "Episode" => self.open_chooser(it),
            "App" => self.launch_app(&it),
            "Mirror" => self.open_mirror(),
            _ => self.open_grid(it), // libraries, collections, folders
        }
    }

    /// Runs a configured app (`apps` in config.json). Couchfin keeps running; kiosk setups
    /// usually make the command end the session so the app can take over the screen.
    fn launch_app(&mut self, it: &Item) {
        let Some(app) = it.id.parse::<usize>().ok().and_then(|n| self.api.cfg.apps.get(n)) else { return };
        eprintln!("[apps] {}: {}", app.name, app.command);
        match std::process::Command::new("sh").arg("-c").arg(&app.command).spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || child.wait()); // reap it, no zombie
                self.status(format!("Opening {}…", app.name))
            }
            Err(e) => self.status(format!("Couldn't open {}: {e}", app.name)),
        }
    }

    fn push(&mut self) {
        self.nav_gen += 1;
        let cur = std::mem::replace(&mut self.page, Page::Home);
        self.stack.push(cur);
    }

    fn back(&mut self) -> bool {
        if self.wifi_from_login && self.stack.is_empty() {
            self.wifi_from_login = false;
            login_again(self);
            return true;
        }
        if let Some(prev) = self.stack.pop() {
            self.nav_gen += 1;
            self.page = prev.clone();
            match prev {
                Page::Home => {
                    self.ui.set_page("home".into());
                    self.load_home(); // progress may have changed
                }
                Page::Grid { .. } => self.render_grid(),
                Page::Series { .. } => self.render_series(),
                Page::Search { .. } => self.render_search(),
                Page::Settings { .. } => self.render_settings(),
                Page::Detail { .. } => self.render_detail(),
            }
            true
        } else {
            false
        }
    }

    // ---------------------------------------------------------------- search
    fn open_search(&mut self, first: String) {
        self.open_search_in(first, None);
    }

    fn open_search_in(&mut self, first: String, scope: Option<Rc<Scope>>) {
        self.header_focus = None;
        self.ui.set_header_focus(-1);
        self.push();
        self.page = Page::Search { query: String::new(), results: vec![], area: 0, kb: 0, res: 0, scope };
        self.search_seq += 1;
        SEARCH_SEQ.store(self.search_seq, std::sync::atomic::Ordering::Relaxed);
        self.ui.set_search_keys(ModelRc::from(Rc::new(VecModel::from(
            SEARCH_KEYS.iter().map(|k| SharedString::from(*k)).collect::<Vec<_>>(),
        ))));
        self.render_search();
        if !first.is_empty() {
            self.search_edit(|q| q.push_str(&first));
        }
    }

    fn render_search(&mut self) {
        let Page::Search { query, results, area, kb, res, scope } = &self.page else { return };
        let (query, results, area, kb, res) = (query.clone(), results.clone(), *area, *kb, *res);
        let scoped = scope.as_ref().map(|s| s.title.clone());
        self.ui.set_search_title(match &scoped {
            Some(t) => format!("Search in {t}").into(),
            None => "Search".into(),
        });
        self.epoch += 1;
        self.ui.set_page("search".into());
        self.ui.set_search_query(query.clone().into());
        self.ui.set_search_hint(
            if query.is_empty() {
                match &scoped {
                    Some(_) => "Type to search this library (pinyin and romanised Korean work too)".to_string(),
                    None => "Find movies, shows and episodes".to_string(),
                }
            } else if results.is_empty() {
                format!("Nothing found for “{query}”")
            } else {
                format!("{} result{}", results.len(), if results.len() == 1 { "" } else { "s" })
            }
            .into(),
        );
        let cards: Vec<_> = results.iter().enumerate().map(|(i, it)| self.card(it, i)).collect();
        self.search_model.set_vec(cards);
        for (i, it) in results.iter().enumerate() {
            self.want_image(&it.image, ImgSlot::Search(i), i);
        }
        self.ui.set_search_area(area as i32);
        self.ui.set_search_kb_focus(kb as i32);
        self.ui.set_search_res_focus(res as i32);
        self.ui.set_search_scroll(((res / res_cols()) as f32 * res_row_h() - res_row_h()).max(0.0));
    }

    /// Changes the query, then searches once typing pauses for 350 ms.
    fn search_edit(&mut self, f: impl FnOnce(&mut String)) {
        let Page::Search { query, .. } = &mut self.page else { return };
        f(query);
        let term = query.trim().to_string();
        self.ui.set_search_query(query.clone().into());
        self.search_seq += 1;
        let seq = self.search_seq;
        if term.is_empty() {
            if let Page::Search { results, res, area, .. } = &mut self.page {
                results.clear();
                *res = 0;
                *area = 0;
            }
            self.render_search();
            return;
        }
        // inside a library: filter what is already loaded, right away
        if let Page::Search { scope: Some(sc), results, res, .. } = &mut self.page {
            let q = collate::latin(&term);
            let q_tight: String = q.chars().filter(|c| !c.is_whitespace()).collect();
            let raw = term.to_lowercase();
            *results = sc
                .items
                .iter()
                .filter(|it| {
                    let l = collate::latin(&it.title);
                    it.title.to_lowercase().contains(&raw)
                        || l.contains(&q)
                        || l.chars().filter(|c| !c.is_whitespace()).collect::<String>().contains(&q_tight)
                        || collate::initials(&it.title).starts_with(&q_tight)
                })
                .take(200)
                .cloned()
                .collect();
            *res = 0;
            self.render_search();
            return;
        }
        self.ui.set_search_hint("Searching…".into());
        let api = self.api.clone();
        spawn(
            async move {
                tokio::time::sleep(Duration::from_millis(350)).await;
                if SEARCH_SEQ.load(std::sync::atomic::Ordering::Relaxed) != seq {
                    return None; // a newer keystroke superseded this one
                }
                Some(api.search(&term).await)
            },
            move |app, r| {
                let Some(r) = r else { return };
                if app.search_seq != seq || !matches!(app.page, Page::Search { .. }) {
                    return;
                }
                match r {
                    Ok(list) => {
                        if let Page::Search { results, res, area, .. } = &mut app.page {
                            if list.is_empty() {
                                *area = 0; // nothing to focus on the right
                            }
                            *results = list;
                            *res = 0;
                        }
                        app.render_search();
                    }
                    Err(e) => app.ui.set_search_hint(format!("Search failed: {e:#}").into()),
                }
            },
        );
        SEARCH_SEQ.store(seq, std::sync::atomic::Ordering::Relaxed);
    }

    fn search_key(&mut self, k: &str) -> bool {
        let Page::Search { results, area, kb, res, .. } = &mut self.page else { return false };
        let n_keys = SEARCH_KEYS.len();
        let n_res = results.len();
        if let Some(c) = k.strip_prefix("char:") {
            let typed: String = c.chars().filter(|ch| ch.is_alphanumeric() || *ch == ' ').collect();
            if !typed.is_empty() {
                self.search_edit(|q| q.push_str(&typed.to_lowercase()));
            }
            return true;
        }
        if k == "delete" {
            self.search_edit(|q| {
                q.pop();
            });
            return true;
        }
        if *area == 1 && n_res == 0 {
            *area = 0;
        }
        if *area == 0 {
            let f = (*kb).min(n_keys - 1);
            match k {
                "left" if f % KB_COLS > 0 => *kb -= 1,
                "right" if (f + 1) % KB_COLS != 0 && f + 1 < n_keys => *kb += 1,
                "right" if n_res > 0 => {
                    *area = 1;
                    *res = ((f / KB_COLS) * res_cols()).min(n_res - 1) / res_cols() * res_cols();
                }
                "up" if f >= KB_COLS => *kb -= KB_COLS,
                "down" if f + KB_COLS < n_keys => *kb += KB_COLS,
                "down" if f / KB_COLS < (n_keys - 1) / KB_COLS => *kb = n_keys - 1,
                "ok" => {
                    let key = SEARCH_KEYS[f];
                    match key {
                        "space" => self.search_edit(|q| q.push(' ')),
                        "del" => self.search_edit(|q| {
                            q.pop();
                        }),
                        "clear" => self.search_edit(|q| q.clear()),
                        _ => self.search_edit(|q| q.push_str(key)),
                    }
                    return true;
                }
                "left" | "right" | "up" | "down" => return true,
                _ => return false,
            }
        } else {
            let f = *res;
            match k {
                "left" if f % res_cols() > 0 => *res -= 1,
                "left" => {
                    *area = 0;
                    // same row on the keyboard, rightmost key (the last row is shorter)
                    let row_start = ((f / res_cols()) * KB_COLS).min(n_keys - 1) / KB_COLS * KB_COLS;
                    *kb = (row_start + KB_COLS - 1).min(n_keys - 1);
                }
                "right" if (f + 1) % res_cols() != 0 && f + 1 < n_res => *res += 1,
                "up" if f >= res_cols() => *res -= res_cols(),
                "down" if f + res_cols() < n_res => *res += res_cols(),
                "down" if f / res_cols() < (n_res - 1) / res_cols() => *res = n_res - 1,
                "ok" => {
                    if let Some(it) = results.get(f).cloned() {
                        self.open(it);
                    }
                    return true;
                }
                "right" | "up" | "down" => return true,
                _ => return false,
            }
        }
        let (area, kb, res) = (*area, *kb, *res);
        self.ui.set_search_area(area as i32);
        self.ui.set_search_kb_focus(kb as i32);
        self.ui.set_search_res_focus(res as i32);
        self.ui.set_search_scroll(((res / res_cols()) as f32 * res_row_h() - res_row_h()).max(0.0));
        true
    }

    // ---------------------------------------------------------------- history
    fn open_history(&mut self) {
        self.header_focus = None;
        self.ui.set_header_focus(-1);
        self.ui.set_focus_row(self.focus_row as i32);
        let (api, nav) = (self.api.clone(), self.nav_gen);
        self.status("Loading…");
        spawn(async move { api.history().await }, move |app, r| match r {
            _ if app.nav_gen != nav => {}
            Ok(mut items) if !items.is_empty() => {
                for it in &mut items {
                    let when = played_label(&it.last_played);
                    it.subtitle = if it.kind == "Episode" { format!("{when} · {}", it.subtitle) } else { when };
                }
                app.push();
                let view = app.view_for("history");
                app.page = Page::Grid {
                    title: "History".into(),
                    key: "history".into(),
                    all: items.clone(),
                    items,
                    filter: "all".into(),
                    focus: 0,
                    view,
                    sort: Sort::Added, // unused: History stays in watched order
                    letters: vec![],
                    zone: Zone::Items,
                    rows: vec![],
                    row: 0,
                };
                app.ui.set_status("".into());
                app.render_grid();
            }
            Ok(_) => app.status("Nothing watched yet"),
            Err(e) => app.status(format!("Couldn't load history: {e:#}")),
        });
    }

    // ---------------------------------------------------------------- detail (movies)
    fn open_detail(&mut self, it: Item) {
        self.push();
        let id = it.id.clone();
        self.page = Page::Detail { item: it, focus: 0, extras: Rc::default(), zone: 0, cast: 0, sim: 0 };
        self.render_detail();
        // library lists don't carry the description and genres: fetch the full item, and the
        // cast, similar titles and trailers
        let (api, want, uid) = (self.api.clone(), id.clone(), self.api.cfg.user_id.clone());
        spawn(async move { tokio::join!(api.get_item(&want), api.extras(&want)) }, move |app, (full, extras)| {
            if let Page::Detail { item, extras: ex, .. } = &mut app.page
                && item.id == id
                && app.api.cfg.user_id == uid
            {
                if let Ok(full) = full {
                    *item = full;
                }
                if let Ok(e) = extras {
                    *ex = Rc::new(e);
                }
                app.render_detail();
            }
        });
    }

    fn detail_options(it: &Item, ex: &api::Extras) -> Vec<(String, DetailAction)> {
        let mut o = vec![];
        if it.progress > 0.01 && it.progress < 0.95 && it.runtime_min > 0 {
            let at = it.progress as f64 * it.runtime_min as f64 * 60.0;
            o.push((format!("Resume {}", fmt_time(at)), DetailAction::Play { resume: true }));
            o.push(("Start over".into(), DetailAction::Play { resume: false }));
        } else {
            o.push(("Play".into(), DetailAction::Play { resume: false }));
        }
        if !ex.local_trailers.is_empty() || (!ex.remote_trailers.is_empty() && player::can_play_web()) {
            o.push(("Trailer".into(), DetailAction::Trailer));
        }
        o.push(if it.played {
            ("Mark unwatched".into(), DetailAction::SetPlayed(false))
        } else {
            ("Mark watched".into(), DetailAction::SetPlayed(true))
        });
        o.push(if it.favorite {
            ("♥ Favourite".into(), DetailAction::Favorite(false))
        } else {
            ("♡ Favourite".into(), DetailAction::Favorite(true))
        });
        o
    }

    fn render_detail(&mut self) {
        self.epoch += 1;
        let Page::Detail { item, focus, extras, zone, cast, sim } = &self.page else { return };
        let (it, focus, ex, zone, cast, sim) = (item.clone(), *focus, extras.clone(), *zone, *cast, *sim);
        let opts = Self::detail_options(&it, &ex);
        self.ui.set_detail_title(it.title.clone().into());
        self.ui.set_detail_meta(it.meta.clone().into());
        self.ui.set_detail_overview(it.overview.clone().into());
        self.ui.set_detail_progress(if it.played { 0.0 } else { it.progress });
        self.ui.set_detail_options(ModelRc::from(Rc::new(VecModel::from(
            opts.iter().map(|(t, _)| SharedString::from(t.as_str())).collect::<Vec<_>>(),
        ))));
        self.ui.set_detail_focus(focus.min(opts.len() - 1) as i32);
        self.ui.set_detail_backdrop(Image::default());
        self.ui.set_detail_poster(Image::default());
        self.ui.set_detail_has_poster(false);
        let cast_cards: Vec<Card> = ex
            .people
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let img = self.images.get(&p.image).cloned();
                Card {
                    id: p.id.clone().into(),
                    title: p.name.clone().into(),
                    subtitle: p.role.clone().into(),
                    has_img: img.is_some(),
                    img: img.unwrap_or_default(),
                    pos: i as i32,
                    ..Default::default()
                }
            })
            .collect();
        let sim_cards: Vec<Card> = ex.similar.iter().enumerate().map(|(i, it)| self.card(it, i)).collect();
        self.ui.set_detail_cast(ModelRc::from(Rc::new(VecModel::from(cast_cards))));
        self.ui.set_detail_similar(ModelRc::from(Rc::new(VecModel::from(sim_cards))));
        self.set_detail_zone(zone, cast, sim);
        self.ui.set_page("detail".into());
        let poster = self.api.image_url(&it.id, "Primary", 230 * 2, 345 * 2, "");
        self.want_image(&it.backdrop, ImgSlot::DetailBackdrop, 0);
        self.want_image(&poster, ImgSlot::DetailPoster, 0);
        for (i, p) in ex.people.iter().enumerate() {
            self.want_image(&p.image, ImgSlot::DetailCast(i), i);
        }
        for (i, s) in ex.similar.iter().enumerate() {
            self.want_image(&s.image, ImgSlot::DetailSimilar(i), i);
        }
    }

    fn set_detail_zone(&mut self, zone: u8, cast: usize, sim: usize) {
        self.ui.set_detail_zone(zone as i32);
        self.ui.set_detail_cast_col(cast as i32);
        self.ui.set_detail_sim_col(sim as i32);
    }

    fn detail_key(&mut self, k: &str) -> bool {
        let Page::Detail { item, focus, extras, zone, cast, sim } = &mut self.page else { return false };
        let ex = extras.clone();
        let opts = Self::detail_options(item, &ex);
        // the rows below the buttons, top to bottom: 1 cast, 2 more like this
        let zones: Vec<u8> = [(1u8, !ex.people.is_empty()), (2, !ex.similar.is_empty())]
            .into_iter()
            .filter(|z| z.1)
            .map(|z| z.0)
            .collect();
        let below = zones.iter().copied().find(|z| *z > *zone);
        let above = zones.iter().copied().rev().find(|z| *z < *zone).unwrap_or(0);
        match (*zone, k) {
            (_, "down") if below.is_some() => *zone = below.unwrap_or(0),
            (z, "up") if z > 0 => *zone = above,
            (0, "left") if *focus > 0 => *focus -= 1,
            (0, "right") if *focus + 1 < opts.len() => *focus += 1,
            (1, "left") if *cast > 0 => *cast -= 1,
            (1, "right") if *cast + 1 < ex.people.len() => *cast += 1,
            (2, "left") if *sim > 0 => *sim -= 1,
            (2, "right") if *sim + 1 < ex.similar.len() => *sim += 1,
            (1, "ok") => {
                if let Some(p) = ex.people.get(*cast).cloned() {
                    self.open_person(p);
                }
                return true;
            }
            (2, "ok") => {
                if let Some(it) = ex.similar.get(*sim).cloned() {
                    self.open(it);
                }
                return true;
            }
            (0, "ok") => {
                let it = item.clone();
                match opts[(*focus).min(opts.len() - 1)].1 {
                    DetailAction::Play { resume } => self.play(it, resume),
                    DetailAction::Favorite(fav) => self.set_favorite(it, fav),
                    DetailAction::SetPlayed(played) => self.set_watched(it, played),
                    DetailAction::Trailer => {
                        if let Some(t) = ex.local_trailers.first().cloned() {
                            self.play(t, false);
                        } else if let Some((name, url)) = ex.remote_trailers.first().cloned() {
                            self.play_web(format!("{} — {name}", it.title), url);
                        }
                    }
                }
                return true;
            }
            (_, "left" | "right" | "up" | "down") => return true,
            _ => return false,
        }
        let (z, f, c, s) = (*zone, *focus, *cast, *sim);
        self.ui.set_detail_focus(f as i32);
        self.set_detail_zone(z, c, s);
        true
    }

    /// A person's titles in this library, as a library page.
    fn open_person(&mut self, p: api::Person) {
        let (api, nav, id) = (self.api.clone(), self.nav_gen, p.id.clone());
        self.status("Loading…");
        spawn(async move { api.person_items(&id).await }, move |app, r| match r {
            _ if app.nav_gen != nav => {}
            Ok(items) if !items.is_empty() => {
                app.ui.set_status("".into());
                // one shared key: a person's page remembers its view and sort for every person
                app.show_list(p.name.clone(), "person".into(), items, Sort::Year);
            }
            Ok(_) => app.status(format!("Nothing else with {} here", p.name)),
            Err(e) => app.status(format!("Couldn't load: {e:#}")),
        });
    }

    // ---------------------------------------------------------------- settings
    /// Settings categories; "Projector" only on a projector (projector.rs).
    fn settings_cats() -> Vec<&'static str> {
        let mut c = vec!["Playback", "Remote", "Sound", "Display", "Account"];
        if wifi_present() {
            c.push("Wi-Fi");
        }
        if vpn_present() {
            c.push("VPN");
        }
        if projector::present() {
            c.push("Projector");
        }
        c.push("About");
        c
    }

    /// Settings → VPN: the tunnel and its state, whether it comes up before the server, and
    /// adding or removing a configuration.
    fn vpn_rows(&self) -> Vec<(SettingId, &'static str, String, &'static str)> {
        let c = &self.api.cfg;
        let cur = self.vpn_tunnels.iter().find(|t| t.name == c.vpn).or(self.vpn_tunnels.first());
        let state = match (cur, self.vpn_busy) {
            (_, true) => "…".to_string(),
            (Some(t), _) => format!("{}  ·  {}", t.name, if t.active { "On" } else { "Off" }),
            (None, _) => "Not set up".into(),
        };
        let mut rows = vec![
            (
                SettingId::Vpn,
                "WireGuard",
                state,
                "OK turns the tunnel on or off (with several tunnels, OK lists them). Not set up yet: OK adds one.",
            ),
            (
                SettingId::VpnFirst,
                "Connect before Jellyfin",
                if c.vpn_first { "On" } else { "Off" }.into(),
                "Bring the tunnel up when Couchfin starts, before it talks to the server: for a server at home reached from elsewhere.",
            ),
            (
                SettingId::VpnAdd,
                "Add a configuration",
                String::new(),
                "Shows an address (and a QR code) to open on a phone or computer on the same network. Paste the WireGuard configuration (.conf) your VPN server gave you there.",
            ),
        ];
        if cur.is_some() {
            rows.push((
                SettingId::VpnRemove,
                "Remove the tunnel",
                String::new(),
                "Deletes the highlighted tunnel's configuration from this device.",
            ));
        }
        rows
    }

    /// Re-reads NetworkManager's tunnels in the background; the settings page updates.
    fn vpn_refresh(&mut self) {
        spawn(
            async { tokio::task::spawn_blocking(vpn::tunnels).await.unwrap_or_else(|e| Err(e.to_string())) },
            |app, r| {
                match r {
                    Ok(t) => app.vpn_tunnels = t,
                    Err(e) => app.status(format!("Couldn't read the VPN settings: {e}")),
                }
                if app.api.cfg.vpn.is_empty() || !app.vpn_tunnels.iter().any(|t| t.name == app.api.cfg.vpn) {
                    app.api.cfg.vpn = app.vpn_tunnels.first().map(|t| t.name.clone()).unwrap_or_default();
                    app.save_cfg();
                }
                if matches!(app.page, Page::Settings { .. }) {
                    app.render_settings();
                }
            },
        );
    }

    fn vpn_switch(&mut self, name: &str, on: bool) {
        if self.vpn_busy {
            return;
        }
        self.vpn_busy = true;
        self.status(if on { format!("Connecting {name}…") } else { format!("Disconnecting {name}…") });
        let n = name.to_string();
        spawn(
            async move {
                let n2 = n.clone();
                let r = tokio::task::spawn_blocking(move || if on { vpn::up(&n2) } else { vpn::down(&n2) })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                (n, r)
            },
            move |app, (n, r)| {
                app.vpn_busy = false;
                match r {
                    Ok(()) => app.status(if on { format!("{n} is on") } else { format!("{n} is off") }),
                    Err(e) => app.status(format!("{n}: {e}")),
                }
                app.vpn_refresh();
            },
        );
    }

    fn vpn_remove(&mut self) {
        let Some(t) = self.vpn_tunnels.iter().find(|t| t.name == self.api.cfg.vpn).cloned() else { return };
        self.vpn_busy = true;
        spawn(
            async move {
                let name = t.name.clone();
                let r = tokio::task::spawn_blocking(move || vpn::remove(&t.name))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                (name, r)
            },
            |app, (name, r)| {
                app.vpn_busy = false;
                match r {
                    Ok(()) => {
                        app.api.cfg.vpn.clear();
                        app.save_cfg();
                        app.status(format!("{name} removed"));
                    }
                    Err(e) => app.status(format!("Couldn't remove {name}: {e}")),
                }
                // the highlighted row may be gone
                if let Page::Settings { cat, pane, .. } = app.page {
                    app.page = Page::Settings { cat, focus: 0, pane };
                }
                app.vpn_refresh();
            },
        );
    }

    /// Serves the WireGuard import page and shows its address; closes itself once a
    /// configuration has been added.
    fn open_vpn_import(&mut self) {
        let Some(ip) = vpn::local_address() else {
            self.status("Join a network first: the configuration comes from a phone or computer on it");
            return;
        };
        let token = vpn::token();
        let url = format!("http://{ip}:{}/{token}", vpn::IMPORT_PORT);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.notice = Some(Notice { stop: Some(tx) });
        self.ui.set_notice_title("Add a WireGuard tunnel".into());
        self.ui.set_notice_text(
            format!(
                "On a phone or computer on this network, open\n\n{url}\n\n(or scan the code) and paste the tunnel's configuration there.\n\nOK or Back closes this."
            )
            .into(),
        );
        self.ui.set_notice_qr(qr_image(&url));
        self.ui.set_notice_open(true);
        spawn(async move { vpn::import_server(token, rx, |c: String| vpn::import(&c)).await }, |app, r| {
            let added = r.is_ok() && app.notice.as_ref().is_some_and(|n| n.stop.is_some());
            if let Err(e) = r {
                app.status(format!("Couldn't serve the import page: {e}"));
            }
            app.close_notice();
            if added {
                app.api.cfg.vpn = vpn::IMPORTED.into();
                app.save_cfg();
                app.status(format!("WireGuard tunnel added as {}", vpn::IMPORTED));
            }
            app.vpn_refresh();
        });
    }

    /// Home → Apps → Screen mirroring: waits for a phone or computer (Miracast) and shows its
    /// screen; Back ends the picture and mirroring with it.
    fn open_mirror(&mut self) {
        let name = mirror_name();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.notice = Some(Notice { stop: Some(tx) });
        self.ui.set_notice_qr(slint::Image::default());
        self.mirror_notice("Getting ready…");
        spawn(
            async move {
                mirror::session(name, rx, |ev| {
                    let _ = slint::invoke_from_event_loop(move || with_app(|a| a.mirror_event(ev)));
                })
                .await
            },
            |app, r| {
                app.close_notice();
                if let Err(e) = r {
                    app.status(format!("Screen mirroring: {e:#}"));
                }
            },
        );
    }

    fn mirror_notice(&mut self, state: &str) {
        self.ui.set_notice_title("Screen mirroring".into());
        self.ui.set_notice_text(state.into());
        self.ui.set_notice_open(true);
    }

    fn mirror_event(&mut self, ev: mirror::Event) {
        if self.notice.is_none() {
            return; // closed meanwhile
        }
        let how = |name: &str| {
            format!(
                "Waiting for a phone or computer. Choose \"{name}\" on it:\n\n\
                 •  Windows: press Win+K (Cast)\n\
                 •  Android: Cast, Smart View or Screen mirroring in the quick settings\n\n\
                 It connects by Wi-Fi Direct: no shared network needed. Back here, or while \
                 watching, ends mirroring."
            )
        };
        match ev {
            mirror::Event::Listening(name) => self.mirror_notice(&how(&name)),
            mirror::Event::Connecting(peer) => self.mirror_notice(&format!("Connecting to {peer}…")),
            mirror::Event::Playing(..) => self.ui.set_notice_open(false),
            mirror::Event::Ended(why) | mirror::Event::Error(why) => {
                let text = format!("{why}.\n\n{}", how(&mirror_name()));
                self.mirror_notice(&text)
            }
        }
    }

    fn close_notice(&mut self) {
        if let Some(mut n) = self.notice.take()
            && let Some(stop) = n.stop.take()
        {
            let _ = stop.send(());
        }
        self.ui.set_notice_open(false);
    }

    /// Settings → Wi-Fi: the network we're on; OK lists the ones in range.
    fn wifi_rows(&self) -> Vec<(SettingId, &'static str, String, &'static str)> {
        let now = match (&self.wifi_now, self.wifi_scanning) {
            (Some(n), _) => n.clone(),
            (None, true) => "Looking…".into(),
            (None, false) => "Not connected".into(),
        };
        vec![(
            SettingId::Wifi,
            "Network",
            now,
            "Press OK to choose a network. Saved networks join straight away; a new one asks for its password.",
        )]
    }

    /// Scans for Wi-Fi networks in the background; the settings page updates when it's done.
    fn wifi_scan(&mut self) {
        if self.wifi_scanning {
            return;
        }
        self.wifi_scanning = true;
        spawn(
            async {
                tokio::task::spawn_blocking(|| (wifi::scan(), wifi::current()))
                    .await
                    .unwrap_or_else(|e| (Err(e.to_string()), None))
            },
            |app, (nets, now)| {
                app.wifi_scanning = false;
                app.wifi_now = now;
                match nets {
                    Ok(n) => app.wifi_nets = n,
                    Err(e) => app.status(format!("Couldn't look for networks: {e}")),
                }
                if matches!(app.page, Page::Settings { .. }) && app.signin.is_none() {
                    let n = app.wifi_nets.len();
                    app.settings_pick = app.settings_pick.min(n);
                    app.render_settings();
                }
            },
        );
    }

    /// Picks network `i` of the list (past its end: "Scan again").
    fn wifi_choose(&mut self, i: usize) {
        let Some(net) = self.wifi_nets.get(i).cloned() else {
            self.wifi_scan();
            return;
        };
        if net.in_use {
            self.status(format!("Already on {}", net.ssid));
        } else if net.known || !net.secure {
            self.wifi_connect(net, None);
        } else {
            self.signin = Some(signin::SignIn::wifi(&net.ssid));
            self.render_signin();
        }
    }

    fn wifi_connect(&mut self, net: wifi::Net, password: Option<String>) {
        self.status(format!("Joining {}…", net.ssid));
        let n = net.clone();
        spawn(
            async move {
                tokio::task::spawn_blocking(move || wifi::connect(&n, password.as_deref()))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
            },
            move |app, r| match r {
                Ok(()) => {
                    app.signin = None;
                    app.ui.set_signin_open(false);
                    app.wifi_now = Some(net.ssid.clone());
                    app.status(format!("Connected to {}", net.ssid));
                    if app.wifi_from_login {
                        app.wifi_from_login = false;
                        app.stack.clear();
                        login_again(app);
                    } else {
                        app.wifi_nets.clear();
                        app.wifi_scan();
                        app.render_settings();
                    }
                }
                Err(e) => match &mut app.signin {
                    Some(s) if s.wifi.is_some() => {
                        s.busy = false;
                        s.error = e;
                        app.render_signin();
                    }
                    // a saved network whose password changed: ask for the new one
                    _ if net.known && e == "Wrong password" => {
                        app.signin = Some(signin::SignIn::wifi(&net.ssid));
                        if let Some(s) = &mut app.signin {
                            s.error = "The saved password didn't work: type the new one".into();
                        }
                        app.render_signin();
                    }
                    _ => app.status(format!("Couldn't join {}: {e}", net.ssid)),
                },
            },
        );
    }

    /// The sign-in screen's Wi-Fi button: Settings → Wi-Fi on its own.
    fn open_wifi_from_login(&mut self) {
        let Some(cat) = Self::settings_cats().iter().position(|c| *c == "Wi-Fi") else { return };
        self.wifi_from_login = true;
        self.stack.clear();
        self.header_focus = None;
        self.ui.set_header_focus(-1);
        self.page = Page::Settings { cat, focus: 0, pane: 1 };
        self.wifi_scan();
        self.render_settings();
    }

    /// Settings → Projector rows, read from the hardware each time.
    fn projector_rows() -> Vec<(SettingId, &'static str, String, &'static str)> {
        let on = |b: bool| if b { "On" } else { "Off" }.to_string();
        let pick = |list: &[&str], i: Option<i32>, base: i32| {
            i.and_then(|i| list.get((i - base) as usize)).map_or("?".to_string(), |s| s.to_string())
        };
        let auto_ks = projector::flag("auto_keystone");
        let mut rows = vec![
            (
                SettingId::AutoKeystone,
                "Automatic keystone",
                on(auto_ks),
                "Straightens the picture by itself when the projector is tilted up or down.",
            ),
            (
                SettingId::Keystone,
                "Keystone",
                projector::get_int("keystone").map_or("?".into(), |v| format!("{v:+}")),
                if auto_ks {
                    "Set by automatic keystone. Choosing a value here turns automatic keystone off."
                } else {
                    "Squares the picture when the projector points up or down at the screen."
                },
            ),
            (
                SettingId::AutoFocus,
                "Automatic focus",
                on(projector::flag("autofocus")),
                "Focuses the picture by itself after the projector is moved or switched on.",
            ),
            (
                SettingId::FocusAdjust,
                "Adjust focus",
                projector::get_int("focus_position").map_or(String::new(), |p| format!("Position {p}")),
                "Press OK, then ◀ ▶ to focus (▲ ▼ for big steps). OK or Back when it's sharp.",
            ),
            (
                SettingId::ThermalFocus,
                "Keep focus as it warms up",
                on(projector::flag("thermal_focus")),
                "Corrects the focus while the lens warms up during the first minutes.",
            ),
            (
                SettingId::Projection,
                "Picture orientation",
                pick(&projector::PROJECTION, projector::get_int("projection"), 1),
                "Front: on a table in front of the screen. Rear: behind a see-through screen. Ceiling: mounted upside down.",
            ),
            (
                SettingId::ColorTemp,
                "Colour temperature",
                pick(&projector::COLOR_TEMP, projector::get_int("color_temp"), 1),
                "Cool is bluer, warm is yellower.",
            ),
            (
                SettingId::ImageMode,
                "Brightness mode",
                pick(&projector::IMAGE_MODE, projector::get_int("image_mode"), 0),
                "Battery saver dims the light to play longer on battery.",
            ),
            (
                SettingId::HdmiInput,
                "HDMI input",
                String::new(),
                "Shows what's plugged into the HDMI port. Coming back restarts the projector: \
                 press Bluetooth on the remote twice, or turn it off and on.",
            ),
        ];
        if let Some(b) = projector::battery() {
            rows.push((SettingId::Info, "Battery", b, "The projector's battery."));
        }
        rows
    }

    fn open_settings(&mut self) {
        self.header_focus = None;
        self.ui.set_header_focus(-1);
        self.push();
        self.page = Page::Settings { cat: 0, focus: 0, pane: 0 };
        self.render_settings();
    }

    /// Rows of one settings category: (id, label, value, description).
    fn settings_rows(&self, cat: usize) -> Vec<(SettingId, &'static str, String, &'static str)> {
        let c = &self.api.cfg;
        let k = &c.player_keys;
        let on = |b: bool| if b { "On" } else { "Off" }.to_string();
        let vol = match c.sound_volume {
            v if v < 0.2 => "Quiet",
            v if v < 0.45 => "Medium",
            _ => "Loud",
        };
        let key_desc = "What this remote button does while a video plays.";
        let cat = match Self::settings_cats().get(cat).copied().unwrap_or("About") {
            "Projector" => return Self::projector_rows(),
            "Wi-Fi" => return self.wifi_rows(),
            "VPN" => return self.vpn_rows(),
            "Playback" => 0,
            "Remote" => 1,
            "Sound" => 2,
            "Display" => 3,
            "Account" => 4,
            _ => 99, // About
        };
        match cat {
            0 => vec![
                (
                    SettingId::SecondSub,
                    "Second subtitle",
                    on(c.second_sub_on()),
                    "Two subtitles at once, for example one you know and one you're learning. While watching, the subtitle menu (▲) has a Bottom and a Top column: put any track on either line. Each show remembers its pair.",
                ),
                (
                    SettingId::Conversion,
                    "Server conversion",
                    CONVERSIONS.iter().find(|m| m.0 == c.server_conversion).map_or("Automatic", |m| m.1).into(),
                    "Automatic: the server converts only videos this device can't play smoothly by itself.",
                ),
                (
                    SettingId::UpNext,
                    "Up next during credits",
                    on(c.up_next),
                    "When an episode's end credits start, a card shows the next episode, with Play now and Cancel.",
                ),
                (
                    SettingId::Autoplay,
                    "Autoplay next episode",
                    on(c.autoplay),
                    "The next episode starts by itself after a short countdown. Cancel stops it for that time.",
                ),
            ],
            1 => vec![
                (
                    SettingId::RemoteSetup,
                    "Set up remote",
                    if !remote::helper_up() {
                        "Needs couchfin-remote".into()
                    } else if self.remote_map.is_empty() {
                        "All buttons as they are".into()
                    } else {
                        format!("{} button(s) learned", self.remote_map.len())
                    },
                    if remote::helper_up() {
                        "Press each button of your remote once, so buttons that arrive as something else (OK, Back, Home, Menu, play/pause…) work here."
                    } else {
                        "Learning buttons needs the couchfin-remote helper running on this device (see the README)."
                    },
                ),
                (
                    SettingId::RemoteReset,
                    "Forget learned buttons",
                    String::new(),
                    "Press OK to put every remote back the way it came.",
                ),
                (SettingId::Key(0), "Up during a video", player::action_label(&k.up).into(), key_desc),
                (SettingId::Key(1), "Down during a video", player::action_label(&k.down).into(), key_desc),
                (SettingId::Key(2), "Left during a video", player::action_label(&k.left).into(), key_desc),
                (SettingId::Key(3), "Right during a video", player::action_label(&k.right).into(), key_desc),
                (
                    SettingId::Key(4),
                    "OK during a video",
                    player::action_label(&k.ok).into(),
                    "\"Show controls\" opens a bar with play/pause, seek, subtitles, audio and next episode.",
                ),
            ],
            2 => vec![
                (SettingId::Sounds, "Interface sounds", on(c.sounds), "Soft clicks when you move, select and go back."),
                (SettingId::Volume, "Sound volume", vol.into(), "How loud the interface sounds are."),
            ],
            3 => vec![
                (
                    SettingId::Size,
                    "Size",
                    SIZES
                        .iter()
                        .min_by(|a, b| (a.1 - c.ui_scale).abs().total_cmp(&(b.1 - c.ui_scale).abs()))
                        .unwrap()
                        .0
                        .into(),
                    "How big text and posters are. Choose Large or Extra large for a small TV or a far-away couch.",
                ),
                (
                    SettingId::Screensaver,
                    "Screensaver",
                    SAVER_MINS.iter().find(|m| m.1 == c.screensaver_min).map_or("Off", |m| m.0).into(),
                    "Starts when the remote hasn't been touched for a while.",
                ),
                (
                    SettingId::SaverStyle,
                    "Screensaver style",
                    SAVER_STYLES.iter().find(|m| m.0 == c.screensaver_style).map_or("Backdrops", |m| m.1).into(),
                    "Backdrops: a slideshow of your titles. Night clock: a dim clock on black that drifts slowly, easy on the eyes and on the screen.",
                ),
                (
                    SettingId::SaverPreview,
                    "Preview screensaver",
                    String::new(),
                    "Press OK to see the screensaver now; any button brings you back here.",
                ),
            ],
            4 => {
                let mut rows = vec![
                    (SettingId::Info, "Server", c.server.clone(), "The Jellyfin server Couchfin is connected to."),
                    (
                        SettingId::Profiles,
                        "Profiles",
                        on(c.profiles),
                        "A profile button on Home to switch between people who have signed in here, without signing in again.",
                    ),
                ];
                if c.profiles {
                    let locked = c.accounts.iter().any(|a| a.user_id == c.user_id && !a.pin.is_empty());
                    rows.push((
                        SettingId::SwitchUser,
                        "User",
                        c.user_name.clone(),
                        "Switch to someone else who has signed in here, or add a user with Quick Connect.",
                    ));
                    rows.push((
                        SettingId::Pin,
                        "Profile PIN",
                        on(locked),
                        "Asks for a 4-digit PIN before anyone switches to this profile. Kept on this TV only.",
                    ));
                }
                rows.push((
                    SettingId::SignOut,
                    "Sign out",
                    c.user_name.clone(),
                    "Press OK to sign this user out of this device and show a new Quick Connect code.",
                ));
                rows
            }
            _ => vec![
                (
                    SettingId::Info,
                    "Version",
                    env!("CARGO_PKG_VERSION").into(),
                    "Couchfin, a remote-first Jellyfin client.",
                ),
                (
                    SettingId::Info,
                    "Project",
                    "github.com/chengkangzai/couchfin".into(),
                    "Free and open source (MIT or Apache-2.0). Bug reports and ideas welcome.",
                ),
            ],
        }
    }

    fn render_settings(&mut self) {
        let Page::Settings { cat, focus, pane } = self.page else { return };
        let cats = Self::settings_cats();
        self.ui.set_settings_cats(ModelRc::from(Rc::new(VecModel::from(
            cats.iter().map(|c| SharedString::from(*c)).collect::<Vec<_>>(),
        ))));
        let rows = self.settings_rows(cat);
        let desc = match pane {
            0 => "Choose a category with ▲ ▼, then press ▶ or OK.".to_string(),
            2 => "▲ ▼ choose, OK to pick, Back to cancel.".to_string(),
            3 => "◀ ▶ focus, ▲ ▼ big steps. OK or Back when it's sharp.".to_string(),
            _ => {
                let (id, d) = rows.get(focus).map_or((None, ""), |r| (Some(r.0), r.3));
                let how = match id {
                    Some(SettingId::Sounds) => "  OK switches it on or off.",
                    Some(SettingId::Key(_) | SettingId::Size | SettingId::Volume) => "  Press OK to change.",
                    _ => "",
                };
                format!("{d}{how}")
            }
        };
        self.ui.set_settings_desc(desc.into());
        self.ui.set_settings(ModelRc::from(Rc::new(VecModel::from(
            rows.iter()
                .map(|(id, l, v, _)| SettingRow {
                    label: (*l).into(),
                    value: v.clone().into(),
                    kind: match id {
                        SettingId::Sounds
                        | SettingId::Profiles
                        | SettingId::UpNext
                        | SettingId::Autoplay
                        | SettingId::SecondSub
                        | SettingId::AutoKeystone
                        | SettingId::AutoFocus
                        | SettingId::ThermalFocus => "toggle",
                        SettingId::SignOut
                        | SettingId::RemoteSetup
                        | SettingId::RemoteReset
                        | SettingId::SaverPreview
                        | SettingId::FocusAdjust => "action",
                        SettingId::Info => "info",
                        _ => "choice",
                    }
                    .into(),
                })
                .collect::<Vec<_>>(),
        ))));
        if pane == 2
            && let Some((id, label, _, _)) = rows.get(focus)
            && let Some((opts, cur)) = self.setting_options(*id)
        {
            self.ui.set_settings_picker_title((*label).into());
            self.ui.set_settings_pick(self.settings_pick as i32);
            self.ui.set_settings_pick_cur(self.marked_choice(*id, cur));
            self.ui.set_settings_picker(ModelRc::from(Rc::new(VecModel::from(
                opts.into_iter().map(SharedString::from).collect::<Vec<_>>(),
            ))));
        }
        self.ui.set_settings_cat(cat as i32);
        // pane 3 (adjusting focus) looks like the options pane
        self.ui.set_settings_pane(if pane == 3 { 1 } else { pane } as i32);
        self.ui.set_settings_focus(focus as i32);
        self.ui.set_page("settings".into());
    }

    /// Which choice of a list setting gets the ✓: for Wi-Fi none, until a network is joined
    /// (the list then opens on the strongest network, but that one isn't "current").
    fn marked_choice(&self, id: SettingId, cur: usize) -> i32 {
        if matches!(id, SettingId::Wifi) && !self.wifi_nets.iter().any(|n| n.in_use) { -1 } else { cur as i32 }
    }

    /// The choices of a list setting, and which one is current. None for switches and buttons.
    fn setting_options(&self, id: SettingId) -> Option<(Vec<String>, usize)> {
        let c = &self.api.cfg;
        let near = |v: f32, list: &[f32]| {
            list.iter().enumerate().min_by(|a, b| (a.1 - v).abs().total_cmp(&(b.1 - v).abs())).map_or(0, |x| x.0)
        };
        Some(match id {
            SettingId::Key(n) => {
                let k = &c.player_keys;
                let cur = [&k.up, &k.down, &k.left, &k.right, &k.ok][n as usize];
                (
                    player::ACTIONS.iter().map(|a| a.1.to_string()).collect(),
                    player::ACTIONS.iter().position(|a| a.0 == cur.as_str()).unwrap_or(0),
                )
            }
            SettingId::Volume => {
                (VOLUMES.iter().map(|v| v.0.to_string()).collect(), near(c.sound_volume, &VOLUMES.map(|v| v.1)))
            }
            SettingId::Size => (SIZES.iter().map(|v| v.0.to_string()).collect(), near(c.ui_scale, &SIZES.map(|v| v.1))),
            SettingId::SwitchUser => {
                let mut names: Vec<String> = c.accounts.iter().map(|a| a.user_name.clone()).collect();
                names.push("Add a user…".into());
                (names, c.accounts.iter().position(|a| a.user_id == c.user_id).unwrap_or(0))
            }
            SettingId::Pin => (
                vec!["Off".into(), "Set a new PIN…".into()],
                usize::from(c.accounts.iter().any(|a| a.user_id == c.user_id && !a.pin.is_empty())),
            ),
            SettingId::SaverStyle => (
                SAVER_STYLES.iter().map(|m| m.1.to_string()).collect(),
                SAVER_STYLES.iter().position(|m| m.0 == c.screensaver_style).unwrap_or(0),
            ),
            SettingId::Screensaver => (
                SAVER_MINS.iter().map(|m| m.0.to_string()).collect(),
                SAVER_MINS.iter().position(|m| m.1 == c.screensaver_min).unwrap_or(0),
            ),
            SettingId::Conversion => (
                CONVERSIONS.iter().map(|m| m.1.to_string()).collect(),
                CONVERSIONS.iter().position(|m| m.0 == c.server_conversion).unwrap_or(0),
            ),
            SettingId::Keystone => {
                let vals = projector::keystone_values();
                let cur = projector::get_int("keystone").unwrap_or(0);
                (
                    vals.iter().map(|v| format!("{v:+}")).collect(),
                    vals.iter().position(|v| *v >= cur).unwrap_or(vals.len() / 2),
                )
            }
            SettingId::Projection => (
                projector::PROJECTION.iter().map(|s| s.to_string()).collect(),
                projector::get_int("projection").map_or(0, |v| (v - 1).max(0) as usize),
            ),
            SettingId::ColorTemp => (
                projector::COLOR_TEMP.iter().map(|s| s.to_string()).collect(),
                projector::get_int("color_temp").map_or(0, |v| (v - 1).max(0) as usize),
            ),
            SettingId::ImageMode => (
                projector::IMAGE_MODE.iter().map(|s| s.to_string()).collect(),
                projector::get_int("image_mode").map_or(0, |v| v.max(0) as usize),
            ),
            SettingId::Vpn => (
                self.vpn_tunnels
                    .iter()
                    .map(|t| format!("{}  ·  {}", t.name, if t.active { "on" } else { "off" }))
                    .collect(),
                self.vpn_tunnels.iter().position(|t| t.name == c.vpn).unwrap_or(0),
            ),
            SettingId::Wifi => {
                let mut l: Vec<String> = self.wifi_nets.iter().map(wifi::Net::label).collect();
                l.push(if self.wifi_scanning { "Looking for networks…" } else { "Scan again" }.into());
                (l, self.wifi_nets.iter().position(|n| n.in_use).unwrap_or(0))
            }
            // the light engine has no command to switch back: make it a deliberate second choice
            SettingId::HdmiInput => {
                (vec!["Stay here".into(), "Switch to HDMI (coming back restarts the projector)".into()], 0)
            }
            _ => return None,
        })
    }

    /// Settings → Account → User: picks a saved account, or (past the end of the list) starts
    /// Quick Connect for a new one; Back on that screen returns to the current user.
    fn switch_user(&mut self, i: usize) {
        let cfg = &self.api.cfg;
        if let Some(a) = cfg.accounts.get(i).cloned() {
            if a.user_id == cfg.user_id {
                self.render_settings();
                return;
            }
            self.api.cfg.use_account(&a);
            self.save_cfg();
            self.refresh_profile_chip();
            self.status(format!("Switched to {}", a.user_name));
            self.go_home();
        } else {
            self.login_return = cfg.accounts.iter().find(|a| a.user_id == cfg.user_id).cloned();
            self.stack.clear();
            self.page = Page::Home;
            quick_connect(self);
            if self.login_return.is_some() {
                self.status("Press Back to cancel");
            }
        }
    }

    /// A mouse click: put the focus where the click was, then do what OK does there.
    fn click(&mut self, what: &str, a: usize, b: usize) {
        // a click while something else has the screen goes to that first, like a key would
        if self.playing || self.wizard.is_some() || self.saver.is_some() {
            self.key("ok");
            return;
        }
        match (what, &mut self.page) {
            ("login", _) => self.login_focus = a,
            ("signinfield", _) | ("signinkey", _) | ("signinbtn", _) => {
                let Some(s) = &mut self.signin else { return };
                match what {
                    "signinfield" => {
                        s.focus = a;
                        s.kb = None;
                        self.render_signin();
                        return;
                    }
                    "signinkey" => s.kb = Some(a),
                    _ => {
                        s.kb = None;
                        s.focus = signin::BUTTON;
                    }
                }
            }
            ("profile", _) => self.picker = Some(a),
            ("chooser", _) => {
                let Some(c) = &mut self.chooser else { return };
                c.focus = a;
            }
            ("header", _) => {
                self.header_focus = Some(a);
                self.ui.set_header_focus(a as i32);
            }
            ("shelf", Page::Home) => {
                self.header_focus = None;
                self.ui.set_header_focus(-1);
                self.focus_row = a;
                if let Some(c) = self.shelf_cols.get_mut(a) {
                    *c = b;
                }
            }
            ("setcat", Page::Settings { .. }) => {
                self.page = Page::Settings { cat: a, focus: 0, pane: 0 };
                self.render_settings();
                return;
            }
            ("setrow", Page::Settings { cat, .. }) => self.page = Page::Settings { cat: *cat, focus: a, pane: 1 },
            ("setpick", Page::Settings { .. }) => self.settings_pick = a,
            ("searchkey", Page::Search { area, kb, .. }) => (*area, *kb) = (0, a),
            ("search", Page::Search { area, res, .. }) => (*area, *res) = (1, a),
            ("grid", Page::Grid { focus, zone, .. }) => (*focus, *zone) = (a, Zone::Items),
            ("detail", Page::Detail { zone, focus, .. }) => (*zone, *focus) = (0, a),
            ("cast", Page::Detail { zone, cast, .. }) => (*zone, *cast) = (1, a),
            ("similar", Page::Detail { zone, sim, .. }) => (*zone, *sim) = (2, a),
            ("season", Page::Series { season, pane, .. }) => (*season, *pane) = (a, 0),
            ("episode", Page::Series { ep, pane, .. }) => (*ep, *pane) = (a, 1),
            _ => return,
        }
        self.key("ok");
    }

    /// The mouse wheel (or a touchpad): every notch is a ▲ ▼ (◀ ▶ sideways).
    fn wheel(&mut self, dx: f32, dy: f32) {
        const NOTCH: f32 = 40.0;
        self.wheel.0 += dx;
        self.wheel.1 += dy;
        while self.wheel.1.abs() >= NOTCH {
            let up = self.wheel.1 > 0.0;
            self.wheel.1 -= NOTCH.copysign(self.wheel.1);
            self.key(if up { "up" } else { "down" });
        }
        while self.wheel.0.abs() >= NOTCH {
            let left = self.wheel.0 > 0.0;
            self.wheel.0 -= NOTCH.copysign(self.wheel.0);
            self.key(if left { "left" } else { "right" });
        }
    }

    /// The sign-in form: a password sign-in, or (server_only) a new server address.
    /// The sign-in screen's buttons: changing the server only makes sense before anyone is
    /// signed in here; Wi-Fi wherever there is Wi-Fi to set up.
    fn login_buttons(&self) -> Vec<&'static str> {
        let mut b = vec!["Sign in with a password"];
        if self.login_return.is_none() {
            b.push("Change server");
        }
        if wifi_present() {
            b.push("Wi-Fi");
        }
        // no server or network needed to show a phone's screen
        if mirror::available() {
            b.push("Screen mirroring");
        }
        b
    }

    fn show_login_buttons(&self) {
        let b: Vec<slint::SharedString> = self.login_buttons().into_iter().map(Into::into).collect();
        self.ui.set_login_buttons(ModelRc::new(VecModel::from(b)));
    }

    fn open_signin(&mut self, server_only: bool) {
        self.signin = Some(signin::SignIn::new(&self.api.cfg.server, server_only));
        self.render_signin();
    }

    fn signin_key(&mut self, k: &str) -> bool {
        let Some(s) = &mut self.signin else { return false };
        match s.press(k) {
            signin::Step::Typing => self.render_signin(),
            signin::Step::Cancel => {
                self.signin = None;
                self.ui.set_signin_open(false);
            }
            signin::Step::Submit => self.submit_signin(),
        }
        true
    }

    fn submit_signin(&mut self) {
        let Some(s) = &mut self.signin else { return };
        s.busy = true;
        s.error.clear();
        if let Some(ssid) = s.wifi.clone() {
            let pw = s.fields[signin::PASSWORD].clone();
            let net = self.wifi_nets.iter().find(|n| n.ssid == ssid).cloned().unwrap_or(wifi::Net {
                ssid,
                signal: 0,
                secure: true,
                in_use: false,
                known: false,
            });
            // typing a password replaces whatever was saved
            let net = wifi::Net { known: false, ..net };
            self.render_signin();
            self.wifi_connect(net, Some(pw));
            return;
        }
        let (url, server_only) = (s.server_url(), s.server_only);
        let (user, pass) = (s.fields[signin::USER].trim().to_string(), s.fields[signin::PASSWORD].clone());
        let mut cfg = self.api.cfg.clone();
        let new_server = cfg.server != url;
        cfg.server = url;
        cfg.token.clear();
        // someone else is still signed in here: this sign-in is its own device (see Account)
        if !new_server && (self.login_return.is_some() || !cfg.accounts.is_empty()) {
            cfg.device_id = cfg.new_device_id();
        }
        self.render_signin();
        spawn(
            async move {
                let mut api = Jellyfin::new(cfg);
                let name =
                    api.server_name().await.map_err(|e| format!("Can't reach a Jellyfin server there: {e:#}"))?;
                if !server_only {
                    api.login_password(&user, &pass).await.map_err(|e| {
                        let e = format!("{e:#}");
                        if e.contains("401") { "Wrong user name or password".to_string() } else { e }
                    })?;
                }
                Ok::<_, String>((api.cfg, name))
            },
            move |app, r| match r {
                Err(e) => {
                    if let Some(s) = &mut app.signin {
                        s.busy = false;
                        s.error = e;
                    }
                    app.render_signin();
                }
                Ok((cfg, name)) => {
                    let c = &mut app.api.cfg;
                    if c.server != cfg.server {
                        // the accounts kept here belong to the old server
                        c.accounts.clear();
                        c.server = cfg.server;
                    }
                    app.signin = None;
                    app.ui.set_signin_open(false);
                    if server_only {
                        c.token.clear();
                        app.save_cfg();
                        app.status(format!("Connected to {name}"));
                        quick_connect(app);
                        return;
                    }
                    let c = &mut app.api.cfg;
                    c.token = cfg.token;
                    c.user_id = cfg.user_id;
                    c.user_name = cfg.user_name;
                    c.device_id = cfg.device_id;
                    c.remember_account();
                    app.save_cfg();
                    app.login_gen += 1; // the Quick Connect code on screen is no longer wanted
                    LOGIN_GEN.store(app.login_gen, std::sync::atomic::Ordering::Relaxed);
                    app.login_return = None;
                    app.refresh_profile_chip();
                    app.go_home();
                }
            },
        );
    }

    fn render_signin(&mut self) {
        let Some(s) = &self.signin else {
            self.ui.set_signin_open(false);
            return;
        };
        // a Wi-Fi password is typed letter by letter with the remote: show it
        let shown = |i: usize| -> SharedString {
            if i == signin::PASSWORD && s.wifi.is_none() {
                "•".repeat(s.fields[i].chars().count()).into()
            } else {
                s.fields[i].clone().into()
            }
        };
        let fields: Vec<SharedString> = (0..3).map(shown).collect();
        self.ui.set_signin_fields(ModelRc::from(Rc::new(VecModel::from(fields))));
        let keys: Vec<SharedString> = (0..4 * signin::COLS + signin::WIDE.len())
            .map(|i| {
                match s.key_at(i).as_str() {
                    "shift" => "⇧ Shift".to_string(),
                    "symbols" => {
                        if s.symbols {
                            "ABC".into()
                        } else {
                            "#+=".into()
                        }
                    }
                    "space" => "Space".into(),
                    "del" => "⌫".into(),
                    "done" => "Done".into(),
                    c => c.to_string(),
                }
                .into()
            })
            .collect();
        self.ui.set_signin_keys(ModelRc::from(Rc::new(VecModel::from(keys))));
        self.ui.set_signin_server_only(s.server_only);
        self.ui.set_signin_wifi(s.wifi.clone().unwrap_or_default().into());
        self.ui.set_signin_focus(s.focus as i32);
        self.ui.set_signin_kb(s.kb.map_or(-1, |k| k as i32));
        self.ui.set_signin_upper(s.upper);
        self.ui.set_signin_error(s.error.clone().into());
        self.ui.set_signin_busy(s.busy);
        self.ui.set_signin_open(true);
    }

    /// Settings → Remote → Set up remote.
    fn open_remote_setup(&mut self) {
        if !remote::helper_up() {
            self.status("Learning buttons needs the couchfin-remote helper (see the README)");
            return;
        }
        let Some(rt) = RT.get() else { return };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        rt.spawn(remote::session(rx, |m| {
            let _ = slint::invoke_from_event_loop(move || with_app(|a| a.remote_msg(m)));
        }));
        self.start_wizard(Some(tx));
    }

    fn start_wizard(&mut self, tx: Option<tokio::sync::mpsc::UnboundedSender<String>>) {
        self.wizard = Some(remote::Wizard::new(self.remote_map.clone()));
        self.remote_tx = tx;
        self.remote_saving = None;
        self.remote_last = std::time::Instant::now();
        self.remote_timer.start(slint::TimerMode::Repeated, Duration::from_secs(5), || {
            with_app(|a| {
                if a.wizard.is_some() && a.remote_last.elapsed() > Duration::from_secs(60) {
                    a.close_remote(Some("Remote setup closed: no button for a minute".into()));
                }
            })
        });
        self.render_remote();
    }

    fn remote_msg(&mut self, m: remote::Msg) {
        match m {
            remote::Msg::Map(map) => {
                if let Some(w) = &mut self.wizard {
                    w.set_existing(map.clone());
                }
                self.remote_map = map;
            }
            remote::Msg::Key(raw) => {
                let Some(w) = &mut self.wizard else { return };
                if self.remote_saving.is_some() {
                    return;
                }
                self.remote_last = std::time::Instant::now();
                match w.press(raw) {
                    remote::Outcome::Continue => {
                        self.sounds.play(sound::Sfx::Move);
                        self.render_remote();
                    }
                    remote::Outcome::Save(map) => {
                        if let Some(tx) = &self.remote_tx {
                            let _ = tx.send(remote::set_cmd(&map));
                        }
                        self.remote_saving = Some(map);
                        self.render_remote();
                    }
                    remote::Outcome::Cancel => self.close_remote(None),
                }
            }
            remote::Msg::Ok => {
                if let Some(map) = self.remote_saving.take() {
                    let n = map.len();
                    self.remote_map = map;
                    self.close_remote(Some(if n == 0 {
                        "Saved: every button already works".into()
                    } else {
                        format!("Saved: {n} button(s) learned")
                    }));
                }
            }
            remote::Msg::Error(e) => {
                if self.wizard.is_some() {
                    self.close_remote(Some(format!("Remote setup: {e}")));
                }
            }
            remote::Msg::Closed => {
                if self.wizard.is_some() {
                    self.close_remote(Some("Remote setup: lost the couchfin-remote helper".into()));
                }
            }
        }
    }

    fn close_remote(&mut self, note: Option<String>) {
        self.wizard = None;
        self.remote_tx = None; // ends the helper session
        self.remote_saving = None;
        self.remote_timer.stop();
        self.ui.set_remote_open(false);
        if matches!(self.page, Page::Settings { .. }) {
            self.render_settings();
        }
        if let Some(n) = note {
            self.status(n);
        }
    }

    fn render_remote(&mut self) {
        let Some(w) = &self.wizard else { return };
        let phase = match w.phase {
            remote::Phase::Intro { .. } => "intro",
            remote::Phase::Learning => "learn",
            remote::Phase::Summary { .. } => "summary",
        };
        let states: Vec<SharedString> = (0..remote::STEPS.len())
            .map(|j| {
                match phase {
                    "intro" => "wait",
                    _ if phase == "summary" || j < w.i => {
                        if w.got[j].is_some() {
                            "done"
                        } else {
                            "skip"
                        }
                    }
                    _ if j == w.i => "now",
                    _ => "wait",
                }
                .into()
            })
            .collect();
        self.ui.set_remote_states(ModelRc::from(Rc::new(VecModel::from(states))));
        self.ui.set_remote_phase(phase.into());
        self.ui.set_remote_msg(w.msg.clone().into());
        self.ui.set_remote_saving(self.remote_saving.is_some());
        self.ui.set_remote_can_skip(phase == "learn" && w.can_skip());
        match w.phase {
            remote::Phase::Intro { focus } => {
                self.ui.set_remote_title("Teach Couchfin your remote".into());
                self.ui.set_remote_focus(focus as i32);
            }
            remote::Phase::Summary { focus } => {
                self.ui.set_remote_title("All set?".into());
                self.ui.set_remote_focus(focus as i32);
                let rows: Vec<RemoteRow> = w
                    .summary()
                    .into_iter()
                    .map(|(st, v)| RemoteRow { glyph: st.glyph.into(), label: st.label.into(), value: v.into() })
                    .collect();
                self.ui.set_remote_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
            }
            remote::Phase::Learning => {
                let st = &remote::STEPS[w.i];
                self.ui.set_remote_key_glyph(st.glyph.into());
                self.ui.set_remote_key_label(st.label.into());
                self.ui.set_remote_step(format!("Button {} of {}", w.i + 1, remote::STEPS.len()).into());
                self.ui.set_remote_step_done(w.i as i32);
            }
        }
        self.ui.set_remote_open(true);
    }

    /// Settings → Remote → Forget learned buttons.
    fn reset_remote(&mut self) {
        if !remote::helper_up() {
            self.status("The couchfin-remote helper isn't running");
            return;
        }
        spawn(remote::send_once(remote::set_cmd(&[])), |a, r| match r {
            Ok(()) => {
                a.remote_map.clear();
                a.render_settings();
                a.status("Every remote is back the way it came");
            }
            Err(e) => a.status(format!("Couldn't reset the remote: {e}")),
        });
    }

    /// The profile button on Home: name, initial and colour of who is signed in.
    fn refresh_profile_chip(&mut self) {
        let c = &self.api.cfg;
        self.ui.set_user(c.user_name.clone().into());
        self.ui.set_user_initial(profile_initial(&c.user_name).into());
        self.ui.set_user_tint(profile_tint(&c.user_name));
        self.ui.set_profiles_on(c.profiles);
    }

    /// "Who's watching?": everyone signed in here, then Add profile.
    fn open_profiles(&mut self) {
        let c = &self.api.cfg;
        let mut list: Vec<Profile> = c
            .accounts
            .iter()
            .map(|a| Profile {
                name: a.user_name.clone().into(),
                initial: profile_initial(&a.user_name).into(),
                tint: profile_tint(&a.user_name),
                locked: !a.pin.is_empty(),
                current: a.user_id == c.user_id,
                add: false,
            })
            .collect();
        list.push(Profile { name: "Add profile".into(), add: true, ..Default::default() });
        let focus = c.accounts.iter().position(|a| a.user_id == c.user_id).unwrap_or(0);
        self.picker = Some(focus);
        self.ui.set_profiles(ModelRc::from(Rc::new(VecModel::from(list))));
        self.ui.set_profiles_focus(focus as i32);
        self.ui.set_profiles_open(true);
    }

    fn close_profiles(&mut self) {
        self.picker = None;
        self.ui.set_profiles_open(false);
    }

    fn profiles_key(&mut self, k: &str) -> bool {
        let Some(f) = self.picker else { return false };
        let n = self.api.cfg.accounts.len() + 1;
        match k {
            "left" => self.picker = Some(f.saturating_sub(1)),
            "right" => self.picker = Some((f + 1).min(n - 1)),
            "back" | "home" => self.close_profiles(),
            "ok" => {
                self.close_profiles();
                self.pick_profile(f);
                return true;
            }
            _ => return true,
        }
        if let Some(f) = self.picker {
            self.ui.set_profiles_focus(f as i32);
        }
        true
    }

    /// Switches to saved account `i` (past the end: add one), asking for its PIN if it has one.
    fn pick_profile(&mut self, i: usize) {
        let c = &self.api.cfg;
        match c.accounts.get(i) {
            Some(a) if !a.pin.is_empty() && a.user_id != c.user_id => {
                let title = format!("Enter {}'s PIN", a.user_name);
                self.open_pin(PinMode::Unlock(i), title);
            }
            _ => self.switch_user(i),
        }
    }

    fn open_pin(&mut self, mode: PinMode, title: String) {
        self.pin = Some(PinPad { mode, digits: String::new(), cur: 0 });
        self.ui.set_pin_title(title.into());
        self.ui.set_pin_error("".into());
        self.ui.set_pin_open(true);
        self.render_pin();
    }

    fn render_pin(&mut self) {
        if let Some(p) = &self.pin {
            self.ui.set_pin_len(p.digits.len() as i32);
            self.ui.set_pin_cur(p.cur as i32);
        }
    }

    fn close_pin(&mut self) {
        self.pin = None;
        self.ui.set_pin_open(false);
    }

    /// PIN pad: ▲ ▼ pick the digit, OK (or ▶) takes it, ◀ deletes; number keys type directly.
    /// Back with nothing typed cancels.
    fn pin_key(&mut self, k: &str) -> bool {
        let Some(p) = self.pin.as_mut() else { return false };
        let typed = match p.press(k) {
            PinStep::Cancel => {
                self.close_pin();
                return true;
            }
            PinStep::Typing => {
                self.ui.set_pin_error("".into());
                self.render_pin();
                return true;
            }
            PinStep::Done(d) => d,
        };
        let mode = p.mode.clone();
        match mode {
            PinMode::Unlock(i) => {
                let ok = self.api.cfg.accounts.get(i).is_some_and(|a| a.pin == a.pin_hash(&typed));
                if ok {
                    self.close_pin();
                    self.switch_user(i);
                    return true;
                }
                self.ui.set_pin_error("Wrong PIN — try again".into());
            }
            PinMode::Set => {
                if let Some(p) = self.pin.as_mut() {
                    p.mode = PinMode::Confirm(typed);
                }
                self.ui.set_pin_title("Type the same PIN again".into());
                self.ui.set_pin_error("".into());
            }
            PinMode::Confirm(first) => {
                if first != typed {
                    if let Some(p) = self.pin.as_mut() {
                        p.mode = PinMode::Set;
                    }
                    self.ui.set_pin_title("Choose a 4-digit PIN".into());
                    self.ui.set_pin_error("The two PINs were different — start again".into());
                } else {
                    let c = &mut self.api.cfg;
                    let me = c.user_id.clone();
                    if let Some(a) = c.accounts.iter_mut().find(|a| a.user_id == me) {
                        a.pin = a.pin_hash(&typed);
                    }
                    self.close_pin();
                    if self.save_cfg() {
                        self.status("PIN set: it is asked before switching to this profile");
                    }
                    self.render_settings();
                    return true;
                }
            }
        }
        self.render_pin();
        true
    }

    /// Runs the command configured for `event` in "hooks" (see `Config::hooks`), if any.
    fn hook(&self, event: &str) {
        let Some(cmd) = self.api.cfg.hooks.get(event).filter(|c| !c.trim().is_empty()).cloned() else { return };
        eprintln!("[hook] {event}: {cmd}");
        #[cfg(test)]
        HOOKS_RUN.with(|h| h.borrow_mut().push(cmd));
        #[cfg(not(test))]
        std::thread::spawn(move || {
            if let Err(e) = std::process::Command::new("sh").arg("-c").arg(&cmd).status() {
                eprintln!("[hook] {cmd}: {e}");
            }
        });
    }

    /// Back to a fresh home screen (after the user changed).
    fn go_home(&mut self) {
        self.stack.clear();
        self.nav_gen += 1;
        self.page = Page::Home;
        // nothing of the previous user stays on screen while the new home loads
        self.show_home(vec![]);
        self.ui.set_hero_title("".into());
        self.ui.set_hero_subtitle("".into());
        self.ui.set_hero_meta("".into());
        self.ui.set_hero_overview("".into());
        self.ui.set_hero_has_backdrop(false);
        self.hero_url.clear();
        self.focus_row = 0;
        self.header_focus = None;
        self.ui.set_header_focus(-1);
        self.ui.set_page("home".into());
        self.load_home();
    }

    /// Remote in Settings: ▲ ▼ move, ◀ ▶ move between the two panels only, OK acts on the
    /// highlighted setting (flip a switch, or open its list of choices). Left/right never change
    /// a value, so moving around can't change a setting by accident.
    fn settings_key(&mut self, k: &str) -> bool {
        let Page::Settings { cat, focus, pane } = self.page else { return false };
        let n_cats = Self::settings_cats().len();
        if pane == 0 {
            match k {
                "up" if cat > 0 => self.page = Page::Settings { cat: cat - 1, focus: 0, pane },
                "down" if cat + 1 < n_cats => self.page = Page::Settings { cat: cat + 1, focus: 0, pane },
                "right" | "ok" => self.page = Page::Settings { cat, focus: 0, pane: 1 },
                "up" | "down" | "left" => return true,
                _ => return false,
            }
            if let Page::Settings { cat, .. } = self.page {
                match Self::settings_cats().get(cat) {
                    Some(&"Wi-Fi") => self.wifi_scan(),
                    Some(&"VPN") => self.vpn_refresh(),
                    _ => {}
                }
            }
            self.render_settings();
            return true;
        }
        if pane == 3 {
            let step = match k {
                "left" => -projector::FOCUS_FINE,
                "right" => projector::FOCUS_FINE,
                "down" => -projector::FOCUS_COARSE,
                "up" => projector::FOCUS_COARSE,
                "ok" | "back" => {
                    self.page = Page::Settings { cat, focus, pane: 1 };
                    self.render_settings();
                    return true;
                }
                _ => return false,
            };
            if let Err(e) = projector::focus_step(step) {
                self.status(format!("Couldn't focus: {e}"));
            }
            self.render_settings();
            return true;
        }
        let rows = self.settings_rows(cat);
        let id = rows[focus].0;
        if pane == 2 {
            let n = self.setting_options(id).map_or(0, |o| o.0.len());
            match k {
                "up" => self.settings_pick = self.settings_pick.saturating_sub(1),
                "down" => self.settings_pick = (self.settings_pick + 1).min(n.saturating_sub(1)),
                "pageup" => self.settings_pick = self.settings_pick.saturating_sub(5),
                "pagedown" => self.settings_pick = (self.settings_pick + 5).min(n.saturating_sub(1)),
                "back" | "left" => self.page = Page::Settings { cat, focus, pane: 1 },
                "ok" if id == SettingId::SwitchUser => {
                    self.page = Page::Settings { cat, focus, pane: 1 };
                    self.render_settings();
                    self.pick_profile(self.settings_pick);
                    return true;
                }
                "ok" if id == SettingId::Wifi => {
                    self.page = Page::Settings { cat, focus, pane: 1 };
                    self.render_settings();
                    self.wifi_choose(self.settings_pick);
                    return true;
                }
                "ok" if id == SettingId::Vpn => {
                    self.page = Page::Settings { cat, focus, pane: 1 };
                    if let Some(t) = self.vpn_tunnels.get(self.settings_pick).cloned() {
                        self.api.cfg.vpn = t.name.clone();
                        self.save_cfg();
                        self.vpn_switch(&t.name, !t.active);
                    }
                    self.render_settings();
                    return true;
                }
                "ok" if id == SettingId::Pin => {
                    self.page = Page::Settings { cat, focus, pane: 1 };
                    if self.settings_pick == 0 {
                        let c = &mut self.api.cfg;
                        let me = c.user_id.clone();
                        c.accounts.iter_mut().filter(|a| a.user_id == me).for_each(|a| a.pin.clear());
                        self.after_setting_change();
                        self.status("PIN removed");
                    } else {
                        self.render_settings();
                        self.open_pin(PinMode::Set, "Choose a 4-digit PIN".into());
                    }
                    return true;
                }
                "ok" => {
                    self.set_option(id, self.settings_pick);
                    self.page = Page::Settings { cat, focus, pane: 1 };
                    self.after_setting_change();
                    return true;
                }
                "right" => return true,
                _ => return false,
            }
            self.render_settings();
            return true;
        }
        match k {
            "up" if focus > 0 => self.page = Page::Settings { cat, focus: focus - 1, pane },
            "down" if focus + 1 < rows.len() => self.page = Page::Settings { cat, focus: focus + 1, pane },
            "up" | "down" | "right" => return true,
            "back" | "left" => self.page = Page::Settings { cat, focus, pane: 0 },
            "ok" => match id {
                SettingId::Sounds => {
                    self.api.cfg.sounds = !self.api.cfg.sounds;
                    self.after_setting_change();
                    return true;
                }
                SettingId::SecondSub => {
                    self.api.cfg.second_subtitle = Some(!self.api.cfg.second_sub_on());
                    self.after_setting_change();
                    return true;
                }
                SettingId::UpNext => {
                    self.api.cfg.up_next = !self.api.cfg.up_next;
                    self.after_setting_change();
                    return true;
                }
                SettingId::Autoplay => {
                    self.api.cfg.autoplay = !self.api.cfg.autoplay;
                    self.after_setting_change();
                    return true;
                }
                SettingId::Profiles => {
                    self.api.cfg.profiles = !self.api.cfg.profiles;
                    self.after_setting_change();
                    self.refresh_profile_chip();
                    return true;
                }
                SettingId::SignOut => {
                    let cfg = &mut self.api.cfg;
                    let me = cfg.user_id.clone();
                    cfg.accounts.retain(|a| a.user_id != me);
                    cfg.token.clear();
                    cfg.user_id.clear();
                    cfg.user_name.clear();
                    let _ = cfg.save();
                    self.stack.clear();
                    self.page = Page::Home;
                    quick_connect(self);
                    return true;
                }
                SettingId::Info => return true,
                SettingId::RemoteSetup => {
                    self.open_remote_setup();
                    return true;
                }
                SettingId::RemoteReset => {
                    self.reset_remote();
                    return true;
                }
                SettingId::SaverPreview => {
                    self.saver_preview = true;
                    self.start_saver();
                    return true;
                }
                SettingId::AutoKeystone | SettingId::AutoFocus | SettingId::ThermalFocus => {
                    let attr = match id {
                        SettingId::AutoKeystone => "auto_keystone",
                        SettingId::AutoFocus => "autofocus",
                        _ => "thermal_focus",
                    };
                    if let Err(e) = projector::toggle(attr) {
                        self.status(format!("Couldn't change it: {e}"));
                    }
                }
                SettingId::FocusAdjust => self.page = Page::Settings { cat, focus, pane: 3 },
                SettingId::Wifi => {
                    self.wifi_scan();
                    self.settings_pick = self.setting_options(id).map_or(0, |o| o.1);
                    self.page = Page::Settings { cat, focus, pane: 2 };
                }
                SettingId::Vpn => match self.vpn_tunnels.len() {
                    0 => {
                        self.open_vpn_import();
                        return true;
                    }
                    1 => {
                        let t = self.vpn_tunnels[0].clone();
                        if self.api.cfg.vpn != t.name {
                            self.api.cfg.vpn = t.name.clone();
                            self.save_cfg();
                        }
                        self.vpn_switch(&t.name, !t.active);
                    }
                    _ => {
                        self.settings_pick = self.setting_options(id).map_or(0, |o| o.1);
                        self.page = Page::Settings { cat, focus, pane: 2 };
                    }
                },
                SettingId::VpnFirst => {
                    self.api.cfg.vpn_first = !self.api.cfg.vpn_first;
                    self.after_setting_change();
                    return true;
                }
                SettingId::VpnAdd => {
                    self.open_vpn_import();
                    return true;
                }
                SettingId::VpnRemove => {
                    self.vpn_remove();
                    return true;
                }
                _ => {
                    self.settings_pick = self.setting_options(id).map_or(0, |o| o.1);
                    self.page = Page::Settings { cat, focus, pane: 2 };
                }
            },
            _ => return false,
        }
        self.render_settings();
        true
    }

    fn set_option(&mut self, id: SettingId, i: usize) {
        let cfg = &mut self.api.cfg;
        match id {
            SettingId::Key(n) => {
                let slot = match n {
                    0 => &mut cfg.player_keys.up,
                    1 => &mut cfg.player_keys.down,
                    2 => &mut cfg.player_keys.left,
                    3 => &mut cfg.player_keys.right,
                    _ => &mut cfg.player_keys.ok,
                };
                if let Some(a) = player::ACTIONS.get(i) {
                    *slot = a.0.to_string();
                }
            }
            SettingId::Volume => cfg.sound_volume = VOLUMES[i.min(VOLUMES.len() - 1)].1,
            SettingId::Size => cfg.ui_scale = SIZES[i.min(SIZES.len() - 1)].1,
            SettingId::Conversion => cfg.server_conversion = CONVERSIONS[i.min(CONVERSIONS.len() - 1)].0.into(),
            SettingId::Screensaver => cfg.screensaver_min = SAVER_MINS[i.min(SAVER_MINS.len() - 1)].1,
            SettingId::SaverStyle => cfg.screensaver_style = SAVER_STYLES[i.min(SAVER_STYLES.len() - 1)].0.into(),
            SettingId::Keystone | SettingId::Projection | SettingId::ColorTemp | SettingId::ImageMode => {
                let r = match id {
                    SettingId::Keystone => {
                        let v = projector::keystone_values();
                        // a manual value only sticks with automatic keystone off
                        let _ = projector::set("auto_keystone", 0);
                        projector::set("keystone", v[i.min(v.len() - 1)])
                    }
                    SettingId::Projection => projector::set("projection", i.min(3) + 1),
                    SettingId::ColorTemp => projector::set("color_temp", i.min(2) + 1),
                    _ => projector::set("image_mode", i.min(2)),
                };
                if let Err(e) = r {
                    self.status(format!("Couldn't change it: {e}"));
                }
            }
            SettingId::HdmiInput if i == 1 => {
                if let Err(e) = projector::set("hdmi_input", 1) {
                    self.status(format!("Couldn't switch: {e}"));
                }
            }
            _ => {}
        }
    }

    fn after_setting_change(&mut self) {
        self.save_cfg();
        self.arm_saver();
        self.sounds.set(self.api.cfg.sounds, self.api.cfg.sound_volume);
        self.apply_scale();
        self.render_settings();
    }

    /// Pushes Settings → Display → Size to the UI (sizes and how many columns fit).
    fn apply_scale(&mut self) {
        set_scale(self.api.cfg.ui_scale);
        self.ui.global::<Theme>().set_scale(sc());
        self.ui.set_grid_cols(grid_cols() as i32);
        self.ui.set_grid_poster_w(grid_poster_w());
        self.ui.set_home_poster_w(home_poster_w());
        self.ui.set_show_card_w(show_card_w());
        self.ui.set_search_res_cols(res_cols() as i32);
    }

    // ---------------------------------------------------------------- grid
    fn open_grid(&mut self, lib: Item) {
        let (api, nav) = (self.api.clone(), self.nav_gen);
        let (title, key) = (lib.title.clone(), lib.id.clone());
        self.status("Loading…");
        spawn(async move { api.library(&lib).await }, move |app, r| match r {
            _ if app.nav_gen != nav => {}
            Ok(mut items) if !items.is_empty() => {
                app.push();
                let view = app.view_for(&key);
                let sort = app.api.cfg.library_sorts.get(&key).map(|v| Sort::from_id(v)).unwrap_or(Sort::Name);
                let letters = sort_items(&mut items, sort);
                app.page = Page::Grid {
                    title,
                    key,
                    all: items.clone(),
                    items,
                    filter: "all".into(),
                    focus: 0,
                    view,
                    sort,
                    letters,
                    zone: Zone::Items,
                    rows: vec![],
                    row: 0,
                };
                app.ui.set_status("".into());
                app.render_grid();
            }
            Ok(_) => app.status("Nothing here"),
            Err(e) => app.status(format!("Couldn't open: {e:#}")),
        });
    }

    /// A library-style page for a list of titles fetched elsewhere (a person's films…).
    fn show_list(&mut self, title: String, key: String, mut items: Vec<Item>, default_sort: Sort) {
        self.push();
        let view = self.view_for(&key);
        let sort = self.api.cfg.library_sorts.get(&key).map(|v| Sort::from_id(v)).unwrap_or(default_sort);
        let letters = sort_items(&mut items, sort);
        self.page = Page::Grid {
            title,
            key,
            all: items.clone(),
            items,
            filter: "all".into(),
            focus: 0,
            view,
            sort,
            letters,
            zone: Zone::Items,
            rows: vec![],
            row: 0,
        };
        self.render_grid();
    }

    fn view_for(&self, key: &str) -> View {
        self.api.cfg.library_views.get(key).map(|v| View::from_id(v)).unwrap_or(View::Grid)
    }

    fn render_grid(&mut self) {
        self.epoch += 1;
        let Page::Grid { title, key, items, focus, view, sort, letters, zone, .. } = &self.page else { return };
        let (title, n, focus, view, zone) = (title.clone(), items.len(), *focus, *view, *zone);
        let sort_label = if key == "history" { "" } else { sort.label() };
        let filter_label = match &self.page {
            Page::Grid { key, .. } if key == "history" => String::new(),
            Page::Grid { all, filter, .. } => {
                filter_options(all).into_iter().find(|f| &f.0 == filter).map(|f| f.1).unwrap_or_default()
            }
            _ => String::new(),
        };
        self.ui.set_grid_filter(filter_label.into());
        let letter_model: Vec<SharedString> = letters.iter().map(|l| l.0.clone().into()).collect();
        self.ui.set_grid_title(title.into());
        self.ui.set_grid_count(n as i32);
        self.ui.set_grid_view(view.id().into());
        self.ui.set_grid_sort(sort_label.into());
        self.ui.set_grid_letters(ModelRc::from(Rc::new(VecModel::from(letter_model))));
        self.set_grid_zone(zone);
        self.grid_window = (usize::MAX, 0);
        if view == View::Showcase {
            // the banner's backdrop is per page; start clean so the home one never shows here
            self.hero_url.clear();
            self.hero_shown = false;
            self.ui.set_hero_has_backdrop(false);
        }
        self.ui.set_page("grid".into());
        if view == View::Showcase {
            self.render_showcase();
        } else {
            self.update_grid(focus);
        }
    }

    /// Builds the Showcase rows' models (cards use the 16:9 pictures).
    fn render_showcase(&mut self) {
        let Page::Grid { items, rows, sort, key, .. } = &mut self.page else { return };
        if rows.is_empty() {
            *rows = build_rows(items, *sort, key == "history");
        }
        let (items, rows) = (items.clone(), rows.clone());
        self.show_models.clear();
        let mut shelves = vec![];
        for (r, row) in rows.iter().enumerate() {
            let cards: Vec<Card> = row
                .idx
                .iter()
                .enumerate()
                .map(|(c, &i)| {
                    let it = &items[i];
                    let mut card = self.card(it, c);
                    let img = self.images.get(&it.thumb).cloned();
                    card.has_img = img.is_some();
                    card.img = img.unwrap_or_default();
                    card
                })
                .collect();
            let m = Rc::new(VecModel::from(cards));
            shelves.push(Shelf {
                title: row.title.clone().into(),
                wide: true,
                items: ModelRc::from(m.clone()),
                col: row.col as i32,
                y: r as f32 * show_row_h(),
                scroll_x: 0.0,
            });
            self.show_models.push(m);
        }
        self.show_rows_model.set_vec(shelves);
        self.update_showcase();
    }

    /// Moves the Showcase to its focused row and card: rows above slide away, the focused card
    /// sits at the left like Netflix, and the banner shows it.
    fn update_showcase(&mut self) {
        let Page::Grid { items, rows, row, focus, .. } = &mut self.page else { return };
        let Some(cur) = rows.get(*row) else { return };
        *focus = cur.idx.get(cur.col).copied().unwrap_or(0);
        let (r, it) = (*row, items.get(*focus).cloned());
        let step = show_card_w() + GAP;
        let visible = ((SCREEN_W - MARGIN) / step).ceil() as usize + 1;
        // pictures for the focused row and the one below it
        let mut wants = vec![];
        for rr in r..(r + 2).min(rows.len()) {
            let col = rows[rr].col;
            for c in col.saturating_sub(1)..(col + visible).min(rows[rr].idx.len()) {
                wants.push((items[rows[rr].idx[c]].thumb.clone(), rr, c));
            }
        }
        let cols: Vec<usize> = rows.iter().map(|x| x.col).collect();
        for (i, col) in cols.into_iter().enumerate() {
            if let Some(mut sh) = self.show_rows_model.row_data(i) {
                sh.col = col as i32;
                sh.scroll_x = col as f32 * step;
                self.show_rows_model.set_row_data(i, sh);
            }
        }
        self.ui.set_show_row(r as i32);
        self.ui.set_show_scroll(r as f32 * show_row_h());
        for (u, rr, c) in wants {
            self.want_image(&u, ImgSlot::Show(rr, c), c);
        }
        if let Some(it) = it {
            self.set_hero(&it);
        }
    }

    fn set_grid_zone(&mut self, zone: Zone) {
        let (name, chip, letter) = match zone {
            Zone::Items => ("items", -1, -1),
            Zone::Bar(c) | Zone::Menu(c, _) => ("bar", c as i32, -1),
            Zone::Rail(l) => ("rail", -1, l as i32),
        };
        self.ui.set_grid_zone(name.into());
        self.ui.set_grid_chip(chip);
        let (menu, sel, cur, opts): (i32, usize, usize, Vec<String>) = match (zone, &self.page) {
            (Zone::Menu(1, sel), Page::Grid { all, filter, .. }) => {
                let f = filter_options(all);
                (1, sel, f.iter().position(|x| &x.0 == filter).unwrap_or(0), f.into_iter().map(|x| x.1).collect())
            }
            (Zone::Menu(2, sel), Page::Grid { sort, .. }) => (
                2,
                sel,
                Sort::ALL.iter().position(|x| x == sort).unwrap_or(0),
                Sort::ALL.iter().map(|x| x.label().to_string()).collect(),
            ),
            (Zone::Menu(_, sel), Page::Grid { view, .. }) => (
                3,
                sel,
                View::ALL.iter().position(|x| x == view).unwrap_or(0),
                View::ALL.iter().map(|x| x.label().to_string()).collect(),
            ),
            _ => (-1, 0, 0, vec![]),
        };
        self.ui.set_grid_menu(menu);
        self.ui.set_grid_menu_sel(sel as i32);
        self.ui.set_grid_menu_cur(cur as i32);
        self.ui.set_grid_menu_items(ModelRc::from(Rc::new(VecModel::from(
            opts.into_iter().map(SharedString::from).collect::<Vec<_>>(),
        ))));
        if letter >= 0 {
            self.ui.set_grid_letter(letter);
        }
    }

    /// The rail letter that the item at `focus` is filed under.
    fn letter_of(letters: &[(String, usize)], focus: usize) -> usize {
        letters.iter().rposition(|l| l.1 <= focus).unwrap_or(0)
    }

    fn update_grid(&mut self, focus: usize) {
        let Page::Grid { items, view, letters, .. } = &self.page else { return };
        self.ui.set_grid_letter(Self::letter_of(letters, focus) as i32);
        let view = *view;
        let cols = view.cols();
        let row = focus / cols;
        // rows kept in the model behind / ahead of the focused one
        let (behind, ahead) = match view {
            View::Grid => (2, 4),
            View::List | View::Showcase => (3, 6),
        };
        let lo = row.saturating_sub(behind) * cols;
        let hi = ((row + ahead) * cols).min(items.len());
        let focused = items.get(focus).cloned();
        if (lo, hi) != self.grid_window {
            // copy just the visible slice (a library can hold thousands of items)
            let visible: Vec<Item> = items[lo..hi].to_vec();
            self.grid_window = (lo, hi);
            let cards: Vec<_> = visible.iter().enumerate().map(|(i, it)| self.card(it, lo + i)).collect();
            self.grid_model.set_vec(cards);
            for (i, it) in visible.iter().enumerate() {
                self.want_image(&it.image, ImgSlot::Grid(lo + i), lo + i);
            }
        }
        self.ui.set_grid_focus(focus as i32);
        let scroll = match view {
            View::Grid => row as f32 * grid_row_h() - 150.0,
            _ => row as f32 * list_row_h() - list_row_h(),
        };
        self.ui.set_grid_scroll(scroll.max(0.0));
        let _ = focused;
    }

    fn grid_key(&mut self, k: &str) -> bool {
        let Page::Grid { key, items, all, filter, focus, view, sort, letters, zone, rows, row, .. } = &mut self.page
        else {
            return false;
        };
        let history = key == "history";
        match *zone {
            Zone::Bar(c) => {
                // History has no Filter or Sort button
                let skip = |c: usize| history && (c == 1 || c == 2);
                let nz = match k {
                    "left" => (0..c).rev().find(|&x| !skip(x)).map(Zone::Bar),
                    "right" => (c + 1..4).find(|&x| !skip(x)).map(Zone::Bar),
                    "down" | "back" => Some(Zone::Items),
                    "up" => None,
                    "ok" if c == 0 => {
                        let scope = Scope { title: self.ui.get_grid_title().to_string(), items: all.clone() };
                        self.open_search_in(String::new(), Some(Rc::new(scope)));
                        return true;
                    }
                    // open the dropdown on the current choice
                    "ok" if c == 1 => {
                        Some(Zone::Menu(1, filter_options(all).iter().position(|x| &x.0 == filter).unwrap_or(0)))
                    }
                    "ok" if c == 2 => Some(Zone::Menu(2, Sort::ALL.iter().position(|x| x == sort).unwrap_or(0))),
                    "ok" => Some(Zone::Menu(3, View::ALL.iter().position(|x| x == view).unwrap_or(0))),
                    _ => return false,
                };
                if let Some(z) = nz {
                    *zone = z;
                    self.set_grid_zone(z);
                }
                return true;
            }
            Zone::Menu(c, sel) => {
                let n_opts = match c {
                    1 => filter_options(all).len(),
                    2 => Sort::ALL.len(),
                    _ => View::ALL.len(),
                };
                match k {
                    "up" => *zone = Zone::Menu(c, sel.saturating_sub(1)),
                    "down" => *zone = Zone::Menu(c, (sel + 1).min(n_opts - 1)),
                    "pageup" => *zone = Zone::Menu(c, sel.saturating_sub(6)),
                    "pagedown" => *zone = Zone::Menu(c, (sel + 6).min(n_opts - 1)),
                    "back" | "left" | "right" => *zone = Zone::Bar(c),
                    "ok" => {
                        *zone = Zone::Items;
                        if c == 1 {
                            let (next, label) = filter_options(all).swap_remove(sel);
                            let shown: Vec<Item> = all.iter().filter(|it| passes(it, &next)).cloned().collect();
                            if shown.is_empty() {
                                // an empty page has nothing to focus: keep what is shown
                                self.set_grid_zone(Zone::Items);
                                self.status(format!("No titles match “{label}”"));
                                return true;
                            }
                            {
                                *items = shown;
                                *filter = next;
                                *letters = sort_items(items, *sort);
                                rows.clear();
                                *focus = 0;
                                *row = 0;
                            }
                        } else if c == 2 {
                            let next = Sort::ALL[sel];
                            if next != *sort {
                                *sort = next;
                                let cur = items.get(*focus).map(|it| it.id.clone());
                                *letters = sort_items(items, next);
                                rows.clear();
                                // keep the same item focused
                                *focus = cur.and_then(|id| items.iter().position(|it| it.id == id)).unwrap_or(0);
                                self.api.cfg.library_sorts.insert(key.clone(), next.id().into());
                                self.save_cfg();
                            }
                        } else {
                            let v = View::ALL[sel];
                            if v != *view {
                                *view = v;
                                self.api.cfg.library_views.insert(key.clone(), v.id().into());
                                self.save_cfg();
                            }
                        }
                        self.render_grid();
                        return true;
                    }
                    _ => return false,
                }
                let z = *zone;
                self.set_grid_zone(z);
                return true;
            }
            Zone::Rail(l) => {
                let nl = match k {
                    "up" => l.saturating_sub(1),
                    "down" => (l + 1).min(letters.len().saturating_sub(1)),
                    "pageup" => l.saturating_sub(5),
                    "pagedown" => (l + 5).min(letters.len().saturating_sub(1)),
                    "left" | "ok" | "back" => {
                        *zone = Zone::Items;
                        self.set_grid_zone(Zone::Items);
                        return true;
                    }
                    "right" => return true,
                    _ => return false,
                };
                // the list follows the rail, so you see where a letter starts as you move
                let f = letters.get(nl).map(|x| x.1).unwrap_or(0);
                *zone = Zone::Rail(nl);
                *focus = f;
                self.set_grid_zone(Zone::Rail(nl));
                self.update_grid(f);
                return true;
            }
            Zone::Items => {}
        }
        if *view == View::Showcase {
            let Some(cur) = rows.get_mut(*row) else { return false };
            match k {
                "left" if cur.col > 0 => cur.col -= 1,
                "right" if cur.col + 1 < cur.idx.len() => cur.col += 1,
                "pageup" => cur.col = cur.col.saturating_sub(5),
                "pagedown" => cur.col = (cur.col + 5).min(cur.idx.len() - 1),
                "up" if *row > 0 => *row -= 1,
                "up" => {
                    *zone = Zone::Bar(3);
                    self.set_grid_zone(Zone::Bar(3));
                    return true;
                }
                "down" if *row + 1 < rows.len() => *row += 1,
                "ok" => {
                    let it = items[*focus].clone();
                    self.open(it);
                    return true;
                }
                "left" | "right" | "down" => return true,
                _ => return false,
            }
            self.update_showcase();
            return true;
        }
        let n = items.len();
        let f = *focus;
        let cols = view.cols();
        let nf = match k {
            "left" if f % cols > 0 => f - 1,
            "right" if f + 1 < n && (f + 1) % cols != 0 => f + 1,
            // past the right edge: the A–Z rail
            "right" if !letters.is_empty() => {
                let z = Zone::Rail(Self::letter_of(letters, f));
                *zone = z;
                self.set_grid_zone(z);
                return true;
            }
            "up" if f >= cols => f - cols,
            "up" => {
                let z = Zone::Bar(3);
                *zone = z;
                self.set_grid_zone(z);
                return true;
            }
            "down" if f + cols < n => f + cols,
            "down" if f / cols < (n - 1) / cols => n - 1,
            "pagedown" => (f + cols * 3).min(n - 1),
            "pageup" => f.saturating_sub(cols * 3),
            "ok" => {
                let it = items[f].clone();
                self.open(it);
                return true;
            }
            _ => return false,
        };
        *focus = nf;
        self.update_grid(nf);
        true
    }

    /// Saves the config; false (and a message on screen) if it couldn't be written.
    fn save_cfg(&mut self) -> bool {
        match self.api.cfg.save() {
            Ok(()) => true,
            Err(e) => {
                self.status(format!("Couldn't save: {e:#}"));
                false
            }
        }
    }

    // ---------------------------------------------------------------- series
    fn open_series(&mut self, series: Item, want_season: Option<String>) {
        let (api, nav) = (self.api.clone(), self.nav_gen);
        let sid = series.id.clone();
        spawn(async move { api.series(&sid).await }, move |app, r| match r {
            _ if app.nav_gen != nav => {}
            Ok((info, seasons)) => {
                // default season: the requested one, else the first with unwatched episodes
                let season = want_season
                    .and_then(|w| seasons.iter().position(|s| s.id == w))
                    .or_else(|| seasons.iter().position(|s| s.unplayed > 0))
                    .unwrap_or(0);
                app.push();
                app.page = Page::Series { series: info, seasons, season, eps: vec![], ep: 0, pane: 1 };
                app.render_series();
                app.load_episodes();
            }
            Err(e) => app.status(format!("Couldn't open series: {e:#}")),
        });
    }

    fn render_series(&mut self) {
        self.epoch += 1;
        let Page::Series { series, seasons, season, eps, ep, pane } = &self.page else { return };
        let (series, seasons, season, eps, ep, pane) =
            (series.clone(), seasons.clone(), *season, eps.clone(), *ep, *pane);
        self.ui.set_series_title(series.title.clone().into());
        self.ui.set_series_overview(series.overview.clone().into());
        self.ui.set_series_backdrop(Image::default());
        let bd = self.api.image_url(&series.id, "Backdrop", 1280, 720, "");
        self.want_image(&bd, ImgSlot::Backdrop, 0);
        self.season_model.set_vec(seasons.iter().enumerate().map(|(i, s)| self.card(s, i)).collect::<Vec<_>>());
        self.ui.set_season_focus(season as i32);
        self.ui.set_series_pane(pane as i32);
        self.ui.set_ep_count(eps.len() as i32);
        self.ep_window = (usize::MAX, 0);
        self.ui.set_page("series".into());
        self.update_eps(ep);
    }

    fn load_episodes(&mut self) {
        let Page::Series { series, seasons, season, .. } = &self.page else { return };
        let Some(s) = seasons.get(*season) else { return };
        let (api, sid, season_id) = (self.api.clone(), series.id.clone(), s.id.clone());
        let epoch = self.epoch;
        spawn(async move { api.episodes(&sid, &season_id).await }, move |app, r| {
            if app.epoch != epoch {
                return;
            }
            if let (Ok(list), Page::Series { eps, ep, .. }) = (r, &mut app.page) {
                // focus the first not-fully-watched episode
                *ep = list.iter().position(|e| !e.played).unwrap_or(0);
                *eps = list;
                let (n, f) = (eps.len(), *ep);
                app.ui.set_ep_count(n as i32);
                app.ep_window = (usize::MAX, 0);
                app.update_eps(f);
            }
        });
    }

    fn update_eps(&mut self, focus: usize) {
        let Page::Series { eps, .. } = &self.page else { return };
        let eps = eps.clone();
        let lo = focus.saturating_sub(4);
        let hi = (focus + 7).min(eps.len());
        if (lo, hi) != self.ep_window {
            self.ep_window = (lo, hi);
            let cards: Vec<_> = (lo..hi)
                .map(|p| {
                    let e = &eps[p];
                    let mut c = self.card(e, p);
                    // series page shows "E3 · Title" and the overview instead of series name
                    c.title = format!("{}. {}", e.index, e.name).into();
                    let rt = if e.runtime_min > 0 { format!("{} min · ", e.runtime_min) } else { String::new() };
                    c.subtitle = format!("{rt}{}", e.overview).into();
                    c
                })
                .collect();
            self.ep_model.set_vec(cards);
            for p in lo..hi {
                self.want_image(&eps[p].image, ImgSlot::Episode(p), p);
            }
        }
        self.ui.set_ep_focus(focus as i32);
        self.ui.set_ep_scroll((focus as f32 * ep_row_h() - 160.0).max(0.0));
    }

    fn series_key(&mut self, k: &str) -> bool {
        let Page::Series { seasons, season, eps, ep, pane, .. } = &mut self.page else { return false };
        match (*pane, k) {
            (0, "up") if *season > 0 => {
                *season -= 1;
                self.season_changed();
            }
            (0, "down") if *season + 1 < seasons.len() => {
                *season += 1;
                self.season_changed();
            }
            // under the seasons: the show's options (favourite, mark watched)
            (0, "down") => {
                *pane = 2;
                self.ui.set_series_pane(2);
            }
            (2, "up" | "back") => {
                *pane = 0;
                self.ui.set_series_pane(0);
            }
            (2, "ok") => {
                return self.open_focused_menu();
            }
            (2, _) => {}
            (0, "right" | "ok") if !eps.is_empty() => {
                *pane = 1;
                self.ui.set_series_pane(1);
                let f = *ep;
                self.update_eps(f);
            }
            (1, "left") => {
                *pane = 0;
                self.ui.set_series_pane(0);
                self.ui.set_ep_focus(-1);
            }
            (1, "up") if *ep > 0 => {
                *ep -= 1;
                let f = *ep;
                self.update_eps(f);
            }
            (1, "down") if *ep + 1 < eps.len() => {
                *ep += 1;
                let f = *ep;
                self.update_eps(f);
            }
            (1, "pagedown") => {
                *ep = (*ep + 5).min(eps.len().saturating_sub(1));
                let f = *ep;
                self.update_eps(f);
            }
            (1, "pageup") => {
                *ep = ep.saturating_sub(5);
                let f = *ep;
                self.update_eps(f);
            }
            (1, "ok") => {
                if let Some(e) = eps.get(*ep).cloned() {
                    self.open_chooser(e);
                }
            }
            _ => return false,
        }
        true
    }

    fn season_changed(&mut self) {
        let Page::Series { season, eps, ep, .. } = &mut self.page else { return };
        let s = *season;
        eps.clear();
        *ep = 0;
        self.ui.set_season_focus(s as i32);
        self.ep_model.set_vec(vec![]);
        self.ep_window = (usize::MAX, 0);
        self.ui.set_ep_count(0);
        self.epoch += 1;
        self.load_episodes();
    }

    // ---------------------------------------------------------------- chooser
    /// OK on an episode: what to do with it.
    fn open_chooser(&mut self, it: Item) {
        let from = self.focused_item().map(|f| f.1).unwrap_or_default();
        self.open_menu(it, from);
    }

    /// The choices for one title, in the order they are shown.
    fn menu_options(&self, it: &Item, from: From) -> Vec<(String, ChooserAction)> {
        let mut o = vec![];
        let playable = matches!(it.kind.as_str(), "Episode" | "Movie" | "Video" | "MusicVideo");
        if playable {
            if it.progress > 0.01 && it.progress < 0.95 && it.runtime_min > 0 {
                let at = it.progress as f64 * it.runtime_min as f64 * 60.0;
                o.push((format!("Resume {}", fmt_time(at)), ChooserAction::Play { resume: true }));
                o.push(("Start over".into(), ChooserAction::Play { resume: false }));
            } else {
                o.push(("Play".into(), ChooserAction::Play { resume: false }));
            }
        }
        match it.kind.as_str() {
            "Series" if !matches!(self.page, Page::Series { .. }) => o.push(("Open show".into(), ChooserAction::Open)),
            "Movie" | "Video" if !matches!(&self.page, Page::Detail { item: d, .. } if d.id == it.id) => {
                o.push(("Details".into(), ChooserAction::Open))
            }
            "BoxSet" => o.push(("Open".into(), ChooserAction::Open)),
            _ => {}
        }
        if it.kind == "Episode" && !matches!(self.page, Page::Series { .. }) && !it.series_id.is_empty() {
            o.push(("Go to series".into(), ChooserAction::OpenSeries(it.series_id.clone())));
        }
        o.push(if it.favorite {
            ("♥  Remove from Favourites".into(), ChooserAction::Favorite(false))
        } else {
            ("♡  Add to Favourites".into(), ChooserAction::Favorite(true))
        });
        if playable || it.kind == "Series" || it.kind == "Season" {
            let watched = it.played && (it.kind != "Series" || it.unplayed == 0);
            o.push(if watched {
                ("Mark unwatched".into(), ChooserAction::SetPlayed(false))
            } else {
                ("Mark watched".into(), ChooserAction::SetPlayed(true))
            });
        }
        if from.continue_row {
            o.push(("Remove from Continue Watching".into(), ChooserAction::RemoveContinue));
        }
        if from.history {
            o.push(("Remove from History".into(), ChooserAction::RemoveHistory));
        }
        o.push(("Close".into(), ChooserAction::Close));
        o
    }

    /// The title under the remote's focus, and the row it sits in.
    fn focused_item(&self) -> Option<(Item, From)> {
        match &self.page {
            Page::Home if self.header_focus.is_none() => {
                let s = self.shelves.get(self.focus_row)?;
                let it = s.items.get(*self.shelf_cols.get(self.focus_row)?)?.clone();
                Some((it, From { continue_row: s.title == api::CONTINUE, history: false }))
            }
            Page::Grid { items, focus, zone: Zone::Items, key, .. } => {
                Some((items.get(*focus)?.clone(), From { continue_row: false, history: key == "history" }))
            }
            Page::Search { results, area: 1, res, .. } => Some((results.get(*res)?.clone(), From::default())),
            Page::Series { series, pane: 0 | 2, .. } => Some((series.clone(), From::default())),
            Page::Series { eps, ep, pane: 1, .. } => Some((eps.get(*ep)?.clone(), From::default())),
            Page::Detail { extras, zone: 2, sim, .. } => Some((extras.similar.get(*sim)?.clone(), From::default())),
            Page::Detail { zone: 1, .. } => None, // a person, not a title
            Page::Detail { item, .. } => Some((item.clone(), From::default())),
            _ => None,
        }
    }

    /// The Menu key: choices for the focused title.
    fn open_focused_menu(&mut self) -> bool {
        match self.focused_item() {
            Some((it, from))
                if !matches!(it.kind.as_str(), "App" | "Mirror" | "CollectionFolder" | "UserView" | "Folder") =>
            {
                self.open_menu(it, from);
                true
            }
            _ => false,
        }
    }

    fn open_menu(&mut self, it: Item, from: From) {
        let options = self.menu_options(&it, from);
        let card = self.card(&it, 0);
        self.ui.set_chooser_card(card);
        self.ui.set_chooser_overview(it.overview.clone().into());
        self.ui.set_chooser_options(ModelRc::from(Rc::new(VecModel::from(
            options.iter().map(|(t, _)| SharedString::from(t.as_str())).collect::<Vec<_>>(),
        ))));
        self.ui.set_chooser_focus(0);
        self.ui.set_chooser_open(true);
        self.want_image(&it.image, ImgSlot::Chooser, 0);
        self.chooser = Some(Chooser { item: it, from, options, focus: 0, countdown: None });
    }

    /// After an episode ends: show the next one and play it after a countdown.
    /// Any key stops the countdown and leaves the dialog open.
    fn open_next_episode(&mut self, it: Item) {
        self.open_chooser(it);
        if let Some(ch) = self.chooser.as_mut() {
            ch.countdown = Some(AUTOPLAY_SECS);
        }
        self.update_countdown_label();
        self.countdown_timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
            with_app(|app| {
                let Some(ch) = app.chooser.as_mut() else {
                    app.countdown_timer.stop();
                    return;
                };
                match ch.countdown {
                    Some(n) if n > 1 => {
                        ch.countdown = Some(n - 1);
                        app.update_countdown_label();
                    }
                    Some(_) => {
                        app.countdown_timer.stop();
                        let item = ch.item.clone();
                        let resume = matches!(ch.options[0].1, ChooserAction::Play { resume: true });
                        app.close_chooser();
                        app.play(item, resume);
                    }
                    None => app.countdown_timer.stop(),
                }
            });
        });
    }

    fn update_countdown_label(&mut self) {
        let Some(ch) = self.chooser.as_ref() else { return };
        let labels: Vec<SharedString> = ch
            .options
            .iter()
            .enumerate()
            .map(|(i, (t, _))| match (i, ch.countdown) {
                (0, Some(n)) => format!("Next episode in {n}").into(),
                _ => t.as_str().into(),
            })
            .collect();
        self.ui.set_chooser_options(ModelRc::from(Rc::new(VecModel::from(labels))));
    }

    fn chooser_key(&mut self, k: &str) -> bool {
        // any key stops the next-episode countdown (OK still plays right away)
        if self.chooser.as_ref().is_some_and(|c| c.countdown.is_some()) {
            self.countdown_timer.stop();
            if let Some(ch) = self.chooser.as_mut() {
                ch.countdown = None;
            }
            self.update_countdown_label();
        }
        let Some(ch) = self.chooser.as_mut() else { return false };
        match k {
            "up" | "left" if ch.focus > 0 => ch.focus -= 1,
            "down" | "right" if ch.focus + 1 < ch.options.len() => ch.focus += 1,
            "back" | "menu" | "info" => {
                self.close_chooser();
                return true;
            }
            "ok" => {
                let action = ch.options[ch.focus].1.clone();
                let item = ch.item.clone();
                let from = ch.from;
                self.close_chooser();
                match action {
                    ChooserAction::Open => match item.kind.as_str() {
                        "Series" => self.open_series(item, None),
                        "BoxSet" => self.open_grid(item),
                        _ => self.open_detail(item),
                    },
                    ChooserAction::Favorite(fav) => self.set_favorite(item, fav),
                    ChooserAction::SetPlayed(played) => self.set_watched(item, played),
                    ChooserAction::RemoveContinue => self.remove_from_continue(item),
                    ChooserAction::RemoveHistory => self.remove_from_history(item, from),
                    ChooserAction::Play { resume } => self.play(item, resume),
                    ChooserAction::OpenSeries(id) => {
                        let (api, nav) = (self.api.clone(), self.nav_gen);
                        spawn(async move { api.get_item(&id).await }, move |app, r| {
                            if let (Ok(s), true) = (r, app.nav_gen == nav) {
                                app.open_series(s, None);
                            }
                        });
                    }
                    ChooserAction::Close => {}
                }
                return true;
            }
            _ => return true, // swallow other keys while the dialog is open
        }
        self.ui.set_chooser_focus(ch.focus as i32);
        true
    }

    /// Applies `f` to every copy of the title on the current page (and the page under it), so
    /// badges update without reloading the page.
    fn patch_item(&mut self, id: &str, f: impl Fn(&mut Item)) {
        let fix = |items: &mut Vec<Item>| items.iter_mut().filter(|i| i.id == id).for_each(&f);
        for page in std::iter::once(&mut self.page).chain(self.stack.iter_mut()) {
            match page {
                Page::Grid { items, all, filter, sort, letters, rows, focus, row, .. } => {
                    fix(items);
                    fix(all);
                    // titles join or leave the page as they start or stop matching the filter (favourited,
                    // unfavourited, watched under Not watched)
                    let (shown, f) = refilter(all, filter);
                    let now: std::collections::HashSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
                    let same =
                        f == *filter && shown.len() == now.len() && shown.iter().all(|s| now.contains(s.id.as_str()));
                    if !same {
                        let cur = items.get(*focus).map(|it| it.id.clone());
                        *items = shown;
                        *filter = f;
                        *letters = sort_items(items, *sort);
                        rows.clear();
                        *row = 0;
                        *focus = cur
                            .and_then(|c| items.iter().position(|it| it.id == c))
                            .unwrap_or(*focus)
                            .min(items.len().saturating_sub(1));
                    }
                }
                Page::Search { results, scope, .. } => {
                    fix(results);
                    if let Some(sc) = scope {
                        fix(&mut Rc::make_mut(sc).items);
                    }
                }
                Page::Series { series, eps, .. } => {
                    fix(eps);
                    if series.id == id {
                        f(series);
                    }
                }
                Page::Detail { item, extras, .. } => {
                    if item.id == id {
                        f(item);
                    }
                    if extras.similar.iter().any(|i| i.id == id) {
                        fix(&mut Rc::make_mut(extras).similar);
                    }
                }
                _ => {}
            }
        }
        for s in &mut self.shelves {
            fix(&mut s.items);
        }
        self.redraw();
    }

    /// Draws the current page again from its state (after a title changed).
    fn redraw(&mut self) {
        match &self.page {
            Page::Home => {
                let rows: Vec<(usize, Vec<Card>)> = self
                    .shelves
                    .iter()
                    .enumerate()
                    .map(|(r, s)| (r, s.items.iter().enumerate().map(|(i, it)| self.card(it, i)).collect()))
                    .collect();
                for (r, cards) in rows {
                    if let Some(m) = self.shelf_models.get(r) {
                        for (i, mut c) in cards.into_iter().enumerate() {
                            if let Some(old) = m.row_data(i) {
                                c.img = old.img;
                                c.has_img = old.has_img;
                            }
                            m.set_row_data(i, c);
                        }
                    }
                }
            }
            Page::Grid { .. } => self.render_grid(),
            Page::Search { .. } => self.render_search(),
            Page::Series { .. } => {
                if let Page::Series { ep, .. } = &self.page {
                    let f = *ep;
                    self.ep_window = (usize::MAX, 0);
                    self.update_eps(f);
                }
            }
            Page::Detail { .. } => self.render_detail(),
            Page::Settings { .. } => {}
        }
    }

    fn set_favorite(&mut self, it: Item, fav: bool) {
        let (api, id, uid) = (self.api.clone(), it.id.clone(), self.api.cfg.user_id.clone());
        spawn(async move { api.set_favorite(&id, fav).await }, move |app, r| match r {
            _ if app.api.cfg.user_id != uid => {} // someone else is signed in now
            Ok(()) => {
                app.patch_item(&it.id, |i| i.favorite = fav);
                app.status(if fav { "Added to Favourites" } else { "Removed from Favourites" });
                if matches!(app.page, Page::Home) {
                    app.load_home(); // the Favourites row changes
                }
            }
            Err(e) => app.status(format!("Couldn't update: {e:#}")),
        });
    }

    fn set_watched(&mut self, it: Item, played: bool) {
        let (api, id, uid) = (self.api.clone(), it.id.clone(), self.api.cfg.user_id.clone());
        spawn(async move { api.set_played(&id, played).await }, move |app, r| match r {
            _ if app.api.cfg.user_id != uid => {}
            Ok(()) => {
                app.patch_item(&it.id, |i| {
                    i.played = played;
                    i.progress = 0.0;
                    if played {
                        i.unplayed = 0;
                    }
                });
                app.status(if played { "Marked as watched" } else { "Marked as unwatched" });
                app.refresh_current();
            }
            Err(e) => app.status(format!("Couldn't update: {e:#}")),
        });
    }

    /// Takes a card off Continue Watching. Something half-watched forgets its resume point (on
    /// the server, so every device agrees); a show's next episode is hidden on this TV, because
    /// Jellyfin can't hide Next Up episodes.
    fn remove_from_continue(&mut self, it: Item) {
        eprintln!("[menu] remove from Continue Watching: {} ({}, progress {:.2})", it.title, it.kind, it.progress);
        if it.progress > 0.0 {
            let (api, id, uid) = (self.api.clone(), it.id.clone(), self.api.cfg.user_id.clone());
            let episode = it.kind == "Episode";
            spawn(async move { api.clear_resume(&id).await }, move |app, r| match r {
                _ if app.api.cfg.user_id != uid => {}
                Ok(()) => {
                    // an episode without a resume point can come straight back as its show's
                    // next episode: hide it there too
                    if episode {
                        app.hide_next_up(it.id.clone());
                    }
                    app.status("Removed from Continue Watching");
                    app.load_home();
                }
                Err(e) => app.status(format!("Couldn't update: {e:#}")),
            });
        } else {
            self.hide_next_up(it.id.clone());
            self.status("Removed from Continue Watching");
            self.load_home();
        }
    }

    fn hide_next_up(&mut self, id: String) {
        let hidden = &mut self.api.cfg.hidden_next_up;
        if !hidden.contains(&id) {
            hidden.push(id);
        }
        // keep the list short: old entries are episodes you have long moved past
        if hidden.len() > 200 {
            hidden.remove(0);
        }
        self.save_cfg();
    }

    /// Takes a title off History; it stays marked as watched.
    fn remove_from_history(&mut self, it: Item, from: From) {
        eprintln!("[menu] remove from History: {} ({})", it.title, it.kind);
        let (api, id, uid) = (self.api.clone(), it.id.clone(), self.api.cfg.user_id.clone());
        spawn(async move { api.forget_played_date(&id).await }, move |app, r| match r {
            _ if app.api.cfg.user_id != uid => {}
            Ok(()) => {
                app.status("Removed from History");
                if !from.history {
                    return;
                }
                if let Page::Grid { items, all, focus, rows, key, .. } = &mut app.page
                    && key == "history"
                {
                    items.retain(|i| i.id != it.id);
                    all.retain(|i| i.id != it.id);
                    *focus = (*focus).min(items.len().saturating_sub(1));
                    rows.clear(); // Showcase rows are rebuilt from the new list
                    if items.is_empty() {
                        app.back();
                        return;
                    }
                    app.render_grid();
                }
            }
            Err(e) => app.status(format!("Couldn't update: {e:#}")),
        });
    }

    fn close_chooser(&mut self) {
        self.countdown_timer.stop();
        self.chooser = None;
        self.ui.set_chooser_open(false);
    }

    // ---------------------------------------------------------------- playback
    fn play(&mut self, it: Item, resume: bool) {
        if self.playing {
            return;
        }
        self.hook("play");
        self.playing = true;
        // Hide our window while mpv plays: under sway our surface was composited over mpv's
        // dmabuf video (video invisible). The event loop keeps running (run_event_loop_until_quit).
        let _ = self.ui.hide();
        self.status(format!("Starting {}…", it.title));
        let api = self.api.clone();
        let id = it.id.clone();
        // a show remembers the subtitle chosen in its earlier episodes
        let series_id = if it.kind == "Episode" { it.series_id.clone() } else { String::new() };
        let remembered = self.api.cfg.series_subs.get(&series_id).cloned();
        let remembered_top = self.api.cfg.series_top_subs.get(&series_id).cloned();
        let sid2 = series_id.clone();
        let sound: player::SoundHook = std::sync::Arc::new(|name: &str| {
            if let Some(sfx) = sound::Sfx::from_name(name) {
                let _ = slint::invoke_from_event_loop(move || with_app(|a| a.sounds.play(sfx)));
            }
        });
        spawn(
            async move {
                let (p, next) = tokio::join!(api.playback(&id), api.next_episode(&id));
                let mut p = p?;
                p.remembered_sub = remembered;
                p.remembered_top = remembered_top;
                if let Some(max) = player::conversion(&p, &api.cfg.server_conversion) {
                    eprintln!("[player] asking the server to convert {} {}p", p.video_codec, p.height);
                    if let Err(e) = api.convert(&mut p, max).await {
                        // still try the original: mpv may manage, just less smoothly
                        eprintln!("[player] conversion: {e:#}");
                    }
                }
                let next = next.ok().flatten();
                let label =
                    next.as_ref().map(|n| if n.subtitle.is_empty() { n.title.clone() } else { n.subtitle.clone() });
                let start = if resume { p.resume_sec } else { 0.0 };
                let out = player::play(api.clone(), p.clone(), start, label, sound).await;
                api.stop_conversion(&p).await;
                let out = out?;
                let next = if out.ended || out.next_requested { next } else { None };
                Ok::<_, anyhow::Error>((out, next))
            },
            move |app, r| {
                app.playing = false;
                let _ = app.ui.show();
                if app.fullscreen {
                    app.ui.window().set_fullscreen(true);
                }
                match r {
                    Ok((out, next)) => {
                        if !sid2.is_empty() && (out.sub_pick.is_some() || out.top_pick.is_some()) {
                            if let Some(pick) = out.sub_pick.clone() {
                                eprintln!("[player] remembering subtitle {pick:?} for series {sid2}");
                                app.api.cfg.series_subs.insert(sid2.clone(), pick);
                            }
                            if let Some(pick) = out.top_pick.clone() {
                                eprintln!("[player] remembering top subtitle {pick:?} for series {sid2}");
                                app.api.cfg.series_top_subs.insert(sid2.clone(), pick);
                            }
                            app.save_cfg();
                        }
                        app.after_playback(out, next);
                    }
                    Err(e) => app.status(format!("Playback failed: {e:#}")),
                }
            },
        );
    }

    /// After a video: keep the subtitle style, refresh the page, and offer (or start) the next
    /// episode: at once after "Play now", after a countdown if autoplay is on and wasn't
    /// cancelled, otherwise just offered.
    fn after_playback(&mut self, out: player::Outcome, next: Option<Item>) {
        if let Some((scale, pos)) = out.sub_style {
            self.api.cfg.sub_scale = scale;
            self.api.cfg.sub_pos = pos;
            self.save_cfg();
        }
        self.refresh_current();
        match next {
            Some(n) if out.next_requested => self.play(n, false),
            Some(n) if self.api.cfg.autoplay && !out.autoplay_cancelled => self.open_next_episode(n),
            Some(n) => self.open_chooser(n),
            None => {}
        }
    }

    /// Plays a web video (a YouTube trailer) through mpv and yt-dlp.
    fn play_web(&mut self, title: String, url: String) {
        if self.playing {
            return;
        }
        self.playing = true;
        let _ = self.ui.hide();
        self.status(format!("Starting {title}…"));
        let api = self.api.clone();
        let sound: player::SoundHook = std::sync::Arc::new(|_: &str| {});
        spawn(async move { player::play(api, api::Playback::web(title, url), 0.0, None, sound).await }, |app, r| {
            app.playing = false;
            let _ = app.ui.show();
            if app.fullscreen {
                app.ui.window().set_fullscreen(true);
            }
            if let Err(e) = r {
                app.status(format!("Couldn't play the trailer: {e:#}"));
            }
        });
    }

    /// After playback: reload progress for whatever page we're on.
    fn refresh_current(&mut self) {
        match &self.page {
            Page::Home => self.load_home(),
            Page::Series { .. } => {
                let Page::Series { ep, .. } = &self.page else { return };
                let keep = *ep;
                let Page::Series { series, seasons, season, .. } = &self.page else { return };
                let (api, sid, season_id) = (
                    self.api.clone(),
                    series.id.clone(),
                    seasons.get(*season).map(|s| s.id.clone()).unwrap_or_default(),
                );
                let epoch = self.epoch;
                spawn(async move { api.episodes(&sid, &season_id).await }, move |app, r| {
                    if app.epoch != epoch {
                        return;
                    }
                    if let (Ok(list), Page::Series { eps, ep, .. }) = (r, &mut app.page) {
                        *ep = keep.min(list.len().saturating_sub(1));
                        *eps = list;
                        let f = *ep;
                        app.ep_window = (usize::MAX, 0);
                        app.update_eps(f);
                    }
                });
            }
            Page::Detail { item, .. } => {
                let (api, id, uid) = (self.api.clone(), item.id.clone(), self.api.cfg.user_id.clone());
                let want = id.clone();
                spawn(async move { api.get_item(&want).await }, move |app, r| {
                    if let (Ok(fresh), Page::Detail { item, .. }) = (r, &mut app.page)
                        && item.id == id
                        && app.api.cfg.user_id == uid
                    {
                        *item = fresh;
                        app.render_detail();
                    }
                });
            }
            Page::Grid { .. } | Page::Search { .. } | Page::Settings { .. } => {}
        }
    }

    // ---------------------------------------------------------------- screensaver
    /// (Re)starts the wait before the screensaver; Settings → Display → Screensaver.
    fn arm_saver(&mut self) {
        self.saver_preview = false; // a key during a preview's loading ends it
        self.saver_gen += 1; // a backdrop request still on its way no longer starts the saver
        let mins = self.api.cfg.screensaver_min;
        if mins == 0 {
            self.idle_timer.stop();
            return;
        }
        self.idle_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(mins as u64 * 60), || {
            with_app(|a| a.start_saver())
        });
    }

    fn start_saver(&mut self) {
        // never over a video, the login screen, or a dialog waiting for an answer
        if self.playing || self.saver.is_some() || self.chooser.is_some() || self.api.cfg.token.is_empty() {
            self.arm_saver();
            return;
        }
        if self.api.cfg.screensaver_style == "clock" {
            // nothing to fetch: it starts at once, and works with the server down too
            if self.ui.get_page() == "login" {
                self.arm_saver();
                return;
            }
            // starts somewhere new each time
            let next = (chrono::Local::now().timestamp() / 60) as usize;
            self.saver = Some(Saver { items: vec![], next, front_b: false });
            if !self.saver_preview {
                self.hook("screensaver");
            }
            self.ui.set_saver_style("clock".into());
            self.ui.set_saver_on(true);
            self.saver_step();
            self.saver_timer
                .start(slint::TimerMode::Repeated, Duration::from_secs(60), || with_app(|a| a.saver_step()));
            return;
        }
        let (api, gen_now) = (self.api.clone(), self.saver_gen);
        spawn(async move { api.random_backdrops(40).await }, move |app, r| match r {
            _ if app.saver_gen != gen_now => {} // the remote was used meanwhile
            Ok(items)
                if !items.is_empty()
                    && !app.playing
                    && app.saver.is_none()
                    && app.chooser.is_none()
                    && app.ui.get_page() != "login" =>
            {
                app.saver = Some(Saver { items, next: 0, front_b: false });
                if !app.saver_preview {
                    app.hook("screensaver");
                }
                app.ui.set_saver_style("backdrops".into());
                app.ui.set_saver_a(Image::default());
                app.ui.set_saver_b(Image::default());
                app.ui.set_saver_on(true);
                app.saver_step();
                app.saver_timer.start(slint::TimerMode::Repeated, Duration::from_secs(SAVER_SECS), || {
                    with_app(|a| a.saver_step())
                });
            }
            _ => app.arm_saver(),
        });
    }

    /// Loads the next picture into the hidden slot; it fades in once loaded.
    fn saver_step(&mut self) {
        let Some(sv) = self.saver.as_mut() else { return };
        if sv.items.is_empty() {
            // the night clock: a new spot every minute
            sv.next += 1;
            let (x, y) = clock_spot(sv.next);
            let now = chrono::Local::now();
            self.ui.set_saver_x(x);
            self.ui.set_saver_y(y);
            self.ui.set_saver_date(now.format("%A, %-d %B").to_string().into());
            self.ui.set_saver_dim(clock_dim(chrono::Timelike::hour(&now)));
            return;
        }
        let it = sv.items[sv.next % sv.items.len()].clone();
        sv.next += 1;
        let slot_b = !sv.front_b;
        let url = it.backdrop.clone();
        let title = it.title.clone();
        let api = self.api.clone();
        spawn(
            async move {
                let bytes = match imgcache::read(&url) {
                    Some(b) => Some(b),
                    None => api.image_bytes(&url).await.ok(),
                };
                let buf = bytes.and_then(|b| {
                    let img = image::load_from_memory(&b).ok()?.to_rgb8();
                    let (w, h) = img.dimensions();
                    Some(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(img.as_raw(), w, h))
                });
                (buf, title)
            },
            move |app, (buf, title)| {
                let Some(sv) = app.saver.as_mut() else { return };
                let Some(buf) = buf else { return };
                let img = Image::from_rgb8(buf);
                if slot_b {
                    app.ui.set_saver_b(img);
                } else {
                    app.ui.set_saver_a(img);
                }
                sv.front_b = slot_b;
                app.ui.set_saver_show_b(slot_b);
                app.ui.set_saver_title(title.into());
            },
        );
    }

    fn stop_saver(&mut self) {
        if self.saver.take().is_some() && !self.saver_preview {
            self.hook("wake");
        }
        self.saver_preview = false;
        self.saver_timer.stop();
        self.ui.set_saver_on(false);
        self.ui.set_saver_a(Image::default());
        self.ui.set_saver_b(Image::default());
        self.arm_saver();
    }

    // ---------------------------------------------------------------- keys
    fn key(&mut self, k: &str) -> bool {
        if self.playing {
            return true;
        }
        // F11 (on a PC): full screen or a window
        if k == "char:\u{f70e}" {
            self.fullscreen = !self.fullscreen;
            self.ui.window().set_fullscreen(self.fullscreen);
            return true;
        }
        // the remote wizard: Couchfin's own keys drive its intro and Back-twice-to-leave; the
        // buttons themselves come from the helper
        if let Some(w) = &mut self.wizard {
            match w.app_key(k, std::time::Instant::now()) {
                remote::Outcome::Cancel => self.close_remote(None),
                _ => self.render_remote(),
            }
            return true;
        }
        // any key wakes the screensaver, and does nothing else
        if self.saver.is_some() {
            self.stop_saver();
            return true;
        }
        self.arm_saver();
        if self.notice.is_some() {
            if matches!(k, "back" | "ok" | "home") {
                self.close_notice();
            }
            return true;
        }
        // a Wi-Fi password, over Settings or the sign-in screen
        if self.signin.as_ref().is_some_and(|s| s.wifi.is_some()) {
            return self.signin_key(k);
        }
        if self.ui.get_page() == "login" {
            if self.signin.is_some() {
                return self.signin_key(k);
            }
            match k {
                "back" => {
                    if let Some(a) = self.login_return.take() {
                        self.login_gen += 1; // stop waiting for that code
                        LOGIN_GEN.store(self.login_gen, std::sync::atomic::Ordering::Relaxed);
                        self.api.cfg.use_account(&a);
                        self.go_home();
                    }
                }
                "left" | "right" => {
                    let n = self.login_buttons().len();
                    self.login_focus = if k == "right" {
                        (self.login_focus + 1).min(n - 1)
                    } else {
                        self.login_focus.saturating_sub(1)
                    };
                    self.ui.set_login_focus(self.login_focus as i32);
                }
                "ok" => match self.login_buttons().get(self.login_focus).copied() {
                    Some("Change server") => self.open_signin(true),
                    Some("Wi-Fi") => self.open_wifi_from_login(),
                    Some("Screen mirroring") => self.open_mirror(),
                    _ => self.open_signin(false),
                },
                _ => {}
            }
            return true;
        }
        if self.pin.is_some() {
            return self.pin_key(k);
        }
        if self.picker.is_some() {
            return self.profiles_key(k);
        }
        if self.chooser.is_some() {
            return self.chooser_key(k);
        }
        if k == "home" && self.wifi_from_login {
            return self.back();
        }
        if k == "home" && !matches!(self.page, Page::Home) {
            self.stack.clear();
            self.nav_gen += 1; // a page still loading must not open over Home
            self.page = Page::Home;
            self.ui.set_page("home".into());
            self.load_home();
            return true;
        }
        // settings handles Back itself (options pane -> category list)
        if matches!(self.page, Page::Settings { pane: 1..=3, .. }) {
            return self.settings_key(k);
        }
        if k == "back" && matches!(self.page, Page::Grid { zone: Zone::Bar(_) | Zone::Menu(..) | Zone::Rail(_), .. }) {
            return self.grid_key(k);
        }
        if k == "back" {
            return self.back();
        }
        if matches!(self.page, Page::Settings { .. }) {
            return self.settings_key(k);
        }
        if matches!(k, "menu" | "info") {
            return self.open_focused_menu();
        }
        if matches!(self.page, Page::Search { .. }) {
            return self.search_key(k);
        }

        // typing a letter anywhere starts a search ("/" opens it empty)
        if let Some(c) = k.strip_prefix("char:") {
            if c == "/" {
                self.open_search(String::new());
                return true;
            }
            if c.chars().count() == 1 && c.chars().all(char::is_alphanumeric) {
                // on a library page, typing searches that library
                if let Page::Grid { all, key, .. } = &self.page
                    && key != "history"
                {
                    let scope = Scope { title: self.ui.get_grid_title().to_string(), items: all.clone() };
                    self.open_search_in(c.to_lowercase(), Some(Rc::new(scope)));
                } else {
                    self.open_search(c.to_lowercase());
                }
                return true;
            }
            return false;
        }
        if matches!(self.page, Page::Detail { .. }) {
            return self.detail_key(k);
        }
        match self.page {
            Page::Home => self.home_key(k),
            Page::Grid { .. } => self.grid_key(k),
            Page::Series { .. } => self.series_key(k),
            Page::Search { .. } | Page::Settings { .. } | Page::Detail { .. } => unreachable!(),
        }
    }
}

// ---------------------------------------------------------------- login flow
fn start(ui_weak: slint::Weak<AppWindow>) {
    let api = with_app_get(|a| a.api.clone());
    // Settings → VPN → Connect before Jellyfin: once per run, before anything else
    static VPN_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if api.cfg.vpn_first && !api.cfg.vpn.is_empty() && !VPN_DONE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let name = api.cfg.vpn.clone();
        with_app(|a| a.ui.set_loading_text(format!("Connecting the VPN ({name})…").into()));
        let n = name.clone();
        spawn(
            async move { tokio::task::spawn_blocking(move || vpn::up(&n)).await.unwrap_or_else(|e| Err(e.to_string())) },
            move |app, r| {
                if let Err(e) = r {
                    app.status(format!("VPN {name}: {e} — going on without it"));
                }
                slint::Timer::single_shot(Duration::ZERO, move || start(ui_weak));
            },
        );
        return;
    }
    if api.cfg.server.is_empty() {
        with_app(|a| a.ui.set_loading_text("Looking for Jellyfin servers on your network…".into()));
        let search = async {
            let found = api::discover(Duration::from_secs(2)).await;
            // no server and no network at all: joining Wi-Fi comes first
            let offline = found.is_empty()
                && tokio::task::spawn_blocking(|| wifi_present() && !wifi::online()).await.unwrap_or(false);
            (found, offline)
        };
        spawn(search, move |app, (found, offline)| match found.first() {
            Some(f) => {
                eprintln!("[discover] {} at {}", f.name, f.address);
                app.api.cfg.server = f.address.clone();
                let _ = app.api.cfg.save();
                // `app` is borrowed here; start() borrows it again, so run it on the next tick.
                slint::Timer::single_shot(Duration::ZERO, move || start(ui_weak));
            }
            None => {
                app.ui.set_page("login".into());
                app.ui.set_login_code("".into());
                app.ui.set_login_can_change_server(true);
                app.show_login_buttons();
                if offline {
                    // the server dialog would be a dead end: offer Wi-Fi instead
                    app.ui.set_login_note(
                        if mirror::available() {
                            "Not connected to a network yet: choose Wi-Fi to join one, or Screen mirroring \
                             to show a phone's or computer's screen."
                        } else {
                            "Not connected to a network yet: choose Wi-Fi to join one."
                        }
                        .into(),
                    );
                    app.login_focus = app.login_buttons().iter().position(|b| *b == "Wi-Fi").unwrap_or(0);
                    app.ui.set_login_focus(app.login_focus as i32);
                } else {
                    // nothing answered on the network: ask for the address
                    app.ui.set_login_note("No Jellyfin server answered on this network.".into());
                    app.open_signin(true);
                }
                let _ = ui_weak;
            }
        });
        return;
    }
    spawn(async move { api.logged_in().await }, move |app, r| match r {
        Ok(true) => {
            // sign-ins from before accounts were kept: add them, so Switch user lists them
            if !app.api.cfg.accounts.iter().any(|a| a.user_id == app.api.cfg.user_id) {
                app.api.cfg.remember_account();
                app.save_cfg();
            }
            app.refresh_profile_chip();
            app.load_home();
        }
        Ok(false) => quick_connect(app),
        Err(e) => {
            app.status(format!("Server unreachable: {e:#} — retrying"));
            let w = ui_weak.clone();
            slint::Timer::single_shot(Duration::from_secs(5), move || start(w));
        }
    });
}

/// Back on the sign-in screen from Wi-Fi settings. With no server yet, look for one again:
/// the network may have just changed.
fn login_again(app: &mut App) {
    if !app.api.cfg.server.is_empty() {
        return quick_connect(app);
    }
    app.ui.set_page("login".into());
    app.ui.set_login_note("Looking for Jellyfin servers on your network…".into());
    let w = app.ui.as_weak();
    // start() borrows the app again: run it on the next tick
    slint::Timer::single_shot(Duration::ZERO, move || start(w));
}

fn quick_connect(app: &mut App) {
    app.nav_gen += 1; // pages still loading must not replace the sign-in screen
    app.ui.set_page("login".into());
    app.ui.set_server(app.api.cfg.server.clone().into());
    app.ui.set_login_code("".into());
    app.ui.set_login_note("".into());
    app.ui.set_login_can_change_server(app.login_return.is_none());
    app.show_login_buttons();
    app.login_gen += 1;
    let gen_now = app.login_gen;
    LOGIN_GEN.store(gen_now, std::sync::atomic::Ordering::Relaxed);
    let mut api = app.api.clone();
    // a new sign-in must not reuse the current user's token, nor (if someone else is still
    // signed in here) their device id
    api.cfg.token.clear();
    if app.login_return.is_some() || !app.api.cfg.accounts.is_empty() {
        api.cfg.device_id = api.cfg.new_device_id();
    }
    spawn(
        async move {
            let (code, secret) = api.quick_connect_start().await?;
            eprintln!("[login] quick connect code {code}");
            let code2 = code.clone();
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|a| {
                    // a code asked for before Back (or before a newer code) is not shown
                    if a.login_gen == gen_now {
                        a.ui.set_login_code(code2.into())
                    }
                })
            });
            for _ in 0..600 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if LOGIN_GEN.load(std::sync::atomic::Ordering::Relaxed) != gen_now {
                    anyhow::bail!("abandoned"); // Back while adding a user, or a newer code
                }
                if api.quick_connect_poll(&secret).await? {
                    return Ok(api.cfg);
                }
            }
            anyhow::bail!("code expired")
        },
        move |app, r: anyhow::Result<api::Config>| match r {
            _ if app.login_gen != gen_now => {} // abandoned (Back while adding a user)
            Ok(cfg) => {
                // take only the new sign-in: settings changed while the code was showing stay
                let c = &mut app.api.cfg;
                c.token = cfg.token;
                c.user_id = cfg.user_id;
                c.user_name = cfg.user_name;
                c.device_id = cfg.device_id;
                c.remember_account();
                app.save_cfg();
                app.login_return = None;
                app.refresh_profile_chip();
                app.go_home();
            }
            Err(e) if format!("{e}") == "code expired" => quick_connect(app),
            Err(e) => {
                // e.g. Quick Connect is switched off on the server: offer a password instead
                eprintln!("[login] quick connect: {e:#}");
                app.ui.set_login_note(format!("Quick Connect isn't available here ({e:#}).").into());
                app.login_focus = 0;
                app.ui.set_login_focus(0);
            }
        },
    );
}

/// Developer aid: `COUCHFIN_KEYS="wait:3000 up ok char:p"` presses keys after start-up, so UI
/// flows can be scripted (tests, screenshots) without a remote. Tokens are the key names used by
/// `App::key`; `wait:MS` pauses. Each key is pressed 700 ms after the previous one.
fn replay_keys() {
    let Ok(script) = std::env::var("COUCHFIN_KEYS") else { return };
    let mut at = Duration::from_millis(3000);
    for tok in script.split_whitespace().map(str::to_string) {
        if let Some(ms) = tok.strip_prefix("wait:").and_then(|m| m.parse().ok()) {
            at += Duration::from_millis(ms);
            continue;
        }
        at += Duration::from_millis(700);
        slint::Timer::single_shot(at, move || {
            eprintln!("[keys] {tok}");
            with_app(|a| {
                a.key(&tok);
            });
        });
    }
}

fn with_app_get<T>(f: impl FnOnce(&App) -> T) -> T {
    APP.with(|a| f(a.borrow().as_ref().expect("app")))
}

const HELP: &str = "\
Couchfin — a Jellyfin client for the TV, driven by a remote.

USAGE:
    couchfin [OPTIONS]

OPTIONS:
    --server URL     Jellyfin server, e.g. http://192.168.1.10:8096 (remembered).
                     Without it, Couchfin looks for a server on the local network.
    --user NAME      Sign in with a username and password instead of Quick Connect.
                     The password is read from $COUCHFIN_PASSWORD, or asked for.
    --fullscreen     Start fullscreen (what you want on a TV).
    --logout         Forget the saved sign-in.
    -h, --help       Show this help.
    -V, --version    Show the version.

Settings live in ~/.config/couchfin/config.json.
";

fn arg_value(args: &[String], name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).cloned()
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("couchfin {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let known = ["--server", "--user", "--fullscreen", "--logout"];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if !known.contains(&a.as_str()) {
            anyhow::bail!("unknown option {a:?} (see --help)");
        }
        if a == "--server" || a == "--user" {
            it.next();
        }
    }

    let mut cfg = api::Config::load();
    if let Some(server) = arg_value(&args, "--server") {
        let server = server.trim_end_matches('/').to_string();
        if server != cfg.server {
            // a sign-in belongs to one server: never send this token anywhere else
            cfg.accounts.clear();
            cfg.token.clear();
            cfg.user_id.clear();
            cfg.user_name.clear();
        }
        cfg.server = server;
        cfg.save()?;
    }
    if args.iter().any(|a| a == "--logout") {
        let me = cfg.user_id.clone();
        cfg.accounts.retain(|a| a.user_id != me);
        cfg.token.clear();
        cfg.user_id.clear();
        cfg.user_name.clear();
        cfg.save()?;
    }
    let fullscreen = args.iter().any(|a| a == "--fullscreen");

    RT.set(tokio::runtime::Builder::new_multi_thread().worker_threads(3).enable_all().build()?).ok();
    IMG_SEM.set(Arc::new(Semaphore::new(6))).ok();
    std::thread::spawn(imgcache::prune);
    // the remote helper (if installed) applies learned buttons while Couchfin runs
    RT.get().unwrap().spawn(remote::hold(|map| {
        let _ = slint::invoke_from_event_loop(move || with_app(|a| a.remote_map = map));
    }));

    if let Some(user) = arg_value(&args, "--user") {
        if cfg.server.is_empty() {
            anyhow::bail!("--user needs a server: add --server http://your-server:8096");
        }
        let password = match std::env::var("COUCHFIN_PASSWORD") {
            Ok(p) => p,
            Err(_) => {
                eprint!("Password for {user}: ");
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line.trim_end_matches(['\r', '\n']).to_string()
            }
        };
        let mut api = Jellyfin::new(cfg.clone());
        RT.get().unwrap().block_on(api.login_password(&user, &password))?;
        eprintln!("Signed in as {}", api.cfg.user_name);
        cfg = api.cfg;
    }

    let ui = AppWindow::new()?;
    if fullscreen {
        ui.window().set_fullscreen(true);
    }
    let log_keys = std::env::var_os("COUCHFIN_LOG_KEYS").is_some();
    ui.global::<Mouse>().on_click(|what, a, b| {
        let (a, b) = (a.max(0) as usize, b.max(0) as usize);
        let what = what.to_string();
        // after this event: the click may open a page, which must not happen mid-callback
        slint::Timer::single_shot(Duration::ZERO, move || with_app(|app| app.click(&what, a, b)));
    });
    ui.global::<Mouse>().on_back(|| {
        slint::Timer::single_shot(Duration::ZERO, || {
            with_app(|app| {
                app.key("back");
            })
        });
    });
    ui.global::<Mouse>().on_wheel(|dx, dy| {
        slint::Timer::single_shot(Duration::ZERO, move || with_app(|app| app.wheel(dx, dy)));
    });
    ui.on_key(move |k| {
        if log_keys {
            // what each remote button arrives as (for Settings → Remote and bug reports)
            eprintln!("[key] {}", k.escape_debug());
        }
        let mut handled = false;
        with_app(|a| {
            let was_playing = a.playing;
            handled = a.key(k.as_str());
            if handled && !was_playing {
                let sfx = match k.as_str() {
                    "ok" => Some(sound::Sfx::Select),
                    "back" | "home" => Some(sound::Sfx::Back),
                    "up" | "down" | "left" | "right" | "pageup" | "pagedown" => Some(sound::Sfx::Move),
                    _ => None,
                };
                if let Some(sfx) = sfx {
                    a.sounds.play(sfx);
                }
            }
        });
        handled
    });

    let weak = ui.as_weak();
    let app = new_app(&ui, cfg, fullscreen);
    APP.with(|a| *a.borrow_mut() = Some(app));
    with_app(|a| {
        a.apply_scale();
        a.arm_saver();
    });

    // clock
    let clock = slint::Timer::default();
    let w2 = weak.clone();
    let tick = move || {
        if let Some(ui) = w2.upgrade() {
            ui.set_clock(chrono::Local::now().format("%H:%M").to_string().into());
        }
    };
    tick();
    clock.start(slint::TimerMode::Repeated, Duration::from_secs(15), tick);

    start(weak);
    replay_keys();
    ui.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });
    ui.show()?;
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- the real App, driven by key presses, on Slint's headless testing backend --------
    // Nothing is fetched in tests (`spawn` has no runtime), so pages are set up directly.

    fn acct(id: &str, name: &str) -> api::Account {
        api::Account { user_id: id.into(), user_name: name.into(), token: format!("t-{id}"), ..Default::default() }
    }

    /// Signed in as "ck"; "gf" and a PIN-locked "kodi" (PIN 1234) are saved too.
    fn cfg(profiles: bool) -> api::Config {
        let mut c = api::Config { server: "http://test.invalid".into(), profiles, sounds: false, ..Default::default() };
        let mut kodi = acct("kodi", "kodi");
        kodi.pin = kodi.pin_hash("1234");
        c.accounts = vec![kodi, acct("ck", "CK"), acct("gf", "Yeen")];
        c.use_account(&c.accounts[1].clone());
        c
    }

    fn app(c: api::Config) -> App {
        thread_local!(static INIT: std::sync::Once = const { std::sync::Once::new() });
        INIT.with(|o| o.call_once(i_slint_backend_testing::init_no_event_loop));
        let ui = AppWindow::new().expect("window");
        let mut a = new_app(&ui, c, false);
        a.ui.set_page("home".into());
        a.show_home(vec![ApiShelf { title: "Movies".into(), wide: false, items: vec![item("m1", false)] }]);
        a
    }

    fn keys(a: &mut App, ks: &str) {
        for k in ks.split_whitespace() {
            a.key(k);
        }
    }

    #[test]
    fn vpn_rows_show_the_tunnel_and_its_switches() {
        let mut a = app(cfg(false));
        let rows = a.vpn_rows();
        assert_eq!(rows[0].2, "Not set up");
        assert_eq!(rows.len(), 3, "nothing to remove yet");
        a.vpn_tunnels = vec![
            vpn::Tunnel { name: "home".into(), active: false },
            vpn::Tunnel { name: "office".into(), active: true },
        ];
        a.api.cfg.vpn = "office".into();
        a.api.cfg.vpn_first = true;
        let rows = a.vpn_rows();
        assert_eq!(rows[0].2, "office  ·  On");
        assert_eq!(rows[1].2, "On");
        assert_eq!(rows[3].0, SettingId::VpnRemove);
        let (opts, cur) = a.setting_options(SettingId::Vpn).unwrap();
        assert_eq!(opts, ["home  ·  off", "office  ·  on"]);
        assert_eq!(cur, 1);
    }

    #[test]
    fn a_notice_swallows_keys_until_closed() {
        let mut a = app(cfg(false));
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        a.notice = Some(Notice { stop: Some(tx) });
        a.ui.set_notice_open(true);
        assert!(a.key("down") && a.notice.is_some());
        a.key("back");
        assert!(a.notice.is_none() && !a.ui.get_notice_open());
        assert!(rx.try_recv().is_ok(), "closing stops the import page");
    }

    #[test]
    fn a_wifi_password_is_typed_over_settings() {
        let mut a = app(cfg(false));
        a.open_settings();
        a.wifi_nets = vec![wifi::Net { ssid: "Home".into(), signal: 70, secure: true, in_use: false, known: false }];
        a.wifi_choose(0);
        assert!(a.ui.get_signin_open());
        assert_eq!(a.ui.get_signin_wifi(), "Home");
        keys(&mut a, "char:p char:w");
        assert_eq!(a.ui.get_signin_fields().row_data(2).unwrap(), "pw", "shown, not dots");
        assert!(matches!(a.page, Page::Settings { pane: 0, .. }), "the keys went to the password");
        keys(&mut a, "back");
        assert!(a.signin.is_none() && !a.ui.get_signin_open());
        assert!(matches!(a.page, Page::Settings { .. }), "back on Settings");
    }

    #[test]
    fn no_wifi_network_is_ticked_before_one_is_joined() {
        let mut a = app(cfg(false));
        let net = |ssid: &str, in_use| wifi::Net { ssid: ssid.into(), signal: 70, secure: true, in_use, known: false };
        a.wifi_nets = vec![net("Home", false), net("Cafe", false)];
        assert_eq!(a.marked_choice(SettingId::Wifi, 0), -1, "not connected: nothing ticked");
        a.wifi_nets = vec![net("Cafe", true), net("Home", false)];
        assert_eq!(a.marked_choice(SettingId::Wifi, 0), 0);
    }

    #[test]
    fn profile_button_is_reachable_only_when_profiles_are_on() {
        let mut a = app(cfg(false));
        keys(&mut a, "up right right right right");
        assert_eq!(a.header_focus, Some(2), "stops at Settings");
        let mut a = app(cfg(true));
        keys(&mut a, "up right right right right");
        assert_eq!(a.header_focus, Some(3));
        keys(&mut a, "ok");
        assert_eq!(a.picker, Some(1), "picker opens on the current profile");
        assert!(a.ui.get_profiles_open());
    }

    #[test]
    fn switching_to_an_unlocked_profile_needs_no_pin() {
        let mut a = app(cfg(true));
        keys(&mut a, "up right right right ok right ok");
        assert!(a.pin.is_none());
        assert_eq!(a.api.cfg.user_id, "gf");
        assert_eq!(a.api.cfg.token, "t-gf");
        assert!(!a.ui.get_profiles_open());
    }

    #[test]
    fn a_locked_profile_asks_for_its_pin() {
        let mut a = app(cfg(true));
        keys(&mut a, "up right right right ok left ok");
        assert!(a.pin.is_some(), "PIN pad open");
        assert_eq!(a.api.cfg.user_id, "ck", "not switched yet");
        keys(&mut a, "char:1 char:2 char:3 char:5");
        assert_eq!(a.api.cfg.user_id, "ck", "wrong PIN keeps the profile");
        assert!(a.pin.is_some());
        // 1 2 3 4 with the arrows
        keys(&mut a, "up ok up up ok up up up ok up up up up ok");
        assert_eq!(a.api.cfg.user_id, "kodi");
        assert!(a.pin.is_none());
    }

    #[test]
    fn back_cancels_the_pin_pad_and_the_picker() {
        let mut a = app(cfg(true));
        keys(&mut a, "up right right right ok left ok back");
        assert!(a.pin.is_none());
        assert_eq!(a.api.cfg.user_id, "ck");
        keys(&mut a, "up right right right ok back");
        assert!(a.picker.is_none());
    }

    #[test]
    fn setting_a_pin_needs_it_twice() {
        let mut a = app(cfg(true));
        a.open_pin(PinMode::Set, String::new());
        let stored = |a: &App| a.api.cfg.accounts.iter().find(|x| x.user_id == "ck").unwrap().pin.clone();
        keys(&mut a, "char:4 char:4 char:4 char:4");
        assert!(stored(&a).is_empty(), "nothing saved after the first entry");
        keys(&mut a, "char:5 char:5 char:5 char:5");
        assert!(a.pin.is_some(), "different second PIN: start again");
        assert!(stored(&a).is_empty(), "nothing saved after a mismatch");
        keys(&mut a, "char:4 char:4 char:4 char:4 char:4 char:4 char:4 char:4");
        assert!(a.pin.is_none());
        let me = a.api.cfg.accounts.iter().find(|x| x.user_id == "ck").unwrap();
        assert_eq!(me.pin, me.pin_hash("4444"));
    }

    #[test]
    fn account_settings_show_user_and_pin_only_with_profiles() {
        let a = app(cfg(false));
        let ids: Vec<_> = a.settings_rows(4).iter().map(|r| r.0).collect();
        assert!(!ids.contains(&SettingId::SwitchUser) && !ids.contains(&SettingId::Pin));
        let a = app(cfg(true));
        let ids: Vec<_> = a.settings_rows(4).iter().map(|r| r.0).collect();
        assert!(ids.contains(&SettingId::SwitchUser) && ids.contains(&SettingId::Pin));
    }

    fn grid(a: &mut App, items: Vec<Item>, filter: &str) {
        let (shown, f) = refilter(&items, filter);
        a.page = Page::Grid {
            title: "Movies".into(),
            key: "lib".into(),
            items: shown,
            all: items,
            filter: f,
            focus: 0,
            view: View::ALL[0],
            sort: Sort::ALL[0],
            letters: vec![],
            zone: Zone::Items,
            rows: vec![],
            row: 0,
        };
    }

    fn shown_ids(a: &App) -> Vec<String> {
        match &a.page {
            Page::Grid { items, .. } => items.iter().map(|i| i.id.clone()).collect(),
            _ => vec![],
        }
    }

    #[test]
    fn unfavouriting_under_the_favourites_filter_removes_the_title() {
        let mut a = app(cfg(false));
        grid(&mut a, vec![item("a", true), item("b", true), item("c", false)], "favorites");
        a.patch_item("a", |i| i.favorite = false);
        assert_eq!(shown_ids(&a), ["b"]);
        a.patch_item("c", |i| i.favorite = true);
        let mut ids = shown_ids(&a);
        ids.sort();
        assert_eq!(ids, ["b", "c"]);
    }

    #[test]
    fn unfavouriting_the_only_favourite_drops_the_filter() {
        let mut a = app(cfg(false));
        grid(&mut a, vec![item("a", true)], "favorites");
        a.patch_item("a", |i| i.favorite = false);
        assert!(matches!(&a.page, Page::Grid { filter, .. } if filter == "all"));
        assert_eq!(shown_ids(&a), ["a"]);
    }

    #[test]
    fn header_still_works_when_home_failed_to_load() {
        let mut a = app(cfg(true));
        a.show_home(vec![]); // e.g. the new profile's home request failed
        keys(&mut a, "up right right");
        assert_eq!(a.header_focus, Some(2));
        keys(&mut a, "ok");
        assert!(matches!(a.page, Page::Settings { .. }), "Settings reachable");
    }

    #[test]
    fn home_key_leaves_settings() {
        let mut a = app(cfg(false));
        keys(&mut a, "up right right ok");
        assert!(matches!(a.page, Page::Settings { .. }));
        keys(&mut a, "right home");
        assert!(matches!(a.page, Page::Home));
        let mut a = app(cfg(false));
        keys(&mut a, "up right right ok home");
        assert!(matches!(a.page, Page::Home));
    }

    #[test]
    fn switching_profile_clears_the_old_profiles_rows() {
        let mut a = app(cfg(true));
        assert!(a.shelves_model.row_count() > 0);
        a.switch_user(2);
        assert_eq!(a.shelves_model.row_count(), 0, "no rows of the previous profile on screen");
        assert_eq!(a.ui.get_hero_title(), "");
    }

    #[test]
    fn hooks_run_on_play_and_on_waking_from_the_screensaver() {
        let mut c = cfg(false);
        c.hooks.insert("play".into(), "tv-cec-power on".into());
        c.hooks.insert("wake".into(), "tv-cec-power on".into());
        let mut a = app(c);
        HOOKS_RUN.with(|h| h.borrow_mut().clear());
        a.play(Item { kind: "Movie".into(), ..item("m", false) }, false);
        a.playing = false; // the video has ended (no player runs in tests)
        a.saver = Some(Saver { items: vec![item("b", false)], next: 0, front_b: false });
        keys(&mut a, "ok"); // any key wakes the screensaver
        assert!(a.saver.is_none());
        assert_eq!(HOOKS_RUN.with(|h| h.borrow().clone()), ["tv-cec-power on", "tv-cec-power on"]);
    }

    #[test]
    fn no_hook_configured_runs_nothing() {
        let mut a = app(cfg(false));
        HOOKS_RUN.with(|h| h.borrow_mut().clear());
        a.saver = Some(Saver { items: vec![item("b", false)], next: 0, front_b: false });
        keys(&mut a, "ok");
        assert!(HOOKS_RUN.with(|h| h.borrow().is_empty()));
    }

    fn outcome(ended: bool, cancelled: bool) -> player::Outcome {
        player::Outcome { ended, autoplay_cancelled: cancelled, ..Default::default() }
    }

    fn next_ep() -> Item {
        Item { kind: "Episode".into(), ..item("e2", false) }
    }

    #[test]
    fn after_an_episode_the_next_one_counts_down() {
        let mut a = app(cfg(false));
        a.after_playback(outcome(true, false), Some(next_ep()));
        let ch = a.chooser.as_ref().expect("next episode offered");
        assert_eq!(ch.item.id, "e2");
        assert_eq!(ch.countdown, Some(AUTOPLAY_SECS));
    }

    #[test]
    fn no_countdown_with_autoplay_off_or_after_cancel() {
        let mut c = cfg(false);
        c.autoplay = false;
        let mut a = app(c);
        a.after_playback(outcome(true, false), Some(next_ep()));
        assert_eq!(a.chooser.as_ref().map(|c| c.countdown), Some(None), "offered, not started");
        let mut a = app(cfg(false));
        a.after_playback(outcome(true, true), Some(next_ep()));
        assert_eq!(a.chooser.as_ref().map(|c| c.countdown), Some(None), "Cancel in Up next stops autoplay");
    }

    #[test]
    fn play_now_starts_the_next_episode_at_once() {
        let mut a = app(cfg(false));
        let out = player::Outcome { next_requested: true, ..Default::default() };
        a.after_playback(out, Some(next_ep()));
        assert!(a.playing);
        assert!(a.chooser.is_none());
    }

    fn helper_key(a: &mut App, key: &str) {
        a.remote_msg(remote::Msg::Key(remote::Raw::new("Air remote", key)));
    }

    #[test]
    fn remote_has_its_own_settings_category() {
        let a = app(cfg(false));
        let ids: Vec<_> = a.settings_rows(1).iter().map(|r| r.0).collect();
        assert!(ids.contains(&SettingId::RemoteSetup) && ids.contains(&SettingId::Key(0)));
        assert!(!a.settings_rows(0).iter().any(|r| r.0 == SettingId::Key(0)), "moved out of Playback");
    }

    #[test]
    fn the_remote_wizard_learns_from_the_helper_only() {
        let mut a = app(cfg(false));
        a.start_wizard(None);
        assert!(a.ui.get_remote_open());
        assert_eq!(a.ui.get_remote_phase(), "intro");
        // keys on the intro do nothing but the intro; learning starts with Start
        a.wizard.as_mut().unwrap().begin(std::time::Instant::now() - Duration::from_secs(1));
        a.render_remote();
        // Couchfin's own keys do nothing while it listens (the same press also comes from the helper)
        let page = a.ui.get_page();
        assert!(a.key("down"));
        assert_eq!(a.ui.get_page(), page);
        for k in ["KEY_UP", "KEY_DOWN", "KEY_LEFT", "KEY_RIGHT", "KEY_SELECT"] {
            helper_key(&mut a, k);
        }
        assert_eq!(a.wizard.as_ref().unwrap().i, 5);
        assert_eq!(a.ui.get_remote_key_label(), "Back");
        assert!(a.ui.get_remote_can_skip());
    }

    #[test]
    fn saving_the_remote_waits_for_the_helper() {
        let mut a = app(cfg(false));
        a.start_wizard(None);
        a.wizard.as_mut().unwrap().begin(std::time::Instant::now() - Duration::from_secs(1));
        for k in ["KEY_UP", "KEY_DOWN", "KEY_LEFT", "KEY_RIGHT", "KEY_SELECT"] {
            helper_key(&mut a, k);
        }
        while a.wizard.as_ref().is_some_and(|w| w.phase == remote::Phase::Learning) {
            helper_key(&mut a, "KEY_SELECT");
        }
        assert_eq!(a.ui.get_remote_phase(), "summary");
        helper_key(&mut a, "KEY_SELECT"); // Save
        assert!(a.remote_saving.is_some() && a.wizard.is_some(), "still open until the helper says so");
        a.remote_msg(remote::Msg::Ok);
        assert!(a.wizard.is_none() && !a.ui.get_remote_open());
        assert_eq!(a.remote_map.len(), 1);
        assert_eq!(a.remote_map[0].from, "KEY_SELECT");
    }

    #[test]
    fn opened_by_mistake_the_remote_wizard_closes_with_back() {
        let mut a = app(cfg(false));
        a.start_wizard(None);
        assert!(a.key("back"));
        assert!(a.wizard.is_none() && !a.ui.get_remote_open());
    }

    #[test]
    fn losing_the_helper_closes_the_remote_wizard() {
        let mut a = app(cfg(false));
        a.start_wizard(None);
        a.remote_msg(remote::Msg::Closed);
        assert!(a.wizard.is_none() && !a.ui.get_remote_open());
    }

    #[test]
    fn the_night_clock_needs_no_server_and_any_key_ends_it() {
        let mut c = cfg(false);
        c.screensaver_style = "clock".into();
        c.token = "t".into();
        let mut a = app(c);
        a.start_saver();
        assert!(a.saver.is_some(), "starts at once: nothing to fetch");
        assert_eq!(a.ui.get_saver_style(), "clock");
        assert!(!a.ui.get_saver_date().is_empty());
        let (x, y) = (a.ui.get_saver_x(), a.ui.get_saver_y());
        a.saver_step();
        assert!((a.ui.get_saver_x(), a.ui.get_saver_y()) != (x, y), "it drifts, so nothing burns in");
        assert!(a.key("down"));
        assert!(a.saver.is_none() && !a.ui.get_saver_on());
    }

    #[test]
    fn the_screensaver_can_be_previewed_from_settings() {
        let mut c = cfg(false);
        c.screensaver_style = "clock".into();
        c.screensaver_min = 0; // even when it's switched off
        c.token = "t".into();
        c.hooks.insert("screensaver".into(), "tv-idle-standby start 60".into());
        c.hooks.insert("wake".into(), "tv-cec-power on".into());
        let mut a = app(c);
        let focus = a.settings_rows(3).iter().position(|r| r.0 == SettingId::SaverPreview).unwrap();
        a.page = Page::Settings { cat: 3, focus, pane: 1 };
        a.render_settings();
        HOOKS_RUN.with(|h| h.borrow_mut().clear());
        assert!(a.key("ok"));
        assert!(a.ui.get_saver_on());
        assert!(a.key("ok"), "any key ends the preview");
        assert!(!a.ui.get_saver_on());
        assert!(matches!(a.page, Page::Settings { cat: 3, .. }), "back where it was");
        assert!(HOOKS_RUN.with(|h| h.borrow().is_empty()), "a preview doesn't put the TV to sleep");
    }

    #[test]
    fn screensaver_style_is_a_display_setting() {
        let a = app(cfg(false));
        let ids: Vec<_> = a.settings_rows(3).iter().map(|r| r.0).collect();
        assert!(ids.contains(&SettingId::SaverStyle));
    }

    #[test]
    fn the_night_clock_never_leaves_the_screen() {
        for step in 0..500 {
            let (x, y) = clock_spot(step);
            assert!((0.08..=0.92).contains(&x) && (0.08..=0.92).contains(&y), "{step}: {x} {y}");
        }
    }

    #[test]
    fn the_sign_in_page_offers_a_password_and_another_server() {
        let mut c = cfg(false);
        c.token.clear();
        let mut a = app(c);
        quick_connect(&mut a);
        assert_eq!(a.ui.get_page(), "login");
        a.key("ok");
        assert!(a.ui.get_signin_open() && !a.ui.get_signin_server_only());
        // typed on a real keyboard
        for k in ["char:c", "char:k"] {
            a.key(k);
        }
        assert_eq!(a.ui.get_signin_fields().row_data(1).unwrap(), "ck");
        a.key("back");
        assert!(!a.ui.get_signin_open() && a.signin.is_none());
        a.key("right");
        a.key("ok");
        assert!(a.ui.get_signin_server_only());
    }

    #[test]
    fn adding_a_user_cannot_change_the_server() {
        let mut a = app(cfg(false));
        a.login_return = a.api.cfg.accounts.first().cloned();
        quick_connect(&mut a);
        assert!(!a.ui.get_login_can_change_server());
        a.key("right");
        a.key("ok");
        assert!(!a.ui.get_signin_server_only(), "still the password form");
    }

    #[test]
    fn a_click_does_what_ok_does_there() {
        let mut a = app(cfg(false));
        a.page = Page::Settings { cat: 0, focus: 0, pane: 0 };
        a.render_settings();
        a.click("setcat", 2, 0); // Sound
        assert!(matches!(a.page, Page::Settings { cat: 2, pane: 0, .. }));
        let before = a.api.cfg.sounds;
        a.click("setrow", 0, 0); // Interface sounds: a switch
        assert_eq!(a.api.cfg.sounds, !before);
        assert!(matches!(a.page, Page::Settings { cat: 2, focus: 0, pane: 1 }));
        a.click("nothing-here", 0, 0);
        assert!(matches!(a.page, Page::Settings { cat: 2, .. }), "an unknown target does nothing");
    }

    #[test]
    fn the_wheel_moves_like_the_arrows() {
        let mut a = app(cfg(false));
        a.page = Page::Settings { cat: 0, focus: 0, pane: 0 };
        a.render_settings();
        a.wheel(0.0, -25.0);
        assert!(matches!(a.page, Page::Settings { cat: 0, .. }), "less than a notch: nothing yet");
        a.wheel(0.0, -55.0); // 80 in all: two notches down
        assert!(matches!(a.page, Page::Settings { cat: 2, .. }));
        a.wheel(0.0, 40.0);
        assert!(matches!(a.page, Page::Settings { cat: 1, .. }));
    }

    #[test]
    fn clicking_the_sign_in_keyboard_types() {
        let mut c = cfg(false);
        c.token.clear();
        let mut a = app(c);
        quick_connect(&mut a);
        a.click("login", 0, 0);
        assert!(a.signin.is_some());
        a.click("signinkey", signin::COLS + 2, 0); // "e"
        assert_eq!(a.signin.as_ref().unwrap().fields[signin::USER], "e");
        a.click("signinfield", signin::PASSWORD, 0);
        assert_eq!(a.signin.as_ref().unwrap().focus, signin::PASSWORD);
    }

    #[test]
    fn a_real_mouse_click_reaches_the_click_handler() {
        use slint::platform::{PointerEventButton, WindowEvent};
        let mut a = app(cfg(false));
        a.ui.window().set_size(slint::PhysicalSize::new(1280, 720));
        a.page = Page::Settings { cat: 0, focus: 0, pane: 0 };
        a.render_settings();
        let got: Rc<RefCell<Vec<(String, i32, i32)>>> = Default::default();
        let g = got.clone();
        a.ui.global::<Mouse>().on_click(move |w, x, y| g.borrow_mut().push((w.to_string(), x, y)));
        let backs = Rc::new(std::cell::Cell::new(0));
        let b2 = backs.clone();
        a.ui.global::<Mouse>().on_back(move || b2.set(b2.get() + 1));
        let at = |x: f32, y: f32, button, a: &App| {
            let position = slint::LogicalPosition::new(x, y);
            a.ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
            a.ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        // the categories on the left: Playback, Remote, Sound, Display… 60 px apart from y≈116
        at(200.0, 296.0, PointerEventButton::Left, &a);
        assert_eq!(got.borrow().as_slice(), [("setcat".to_string(), 3, 0)]);
        at(640.0, 700.0, PointerEventButton::Right, &a);
        assert_eq!(backs.get(), 1, "right-click is Back");
    }

    #[test]
    fn f11_switches_between_a_window_and_full_screen() {
        let mut a = app(cfg(false));
        let was = a.fullscreen;
        assert!(a.key("char:\u{f70e}"));
        assert_eq!(a.fullscreen, !was);
    }

    #[test]
    fn up_next_and_autoplay_are_playback_settings() {
        let a = app(cfg(false));
        let ids: Vec<_> = a.settings_rows(0).iter().map(|r| r.0).collect();
        assert!(ids.contains(&SettingId::UpNext) && ids.contains(&SettingId::Autoplay));
    }

    #[test]
    fn ok_on_any_episode_opens_its_menu() {
        let mut a = app(cfg(false));
        let ep = Item { kind: "Episode".into(), ..item("e1", false) };
        a.page = Page::Series {
            series: Item { kind: "Series".into(), ..item("s", false) },
            seasons: vec![],
            season: 0,
            eps: vec![ep],
            ep: 0,
            pane: 1,
        };
        keys(&mut a, "ok");
        assert!(a.chooser.is_some(), "menu, not straight into playback");
        assert!(!a.playing);
    }

    #[test]
    fn menu_on_a_recommendation_acts_on_that_title() {
        let mut a = app(cfg(false));
        let extras = api::Extras { similar: vec![item("other", false)], ..Default::default() };
        a.page =
            Page::Detail { item: item("movie", false), focus: 0, extras: Rc::new(extras), zone: 2, cast: 0, sim: 0 };
        keys(&mut a, "menu");
        assert_eq!(a.chooser.as_ref().map(|c| c.item.id.as_str()), Some("other"), "the menu is for the recommendation");
        a.close_chooser();
        a.page = Page::Detail { item: item("movie", false), focus: 0, extras: Rc::default(), zone: 1, cast: 0, sim: 0 };
        assert!(a.focused_item().is_none(), "no title menu on a person");
    }

    fn pad() -> PinPad {
        PinPad { mode: PinMode::Set, digits: String::new(), cur: 0 }
    }

    fn press_all(p: &mut PinPad, keys: &str) -> PinStep {
        let mut last = PinStep::Typing;
        for k in keys.split_whitespace() {
            last = p.press(k);
        }
        last
    }

    #[test]
    fn pin_digits_chosen_with_the_arrows() {
        let mut p = pad();
        // 1, then 9 (down from 0), then 0, then 2
        let step = press_all(&mut p, "up ok down ok ok up up ok");
        assert_eq!(step, PinStep::Done("1902".into()));
    }

    #[test]
    fn pin_typed_with_number_keys() {
        let mut p = pad();
        assert_eq!(press_all(&mut p, "char:4 char:3 char:2 char:1"), PinStep::Done("4321".into()));
    }

    #[test]
    fn pin_left_deletes_and_back_on_empty_cancels() {
        let mut p = pad();
        assert_eq!(press_all(&mut p, "char:1 char:2 left delete"), PinStep::Typing);
        assert!(p.digits.is_empty());
        assert_eq!(p.press("back"), PinStep::Cancel);
    }

    fn item(id: &str, fav: bool) -> Item {
        Item { id: id.into(), title: id.into(), favorite: fav, ..Default::default() }
    }

    #[test]
    fn refilter_adds_titles_that_now_match_and_drops_the_rest() {
        // Favourites filter shows a; b was favourited elsewhere, a was unfavourited
        let all = vec![item("a", false), item("b", true), item("c", false)];
        let (items, filter) = refilter(&all, "favorites");
        assert_eq!(filter, "favorites");
        assert_eq!(items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn refilter_falls_back_to_everything_when_nothing_matches() {
        let all = vec![item("a", false), item("b", false)];
        let (items, filter) = refilter(&all, "favorites");
        assert_eq!(filter, "all");
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn pin_ignores_other_keys() {
        let mut p = pad();
        assert_eq!(press_all(&mut p, "char:a menu pageup"), PinStep::Typing);
        assert!(p.digits.is_empty());
    }
}
