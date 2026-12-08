//! Settings → VPN: WireGuard tunnels kept by NetworkManager (`nmcli`), so they work like any
//! other connection of the system and survive Couchfin. Couchfin can bring its chosen tunnel up
//! before it talks to the Jellyfin server (a server at home, reached from elsewhere).
//!
//! A configuration is added from a phone or computer: Couchfin serves a one-page form on the
//! local network (`import_server`), at an address with a random token that is shown on screen
//! (also as a QR code), and imports what is pasted there with `nmcli connection import`.
//! Typing a 44-character key with a remote is not a reasonable thing to ask of anyone.
//!
//! Every call here except `import_server` runs `nmcli` and waits for it: call them off the UI
//! thread (`spawn_blocking`).

use crate::wifi::{nmcli, split_terse};
use std::io::Write;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The name (and interface name, at most 15 characters) of a tunnel added through Couchfin.
pub const IMPORTED: &str = "couchfin-wg";

/// A WireGuard connection NetworkManager knows.
#[derive(Clone, Debug, PartialEq)]
pub struct Tunnel {
    pub name: String,
    pub active: bool,
}

/// Whether NetworkManager runs here (WireGuard support is in NetworkManager itself).
pub fn available() -> bool {
    nmcli(&["-t", "-f", "RUNNING", "general"]).is_ok_and(|s| s.trim() == "running")
}

pub fn tunnels() -> Result<Vec<Tunnel>, String> {
    nmcli(&["-t", "-f", "NAME,TYPE,ACTIVE", "connection", "show"]).map(|s| parse_tunnels(&s))
}

fn parse_tunnels(s: &str) -> Vec<Tunnel> {
    s.lines()
        .map(split_terse)
        .filter(|f| f.get(1).is_some_and(|t| t == "wireguard"))
        .map(|f| Tunnel { name: f[0].clone(), active: f.get(2).is_some_and(|a| a == "yes") })
        .collect()
}

pub fn up(name: &str) -> Result<(), String> {
    nmcli(&["--wait", "20", "connection", "up", "id", name]).map(|_| ()).map_err(|e| explain(&e))
}

pub fn down(name: &str) -> Result<(), String> {
    nmcli(&["connection", "down", "id", name]).map(|_| ()).map_err(|e| explain(&e))
}

pub fn remove(name: &str) -> Result<(), String> {
    nmcli(&["connection", "delete", "id", name]).map(|_| ()).map_err(|e| explain(&e))
}

fn explain(e: &str) -> String {
    if e.contains("Not authorized") || e.contains("Insufficient privileges") {
        "Not allowed to change the network (NetworkManager permissions)".into()
    } else if e.contains("unknown connection") {
        "That VPN isn't set up any more".into()
    } else {
        e.to_string()
    }
}

/// Checks that `conf` looks like a wg-quick configuration and returns it with plain line ends.
pub fn check_conf(conf: &str) -> Result<String, String> {
    let conf = conf.replace("\r\n", "\n").replace('\r', "\n");
    let has = |key: &str| {
        conf.lines().any(|l| {
            let l = l.trim();
            l.split('=').next().is_some_and(|k| k.trim().eq_ignore_ascii_case(key)) && l.contains('=')
        })
    };
    let section = |name: &str| conf.lines().any(|l| l.trim().eq_ignore_ascii_case(name));
    if !section("[Interface]") || !section("[Peer]") {
        return Err("That isn't a WireGuard configuration: it needs [Interface] and [Peer]".into());
    }
    for key in ["PrivateKey", "Address", "PublicKey", "Endpoint"] {
        if !has(key) {
            return Err(format!("The configuration has no {key}"));
        }
    }
    Ok(conf.trim().to_string() + "\n")
}

/// Adds `conf` as the tunnel IMPORTED (replacing an earlier one), not started automatically:
/// Couchfin, or the user, starts it.
pub fn import(conf: &str) -> Result<String, String> {
    let conf = check_conf(conf)?;
    // nmcli names the connection and its interface after the file
    let dir = std::env::temp_dir().join(format!("couchfin-vpn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("{IMPORTED}.conf"));
    let written = (|| {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&file)?;
        f.write_all(conf.as_bytes())
    })();
    let r = written.map_err(|e| e.to_string()).and_then(|()| {
        if tunnels().unwrap_or_default().iter().any(|t| t.name == IMPORTED) {
            let _ = remove(IMPORTED);
        }
        let path = file.to_string_lossy();
        nmcli(&["connection", "import", "type", "wireguard", "file", &path]).map_err(|e| explain(&e))?;
        nmcli(&["connection", "modify", IMPORTED, "connection.autoconnect", "no"]).map_err(|e| explain(&e))?;
        Ok(IMPORTED.to_string())
    });
    let _ = std::fs::remove_dir_all(&dir); // the private key doesn't stay in /tmp
    r
}

/// This machine's address on the local network, for the import page's URL.
pub fn local_address() -> Option<String> {
    // no packet is sent: connecting a UDP socket only picks the route
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then(|| ip.to_string())
}

/// A random token for the import page's address, so nobody else on the network can post a
/// configuration.
pub fn token() -> String {
    let mut b = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    const ABC: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    b.iter().map(|x| ABC[*x as usize % ABC.len()] as char).collect()
}

pub const IMPORT_PORT: u16 = 8099;

/// Serves the import form at http://<this machine>:IMPORT_PORT/<token> until `stop` fires or a
/// configuration has been imported. Each pasted configuration goes to `on_conf`, whose answer
/// (the tunnel's name, or why it failed) is shown on the page; serving ends after a success.
pub async fn import_server(
    token: String,
    mut stop: tokio::sync::oneshot::Receiver<()>,
    on_conf: impl Fn(String) -> Result<String, String> + Send + Sync + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", IMPORT_PORT)).await?;
    let on_conf = std::sync::Arc::new(on_conf);
    loop {
        let (mut sock, _) = tokio::select! {
            _ = &mut stop => return Ok(()),
            c = listener.accept() => c?,
        };
        let req = match tokio::time::timeout(std::time::Duration::from_secs(10), read_request(&mut sock)).await {
            Ok(Ok(r)) => r,
            _ => continue,
        };
        let path = format!("/{token}");
        let (status, body, done) = match (req.method.as_str(), req.path.as_str()) {
            ("GET", p) if p == path => ("200 OK", page(""), false),
            ("POST", p) if p == path => {
                let conf = form_field(&req.body, "conf").unwrap_or_default();
                let f = on_conf.clone();
                match tokio::task::spawn_blocking(move || f(conf)).await {
                    Ok(Ok(name)) => (
                        "200 OK",
                        page(&format!("<p class=ok>Added as “{}”. You can close this page.</p>", html(&name))),
                        true,
                    ),
                    Ok(Err(e)) => ("200 OK", page(&format!("<p class=err>{}</p>", html(&e))), false),
                    Err(e) => ("500 Internal Server Error", page(&html(&e.to_string())), false),
                }
            }
            _ => ("404 Not Found", "Not found\n".to_string(), false),
        };
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        let _ = sock.shutdown().await;
        if done {
            return Ok(());
        }
    }
}

struct Request {
    method: String,
    path: String,
    body: String,
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> std::io::Result<Request> {
    const MAX: usize = 64 * 1024;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").split('?').next().unwrap_or("").to_string();
    let len = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0)
        .min(MAX);
    while buf.len() < head_end + len {
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let end = buf.len().min(head_end + len);
    Ok(Request { method, path, body: String::from_utf8_lossy(&buf[head_end..end]).to_string() })
}

/// One field of an application/x-www-form-urlencoded body.
fn form_field(body: &str, name: &str) -> Option<String> {
    body.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (url_decode(k) == name).then(|| url_decode(v))
    })
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn page(note: &str) -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Couchfin · WireGuard</title><style>
body{{font-family:system-ui,sans-serif;background:#0d1117;color:#e6edf3;max-width:40em;margin:2em auto;padding:0 1em}}
textarea{{width:100%;height:16em;font-family:monospace;background:#161b22;color:#e6edf3;border:1px solid #30363d;border-radius:6px;padding:.5em;box-sizing:border-box}}
button{{margin-top:1em;padding:.7em 2em;font-size:1em;border:0;border-radius:6px;background:#4c8dff;color:#fff}}
.ok{{color:#3fb950}}.err{{color:#f85149}}small{{color:#8b949e}}
</style></head><body><h1>WireGuard for Couchfin</h1>{note}
<form method="post"><p>Paste the tunnel's configuration (the <code>.conf</code> file your VPN server gave you, with <code>[Interface]</code> and <code>[Peer]</code>):</p>
<textarea name="conf" required autofocus spellcheck="false"></textarea><br><button type="submit">Add to the projector</button></form>
<p><small>It travels over your local network to the projector and is kept by NetworkManager.</small></p></body></html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONF: &str = "[Interface]\r\nPrivateKey = aGVsbG8=\r\nAddress = 10.8.0.2/32\r\nDNS = 10.8.0.1\r\n\r\n[Peer]\r\nPublicKey = d29ybGQ=\r\nAllowedIPs = 0.0.0.0/0\r\nEndpoint = vpn.example.org:51820\r\n";

    #[test]
    fn only_wireguard_connections_are_tunnels() {
        let out = "Home:802-11-wireless:yes\nwg0:wireguard:no\ncouchfin-wg:wireguard:yes\nlo:loopback:yes\n";
        assert_eq!(
            parse_tunnels(out),
            [Tunnel { name: "wg0".into(), active: false }, Tunnel { name: "couchfin-wg".into(), active: true }]
        );
    }

    #[test]
    fn a_configuration_is_checked_and_cleaned() {
        let c = check_conf(CONF).unwrap();
        assert!(!c.contains('\r') && c.ends_with("51820\n"));
        assert!(check_conf("[Interface]\nPrivateKey = x\n").unwrap_err().contains("[Peer]"));
        assert!(check_conf(&CONF.replace("Endpoint", "#Endpont")).unwrap_err().contains("Endpoint"));
    }

    #[test]
    fn form_bodies_are_decoded() {
        let body = "x=1&conf=%5BInterface%5D%0D%0APrivateKey+%3D+a%2Bb%3D&y=%";
        assert_eq!(form_field(body, "conf").unwrap(), "[Interface]\r\nPrivateKey = a+b=");
        assert_eq!(form_field(body, "y").unwrap(), "%");
        assert_eq!(form_field(body, "nope"), None);
    }

    #[test]
    fn tokens_are_eight_unambiguous_characters() {
        let t = token();
        assert_eq!(t.len(), 8);
        assert!(t.chars().all(|c| c.is_ascii_lowercase() || ('2'..='9').contains(&c)));
        assert!(!t.contains('l') && !t.contains('o') && !t.contains('i'));
    }

    #[tokio::test]
    async fn the_form_is_served_and_a_paste_imported() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let got = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let g = got.clone();
        let server = tokio::spawn(import_server("tok".into(), rx, move |c| {
            *g.lock().unwrap() = c;
            Ok("couchfin-wg".into())
        }));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let get = raw("GET /tok HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(get.starts_with("HTTP/1.1 200") && get.contains("<textarea"));
        assert!(raw("GET /wrong HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 404"));
        let body = "conf=%5BInterface%5D";
        let post = raw(&format!("POST /tok HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len())).await;
        assert!(post.contains("Added as"));
        assert_eq!(*got.lock().unwrap(), "[Interface]");
        server.await.unwrap().unwrap(); // a success ends serving
        drop(tx);
    }

    async fn raw(req: &str) -> String {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", IMPORT_PORT)).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }
}
