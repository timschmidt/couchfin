//! Screen mirroring (Miracast): a phone or computer shows its screen through Couchfin.
//!
//! The network half is a system daemon, `nebula-miracast` (in the Anker Nebula port's
//! nebula-utils; any daemon speaking the same protocol works): Wi-Fi Direct pairing and the
//! WFD session with the source. Couchfin talks to it on a Unix socket, one line per message,
//! and plays the picture with mpv: MPEG-TS, which the daemon passes on to a UDP port on
//! 127.0.0.1 after taking off the RTP headers it came in (mpv reads RTP without an SDP
//! description as damaged MPEG-TS).
//!
//!   Couchfin → daemon: `start NAME`, `idr` (ask for a key frame), `stop`
//!   daemon → Couchfin: `listening NAME`, `connecting PEER`, `play PORT PEER`,
//!                      `ended REASON`, `error TEXT`
//!
//! Closing the socket stops Wi-Fi Direct again.

use anyhow::{Context, Result};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

pub const SOCKET: &str = "/run/nebula-miracast.sock";

/// Whether a mirroring daemon runs on this machine.
pub fn available() -> bool {
    std::path::Path::new(SOCKET).exists()
}

#[derive(Debug, PartialEq)]
pub enum Event {
    /// waiting for a source; the name it's advertised as
    Listening(String),
    /// a source is pairing
    Connecting(String),
    /// the picture (MPEG-TS) comes to this UDP port on 127.0.0.1, from this source
    Playing(u16, String),
    /// the source left (or the viewer did); waiting for the next one
    Ended(String),
    Error(String),
}

pub fn parse(line: &str) -> Option<Event> {
    let (word, rest) = line.trim_end().split_once(' ').unwrap_or((line.trim_end(), ""));
    Some(match word {
        "listening" => Event::Listening(rest.into()),
        "connecting" => Event::Connecting(rest.into()),
        "play" => {
            let (port, peer) = rest.split_once(' ').unwrap_or((rest, ""));
            Event::Playing(port.parse().ok()?, peer.into())
        }
        "ended" => Event::Ended(rest.into()),
        "error" => Event::Error(rest.into()),
        _ => return None,
    })
}

/// Keys while mirroring: the remote's Back (and friends) ends it; volume works.
const INPUT_CONF: &str = "\
BS          quit
ESC         quit
STOP        quit
GO_BACK     quit
HOME        quit
q           quit
VOLUME_UP   add volume 5; show-text \"Volume ${volume}%\"
VOLUME_DOWN add volume -5; show-text \"Volume ${volume}%\"
MUTE        cycle mute
";

/// mpv for a mirrored screen: no cache and no waiting, so the picture follows the source.
pub fn mpv_args(port: u16, peer: &str, dir: &std::path::Path) -> Result<Vec<String>> {
    let conf = dir.join("mirror-input.conf");
    std::fs::write(&conf, INPUT_CONF).with_context(|| format!("writing {}", conf.display()))?;
    let mut a: Vec<String> = vec![
        "--fullscreen".into(),
        "--force-window=immediate".into(),
        "--input-default-bindings=no".into(),
        format!("--input-conf={}", conf.display()),
        "--profile=low-latency".into(),
        "--cache=no".into(),
        // the low-latency profile has no audio buffer at all: the sound stutters
        "--audio-buffer=0.1".into(),
        // software decoding, if it comes to that: four threads, one slice each (sources
        // encode for low latency in slices), which unlike frame threads adds no delay
        "--vd-lavc-threads=4".into(),
        "--vd-lavc-o=thread_type=slice".into(),
        // the daemon starts the stream at a key frame with its parameters, so the least look
        // finds everything; what's probed is played late by as long, for the whole session
        // (arrival to screen, measured over USB: 0.25 s at 0.5 s/1 MB, 0.19 s at this)
        "--demuxer-lavf-analyzeduration=0.05".into(),
        "--demuxer-lavf-probesize=32768".into(),
        // the sound: mpv leaves it off for some sources (GNOME Network Displays': its
        // track is announced before any of it comes), and then times the picture by a clock
        // that started half a second late
        "--aid=1".into(),
        "--osd-level=1".into(),
        "--osd-font-size=40".into(),
        "--cursor-autohide=always".into(),
        "--quiet".into(),
        "--msg-level=all=warn".into(),
        format!("--force-media-title={}", if peer.is_empty() { "Screen mirroring" } else { peer }),
        // for catching up (session())
        format!("--input-ipc-server={}", dir.join(IPC).display()),
    ];
    // Miracast is 8-bit H.264
    match crate::player::zero_copy("h264", 8) {
        Some(hwdec) => a.extend([
            "--vo=dmabuf-wayland".into(),
            format!("--hwdec={hwdec}"),
            // that output can't show software frames: the decoder rides out damage (a lost
            // packet; the daemon asks for a key frame) instead
            "--hwdec-software-fallback=no".into(),
        ]),
        // the daemon starts the stream at a key frame, so the hardware decoder fails only on
        // damage: after a few failures, software from then on, rather than a garbled picture
        None => a.push("--hwdec-software-fallback=5".into()),
    }
    if let Ok(extra) = std::env::var("COUCHFIN_MPV_ARGS") {
        a.extend(extra.split_whitespace().map(String::from));
    }
    // ~9 MB of UDP queue (in 188-byte packets), and an overflow is a glitch, not the end
    a.push(format!("udp://127.0.0.1:{port}?fifo_size=50000&overrun_nonfatal=1"));
    Ok(a)
}

const IPC: &str = "mirror-ipc.sock";

/// The playing speed for a backlog (seconds the newest received picture is ahead of the one
/// on screen). A stream played at its own pace never makes up a delay: a Wi-Fi stall starves
/// the sound, mpv's clock waits for it, and from then on everything is that much later. So
/// a little faster (pitch kept) while behind, back to normal once caught up. A stream that
/// keeps up has 0.10-0.14 s of backlog (measured: decoding and the sound's buffer).
pub fn catch_up_speed(backlog: f64, now: f64) -> f64 {
    if backlog > 0.8 {
        1.25
    } else if backlog > 0.35 {
        now.max(1.15)
    } else if backlog < 0.2 {
        1.0
    } else {
        now
    }
}

/// mpv's JSON IPC, just for the backlog and the speed.
struct Ipc {
    lines: tokio::io::Lines<BufReader<OwnedReadHalf>>,
    w: OwnedWriteHalf,
    speed: f64,
}

impl Ipc {
    async fn connect() -> Option<Ipc> {
        let s = UnixStream::connect(crate::player::run_dir().ok()?.join(IPC)).await.ok()?;
        let (r, w) = s.into_split();
        Some(Ipc { lines: BufReader::new(r).lines(), w, speed: 1.0 })
    }

    async fn get(&mut self, prop: &str) -> Option<f64> {
        let q = serde_json::json!({ "command": ["get_property", prop], "request_id": 1 });
        self.w.write_all(format!("{q}\n").as_bytes()).await.ok()?;
        loop {
            let v: serde_json::Value = serde_json::from_str(&self.lines.next_line().await.ok()??).ok()?;
            if v.get("request_id").and_then(|i| i.as_u64()) == Some(1) {
                return v.get("data").and_then(|d| d.as_f64());
            }
        }
    }

    /// One look at the backlog, and the speed set to match. None: mpv isn't answering.
    async fn catch_up(&mut self) -> Option<()> {
        let backlog = self.get("demuxer-cache-time").await? - self.get("time-pos").await?;
        let speed = catch_up_speed(backlog, self.speed);
        if speed != self.speed {
            let q = serde_json::json!({ "command": ["set_property", "speed", speed], "request_id": 2 });
            self.w.write_all(format!("{q}\n").as_bytes()).await.ok()?;
            self.speed = speed;
        }
        Some(())
    }
}

fn player(port: u16, peer: &str) -> Result<Child> {
    let dir = crate::player::run_dir()?;
    let log = crate::player::fresh_log(&crate::player::log_dir(), "mirror.log")?;
    Command::new(crate::player::mpv_program())
        .args(mpv_args(port, peer, &dir)?)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .context("failed to start mpv (is it installed?)")
}

async fn wait(p: &mut Option<Child>) -> std::io::Result<std::process::ExitStatus> {
    match p {
        Some(c) => c.wait().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(t: Option<tokio::time::Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

/// Waits for sources and plays each one, until `stop` fires, the viewer leaves a picture
/// (Back in mpv), or the daemon goes away. Every event goes to `tell` as it happens.
pub async fn session(name: String, mut stop: oneshot::Receiver<()>, tell: impl Fn(Event)) -> Result<()> {
    let s = UnixStream::connect(SOCKET).await.context("the screen mirroring service isn't running")?;
    let (r, mut w) = s.into_split();
    w.write_all(format!("start {name}\n").as_bytes()).await?;
    let mut lines = BufReader::new(r).lines();
    let mut mpv: Option<Child> = None;
    let mut idr_at = None;
    let mut idr_left = 0;
    let mut ipc: Option<Ipc> = None;
    let mut look_at = None;
    loop {
        tokio::select! {
            _ = &mut stop => break,
            l = lines.next_line() => {
                let Some(l) = l? else {
                    tell(Event::Error("The screen mirroring service stopped".into()));
                    break;
                };
                let Some(ev) = parse(&l) else { continue };
                match &ev {
                    Event::Playing(port, peer) => {
                        if let Some(mut old) = mpv.take() {
                            let _ = old.kill().await;
                        }
                        match player(*port, peer) {
                            Ok(c) => {
                                mpv = Some(c);
                                ipc = None;
                                look_at = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                // mpv joins mid-stream: key frames once it's listening, twice in
                                // case the first comes before mpv reads its socket
                                idr_at = Some(tokio::time::Instant::now() + Duration::from_millis(1000));
                                idr_left = 2;
                            }
                            Err(e) => {
                                tell(Event::Error(format!("{e:#}")));
                                continue;
                            }
                        }
                    }
                    Event::Ended(_) | Event::Error(_) => {
                        if let Some(mut old) = mpv.take() {
                            let _ = old.kill().await;
                        }
                        idr_at = None;
                        ipc = None;
                        look_at = None;
                    }
                    _ => {}
                }
                tell(ev);
            }
            _ = wait(&mut mpv) => {
                // Back while watching: the viewer is done with mirroring
                mpv = None;
                break;
            }
            _ = sleep_until(look_at) => {
                look_at = Some(tokio::time::Instant::now() + Duration::from_millis(500));
                if ipc.is_none() {
                    ipc = Ipc::connect().await;
                }
                if let Some(i) = ipc.as_mut() {
                    let answered = tokio::time::timeout(Duration::from_millis(300), i.catch_up()).await;
                    if !matches!(answered, Ok(Some(()))) {
                        ipc = None; // gone or stuck: connect again next time
                    }
                }
            }
            _ = sleep_until(idr_at) => {
                idr_left -= 1;
                idr_at = (idr_left > 0).then(|| tokio::time::Instant::now() + Duration::from_millis(2000));
                let _ = w.write_all(b"idr\n").await;
            }
        }
    }
    if let Some(mut c) = mpv.take() {
        let _ = c.kill().await;
    }
    let _ = w.write_all(b"stop\n").await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_lines_are_parsed() {
        assert_eq!(parse("listening Nebula Capsule\n"), Some(Event::Listening("Nebula Capsule".into())));
        assert_eq!(parse("play 1028 Office PC"), Some(Event::Playing(1028, "Office PC".into())));
        assert_eq!(parse("play 1028"), Some(Event::Playing(1028, "".into())));
        assert_eq!(parse("ended The source disconnected"), Some(Event::Ended("The source disconnected".into())));
        assert_eq!(parse("play x y"), None);
        assert_eq!(parse("hello"), None);
    }

    #[test]
    fn behind_means_faster_until_caught_up() {
        assert_eq!(catch_up_speed(0.14, 1.0), 1.0); // keeping up
        assert_eq!(catch_up_speed(0.3, 1.0), 1.0);
        assert_eq!(catch_up_speed(0.4, 1.0), 1.15);
        assert_eq!(catch_up_speed(0.25, 1.15), 1.15); // not yet caught up
        assert_eq!(catch_up_speed(0.15, 1.15), 1.0);
        assert_eq!(catch_up_speed(1.5, 1.0), 1.25);
        assert_eq!(catch_up_speed(0.5, 1.25), 1.25);
    }

    #[test]
    fn mpv_plays_the_udp_port_last() {
        let dir = std::env::temp_dir().join(format!("couchfin-mirror-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = mpv_args(1029, "Phone", &dir).unwrap();
        assert!(a.last().unwrap().starts_with("udp://127.0.0.1:1029?"));
        assert!(a.contains(&"--force-media-title=Phone".to_string()));
        assert!(std::fs::read_to_string(dir.join("mirror-input.conf")).unwrap().contains("BS          quit"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
