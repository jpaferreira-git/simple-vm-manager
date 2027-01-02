//! A pool's license, looked at closely: the License dialog (a click on License in a pool's
//! Overview or Details, in Settings, or on a license problem in Activities). It shows how each
//! server's license stands, whether this computer reaches their license server, the pool's alerts
//! about it, and what that adds up to in words, with what to do. From it the servers can be asked
//! to get their license again now (as XenCenter's Assign License does), or pointed at another
//! license server.
//!
//! How XenServer 8 and 9 are licensed (their docs, and XenCenter's): each server gets its license
//! from a Citrix License Server (on Windows), which since 15 April 2026 gets its own from Citrix's
//! License Activation Service (LAS) in Citrix Cloud. A server that can't reach its license server
//! goes on a 15-day grace license; it gets a 30-day one when the license server can't get its
//! license confirmed by Citrix Cloud, or when the server can't verify the license server's
//! certificate. Either ends by itself once that's sorted. When a grace runs out the pool falls
//! back to Trial Edition for 90 days, and after that its VMs can't start. (Citrix Licensing
//! Manager's "Cannot connect to Citrix licensing endpoints" warning, after the move to LAS, is
//! about an old address that LAS doesn't use: CTX696503.)

use crate::alerts::XenMessage;
use crate::app::{dialog_button, dialog_buttons, dialog_window, field_label, text_field, Look};
use crate::icons::paint_glyph;
use crate::model::*;
use crate::theme::{Edge, Pal};
use eframe::egui::{self, pos2, vec2, Align2, CornerRadius, FontFamily, FontId, Rect, Sense, Ui};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// The ports a server reaches its license server on, and what each is for.
pub const PORTS: [(u16, &str); 3] = [(8083, "License Activation Service"), (27000, "license requests"), (7279, "license check-out")];

/// How long a port has to answer.
const KNOCK: Duration = Duration::from_secs(3);

/// How a port answered this computer.
#[derive(Clone, Debug, PartialEq)]
pub enum Reach {
    Open,
    /// The machine is there, but nothing takes that port (or a firewall turns it away).
    Refused,
    /// No answer at all (the machine is off, or a firewall drops it).
    Silent,
    /// The network has no way there ("No route to host"…).
    Failed(String),
}

/// What this computer found trying a license server.
#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    pub address: String,
    /// The addresses its name stands for, or why it couldn't be looked up.
    pub found: Result<Vec<String>, String>,
    /// Each port tried, what it's for, and how it answered (none when its name wasn't found).
    pub ports: Vec<(u16, String, Reach)>,
}

impl Probe {
    pub fn any_open(&self) -> bool {
        self.ports.iter().any(|p| p.2 == Reach::Open)
    }

    /// It can't be reached from here at all: its name isn't found, or no port answers.
    pub fn unreachable(&self) -> bool {
        self.found.is_err() || !self.any_open()
    }
}

/// The ports to try for a license server set to `port` (empty: XenServer's default): that one
/// first, then the usual ones.
pub fn ports_for(port: &str) -> Vec<(u16, String)> {
    let mut out: Vec<(u16, String)> = vec![];
    if let Ok(p) = port.trim().parse::<u16>() {
        let what = PORTS.iter().find(|x| x.0 == p).map_or("the port set on the servers", |x| x.1);
        out.push((p, what.to_string()));
    }
    for (p, what) in PORTS {
        if !out.iter().any(|x| x.0 == p) {
            out.push((p, what.to_string()));
        }
    }
    out
}

/// Tries a license server from this computer: looks its name up, then knocks on each of its ports
/// (all at once, a few seconds at most).
pub fn probe(address: &str, port: &str) -> Probe {
    let address = address.trim().to_string();
    let found: Result<Vec<SocketAddr>, String> = match (address.as_str(), 0u16).to_socket_addrs() {
        Ok(a) => {
            let mut v: Vec<SocketAddr> = a.collect();
            v.sort_by_key(|a| a.is_ipv6());
            if v.is_empty() { Err("its name stands for no address".into()) } else { Ok(v) }
        }
        Err(e) => Err(plain_io(&e.to_string())),
    };
    let ports = match &found {
        Ok(ips) => {
            let knocks: Vec<_> = ports_for(port)
                .into_iter()
                .map(|(p, what)| {
                    let ips = ips.clone();
                    (p, what, std::thread::spawn(move || knock(&ips, p)))
                })
                .collect();
            knocks.into_iter().map(|(p, what, h)| (p, what, h.join().unwrap_or(Reach::Silent))).collect()
        }
        Err(_) => vec![],
    };
    let found = found.map(|v| {
        let mut ips: Vec<String> = v.iter().map(|a| a.ip().to_string()).collect();
        ips.dedup();
        ips
    });
    Probe { address, found, ports }
}

fn knock(ips: &[SocketAddr], port: u16) -> Reach {
    let mut last = Reach::Silent;
    for ip in ips.iter().take(2) {
        let mut a = *ip;
        a.set_port(port);
        match TcpStream::connect_timeout(&a, KNOCK) {
            Ok(_) => return Reach::Open,
            Err(e) => {
                last = match e.kind() {
                    std::io::ErrorKind::ConnectionRefused => Reach::Refused,
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => Reach::Silent,
                    _ => Reach::Failed(plain_io(&e.to_string())),
                }
            }
        }
    }
    last
}

/// A system's error without its number: "No route to host".
fn plain_io(e: &str) -> String {
    let e = e.split(" (os error").next().unwrap_or(e);
    e.trim_start_matches("failed to lookup address information: ").to_string()
}

/// Whether a pool's message is about its license.
pub fn about_license(m: &XenMessage) -> bool {
    let n = m.name.to_uppercase();
    n.contains("LICEN") || n.contains("GRACE")
}

/// One thing looked at: how it stands, in a few words, and more.
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub standing: Standing,
    pub title: String,
    pub text: String,
}

/// What it all adds up to: how it stands, a headline and a line or two under it; and, for whoever
/// wants more, why (paragraphs) and what to do (steps).
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub standing: Standing,
    pub title: String,
    pub summary: String,
    pub why: String,
    pub steps: Vec<String>,
}

/// What's known of a pool's license.
pub struct Seen<'a> {
    pub hosts: &'a [HostInfo],
    /// This computer's try at the license server (None: under way, or not done yet).
    pub probe: Option<&'a Probe>,
    /// The pool's alerts about licenses, newest first.
    pub alerts: &'a [XenMessage],
    /// The servers' answers when asked here to get their license again (by name).
    pub tried: Option<&'a [(String, Result<(), String>)]>,
    pub now: i64,
}

impl Seen<'_> {
    /// Its servers that have a license to speak of (not XCP-ng's), the coordinator first.
    fn licensed(&self) -> Vec<&HostInfo> {
        let mut v: Vec<&HostInfo> = self.hosts.iter().filter(|h| !h.edition_name().is_empty()).collect();
        v.sort_by_key(|h| (!h.is_master, h.name.to_lowercase()));
        v
    }

    /// The license server the servers are pointed at (the coordinator's), as "address" or
    /// "address:port".
    fn server(&self) -> String {
        let hs = self.licensed();
        let h = hs.iter().find(|h| !h.license_server.is_empty());
        h.map(|h| if h.license_port.is_empty() { h.license_server.clone() } else { format!("{}:{}", h.license_server, h.license_port) }).unwrap_or_default()
    }

    /// When the first of its licenses runs out (one that never does says so with a date far away).
    fn expiry(&self) -> Option<i64> {
        self.licensed().iter().filter_map(|h| h.license_expiry).filter(|t| *t < self.now + 10 * 365 * 86_400).min()
    }

    /// This computer reached the license server on every port it tried.
    fn reached(&self) -> bool {
        self.probe.map_or(false, |p| p.found.is_ok() && !p.ports.is_empty() && p.ports.iter().all(|x| x.2 == Reach::Open))
    }
}

/// "the 3 servers", "both servers", "tico" or "tico and teco".
fn who(names: &[&str], all: usize) -> String {
    match names.len() {
        0 => "no server".into(),
        1 if all == 1 => "the server".into(),
        1 => names[0].to_string(),
        2 if all == 2 => "both servers".into(),
        n if n == all => format!("all {} servers", n),
        _ => {
            let (last, rest) = names.split_last().unwrap();
            format!("{} and {}", rest.join(", "), last)
        }
    }
}

/// "in 29 days", "tomorrow", "today".
fn in_days(t: i64, now: i64) -> String {
    match (t - now).max(0) / 86_400 {
        0 => "today".into(),
        1 => "tomorrow".into(),
        n => format!("in {} days", n),
    }
}

/// "28 days left", "1 day left", "ends today".
fn left(t: i64, now: i64) -> String {
    match (t - now).max(0) / 86_400 {
        0 => "ends today".into(),
        1 => "1 day left".into(),
        n => format!("{} days left", n),
    }
}

/// A probe in words: what answered, what didn't.
fn reach_text(p: &Probe) -> String {
    if let Err(e) = &p.found {
        return format!("its name, {}, can't be found ({})", p.address, e);
    }
    if p.ports.iter().all(|x| x.2 == Reach::Open) {
        let list: Vec<String> = p.ports.iter().map(|x| x.0.to_string()).collect();
        return format!("it answers on {}", join_and(&list));
    }
    // the ports that answered alike together: "8083 answers; 27000 and 7279 give no answer"
    let mut groups: Vec<(&Reach, Vec<String>)> = vec![];
    for (port, _, r) in &p.ports {
        match groups.iter_mut().find(|g| g.0 == r) {
            Some(g) => g.1.push(port.to_string()),
            None => groups.push((r, vec![port.to_string()])),
        }
    }
    let parts: Vec<String> = groups
        .iter()
        .map(|(r, ports)| {
            let one = ports.len() == 1;
            let what = match r {
                Reach::Open => (if one { "answers" } else { "answer" }).to_string(),
                Reach::Refused => (if one { "refuses the connection" } else { "refuse the connection" }).to_string(),
                Reach::Silent => (if one { "gives no answer" } else { "give no answer" }).to_string(),
                Reach::Failed(e) => format!(": {}", e.to_lowercase()),
            };
            let sep = if what.starts_with(':') { "" } else { " " };
            format!("{} {}{}{}", if one { "port" } else { "ports" }, join_and(ports), sep, what)
        })
        .collect();
    parts.join("; ")
}

fn join_and(v: &[String]) -> String {
    match v.len() {
        0 => String::new(),
        1 => v[0].clone(),
        _ => format!("{} and {}", v[..v.len() - 1].join(", "), v[v.len() - 1]),
    }
}

/// Paragraphs, the empty ones left out.
fn paras(v: &[&str]) -> String {
    v.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n")
}

/// What it all adds up to.
pub fn verdict(s: &Seen) -> Verdict {
    let out = |standing: Standing, title: String, summary: String, why: String, steps: Vec<String>| Verdict { standing, title, summary, why, steps };
    let hosts = s.licensed();
    let now = s.now;
    if hosts.is_empty() {
        return out(Standing::Good, "This pool needs no license".into(), "Its servers (XCP-ng) have no license to speak of.".into(), String::new(), vec![]);
    }
    let all = hosts.len();
    let everyone: Vec<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
    let server = s.server();
    let expiry = s.expiry();
    let date = expiry.map(fmt_date).unwrap_or_else(|| "a date not given".into());
    let trial = hosts.iter().any(|h| ["trial", "free"].iter().any(|w| h.edition.to_lowercase().contains(w)));
    let graced: Vec<&str> = hosts.iter().filter(|h| h.grace().is_some()).map(|h| h.name.as_str()).collect();
    let unset: Vec<&str> = hosts.iter().filter(|h| h.license_server.trim().is_empty()).map(|h| h.name.as_str()).collect();
    let unreachable = s.probe.map_or(false, |p| p.unreachable());
    let reach = s.probe.map(reach_text);
    let has = |n: usize| if n == 1 { "has" } else { "have" };
    let is = |n: usize| if n == 1 { "is" } else { "are" };
    // the servers' own answers, asked just now
    let failed: Vec<(&str, &str)> = s.tried.unwrap_or_default().iter().filter_map(|(n, r)| r.as_ref().err().map(|e| (n.as_str(), e.as_str()))).collect();
    let answer = match failed.first() {
        Some((_, e)) => format!("Asked just now, {} couldn't get a license: {}.", who(&failed.iter().map(|f| f.0).collect::<Vec<_>>(), all), e.trim().trim_end_matches('.')),
        None => String::new(),
    };
    let after = "When a grace runs out, the pool falls back to Trial Edition: 90 days with fewer features, and then its VMs can't start.";
    let renew = "Then click Renew Now, or wait: the servers try again by themselves every day.".to_string();
    let net_steps = |server: &str| {
        vec![
            format!("Make sure the license server ({}) is on and its Citrix Licensing service is running.", server),
            "If it moved to another address, click Change license server, below, and type the new one.".into(),
            "If a firewall stands between them, let the servers reach it on TCP 8083, 27000 and 7279.".into(),
            renew.clone(),
        ]
    };

    if let Some(t) = expiry.filter(|t| *t <= now) {
        return out(
            Standing::Bad,
            format!("The license ran out on {}", fmt_date(t)),
            format!("{} no longer {} a license.", cap(&who(&everyone, all)), has(all)),
            paras(&[&answer, after]),
            vec!["Renew the license or subscription with Citrix and put it on the license server (Citrix Licensing Manager).".into(), renew],
        );
    }
    if !unset.is_empty() && !trial {
        return out(
            Standing::Bad,
            if unset.len() == all { "No license server is set".into() } else { format!("{} has no license server set", cap(&who(&unset, all))) },
            format!("A server gets its license from a Citrix License Server; {} {} none to ask.", who(&unset, all), has(unset.len())),
            answer,
            vec!["Click Change license server, below, type its address and click Change: every server is pointed there and gets its license from it.".into()],
        );
    }
    if trial {
        return out(
            Standing::Watch,
            "This pool is on Trial Edition".into(),
            "Trial Edition lasts 90 days, with fewer features; after that its VMs can't start.".into(),
            paras(&["It has no rolling pool upgrade and takes at most 3 servers. A pool whose license grace runs out falls back to it too.", &answer]),
            vec![if server.is_empty() { "Click Change license server, below, and type your license server's address.".to_string() } else { format!("To license it, make sure the license server ({}) has licenses for it, then click Renew Now.", server) }],
        );
    }
    if !graced.is_empty() {
        let g = hosts.iter().find_map(|h| h.grace()).unwrap_or("grace");
        let regular = g.to_lowercase().contains("regular");
        let on = format!("{} {} on a {}-day grace until {}.", cap(&who(&graced, all)), is(graced.len()), if regular { 15 } else { 30 }, date);
        if unreachable {
            return out(
                Standing::Bad,
                "The license server doesn't answer".into(),
                format!("{} This computer can't reach the license server ({}) either.", on, server),
                paras(&[if regular { "XenServer gives this grace when its servers can't reach their license server." } else { "" }, &answer, after]),
                net_steps(&server),
            );
        }
        if regular {
            let here = match &reach {
                Some(r) => format!("This computer does reach it ({}): {}. So look between the servers and it.", server, r),
                None => String::new(),
            };
            return out(
                Standing::Bad,
                "The servers can't reach the license server".into(),
                format!("{} Nothing stops working meanwhile.", on),
                paras(&["XenServer gives this grace when its servers can't reach their license server.", &here, &answer, after]),
                vec![
                    format!("Check that the servers can reach {} on TCP 8083, 27000 and 7279: a firewall, a route, or their DNS if it's a name.", server),
                    "If the license server got a new certificate, assign the license again from XenCenter (Tools, License Manager) so the servers trust the new one.".into(),
                    renew,
                ],
            );
        }
        // a 30-day grace: the servers reach the license server, but it can't confirm their license
        let fine = if s.reached() { ", and the license server answers" } else { "" };
        return out(
            Standing::Watch,
            match expiry {
                Some(t) => format!("On a 30-day grace: {}", left(t, now)),
                None => "On a 30-day grace".into(),
            },
            format!("{} {} on grace until {}. Nothing stops working meanwhile{}.", cap(&who(&graced, all)), is(graced.len()), date, fine),
            paras(&[
                &format!("XenServer gives this grace (it calls it \"{}\") when it can't fully confirm the license: either the license server can't get it confirmed by Citrix Cloud, or the servers can't verify the license server's certificate. It ends by itself once the license is confirmed.", g),
                &answer,
                &format!("If it isn't by {}, the pool falls back to Trial Edition: 90 days with fewer features, and then its VMs can't start.", date),
            ]),
            vec![
                format!("In Citrix Licensing Manager on {}, check that your XenServer entitlement is listed and the License Activation Service shows as connected. Its \"Cannot connect to Citrix licensing endpoints\" warning doesn't matter: Citrix says so in its article CTX696503.", or(&server, "the license server")),
                "Click Renew Now: each server asks for its license again, and what it gets shows here.".into(),
                "Still on grace after that? Assign the license again from XenCenter (Tools, License Manager): if it can't verify the license server's certificate, it shows it and asks whether to trust it.".into(),
            ],
        );
    }
    if !failed.is_empty() {
        let mut steps = if unreachable { net_steps(&server) } else { vec![format!("Look at the license server ({}) in Citrix Licensing Manager: does it have licenses free for these servers?", server)] };
        steps.dedup();
        return out(Standing::Watch, "The servers couldn't get their license again".into(), answer, String::new(), steps);
    }
    if let Some(t) = expiry.filter(|t| t - now <= 30 * 86_400) {
        return out(
            Standing::Watch,
            format!("The license runs out {}", in_days(t, now)),
            format!("It ends on {}: what was bought runs out, the license server isn't at fault.", fmt_date(t)),
            after.into(),
            vec!["Renew it with Citrix, and put the new license on the license server (Citrix Licensing Manager).".into(), renew],
        );
    }
    let mixed = hosts.iter().any(|h| h.edition != hosts[0].edition);
    if mixed {
        return out(Standing::Watch, "Not every server has the same license".into(), "A pool works at the level of its lowest license. Give every server the same edition.".into(), String::new(), vec![]);
    }
    let name = hosts[0].edition_name().trim_start_matches("XenServer ").to_string();
    out(
        Standing::Good,
        match expiry {
            Some(t) => format!("{}, until {}", name, fmt_date(t)),
            None => name,
        },
        if server.is_empty() { "Every server has its license.".into() } else { format!("Every server has its license, from {}.", server) },
        String::new(),
        vec![],
    )
}

fn cap(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// Each thing looked at, in words. `named` gives what an alert is about, by name ("" when not
/// known).
pub fn checks(s: &Seen, named: &dyn Fn(&XenMessage) -> String) -> Vec<Check> {
    let hosts = s.licensed();
    let mut out = vec![];
    if hosts.is_empty() {
        return out;
    }
    let all = hosts.len();
    // the license server set on them, and this computer's try at it, on one line
    let mut servers: Vec<(String, Vec<&str>)> = vec![];
    for h in &hosts {
        let at = if h.license_server.trim().is_empty() { String::new() } else if h.license_port.is_empty() { h.license_server.clone() } else { format!("{}:{}", h.license_server, h.license_port) };
        match servers.iter_mut().find(|x| x.0.eq_ignore_ascii_case(&at)) {
            Some(x) => x.1.push(&h.name),
            None => servers.push((at, vec![&h.name])),
        }
    }
    let (set, mut at) = match servers.as_slice() {
        [(at, _)] if at.is_empty() => (Standing::Bad, "None is set on any server".to_string()),
        [(at, _)] => (Standing::Good, at.clone()),
        _ => (Standing::Watch, servers.iter().map(|(at, ns)| format!("{} on {}", if at.is_empty() { "none" } else { at.as_str() }, who(ns, all))).collect::<Vec<_>>().join("; ")),
    };
    let (reach, said) = match s.probe {
        _ if s.server().is_empty() => (Standing::Good, String::new()),
        None => (Standing::Unknown, "trying it from this computer…".to_string()),
        Some(p) if p.found.is_err() => (Standing::Bad, reach_text(p)),
        Some(p) => {
            let open = p.ports.iter().filter(|x| x.2 == Reach::Open).count();
            let ips = p.found.as_ref().map(|v| v.join(", ")).unwrap_or_default();
            if ips != p.address && !ips.is_empty() && servers.len() == 1 {
                at = format!("{} ({})", at, ips);
            }
            if open == p.ports.len() {
                (Standing::Good, "answers this computer".to_string())
            } else {
                (if open > 0 { Standing::Watch } else { Standing::Bad }, format!("from this computer, {}", reach_text(p)))
            }
        }
    };
    out.push(Check { standing: set.max(reach), title: "License server".into(), text: if said.is_empty() { at } else { format!("{}  ·  {}", at, said) } });
    // what the pool said: alike alerts together, newest first
    out.push(if s.alerts.is_empty() {
        Check { standing: Standing::Good, title: "Alerts".into(), text: "None about the license".into() }
    } else {
        let mut alike: Vec<Vec<&XenMessage>> = vec![];
        for m in s.alerts {
            match alike.iter_mut().find(|g| g[0].name == m.name) {
                Some(g) => g.push(m),
                None => alike.push(vec![m]),
            }
        }
        let lines: Vec<String> = alike
            .iter()
            .take(2)
            .map(|g| {
                // about one thing: its name; about several (each server, say): the pool's
                let mut about: Vec<String> = g.iter().map(|m| named(m)).collect();
                about.sort();
                about.dedup();
                let subject = if about.len() == 1 { about[0].clone() } else { "The pool".into() };
                let title = crate::alerts::describe(g[0], &subject).title;
                let last = g.iter().map(|m| m.time).max().unwrap_or_default();
                if g.len() == 1 { format!("{} ({})", title, fmt_date(last)) } else { format!("{} ({} alerts, last on {})", title, g.len(), fmt_date(last)) }
            })
            .collect();
        let more = if alike.len() > 2 { format!("; and {} more", alike.len() - 2) } else { String::new() };
        Check { standing: Standing::Watch, title: "Alerts".into(), text: format!("{}{}", lines.join("; "), more) }
    });
    // its subscription (updates and support)
    if let Some(t) = hosts.iter().filter_map(|h| h.license_css).min() {
        out.push(if t > s.now {
            Check { standing: Standing::Good, title: "Subscription".into(), text: format!("Updates and support until {}", fmt_date(t)) }
        } else {
            Check { standing: Standing::Watch, title: "Subscription".into(), text: format!("Updates and support ended on {}", fmt_date(t)) }
        });
    }
    // the servers' own answers, asked just now
    if let Some(tried) = s.tried {
        let failed: Vec<&(String, Result<(), String>)> = tried.iter().filter(|x| x.1.is_err()).collect();
        out.push(if failed.is_empty() {
            let still = hosts.iter().any(|h| h.grace().is_some());
            let text = if still { "Each server asked again; they're still on grace" } else { "Each server got its license" };
            Check { standing: if still { Standing::Watch } else { Standing::Good }, title: "Asked just now".into(), text: text.into() }
        } else {
            // (the servers that said the same, together)
            let mut said: Vec<(&str, Vec<&str>)> = vec![];
            for (n, r) in &failed {
                let e = r.as_ref().err().map(String::as_str).unwrap_or_default();
                match said.iter_mut().find(|x| x.0 == e) {
                    Some(x) => x.1.push(n),
                    None => said.push((e, vec![n])),
                }
            }
            let text = said.iter().map(|(e, ns)| format!("{}: {}", cap(&who(ns, all)), e)).collect::<Vec<_>>().join("; ");
            Check { standing: Standing::Bad, title: "Asked just now".into(), text }
        });
    }
    out
}

/// A server's license in a few words: "Premium Edition (cloud-based) · upgrade grace until 2 Jan
/// 2027", and how it stands.
pub fn host_line(h: &HostInfo, now: i64) -> (String, Standing) {
    let name = h.edition_name();
    if name.is_empty() {
        return ("No license needed".into(), Standing::Good);
    }
    let name = name.trim_start_matches("XenServer ").to_string();
    let until = h.license_expiry.filter(|t| *t < now + 10 * 365 * 86_400);
    match (h.grace(), until) {
        (_, Some(t)) if t <= now => (format!("{}  ·  ran out on {}", name, fmt_date(t)), Standing::Bad),
        (Some(g), Some(t)) => (format!("{}  ·  {} until {}", name, g, fmt_date(t)), Standing::Watch),
        (Some(g), None) => (format!("{}  ·  {}", name, g), Standing::Watch),
        (None, Some(t)) if t - now <= 30 * 86_400 => (format!("{}  ·  until {}", name, fmt_date(t)), Standing::Watch),
        (None, Some(t)) => (format!("{}  ·  until {}", name, fmt_date(t)), Standing::Good),
        (None, None) => (name, Standing::Good),
    }
}

/// What the dialog shows of its pool.
pub struct LicenseView {
    /// Every connected pool (to switch), by id and name.
    pub pools: Vec<(u32, String)>,
    pub name: String,
    pub hosts: Vec<HostInfo>,
    /// Its alerts about licenses, newest first.
    pub alerts: Vec<XenMessage>,
    /// Its servers' names by uuid (for its alerts).
    pub names: Vec<(String, String)>,
    pub now: i64,
}

pub enum LicenseAction {
    None,
    Close,
    /// Look at another pool's.
    Pick(u32),
    /// Try the license server from this computer again (and read the pool again).
    Test,
    /// Have every server get its license again, now.
    Renew,
    /// Point every server at this license server (address, port: empty for the default), then
    /// have them get their license from it.
    Change(String, String),
}

pub struct LicenseDialog {
    pub sid: u32,
    /// This computer's try at the license server, when done; under way meanwhile.
    pub probe: Option<Probe>,
    pub probing: bool,
    /// The servers' answers when last asked here to get their license (by name).
    pub tried: Option<Vec<(String, Result<(), String>)>>,
    /// Renew Now or Change, while under way.
    pub working: Option<&'static str>,
    /// Why, and what to do, shown (under the verdict).
    pub open: bool,
    /// The license server's address and port shown to change (they start hidden).
    pub editing: bool,
    /// The license server's address and port, as typed; and as set on the servers.
    address: String,
    port: String,
    was: (String, String),
}

impl LicenseDialog {
    pub fn new(sid: u32, hosts: &[HostInfo]) -> LicenseDialog {
        let h = hosts.iter().filter(|h| !h.license_server.is_empty()).min_by_key(|h| !h.is_master);
        let (address, port) = h.map(|h| (h.license_server.clone(), h.license_port.clone())).unwrap_or_default();
        // (with none set, there's nothing else to do: the fields show from the start)
        let editing = address.is_empty() && hosts.iter().any(|h| !h.edition_name().is_empty());
        LicenseDialog { sid, probe: None, probing: false, tried: None, working: None, open: false, editing, was: (address.clone(), port.clone()), address, port }
    }

    /// The license server's address and port as set on the servers (to try).
    pub fn target(&self) -> (String, String) {
        self.was.clone()
    }

    /// The servers were pointed elsewhere: that's what's set now.
    pub fn changed_to(&mut self, address: &str, port: &str) {
        self.was = (address.to_string(), port.to_string());
        (self.address, self.port) = self.was.clone();
        self.editing = false;
    }

    /// What stops Change, if anything.
    fn change_problem(&self) -> Option<&'static str> {
        let (a, p) = (self.address.trim(), self.port.trim());
        if a.is_empty() {
            return Some("Type the license server's name or IP address.");
        }
        if a.contains(char::is_whitespace) || a.contains('/') {
            return Some("A name or an IP address, like 192.168.1.10, without spaces.");
        }
        if !p.is_empty() && p.parse::<u16>().map_or(true, |n| n == 0) {
            return Some("The port is a number, like 27000 (or empty for the default).");
        }
        if a.eq_ignore_ascii_case(&self.was.0) && p == self.was.1 {
            return Some("That's the license server they have.");
        }
        None
    }

    pub fn ui(&mut self, ctx: &egui::Context, pal: &Pal, v: &LicenseView) -> LicenseAction {
        let mut action = LicenseAction::None;
        let busy = self.working.is_some();
        if self.probing || busy {
            crate::shown::repaint_after(ctx, Duration::from_millis(250));
        }
        // what an alert is about: one of its servers, or else the pool
        let named = |m: &XenMessage| v.names.iter().find(|(u, _)| *u == m.obj_uuid).map(|(_, n)| n.clone()).unwrap_or_else(|| v.name.clone());
        let tried = self.tried.as_deref();
        let seen = Seen { hosts: &v.hosts, probe: if self.probing { None } else { self.probe.as_ref() }, alerts: &v.alerts, tried, now: v.now };
        let verdict = verdict(&seen);
        let checks = checks(&seen, &named);
        let max_h = (ctx.content_rect().height() - 220.0).max(260.0);
        dialog_window(ctx, &format!("License of {}", v.name)).id(egui::Id::new("license-dialog")).show(ctx, |ui| {
            ui.set_width(620.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            if v.pools.len() > 1 {
                ui.horizontal_wrapped(|ui| {
                    for (sid, name) in &v.pools {
                        if ui.selectable_label(*sid == self.sid, name).clicked() && *sid != self.sid {
                            action = LicenseAction::Pick(*sid);
                        }
                    }
                });
                ui.separator();
            }
            egui::ScrollArea::vertical().id_salt("license-scroll").max_height(max_h).auto_shrink([false, true]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 10.0;
                let more = !verdict.why.is_empty() || !verdict.steps.is_empty();
                if verdict_card(ui, pal, &verdict, more.then_some(self.open)) {
                    self.open = !self.open;
                }
                if self.open && more {
                    self.details(ui, pal, &verdict, v);
                }
                let tw = titles_w(ui, &checks.iter().map(|c| c.title.as_str()).collect::<Vec<_>>());
                list_frame(ui, pal, |ui| {
                    for (i, c) in checks.iter().enumerate() {
                        check_row(ui, pal, c, tw, self.probing && c.title == "License server", i + 1 == checks.len());
                    }
                });
                self.change(ui, pal, v, busy, &mut action);
            });
            ui.add_space(2.0);
            dialog_buttons(ui, |ui| {
                if dialog_button(ui, pal, "close", "Close", Look::Plain, true) || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    action = LicenseAction::Close;
                }
                let label = if self.working == Some("renew") { "Renewing…" } else { "Renew Now" };
                let can = !busy && !v.hosts.is_empty();
                let resp = ui.add_enabled_ui(can, |ui| dialog_button(ui, pal, "retry", label, Look::Primary, can));
                if resp.inner {
                    action = LicenseAction::Renew;
                }
                resp.response.on_hover_text("Each server asks the license server for its license again, now, as XenCenter's Assign License does. If it can't get one, nothing changes, and its answer shows here.");
                if dialog_button(ui, pal, "rescan", if self.probing { "Testing…" } else { "Test Again" }, Look::Plain, !self.probing && !busy) {
                    action = LicenseAction::Test;
                }
            });
        });
        action
    }

    /// Why, what to do, and each server's license, on a plain card under the verdict.
    fn details(&self, ui: &mut Ui, pal: &Pal, verdict: &Verdict, v: &LicenseView) {
        let text = |ui: &mut Ui, t: &str| {
            ui.add(egui::Label::new(egui::RichText::new(t).size(13.0).color(pal.ink_soft)).wrap());
        };
        egui::Frame::NONE.fill(pal.surface).corner_radius(CornerRadius::same(8)).inner_margin(egui::Margin::symmetric(14, 12)).edge(egui::Stroke::new(1.0_f32, pal.border)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            if !verdict.why.is_empty() {
                sub(ui, pal, "Why");
                for p in verdict.why.split("\n\n") {
                    text(ui, p);
                }
            }
            if !verdict.steps.is_empty() {
                ui.add_space(4.0);
                sub(ui, pal, "What to do");
                for (i, s) in verdict.steps.iter().enumerate() {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(egui::RichText::new(format!("{}.", i + 1)).size(13.0).color(pal.ink_soft));
                        text(ui, s);
                    });
                }
            }
            // the license server's own console, when it answers on its port
            let lm = self.probe.as_ref().filter(|p| !self.probing && p.ports.iter().any(|x| x.0 == 8083 && x.2 == Reach::Open)).map(|p| p.address.clone());
            if let Some(at) = lm.filter(|_| verdict.standing != Standing::Good) {
                let url = format!("https://{}:8083", at);
                let link = ui.link(egui::RichText::new(format!("Open Citrix Licensing Manager  ({})", url)).size(12.5).color(pal.link));
                if link.on_hover_text("In your browser: its address and port 8083. It signs in with an account that can manage the license server (on that machine, it may only open there).").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                }
            }
            ui.add_space(4.0);
            sub(ui, pal, &format!("Servers ({})", v.hosts.len()));
            let mut hs: Vec<&HostInfo> = v.hosts.iter().collect();
            hs.sort_by_key(|h| (!h.is_master, h.name.to_lowercase()));
            ui.spacing_mut().item_spacing.y = 0.0;
            let tw = titles_w(ui, &hs.iter().map(|h| h.name.as_str()).collect::<Vec<_>>());
            for (i, h) in hs.iter().enumerate() {
                let (text, st) = host_line(h, v.now);
                check_row(ui, pal, &Check { standing: st, title: h.name.clone(), text }, tw, false, i + 1 == hs.len());
            }
        });
    }

    /// "Change license server ›"; once clicked, its address and port, and Change.
    fn change(&mut self, ui: &mut Ui, pal: &Pal, v: &LicenseView, busy: bool, action: &mut LicenseAction) {
        if v.hosts.iter().all(|h| h.edition_name().is_empty()) {
            return;
        }
        if !self.editing {
            if ui.link(egui::RichText::new("Change license server  ›").size(12.5).color(pal.link)).clicked() {
                self.editing = true;
            }
            return;
        }
        head(ui, pal, "Change license server");
        let problem = self.change_problem();
        let can = problem.is_none() && !busy;
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!busy, |ui| {
                field_label(ui, "Address:", 60.0);
                text_field(ui, pal, &mut self.address, 230.0, false);
                ui.add_space(6.0);
                field_label(ui, "Port:", 34.0);
                let r = text_field(ui, pal, &mut self.port, 64.0, false);
                if self.port.is_empty() && !r.has_focus() {
                    ui.painter().text(r.rect.left_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, "default", FontId::proportional(13.0), pal.ink_faint);
                }
            });
            ui.add_space(6.0);
            let label = if self.working == Some("change") { "Changing…" } else { "Change" };
            let resp = ui.add_enabled_ui(can, |ui| dialog_button(ui, pal, "edit", label, Look::Plain, can));
            if resp.inner {
                *action = LicenseAction::Change(self.address.trim().to_string(), self.port.trim().to_string());
            }
            if !busy && !self.was.0.is_empty() && ui.link(egui::RichText::new("Cancel").size(12.5).color(pal.link)).clicked() {
                self.editing = false;
                (self.address, self.port) = self.was.clone();
            }
        });
        ui.horizontal(|ui| {
            ui.add_space(60.0 + ui.spacing().item_spacing.x);
            let note = match problem {
                Some(p) if !(p.starts_with("That's") && self.address == self.was.0) => p.to_string(),
                _ => format!("Points all {} servers there and has each get its license from it.", v.hosts.len()),
            };
            ui.add(egui::Label::new(egui::RichText::new(note).size(12.0).color(pal.ink_faint)).wrap());
        });
    }
}

/// How wide a list's titles are: as its widest, give or take.
pub(crate) fn titles_w(ui: &Ui, titles: &[&str]) -> f32 {
    let font = FontId::new(13.0, FontFamily::Name("bold".into()));
    let widest = titles.iter().map(|t| ui.painter().layout_no_wrap(t.to_string(), font.clone(), egui::Color32::WHITE).size().x).fold(0.0, f32::max);
    (widest + 18.0).clamp(96.0, 200.0)
}

/// A list's title: small, soft, in capitals.
fn head(ui: &mut Ui, pal: &Pal, text: &str) {
    ui.add_space(2.0);
    ui.label(egui::RichText::new(text.to_uppercase()).size(11.0).color(pal.ink_faint));
}

/// A part's title on a card: small and bold.
fn sub(ui: &mut Ui, pal: &Pal, text: &str) {
    ui.label(egui::RichText::new(text).font(FontId::new(12.5, FontFamily::Name("bold".into()))).color(pal.ink));
}

pub(crate) fn list_frame(ui: &mut Ui, pal: &Pal, add: impl FnOnce(&mut Ui)) {
    egui::Frame::NONE.fill(pal.surface).corner_radius(CornerRadius::same(8)).inner_margin(egui::Margin::symmetric(10, 4)).edge(egui::Stroke::new(1.0_f32, pal.border)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        add(ui);
    });
}

/// The verdict, on a card in its colour: its headline and a line or two under it; and, when
/// there's more to it, a link to show (or hide) why and what to do. True when that's clicked.
fn verdict_card(ui: &mut Ui, pal: &Pal, v: &Verdict, open: Option<bool>) -> bool {
    let (bg, ink, glyph) = match v.standing {
        Standing::Bad => (pal.danger, pal.danger_ink, "error"),
        Standing::Watch | Standing::Pending => (pal.caution, pal.caution_ink, "warning"),
        _ => (pal.green.gamma_multiply(if pal.dark { 0.16 } else { 0.10 }), pal.ink, "check"),
    };
    let mut clicked = false;
    egui::Frame::NONE.fill(bg).corner_radius(CornerRadius::same(8)).inner_margin(egui::Margin { left: 40, right: 14, top: 11, bottom: 12 }).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 5.0;
        let top = ui.cursor().min;
        let mark = if glyph == "check" { pal.green } else { ink };
        paint_glyph(ui.painter(), Rect::from_center_size(pos2(top.x - 20.0, top.y + 10.0), vec2(16.0, 16.0)), glyph, mark);
        ui.label(egui::RichText::new(&v.title).font(FontId::new(15.0, FontFamily::Name("bold".into()))).color(ink));
        ui.add(egui::Label::new(egui::RichText::new(&v.summary).size(13.0).color(ink)).wrap());
        if let Some(open) = open {
            let text = if open { "Hide why and what to do" } else { "Why, and what to do  ›" };
            let r = ui.add(egui::Label::new(egui::RichText::new(text).size(12.5).color(ink).underline()).sense(Sense::click()));
            if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                clicked = true;
            }
        }
    });
    clicked
}

/// A row: its mark (green tick, orange or red sign, grey dot; a ring while under way), its title,
/// then its text (wrapped), and a hairline under it unless it's the last.
pub(crate) fn check_row(ui: &mut Ui, pal: &Pal, c: &Check, title_w: f32, spinning: bool, last: bool) {
    let w = ui.available_width();
    let font = FontId::proportional(13.0);
    let text_w = w - 26.0 - title_w;
    let galley = ui.painter().layout(c.text.clone(), font.clone(), pal.ink_soft, text_w);
    let tg = ui.painter().layout(c.title.clone(), FontId::new(13.0, FontFamily::Name("bold".into())), pal.ink, title_w - 10.0);
    let h = (galley.size().y.max(tg.size().y) + 12.0).max(30.0);
    let (r, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();
    let mark = Rect::from_center_size(pos2(r.min.x + 9.0, r.min.y + 15.0), vec2(15.0, 15.0));
    if spinning {
        let ui2 = &mut ui.new_child(egui::UiBuilder::new().max_rect(mark));
        ui2.add(crate::shown::Spinner::new().size(13.0));
    } else {
        match c.standing {
            Standing::Good => paint_glyph(p, mark, "check", pal.green),
            Standing::Watch | Standing::Pending => paint_glyph(p, mark, "warning", pal.orange),
            Standing::Bad => paint_glyph(p, mark, "error", pal.red),
            Standing::Unknown => {
                p.circle_filled(mark.center(), 3.5, pal.grey);
            }
        }
    }
    let p = ui.painter();
    p.galley(pos2(r.min.x + 24.0, r.min.y + 15.0 - tg.rows.first().map_or(8.0, |row| row.height() / 2.0)), tg, pal.ink);
    p.galley(pos2(r.min.x + 24.0 + title_w, r.min.y + 15.0 - galley.rows.first().map_or(8.0, |row| row.height() / 2.0)), galley, pal.ink_soft);
    if !last {
        p.line_segment([pos2(r.min.x, r.max.y), pos2(r.max.x, r.max.y)], egui::Stroke::new(1.0_f32, pal.border));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_796_342_400; // 2026-12-04

    fn host(name: &str, master: bool, grace: &str, expiry: i64) -> HostInfo {
        HostInfo {
            rref: name.into(),
            name: name.into(),
            is_master: master,
            brand: "XenServer".into(),
            version: "9.0.0".into(),
            edition: "cloud".into(),
            license_name: "XenServer Premium Edition (cloud-based)".into(),
            license_expiry: Some(expiry),
            license_server: "192.168.60.214".into(),
            license_grace: grace.into(),
            ..Default::default()
        }
    }

    fn open_probe() -> Probe {
        Probe { address: "192.168.60.214".into(), found: Ok(vec!["192.168.60.214".into()]), ports: ports_for("").into_iter().map(|(p, w)| (p, w, Reach::Open)).collect() }
    }

    #[test]
    fn ports_tried() {
        assert_eq!(ports_for("").iter().map(|p| p.0).collect::<Vec<_>>(), vec![8083, 27000, 7279]);
        assert_eq!(ports_for("27000").iter().map(|p| p.0).collect::<Vec<_>>(), vec![27000, 8083, 7279]);
        assert_eq!(ports_for("5000").iter().map(|p| p.0).collect::<Vec<_>>(), vec![5000, 8083, 27000, 7279]);
        assert_eq!(plain_io("No route to host (os error 113)"), "No route to host");
        assert_eq!(plain_io("failed to lookup address information: Name or service not known"), "Name or service not known");
    }

    #[test]
    fn upgrade_grace_with_the_server_in_reach() {
        // as João's pool: three servers on XenServer 9, on a 30-day grace, the license server answering
        let hosts = vec![host("xenserver-tico", true, "upgrade grace", NOW + 29 * 86_400 + 3600), host("xenserver-teco", false, "upgrade grace", NOW + 29 * 86_400 + 3600), host("godofredo", false, "upgrade grace", NOW + 29 * 86_400 + 3600)];
        let p = open_probe();
        let s = Seen { hosts: &hosts, probe: Some(&p), alerts: &[], tried: None, now: NOW };
        let v = verdict(&s);
        assert_eq!(v.standing, Standing::Watch);
        assert_eq!(v.title, "On a 30-day grace: 29 days left");
        assert_eq!(v.summary, "All 3 servers are on grace until 2 Jan 2027. Nothing stops working meanwhile, and the license server answers.");
        assert!(v.why.contains("(it calls it \"upgrade grace\")") && v.why.contains("Citrix Cloud") && v.why.contains("certificate"), "{}", v.why);
        assert!(v.steps[0].contains("192.168.60.214") && v.steps[0].contains("CTX696503"), "{}", v.steps[0]);
        let c = checks(&s, &|_| String::new());
        assert_eq!(c[0], Check { standing: Standing::Good, title: "License server".into(), text: "192.168.60.214  ·  answers this computer".into() });
        assert_eq!(c[1].text, "None about the license");
        // the same alert from each server, together; said of the pool, or of the one it's about
        let alert = |i: i64, obj: &str| XenMessage { name: "LICENSE_EXPIRES_SOON".into(), cls: "Pool".into(), obj_uuid: obj.into(), time: NOW + 3600 - i * 60, ..Default::default() };
        let alerts = vec![alert(1, "p"), alert(2, "p"), alert(3, "p")];
        let s2 = Seen { alerts: &alerts, ..s };
        assert_eq!(checks(&s2, &|_| "home".to_string())[1].text, "home's license runs out soon (3 alerts, last on 4 Dec 2026)");
        let apart = vec![alert(1, "a"), alert(2, "b")];
        let s2 = Seen { alerts: &apart, ..s };
        assert_eq!(checks(&s2, &|m| m.obj_uuid.clone())[1].text, "The pool's license runs out soon (2 alerts, last on 4 Dec 2026)");
        // the servers asked again: the license server answers, but they stay on grace
        let tried = vec![("xenserver-tico".to_string(), Ok(())), ("godofredo".to_string(), Ok(()))];
        let s = Seen { tried: Some(&tried), ..s };
        assert_eq!(checks(&s, &|_| String::new()).last().unwrap().standing, Standing::Watch);
    }

    #[test]
    fn regular_grace_and_a_server_out_of_reach() {
        let hosts = vec![host("a", true, "regular grace", NOW + 11 * 86_400), host("b", false, "regular grace", NOW + 11 * 86_400)];
        let silent = Probe { ports: ports_for("").into_iter().map(|(p, w)| (p, w, Reach::Silent)).collect(), ..open_probe() };
        let s = Seen { hosts: &hosts, probe: Some(&silent), alerts: &[], tried: None, now: NOW };
        let v = verdict(&s);
        assert_eq!((v.standing, v.title.as_str()), (Standing::Bad, "The license server doesn't answer"));
        assert!(v.summary.starts_with("Both servers are on a 15-day grace until 15 Dec 2026."), "{}", v.summary);
        assert!(v.why.starts_with("XenServer gives this grace when its servers can't reach their license server.\n\n"), "{}", v.why);
        assert_eq!(checks(&s, &|_| String::new())[0], Check { standing: Standing::Bad, title: "License server".into(), text: "192.168.60.214  ·  from this computer, ports 8083, 27000 and 7279 give no answer".into() });
        let mixed = Probe { ports: vec![(8083, String::new(), Reach::Open), (27000, String::new(), Reach::Refused), (7279, String::new(), Reach::Failed("No route to host".into()))], ..open_probe() };
        assert_eq!(reach_text(&mixed), "port 8083 answers; port 27000 refuses the connection; port 7279: no route to host");
        // reachable from here: look between the servers and it
        let p = open_probe();
        let v = verdict(&Seen { hosts: &hosts, probe: Some(&p), alerts: &[], tried: None, now: NOW });
        assert_eq!(v.title, "The servers can't reach the license server");
        // a name that isn't found
        let lost = Probe { address: "lic.example".into(), found: Err("Name or service not known".into()), ports: vec![] };
        let s = Seen { hosts: &hosts, probe: Some(&lost), alerts: &[], tried: None, now: NOW };
        assert_eq!(verdict(&s).title, "The license server doesn't answer");
        assert_eq!(checks(&s, &|_| String::new())[0].text, "192.168.60.214  ·  its name, lic.example, can't be found (Name or service not known)");
        // the servers' own answer, asked just now
        let tried = vec![("a".to_string(), Err("Cannot connect to license server".to_string())), ("b".to_string(), Err("Cannot connect to license server".to_string()))];
        let v = verdict(&Seen { hosts: &hosts, probe: Some(&silent), alerts: &[], tried: Some(&tried), now: NOW });
        assert!(v.why.contains("\n\nAsked just now, both servers couldn't get a license: Cannot connect to license server."), "{}", v.why);
    }

    #[test]
    fn other_states() {
        let fine = |exp: i64| HostInfo { license_grace: "no".into(), ..host("a", true, "", exp) };
        let p = open_probe();
        let v = verdict(&Seen { hosts: &[fine(NOW + 400 * 86_400)], probe: Some(&p), alerts: &[], tried: None, now: NOW });
        assert_eq!(v.standing, Standing::Good);
        assert_eq!((v.summary.as_str(), v.why.as_str(), v.steps.len()), ("Every server has its license, from 192.168.60.214.", "", 0));
        let v = verdict(&Seen { hosts: &[fine(NOW + 12 * 86_400)], probe: Some(&p), alerts: &[], tried: None, now: NOW });
        assert_eq!(v.title, "The license runs out in 12 days");
        let v = verdict(&Seen { hosts: &[fine(NOW - 86_400)], probe: Some(&p), alerts: &[], tried: None, now: NOW });
        assert_eq!(v.standing, Standing::Bad);
        let unset = HostInfo { license_server: String::new(), ..fine(NOW + 400 * 86_400) };
        let v = verdict(&Seen { hosts: &[unset.clone()], probe: None, alerts: &[], tried: None, now: NOW });
        assert_eq!(v.title, "No license server is set");
        assert!(LicenseDialog::new(1, &[unset.clone()]).editing);
        let trial = HostInfo { edition: "trial".into(), license_name: String::new(), ..unset };
        assert_eq!(verdict(&Seen { hosts: &[trial], probe: None, alerts: &[], tried: None, now: NOW }).title, "This pool is on Trial Edition");
        let xcp = HostInfo { edition: "xcp-ng".into(), license_name: String::new(), ..Default::default() };
        assert_eq!(verdict(&Seen { hosts: &[xcp], probe: None, alerts: &[], tried: None, now: NOW }).title, "This pool needs no license");
        // a server's line
        assert_eq!(host_line(&host("a", true, "upgrade grace", NOW + 29 * 86_400 + 3600), NOW), ("Premium Edition (cloud-based)  ·  upgrade grace until 2 Jan 2027".to_string(), Standing::Watch));
    }

    #[test]
    fn what_stops_change() {
        let hosts = vec![host("a", true, "", NOW)];
        let mut d = LicenseDialog::new(1, &hosts);
        assert!(!d.editing);
        assert_eq!(d.change_problem(), Some("That's the license server they have."));
        d.port = "27000".into();
        assert_eq!(d.change_problem(), None);
        d.port = "x".into();
        assert!(d.change_problem().unwrap().starts_with("The port"));
        d.port.clear();
        d.address = "lic server".into();
        assert!(d.change_problem().unwrap().starts_with("A name"));
        d.address = "10.0.0.5".into();
        assert_eq!(d.change_problem(), None);
        d.changed_to("10.0.0.5", "");
        assert_eq!(d.target(), ("10.0.0.5".to_string(), String::new()));
    }
}
