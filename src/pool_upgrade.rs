//! Rolling Pool Upgrade: a pool's servers moved to a new major version (XenServer 8.4 to 9, and
//! so on), one at a time, the coordinator first, as XenCenter's Rolling Pool Upgrade does. Each
//! is emptied (its VMs moved live to the others; one that can't move stops it, unless chosen to
//! be shut down), restarted into the new version's installer, which upgrades it, waited for, made
//! to take VMs again, and its VMs brought back.
//!
//! By itself: the server's own upgrade plugin (prepare_host_upgrade.py) checks the new version's
//! installation files (the ISO's contents on a web, FTP or NFS server), and has the server start
//! the installer from them, with no one at it. By hand: the user starts each server from the
//! installer (USB stick, DVD, virtual media) when asked. A server already on the new version is
//! skipped, so an upgrade that stopped goes on from there when run again. (Updates within a
//! version are pool_update.rs's.)

use crate::app::{dialog_button, dialog_buttons, dialog_window, field_label, text_field, tick, Look};
use crate::conn::{ApiError, Connection, UPGRADE_FILES};
use crate::license::{check_row, list_frame, titles_w, Check};
use crate::model::*;
use crate::newvm::alert;
use crate::pool_update::{head, steps, why_stuck, StepState, Stuck, UpdateRun};
use crate::theme::{Edge, Pal};
use eframe::egui::{self, pos2, vec2, Align2, FontId, Sense, Ui};
use std::cmp::Ordering;
use std::sync::atomic::{AtomicBool, Ordering as Atomic};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a server may take to come back from its reinstall: by itself, and when someone
/// starts it from the installer (and answers its questions).
const BY_ITSELF_WITHIN: Duration = Duration::from_secs(90 * 60);
const BY_HAND_WITHIN: Duration = Duration::from_secs(3 * 60 * 60);

/// How the servers get to the installer: by themselves, from the installation files at an
/// address; or started from it by hand.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum How {
    ByItself,
    ByHand,
}

/// A server of the pool: its reference, name and version now, whether it's the coordinator, and
/// whether it's on and answering.
#[derive(Clone, Debug, PartialEq)]
pub struct UpHost {
    pub rref: String,
    pub name: String,
    pub version: String,
    pub coordinator: bool,
    pub up: bool,
}

/// Two versions ("8.4.0", "9.0.0") compared number by number, a missing one counting as 0.
pub fn cmp_version(a: &str, b: &str) -> Ordering {
    let nums = |v: &str| v.split(|c: char| !c.is_ascii_digit()).filter(|x| !x.is_empty()).map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (a, b) = (nums(a), nums(b));
    (0..a.len().max(b.len())).map(|i| a.get(i).copied().unwrap_or(0).cmp(&b.get(i).copied().unwrap_or(0))).find(|o| *o != Ordering::Equal).unwrap_or(Ordering::Equal)
}

/// The servers to upgrade, the coordinator first, then by name: to `target`, those older; by hand
/// (no target known), every one, unless the coordinator's newer than another already (an upgrade
/// that stopped, run again): then those older than it.
pub fn to_upgrade(hosts: &[UpHost], target: Option<&str>) -> Vec<UpHost> {
    let coordinator = hosts.iter().find(|h| h.coordinator).map(|c| c.version.as_str());
    let done = coordinator.filter(|c| hosts.iter().any(|h| cmp_version(c, &h.version) == Ordering::Greater));
    let mut out: Vec<UpHost> = hosts
        .iter()
        .filter(|h| match (target, done) {
            (Some(t), _) => cmp_version(&h.version, t) == Ordering::Less,
            (None, Some(c)) => cmp_version(&h.version, c) == Ordering::Less,
            (None, None) => true,
        })
        .cloned()
        .collect();
    out.sort_by_key(|h| (!h.coordinator, h.name.to_lowercase()));
    out
}

/// The installation files' address as typed made whole, as XenCenter makes it: its kind (http
/// when none is said; http, https, ftp or nfs), no spaces, a "/" at the end, and the user and
/// password in it (not for NFS). Or what's wrong with it.
pub fn full_url(typed: &str, user: &str, password: &str) -> Result<String, &'static str> {
    let typed: String = typed.chars().filter(|c| !c.is_whitespace()).collect();
    if typed.is_empty() {
        return Err("Type the address of the installation files.");
    }
    let (kind, rest) = match typed.split_once("://") {
        Some((k, r)) => (k.to_lowercase(), r.to_string()),
        None => ("http".to_string(), typed),
    };
    if !matches!(kind.as_str(), "http" | "https" | "ftp" | "nfs") {
        return Err("The address starts with http://, ftp:// or nfs://.");
    }
    if rest.trim_matches('/').is_empty() {
        return Err("Type the server and folder after http://, ftp:// or nfs://.");
    }
    let rest = if rest.ends_with('/') { rest } else { format!("{}/", rest) };
    let user = user.trim();
    // (one typed into the address already is kept as it is)
    if kind == "nfs" || user.is_empty() || rest.split('/').next().map_or(false, |at| at.contains('@')) {
        return Ok(format!("{}://{}", kind, rest));
    }
    let who = if password.is_empty() { enc(user) } else { format!("{}:{}", enc(user), enc(password)) };
    Ok(format!("{}://{}@{}", kind, who, rest))
}

/// Text made safe for a URL's user or password (each byte that isn't a letter, a digit or one of
/// -._~ written %XX).
fn enc(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) }).collect()
}

/// An address as shown and noted: its password, if it has one, hidden ("http://joao:…@nas/xs9/").
pub fn shown_url(url: &str) -> String {
    let Some((kind, rest)) = url.split_once("://") else { return url.to_string() };
    let host_end = rest.find('/').unwrap_or(rest.len());
    let Some(at) = rest[..host_end].rfind('@') else { return url.to_string() };
    let who = &rest[..at];
    let user = who.split(':').next().unwrap_or_default();
    let hidden = if who.contains(':') { format!("{}:…", user) } else { user.to_string() };
    format!("{}://{}{}", kind, hidden, &rest[at..])
}

/// Why the installation files didn't do, in words: the upgrade plugin's own message where it
/// gives one.
pub fn files_problem(e: &ApiError) -> String {
    let said = |d: &[String]| d.iter().map(|x| x.trim()).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
    match e.code.as_str() {
        UPGRADE_FILES => match said(&e.details) {
            s if s.is_empty() || s.eq_ignore_ascii_case("false") => "the server says they won't do (are they a XenServer installer's, as on its ISO?)".into(),
            s => s,
        },
        "XENAPI_MISSING_PLUGIN" | "UNKNOWN_XENAPI_PLUGIN_FUNCTION" => "this server hasn't XenServer's upgrade plugin: choose to start each server from the installer by hand".into(),
        // [function, its exception's kind, its message, …]
        "XENAPI_PLUGIN_FAILURE" => match e.details.get(2).map(|m| m.trim()).filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => e.message(),
        },
        _ => e.message(),
    }
}

/// Names joined for a sentence: "a", "a and b", "a, b and c".
fn and_list(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {}", rest.join(", "), last),
    }
}

/// What's checked before an upgrade: how, the files' address (whole), the pool's servers (the
/// coordinator first), what becomes of the VMs that can't move, and the VMs' names.
#[derive(Clone, Debug)]
pub struct Ask {
    pub how: How,
    pub url: String,
    pub hosts: Vec<UpHost>,
    pub stuck: Stuck,
    pub vm_names: Vec<(String, String)>,
}

impl Ask {
    /// Asks the same of the pool (whatever its servers' state).
    fn same(&self, other: &Ask) -> bool {
        self.how == other.how && self.stuck == other.stuck && (self.how == How::ByHand || self.url == other.url)
    }
}

/// What the checks found: a row for each; the version the files install (by itself: its product
/// and platform version), their license agreement, and the servers to upgrade, in order.
pub struct Checked {
    pub ask: Ask,
    pub rows: Vec<Check>,
    pub target: Option<(String, String)>,
    pub eua: Option<String>,
    pub hosts: Vec<UpHost>,
}

impl Checked {
    /// It can start: no row is red, and there's a server to upgrade.
    pub fn ok(&self) -> bool {
        !self.hosts.is_empty() && !self.rows.iter().any(|r| r.standing == Standing::Bad)
    }
}

/// The checks XenCenter runs before a rolling upgrade, those that matter here: every server on,
/// high availability off; by itself, the installation files' version (newer than the servers'),
/// each server to upgrade reaching them, their license agreement; and the VMs able to move off
/// each server in turn.
pub fn check(conn: &dyn Connection, ask: &Ask, brand: &str) -> Checked {
    let mut rows: Vec<Check> = vec![];
    let row = |standing: Standing, title: &str, text: String| Check { standing, title: title.to_string(), text };
    let vm_name = |r: &str| ask.vm_names.iter().find(|v| v.0 == r).map_or(r.to_string(), |v| v.1.clone());
    // every server on
    let off: Vec<&str> = ask.hosts.iter().filter(|h| !h.up).map(|h| h.name.as_str()).collect();
    let mut versions: Vec<&str> = ask.hosts.iter().map(|h| h.version.as_str()).collect();
    versions.sort_by(|a, b| cmp_version(a, b));
    versions.dedup();
    if off.is_empty() {
        let n = ask.hosts.len();
        rows.push(row(Standing::Good, "Servers", format!("{} on, {} {}", if n == 1 { "1 server".to_string() } else { format!("All {}", n) }, brand, and_list(&versions))));
    } else {
        rows.push(row(Standing::Bad, "Servers", format!("{} {} off: every server must be on", and_list(&off), if off.len() == 1 { "is" } else { "are" })));
    }
    // high availability off
    rows.push(match conn.ha_enabled() {
        Ok(false) => row(Standing::Good, "High availability", "Off".into()),
        Ok(true) => row(Standing::Bad, "High availability", "On: turn it off while the pool upgrades (in XenCenter, or xe pool-ha-disable), and on again after".into()),
        Err(e) => row(Standing::Watch, "High availability", format!("Couldn't say: {}", e.message())),
    });
    let (mut target, mut eua) = (None, None);
    let coordinator = ask.hosts.iter().find(|h| h.coordinator).or(ask.hosts.first());
    let hosts = match (ask.how, coordinator) {
        (How::ByHand, _) => {
            rows.push(row(Standing::Good, "Installer", "You start each server from it when asked: a USB stick, DVD or virtual media with the new version's ISO".into()));
            to_upgrade(&ask.hosts, None)
        }
        (How::ByItself, None) => vec![],
        (How::ByItself, Some(c)) => match conn.upgrade_version(&c.rref, &ask.url) {
            Err(e) => {
                rows.push(row(Standing::Bad, "Installation files", format!("{} couldn't read them: {}", c.name, files_problem(&e))));
                vec![]
            }
            Ok((product, platform)) if product.is_empty() && platform.is_empty() => {
                rows.push(row(Standing::Bad, "Installation files", "They don't say which version they install: are they a XenServer installer's, as on its ISO?".into()));
                vec![]
            }
            Ok((product, platform)) => {
                let v = if product.is_empty() { platform.clone() } else { product.clone() };
                target = Some((product, platform));
                let hosts = to_upgrade(&ask.hosts, Some(&v));
                let newest = versions.last().copied().unwrap_or_default();
                if hosts.is_empty() {
                    if cmp_version(&v, newest) == Ordering::Less {
                        rows.push(row(Standing::Bad, "Installation files", format!("They install {} {}, older than {}: a server can't go back to an older version", brand, v, newest)));
                    } else {
                        rows.push(row(Standing::Good, "Installation files", format!("{} {}: every server has it already, nothing to upgrade", brand, v)));
                    }
                } else {
                    // each server to upgrade reaches them (as it'll fetch them itself)
                    // (the same answer from several said once, for them all)
                    let mut cant: Vec<(Vec<&str>, String)> = vec![];
                    for h in &hosts {
                        if let Err(e) = conn.upgrade_reach(&h.rref, &ask.url) {
                            let why = files_problem(&e);
                            match cant.iter_mut().find(|c| c.1 == why) {
                                Some(c) => c.0.push(&h.name),
                                None => cant.push((vec![&h.name], why)),
                            }
                        }
                    }
                    let cant: Vec<String> = cant.iter().map(|(names, why)| format!("{} can't reach them: {}", and_list(names), why)).collect();
                    if cant.is_empty() {
                        let who = if hosts.len() == ask.hosts.len() { "every server".to_string() } else { and_list(&hosts.iter().map(|h| h.name.as_str()).collect::<Vec<_>>()) };
                        rows.push(row(Standing::Good, "Installation files", format!("{} {}, reached by {}", brand, v, who)));
                    } else {
                        rows.push(row(Standing::Bad, "Installation files", format!("{} {}, but {}", brand, v, cant.join("; "))));
                    }
                    match conn.upgrade_eua(&c.rref, &ask.url) {
                        Ok(text) if !text.trim().is_empty() => eua = Some(text),
                        Ok(_) => {}
                        Err(e) => rows.push(row(Standing::Bad, "License agreement", format!("Couldn't be read from the files: {}", files_problem(&e)))),
                    }
                }
                hosts
            }
        },
    };
    if !hosts.is_empty() {
        let names: Vec<String> = hosts.iter().map(|h| if h.coordinator { format!("{} (the coordinator)", h.name) } else { h.name.clone() }).collect();
        let order = match names.as_slice() {
            [one] => one.clone(),
            [first, rest @ ..] => format!("{} first, then {}", first, and_list(&rest.iter().map(String::as_str).collect::<Vec<_>>())),
            [] => String::new(),
        };
        let skipped: Vec<&str> = ask.hosts.iter().filter(|h| !hosts.iter().any(|x| x.rref == h.rref)).map(|h| h.name.as_str()).collect();
        let skip = if skipped.is_empty() { String::new() } else { format!(" ({} {} on it already)", and_list(&skipped), if skipped.len() == 1 { "is" } else { "are" }) };
        rows.push(row(Standing::Good, "Order", format!("{}, one at a time{}", order, skip)));
        // the VMs that can't move off each in turn
        let mut stuck: Vec<String> = vec![];
        let mut unsure: Vec<String> = vec![];
        for h in &hosts {
            match conn.vms_blocking_evacuation(&h.rref) {
                Ok(list) => stuck.extend(list.iter().map(|(vm, why)| format!("{} on {} ({})", vm_name(vm), h.name, why_stuck(why)))),
                Err(e) => unsure.push(format!("{} couldn't say ({})", h.name, e.message())),
            }
        }
        rows.push(match (stuck.is_empty(), ask.stuck) {
            (true, _) if unsure.is_empty() => row(Standing::Good, "VMs", "Every running VM can move to another server while its own is reinstalled".into()),
            (true, _) => row(Standing::Watch, "VMs", unsure.join("; ")),
            (false, Stuck::ShutDown) => row(Standing::Watch, "VMs", format!("Shut down while their server is reinstalled, started again after: {}", stuck.join(", "))),
            (false, _) => row(Standing::Bad, "VMs", format!("Can't move: {}. Move their disks to shared storage, or choose to shut them down for it", stuck.join(", "))),
        });
    }
    Checked { ask: ask.clone(), rows, target, eua, hosts }
}

/// What an upgrade does: how (and the files' whole address), the version they install (by
/// itself), the product's name, what becomes of the VMs that can't move, the servers to upgrade
/// in order, and the VMs' names.
#[derive(Clone)]
pub struct Plan {
    pub how: How,
    pub url: String,
    pub target: Option<String>,
    pub brand: String,
    pub stuck: Stuck,
    pub hosts: Vec<UpHost>,
    pub vm_names: Vec<(String, String)>,
}

impl Plan {
    /// The version it goes to, in words: "XenServer 9.0.0", or "the new version".
    pub fn to(&self) -> String {
        self.target.as_ref().map_or_else(|| "the new version".to_string(), |t| format!("{} {}", self.brand, t))
    }
    fn vm_name(&self, r: &str) -> String {
        self.vm_names.iter().find(|v| v.0 == r).map_or(r.to_string(), |v| v.1.clone())
    }
    /// `text` with the references in it named (its VMs' and servers').
    fn named(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (r, name) in &self.vm_names {
            out = out.replace(r.as_str(), name);
        }
        for h in &self.hosts {
            out = out.replace(h.rref.as_str(), &h.name);
        }
        out
    }
}

/// A question an upgrade by hand waits on: start this server from the installer (`again`: it came
/// back on the version it had).
#[derive(Clone, Debug, PartialEq)]
pub struct Prompt {
    pub name: String,
    pub coordinator: bool,
    pub again: bool,
}

/// An upgrade under way: its steps (as an update's), the question it waits on, its answer, and
/// whether to stop once the server under way is done.
pub struct UpgradeRun {
    pub steps: UpdateRun,
    asking: Mutex<Option<Prompt>>,
    answer: Mutex<Option<bool>>,
    stop: AtomicBool,
}

impl UpgradeRun {
    pub fn new(steps: UpdateRun) -> UpgradeRun {
        UpgradeRun { steps, asking: Mutex::new(None), answer: Mutex::new(None), stop: AtomicBool::new(false) }
    }
    /// The question it waits on, if any.
    pub fn asking(&self) -> Option<Prompt> {
        self.asking.lock().unwrap().clone()
    }
    /// The question's answer: go on (true), or skip that server (false).
    pub fn answer(&self, go: bool) {
        *self.answer.lock().unwrap() = Some(go);
    }
    /// Stop once the server under way is done (a question waiting is answered: skip it).
    pub fn stop(&self) {
        self.stop.store(true, Atomic::Relaxed);
    }
    pub fn stopping(&self) -> bool {
        self.stop.load(Atomic::Relaxed)
    }
    /// Asks, and waits for the answer.
    fn ask(&self, p: Prompt) -> bool {
        *self.answer.lock().unwrap() = None;
        *self.asking.lock().unwrap() = Some(p);
        let go = loop {
            if let Some(a) = self.answer.lock().unwrap().take() {
                break a;
            }
            if self.stopping() {
                break false;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        *self.asking.lock().unwrap() = None;
        go
    }
}

/// Upgrades the pool as `plan` says, step by step into `up`; `restarting` is told of each server
/// about to restart (false), and back (true). In words, what was done, or why it stopped.
pub fn run(conn: &dyn Connection, plan: &Plan, up: &UpgradeRun, restarting: &dyn Fn(&str, bool)) -> Result<String, String> {
    let r = &up.steps;
    let to = plan.to();
    let i = r.begin("Checking high availability is off");
    match conn.ha_enabled() {
        Ok(false) => r.end(i, StepState::Done, ""),
        Ok(true) => {
            let why = "High availability is on: turn it off while the pool upgrades";
            r.end(i, StepState::Failed, why);
            return Err(why.into());
        }
        Err(e) => {
            r.end(i, StepState::Failed, e.message());
            return Err(e.message());
        }
    }
    // (the servers upgraded, and the version they're on now: by hand, it's known only then)
    let mut done: Vec<String> = vec![];
    let mut reached: Option<String> = plan.target.clone();
    for (n, h) in plan.hosts.iter().enumerate() {
        if up.stopping() {
            let rest: Vec<&str> = plan.hosts[n..].iter().map(|h| h.name.as_str()).collect();
            r.leave(format!("{} {} still on {}: run Rolling Pool Upgrade again to go on (the servers done are skipped)", and_list(&rest), if rest.len() == 1 { "is" } else { "are" }, h.version));
            return Ok(match done.len() {
                0 => "Stopped before the first server, as asked".to_string(),
                _ => format!("{} on {}; stopped there, as asked", and_list(&done.iter().map(String::as_str).collect::<Vec<_>>()), to),
            });
        }
        let before = conn.host_version(&h.rref).unwrap_or_else(|_| (h.version.clone(), String::new()));
        let fail = |i: usize, e: String| -> Result<String, String> {
            let e = plan.named(&e);
            r.end(i, StepState::Failed, e.clone());
            Err(format!("{}: {}", h.name, e))
        };
        // (it takes VMs again after, as it did before)
        let took = conn.host_enabled(&h.rref).unwrap_or(true);
        let i = r.begin(format!("{}: moving its VMs to the other servers", h.name));
        let (stopped, moved) = match conn.evacuate_host(&h.rref, plan.stuck == Stuck::ShutDown) {
            Ok((stopped, moved)) => {
                let mut said = vec![];
                if !stopped.is_empty() {
                    let names: Vec<String> = stopped.iter().map(|v| plan.vm_name(v)).collect();
                    said.push(format!("shut down, as they can't move (started again after): {}", names.join(", ")));
                }
                said.push(match moved.len() {
                    0 => "no other VM was running there".to_string(),
                    1 => "1 VM moved to another server, running all along".to_string(),
                    n => format!("{} VMs moved to the other servers, running all along", n),
                });
                let mut text = said.join("; ");
                text[..1].make_ascii_uppercase();
                r.end(i, StepState::Done, text);
                (stopped, moved)
            }
            Err(e) if e.code == "VMS_CANT_MOVE" => {
                let names: Vec<String> = e.details.iter().map(|v| plan.vm_name(v)).collect();
                return fail(i, format!("stopped here, nothing shut down: {} can't move", names.join(", ")));
            }
            Err(e) => return fail(i, e.message()),
        };
        // as it was: taking VMs, those shut down started again, those moved brought back
        let undo = || {
            if took {
                take_again(conn, r, plan, h);
            }
            start_again(conn, r, plan, h, &stopped);
            bring_back(conn, r, plan, h, &moved);
        };
        match plan.how {
            How::ByItself => {
                let i = r.begin(format!("{}: getting the installer ready on it", h.name));
                if let Err(e) = conn.upgrade_prepare(&h.rref, &plan.url) {
                    let out = fail(i, files_problem(&e));
                    undo();
                    return out;
                }
                r.end(i, StepState::Done, format!("From {}: it starts it at its restart, and upgrades itself", shown_url(&plan.url)));
            }
            How::ByHand => {
                let i = r.begin(format!("{}: waiting for you to start it from the installer", h.name));
                if !up.ask(Prompt { name: h.name.clone(), coordinator: h.coordinator, again: false }) {
                    if h.coordinator {
                        let out = fail(i, "stopped: the coordinator is upgraded before the others".into());
                        undo();
                        return out;
                    }
                    r.end(i, StepState::Done, format!("Skipped, as asked: it stays on {}", before.0));
                    undo();
                    r.leave(format!("{} wasn't upgraded (skipped)", h.name));
                    continue;
                }
                r.end(i, StepState::Done, "");
            }
        }
        // its reinstall (by hand, again, while it comes back on the same version and you say so)
        let upgraded = loop {
            restarting(&h.rref, false);
            let (what, within) = match plan.how {
                How::ByItself => (format!("{}: restarting into the installer, which upgrades it to {} (20 to 40 minutes)", h.name, to), BY_ITSELF_WITHIN),
                How::ByHand => (format!("{}: restarting: start it from the installer, and choose to upgrade", h.name), BY_HAND_WITHIN),
            };
            let i = r.begin(what);
            if let Err(e) = conn.reinstall_host_and_wait(&h.rref, within) {
                if !moved.is_empty() {
                    r.leave(format!("move {}'s VMs back once it's back (Move, on their pages): they're on the other servers", h.name));
                }
                if !stopped.is_empty() {
                    r.leave(format!("start {} once {} is back", stopped.iter().map(|v| plan.vm_name(v)).collect::<Vec<_>>().join(", "), h.name));
                }
                return fail(i, e.message());
            }
            restarting(&h.rref, true);
            let now = conn.host_version(&h.rref).unwrap_or_default();
            if !now.0.is_empty() && now != before {
                r.end(i, StepState::Done, format!("Now on {} {} (it was {})", plan.brand, now.0, before.0));
                reached = Some(now.0);
                break true;
            }
            r.end(i, StepState::Failed, format!("It came back on {} still: the installer didn't upgrade it", before.0));
            if plan.how == How::ByItself {
                break false;
            }
            let j = r.begin(format!("{}: waiting for you to start it from the installer again", h.name));
            if !up.ask(Prompt { name: h.name.clone(), coordinator: h.coordinator, again: true }) {
                r.end(j, StepState::Done, "Skipped, as asked");
                break false;
            }
            // (one that's back may take VMs again by itself: it's emptied again to restart)
            if let Err(e) = conn.evacuate_host(&h.rref, plan.stuck == Stuck::ShutDown) {
                return fail(j, e.message());
            }
            r.end(j, StepState::Done, "");
        };
        if !upgraded && h.coordinator {
            undo();
            return Err(format!("{} is still on {}: the others aren't upgraded before the coordinator is (its console shows what the installer said)", h.name, before.0));
        }
        if upgraded {
            done.push(h.name.clone());
        } else {
            r.leave(format!("{} is still on {}: start it from the installer and choose to upgrade, or run this again", h.name, before.0));
        }
        undo();
    }
    let to = reached.map_or(to, |v| format!("{} {}", plan.brand, v));
    let all = done.len() == plan.hosts.len();
    let next = if all && r.left().is_empty() { ". Next, the new version's updates: Updates, on the toolbar" } else { "" };
    Ok(match done.len() {
        0 => "no server was upgraded".to_string(),
        _ if all && plan.hosts.len() > 1 => format!("every server is on {} now{}", to, next),
        _ => format!("{} {} on {} now{}", and_list(&done.iter().map(String::as_str).collect::<Vec<_>>()), if done.len() == 1 { "is" } else { "are" }, to, next),
    })
}

/// The server takes VMs again (one that's just back may take a few minutes).
fn take_again(conn: &dyn Connection, r: &UpdateRun, plan: &Plan, h: &UpHost) {
    if conn.host_enabled(&h.rref).unwrap_or(false) {
        return;
    }
    let i = r.begin(format!("{}: taking VMs again", h.name));
    match conn.enable_host(&h.rref) {
        Ok(()) => r.end(i, StepState::Done, ""),
        Err(e) => {
            r.end(i, StepState::Failed, plan.named(&e.message()));
            r.leave(format!("let {} take VMs again (Take VMs again, on its page)", h.name));
        }
    }
}

/// Starts again, on that server, the VMs shut down for its reinstall.
fn start_again(conn: &dyn Connection, r: &UpdateRun, plan: &Plan, h: &UpHost, vms: &[String]) {
    if vms.is_empty() {
        return;
    }
    let i = r.begin(format!("{}: starting again the VM{} shut down for it", h.name, if vms.len() == 1 { "" } else { "s" }));
    let failed: Vec<(String, String)> = vms
        .iter()
        .filter_map(|vm| {
            // (a server that's only just back may not take VMs for a moment)
            let mut tries = 0;
            let result = loop {
                match conn.start_vm_on(vm, &h.rref) {
                    Err(e) if e.code == "HOST_DISABLED" && tries < 6 => {
                        tries += 1;
                        std::thread::sleep(Duration::from_secs(10));
                    }
                    r => break r,
                }
            };
            result.err().map(|e| (plan.vm_name(vm), plan.named(&e.message())))
        })
        .collect();
    if failed.is_empty() {
        r.end(i, StepState::Done, "");
    } else {
        r.end(i, StepState::Failed, failed.iter().map(|(n, why)| format!("{} didn't start: {}", n, why)).collect::<Vec<_>>().join("; "));
        r.leave(format!("start {} on {} (shut down for its reinstall)", failed.iter().map(|f| f.0.as_str()).collect::<Vec<_>>().join(", "), h.name));
    }
}

/// Brings back to the server, live, the VMs moved off it (those still running).
fn bring_back(conn: &dyn Connection, r: &UpdateRun, plan: &Plan, h: &UpHost, vms: &[String]) {
    let running: Vec<&String> = vms.iter().filter(|vm| conn.vm_disks(vm).map_or(false, |(running, _)| running)).collect();
    if running.is_empty() {
        return;
    }
    let i = r.begin(format!("{}: bringing back its VM{} ({})", h.name, if running.len() == 1 { "" } else { "s" }, running.len()));
    let failed: Vec<(String, String)> = running
        .iter()
        .filter_map(|vm| conn.move_vm(&MoveVm { vm: vm.to_string(), host: h.rref.clone(), disks: vec![], eject: None, running: true }).err().map(|e| (plan.vm_name(vm), plan.named(&e.message()))))
        .collect();
    if failed.is_empty() {
        r.end(i, StepState::Done, "Running all along");
    } else {
        r.end(i, StepState::Failed, failed.iter().map(|(n, why)| format!("{} didn't move: {}", n, why)).collect::<Vec<_>>().join("; "));
        for (n, _) in &failed {
            r.leave(format!("move {} back to {} (Move, on its page)", n, h.name));
        }
    }
}

/// What the dialog shows of a pool, taken by the app each frame.
pub struct UpgradeView {
    /// The pools to choose from (when there's more than one), and the one shown.
    pub pools: Vec<(u32, String)>,
    pub name: String,
    /// Its product's name ("XenServer").
    pub brand: String,
    /// Its servers, the coordinator first.
    pub hosts: Vec<UpHost>,
    pub vm_names: Vec<(String, String)>,
    pub run: Option<Arc<UpgradeRun>>,
}

pub enum UpgradeAction {
    None,
    Close,
    /// Show another pool's.
    Pick(u32),
    /// Check that it can go ahead (in the background, into the dialog's `checking`).
    Check(Ask),
    Start(Plan),
}

pub struct UpgradeDialog {
    pub sid: u32,
    how: How,
    address: String,
    user: String,
    password: String,
    stuck: Stuck,
    /// "Before you start" open.
    before: bool,
    /// The checks under way (filled in by a thread), and those done.
    pub checking: Option<(Instant, Arc<Mutex<Option<Checked>>>)>,
    checked: Option<Checked>,
    /// The license agreement accepted, and shown.
    accept: bool,
    eua_open: bool,
    /// When the upgrade's calls were last copied.
    copied: Option<Instant>,
}

impl UpgradeDialog {
    pub fn new(sid: u32) -> UpgradeDialog {
        UpgradeDialog { sid, how: How::ByItself, address: String::new(), user: String::new(), password: String::new(), stuck: Stuck::Keep, before: false, checking: None, checked: None, accept: false, eua_open: false, copied: None }
    }

    /// For a screenshot: how, the address typed, and what becomes of VMs that can't move.
    pub fn shot(mut self, how: How, address: &str, stuck: Stuck) -> UpgradeDialog {
        (self.how, self.address, self.stuck) = (how, address.to_string(), stuck);
        self
    }

    /// What's asked now, if it can be (the address whole).
    fn ask(&self, v: &UpgradeView) -> Result<Ask, &'static str> {
        let url = match self.how {
            How::ByItself => full_url(&self.address, &self.user, &self.password)?,
            How::ByHand => String::new(),
        };
        Ok(Ask { how: self.how, url, hosts: v.hosts.clone(), stuck: self.stuck, vm_names: v.vm_names.clone() })
    }

    /// For a screenshot: what clicking would do next (check, then accept and start).
    pub fn next_for_shot(&mut self, v: &UpgradeView, start: bool) -> UpgradeAction {
        if v.run.is_some() || self.checking.is_some() {
            return UpgradeAction::None;
        }
        match &self.checked {
            None => self.ask(v).map_or(UpgradeAction::None, UpgradeAction::Check),
            Some(c) if start && c.ok() => {
                self.accept = true;
                self.plan(v).map_or(UpgradeAction::None, UpgradeAction::Start)
            }
            _ => UpgradeAction::None,
        }
    }

    /// The upgrade as checked.
    fn plan(&self, v: &UpgradeView) -> Option<Plan> {
        let c = self.checked.as_ref().filter(|c| c.ok())?;
        let target = c.target.as_ref().map(|(product, platform)| if product.is_empty() { platform.clone() } else { product.clone() });
        Some(Plan { how: c.ask.how, url: c.ask.url.clone(), target, brand: v.brand.clone(), stuck: c.ask.stuck, hosts: c.hosts.clone(), vm_names: v.vm_names.clone() })
    }

    pub fn ui(&mut self, ctx: &egui::Context, pal: &Pal, v: &UpgradeView) -> UpgradeAction {
        let mut action = UpgradeAction::None;
        // checks that are done come in; ones for other choices than these go
        let came = self.checking.as_ref().map(|(_, slot)| slot.lock().unwrap().take());
        match came {
            Some(Some(c)) => (self.checked, self.checking, self.accept) = (Some(c), None, false),
            Some(None) => crate::shown::repaint_after(ctx, Duration::from_millis(250)),
            None => {}
        }
        let now = self.ask(v);
        if self.checked.as_ref().map_or(false, |c| now.as_ref().map_or(true, |a| !a.same(&c.ask))) {
            self.checked = None;
        }
        let running = v.run.as_ref().map_or(false, |r| r.steps.ended().is_none());
        let max_h = (ctx.content_rect().height() - 200.0).max(300.0);
        dialog_window(ctx, &format!("Rolling Pool Upgrade: {}", v.name)).id(egui::Id::new("pool-upgrade-dialog")).show(ctx, |ui| {
            ui.set_width(600.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            if v.pools.len() > 1 && v.run.is_none() {
                ui.horizontal_wrapped(|ui| {
                    for (sid, name) in &v.pools {
                        if ui.selectable_label(*sid == self.sid, name).clicked() && *sid != self.sid {
                            action = UpgradeAction::Pick(*sid);
                        }
                    }
                });
                ui.separator();
            }
            match &v.run {
                Some(run) => {
                    if let Some(p) = run.asking() {
                        prompt(ui, pal, &p, run);
                    }
                    steps(ui, pal, &run.steps, &mut self.copied, "Upgrading");
                }
                None => {
                    egui::ScrollArea::vertical().id_salt("upgrade-scroll").max_height(max_h).auto_shrink([false, true]).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 8.0;
                        self.form(ui, pal, v);
                    });
                }
            }
            ui.add_space(4.0);
            dialog_buttons(ui, |ui| {
                if let Some(run) = &v.run {
                    let close = if running { "Close (it carries on)" } else { "Close" };
                    if dialog_button(ui, pal, "close", close, Look::Plain, true) || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        action = UpgradeAction::Close;
                    }
                    if running {
                        let label = if run.stopping() { "Stopping after this server…" } else { "Stop After This Server" };
                        let resp = ui.add_enabled_ui(!run.stopping(), |ui| dialog_button(ui, pal, "close", label, Look::Plain, !run.stopping()));
                        if resp.inner {
                            run.stop();
                        }
                        resp.response.on_hover_text("The server under way is finished (back, taking VMs, its VMs back); the rest stay on their version. Run it again later to go on.");
                    }
                    return;
                }
                if dialog_button(ui, pal, "close", "Close", Look::Plain, true) || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    action = UpgradeAction::Close;
                }
                let checked_ok = self.checked.as_ref().map_or(false, |c| c.ok());
                let needs_accept = self.checked.as_ref().map_or(false, |c| c.eua.is_some());
                if checked_ok {
                    let can = !needs_accept || self.accept;
                    let resp = ui.add_enabled_ui(can, |ui| dialog_button(ui, pal, "upload", "Start Upgrade", Look::Primary, can));
                    if resp.inner {
                        if let Some(p) = self.plan(v) {
                            action = UpgradeAction::Start(p);
                        }
                    }
                    resp.response.on_disabled_hover_text("Accept the license agreement first");
                    if dialog_button(ui, pal, "rescan", "Check Again", Look::Plain, self.checking.is_none()) {
                        if let Ok(a) = &now {
                            action = UpgradeAction::Check(a.clone());
                        }
                    }
                } else {
                    let can = now.is_ok() && self.checking.is_none();
                    let label = if self.checked.is_some() { "Check Again" } else { "Check" };
                    let resp = ui.add_enabled_ui(can, |ui| dialog_button(ui, pal, "rescan", label, Look::Primary, can));
                    if resp.inner {
                        if let Ok(a) = &now {
                            action = UpgradeAction::Check(a.clone());
                        }
                    }
                    if let Err(why) = &now {
                        resp.response.on_disabled_hover_text(*why);
                    }
                }
            });
        });
        action
    }

    /// Before it starts: what it does (and what to have ready, behind a link), the servers, how,
    /// what becomes of the VMs that can't move, and the checks.
    fn form(&mut self, ui: &mut Ui, pal: &Pal, v: &UpgradeView) {
        ui.add(egui::Label::new(egui::RichText::new("Moves every server to a new version of XenServer (8.4 to 9, say), one at a time, the coordinator first. Each one's VMs move to the other servers while it's reinstalled, and come back after.").color(pal.ink_soft)).wrap());
        let text = if self.before { "Hide what to have ready" } else { "Before you start  ›" };
        if ui.link(egui::RichText::new(text).size(12.5).color(pal.link)).clicked() {
            self.before = !self.before;
        }
        if self.before {
            before_you_start(ui, pal);
        }
        // the servers, their version now (and the new one, once checked)
        head(ui, pal, &format!("Servers ({})", v.hosts.len()));
        let target = self.checked.as_ref().and_then(|c| c.target.as_ref()).map(|(product, platform)| if product.is_empty() { platform.clone() } else { product.clone() });
        let going: Vec<String> = self.checked.as_ref().map(|c| c.hosts.iter().map(|h| h.rref.clone()).collect()).unwrap_or_default();
        list_frame(ui, pal, |ui| {
            for (i, h) in v.hosts.iter().enumerate() {
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
                let p = ui.painter();
                let name = if h.coordinator { format!("{}   (coordinator)", h.name) } else { h.name.clone() };
                p.text(pos2(r.min.x + 2.0, r.center().y), Align2::LEFT_CENTER, name, FontId::proportional(13.5), pal.ink);
                let (what, col) = match (&target, going.contains(&h.rref), self.checked.is_some()) {
                    _ if !h.up => (format!("{} {}  ·  off", v.brand, h.version), pal.red),
                    (Some(t), true, _) => (format!("{} {}  →  {}", v.brand, h.version, t), pal.ink_soft),
                    (_, false, true) => (format!("{} {}  ·  on it already", v.brand, h.version), pal.green),
                    _ => (format!("{} {}", v.brand, h.version), pal.ink_soft),
                };
                p.text(pos2(r.max.x - 4.0, r.center().y), Align2::RIGHT_CENTER, what, FontId::proportional(13.0), col);
                if i + 1 < v.hosts.len() {
                    p.line_segment([pos2(r.min.x, r.max.y - 0.5), pos2(r.max.x, r.max.y - 0.5)], egui::Stroke::new(1.0_f32, pal.border.gamma_multiply(0.6)));
                }
            }
        });
        // how they get to the installer
        head(ui, pal, "How");
        ui.radio_value(&mut self.how, How::ByItself, "By itself: each server starts the installer from the installation files on a web, FTP or NFS server");
        if self.how == How::ByItself {
            ui.indent("files", |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal(|ui| {
                    field_label(ui, "Address", 62.0);
                    let w = ui.available_width();
                    let resp = text_field(ui, pal, &mut self.address, w, false);
                    if self.address.is_empty() {
                        ui.painter().text(resp.rect.left_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, "http://192.168.1.10/xenserver9/", FontId::proportional(13.0), pal.ink_faint);
                    }
                });
                if !self.address.trim().to_lowercase().starts_with("nfs://") {
                    ui.horizontal(|ui| {
                        field_label(ui, "User", 62.0);
                        text_field(ui, pal, &mut self.user, 150.0, false);
                        ui.add_space(10.0);
                        field_label(ui, "Password", 66.0);
                        text_field(ui, pal, &mut self.password, 150.0, true);
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("(if it asks)").size(12.0).color(pal.ink_faint));
                    });
                }
                ui.add(egui::Label::new(egui::RichText::new("The new version's ISO, its files copied out as they are on it, where every server reaches them. No one's needed at the servers.").size(12.0).color(pal.ink_faint)).wrap());
            });
        }
        ui.radio_value(&mut self.how, How::ByHand, "By hand: you start each server from the installer when asked (USB stick, DVD, virtual media)");
        head(ui, pal, "VMs that can't move");
        ui.radio_value(&mut self.stuck, Stuck::Keep, "Keep them running: don't upgrade if one can't move (disks on its server's own storage…)");
        ui.radio_value(&mut self.stuck, Stuck::ShutDown, "Shut only those down while their server is reinstalled, and start them again after");
        // the checks
        if let Some((since, _)) = &self.checking {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.add(crate::shown::Spinner::new().size(13.0));
                let secs = since.elapsed().as_secs();
                let how_long = if secs >= 5 { format!("  ({}:{:02})", secs / 60, secs % 60) } else { String::new() };
                ui.label(egui::RichText::new(format!("Checking the pool and the installation files…{}", how_long)).color(pal.ink_soft));
            });
        } else if let Some(c) = &self.checked {
            head(ui, pal, "Checked");
            let tw = titles_w(ui, &c.rows.iter().map(|r| r.title.as_str()).collect::<Vec<_>>());
            list_frame(ui, pal, |ui| {
                for (i, row) in c.rows.iter().enumerate() {
                    check_row(ui, pal, row, tw, false, i + 1 == c.rows.len());
                }
            });
            if let Some(eua) = &c.eua {
                ui.horizontal(|ui| {
                    tick(ui, pal, &mut self.accept, "I accept the new version's license agreement");
                    let text = if self.eua_open { "Hide it" } else { "Read it  ›" };
                    if ui.link(egui::RichText::new(text).size(12.5).color(pal.link)).clicked() {
                        self.eua_open = !self.eua_open;
                    }
                });
                if self.eua_open {
                    egui::Frame::NONE.fill(pal.surface).corner_radius(egui::CornerRadius::same(6)).inner_margin(egui::Margin::same(10)).edge(egui::Stroke::new(1.0_f32, pal.border)).show(ui, |ui| {
                        egui::ScrollArea::vertical().id_salt("eua").max_height(180.0).auto_shrink([false, true]).show(ui, |ui| {
                            ui.add(egui::Label::new(egui::RichText::new(eua).size(12.0).color(pal.ink_soft)).wrap());
                        });
                    });
                }
            }
            if c.ok() && c.ask.how == How::ByHand {
                ui.add(egui::Label::new(egui::RichText::new("When each server's turn comes, the app asks you to start it from the installer, and waits for it.").size(12.0).color(pal.ink_faint)).wrap());
            }
        }
    }
}

/// What to have ready, behind "Before you start".
fn before_you_start(ui: &mut Ui, pal: &Pal) {
    let points = [
        "Back up each server first (Back Up, in its Actions), so it can be put back as it was.",
        "Turn high availability off; give the VMs the latest VM Tools, and empty their DVD drives.",
        "While a server is reinstalled, its VMs run on the others: they need shared storage and room in memory there. A VM that can't move stops the upgrade, unless you choose to shut it down.",
        "XenServer 9 installs only over 8.4, on servers that start in UEFI mode: see the new version's notes and hardware list.",
        "By itself: copy the ISO's files out, as they are on it, to a web (HTTP), FTP or NFS server every server reaches. By hand: a USB stick, DVD or virtual media with the ISO, for each server in turn.",
        "Each server takes 20 to 40 minutes. Until all are done, don't copy, export or change VMs' disks.",
    ];
    egui::Frame::NONE.fill(pal.surface).corner_radius(egui::CornerRadius::same(8)).inner_margin(egui::Margin::symmetric(14, 10)).edge(egui::Stroke::new(1.0_f32, pal.border)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 5.0;
        for t in points {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(egui::RichText::new("•").size(13.0).color(pal.ink_soft));
                ui.add(egui::Label::new(egui::RichText::new(t).size(12.5).color(pal.ink_soft)).wrap());
            });
        }
    });
}

/// The question an upgrade by hand waits on, with its answers.
fn prompt(ui: &mut Ui, pal: &Pal, p: &Prompt, run: &UpgradeRun) {
    let (title, text) = if p.again {
        (
            format!("{} came back on the version it had.", p.name),
            "The installer didn't upgrade it: it may have started from its disk instead. Set it to start from the installer, then restart it again; when the installer asks, choose to upgrade.".to_string(),
        )
    } else {
        (
            format!("Start {} from the installer.", p.name),
            "Its VMs are on the other servers now. Set it to start from the USB stick, DVD or virtual media with the new version's ISO, then restart it here. When the installer asks, choose to upgrade (not a clean installation): it comes back on the new version, and the next server's turn comes.".to_string(),
        )
    };
    let skip = if p.coordinator { "Stop the upgrade" } else { "Skip this server" };
    let restart = format!("Restart {}", p.name);
    alert(ui, pal, false, &title, &text, None);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if dialog_button(ui, pal, "retry", &restart, Look::Primary, true) {
            run.answer(true);
        }
        if dialog_button(ui, pal, "close", skip, Look::Plain, true) {
            run.answer(false);
        }
    });
    crate::shown::repaint_after(ui.ctx(), Duration::from_millis(300));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conn::{DemoConnection, Trace};

    fn host(r: &str, name: &str, version: &str, coordinator: bool) -> UpHost {
        UpHost { rref: r.into(), name: name.into(), version: version.into(), coordinator, up: true }
    }

    #[test]
    fn versions_compared_by_number() {
        assert_eq!(cmp_version("8.4.0", "9.0.0"), Ordering::Less);
        assert_eq!(cmp_version("9.0", "9.0.0"), Ordering::Equal);
        assert_eq!(cmp_version("10.0.0", "9.1.0"), Ordering::Greater);
        assert_eq!(cmp_version("8.2.1", "8.2.10"), Ordering::Less);
    }

    #[test]
    fn which_servers_and_in_what_order() {
        let pool = vec![host("h2", "xenserver-teco", "8.4.0", false), host("h1", "tico", "8.4.0", true), host("h3", "godofredo", "8.4.0", false)];
        let names = |hs: Vec<UpHost>| hs.into_iter().map(|h| h.name).collect::<Vec<_>>();
        // the coordinator first, then by name
        assert_eq!(names(to_upgrade(&pool, Some("9.0.0"))), ["tico", "godofredo", "xenserver-teco"]);
        assert_eq!(names(to_upgrade(&pool, None)), ["tico", "godofredo", "xenserver-teco"]);
        // run again after the coordinator and one more were done: the rest
        let mut half = pool.clone();
        half[1].version = "9.0.0".into();
        half[2].version = "9.0.0".into();
        assert_eq!(names(to_upgrade(&half, Some("9.0.0"))), ["xenserver-teco"]);
        assert_eq!(names(to_upgrade(&half, None)), ["xenserver-teco"]);
        // all there already, or files for an older version
        assert!(to_upgrade(&half.iter().map(|h| UpHost { version: "9.0.0".into(), ..h.clone() }).collect::<Vec<_>>(), Some("9.0.0")).is_empty());
        assert!(to_upgrade(&pool, Some("8.2.1")).is_empty());
    }

    #[test]
    fn addresses_made_whole() {
        assert_eq!(full_url(" 192.168.1.10/xs9 ", "", ""), Ok("http://192.168.1.10/xs9/".to_string()));
        assert_eq!(full_url("FTP://nas/iso/xs9/", "joão", "p@ss word"), Ok("ftp://jo%C3%A3o:p%40ss%20word@nas/iso/xs9/".to_string()));
        // NFS takes no user; one typed in the address is kept
        assert_eq!(full_url("nfs://nas:/export/xs9", "joao", "x"), Ok("nfs://nas:/export/xs9/".to_string()));
        assert_eq!(full_url("http://me:pw@nas/xs9/", "other", "x"), Ok("http://me:pw@nas/xs9/".to_string()));
        assert!(full_url("", "", "").is_err());
        assert!(full_url("smb://nas/xs9", "", "").is_err());
        assert!(full_url("http://", "", "").is_err());
        assert_eq!(shown_url("ftp://jo%C3%A3o:p%40ss%20word@nas/iso/xs9/"), "ftp://jo%C3%A3o:…@nas/iso/xs9/");
        assert_eq!(shown_url("http://nas/a@b/"), "http://nas/a@b/");
        assert_eq!(shown_url("http://joao@nas/xs9/"), "http://joao@nas/xs9/");
    }

    #[test]
    fn plugin_answers_in_words() {
        let e = ApiError { code: "XENAPI_PLUGIN_FAILURE".into(), details: vec!["testUrl".into(), "Exception".into(), "Failed to access http://nas/xs9/.treeinfo".into(), "Traceback…".into()] };
        assert_eq!(files_problem(&e), "Failed to access http://nas/xs9/.treeinfo");
        assert!(files_problem(&ApiError { code: "XENAPI_MISSING_PLUGIN".into(), details: vec!["prepare_host_upgrade.py".into()] }).contains("by hand"));
        assert!(files_problem(&ApiError { code: UPGRADE_FILES.into(), details: vec!["false".into()] }).contains("won't do"));
    }

    fn demo_ask(conn: &DemoConnection, how: How, url: &str, stuck: Stuck) -> Ask {
        let d = conn.fetch(0).unwrap();
        let mut hosts: Vec<UpHost> = d.hosts.iter().map(|h| UpHost { rref: h.rref.clone(), name: h.name.clone(), version: h.version.clone(), coordinator: h.is_master, up: h.is_up() }).collect();
        hosts.sort_by_key(|h| !h.coordinator);
        Ask { how, url: url.into(), hosts, stuck, vm_names: d.vms.iter().map(|v| (v.rref.clone(), v.name.clone())).collect() }
    }

    #[test]
    fn checked_on_the_demo() {
        let conn = DemoConnection::new();
        // the demo's Mail Relay has its disks on demo-host-02's own storage
        let c = check(&conn, &demo_ask(&conn, How::ByItself, "http://files.demo.lan/xs9/", Stuck::Keep), "XenServer");
        assert_eq!(c.target.as_ref().map(|t| t.0.as_str()), Some("9.0.0"));
        assert!(c.eua.is_some());
        assert_eq!(c.hosts.len(), 2);
        let vms = c.rows.iter().find(|r| r.title == "VMs").unwrap();
        assert_eq!(vms.standing, Standing::Bad, "{}", vms.text);
        assert!(!c.ok());
        // shut down for it: it can go
        let c = check(&conn, &demo_ask(&conn, How::ByItself, "http://files.demo.lan/xs9/", Stuck::ShutDown), "XenServer");
        assert!(c.ok(), "{:?}", c.rows.iter().map(|r| (&r.title, &r.text)).collect::<Vec<_>>());
        // files it can't reach
        let c = check(&conn, &demo_ask(&conn, How::ByItself, "http://files.demo.lan/wrong/", Stuck::ShutDown), "XenServer");
        assert!(!c.ok());
        assert!(c.rows.iter().any(|r| r.title == "Installation files" && r.text.contains("404")));
    }

    #[test]
    fn upgraded_one_at_a_time_and_vms_back() {
        let conn = DemoConnection::new();
        let ask = demo_ask(&conn, How::ByItself, "http://files.demo.lan/xs9/", Stuck::ShutDown);
        let c = check(&conn, &ask, "XenServer");
        let d = conn.fetch(0).unwrap();
        let on = |d: &PoolData, h: &str| d.vms.iter().filter(|v| v.host.as_deref() == Some(h) && v.power == PowerState::Running).map(|v| v.rref.clone()).collect::<Vec<_>>();
        let (on_a, on_b) = (on(&d, "host-a"), on(&d, "host-b"));
        assert!(!on_a.is_empty() && !on_b.is_empty());
        let plan = Plan { how: How::ByItself, url: ask.url.clone(), target: Some("9.0.0".into()), brand: "XenServer".into(), stuck: Stuck::ShutDown, hosts: c.hosts.clone(), vm_names: ask.vm_names.clone() };
        let up = UpgradeRun::new(UpdateRun::new(Arc::new(Trace::default())));
        let order = Mutex::new(vec![]);
        let said = run(&conn, &plan, &up, &|h, back| order.lock().unwrap().push((h.to_string(), back))).unwrap();
        assert!(said.starts_with("every server is on XenServer 9.0.0 now. Next"), "{}", said);
        assert!(up.steps.left().is_empty(), "{:?}", up.steps.left());
        // the coordinator first, each back before the next
        assert_eq!(*order.lock().unwrap(), vec![("host-a".to_string(), false), ("host-a".to_string(), true), ("host-b".to_string(), false), ("host-b".to_string(), true)]);
        let d = conn.fetch(0).unwrap();
        assert!(d.hosts.iter().all(|h| h.version == "9.0.0" && h.enabled));
        // every VM back where it ran, running
        assert_eq!((on(&d, "host-a"), on(&d, "host-b")), (on_a, on_b));
    }

    #[test]
    fn stopped_after_a_server_and_carried_on_after() {
        let conn = DemoConnection::new();
        let ask = demo_ask(&conn, How::ByItself, "http://files.demo.lan/xs9/", Stuck::ShutDown);
        let c = check(&conn, &ask, "XenServer");
        let plan = Plan { how: How::ByItself, url: ask.url.clone(), target: Some("9.0.0".into()), brand: "XenServer".into(), stuck: Stuck::ShutDown, hosts: c.hosts.clone(), vm_names: ask.vm_names.clone() };
        let up = UpgradeRun::new(UpdateRun::new(Arc::new(Trace::default())));
        // Stop After This Server, pressed while the coordinator upgrades
        let said = run(&conn, &plan, &up, &|h, back| {
            if h == "host-a" && !back {
                up.stop();
            }
        })
        .unwrap();
        assert_eq!(said, "demo-host-01 on XenServer 9.0.0; stopped there, as asked");
        assert!(up.steps.left().iter().any(|l| l.starts_with("demo-host-02 is still on 8.4.0")), "{:?}", up.steps.left());
        let d = conn.fetch(0).unwrap();
        let version = |h: &str| d.hosts.iter().find(|x| x.rref == h).map(|x| (x.version.clone(), x.enabled)).unwrap();
        assert_eq!((version("host-a"), version("host-b")), (("9.0.0".to_string(), true), ("8.4.0".to_string(), true)));
        // run again: only the one left
        let again = demo_ask(&conn, How::ByItself, "http://files.demo.lan/xs9/", Stuck::ShutDown);
        let c = check(&conn, &again, "XenServer");
        assert_eq!(c.hosts.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), vec!["demo-host-02"]);
        let plan = Plan { hosts: c.hosts.clone(), ..plan };
        let up = UpgradeRun::new(UpdateRun::new(Arc::new(Trace::default())));
        assert_eq!(run(&conn, &plan, &up, &|_, _| {}).unwrap(), "demo-host-02 is on XenServer 9.0.0 now. Next, the new version's updates: Updates, on the toolbar");
        assert!(conn.fetch(0).unwrap().hosts.iter().all(|h| h.version == "9.0.0"));
    }

    #[test]
    fn by_hand_waits_and_a_skipped_coordinator_stops_it() {
        let conn = DemoConnection::new();
        let ask = demo_ask(&conn, How::ByHand, "", Stuck::ShutDown);
        let plan = Plan { how: How::ByHand, url: String::new(), target: None, brand: "XenServer".into(), stuck: Stuck::ShutDown, hosts: to_upgrade(&ask.hosts, None), vm_names: ask.vm_names.clone() };
        let up = Arc::new(UpgradeRun::new(UpdateRun::new(Arc::new(Trace::default()))));
        let answering = up.clone();
        let t = std::thread::spawn(move || {
            // (the coordinator's question comes first; skipped)
            while answering.asking().is_none() {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(answering.asking(), Some(Prompt { name: "demo-host-01".into(), coordinator: true, again: false }));
            answering.answer(false);
        });
        let out = run(&conn, &plan, &up, &|_, _| {});
        t.join().unwrap();
        assert!(out.unwrap_err().contains("the coordinator is upgraded before the others"));
        // put back as it was: taking VMs, nothing upgraded
        let d = conn.fetch(0).unwrap();
        assert!(d.hosts.iter().all(|h| h.version == "8.4.0" && h.enabled));
    }
}
