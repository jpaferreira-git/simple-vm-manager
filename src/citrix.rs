//! Citrix Cloud: the account this computer reads a Citrix DaaS site with, and what it reads there
//! (its VDAs, sessions, Delivery Groups and Cloud Connectors), for the Citrix Cloud page and each
//! VM's Citrix card (app/citrix_page.rs). A VDA is matched to its XenServer VM by the UUID the
//! site's hypervisor connection gives for it, else by name, else by address (`link`).
//!
//! The account is a Citrix Cloud "service principal" of its own for each computer, with DaaS's
//! Read-only Administrator role: Customer ID, client ID and secret. Only the secret is secret: it
//! lives in the system's keychain (secrets.rs), the rest in citrix.txt beside the app's settings.
//! With them the app asks Citrix Cloud for a token (good for an hour, kept only in memory) and
//! reads with it. A secret expires on a date chosen when it's made; the app renews its own a
//! month before (a service principal may give itself a new secret), saves the new one in the
//! keychain, checks it works, and only then has the old one deleted. So nobody has to.
//!
//! Citrix's documentation: "Get started with Citrix Cloud APIs" (tokens, service principals and
//! their secrets), the Citrix DaaS REST APIs (/cvad/manage: Machines, Sessions, DeliveryGroups,
//! a page of at most 1000 at a time with a ContinuationToken), and "Managing Connectors"
//! (/connectors, /resourcelocations).

use crate::app::{dialog_button, dialog_buttons, dialog_window, field_label, flat_button, text_field, Look};
use crate::model::{fmt_date, parse_xen_time, Standing};
use crate::theme::Pal;
use eframe::egui::{self, vec2, FontFamily, FontId, Sense, Ui};
use serde_json::{json, Value};
use std::time::Duration;

/// Citrix Cloud's address for its APIs (US, EU and Asia Pacific South customers alike), and
/// Citrix Cloud Japan's.
pub const GLOBAL: &str = "api.cloud.com";
pub const JAPAN: &str = "api.citrixcloud.jp";

const DAY: i64 = 86_400;
/// A secret is renewed this long before it expires (half its life, for one that lasts less than
/// two months).
const RENEW_BEFORE: i64 = 30 * DAY;
/// How long a renewed secret lasts when the old one's life isn't known: Citrix Cloud's default.
const DEFAULT_LIFE: i64 = 182 * DAY;

/// The Citrix Cloud account set in Settings (its secret is in the keychain).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Account {
    pub customer: String,
    pub client_id: String,
    /// Citrix Cloud Japan (api.citrixcloud.jp) rather than the rest of the world's.
    pub japan: bool,
    /// The DaaS site's name and id, when last connected.
    pub site: String,
    pub site_id: String,
    /// When the secret in use expires, when known (seconds since 1970).
    pub expires: Option<i64>,
}

impl Account {
    pub fn host(&self) -> &'static str {
        if self.japan {
            JAPAN
        } else {
            GLOBAL
        }
    }
}

/// citrix.txt: one `key=value` a line. Nothing secret.
pub fn account_text(a: &Account) -> String {
    let mut t = format!("customer={}\nclient={}\nregion={}\n", a.customer, a.client_id, if a.japan { "japan" } else { "global" });
    if !a.site.is_empty() {
        t.push_str(&format!("site={}\n", a.site.replace('\n', " ")));
    }
    if !a.site_id.is_empty() {
        t.push_str(&format!("site_id={}\n", a.site_id.trim()));
    }
    if let Some(e) = a.expires {
        t.push_str(&format!("expires={}\n", e));
    }
    t
}

pub fn parse_account(text: &str) -> Option<Account> {
    let mut a = Account::default();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().to_string();
            match k.trim() {
                "customer" => a.customer = v,
                "client" => a.client_id = v,
                "region" => a.japan = v == "japan",
                "site" => a.site = v,
                "site_id" => a.site_id = v,
                "expires" => a.expires = v.parse().ok(),
                _ => {}
            }
        }
    }
    (!a.customer.is_empty() && !a.client_id.is_empty()).then_some(a)
}

fn account_file() -> Option<std::path::PathBuf> {
    crate::app::config_dir().map(|d| d.join("citrix.txt"))
}

pub fn load_account() -> Option<Account> {
    parse_account(&std::fs::read_to_string(account_file()?).ok()?)
}

pub fn save_account(a: Option<&Account>) {
    let Some(f) = account_file() else { return };
    match a {
        Some(a) => {
            if let Some(dir) = f.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(f, account_text(a));
        }
        None => {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// Why Citrix Cloud couldn't be read.
#[derive(Clone, Debug, PartialEq)]
pub enum Fault {
    /// It wouldn't give a token: the Customer ID, client ID or secret isn't right, or the secret
    /// has expired.
    Refused,
    /// Signed in, but not allowed to read this.
    NotAllowed(&'static str),
    /// The account has no DaaS site.
    NoSite,
    /// Citrix Cloud couldn't be reached (why).
    Unreachable(String),
    /// Anything else it said.
    Other(String),
}

impl Fault {
    pub fn text(&self) -> String {
        match self {
            Fault::Refused => "Citrix Cloud didn't accept this Customer ID, client ID and secret. Check them, and that the secret hasn't expired (Identity and Access Management → API Access → Service principals).".into(),
            Fault::NotAllowed(what) => format!("This access can't {}. In Citrix Cloud, give its service principal the DaaS role Read-only Administrator, with All scopes.", what),
            Fault::NoSite => "This Citrix Cloud account has no Citrix DaaS site.".into(),
            Fault::Unreachable(why) => format!("Couldn't reach Citrix Cloud: {}", why),
            Fault::Other(why) => format!("Citrix Cloud answered: {}", why),
        }
    }
}

/// What a check found.
#[derive(Clone, Debug, PartialEq)]
pub struct Checked {
    pub site: String,
    pub site_id: String,
    /// When the secret now in use expires (None: it couldn't be read).
    pub expires: Option<i64>,
    /// The new secret, when it was renewed (`save` was given it first).
    pub renewed: Option<String>,
    /// Something to know about the renewal, when it didn't go all the way.
    pub note: Option<String>,
}

/// A secret's dates, as Citrix Cloud has them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SecretDates {
    pub created: Option<i64>,
    pub expires: Option<i64>,
}

/// Whether a secret with these dates is to be renewed at `now`.
pub fn renewal_due(d: &SecretDates, now: i64) -> bool {
    let Some(exp) = d.expires else { return false };
    let before = match d.created {
        Some(c) if exp > c => RENEW_BEFORE.min((exp - c) / 2),
        _ => RENEW_BEFORE,
    };
    exp - now <= before
}

/// How long the renewed secret lasts: as long as the old one did (from a month to two years), or
/// Citrix Cloud's default.
pub fn next_life(d: &SecretDates) -> i64 {
    match (d.created, d.expires) {
        (Some(c), Some(e)) if e > c => (e - c).clamp(30 * DAY, 730 * DAY),
        _ => DEFAULT_LIFE,
    }
}

/// A time as Citrix Cloud takes it: "2027-06-05T00:00:00Z".
pub fn iso_time(t: i64) -> String {
    let (y, m, d) = crate::model::civil_from_days(t.div_euclid(DAY));
    let s = t.rem_euclid(DAY);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, s / 3600, s / 60 % 60, s % 60)
}

/// A JSON object's field, its name's case aside (Citrix's APIs write "Id" or "id").
fn field<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    v.as_object()?.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
}

fn text_field_of(v: &Value, name: &str) -> Option<String> {
    field(v, name).and_then(Value::as_str).map(str::to_string).filter(|s| !s.is_empty())
}

/// The DaaS site under `customer` in an answer of /cvad/manage/me: its id and name.
pub fn site_from_me(v: &Value, customer: &str) -> Option<(String, String)> {
    let customers = field(v, "Customers")?.as_array()?;
    let c = customers.iter().find(|c| text_field_of(c, "Id").map_or(false, |id| id.eq_ignore_ascii_case(customer))).or_else(|| customers.first())?;
    let site = field(c, "Sites")?.as_array()?.first()?;
    let id = text_field_of(site, "Id")?;
    let name = text_field_of(site, "Name").unwrap_or_else(|| id.clone());
    Some((id, name))
}

/// The primary secret's dates in a service principal's details (or in a list of them).
pub fn secret_dates(v: &Value) -> SecretDates {
    let sp = field(v, "items").and_then(|i| i.as_array()?.first()).unwrap_or(v);
    let primary = sp.as_object().and_then(|o| o.iter().find(|(k, x)| k.to_ascii_lowercase().starts_with("primary") && x.is_object()).map(|(_, x)| x));
    let date = |name: &str| primary.and_then(|p| text_field_of(p, name)).and_then(|t| parse_xen_time(&t));
    SecretDates { created: date("creationDate"), expires: date("expirationDate") }
}

/// Talks to Citrix Cloud for one customer.
pub struct Api {
    base: String,
    customer: String,
    agent: ureq::Agent,
}

impl Api {
    pub fn new(a: &Account) -> Result<Api, Fault> {
        Ok(Api::at(&format!("https://{}", a.host()), &a.customer, crate::conn::web_agent().map_err(Fault::Unreachable)?))
    }

    fn at(base: &str, customer: &str, agent: ureq::Agent) -> Api {
        Api { base: base.trim_end_matches('/').to_string(), customer: customer.trim().to_string(), agent }
    }

    /// An answer's JSON, or what went wrong (`what`: what a 403 stops).
    fn answer(r: Result<ureq::Response, ureq::Error>, what: &'static str) -> Result<Value, Fault> {
        match r {
            Ok(r) => {
                let text = r.into_string().map_err(|e| Fault::Unreachable(e.to_string()))?;
                Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
            }
            Err(ureq::Error::Status(401, _)) => Err(Fault::Refused),
            Err(ureq::Error::Status(403, _)) => Err(Fault::NotAllowed(what)),
            Err(ureq::Error::Status(code, r)) => {
                let status = r.status_text().to_string();
                let body = r.into_string().unwrap_or_default();
                let said = serde_json::from_str::<Value>(&body).ok().and_then(|v| ["message", "error_description", "detail", "error"].iter().find_map(|k| text_field_of(&v, k)));
                Err(Fault::Other(said.map_or_else(|| format!("HTTP {} {}", code, status), |s| format!("{} (HTTP {})", s, code))))
            }
            Err(e) => Err(Fault::Unreachable(match e.kind() {
                ureq::ErrorKind::Dns => "its name wasn't found. Check this computer's internet connection.".into(),
                ureq::ErrorKind::ConnectionFailed => "the connection failed. Check this computer's internet connection.".into(),
                _ => e.to_string(),
            })),
        }
    }

    /// A token for an hour, for this client ID and secret.
    pub fn token(&self, client_id: &str, secret: &str) -> Result<String, Fault> {
        let url = format!("{}/cctrustoauth2/{}/tokens/clients", self.base, self.customer);
        let r = self.agent.post(&url).set("Accept", "application/json").send_form(&[("grant_type", "client_credentials"), ("client_id", client_id.trim()), ("client_secret", secret.trim())]);
        let v = match r {
            // (a wrong Customer ID, client ID or secret is answered 400, 401 or 404)
            Err(ureq::Error::Status(400 | 401 | 403 | 404, _)) => return Err(Fault::Refused),
            r => Api::answer(r, "sign in")?,
        };
        text_field_of(&v, "access_token").ok_or_else(|| Fault::Other("no token in its answer".into()))
    }

    fn call(&self, method: &str, path: &str, token: &str, site: Option<&str>) -> ureq::Request {
        let mut req = self.agent.request(method, &format!("{}{}", self.base, path)).set("Accept", "application/json").set("Authorization", &format!("CwsAuth Bearer={}", token)).set("Citrix-CustomerId", &self.customer);
        if let Some(s) = site {
            req = req.set("Citrix-InstanceId", s);
        }
        req
    }

    /// The DaaS site: its id and name.
    pub fn site(&self, token: &str) -> Result<(String, String), Fault> {
        let v = Api::answer(self.call("GET", "/cvad/manage/me", token, None).call(), "read the Citrix DaaS site")?;
        site_from_me(&v, &self.customer).ok_or(Fault::NoSite)
    }

    /// Whether the site's machines can be read (the role the app needs).
    pub fn machines_readable(&self, token: &str, site: &str) -> Result<(), Fault> {
        Api::answer(self.call("GET", "/cvad/manage/Machines?limit=1", token, Some(site)).call(), "read the site's machines").map(|_| ())
    }

    /// The service principal's secret's dates.
    pub fn secret_dates(&self, token: &str, client_id: &str) -> Result<SecretDates, Fault> {
        let v = Api::answer(self.call("GET", &format!("/serviceprincipals/{}", client_id.trim()), token, None).call(), "read its own secret's expiry")?;
        Ok(secret_dates(&v))
    }

    /// A new secret, lasting until `expires`; the one in use becomes the secondary, still good
    /// until it's deleted or expires.
    pub fn rotate(&self, token: &str, client_id: &str, expires: i64) -> Result<(String, SecretDates), Fault> {
        let body = json!({ "expirationDate": iso_time(expires) }).to_string();
        let r = self.call("POST", &format!("/serviceprincipals/{}/$rotate", client_id.trim()), token, None).set("Content-Type", "application/json").send_string(&body);
        let v = Api::answer(r, "renew its own secret")?;
        let secret = text_field_of(&v, "secret").ok_or_else(|| Fault::Other("no new secret in its answer".into()))?;
        Ok((secret, secret_dates(&v)))
    }

    /// Deletes the secondary secret (the one before the last renewal).
    pub fn drop_secondary(&self, token: &str, client_id: &str) -> Result<(), Fault> {
        Api::answer(self.call("DELETE", &format!("/serviceprincipals/{}/secondarySecret", client_id.trim()), token, None).call(), "delete its old secret").map(|_| ())
    }
}

/// Signs in, finds the DaaS site, checks its machines can be read, and renews the secret when
/// it's due. A renewed secret goes to `save` (the keychain) at once, then it's tried, and only
/// once it works is the old one deleted. `wait`: between tries of a new secret (it can take
/// Citrix Cloud a moment).
pub fn check(api: &Api, client_id: &str, secret: &str, now: i64, wait: Duration, save: &dyn Fn(&str) -> Result<(), String>) -> Result<Checked, Fault> {
    let token = api.token(client_id, secret)?;
    let (site_id, site) = api.site(&token)?;
    api.machines_readable(&token, &site_id)?;
    let mut out = Checked { site, site_id, expires: None, renewed: None, note: None };
    let dates = match api.secret_dates(&token, client_id) {
        Ok(d) => d,
        Err(e) => {
            out.note = Some(format!("Couldn't read when the secret expires, so it can't be renewed by itself. ({})", e.text()));
            return Ok(out);
        }
    };
    out.expires = dates.expires;
    if dates.expires.is_none() {
        out.note = Some("Citrix Cloud didn't say when the secret expires, so it can't be renewed by itself.".into());
    }
    if !renewal_due(&dates, now) {
        return Ok(out);
    }
    let (new, new_dates) = match api.rotate(&token, client_id, now + next_life(&dates)) {
        Ok(x) => x,
        Err(e) => {
            out.note = Some(format!("The secret is due to be renewed, but that failed: {} It's tried again later.", e.text()));
            return Ok(out);
        }
    };
    out.expires = new_dates.expires.or(Some(now + next_life(&dates)));
    out.renewed = Some(new.clone());
    if let Err(e) = save(&new) {
        // the old secret is still good (as the secondary) until it expires: kept
        out.note = Some(format!("The secret was renewed, but the new one couldn't be saved in the keychain ({}). The old one still works until it expires.", e));
        return Ok(out);
    }
    for n in 0..4 {
        if n > 0 {
            std::thread::sleep(wait);
        }
        if let Ok(t) = api.token(client_id, &new) {
            if let Err(e) = api.drop_secondary(&t, client_id) {
                out.note = Some(format!("The secret was renewed, but the old one couldn't be deleted: {}", e.text()));
            }
            return Ok(out);
        }
    }
    out.note = Some("The secret was renewed, but Citrix Cloud doesn't take the new one yet; the old one is kept until it does.".into());
    Ok(out)
}

// ------------------------------------------------------------------ what the site has

/// A machine with Citrix's VDA on it, as the DaaS site has it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Vda {
    pub id: String,
    /// "DOMAIN\NAME", as Citrix shows it.
    pub name: String,
    pub dns: String,
    pub ip: String,
    /// Its hypervisor's id and name for it (a XenServer VM's UUID and name), when the site
    /// manages its power.
    pub hosted_id: String,
    pub hosted_name: String,
    pub group: String,
    pub catalog: String,
    /// "Registered", "Unregistered", "Initializing"…
    pub registration: String,
    /// "On", "Off", "Unmanaged"…
    pub power: String,
    /// "Available", "InUse", "Disconnected", "Off", "Unregistered", "Preparing"…
    pub summary: String,
    pub maintenance: bool,
    pub sessions: i64,
    pub agent: String,
    pub os: String,
    /// A multi-session machine's load (0–10000).
    pub load: Option<i64>,
    pub multi: bool,
    /// Why it last stopped being registered, and when.
    pub deregistered: String,
    pub deregistered_at: Option<i64>,
    pub fault: String,
}

impl Vda {
    pub fn registered(&self) -> bool {
        self.registration.eq_ignore_ascii_case("Registered")
    }

    /// Its power, as the site has it: on, off, or not known (a machine whose power the site
    /// doesn't manage).
    pub fn powered(&self) -> Option<bool> {
        match self.power.to_ascii_lowercase().as_str() {
            "on" | "resuming" => Some(true),
            "off" | "suspended" | "suspending" | "turningoff" => Some(false),
            _ if self.summary.eq_ignore_ascii_case("Off") => Some(false),
            _ => None,
        }
    }

    /// The machine's own name: "VDA01" of "AD\VDA01" or of "vda01.ad.example.net".
    pub fn short(&self) -> String {
        let n = self.name.rsplit('\\').next().unwrap_or("").trim();
        if !n.is_empty() {
            return n.to_string();
        }
        let d = self.dns.split('.').next().unwrap_or("").trim();
        if !d.is_empty() {
            return d.to_uppercase();
        }
        if !self.hosted_name.is_empty() {
            return self.hosted_name.clone();
        }
        self.id.clone()
    }

    /// How it stands, in a few words: "Registered", "Not registered: the VDA can't be
    /// contacted", "Off".
    pub fn state_text(&self) -> String {
        if self.registered() {
            return "Registered".into();
        }
        if self.registration.eq_ignore_ascii_case("Initializing") {
            return "Registering…".into();
        }
        if self.powered() == Some(false) {
            return "Off".into();
        }
        match reason_text(&self.deregistered) {
            Some(r) => format!("Not registered: {}", r),
            None => "Not registered".into(),
        }
    }
}

/// Why a VDA stopped being registered, in words (None: not said).
pub fn reason_text(r: &str) -> Option<String> {
    let known = match r {
        "" | "Unknown" => return None,
        "AgentShutdown" => "the VDA was shut down",
        "AgentSuspended" => "the machine was suspended",
        "AgentRequested" => "the VDA asked to",
        "AgentNotContactable" => "the VDA can't be contacted",
        "AgentAddressResolutionFailed" => "its address couldn't be resolved",
        "AgentWrongActiveDirectoryOU" => "it's in the wrong Active Directory OU",
        "ContactLost" => "contact with it was lost",
        "UnexpectedAgentShutdown" => "the VDA stopped unexpectedly",
        "PowerOff" => "it was turned off",
        "DesktopRestart" => "it restarted",
        "DesktopRemoved" => "it was removed from its Delivery Group",
        "IncompatibleVersion" => "its VDA's version isn't compatible",
        "NotLicensedForFeature" => "it isn't licensed for this",
        "SingleMultiSessionMismatch" => "its catalog's session type doesn't match the VDA's",
        _ => "",
    };
    if !known.is_empty() {
        return Some(known.into());
    }
    // "SessionPrepareFailure": "session prepare failure"
    let mut w = String::new();
    for (i, c) in r.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            w.push(' ');
        }
        w.push(c.to_ascii_lowercase());
    }
    Some(w)
}

/// A user's session on a VDA.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Session {
    pub id: String,
    /// Who: the user's display name, or account.
    pub user: String,
    pub account: String,
    /// Its machine: its id and name ("DOMAIN\NAME").
    pub machine_id: String,
    pub machine: String,
    /// "Active", "Disconnected", "Connected" (still connecting).
    pub state: String,
    /// "Desktop" or "Application", and the applications in use.
    pub kind: String,
    pub apps: Vec<String>,
    pub start: Option<i64>,
    /// When its state last changed (when it was disconnected, for one that is).
    pub since: Option<i64>,
    /// The device it's from: its name, and its address.
    pub client: String,
    pub client_ip: String,
    pub protocol: String,
}

impl Session {
    pub fn disconnected(&self) -> bool {
        self.state.eq_ignore_ascii_case("Disconnected")
    }

    /// The machine's own name ("VDA01" of "AD\VDA01").
    pub fn machine_short(&self) -> &str {
        self.machine.rsplit('\\').next().unwrap_or("")
    }
}

/// A Delivery Group: its machines' counts, as the site has them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub total: i64,
    pub available: i64,
    pub unregistered: i64,
    pub faulted: i64,
    pub disconnected: i64,
    pub sessions: i64,
    pub apps: i64,
    pub maintenance: bool,
    pub enabled: bool,
    pub broken: bool,
    pub multi: bool,
}

/// A Cloud Connector.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Connector {
    pub name: String,
    /// Its resource location's name (or id).
    pub location: String,
    /// "Connected", "Disconnected", "Unknown".
    pub status: String,
    pub version: String,
    pub last_contact: Option<i64>,
    pub maintenance: bool,
}

impl Connector {
    /// Whether it's in touch with Citrix Cloud (None: can't tell). One whose status isn't known
    /// counts as in touch when it was heard from in the last quarter of an hour.
    pub fn ok(&self, now: i64) -> Option<bool> {
        match self.status.to_ascii_lowercase().as_str() {
            "connected" | "ok" | "online" | "healthy" | "available" => Some(true),
            "disconnected" | "offline" | "unavailable" | "error" | "failed" | "down" => Some(false),
            _ => self.last_contact.map(|t| now - t < 15 * 60),
        }
    }
}

/// What was read of the DaaS site.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub at: i64,
    pub vdas: Vec<Vda>,
    /// What couldn't be read is said instead.
    pub sessions: Result<Vec<Session>, String>,
    pub groups: Result<Vec<Group>, String>,
    pub connectors: Result<Vec<Connector>, String>,
}

impl Snapshot {
    /// The sessions on a VDA.
    pub fn sessions_on<'a>(&'a self, vda: &'a Vda) -> impl Iterator<Item = &'a Session> + 'a {
        self.sessions.iter().flatten().filter(move |s| if s.machine_id.is_empty() { s.machine.eq_ignore_ascii_case(&vda.name) } else { s.machine_id == vda.id })
    }

    pub fn session_count(&self) -> usize {
        match &self.sessions {
            Ok(s) => s.len(),
            Err(_) => self.vdas.iter().map(|v| v.sessions.max(0) as usize).sum(),
        }
    }
}

/// A time as Citrix writes them ("2026-12-05T13:02:11.5714338Z", "…-03:00"), in seconds since
/// 1970 (UTC).
pub fn parse_time(t: &str) -> Option<i64> {
    let t = t.trim();
    let (_, time) = t.split_once('T')?;
    // an offset at its end, as "+03:00" or "-0300"
    let off = time.rfind(['+', '-']).and_then(|i| {
        let (sign, rest) = (if &time[i..=i] == "-" { -1 } else { 1 }, time[i + 1..].replace(':', ""));
        (rest.len() == 4 && rest.chars().all(|c| c.is_ascii_digit())).then(|| sign * (rest[..2].parse::<i64>().unwrap_or(0) * 3600 + rest[2..].parse::<i64>().unwrap_or(0) * 60))
    });
    let base = match time.rfind(['+', '-']).filter(|_| off.is_some()) {
        Some(i) => &t[..t.len() - (time.len() - i)],
        None => t,
    };
    parse_xen_time(base).map(|s| s - off.unwrap_or(0))
}

/// A field as words: a string, or a number or a flag written out (Citrix's enums are strings,
/// but older APIs give numbers).
fn word(v: &Value, name: &str) -> String {
    match field(v, name) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn number(v: &Value, name: &str) -> Option<i64> {
    field(v, name).and_then(|x| x.as_i64().or_else(|| x.as_str()?.trim().parse().ok()))
}

fn flag(v: &Value, name: &str) -> bool {
    field(v, name).and_then(Value::as_bool).unwrap_or(false)
}

/// A time, from its "Formatted…" field (RFC 3339) or the plain one.
fn time_of(v: &Value, name: &str) -> Option<i64> {
    text_field_of(v, &format!("Formatted{}", name)).or_else(|| text_field_of(v, name)).and_then(|t| parse_time(&t))
}

/// The name of an object it refers to ({"Id": …, "Name": …}).
fn ref_name(v: &Value, name: &str) -> String {
    field(v, name).and_then(|r| text_field_of(r, "Name")).unwrap_or_default()
}

pub fn vda_of(v: &Value) -> Vda {
    let hosting = field(v, "Hosting").cloned().unwrap_or(Value::Null);
    Vda {
        id: word(v, "Id"),
        name: word(v, "Name"),
        dns: word(v, "DnsName"),
        ip: word(v, "IPAddress"),
        hosted_id: word(&hosting, "HostedMachineId"),
        hosted_name: word(&hosting, "HostedMachineName"),
        group: ref_name(v, "DeliveryGroup"),
        catalog: ref_name(v, "MachineCatalog"),
        registration: word(v, "RegistrationState"),
        power: word(v, "PowerState"),
        summary: word(v, "SummaryState"),
        maintenance: flag(v, "InMaintenanceMode"),
        sessions: number(v, "SessionCount").unwrap_or(0),
        agent: word(v, "AgentVersion"),
        os: word(v, "OSType"),
        load: number(v, "LoadIndex"),
        multi: word(v, "SessionSupport").eq_ignore_ascii_case("MultiSession"),
        deregistered: word(v, "LastDeregistrationReason"),
        deregistered_at: time_of(v, "LastDeregistrationTime"),
        fault: word(v, "FaultState"),
    }
}

pub fn session_of(v: &Value) -> Session {
    let user = field(v, "User").cloned().unwrap_or(Value::Null);
    let machine = field(v, "Machine").cloned().unwrap_or(Value::Null);
    let client = field(v, "Client").cloned().unwrap_or(Value::Null);
    let account = text_field_of(&user, "SamName").or_else(|| text_field_of(&user, "PrincipalName")).or_else(|| text_field_of(v, "UntrustedUserName")).unwrap_or_default();
    Session {
        id: word(v, "Id"),
        user: text_field_of(&user, "DisplayName").unwrap_or_else(|| account.rsplit('\\').next().unwrap_or("").to_string()),
        account,
        machine_id: word(&machine, "Id"),
        machine: text_field_of(&machine, "Name").or_else(|| text_field_of(&machine, "DnsName")).unwrap_or_default(),
        state: word(v, "State"),
        kind: word(v, "SessionType"),
        apps: field(v, "ApplicationsInUse").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| text_field_of(x, "Name")).collect()).unwrap_or_default(),
        start: time_of(v, "StartTime"),
        since: time_of(v, "StateChangeTime"),
        client: word(&client, "Name"),
        client_ip: word(&client, "IPAddress"),
        protocol: field(v, "Connection").map(|c| word(c, "Protocol")).unwrap_or_default(),
    }
}

pub fn group_of(v: &Value) -> Group {
    Group {
        id: word(v, "Id"),
        name: word(v, "Name"),
        total: number(v, "TotalDesktops").unwrap_or(0),
        available: number(v, "DesktopsAvailable").unwrap_or(0),
        unregistered: number(v, "DesktopsUnregistered").unwrap_or(0),
        faulted: number(v, "DesktopsFaulted").unwrap_or(0),
        disconnected: number(v, "DesktopsDisconnected").unwrap_or(0),
        sessions: number(v, "SessionCount").unwrap_or(0),
        apps: number(v, "TotalApplications").unwrap_or(0),
        maintenance: flag(v, "InMaintenanceMode"),
        enabled: field(v, "Enabled").and_then(Value::as_bool).unwrap_or(true),
        broken: flag(v, "IsBroken"),
        multi: word(v, "SessionSupport").eq_ignore_ascii_case("MultiSession"),
    }
}

pub fn connector_of(v: &Value, places: &[(String, String)]) -> Connector {
    let location = word(v, "location");
    Connector {
        name: text_field_of(v, "fqdn").unwrap_or_else(|| word(v, "id")),
        location: places.iter().find(|(id, _)| id.eq_ignore_ascii_case(&location)).map(|(_, n)| n.clone()).unwrap_or(location),
        status: word(v, "status"),
        version: word(v, "currentVersion"),
        last_contact: text_field_of(v, "lastContactDate").and_then(|t| parse_time(&t)),
        maintenance: flag(v, "inMaintenance"),
    }
}

/// A token kept between reads (they last an hour): for which client ID, and when it was had.
#[derive(Clone)]
pub struct Token {
    pub client_id: String,
    pub token: String,
    pub at: std::time::Instant,
}

/// The most items a page of a DaaS list has, and the most pages read (a site of 20 000).
const PAGE: usize = 1000;
const PAGES: usize = 20;

impl Api {
    /// Every item of a DaaS list, page after page.
    fn all(&self, path: &str, token: &str, site: &str, what: &'static str) -> Result<Vec<Value>, Fault> {
        let mut items = vec![];
        let mut next: Option<String> = None;
        for _ in 0..PAGES {
            let mut req = self.call("GET", path, token, Some(site)).query("limit", &PAGE.to_string());
            if let Some(c) = &next {
                req = req.query("continuationToken", c);
            }
            let v = Api::answer(req.call(), what)?;
            match field(&v, "Items").and_then(Value::as_array) {
                Some(a) => items.extend(a.iter().cloned()),
                None => {
                    if let Value::Array(a) = v {
                        items.extend(a);
                    }
                    break;
                }
            }
            next = text_field_of(&v, "ContinuationToken");
            if next.is_none() {
                break;
            }
        }
        Ok(items)
    }

    /// The Cloud Connectors, their resource locations named (when those can be read).
    pub fn connectors(&self, token: &str) -> Result<Vec<Connector>, Fault> {
        let v = Api::answer(self.call("GET", "/connectors", token, None).call(), "read the Cloud Connectors")?;
        let places: Vec<(String, String)> = Api::answer(self.call("GET", "/resourcelocations", token, None).call(), "read the resource locations")
            .ok()
            .and_then(|v| {
                let list = field(&v, "items").cloned().unwrap_or(v);
                Some(list.as_array()?.iter().filter_map(|p| Some((text_field_of(p, "id")?, text_field_of(p, "name")?))).collect())
            })
            .unwrap_or_default();
        let list = field(&v, "items").cloned().unwrap_or(v);
        Ok(list.as_array().map(|a| a.iter().map(|c| connector_of(c, &places)).collect()).unwrap_or_default())
    }

    /// What the site has: its VDAs (or why they can't be read), its sessions, Delivery Groups and
    /// Cloud Connectors (each, or why not).
    pub fn snapshot(&self, token: &str, site: &str, now: i64) -> Result<Snapshot, Fault> {
        let vdas = self.all("/cvad/manage/Machines", token, site, "read the site's machines")?.iter().map(vda_of).collect();
        let sessions = self.all("/cvad/manage/Sessions", token, site, "read the site's sessions").map(|l| l.iter().map(session_of).collect());
        let groups = self.all("/cvad/manage/DeliveryGroups", token, site, "read the Delivery Groups").map(|l| l.iter().map(group_of).collect());
        let connectors = self.connectors(token);
        // a token that stopped working halfway: the whole read again, with a new one
        for r in [sessions.as_ref().err(), groups.as_ref().err(), connectors.as_ref().err()] {
            if r == Some(&Fault::Refused) {
                return Err(Fault::Refused);
            }
        }
        let mut groups: Result<Vec<Group>, String> = groups.map_err(|e| e.text());
        if let Ok(g) = groups.as_mut() {
            g.sort_by_key(|g| g.name.to_lowercase());
        }
        let connectors = connectors.map_err(|e| match e {
            Fault::NotAllowed(_) => "This access can't read the Cloud Connectors.".to_string(),
            e => e.text(),
        });
        Ok(Snapshot { at: now, vdas, sessions: sessions.map_err(|e| e.text()), groups, connectors })
    }
}

/// Reads the site, with the token kept in `cache` while it's good (50 minutes of its hour), or a
/// new one; one refused halfway is replaced once.
pub fn read(api: &Api, client_id: &str, secret: &str, site: &str, cache: &std::sync::Mutex<Option<Token>>, now: i64) -> Result<Snapshot, Fault> {
    let kept = cache.lock().ok().and_then(|c| c.clone()).filter(|t| t.client_id == client_id && t.at.elapsed() < Duration::from_secs(50 * 60));
    let fresh = || -> Result<String, Fault> {
        let token = api.token(client_id, secret)?;
        if let Ok(mut c) = cache.lock() {
            *c = Some(Token { client_id: client_id.to_string(), token: token.clone(), at: std::time::Instant::now() });
        }
        Ok(token)
    };
    let token = match kept {
        Some(t) => t.token,
        None => fresh()?,
    };
    match api.snapshot(&token, site, now) {
        Err(Fault::Refused) => api.snapshot(&fresh()?, site, now),
        r => r,
    }
}

/// The site as last read, kept by the app: read in the background every few minutes (every
/// minute while it's looked at), the token kept between reads.
#[derive(Default)]
pub struct Reading {
    pub data: Option<Snapshot>,
    pub reading: bool,
    pub read_at: Option<std::time::Instant>,
    /// Why the last read failed.
    pub error: Option<String>,
    pub token: std::sync::Arc<std::sync::Mutex<Option<Token>>>,
    /// When the Citrix Cloud page, or a VM's Citrix card, was last on the screen.
    pub watched: Option<std::time::Instant>,
    /// Each VDA's VM in the pools (as `data.vdas`), and when that was worked out (for which read).
    pub links: Vec<Option<VmRef>>,
    pub linked_at: Option<(i64, std::time::Instant)>,
}

/// A VM of the app's pools: its pool, reference and name, and whether it's running.
#[derive(Clone, Debug, PartialEq)]
pub struct VmRef {
    pub sid: u32,
    pub vm: String,
    pub name: String,
    pub running: bool,
}

impl Reading {
    /// A read is due: every minute while it's looked at (or was a moment ago), else every five.
    pub fn due(&self) -> bool {
        let looked = self.watched.map_or(false, |w| w.elapsed() < Duration::from_secs(5));
        let every = Duration::from_secs(if looked { 60 } else { 300 });
        !self.reading && self.read_at.map_or(true, |t| t.elapsed() >= every)
    }
}

/// What a VM is known by, to find its VDA: its UUID, name and addresses.
pub struct VmKey<'a> {
    pub uuid: &'a str,
    pub name: &'a str,
    pub ips: Vec<&'a str>,
}

/// A name as compared: lower case, letters and digits only ("Desktop 001" and "DESKTOP001" are
/// the same).
fn plain(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Each VDA's VM, by its place in `vms`: the one whose UUID the site's hypervisor connection
/// gives for it; else the only one with its hypervisor name; else the only one named as the
/// machine; else the only one with its address.
pub fn link(vdas: &[Vda], vms: &[VmKey]) -> Vec<Option<usize>> {
    use std::collections::HashMap;
    let mut by_uuid: HashMap<String, usize> = HashMap::new();
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_ip: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, v) in vms.iter().enumerate() {
        by_uuid.insert(v.uuid.to_ascii_lowercase(), i);
        by_name.entry(plain(v.name)).or_default().push(i);
        for ip in &v.ips {
            if !ip.trim().is_empty() {
                let l = by_ip.entry(ip.trim().to_string()).or_default();
                if !l.contains(&i) {
                    l.push(i);
                }
            }
        }
    }
    let only = |l: Option<&Vec<usize>>| l.filter(|l| l.len() == 1).map(|l| l[0]);
    vdas.iter()
        .map(|d| {
            let named = |n: &str| (!plain(n).is_empty()).then(|| only(by_name.get(&plain(n)))).flatten();
            (!d.hosted_id.is_empty()).then(|| by_uuid.get(&d.hosted_id.to_ascii_lowercase()).copied()).flatten()
                .or_else(|| named(&d.hosted_name))
                .or_else(|| named(d.name.rsplit('\\').next().unwrap_or("")))
                .or_else(|| named(d.dns.split('.').next().unwrap_or("")))
                .or_else(|| (!d.ip.is_empty()).then(|| only(by_ip.get(d.ip.trim()))).flatten())
        })
        .collect()
}

/// A demo site (SVM_DEMO_CITRIX): a VDA on each of `vms` (Windows ones, their UUIDs and names,
/// and whether each runs), in two Delivery Groups, some with sessions; one not registered though
/// it runs; two Cloud Connectors, one not heard from.
pub fn demo_snapshot(vms: &[(String, String, bool)], now: i64) -> Snapshot {
    let people = ["Ana Souza", "Bruno Lima", "Carla Dias", "Diego Rocha", "Elisa Prado", "Fábio Nunes"];
    let mut vdas = vec![];
    let mut sessions = vec![];
    let mut on = 0;
    for (i, (uuid, name, running)) in vms.iter().enumerate() {
        let host: String = name.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_uppercase();
        let group = if i % 3 == 2 { "Office Apps" } else { "Windows 11 Desktops" };
        // the second running one isn't registered: its VDA can't be contacted
        on += usize::from(*running);
        let trouble = *running && on == 2;
        let mut v = Vda {
            id: format!("vda-{}", i),
            name: format!("DEMO\\{}", host),
            dns: format!("{}.demo.local", host.to_lowercase()),
            hosted_id: uuid.clone(),
            hosted_name: name.clone(),
            group: group.into(),
            catalog: if group == "Office Apps" { "Office Apps (MCS)".into() } else { "Windows 11 (MCS)".into() },
            registration: if *running && !trouble { "Registered".into() } else { "Unregistered".into() },
            power: if *running { "On".into() } else { "Off".into() },
            summary: if *running && !trouble { "Available".into() } else if *running { "Unregistered".into() } else { "Off".into() },
            agent: "2411.0.0.1234".into(),
            os: "Windows 11".into(),
            multi: group == "Office Apps",
            ..Default::default()
        };
        if trouble {
            v.deregistered = "AgentNotContactable".into();
            v.deregistered_at = Some(now - 47 * 60);
        }
        if v.registered() && i % 2 == 0 {
            let who = people[(i / 2) % people.len()];
            let disc = i % 4 == 2;
            sessions.push(Session {
                id: format!("s-{}", i),
                user: who.into(),
                account: format!("DEMO\\{}", who.split(' ').next().unwrap_or("").to_lowercase()),
                machine_id: v.id.clone(),
                machine: v.name.clone(),
                state: if disc { "Disconnected".into() } else { "Active".into() },
                kind: if v.multi { "Application".into() } else { "Desktop".into() },
                apps: if v.multi { vec!["Microsoft Excel".into(), "Notepad".into()] } else { vec![] },
                start: Some(now - (40 + 35 * i as i64) * 60),
                since: Some(now - if disc { 12 * 60 } else { (40 + 35 * i as i64) * 60 }),
                client: format!("LAPTOP-{}", who.split(' ').nth(1).unwrap_or("").to_uppercase()),
                client_ip: format!("192.168.60.{}", 100 + i),
                protocol: "HDX".into(),
            });
            v.sessions = 1;
            v.summary = if disc { "Disconnected".into() } else { "InUse".into() };
        }
        vdas.push(v);
    }
    let group = |name: &str, multi: bool| {
        let mine: Vec<&Vda> = vdas.iter().filter(|v| v.group == name).collect();
        Group {
            id: name.to_lowercase().replace(' ', "-"),
            name: name.into(),
            total: mine.len() as i64,
            available: mine.iter().filter(|v| v.registered() && v.sessions == 0).count() as i64,
            unregistered: mine.iter().filter(|v| !v.registered() && v.powered() != Some(false)).count() as i64,
            sessions: mine.iter().map(|v| v.sessions).sum(),
            apps: if multi { 6 } else { 0 },
            enabled: true,
            multi,
            ..Default::default()
        }
    };
    let groups = vec![group("Office Apps", true), group("Windows 11 Desktops", false)];
    let connectors = vec![
        Connector { name: "cc01.demo.local".into(), location: "Home".into(), status: "Connected".into(), version: "7.42.0.123".into(), last_contact: Some(now - 40), maintenance: false },
        Connector { name: "cc02.demo.local".into(), location: "Home".into(), status: "Disconnected".into(), version: "7.42.0.123".into(), last_contact: Some(now - 3 * 3600), maintenance: false },
    ];
    Snapshot { at: now, vdas, sessions: Ok(sessions), groups: Ok(groups), connectors: Ok(connectors) }
}

/// The account in use and how it stands (the app's own state, beside Settings).
#[derive(Clone, Default)]
pub struct Link {
    pub account: Option<Account>,
    /// Its secret: from the keychain, or typed this session.
    pub secret: Option<String>,
    /// The keychain has been read (at startup).
    pub loaded: bool,
    pub checking: bool,
    pub checked_at: Option<std::time::Instant>,
    /// The last check: fine, or why not.
    pub state: Option<Result<(), String>>,
    /// Something to know about the secret's renewal.
    pub note: Option<String>,
}

impl Link {
    /// How it stands, for Settings: a colour and a line.
    pub fn status(&self, now: i64) -> (Standing, String) {
        let Some(a) = &self.account else { return (Standing::Unknown, String::new()) };
        if self.loaded && self.secret.is_none() {
            return (Standing::Bad, "The secret isn't in this computer's keychain: Change to type it again.".into());
        }
        match &self.state {
            _ if self.checking => (Standing::Unknown, "Connecting…".into()),
            None => (Standing::Unknown, "Not checked yet.".into()),
            Some(Err(e)) => (Standing::Bad, e.clone()),
            Some(Ok(())) => {
                if let Some(n) = &self.note {
                    return (Standing::Watch, n.clone());
                }
                match a.expires {
                    Some(e) if e <= now => (Standing::Bad, format!("The secret expired on {}.", fmt_date(e))),
                    Some(e) => (Standing::Good, format!("Connected. The secret expires on {} and is renewed by itself a month before.", fmt_date(e))),
                    None => (Standing::Good, "Connected.".into()),
                }
            }
        }
    }
}

pub enum SettingsAction {
    None,
    /// Open the Citrix Cloud dialog (to connect, or change the account).
    Open,
    /// Forget the account and its secret.
    Forget,
}

/// Settings' Citrix Cloud part: the site connected to and how it stands, or a way to connect.
pub fn settings_section(ui: &mut Ui, pal: &Pal, link: &Link, now: i64) -> SettingsAction {
    let mut action = SettingsAction::None;
    ui.label(egui::RichText::new("Citrix Cloud").font(FontId::new(14.0, FontFamily::Name("bold".into()))).color(pal.ink));
    ui.add_space(8.0);
    let link_label = |ui: &mut Ui, text: &str, tip: &str| ui.add(egui::Label::new(egui::RichText::new(text).size(13.0).color(pal.link)).sense(Sense::click())).on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
    match &link.account {
        None => {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Not connected").color(pal.ink));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if link_label(ui, "Connect  ›", "Connect to your Citrix DaaS site with an API access of your own, read-only") {
                        action = SettingsAction::Open;
                    }
                });
            });
            ui.add(egui::Label::new(egui::RichText::new("Read-only: to show each VM's Citrix VDA and sessions beside it.").size(12.5).color(pal.ink_soft)).wrap());
        }
        Some(a) => {
            let (st, text) = link.status(now);
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(12.0, 18.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 4.0, crate::pool_update::tone(pal, st));
                let name = if a.site.is_empty() { a.customer.as_str() } else { a.site.as_str() };
                ui.label(egui::RichText::new(name).color(pal.ink));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if flat_button(ui, "trash", "Forget", Some(pal.red), true, false, pal).on_hover_text("Delete this access's secret from the keychain, and stop connecting to Citrix Cloud").clicked() {
                        action = SettingsAction::Forget;
                    }
                    if link_label(ui, "Change  ›", "Customer ID, client ID, secret and region") {
                        action = SettingsAction::Open;
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.add_space(12.0 + ui.spacing().item_spacing.x);
                ui.add(egui::Label::new(egui::RichText::new(text).size(12.5).color(pal.ink_soft)).wrap());
            });
        }
    }
    action
}

pub enum DialogAction {
    None,
    Close,
    /// Connect with this account, and this secret (None: the one already kept).
    Connect(Account, Option<String>),
}

/// The Citrix Cloud dialog: the account's Customer ID, client ID, secret and region.
pub struct CitrixDialog {
    customer: String,
    client_id: String,
    secret: String,
    japan: bool,
    /// The secret already kept, for the same client ID, is used when none is typed.
    kept_for: Option<String>,
    /// How to get these, shown.
    pub help: bool,
    /// Connecting (the button waits).
    pub busy: bool,
    /// Why the last try failed.
    pub error: Option<String>,
    /// Opened from Settings (and back to it after): else from the Citrix Cloud page.
    pub from_settings: bool,
}

impl CitrixDialog {
    pub fn new(link: &Link) -> CitrixDialog {
        let a = link.account.clone().unwrap_or_default();
        let kept_for = link.secret.as_ref().map(|_| a.client_id.clone());
        CitrixDialog { help: false, customer: a.customer, client_id: a.client_id, secret: String::new(), japan: a.japan, kept_for, busy: false, error: None, from_settings: false }
    }

    /// The secret kept can stand in for one typed: same client ID, nothing typed.
    fn keeps_secret(&self) -> bool {
        self.secret.trim().is_empty() && self.kept_for.as_deref().map_or(false, |c| c.trim().eq_ignore_ascii_case(self.client_id.trim()))
    }

    /// What stops Connect, if anything.
    fn problem(&self) -> Option<&'static str> {
        let bad = |s: &str| s.trim().is_empty() || s.trim().contains(char::is_whitespace) || s.contains('/');
        if bad(&self.customer) {
            return Some("Type the Customer ID (at the top of Citrix Cloud's API Access page).");
        }
        if bad(&self.client_id) {
            return Some("Type the client ID of the service principal.");
        }
        if self.secret.trim().is_empty() && !self.keeps_secret() {
            return Some("Type the secret (it was shown once, when the service principal was made).");
        }
        None
    }

    pub fn ui(&mut self, ctx: &egui::Context, pal: &Pal) -> DialogAction {
        let mut action = DialogAction::None;
        if self.busy {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        dialog_window(ctx, "Citrix Cloud").id(egui::Id::new("citrix-dialog")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.add(egui::Label::new("Connect to your Citrix DaaS site with an API access of your own. It only reads: nothing in Citrix is changed.").wrap());
            let more = if self.help { "How to make one  ⌄" } else { "How to make one  ›" };
            if ui.add(egui::Label::new(egui::RichText::new(more).size(13.0).color(pal.link)).sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                self.help = !self.help;
            }
            if self.help {
                let steps = [
                    "In Citrix Cloud: Identity and Access Management → API Access → Service principals → Create service principal.",
                    "Custom access. Under DaaS, Read-only Administrator with All scopes; nothing else.",
                    "Download its client ID and secret, and copy them here. The Customer ID is at the top of the API Access page.",
                    "Make one for each computer: the app renews its secret by itself before it expires, and the old one stops working.",
                ];
                for (n, s) in steps.iter().enumerate() {
                    ui.horizontal_top(|ui| {
                        ui.label(egui::RichText::new(format!("{}.", n + 1)).size(12.5).color(pal.ink_soft));
                        ui.add(egui::Label::new(egui::RichText::new(*s).size(12.5).color(pal.ink_soft)).wrap());
                    });
                }
            }
            ui.add_space(4.0);
            let w = 92.0;
            ui.add_enabled_ui(!self.busy, |ui| {
                ui.horizontal(|ui| {
                    field_label(ui, "Customer ID:", w);
                    text_field(ui, pal, &mut self.customer, ui.available_width(), false);
                });
                ui.horizontal(|ui| {
                    field_label(ui, "Client ID:", w);
                    text_field(ui, pal, &mut self.client_id, ui.available_width(), false);
                });
                ui.horizontal(|ui| {
                    field_label(ui, "Secret:", w);
                    let r = text_field(ui, pal, &mut self.secret, ui.available_width(), true);
                    if self.secret.is_empty() && self.keeps_secret() {
                        ui.painter().text(r.rect.left_center() + vec2(8.0, 0.0), egui::Align2::LEFT_CENTER, "Kept in the keychain (type to replace)", FontId::proportional(13.0), pal.ink_faint);
                    }
                });
                ui.horizontal(|ui| {
                    field_label(ui, "Region:", w);
                    let mut chosen = usize::from(self.japan);
                    if crate::isolib::segmented(ui, pal, &["Worldwide", "Japan"], &mut chosen, 220.0) {
                        self.japan = chosen == 1;
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.add_space(w + ui.spacing().item_spacing.x);
                ui.add(egui::Label::new(egui::RichText::new("The secret is kept in this computer's keychain, never in the app's files.").size(12.0).color(pal.ink_soft)).wrap());
            });
            if let Some(e) = &self.error {
                ui.add(egui::Label::new(egui::RichText::new(e.as_str()).color(pal.red)).wrap());
            }
            ui.add_space(2.0);
            let problem = self.problem();
            dialog_buttons(ui, |ui| {
                let label = if self.busy { "Connecting…" } else { "Connect" };
                let can = !self.busy && problem.is_none();
                let resp = ui.add_enabled_ui(can, |ui| dialog_button(ui, pal, "check", label, Look::Primary, can));
                if resp.inner {
                    self.error = None;
                    let a = Account { customer: self.customer.trim().to_string(), client_id: self.client_id.trim().to_string(), japan: self.japan, site: String::new(), site_id: String::new(), expires: None };
                    let typed = (!self.secret.trim().is_empty()).then(|| self.secret.trim().to_string());
                    action = DialogAction::Connect(a, typed);
                }
                if let Some(p) = problem {
                    resp.response.on_disabled_hover_text(p);
                }
                if dialog_button(ui, pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    action = DialogAction::Close;
                }
            });
        });
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const NOW: i64 = 1_796_428_800; // 2026-12-05T00:00:00Z

    #[test]
    fn times_go_out_as_citrix_takes_them() {
        assert_eq!(iso_time(NOW), "2026-12-05T00:00:00Z");
        assert_eq!(iso_time(NOW + 182 * DAY + 3661), "2027-06-05T01:01:01Z");
        assert_eq!(parse_xen_time("2027-06-05T01:01:01Z"), Some(NOW + 182 * DAY + 3661));
        // with a fraction and an offset, as .NET writes them: the second is what counts
        assert_eq!(parse_xen_time("2027-06-05T01:01:01.1234567+00:00"), Some(NOW + 182 * DAY + 3661));
    }

    #[test]
    fn the_account_file_keeps_nothing_secret_and_reads_back() {
        let a = Account { customer: "abc123".into(), client_id: "11111111-2222".into(), japan: true, site: "Home site".into(), site_id: "8f1c-site".into(), expires: Some(NOW) };
        let t = account_text(&a);
        assert!(!t.to_lowercase().contains("secret"));
        assert_eq!(parse_account(&t), Some(a));
        assert_eq!(parse_account("customer=x\n"), None, "no client ID: no account");
    }

    #[test]
    fn a_secret_is_renewed_a_month_before_it_expires() {
        let six_months = SecretDates { created: Some(NOW - 150 * DAY), expires: Some(NOW + 32 * DAY) };
        assert!(!renewal_due(&six_months, NOW));
        assert!(renewal_due(&six_months, NOW + 2 * DAY));
        assert_eq!(next_life(&six_months), 182 * DAY, "the new one lasts as long as the old one did");
        // one that lasts a month is renewed halfway
        let month = SecretDates { created: Some(NOW - 10 * DAY), expires: Some(NOW + 20 * DAY) };
        assert!(!renewal_due(&month, NOW));
        assert!(renewal_due(&month, NOW + 6 * DAY));
        assert_eq!(next_life(&month), 30 * DAY);
        // dates not known: never renewed; renewed for Citrix's default
        assert!(!renewal_due(&SecretDates::default(), NOW));
        assert_eq!(next_life(&SecretDates { created: None, expires: Some(NOW) }), DEFAULT_LIFE);
        // already expired is due (though signing in will fail first)
        assert!(renewal_due(&SecretDates { created: None, expires: Some(NOW - DAY) }, NOW));
    }

    #[test]
    fn the_site_is_found_in_the_me_answer_whatever_the_case() {
        let v = json!({ "UserId": "x", "Customers": [
            { "Id": "other", "Sites": [{ "Id": "s0", "Name": "Not this" }] },
            { "Id": "ABC123", "Name": "João", "Sites": [{ "Id": "site-1", "Name": "Home" }] } ] });
        assert_eq!(site_from_me(&v, "abc123"), Some(("site-1".into(), "Home".into())));
        let lower = json!({ "customers": [{ "id": "abc123", "sites": [{ "id": "site-2" }] }] });
        assert_eq!(site_from_me(&lower, "abc123"), Some(("site-2".into(), "site-2".into())));
        assert_eq!(site_from_me(&json!({ "Customers": [{ "Id": "abc123", "Sites": [] }] }), "abc123"), None);
    }

    #[test]
    fn secret_dates_are_read_from_details_or_a_list() {
        let one = json!({ "clientId": "c", "primary": { "type": "primary", "creationDate": "2026-12-05T00:00:00Z", "expirationDate": "2027-06-05T00:00:00Z" } });
        assert_eq!(secret_dates(&one), SecretDates { created: Some(NOW), expires: Some(NOW + 182 * DAY) });
        let list = json!({ "items": [one], "continuationToken": null });
        assert_eq!(secret_dates(&list).expires, Some(NOW + 182 * DAY));
        assert_eq!(secret_dates(&json!({ "clientId": "c" })), SecretDates::default());
    }

    /// A pretend Citrix Cloud on 127.0.0.1: answers by path, and notes each request
    /// ("METHOD path" and, for a token, the secret used).
    struct Fake {
        base: String,
        seen: Arc<Mutex<Vec<String>>>,
    }

    fn fake(secret_ok: &'static [&'static str], expires: &'static str, forbid_machines: bool) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut first = String::new();
                r.read_line(&mut first).unwrap();
                let (mut len, mut auth) = (0usize, String::new());
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    let (k, v) = h.split_once(':').unwrap();
                    match k.to_ascii_lowercase().as_str() {
                        "content-length" => len = v.trim().parse().unwrap(),
                        "authorization" => auth = v.trim().to_string(),
                        _ => {}
                    }
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                let mut parts = first.split_whitespace();
                let (method, path) = (parts.next().unwrap().to_string(), parts.next().unwrap().to_string());
                let (code, answer) = if path.contains("/tokens/clients") {
                    let secret = body.split('&').find_map(|kv| kv.strip_prefix("client_secret=")).unwrap_or("").to_string();
                    log.lock().unwrap().push(format!("token {}", secret));
                    if secret_ok.contains(&secret.as_str()) {
                        (200, json!({ "token_type": "bearer", "access_token": format!("t-{}", secret), "expires_in": "3600" }))
                    } else {
                        (401, json!({ "error": "invalid_client" }))
                    }
                } else if auth.ends_with("=stale") {
                    // a token that's no longer good
                    log.lock().unwrap().push(format!("{} {} [{}]", method, path, auth));
                    (401, json!({}))
                } else {
                    log.lock().unwrap().push(format!("{} {} [{}]", method, path, auth));
                    match (method.as_str(), path.as_str()) {
                        ("GET", "/cvad/manage/me") => (200, json!({ "Customers": [{ "Id": "cust", "Sites": [{ "Id": "site-1", "Name": "Home" }] }] })),
                        ("GET", p) if p.starts_with("/cvad/manage/Machines") => {
                            if forbid_machines {
                                (403, json!({}))
                            } else if p.contains("continuationToken=p2") {
                                // the second page
                                (200, json!({ "Items": [{ "Id": "m2", "Name": "DEMO\\VDA02", "DnsName": "vda02.demo.local", "IPAddress": "10.0.0.12", "RegistrationState": "Unregistered", "PowerState": "On", "SummaryState": "Unregistered", "LastDeregistrationReason": "AgentNotContactable", "FormattedLastDeregistrationTime": "2026-12-04T21:00:00-03:00", "DeliveryGroup": { "Id": "g1", "Name": "Desktops" } }], "ContinuationToken": null }))
                            } else {
                                (200, json!({ "Items": [{ "Id": "m1", "Name": "DEMO\\VDA01", "DnsName": "vda01.demo.local", "IPAddress": "10.0.0.11", "Hosting": { "HostedMachineId": "5F0E2C1A-UUID-1", "HostedMachineName": "vda01" }, "DeliveryGroup": { "Id": "g1", "Name": "Desktops" }, "MachineCatalog": { "Name": "Win 11 (MCS)" }, "RegistrationState": "Registered", "PowerState": "On", "SummaryState": "InUse", "InMaintenanceMode": false, "SessionCount": 1, "AgentVersion": "2411.0.0.1", "SessionSupport": "SingleSession" }], "ContinuationToken": "p2" }))
                            }
                        }
                        ("GET", p) if p.starts_with("/cvad/manage/Sessions") => (200, json!({ "Items": [{ "Id": "s1", "User": { "DisplayName": "Ana Souza", "SamName": "DEMO\\ana" }, "Machine": { "Id": "m1", "Name": "DEMO\\VDA01" }, "State": "Active", "SessionType": "Desktop", "FormattedStartTime": "2026-12-05T00:00:00Z", "StartTime": "12/05/2026 00:00:00", "Client": { "Name": "LAPTOP-ANA", "IPAddress": "192.168.0.5" }, "Connection": { "Protocol": "HDX" }, "ApplicationsInUse": [] }] })),
                        ("GET", p) if p.starts_with("/cvad/manage/DeliveryGroups") => (200, json!({ "Items": [{ "Id": "g1", "Name": "Desktops", "TotalDesktops": 2, "DesktopsAvailable": 0, "DesktopsUnregistered": 1, "SessionCount": 1, "InMaintenanceMode": false, "Enabled": true, "IsBroken": false, "SessionSupport": "SingleSession" }] })),
                        ("GET", "/connectors") if auth.ends_with("=t-noconn") => (403, json!({})),
                        ("GET", "/connectors") => (200, json!([{ "id": "c1", "fqdn": "cc01.demo.local", "location": "loc-1", "status": "Connected", "currentVersion": "7.42.0.123", "lastContactDate": "2026-12-05T00:00:00.5714338Z", "inMaintenance": false }])),
                        ("GET", "/resourcelocations") => (200, json!({ "items": [{ "id": "loc-1", "name": "Home" }] })),
                        ("GET", "/serviceprincipals/client-1") => (200, json!({ "clientId": "client-1", "primary": { "creationDate": "2026-06-08T00:00:00Z", "expirationDate": expires } })),
                        ("POST", "/serviceprincipals/client-1/$rotate") => {
                            assert!(body.contains("expirationDate"), "{}", body);
                            (200, json!({ "secret": "new", "primary": { "creationDate": "2026-12-05T00:00:00Z", "expirationDate": "2027-06-05T00:00:00Z" }, "secondary": { "expirationDate": expires } }))
                        }
                        ("DELETE", "/serviceprincipals/client-1/secondarySecret") => (200, json!(true)),
                        _ => (404, json!({ "message": "no such thing" })),
                    }
                };
                let text = answer.to_string();
                let _ = write!(s, "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", code, text.len(), text);
            }
        });
        Fake { base, seen }
    }

    fn api(f: &Fake) -> Api {
        Api::at(&f.base, "cust", ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).build())
    }

    #[test]
    fn a_check_far_from_expiry_only_reads() {
        let f = fake(&["old"], "2027-06-05T00:00:00Z", false);
        let saved = Mutex::new(vec![]);
        let c = check(&api(&f), "client-1", "old", NOW, Duration::ZERO, &|s| Ok(saved.lock().unwrap().push(s.to_string()))).unwrap();
        assert_eq!((c.site.as_str(), c.site_id.as_str()), ("Home", "site-1"));
        assert_eq!(c.expires, Some(NOW + 182 * DAY));
        assert_eq!((c.renewed, c.note), (None, None));
        assert!(saved.lock().unwrap().is_empty());
        let seen = f.seen.lock().unwrap();
        assert!(seen.iter().any(|s| s.starts_with("GET /cvad/manage/me [CwsAuth Bearer=t-old]")), "{:?}", seen);
        assert!(!seen.iter().any(|s| s.contains("$rotate") || s.starts_with("DELETE")), "{:?}", seen);
    }

    #[test]
    fn a_secret_near_expiry_is_renewed_saved_tried_then_the_old_one_deleted() {
        // expires 10 days from now: due
        let f = fake(&["old", "new"], "2026-12-15T00:00:00Z", false);
        let saved = Mutex::new(vec![]);
        let c = check(&api(&f), "client-1", "old", NOW, Duration::ZERO, &|s| Ok(saved.lock().unwrap().push(s.to_string()))).unwrap();
        assert_eq!(c.renewed.as_deref(), Some("new"));
        assert_eq!(c.expires, Some(NOW + 182 * DAY));
        assert_eq!(c.note, None);
        assert_eq!(*saved.lock().unwrap(), vec!["new".to_string()]);
        let seen = f.seen.lock().unwrap().clone();
        let at = |what: &str| seen.iter().position(|s| s.starts_with(what)).unwrap_or_else(|| panic!("no {} in {:?}", what, seen));
        // renewed with the old token, the new secret tried, then the old one deleted with the new token
        assert!(at("POST /serviceprincipals/client-1/$rotate [CwsAuth Bearer=t-old]") < at("token new"));
        assert!(at("token new") < at("DELETE /serviceprincipals/client-1/secondarySecret [CwsAuth Bearer=t-new]"));
    }

    #[test]
    fn a_renewed_secret_that_cant_be_saved_keeps_the_old_one() {
        let f = fake(&["old", "new"], "2026-12-15T00:00:00Z", false);
        let c = check(&api(&f), "client-1", "old", NOW, Duration::ZERO, &|_| Err("no keychain".into())).unwrap();
        assert_eq!(c.renewed.as_deref(), Some("new"));
        assert!(c.note.as_deref().unwrap().contains("old one still works"), "{:?}", c.note);
        assert!(!f.seen.lock().unwrap().iter().any(|s| s.starts_with("DELETE")), "the old secret must stay");
    }

    #[test]
    fn a_new_secret_not_taken_yet_keeps_the_old_one() {
        // Citrix Cloud gives "new" but won't take it
        let f = fake(&["old"], "2026-12-15T00:00:00Z", false);
        let c = check(&api(&f), "client-1", "old", NOW, Duration::ZERO, &|_| Ok(())).unwrap();
        assert!(c.note.as_deref().unwrap().contains("old one is kept"), "{:?}", c.note);
        assert!(!f.seen.lock().unwrap().iter().any(|s| s.starts_with("DELETE")));
    }

    #[test]
    fn wrong_secrets_and_missing_roles_are_said_plainly() {
        let f = fake(&["old"], "2027-06-05T00:00:00Z", true);
        assert_eq!(check(&api(&f), "client-1", "typo", NOW, Duration::ZERO, &|_| Ok(())), Err(Fault::Refused));
        let e = check(&api(&f), "client-1", "old", NOW, Duration::ZERO, &|_| Ok(())).unwrap_err();
        assert_eq!(e, Fault::NotAllowed("read the site's machines"));
        assert!(e.text().contains("Read-only Administrator"));
    }

    #[test]
    fn the_site_is_read_page_by_page_with_its_sessions_groups_and_connectors() {
        let f = fake(&["old"], "2027-06-05T00:00:00Z", false);
        let cache = Mutex::new(None);
        let d = read(&api(&f), "client-1", "old", "site-1", &cache, NOW).unwrap();
        assert_eq!(d.vdas.len(), 2, "both pages");
        let (a, b) = (&d.vdas[0], &d.vdas[1]);
        assert_eq!((a.short().as_str(), a.hosted_id.as_str(), a.group.as_str(), a.catalog.as_str()), ("VDA01", "5F0E2C1A-UUID-1", "Desktops", "Win 11 (MCS)"));
        assert!(a.registered() && a.powered() == Some(true) && a.sessions == 1 && !a.multi);
        assert_eq!(b.state_text(), "Not registered: the VDA can't be contacted");
        assert_eq!(b.deregistered_at, Some(NOW), "21:00 at -03:00 is midnight UTC");
        let s = &d.sessions.as_ref().unwrap()[0];
        assert_eq!((s.user.as_str(), s.account.as_str(), s.machine_id.as_str(), s.client.as_str(), s.protocol.as_str()), ("Ana Souza", "DEMO\\ana", "m1", "LAPTOP-ANA", "HDX"));
        assert_eq!(s.start, Some(NOW));
        assert_eq!(d.sessions_on(a).count(), 1);
        assert_eq!(d.sessions_on(b).count(), 0);
        let g = &d.groups.as_ref().unwrap()[0];
        assert_eq!((g.name.as_str(), g.total, g.unregistered, g.enabled), ("Desktops", 2, 1, true));
        let c = &d.connectors.as_ref().unwrap()[0];
        assert_eq!((c.name.as_str(), c.location.as_str(), c.version.as_str()), ("cc01.demo.local", "Home", "7.42.0.123"));
        assert_eq!(c.ok(NOW + 60), Some(true));
        let seen = f.seen.lock().unwrap();
        assert!(seen.iter().any(|x| x.starts_with("GET /cvad/manage/Machines?limit=1000&continuationToken=p2 [CwsAuth Bearer=t-old]")), "{:?}", seen);
        assert!(seen.iter().any(|x| x.starts_with("GET /connectors [CwsAuth Bearer=t-old]")), "{:?}", seen);
    }

    #[test]
    fn a_kept_token_is_used_and_one_refused_is_replaced() {
        let f = fake(&["old"], "2027-06-05T00:00:00Z", false);
        let cache = Mutex::new(None);
        read(&api(&f), "client-1", "old", "site-1", &cache, NOW).unwrap();
        read(&api(&f), "client-1", "old", "site-1", &cache, NOW).unwrap();
        let tokens = |f: &Fake| f.seen.lock().unwrap().iter().filter(|x| x.starts_with("token ")).count();
        assert_eq!(tokens(&f), 1, "the hour's token is kept");
        // another client ID's token isn't used
        read(&api(&f), "client-2", "old", "site-1", &cache, NOW).unwrap();
        assert_eq!(tokens(&f), 2);
        // one Citrix Cloud no longer takes: a new one, and the read again
        cache.lock().unwrap().as_mut().unwrap().token = "stale".into();
        let d = read(&api(&f), "client-2", "old", "site-1", &cache, NOW).unwrap();
        assert_eq!(d.vdas.len(), 2);
        assert_eq!(tokens(&f), 3);
        assert_eq!(cache.lock().unwrap().as_ref().unwrap().token, "t-old");
    }

    #[test]
    fn what_cant_be_read_is_said_and_the_rest_shown() {
        let f = fake(&["noconn"], "2027-06-05T00:00:00Z", false);
        let d = read(&api(&f), "client-1", "noconn", "site-1", &Mutex::new(None), NOW).unwrap();
        assert_eq!(d.vdas.len(), 2);
        assert_eq!(d.connectors, Err("This access can't read the Cloud Connectors.".into()));
        // without the machines, nothing
        let f = fake(&["old"], "2027-06-05T00:00:00Z", true);
        assert_eq!(read(&api(&f), "client-1", "old", "site-1", &Mutex::new(None), NOW), Err(Fault::NotAllowed("read the site's machines")));
        assert_eq!(read(&api(&f), "client-1", "typo", "site-1", &Mutex::new(None), NOW), Err(Fault::Refused));
    }

    #[test]
    fn times_with_offsets_are_read_in_utc() {
        assert_eq!(parse_time("2026-12-05T00:00:00Z"), Some(NOW));
        assert_eq!(parse_time("2026-12-05T00:00:00.5714338Z"), Some(NOW));
        assert_eq!(parse_time("2026-12-04T21:00:00-03:00"), Some(NOW));
        assert_eq!(parse_time("2026-12-05T01:30:00+01:30"), Some(NOW));
        assert_eq!(parse_time("2026-12-05T00:00:00"), Some(NOW));
        assert_eq!(parse_time("12/05/2026 00:00:00"), None);
    }

    #[test]
    fn each_vda_finds_its_vm() {
        let vda = |name: &str, dns: &str, id: &str, hosted: &str, ip: &str| Vda { name: name.into(), dns: dns.into(), hosted_id: id.into(), hosted_name: hosted.into(), ip: ip.into(), ..Default::default() };
        let vms = [
            VmKey { uuid: "5f0e2c1a-uuid-1", name: "Win11 Pool 01", ips: vec![] },
            VmKey { uuid: "u-2", name: "VDA02", ips: vec!["10.0.0.12"] },
            VmKey { uuid: "u-3", name: "Desktop 003", ips: vec!["10.0.0.13"] },
            VmKey { uuid: "u-4", name: "Twin", ips: vec!["10.0.0.14"] },
            VmKey { uuid: "u-5", name: "twin", ips: vec!["10.0.0.14"] },
        ];
        let vdas = [
            // by its UUID (case aside), whatever its names
            vda("DEMO\\VDA01", "vda01.demo.local", "5F0E2C1A-UUID-1", "something else", ""),
            // by its machine name
            vda("DEMO\\VDA02", "", "", "", ""),
            // by its DNS name, spaces and case aside
            vda("", "desktop003.demo.local", "", "", ""),
            // two VMs share the name and the address: neither
            vda("DEMO\\TWIN", "", "", "", "10.0.0.14"),
            // by its address alone
            vda("DEMO\\OTHER", "", "", "", "10.0.0.13"),
            // nothing here
            vda("DEMO\\AZURE01", "azure01.demo.local", "/subscriptions/x/vm", "azure01", "172.16.0.4"),
        ];
        assert_eq!(link(&vdas, &vms), vec![Some(0), Some(1), Some(2), None, Some(2), None]);
    }

    #[test]
    fn deregistration_reasons_read_as_words() {
        assert_eq!(reason_text("AgentNotContactable").as_deref(), Some("the VDA can't be contacted"));
        assert_eq!(reason_text("SessionPrepareFailure").as_deref(), Some("session prepare failure"));
        assert_eq!(reason_text("Unknown"), None);
        let off = Vda { registration: "Unregistered".into(), power: "Off".into(), deregistered: "PowerOff".into(), ..Default::default() };
        assert_eq!(off.state_text(), "Off");
        assert_eq!(Vda { name: "AD\\VDA9".into(), ..Default::default() }.short(), "VDA9");
        assert_eq!(Vda { dns: "vda9.ad.local".into(), ..Default::default() }.short(), "VDA9");
    }

    #[test]
    fn the_demo_site_links_to_the_demo_vms() {
        let vms: Vec<(String, String, bool)> = (1..=5).map(|i| (format!("u-{}", i), format!("Desktop {:03}", i), i != 4)).collect();
        let d = demo_snapshot(&vms, NOW);
        assert_eq!(d.vdas.len(), 5);
        let keys: Vec<VmKey> = vms.iter().map(|(u, n, _)| VmKey { uuid: u, name: n, ips: vec![] }).collect();
        assert!(link(&d.vdas, &keys).iter().enumerate().all(|(i, l)| *l == Some(i)));
        assert_eq!(d.vdas.iter().filter(|v| !v.registered() && v.powered() == Some(true)).count(), 1, "one on and not registered");
        assert!(d.connectors.as_ref().unwrap().iter().any(|c| c.ok(NOW) == Some(false)));
    }

    #[test]
    fn the_dialog_asks_for_what_is_missing_and_can_keep_the_secret() {
        let mut link = Link { account: Some(Account { customer: "cust".into(), client_id: "client-1".into(), ..Default::default() }), secret: Some("kept".into()), ..Default::default() };
        let mut d = CitrixDialog::new(&link);
        assert_eq!(d.problem(), None, "the kept secret stands in");
        d.client_id = "client-2".into();
        assert!(d.problem().unwrap().contains("secret"), "another client ID needs its own secret");
        d.secret = "typed".into();
        assert_eq!(d.problem(), None);
        d.customer = "has space".into();
        assert!(d.problem().unwrap().contains("Customer ID"));
        link.account = None;
        link.secret = None;
        let d = CitrixDialog::new(&link);
        assert!(!d.help, "how to make one starts folded");
        assert!(d.problem().is_some());
    }

    #[test]
    fn settings_says_how_it_stands() {
        let mut link = Link { account: Some(Account { customer: "c".into(), client_id: "x".into(), expires: Some(NOW + 100 * DAY), ..Default::default() }), loaded: true, ..Default::default() };
        assert_eq!(link.status(NOW).0, Standing::Bad, "no secret in the keychain");
        link.secret = Some("s".into());
        link.state = Some(Ok(()));
        let (st, text) = link.status(NOW);
        assert_eq!(st, Standing::Good);
        assert!(text.contains("15 Mar 2027"), "{}", text);
        link.note = Some("Couldn't read when the secret expires".into());
        assert_eq!(link.status(NOW).0, Standing::Watch);
        link.state = Some(Err("Couldn't reach Citrix Cloud".into()));
        assert_eq!(link.status(NOW), (Standing::Bad, "Couldn't reach Citrix Cloud".into()));
    }
}
