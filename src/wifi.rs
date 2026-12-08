//! Settings → Wi-Fi, through NetworkManager's `nmcli`. Appears only where `nmcli` finds a
//! Wi-Fi device, so a TV box on Ethernet or without NetworkManager never shows it.
//!
//! Every call here runs `nmcli` and waits for it: call them off the UI thread (`spawn`).
//! Joining needs NetworkManager's permission for the session's user; distributions grant it
//! to the active local session or to a group (on the Nebula projector, polkit lets `netdev`).

use std::process::Command;

/// A network in range.
#[derive(Clone, Debug, PartialEq)]
pub struct Net {
    pub ssid: String,
    /// 0..=100
    pub signal: u8,
    /// needs a password (WEP/WPA); `false` for open networks
    pub secure: bool,
    /// the one we're on
    pub in_use: bool,
    /// NetworkManager has a saved connection for it (password and all)
    pub known: bool,
}

impl Net {
    /// "Home  ·  72 %  ·  locked" for the list of choices.
    pub fn label(&self) -> String {
        let mut s = format!("{}  ·  {} %", self.ssid, self.signal);
        if self.in_use {
            s.push_str("  ·  connected");
        } else if self.known {
            s.push_str("  ·  saved");
        } else if self.secure {
            s.push_str("  ·  password");
        }
        s
    }
}

pub(crate) fn nmcli(args: &[&str]) -> Result<String, String> {
    let out = Command::new("nmcli").args(args).output().map_err(|e| format!("nmcli: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("Error: ").to_string())
    }
}

/// Splits one line of `nmcli -t` output: fields are separated by `:`, and `:` or `\` inside
/// a field are escaped with `\`.
pub(crate) fn split_terse(line: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    fields.last_mut().unwrap().push(n);
                }
            }
            ':' => fields.push(String::new()),
            c => fields.last_mut().unwrap().push(c),
        }
    }
    fields
}

/// Whether there is a Wi-Fi device NetworkManager manages.
pub fn present() -> bool {
    nmcli(&["-t", "-f", "TYPE,STATE", "device"])
        .is_ok_and(|s| s.lines().map(split_terse).any(|f| f[0] == "wifi" && f.get(1).is_some_and(|s| s != "unmanaged")))
}

/// Whether NetworkManager has a network beyond this device (Wi-Fi, Ethernet, …). A link with
/// no other machine on it ("local only") doesn't count: no server can answer there.
pub fn online() -> bool {
    nmcli(&["-t", "-f", "STATE", "general"]).is_ok_and(|s| is_online(&s))
}

fn is_online(state: &str) -> bool {
    matches!(state.trim(), "connected" | "connected (site only)")
}

/// The network we're connected to, if any.
pub fn current() -> Option<String> {
    let s = nmcli(&["-t", "-f", "TYPE,STATE,CONNECTION", "device"]).ok()?;
    s.lines()
        .map(split_terse)
        .find(|f| f[0] == "wifi" && f.get(1).is_some_and(|s| s == "connected"))
        .map(|f| f[2].clone())
}

/// Saved Wi-Fi connections (NetworkManager names them after the network).
fn known() -> Vec<String> {
    nmcli(&["-t", "-f", "NAME,TYPE", "connection", "show"]).map(|s| parse_known(&s)).unwrap_or_default()
}

fn parse_known(s: &str) -> Vec<String> {
    s.lines()
        .map(split_terse)
        .filter(|f| f.get(1).is_some_and(|t| t == "802-11-wireless"))
        .map(|f| f[0].clone())
        .collect()
}

/// Networks in range, strongest first, each name once. Takes a few seconds: it scans.
pub fn scan() -> Result<Vec<Net>, String> {
    let s = nmcli(&["-t", "-f", "IN-USE,SSID,SIGNAL,SECURITY", "device", "wifi", "list", "--rescan", "yes"])?;
    Ok(parse_scan(&s, &known()))
}

fn parse_scan(s: &str, known: &[String]) -> Vec<Net> {
    let mut nets: Vec<Net> = vec![];
    for f in s.lines().map(split_terse) {
        let [in_use, ssid, signal, security] = &f[..] else { continue };
        if ssid.is_empty() {
            continue; // hidden network
        }
        let net = Net {
            ssid: ssid.clone(),
            signal: signal.parse().unwrap_or(0),
            secure: !security.is_empty() && security != "--",
            in_use: in_use == "*",
            known: known.contains(ssid),
        };
        match nets.iter_mut().find(|n| n.ssid == net.ssid) {
            // several access points with one name: one entry, the strongest signal
            Some(n) => {
                n.signal = n.signal.max(net.signal);
                n.in_use |= net.in_use;
            }
            None => nets.push(net),
        }
    }
    nets.sort_by(|a, b| b.in_use.cmp(&a.in_use).then(b.signal.cmp(&a.signal)));
    nets
}

/// Joins a network: a saved one with its saved password, a new one with `password` (None for
/// an open network). Waits until it's connected or has failed.
pub fn connect(net: &Net, password: Option<&str>) -> Result<(), String> {
    let r = if net.known && password.is_none() {
        nmcli(&["--wait", "30", "connection", "up", "id", &net.ssid]).map(|_| ())
    } else {
        let mut args = vec!["--wait", "30", "device", "wifi", "connect", net.ssid.as_str()];
        if let Some(p) = password {
            args.extend(["password", p]);
        }
        nmcli(&args).map(|_| ())
    };
    r.map_err(|e| explain(&e))
}

/// nmcli's messages, said plainly.
fn explain(e: &str) -> String {
    if e.contains("Secrets were required") || e.contains("802-1X supplicant") || e.contains("psk: property is invalid")
    {
        "Wrong password".into()
    } else if e.contains("Not authorized") || e.contains("Insufficient privileges") {
        "Not allowed to change the network (NetworkManager permissions)".into()
    } else if e.contains("No network with SSID") {
        "That network is out of range now".into()
    } else {
        e.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terse_fields_keep_escaped_colons() {
        assert_eq!(split_terse(r"*:Café\:5G:72:WPA2"), ["*", "Café:5G", "72", "WPA2"]);
        assert_eq!(split_terse(r" :back\\slash:5:"), [" ", r"back\slash", "5", ""]);
    }

    #[test]
    fn a_scan_lists_each_network_once_strongest_first() {
        let out = " :Neighbour:40:WPA2\n:Open Cafe:55:\n*:Home:64:WPA2\n :Home:80:WPA2\n :::WPA2\n :Old:12:--\n";
        let nets = parse_scan(out, &["Neighbour".into()]);
        let names: Vec<&str> = nets.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(names, ["Home", "Open Cafe", "Neighbour", "Old"], "connected first, hidden left out");
        assert_eq!((nets[0].signal, nets[0].in_use), (80, true), "the strongest of its access points");
        assert!(!nets[1].secure && nets[2].secure && nets[2].known && !nets[3].secure);
        assert_eq!(nets[2].label(), "Neighbour  ·  40 %  ·  saved");
        assert_eq!(nets[0].label(), "Home  ·  80 %  ·  connected");
    }

    #[test]
    fn only_wifi_connections_count_as_known() {
        let out = "Home:802-11-wireless\nWired connection 1:802-3-ethernet\nlo:loopback\nCafé\\:5G:802-11-wireless\n";
        assert_eq!(parse_known(out), ["Home", "Café:5G"]);
    }

    #[test]
    fn only_a_real_network_counts_as_online() {
        assert!(is_online("connected\n") && is_online("connected (site only)"));
        assert!(!is_online("disconnected") && !is_online("connected (local only)") && !is_online("connecting"));
    }

    #[test]
    fn errors_are_explained() {
        assert_eq!(explain("Connection activation failed: Secrets were required, but not provided."), "Wrong password");
        assert_eq!(explain("No network with SSID 'x' found."), "That network is out of range now");
    }
}
