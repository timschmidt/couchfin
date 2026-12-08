//! Screen mirroring (Miracast): a phone or computer shows its screen through Couchfin.
//!
//! The network half is a system daemon, `nebula-miracast` (in the Anker Nebula port's
//! nebula-utils; any daemon speaking the same protocol works): Wi-Fi Direct pairing and the
//! WFD session with the source. Couchfin talks to it on a Unix socket, one line per message,
//! and plays the picture with mpv: MPEG-TS in RTP, sent to a UDP port.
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
    /// the picture comes to this UDP port, from this source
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
        // MPEG-TS from the first packet: a short look is enough to find the streams
        "--demuxer-lavf-analyzeduration=0.4".into(),
        "--demuxer-lavf-probesize=65536".into(),
        "--osd-level=1".into(),
        "--osd-font-size=40".into(),
        "--cursor-autohide=always".into(),
        "--quiet".into(),
        "--msg-level=all=warn".into(),
        format!("--force-media-title={}", if peer.is_empty() { "Screen mirroring" } else { peer }),
    ];
    if let Ok(extra) = std::env::var("COUCHFIN_MPV_ARGS") {
        a.extend(extra.split_whitespace().map(String::from));
    }
    a.push(format!("rtp://0.0.0.0:{port}"));
    Ok(a)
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
                                // mpv joins mid-stream: a key frame once it's listening
                                idr_at = Some(tokio::time::Instant::now() + Duration::from_millis(2500));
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
            _ = sleep_until(idr_at) => {
                idr_at = None;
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
    fn mpv_plays_the_rtp_port_last() {
        let dir = std::env::temp_dir().join(format!("couchfin-mirror-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = mpv_args(1028, "Phone", &dir).unwrap();
        assert_eq!(a.last().unwrap(), "rtp://0.0.0.0:1028");
        assert!(a.contains(&"--force-media-title=Phone".to_string()));
        assert!(std::fs::read_to_string(dir.join("mirror-input.conf")).unwrap().contains("BS          quit"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
