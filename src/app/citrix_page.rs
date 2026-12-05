//! The Citrix Cloud page (the toolbar's Citrix Cloud): the Citrix DaaS site this computer reads
//! (citrix.rs), every few minutes. A headline first (how many VDAs are registered, how many
//! sessions), what needs attention, then the Delivery Groups (each unfolds to its machines, each
//! with its VM here a click away), the sessions, and the Cloud Connectors. Not connected, it
//! offers to connect. A VM with a VDA has a Citrix card on its Overview (`vm_card`).

use super::overview::{fit, panel, section};
use super::*;
use crate::citrix::{reason_text, Connector, Session, Snapshot, Vda, VmKey, VmRef};

/// Something that needs attention, and the VM it's about (a click opens it).
pub(super) struct Problem {
    pub text: String,
    pub vm: Option<(u32, String)>,
}

/// What a VM's Citrix card shows: its VDA and its sessions.
pub(super) struct VmCitrix {
    pub vda: Vda,
    pub sessions: Vec<Session>,
    pub running: bool,
}

/// Rows shown of a long list before "Show all".
const SHORT_LIST: usize = 10;
/// Machines shown under a Delivery Group at most.
const MOST_MACHINES: usize = 300;

/// A VDA that should be registered and isn't: on (or its VM running, when the site doesn't
/// manage its power), not registered, not on its way to it.
fn trouble(v: &Vda, vm: Option<&VmRef>) -> bool {
    !v.registered() && !v.registration.eq_ignore_ascii_case("Initializing") && v.powered().unwrap_or_else(|| vm.map_or(false, |m| m.running))
}

/// VDAs registered, VDAs not off (all that could be), and VDAs off.
fn counts(d: &Snapshot) -> (usize, usize, usize) {
    let off = d.vdas.iter().filter(|v| !v.registered() && v.powered() == Some(false)).count();
    (d.vdas.iter().filter(|v| v.registered()).count(), d.vdas.len() - off, off)
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", n, if n == 1 { one } else { many })
}

/// The page's headline: "11 of 12 VDAs registered · 7 sessions".
fn headline(d: &Snapshot) -> String {
    if d.vdas.is_empty() {
        return "No VDAs in this site yet".into();
    }
    let (reg, on, _) = counts(d);
    format!("{} of {} registered  ·  {}", reg, plural(on, "VDA", "VDAs"), plural(d.session_count(), "session", "sessions"))
}

/// A while, short: "40 min", "2 h 5 min", "3 days".
fn span(s: i64) -> String {
    let s = s.max(0);
    match s {
        s if s < 3600 => format!("{} min", (s / 60).max(1)),
        s if s < 86_400 => match (s / 3600, s / 60 % 60) {
            (h, 0) => format!("{} h", h),
            (h, m) => format!("{} h {} min", h, m),
        },
        s => plural((s / 86_400) as usize, "day", "days"),
    }
}

/// How a session stands, in a few words: "Active · 2 h 5 min", "Disconnected 12 min ago".
fn session_state(s: &Session, now: i64) -> String {
    let st = s.state.to_ascii_lowercase();
    match st.as_str() {
        "disconnected" => match s.since {
            Some(t) => format!("Disconnected {} ago", span(now - t)),
            None => "Disconnected".into(),
        },
        "connected" => "Connecting".into(),
        _ => match s.start {
            Some(t) => format!("Active · {}", span(now - t)),
            None => "Active".into(),
        },
    }
}

/// A VDA's state in a word or two: "Registered", "Not registered", "Off", "Registering…".
fn state_word(v: &Vda) -> &'static str {
    if v.registered() {
        "Registered"
    } else if v.registration.eq_ignore_ascii_case("Initializing") {
        "Registering…"
    } else if v.powered() == Some(false) {
        "Off"
    } else {
        "Not registered"
    }
}

fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// A row: a dot or a glyph at its start, its label (and something soft after it), its value at
/// the right (cut short to fit, all of it under the mouse), and a fold or a chevron at its end.
struct Line<'a> {
    indent: f32,
    dot: Option<Color32>,
    glyph: Option<(&'a str, Color32)>,
    label: &'a str,
    aside: Option<(&'a str, Color32)>,
    value: &'a str,
    value_col: Color32,
    /// Some: it folds (open or not); else a click does something when `click`.
    fold: Option<bool>,
    click: bool,
    tip: Option<String>,
    last: bool,
}

impl<'a> Line<'a> {
    fn new(pal: &Pal, label: &'a str, value: &'a str) -> Line<'a> {
        Line { indent: 0.0, dot: None, glyph: None, label, aside: None, value, value_col: pal.ink_soft, fold: None, click: false, tip: None, last: false }
    }
}

fn line(ui: &mut Ui, pal: &Pal, l: Line) -> egui::Response {
    let active = l.click || l.fold.is_some();
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), if active { Sense::click() } else { Sense::hover() });
    let p = ui.painter().clone();
    if active && resp.hovered() {
        p.rect_filled(r.shrink2(vec2(5.0, 2.0)), Rounding::same(8.0), pal.hover);
    }
    let cy = r.center().y;
    let mut x = r.min.x + 16.0 + l.indent;
    if let Some(c) = l.dot {
        p.circle_filled(pos2(x + 6.0, cy), 4.5, c);
        x += 24.0;
    }
    if let Some((g, c)) = l.glyph {
        paint_glyph(&p, Rect::from_min_size(pos2(x, cy - 8.0), vec2(16.0, 16.0)), g, c);
        x += 28.0;
    }
    let mut right = r.max.x - 16.0;
    match l.fold {
        Some(open) => {
            let c = pos2(right - 3.0, cy);
            let pts = if open { vec![c + vec2(-5.0, -2.5), c + vec2(0.0, 2.5), c + vec2(5.0, -2.5)] } else { vec![c + vec2(-3.0, -5.0), c + vec2(2.0, 0.0), c + vec2(-3.0, 5.0)] };
            p.add(egui::Shape::line(pts, Stroke::new(1.5_f32, pal.ink_faint)));
            right -= 22.0;
        }
        None if l.click => {
            let c = pos2(right - 3.0, cy);
            p.add(egui::Shape::line(vec![c + vec2(-3.0, -5.0), c + vec2(2.0, 0.0), c + vec2(-3.0, 5.0)], Stroke::new(1.5_f32, pal.ink_faint)));
            right -= 20.0;
        }
        None => {}
    }
    // the label first (up to about half the row), the value what's left, the aside what's left
    // between them
    let natural = p.layout_no_wrap(l.label.to_string(), FontId::proportional(14.0), pal.ink).size().x;
    let room = (right - x - natural - 24.0).max((right - x) * 0.45).max(60.0);
    let (vg, vcut) = fit(&p, l.value, FontId::proportional(13.5), l.value_col, room);
    let vx = right - vg.size().x;
    let (lg, lcut) = fit(&p, l.label, FontId::proportional(14.0), pal.ink, vx - x - 16.0);
    let lw = lg.size().x;
    p.galley(pos2(x, cy - lg.size().y / 2.0), lg, pal.ink);
    if let Some((a, c)) = l.aside {
        let room = vx - (x + lw + 10.0) - 16.0;
        if room > 30.0 {
            let (ag, _) = fit(&p, a, FontId::proportional(13.0), c, room);
            p.galley(pos2(x + lw + 10.0, cy - ag.size().y / 2.0), ag, c);
        }
    }
    p.galley(pos2(vx, cy - vg.size().y / 2.0), vg, l.value_col);
    if !l.last {
        p.line_segment([pos2(r.min.x + 16.0 + l.indent, r.max.y - 0.5), pos2(r.max.x, r.max.y - 0.5)], Stroke::new(1.0_f32, pal.border.gamma_multiply(0.6)));
    }
    let tip = match (l.tip, vcut || lcut) {
        (Some(t), _) => Some(t),
        (None, true) => Some(format!("{}  ·  {}", l.label, l.value)),
        _ => None,
    };
    match tip {
        Some(t) => resp.on_hover_text(t),
        None => resp,
    }
}

fn soft(ui: &mut Ui, pal: &Pal, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).size(13.5).color(pal.ink_soft)).wrap());
}

fn link(ui: &mut Ui, pal: &Pal, text: &str) -> bool {
    ui.add(egui::Label::new(egui::RichText::new(text).size(13.0).color(pal.link)).sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// A card with a title, what to know, and links (each with what it does).
fn notice(ui: &mut Ui, pal: &Pal, title: &str, text: &str, links: Vec<(&str, Intent)>, out: &mut Vec<Intent>) {
    egui::Frame::none().fill(pal.surface).stroke(Stroke::new(1.0_f32, pal.border.gamma_multiply(0.7))).rounding(Rounding::same(12.0)).inner_margin(egui::Margin::symmetric(16.0, 14.0)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.label(egui::RichText::new(title).font(FontId::new(14.0, FontFamily::Name("bold".into()))).color(pal.ink));
        soft(ui, pal, text);
        if !links.is_empty() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 18.0;
                for (text, intent) in links {
                    if link(ui, pal, text) {
                        out.push(intent);
                    }
                }
            });
        }
    });
}

/// The addresses in a VM's address field ("10.0.0.5, fe80::1").
fn addresses(t: &str) -> impl Iterator<Item = &str> {
    t.split([',', ';', ' ']).filter(|x| !x.is_empty())
}

/// Opens a VM's Overview.
fn open_vm(out: &mut Vec<Intent>, sid: u32, vm: &str) {
    out.push(Intent::Select(format!("vm:{}:{}", sid, vm)));
    out.push(Intent::Tab(Tab::Overview));
}

impl App {
    /// Works out each VDA's VM again, after a read and every few seconds (VMs come and go).
    pub(super) fn citrix_relink(&mut self) {
        let Some(d) = &self.citrix_site.data else {
            self.citrix_site.links.clear();
            return;
        };
        if self.citrix_site.linked_at.map_or(false, |(at, t)| at == d.at && t.elapsed() < Duration::from_secs(3)) {
            return;
        }
        let mut refs = vec![];
        let mut keys = vec![];
        for s in &self.servers {
            let Some(pd) = s.data.as_ref() else { continue };
            for v in &pd.vms {
                let mut ips: Vec<&str> = addresses(&v.ip).collect();
                for n in &v.nics {
                    ips.extend(addresses(&n.ip));
                }
                keys.push(VmKey { uuid: &v.uuid, name: &v.name, ips });
                refs.push(VmRef { sid: s.id, vm: v.rref.clone(), name: v.name.clone(), running: v.power == PowerState::Running });
            }
        }
        let links = crate::citrix::link(&d.vdas, &keys).into_iter().map(|i| i.map(|i| refs[i].clone())).collect();
        let at = d.at;
        self.citrix_site.links = links;
        self.citrix_site.linked_at = Some((at, Instant::now()));
    }

    fn citrix_vm_of(&self, i: usize) -> Option<&VmRef> {
        self.citrix_site.links.get(i).and_then(|l| l.as_ref())
    }

    /// What needs attention in the site: VDAs on but not registered (a few by name, then how
    /// many more), Cloud Connectors out of touch, broken Delivery Groups.
    pub(super) fn citrix_problems(&self, now: i64) -> Vec<Problem> {
        let Some(d) = &self.citrix_site.data else { return vec![] };
        let mut out = vec![];
        let mut bad: Vec<(usize, &Vda)> = d.vdas.iter().enumerate().filter(|(i, v)| trouble(v, self.citrix_vm_of(*i))).collect();
        bad.sort_by_key(|(_, v)| v.short().to_lowercase());
        let named = if bad.len() > 4 { 3 } else { bad.len() };
        for (i, v) in &bad[..named] {
            let why = reason_text(&v.deregistered).map(|r| format!(": {}", r)).unwrap_or_default();
            let since = v.deregistered_at.map(|t| format!(" ({} ago)", span(now - t))).unwrap_or_default();
            let vm = self.citrix_vm_of(*i).map(|m| (m.sid, m.vm.clone()));
            out.push(Problem { text: format!("{} is on but not registered{}{}.", v.short(), why, since), vm });
        }
        if bad.len() > named {
            let rest: Vec<String> = bad[named..].iter().take(6).map(|(_, v)| v.short()).collect();
            let more = bad.len() - named;
            let tail = if more > rest.len() { format!(" and {} more", more - rest.len()) } else { String::new() };
            out.push(Problem { text: format!("{} more VDAs are on but not registered: {}{}.", more, rest.join(", "), tail), vm: None });
        }
        if let Ok(cs) = &d.connectors {
            for c in cs.iter().filter(|c| c.ok(now) == Some(false) && !c.maintenance) {
                let heard = c.last_contact.map(|t| format!(" (last heard from {} ago)", span(now - t))).unwrap_or_default();
                out.push(Problem { text: format!("Cloud Connector {} isn't in touch with Citrix Cloud{}.", c.name, heard), vm: None });
            }
        }
        if let Ok(gs) = &d.groups {
            for g in gs.iter().filter(|g| g.broken) {
                out.push(Problem { text: format!("Delivery Group {} is broken: users can't get to it.", g.name), vm: None });
            }
        }
        out
    }

    /// The toolbar button's dot (red: something needs attention; orange: it can't be read) and
    /// its tooltip.
    pub(super) fn citrix_badge(&self) -> (Option<Color32>, String) {
        let pal = self.pal;
        if self.citrix.account.is_none() {
            return (None, "Citrix Cloud: connect to your Citrix DaaS site (read-only)".into());
        }
        if self.citrix.loaded && self.citrix.secret.is_none() {
            return (Some(pal.orange), "Citrix Cloud: its secret isn't in this computer's keychain".into());
        }
        if matches!(self.citrix.state, Some(Err(_))) {
            return (Some(pal.orange), "Citrix Cloud: can't connect".into());
        }
        let Some(d) = &self.citrix_site.data else { return (None, "Citrix Cloud".into()) };
        let n = self.citrix_problems(unix_now()).len();
        if n > 0 {
            return (Some(pal.red), format!("Citrix Cloud: {} need{} your attention", plural(n, "thing", "things"), if n == 1 { "s" } else { "" }));
        }
        if self.citrix_site.error.is_some() {
            return (Some(pal.orange), "Citrix Cloud: couldn't be read just now".into());
        }
        (None, format!("Citrix Cloud: {}", headline(d)))
    }

    /// The VDA on a VM, when it has one: for its Citrix card.
    pub(super) fn citrix_vm(&self, sid: u32, vm: &str) -> Option<VmCitrix> {
        let d = self.citrix_site.data.as_ref()?;
        let i = self.citrix_site.links.iter().position(|l| l.as_ref().map_or(false, |l| l.sid == sid && l.vm == vm))?;
        let vda = d.vdas.get(i)?.clone();
        let sessions = d.sessions_on(&vda).cloned().collect();
        Some(VmCitrix { vda, sessions, running: self.citrix_vm_of(i).map_or(false, |m| m.running) })
    }

    /// The page's one action, in its header: read it again now.
    pub(super) fn citrix_actions(&self, ui: &mut Ui, free: Rect, out: &mut Vec<Intent>) {
        if self.citrix.account.is_none() {
            return;
        }
        let pal = self.pal;
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(free).layout(egui::Layout::right_to_left(egui::Align::Center)));
        child.spacing_mut().item_spacing.x = 4.0;
        let busy = self.citrix_site.reading || self.citrix.checking;
        let label = if busy { "Reading…" } else { "Refresh" };
        let compact = free.width() < flat_button_width(&child, label) + 16.0 + SEP_W;
        if flat_button(&mut child, "rescan", label, Some(pal.accent), !busy, compact, &pal).on_hover_text("Read the Citrix DaaS site again now (it's read every few minutes by itself)").clicked() {
            out.push(Intent::CitrixRefresh);
        }
        vsep(&mut child, &pal);
    }

    pub(super) fn citrix_page(&mut self, ui: &mut Ui, out: &mut Vec<Intent>) {
        self.citrix_site.watched = Some(Instant::now());
        self.citrix_relink();
        ui.ctx().request_repaint_after(Duration::from_secs(10));
        let pal = self.pal;
        let now = unix_now();
        let this = &*self;
        egui::ScrollArea::vertical().id_salt("citrix-page").auto_shrink([false; 2]).show(ui, |ui| {
            ui.add_space(18.0);
            centered(ui, 860.0, 28.0, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                this.citrix_body(ui, &pal, now, out);
                ui.add_space(28.0);
            });
        });
    }

    fn citrix_body(&self, ui: &mut Ui, pal: &Pal, now: i64, out: &mut Vec<Intent>) {
        let link = &self.citrix;
        let Some(a) = &link.account else {
            notice(
                ui,
                pal,
                "Citrix Cloud isn't connected",
                "Connect to your Citrix DaaS site, read-only, to see here how its VDAs and Cloud Connectors are doing, its Delivery Groups and who's connected; and on each VM's Overview, its VDA and its sessions. Nothing in Citrix is changed.",
                vec![("Connect  ›", Intent::CitrixConnect)],
                out,
            );
            return;
        };
        if link.loaded && link.secret.is_none() {
            notice(ui, pal, "The secret isn't in this computer's keychain", "Type it again to read your Citrix DaaS site. It's kept in the keychain, never in the app's files.", vec![("Type it again  ›", Intent::CitrixConnect)], out);
            return;
        }
        let site = &self.citrix_site;
        let d = match (&link.state, &site.data) {
            (Some(Err(e)), _) => {
                notice(ui, pal, "Can't connect to Citrix Cloud", e, vec![("Try again", Intent::CitrixRefresh), ("Change the access  ›", Intent::CitrixConnect)], out);
                return;
            }
            (_, Some(d)) => d,
            (_, None) => {
                match &site.error {
                    Some(e) => notice(ui, pal, "Couldn't read your Citrix DaaS site", e, vec![("Try again", Intent::CitrixRefresh)], out),
                    None => {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(14.0));
                            let what = if a.site.is_empty() { "your Citrix DaaS site".to_string() } else { a.site.clone() };
                            soft(ui, pal, &format!("Reading {}…", what));
                        });
                    }
                }
                return;
            }
        };
        // the headline, and the site's name, how many are off, when it was read
        ui.label(egui::RichText::new(headline(d)).font(FontId::new(19.0, FontFamily::Name("bold".into()))).color(pal.ink));
        ui.add_space(6.0);
        let (_, _, off) = counts(d);
        let mut sub = vec![if a.site.is_empty() { "Citrix DaaS".to_string() } else { a.site.clone() }];
        if off > 0 {
            sub.push(format!("{} off", plural(off, "more", "more")));
        }
        sub.push(format!("read {}", super::helper_page::ago(now - d.at)));
        soft(ui, pal, &sub.join("  ·  "));
        if let Some(e) = &site.error {
            ui.add_space(4.0);
            ui.add(egui::Label::new(egui::RichText::new(format!("Couldn't read it again just now: {}", e)).size(12.5).color(pal.orange)).wrap());
        }
        if let Some(n) = &link.note {
            ui.add_space(4.0);
            ui.add(egui::Label::new(egui::RichText::new(n.as_str()).size(12.5).color(pal.orange)).wrap());
        }
        // what needs attention
        let problems = self.citrix_problems(now);
        if !problems.is_empty() {
            ui.add_space(22.0);
            section(ui, pal, "Needs attention");
            panel(ui, pal, |ui| {
                for (i, p) in problems.iter().enumerate() {
                    problem_row(ui, pal, p, i + 1 == problems.len(), out);
                }
            });
        }
        ui.add_space(22.0);
        self.citrix_groups(ui, pal, d, now, out);
        ui.add_space(22.0);
        citrix_sessions(ui, pal, d, &site.links, now, out);
        ui.add_space(22.0);
        connectors(ui, pal, d, now);
    }

    /// The Delivery Groups, each unfolding to its machines (and the machines in none, at the end).
    fn citrix_groups(&self, ui: &mut Ui, pal: &Pal, d: &Snapshot, now: i64, out: &mut Vec<Intent>) {
        // the title, and a box to filter them by: a group's name, or a machine's (its VM's, its
        // DNS name, someone on it)
        let fid = egui::Id::new("citrix-groups-filter");
        let mut filter: String = ui.data(|m| m.get_temp(fid)).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("DELIVERY GROUPS").size(11.0).color(pal.ink_faint));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                search_box(ui, pal, &mut filter, "Filter groups or machines", 240.0).on_hover_text("A Delivery Group's name, or a machine's (its VM's, or someone on it): only those are shown");
            });
        });
        ui.data_mut(|m| m.insert_temp(fid, filter.clone()));
        ui.add_space(8.0);
        // the groups as the site has them, else as the machines name them
        let mut names: Vec<String> = match &d.groups {
            Ok(g) => g.iter().map(|g| g.name.clone()).collect(),
            Err(_) => vec![],
        };
        for v in &d.vdas {
            if !v.group.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(&v.group)) {
                names.push(v.group.clone());
            }
        }
        if d.vdas.iter().any(|v| v.group.is_empty()) {
            names.push(String::new());
        }
        if let Err(e) = &d.groups {
            soft(ui, pal, &format!("The Delivery Groups' own counts couldn't be read: {}", e));
            ui.add_space(8.0);
        }
        if names.is_empty() {
            soft(ui, pal, "This site has no Delivery Groups yet.");
            return;
        }
        // what the filter keeps: each group, and its machines (None: all of them, as it's
        // folded or not; Some: those that match, unfolded)
        let q = filter.trim().to_lowercase();
        let matches = |i: usize| {
            let v = &d.vdas[i];
            let vm = self.citrix_vm_of(i).map(|m| m.name.to_lowercase()).unwrap_or_default();
            v.short().to_lowercase().contains(&q) || v.dns.to_lowercase().contains(&q) || vm.contains(&q) || d.sessions_on(v).any(|s| s.user.to_lowercase().contains(&q) || s.account.to_lowercase().contains(&q))
        };
        let shown: Vec<(&String, Vec<usize>, Option<Vec<usize>>)> = names
            .iter()
            .filter_map(|name| {
                let mine: Vec<usize> = (0..d.vdas.len()).filter(|&i| d.vdas[i].group.eq_ignore_ascii_case(name)).collect();
                let label = if name.is_empty() { "not in a delivery group".to_string() } else { name.to_lowercase() };
                if q.is_empty() || label.contains(&q) {
                    return Some((name, mine, None));
                }
                let hits: Vec<usize> = mine.iter().copied().filter(|&i| matches(i)).collect();
                (!hits.is_empty()).then_some((name, mine, Some(hits)))
            })
            .collect();
        if shown.is_empty() {
            soft(ui, pal, &format!("No Delivery Group or machine matches \u{201c}{}\u{201d}.", filter.trim()));
            return;
        }
        panel(ui, pal, |ui| {
            for (gi, (name, mine, hits)) in shown.iter().enumerate() {
                let end_group = gi + 1 == shown.len();
                let g = d.groups.as_ref().ok().and_then(|g| g.iter().find(|g| g.name.eq_ignore_ascii_case(name)));
                let bad = mine.iter().filter(|&&i| trouble(&d.vdas[i], self.citrix_vm_of(i))).count();
                let sessions: usize = mine.iter().map(|&i| d.sessions_on(&d.vdas[i]).count()).sum();
                let mut value = match g {
                    Some(g) => format!("{} of {} available  ·  {}", g.available, g.total, plural(g.sessions.max(sessions as i64) as usize, "session", "sessions")),
                    None => format!("{}  ·  {}", plural(mine.len(), "machine", "machines"), plural(sessions, "session", "sessions")),
                };
                if bad > 0 {
                    value = format!("{}  ·  {} not registered", value, bad);
                }
                let id = egui::Id::new(("citrix-group", name.as_str()));
                // (one kept for its machines is shown unfolded, with those alone)
                let open = hits.is_some() || ui.data(|m| m.get_temp::<bool>(id)).unwrap_or(false);
                let multi = g.map_or(mine.iter().any(|&i| d.vdas[i].multi), |g| g.multi);
                let label = if name.is_empty() { "Not in a Delivery Group" } else { name.as_str() };
                let aside = match g {
                    Some(g) if !g.enabled => Some(("Turned off", pal.orange)),
                    Some(g) if g.maintenance => Some(("Maintenance mode", pal.orange)),
                    _ if multi => Some(("Multi-session", pal.ink_faint)),
                    _ => None,
                };
                let mut l = Line::new(pal, label, &value);
                l.dot = Some(if bad > 0 { pal.red } else if mine.iter().any(|&i| d.vdas[i].registered()) { pal.green } else { pal.grey });
                l.aside = aside;
                l.fold = Some(open);
                l.last = end_group && !open;
                if line(ui, pal, l).clicked() && hits.is_none() {
                    ui.data_mut(|m| m.insert_temp(id, !open));
                }
                if open {
                    let mut sorted = hits.clone().unwrap_or_else(|| mine.clone());
                    sorted.sort_by_key(|&i| d.vdas[i].short().to_lowercase());
                    let n = sorted.len().min(MOST_MACHINES);
                    for (k, &i) in sorted[..n].iter().enumerate() {
                        let end = k + 1 == n && end_group && sorted.len() <= MOST_MACHINES;
                        machine_row(ui, pal, d, &d.vdas[i], self.citrix_vm_of(i), now, end, out);
                    }
                    if sorted.len() > n {
                        let more = format!("and {} more (filter to find one)", sorted.len() - n);
                        let mut l = Line::new(pal, &more, "");
                        l.indent = 28.0;
                        l.last = end_group;
                        line(ui, pal, l);
                    }
                }
            }
        });
    }
}

/// A machine under its Delivery Group: how it stands, who's on it, its VM here (a click opens it).
#[allow(clippy::too_many_arguments)]
fn machine_row(ui: &mut Ui, pal: &Pal, d: &Snapshot, v: &Vda, vm: Option<&VmRef>, _now: i64, last: bool, out: &mut Vec<Intent>) {
    let bad = trouble(v, vm);
    let dot = if bad {
        pal.red
    } else if v.registered() {
        if v.maintenance {
            pal.orange
        } else {
            pal.green
        }
    } else {
        pal.grey
    };
    let users: Vec<&str> = d.sessions_on(v).map(|s| s.user.as_str()).collect();
    let mut value = v.state_text();
    match users.len() {
        0 => {}
        1 => value = format!("{}  ·  {}", value, users[0]),
        n => value = format!("{}  ·  {}", value, plural(n, "session", "sessions")),
    }
    if v.maintenance {
        value = format!("{}  ·  maintenance", value);
    }
    let short = v.short();
    let aside = vm.filter(|m| !m.name.eq_ignore_ascii_case(&short)).map(|m| format!("VM {}", m.name));
    let mut l = Line::new(pal, &short, &value);
    l.indent = 28.0;
    l.dot = Some(dot);
    l.value_col = if bad { pal.red } else { pal.ink_soft };
    l.aside = aside.as_deref().map(|a| (a, pal.ink_faint));
    l.click = vm.is_some();
    l.last = last;
    let mut tip = vec![];
    if !v.dns.is_empty() {
        tip.push(v.dns.clone());
    }
    if !v.agent.is_empty() {
        tip.push(format!("VDA {}", v.agent));
    }
    if !v.catalog.is_empty() {
        tip.push(format!("Catalog: {}", v.catalog));
    }
    if let Some(m) = vm {
        tip.push(format!("Open the VM {}", m.name));
    } else {
        tip.push("Not found among your VMs here".into());
    }
    l.tip = Some(format!("{}\n{}", value, tip.join("\n")));
    if line(ui, pal, l).clicked() {
        if let Some(m) = vm {
            open_vm(out, m.sid, &m.vm);
        }
    }
}

/// Something that needs attention: a warning mark and what it is (wrapped); a click opens its VM.
fn problem_row(ui: &mut Ui, pal: &Pal, p: &Problem, last: bool, out: &mut Vec<Intent>) {
    let bg = ui.painter().add(egui::Shape::Noop);
    let r = egui::Frame::none().inner_margin(egui::Margin { left: 16.0, right: 16.0, top: 12.0, bottom: 12.0 }).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_top(|ui| {
            let (g, _) = ui.allocate_exact_size(vec2(16.0, 18.0), Sense::hover());
            paint_glyph(ui.painter(), Rect::from_center_size(g.center(), vec2(16.0, 16.0)), "warning", pal.red);
            ui.add_space(12.0 - ui.spacing().item_spacing.x);
            ui.add(egui::Label::new(egui::RichText::new(p.text.as_str()).size(13.5).color(pal.ink)).wrap());
        });
    });
    let rect = r.response.rect;
    if let Some((sid, vm)) = &p.vm {
        let resp = ui.interact(rect, egui::Id::new(("citrix-problem", vm.as_str())), Sense::click()).on_hover_text("Open its VM").on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.hovered() {
            ui.painter().set(bg, egui::Shape::rect_filled(rect.shrink2(vec2(5.0, 2.0)), Rounding::same(8.0), pal.hover));
        }
        if resp.clicked() {
            open_vm(out, *sid, vm);
        }
    }
    if !last {
        ui.painter().line_segment([pos2(rect.min.x + 42.0, rect.max.y - 0.5), pos2(rect.max.x, rect.max.y - 0.5)], Stroke::new(1.0_f32, pal.border.gamma_multiply(0.6)));
    }
}

/// The sessions: who, on which machine, how long; the first ten, then all of them on a click.
fn citrix_sessions(ui: &mut Ui, pal: &Pal, d: &Snapshot, links: &[Option<VmRef>], now: i64, out: &mut Vec<Intent>) {
    section(ui, pal, "Sessions");
    let list = match &d.sessions {
        Ok(l) => l,
        Err(e) => {
            soft(ui, pal, &format!("The sessions couldn't be read: {}", e));
            return;
        }
    };
    if list.is_empty() {
        soft(ui, pal, "No one is connected right now.");
        return;
    }
    let mut list: Vec<&Session> = list.iter().collect();
    // the active ones first, then by name
    list.sort_by_key(|s| (s.disconnected(), s.user.to_lowercase()));
    let id = egui::Id::new("citrix-sessions-all");
    let all = ui.data(|m| m.get_temp::<bool>(id)).unwrap_or(false);
    let shown = if all { list.len() } else { list.len().min(SHORT_LIST) };
    let more = list.len() - shown;
    panel(ui, pal, |ui| {
        for (k, s) in list[..shown].iter().enumerate() {
            let at = d.vdas.iter().position(|v| if s.machine_id.is_empty() { v.name.eq_ignore_ascii_case(&s.machine) } else { v.id == s.machine_id });
            let vm = at.and_then(|i| links.get(i)).and_then(|l| l.as_ref());
            let machine = at.map(|i| d.vdas[i].short()).unwrap_or_else(|| s.machine_short().to_string());
            let mut value = session_state(s, now);
            if !s.client.is_empty() {
                value = format!("{}  ·  from {}", value, s.client);
            }
            let aside = if s.apps.is_empty() { format!("on {}", machine) } else { format!("{} on {}", s.apps.join(", "), machine) };
            let mut l = Line::new(pal, &s.user, &value);
            l.glyph = Some(("user", if s.disconnected() { pal.ink_faint } else { pal.icon }));
            l.aside = Some((&aside, pal.ink_faint));
            l.click = vm.is_some();
            l.last = k + 1 == shown && more == 0;
            let mut tip = vec![format!("{} ({})", s.user, s.account), format!("{}  ·  {}", aside, session_state(s, now))];
            if !s.client.is_empty() {
                tip.push(format!("From {} {}", s.client, if s.client_ip.is_empty() { String::new() } else { format!("({})", s.client_ip) }));
            }
            if let Some(m) = vm {
                tip.push(format!("Open the VM {}", m.name));
            }
            l.tip = Some(tip.join("\n"));
            if line(ui, pal, l).clicked() {
                if let Some(m) = vm {
                    open_vm(out, m.sid, &m.vm);
                }
            }
        }
        if more > 0 || (all && list.len() > SHORT_LIST) {
            let text = if all { "Show fewer".to_string() } else { format!("Show all {}", list.len()) };
            let mut l = Line::new(pal, &text, "");
            l.fold = Some(all);
            l.last = true;
            if line(ui, pal, l).clicked() {
                ui.data_mut(|m| m.insert_temp(id, !all));
            }
        }
    });
}

/// The Cloud Connectors: each, whether it's in touch with Citrix Cloud, its version.
fn connectors(ui: &mut Ui, pal: &Pal, d: &Snapshot, now: i64) {
    section(ui, pal, "Cloud Connectors");
    let list = match &d.connectors {
        Ok(l) => l,
        Err(e) => {
            soft(ui, pal, e);
            return;
        }
    };
    if list.is_empty() {
        soft(ui, pal, "Citrix Cloud lists no Cloud Connectors.");
        return;
    }
    let places: HashSet<&str> = list.iter().map(|c| c.location.as_str()).collect();
    let mut list: Vec<&Connector> = list.iter().collect();
    list.sort_by_key(|c| c.name.to_lowercase());
    panel(ui, pal, |ui| {
        for (k, c) in list.iter().enumerate() {
            let ok = c.ok(now);
            let mut value = match ok {
                Some(true) => "Connected".to_string(),
                Some(false) => match c.last_contact {
                    Some(t) => format!("Not in touch for {}", span(now - t)),
                    None => "Not in touch".into(),
                },
                None => if c.status.is_empty() { "Not known".into() } else { c.status.clone() },
            };
            if !c.version.is_empty() {
                value = format!("{}  ·  {}", value, c.version);
            }
            let aside = (places.len() > 1 && !c.location.is_empty()).then(|| c.location.clone());
            let mut l = Line::new(pal, &c.name, &value);
            l.dot = Some(match ok {
                Some(true) => pal.green,
                Some(false) => pal.red,
                None => pal.grey,
            });
            l.aside = aside.as_deref().map(|a| (a, pal.ink_faint));
            if c.maintenance {
                l.aside = Some(("Maintenance", pal.orange));
            }
            l.value_col = if ok == Some(false) { pal.red } else { pal.ink_soft };
            l.last = k + 1 == list.len();
            let heard = c.last_contact.map(|t| format!("\nLast heard from {} ago", span(now - t))).unwrap_or_default();
            l.tip = Some(format!("{}{}{}", c.name, if c.location.is_empty() { String::new() } else { format!("\nResource location: {}", c.location) }, heard));
            line(ui, pal, l);
        }
    });
}

/// A VM's Citrix card (on its Overview): its VDA, how it stands and in which Delivery Group, its
/// maintenance mode, and who's connected.
pub(super) fn vm_card(ui: &mut Ui, pal: &Pal, c: &VmCitrix, now: i64, out: &mut Vec<Intent>) {
    // its title as the other cards' (section's), the page's link at its right
    let title = ui.label(egui::RichText::new("CITRIX").size(11.0).color(pal.ink_faint));
    let g = ui.painter().layout_no_wrap("Citrix Cloud  ›".into(), FontId::proportional(12.0), pal.link);
    let at = pos2(ui.max_rect().right() - g.size().x, title.rect.center().y - g.size().y / 2.0);
    let hit = ui.interact(Rect::from_min_size(at, g.size()), egui::Id::new("vm-citrix-link"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("The Citrix DaaS site: its VDAs, Delivery Groups, sessions and Cloud Connectors");
    ui.painter().galley(at, g, pal.link);
    if hit.clicked() {
        out.push(Intent::CitrixCloud);
    }
    ui.add_space(8.0);
    let v = &c.vda;
    let vm = VmRef { sid: 0, vm: String::new(), name: String::new(), running: c.running };
    let bad = trouble(v, Some(&vm));
    panel(ui, pal, |ui| {
        let value = state_word(v);
        let short = v.short();
        let mut l = Line::new(pal, &short, value);
        l.dot = Some(if bad { pal.red } else if v.registered() { pal.green } else { pal.grey });
        l.value_col = if bad { pal.red } else { pal.ink_soft };
        if !v.group.is_empty() {
            l.aside = Some((&v.group, pal.ink_faint));
        }
        let mut tip = vec![format!("VDA {}: {}", short, v.state_text())];
        if !v.group.is_empty() {
            tip.push(format!("Delivery Group: {}", v.group));
        }
        if !v.agent.is_empty() {
            tip.push(format!("VDA {}", v.agent));
        }
        if !v.catalog.is_empty() {
            tip.push(format!("Catalog: {}", v.catalog));
        }
        if let Some(load) = v.load.filter(|_| v.multi) {
            tip.push(format!("Load index: {} of 10000", load));
        }
        l.tip = Some(tip.join("\n"));
        let rows = 1 + usize::from(bad) + usize::from(v.maintenance) + c.sessions.len().max(usize::from(v.registered()));
        let mut n = 1;
        l.last = n == rows;
        line(ui, pal, l);
        if bad {
            // why, in full
            n += 1;
            let why = reason_text(&v.deregistered).map(|r| upper_first(&r)).unwrap_or_else(|| "It's on, but not registered".into());
            let since = v.deregistered_at.map(|t| format!(" (not registered for {})", span(now - t))).unwrap_or_default();
            problem_row(ui, pal, &Problem { text: format!("{}{}.", why, since), vm: None }, n == rows, out);
        }
        if v.maintenance {
            n += 1;
            let mut l = Line::new(pal, "Maintenance mode", "On: no new sessions");
            l.glyph = Some(("wrench", pal.orange));
            l.value_col = pal.orange;
            l.last = n == rows;
            line(ui, pal, l);
        }
        for s in &c.sessions {
            n += 1;
            let value = session_state(s, now);
            let apps = s.apps.join(", ");
            let mut l = Line::new(pal, &s.user, &value);
            l.glyph = Some(("user", if s.disconnected() { pal.ink_faint } else { pal.icon }));
            if !apps.is_empty() {
                l.aside = Some((&apps, pal.ink_faint));
            }
            let from = if s.client.is_empty() { String::new() } else { format!("\nFrom {}{}", s.client, if s.client_ip.is_empty() { String::new() } else { format!(" ({})", s.client_ip) }) };
            l.tip = Some(format!("{} ({})\n{}{}", s.user, s.account, value, from));
            l.last = n == rows;
            line(ui, pal, l);
        }
        if c.sessions.is_empty() && v.registered() {
            let mut l = Line::new(pal, "No one connected", "");
            l.glyph = Some(("user", pal.ink_faint));
            l.last = true;
            line(ui, pal, l);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_are_short() {
        assert_eq!(span(30), "1 min");
        assert_eq!(span(40 * 60), "40 min");
        assert_eq!(span(2 * 3600), "2 h");
        assert_eq!(span(2 * 3600 + 5 * 60), "2 h 5 min");
        assert_eq!(span(3 * 86_400 + 5), "3 days");
    }

    #[test]
    fn a_vda_off_is_no_trouble_one_on_unregistered_is() {
        let mut v = Vda { registration: "Unregistered".into(), power: "Off".into(), ..Default::default() };
        assert!(!trouble(&v, None));
        v.power = "On".into();
        assert!(trouble(&v, None));
        v.registration = "Registered".into();
        assert!(!trouble(&v, None));
        // power not managed by the site: its VM here says
        let v = Vda { registration: "Unregistered".into(), power: "Unmanaged".into(), ..Default::default() };
        let running = VmRef { sid: 1, vm: "vm".into(), name: "VDA01".into(), running: true };
        assert!(trouble(&v, Some(&running)));
        assert!(!trouble(&v, Some(&VmRef { running: false, ..running })));
        assert!(!trouble(&v, None));
    }

    #[test]
    fn the_headline_counts_what_could_be_registered() {
        let on = |reg: bool| Vda { registration: if reg { "Registered".into() } else { "Unregistered".into() }, power: "On".into(), ..Default::default() };
        let off = Vda { registration: "Unregistered".into(), power: "Off".into(), ..Default::default() };
        let d = Snapshot { at: 0, vdas: vec![on(true), on(true), on(false), off], sessions: Ok(vec![Session::default()]), groups: Ok(vec![]), connectors: Ok(vec![]) };
        assert_eq!(headline(&d), "2 of 3 VDAs registered  ·  1 session");
        assert_eq!(counts(&d), (2, 3, 1));
    }
}
