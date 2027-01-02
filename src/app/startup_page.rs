//! A pool's (or a lone server's) Startup tab: which VMs start by themselves when the servers do,
//! in what order, and which stay off. XenServer starts those switched on with their server, in no
//! set order; the pool's Helper VM, when it has one, starts those on its list after that, one
//! after the other (the list is changed here); high availability, when it's on, its own.

use super::helper_page::{order_button, switch, Did, HelperView};
use super::overview::{choice, close_popover, fit, panel, pop_head, popover, row, section, Lead, Tail};
use super::*;
use crate::helper::VmStatus;

/// A VM on the page.
#[derive(Clone, Debug, Default, PartialEq)]
struct Line {
    rref: String,
    uuid: String,
    name: String,
    /// What's said after its name: its server, and that it's the Helper VM.
    aside: String,
    /// It starts with its server (as it is, or will be once the order's saved: then `pending`).
    on: bool,
    pending: bool,
}

/// Every VM of the pool, by how it starts.
#[derive(Debug, Default, PartialEq)]
struct Plan {
    /// By XenServer, with their server, in no set order.
    first: Vec<Line>,
    /// By the Helper VM, one after the other, with the seconds waited after each.
    ordered: Vec<(Line, i64)>,
    /// By high availability: its place among them (those with the same one, together) and the
    /// seconds waited after it.
    ha: Vec<(usize, Line, i64)>,
    off: Vec<Line>,
}

/// How pool `d`'s VMs start, with `order` the Helper VM's list (as it's being changed; `saved` as
/// it goes by it now) and `helper` the Helper VM itself (its uuid, when it's one of them).
fn plan(d: &PoolData, saved: &[(String, i64)], order: &[(String, i64)], helper: &str) -> Plan {
    let on_list = |list: &[(String, i64)], u: &str| list.iter().any(|o| o.0 == u);
    let host_at = |v: &VmInfo| v.home().and_then(|h| d.hosts.iter().position(|x| x.rref == h));
    let line = |v: &VmInfo, on: bool| {
        let host = host_at(v).map(|i| d.hosts[i].name.as_str()).filter(|_| d.is_pool()).unwrap_or_default();
        let host = if host.is_empty() && on && d.is_pool() { "on any server" } else { host };
        let parts: Vec<&str> = [if !helper.is_empty() && v.uuid == helper { "Helper VM" } else { "" }, host].into_iter().filter(|x| !x.is_empty()).collect();
        Line { rref: v.rref.clone(), uuid: v.uuid.clone(), name: v.name.clone(), aside: parts.join("  ·  "), on, pending: on_list(saved, &v.uuid) != on_list(order, &v.uuid) }
    };
    let mut out = Plan::default();
    for (u, wait) in order {
        let l = match d.vms.iter().find(|v| v.uuid == *u) {
            Some(v) => line(v, false),
            None => Line { uuid: u.clone(), name: "A VM that's gone".into(), ..Default::default() },
        };
        out.ordered.push((l, *wait));
    }
    let mut vms: Vec<&VmInfo> = d.vms.iter().filter(|v| !on_list(order, &v.uuid)).collect();
    vms.sort_by_key(|v| (helper.is_empty() || v.uuid != helper, host_at(v).filter(|_| d.is_pool()).unwrap_or(usize::MAX), v.name.to_lowercase()));
    // (high availability lets go of a VM that's shut down)
    let (mut ha, rest): (Vec<&VmInfo>, Vec<&VmInfo>) = vms.into_iter().partition(|v| d.ha_on && !v.ha.is_empty() && v.power != PowerState::Halted);
    let place = |v: &VmInfo| (v.ha != "Restart", if v.ha == "Restart" { v.ha_order } else { 0 });
    ha.sort_by_key(|v| (place(v), v.name.to_lowercase()));
    let mut at = 0;
    for (i, v) in ha.iter().enumerate() {
        if i == 0 || place(ha[i - 1]) != place(v) {
            at += 1;
        }
        out.ha.push((at, line(v, false), v.ha_delay));
    }
    for v in rest {
        // (one taken off the list starts with its server again)
        let on = v.auto_power_on || on_list(saved, &v.uuid);
        if on { &mut out.first } else { &mut out.off }.push(line(v, on));
    }
    out
}

impl Plan {
    /// The page's first line: how many start by themselves, and in order or not (`pool_off`: the
    /// pool has starting with their server turned off).
    fn headline(&self, pool_off: bool) -> String {
        let first = if pool_off { 0 } else { self.first.len() };
        let (k, ha) = (self.ordered.len(), self.ha.len());
        let n = first + k + ha;
        let total = self.first.len() + k + ha + self.off.len();
        if total == 0 {
            return "No VMs here yet".into();
        }
        if n == 0 {
            return "No VM starts by itself".into();
        }
        let start = format!("{} of {} VM{} {}", n, total, if total == 1 { "" } else { "s" }, if n == 1 { "starts by itself" } else { "start by themselves" });
        match (first, k, ha) {
            (_, 0, 0) if n > 1 => format!("{}, in no set order", start),
            (0, _, 0) if n > 1 => format!("{}, in order", start),
            (_, 0, _) => start,
            _ if n > k => format!("{}, {} of them in order", start, k),
            _ => start,
        }
    }
}

enum Act {
    Open(String),
    Auto(String, bool),
    Save,
    Undo,
    Helper,
}

const ROW: f32 = 42.0;

impl App {
    pub(super) fn startup_page(&mut self, ui: &mut Ui, sel: &Node, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let Some(sid) = sel.sid else { return };
        let ctx = ui.ctx().clone();
        self.helper_poll(sid, &ctx);
        self.helper_reread(sid, &ctx);
        let Some(s) = self.server(sid) else { return };
        let Some(d) = s.data.as_ref() else { return };
        let now = unix_now();
        let none = HelperView::default();
        let v = self.helper.get(&sid).unwrap_or(&none);
        let status = v.status().cloned();
        let saved = v.saved.as_ref().and_then(|r| r.as_ref().ok()).cloned();
        // (nothing's said of an order before it's known)
        let known = match &v.vm {
            None => false,
            Some(Ok(Some(_))) => v.saved.is_some(),
            _ => true,
        };
        let unread = match (&v.vm, &v.saved) {
            (Some(Err(e)), _) | (Some(Ok(Some(_))), Some(Err(e))) => Some(format!("Couldn't read the order the Helper VM starts them in: {}", e)),
            _ => None,
        };
        let changed = v.order_changed();
        let helper_vm = status.as_ref().map(|st| st.vm.clone()).unwrap_or_default();
        let (was, order) = match (&status, &saved, &v.draft) {
            (Some(_), Some(s), Some(x)) => (s.in_order().to_vec(), x.in_order().to_vec()),
            _ => (vec![], vec![]),
        };
        let p = plan(d, &was, &order, &helper_vm);
        let pool_off = !d.auto_power_on && !p.first.is_empty();
        let word = if d.is_pool() { "pool" } else { "server" };
        // the VMs that can't be changed now, and why
        let held: HashMap<String, &'static str> = d
            .vms
            .iter()
            .filter_map(|v| {
                let why = if self.vm_saving.contains_key(&v.rref) {
                    "Saving…"
                } else if s.busy.contains_key(&v.rref) {
                    "Something's being done to it"
                } else if d.host_down_for(v).is_some() {
                    "Its server isn't there"
                } else {
                    return None;
                };
                Some((v.rref.clone(), why))
            })
            .collect();
        // to add to the list: every other VM but the Helper VM (it can't start itself)
        let mut others: Vec<(String, String)> = match &v.draft {
            Some(x) if status.is_some() => d.vms.iter().filter(|m| m.uuid != helper_vm && !x.order.iter().any(|o| o.0 == m.uuid)).map(|m| (m.uuid.clone(), m.name.clone())).collect(),
            _ => vec![],
        };
        others.sort_by_key(|o| o.1.to_lowercase());
        // the order as it's kept while it's off
        let kept = v.draft.as_ref().filter(|x| !x.order_on).map(|x| x.order.iter().filter_map(|o| d.vms.iter().find(|m| m.uuid == o.0)).map(|m| m.name.as_str()).collect::<Vec<_>>().join(", then ")).unwrap_or_default();
        let helper_rref = d.vms.iter().find(|m| !helper_vm.is_empty() && m.uuid == helper_vm).map(|m| (m.rref.clone(), m.auto_power_on));

        let mut act: Option<Act> = None;
        let v = self.helper.entry(sid).or_default();
        egui::ScrollArea::vertical().id_salt(("startup-page", sid)).auto_shrink([false; 2]).show(ui, |ui| {
            ui.add_space(20.0);
            centered(ui, 760.0, 28.0, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if !known {
                    ui.label(egui::RichText::new("Looking at how the VMs start…").size(13.5).color(pal.ink_soft));
                    return;
                }
                // in short
                ui.label(egui::RichText::new(p.headline(pool_off)).font(FontId::new(16.0, FontFamily::Name("bold".into()))).color(pal.ink));
                let sub = match (p.ordered.is_empty(), p.first.is_empty() || pool_off) {
                    (false, _) => format!("The Helper VM starts those in order, once the {} is up.", word),
                    (true, false) => "XenServer starts them when their server starts, after a power cut say.".into(),
                    _ => String::new(),
                };
                if !sub.is_empty() {
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(egui::RichText::new(sub).size(13.0).color(pal.ink_soft)).wrap());
                }
                // what's in the way
                if pool_off {
                    ui.add_space(14.0);
                    let (title, text) = (format!("The {} has this turned off", word), "The VMs switched on below don't start with their server until it's turned on.");
                    if caution(ui, &pal, &title, text, Some("Turn it on")) {
                        act = Some(Act::Auto(p.first[0].rref.clone(), true));
                    }
                }
                if let Some(e) = &unread {
                    ui.add_space(14.0);
                    ui.add(egui::Label::new(egui::RichText::new(e).size(13.0).color(pal.red)).wrap());
                }
                if let (Some(st), false) = (&status, p.ordered.is_empty()) {
                    if let Some((title, text, fix)) = helper_trouble(st, now, helper_rref.as_ref(), p.ordered.iter().any(|o| o.0.uuid == helper_vm), pool_off) {
                        ui.add_space(14.0);
                        if caution(ui, &pal, &title, text, fix.as_ref().map(|_| "Turn it on")) {
                            act = fix.map(|r| Act::Auto(r, true));
                        }
                    }
                }
                // with their server, by XenServer
                let more = !p.ordered.is_empty() || !p.ha.is_empty();
                if !p.first.is_empty() {
                    ui.add_space(20.0);
                    section(ui, &pal, if more { "First, with their server  ·  no set order" } else { "Start with their server" });
                    lines(ui, &pal, &p.first, &held, &mut act);
                }
                // by high availability
                if !p.ha.is_empty() {
                    ui.add_space(20.0);
                    section(ui, &pal, "Restarted by high availability, in this order");
                    panel(ui, &pal, |ui| {
                        for (i, (at, l, wait)) in p.ha.iter().enumerate() {
                            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
                            let wait = if *wait > 0 && p.ha.get(i + 1).is_some_and(|n| n.0 != *at) { format!("then {} s", wait) } else { String::new() };
                            let g = ui.painter().text(pos2(r.max.x - 16.0, r.center().y), Align2::RIGHT_CENTER, wait, FontId::proportional(12.5), pal.ink_soft);
                            named(ui, &pal, r, Some(*at), l, g.min.x - 12.0, i + 1 == p.ha.len(), &mut act);
                        }
                    });
                }
                // by the Helper VM, in order
                if let (true, Some(x)) = (status.is_some() && saved.is_some(), v.draft.as_mut()) {
                    ui.add_space(20.0);
                    let title = if p.first.is_empty() && p.ha.is_empty() { "In order" } else { "Then, in order" };
                    if x.order.is_empty() {
                        section(ui, &pal, title);
                    } else {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(title.to_uppercase()).size(11.0).color(pal.ink_faint));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(16.0);
                                let tip = if x.order_on { "On: the Helper VM starts these in order" } else { "Off: these start with their server, in no set order" };
                                switch(ui, &pal, &mut x.order_on, tip);
                            });
                        });
                        ui.add_space(6.0);
                    }
                    panel(ui, &pal, |ui| {
                        if !kept.is_empty() {
                            row(ui, &pal, None, "Off", &kept, Tail::Nothing, false, true);
                            return;
                        }
                        order_rows(ui, &pal, &p, &mut x.order, &mut act);
                        let (resp, mut anchor) = row(ui, &pal, Some(Lead::Glyph("plus")), if x.order.is_empty() { "Add the first VM" } else { "Add a VM" }, "", Tail::Nothing, !others.is_empty(), true);
                        // (under its words, at the row's left)
                        anchor.rect.max.x = anchor.rect.max.x.min(anchor.rect.min.x + 320.0);
                        popover(ui, resp.id.with("pop"), resp.clicked(), &anchor, 280.0, |ui| {
                            pop_head(ui, &pal, "Start it in order", "");
                            egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                for (uuid, name) in &others {
                                    if choice(ui, &pal, name, "", false, true) {
                                        x.order.push((uuid.clone(), 30));
                                        x.order_on = true;
                                        close_popover(ui);
                                    }
                                }
                            });
                        });
                    });
                    // Save, Undo: only once it's changed
                    let saving = v.busy == Some(Did::Ordered);
                    if changed {
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if dialog_button(ui, &pal, "check", if saving { "Saving…" } else { "Save the order" }, Look::Primary, v.busy.is_none()) {
                                act = Some(Act::Save);
                            }
                            if dialog_button(ui, &pal, "revert", "Undo changes", Look::Plain, v.busy.is_none()) {
                                act = Some(Act::Undo);
                            }
                        });
                    }
                    if let Some((ok, text)) = v.order_note.as_ref().filter(|n| !n.0 || !changed) {
                        ui.add_space(8.0);
                        ui.add(egui::Label::new(egui::RichText::new(text.as_str()).size(12.5).color(if *ok { pal.green } else { pal.red })).wrap());
                    }
                }
                // those that stay off
                if !p.off.is_empty() {
                    ui.add_space(20.0);
                    section(ui, &pal, "Stay off until someone starts them");
                    lines(ui, &pal, &p.off, &held, &mut act);
                }
                // how to have an order, without a Helper VM
                if v.none() && p.ha.is_empty() && p.first.len() + p.off.len() > 1 {
                    ui.add_space(16.0);
                    let text = egui::RichText::new("Start them one after the other, with the Helper VM  ›").size(13.0).color(pal.link);
                    if ui.add(egui::Label::new(text).sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("XenServer has no order of its own for this: a small VM that looks after the servers does it").clicked() {
                        act = Some(Act::Helper);
                    }
                }
                ui.add_space(28.0);
            });
        });
        match act {
            None => {}
            Some(Act::Open(r)) => out.push(Intent::Select(format!("vm:{}:{}", sid, r))),
            Some(Act::Auto(r, on)) => out.push(Intent::EditVm(sid, r, VmChange::AutoPowerOn(on))),
            Some(Act::Save) => {
                let v = self.helper.entry(sid).or_default();
                if let (Some(x), Some(Ok(s))) = (&v.draft, &v.saved) {
                    let x = s.with_order_of(x);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    self.helper_save(sid, x, Did::Ordered, format!("Saving the order the VMs of '{}' start in", server), &ctx);
                }
            }
            Some(Act::Undo) => {
                let v = self.helper.entry(sid).or_default();
                if let (Some(x), Some(Ok(s))) = (&v.draft, &v.saved) {
                    v.draft = Some(x.with_order_of(s));
                }
                v.order_note = None;
            }
            // (a lone server has no Helper tab: how it's set up is on its page)
            Some(Act::Helper) if sel.kind == Kind::Pool => out.push(Intent::Tab(Tab::Helper)),
            Some(Act::Helper) => super::helper_page::open_url(&crate::helper::about_url()),
        }
    }
}

/// Why the Helper VM (`vm`: which one it is, and whether it starts with its server) may not be
/// there to start the others in order: what to say, and the VM to switch on if that mends it.
fn helper_trouble(st: &VmStatus, now: i64, vm: Option<&(String, bool)>, on_list: bool, pool_off: bool) -> Option<(String, &'static str, Option<String>)> {
    if !st.fresh(now) {
        let ago = super::helper_page::ago(now - st.last_look);
        return Some((format!("The Helper VM hasn't been heard from for {}", ago.trim_end_matches(" ago")), "While it's off, nobody starts the VMs it starts in order: they stay off after a power cut.", None));
    }
    match vm {
        Some(_) if on_list => Some(("The Helper VM is on its own list".into(), "Nobody starts it, nor the others on the list: take it off the list, and it starts with its server.", None)),
        // (the pool's own switch is said already)
        Some((r, false)) if !pool_off => Some(("The Helper VM doesn't start with its server".into(), "After a power cut, nobody would start the VMs it starts in order.", Some(r.clone()))),
        _ => None,
    }
}

/// VMs that start with their server, or don't: each with its switch.
fn lines(ui: &mut Ui, pal: &Pal, list: &[Line], held: &HashMap<String, &'static str>, act: &mut Option<Act>) {
    panel(ui, pal, |ui| {
        for (i, l) in list.iter().enumerate() {
            // those out of sight only take their room (there can be hundreds)
            if !ui.is_rect_visible(Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), ROW))) {
                ui.add_space(ROW);
                continue;
            }
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
            let sw = Rect::from_min_size(pos2(r.max.x - 54.0, r.center().y - 11.0), vec2(38.0, 22.0));
            let why = if l.pending { Some("Once the order's saved") } else { held.get(&l.rref).copied() };
            let resp = ui.interact(sw, ui.id().with(("auto", &l.rref)), if why.is_none() { Sense::click() } else { Sense::hover() });
            let track = if l.on { pal.accent } else { pal.border_strong };
            ui.painter().rect_filled(sw, CornerRadius::same(11), if why.is_none() { track } else { track.gamma_multiply(0.5) });
            ui.painter().circle_filled(pos2(if l.on { sw.max.x - 11.0 } else { sw.min.x + 11.0 }, sw.center().y), 8.5, Color32::WHITE);
            let tip = why.unwrap_or(if l.on { "It starts with its server" } else { "It stays off: switch on to start it with its server" });
            if resp.on_hover_text(tip).clicked() {
                *act = Some(Act::Auto(l.rref.clone(), !l.on));
            }
            named(ui, pal, r, None, l, sw.min.x - 12.0, i + 1 == list.len(), act);
        }
    });
}

/// The VMs the Helper VM starts, in order: each with its wait after it, moved up or down, or taken
/// off the list.
fn order_rows(ui: &mut Ui, pal: &Pal, p: &Plan, order: &mut Vec<(String, i64)>, act: &mut Option<Act>) {
    let n = order.len().min(p.ordered.len());
    let (mut swap, mut drop) = (None, None);
    for (i, (l, _)) in p.ordered.iter().enumerate().take(n) {
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
        let mut right = ui.new_child(egui::UiBuilder::new().id_salt(("order", &l.uuid)).max_rect(r.shrink2(vec2(12.0, 0.0))).layout(egui::Layout::right_to_left(egui::Align::Center)));
        right.spacing_mut().item_spacing.x = 4.0;
        if order_button(&mut right, pal, "×", true, "Take it off the list (it starts with its server again)") {
            drop = Some(i);
        }
        if order_button(&mut right, pal, "↓", i + 1 < n, "Later") {
            swap = Some((i, i + 1));
        }
        if order_button(&mut right, pal, "↑", i > 0, "Sooner") {
            swap = Some((i - 1, i));
        }
        // the wait before the next one (none after the last)
        if i + 1 < n {
            right.add_space(10.0);
            right.label(egui::RichText::new("s").size(12.5).color(pal.ink_soft));
            let wait = &mut order[i].1;
            let mut text = wait.to_string();
            let field = right.add(egui::TextEdit::singleline(&mut text).desired_width(38.0).horizontal_align(egui::Align::Center));
            if !field.has_focus() {
                right.painter().rect_stroke(field.rect, CornerRadius::same(5), Stroke::new(1.0_f32, pal.border), egui::StrokeKind::Middle);
            }
            if field.on_hover_text("Seconds to wait after this one starts, before the next").changed() {
                *wait = text.trim().parse::<i64>().unwrap_or(0).clamp(0, 3600);
            }
            right.label(egui::RichText::new("then").size(12.5).color(pal.ink_soft));
        }
        let edge = right.min_rect().min.x - 12.0;
        named(ui, pal, r, Some(i + 1), l, edge, false, act);
    }
    if let Some((a, b)) = swap {
        order.swap(a, b);
    }
    if let Some(i) = drop {
        order.remove(i);
    }
}

/// A row's start, in `r` up to `right`: its place in a round badge, when it has one, its VM's name
/// (a click opens it) and what's said after it; and the line under the row, but the last one's.
fn named(ui: &mut Ui, pal: &Pal, r: Rect, place: Option<usize>, l: &Line, right: f32, last: bool, act: &mut Option<Act>) {
    let cy = r.center().y;
    let mut x = r.min.x + 16.0;
    if let Some(n) = place {
        ui.painter().circle_filled(pos2(x + 11.0, cy), 11.0, pal.accent.gamma_multiply(0.18));
        ui.painter().text(pos2(x + 11.0, cy), Align2::CENTER_CENTER, n.to_string(), FontId::new(12.0, FontFamily::Name("bold".into())), pal.accent);
        x += 32.0;
    }
    let (g, cut) = fit(ui.painter(), &l.name, FontId::proportional(14.0), pal.ink, right - x);
    let name = Rect::from_min_size(pos2(x, cy - g.size().y / 2.0), g.size());
    let mut col = pal.ink;
    if !l.rref.is_empty() {
        let resp = ui.interact(name.expand2(vec2(2.0, 6.0)), ui.id().with(("open", &l.rref)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        let resp = if cut { resp.on_hover_text(l.name.as_str()) } else { resp };
        if resp.hovered() {
            col = pal.link;
        }
        if resp.clicked() {
            *act = Some(Act::Open(l.rref.clone()));
        }
    }
    ui.painter().galley_with_override_text_color(name.min, g, col);
    let room = right - name.max.x - 10.0;
    if !l.aside.is_empty() && room > 30.0 {
        let (g, _) = fit(ui.painter(), &l.aside, FontId::proportional(12.5), pal.ink_faint, room);
        ui.painter().galley(pos2(name.max.x + 10.0, cy - g.size().y / 2.0), g, pal.ink_faint);
    }
    if !last {
        ui.painter().line_segment([pos2(x, r.max.y - 0.5), pos2(r.max.x, r.max.y - 0.5)], Stroke::new(1.0_f32, pal.border.gamma_multiply(0.6)));
    }
}

/// A yellow card: what's in the way, and a button that mends it (whether it was clicked).
fn caution(ui: &mut Ui, pal: &Pal, title: &str, text: &str, fix: Option<&str>) -> bool {
    let (fill, edge, soft) = if pal.dark {
        (Color32::from_rgb(42, 36, 27), Color32::from_rgb(91, 67, 32), Color32::from_rgb(182, 169, 143))
    } else {
        (Color32::from_rgb(255, 247, 222), Color32::from_rgb(236, 200, 128), Color32::from_rgb(120, 92, 40))
    };
    let mut clicked = false;
    egui::Frame::NONE.fill(fill).corner_radius(CornerRadius::same(12)).inner_margin(egui::Margin::symmetric(14, 10)).edge(Stroke::new(1.0_f32, edge)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let room = ui.available_width() - if fix.is_some() { 130.0 } else { 0.0 };
            ui.vertical(|ui| {
                ui.set_max_width(room.max(160.0));
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(egui::Label::new(egui::RichText::new(title).font(FontId::new(13.5, FontFamily::Name("bold".into()))).color(pal.ink)).wrap());
                ui.add(egui::Label::new(egui::RichText::new(text).size(12.5).color(soft)).wrap());
            });
            if let Some(f) = fix {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    clicked = dialog_button(ui, pal, "power", f, Look::Plain, true);
                });
            }
        });
    });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper::Settings;

    fn pool() -> PoolData {
        let host = |r: &str, name: &str| HostInfo { rref: r.into(), name: name.into(), ..Default::default() };
        let vm = |name: &str, home: Option<&str>, auto: bool| VmInfo { rref: format!("r-{}", name), uuid: format!("u-{}", name), name: name.into(), host: home.map(String::from), auto_power_on: auto, power: PowerState::Running, ..Default::default() };
        PoolData {
            hosts: vec![host("a", "tico"), host("b", "teco")],
            vms: vec![vm("web", Some("b"), true), vm("db", Some("a"), false), vm("helper", Some("b"), true), vm("old", None, false), vm("nas", None, true)],
            auto_power_on: true,
            ..Default::default()
        }
    }

    fn names(l: &[Line]) -> Vec<&str> {
        l.iter().map(|x| x.name.as_str()).collect()
    }

    #[test]
    fn without_a_helper_vm_there_is_no_order() {
        let p = plan(&pool(), &[], &[], "");
        assert_eq!(names(&p.first), ["helper", "web", "nas"], "by server, then by name");
        assert_eq!(p.first[2].aside, "on any server");
        assert_eq!(names(&p.off), ["db", "old"]);
        assert!(p.ordered.is_empty() && p.ha.is_empty());
        assert_eq!(p.headline(false), "3 of 5 VMs start by themselves, in no set order");
        assert_eq!(p.headline(true), "No VM starts by itself");
        // a lone server isn't named after each VM
        let mut d = pool();
        d.hosts.truncate(1);
        assert!(plan(&d, &[], &[], "").first.iter().all(|l| l.aside.is_empty()));
    }

    #[test]
    fn the_helper_vm_starts_its_list_after_the_others() {
        let list = [("u-db".to_string(), 60), ("u-nas".to_string(), 30), ("u-gone".to_string(), 0)];
        let mut d = pool();
        d.vms[4].auto_power_on = false; // (as saving the list leaves it)
        let p = plan(&d, &list, &list, "u-helper");
        assert_eq!(names(&p.first), ["helper", "web"], "the Helper VM first: the others wait for it");
        assert_eq!(p.first[0].aside, "Helper VM  ·  teco");
        assert_eq!(p.ordered.iter().map(|(l, w)| (l.name.as_str(), *w)).collect::<Vec<_>>(), [("db", 60), ("nas", 30), ("A VM that's gone", 0)]);
        assert_eq!(p.headline(false), "5 of 6 VMs start by themselves, 3 of them in order");
        // taken off and not saved yet: shown as it'll be, and not to be switched meanwhile
        let p = plan(&d, &list, &list[..1], "u-helper");
        let nas = p.first.iter().find(|l| l.name == "nas").unwrap();
        assert!(nas.on && nas.pending);
        assert!(!p.first[0].pending);
    }

    #[test]
    fn high_availability_has_an_order_of_its_own() {
        let mut d = pool();
        for (i, (ha, order)) in [("Best effort", 0), ("Restart", 2), ("", 0), ("Restart", 0), ("Restart", 2)].into_iter().enumerate() {
            (d.vms[i].ha, d.vms[i].ha_order) = (ha.into(), order);
        }
        d.vms[3].power = PowerState::Halted; // shut down: not its business
        let p = plan(&d, &[], &[], "");
        assert!(p.ha.is_empty(), "it's off");
        d.ha_on = true;
        let p = plan(&d, &[], &[], "");
        assert_eq!(p.ha.iter().map(|h| (h.0, h.1.name.as_str())).collect::<Vec<_>>(), [(1, "db"), (1, "nas"), (2, "web")]);
        assert_eq!((names(&p.first), names(&p.off)), (vec!["helper"], vec!["old"]));
        assert_eq!(p.headline(false), "4 of 5 VMs start by themselves");
    }

    #[test]
    fn what_keeps_the_helper_vm_from_starting_them() {
        let st = VmStatus::parse(r#"{"version": "2.5.0", "vm": "u-helper", "last_look": 10000}"#).unwrap();
        assert_eq!(st.vm, "u-helper");
        let vm = ("r-helper".to_string(), false);
        assert_eq!(helper_trouble(&st, 10_060, Some(&vm), false, false).unwrap().2.as_deref(), Some("r-helper"));
        assert!(helper_trouble(&st, 10_060, Some(&vm), false, true).is_none(), "the pool's switch first");
        assert!(helper_trouble(&st, 10_060, Some(&(vm.0.clone(), true)), false, false).is_none());
        assert!(helper_trouble(&st, 10_060, None, false, false).is_none(), "a machine outside the pool");
        assert!(helper_trouble(&st, 10_060, Some(&vm), true, false).unwrap().0.contains("own list"));
        assert!(helper_trouble(&st, 10_000 + 3 * 3600, Some(&(vm.0.clone(), true)), false, false).unwrap().0.ends_with("for 3 h"));
    }

    /// Read again while the Startup tab is open: each tab's changes stay, and what isn't being
    /// changed follows the pool.
    #[test]
    fn what_is_being_changed_stays_when_the_settings_are_read_again() {
        let at = |order: &[(&str, i64)], min_priority: i64| {
            let mut x = Settings::default();
            (x.order_on, x.order, x.min_priority) = (!order.is_empty(), order.iter().map(|o| (o.0.to_string(), o.1)).collect(), min_priority);
            x
        };
        let mut v = HelperView::default();
        v.take(at(&[("a", 30)], 3));
        assert!(!v.order_changed());
        // changed elsewhere, nothing being changed here
        v.take(at(&[("a", 30), ("b", 0)], 2));
        assert_eq!(v.draft, Some(at(&[("a", 30), ("b", 0)], 2)));
        // the order being changed here, the alerts elsewhere
        v.draft.as_mut().unwrap().order.swap(0, 1);
        assert!(v.order_changed());
        v.take(at(&[("a", 30), ("b", 0)], 5));
        assert_eq!(v.draft, Some(at(&[("b", 0), ("a", 30)], 5)));
        // and the other way round
        v.draft = Some(at(&[("a", 30), ("b", 0)], 3));
        v.take(at(&[("c", 10)], 5));
        assert_eq!(v.draft, Some(at(&[("c", 10)], 3)));
        assert!(!v.order_changed());
    }
}
