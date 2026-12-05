//! Citrix Cloud: the account this computer reads a Citrix DaaS site with. This is the first part
//! of the Citrix page (the connection, kept safe); what it reads comes next.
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
//! their secrets) and the Citrix DaaS REST APIs (/cvad/manage).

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
    /// The DaaS site's name, when last connected.
    pub site: String,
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
}

impl CitrixDialog {
    pub fn new(link: &Link) -> CitrixDialog {
        let a = link.account.clone().unwrap_or_default();
        let kept_for = link.secret.as_ref().map(|_| a.client_id.clone());
        CitrixDialog { help: false, customer: a.customer, client_id: a.client_id, secret: String::new(), japan: a.japan, kept_for, busy: false, error: None }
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
                    let a = Account { customer: self.customer.trim().to_string(), client_id: self.client_id.trim().to_string(), japan: self.japan, site: String::new(), expires: None };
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
        let a = Account { customer: "abc123".into(), client_id: "11111111-2222".into(), japan: true, site: "Home site".into(), expires: Some(NOW) };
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
                } else {
                    log.lock().unwrap().push(format!("{} {} [{}]", method, path, auth));
                    match (method.as_str(), path.as_str()) {
                        ("GET", "/cvad/manage/me") => (200, json!({ "Customers": [{ "Id": "cust", "Sites": [{ "Id": "site-1", "Name": "Home" }] }] })),
                        ("GET", p) if p.starts_with("/cvad/manage/Machines") => {
                            if forbid_machines {
                                (403, json!({}))
                            } else {
                                (200, json!({ "Items": [] }))
                            }
                        }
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
