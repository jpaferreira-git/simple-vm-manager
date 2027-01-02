//! Reconnect, for storage the servers reach over the network (from its page, or its menu in the
//! tree): each server unmounts it and mounts it again, so each looks the share's address up
//! afresh. It's what XenCenter's Detach then Repair do, in one go: for a share whose server got
//! a new IP address (a server keeps the address it looked up when it mounted the share, and
//! waits for it there for ever: a Rescan never ends), or that went away and came back.
//!
//! An NFS share's address can be changed on the way (for one added by its IP address): its
//! connections are made again with the new one, its disks untouched.
//!
//! The running VMs with a disk on it hold it: they're named, and have to be shut down first.
//!
//! Once it's started, the dialog follows it, server by server (the pool unmounts storage from
//! one server at a time). A server still waiting for the share at its old address doesn't let
//! go: after SLOW_SECS the dialog says so, and shows that server's console right there, with a
//! button that types the command that frees it; once the server lets go, it goes on by itself.
//! Closed, it goes on in the background (Activities); Reconnect… on the storage shows it again,
//! and it comes back by itself when a server needs freeing.

use crate::app::{dialog_button, dialog_buttons, dialog_window, field_label, flat_button, text_field, Look};
use crate::conn::{Connection, Live, LiveServer, ReconnectLive, Stage, Step, SLOW_SECS};
use crate::console::ConsoleView;
use crate::icons::paint_glyph;
use crate::model::address_problem;
use crate::newvm::alert;
use crate::theme::Pal;
use eframe::egui::{self, vec2, FontId, Key, Rect, Sense, Stroke, Ui};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct ReconnectDialog {
    pub sid: u32,
    pub sr: String,
    pub name: String,
    /// Its server's name or address now ("nas.lan"); empty when it can't be changed here.
    pub was: String,
    /// The address typed, once Change address is clicked.
    address: String,
    editing: bool,
    focus: bool,
    /// "What it does" shown.
    open: bool,
    /// From Reconnect on: how far it is.
    pub live: Option<ReconnectLive>,
    /// The new address asked for, that time.
    pub asked: Option<String>,
    /// How it ended, once it has.
    pub ended: Option<Ended>,
    /// The console of the server being freed.
    console: Option<ConsoleView>,
    /// The command was typed on that server's console (which, when).
    typed: Option<(String, Instant)>,
}

/// How Reconnect ended, said in the dialog.
pub struct Ended {
    pub ok: bool,
    /// Its headline ("Reconnected 'TrueNAS'"), and what to know or do then (may be empty).
    pub title: String,
    pub text: String,
}

/// What the dialog shows of its pool, read afresh each time it's drawn.
#[derive(Default)]
pub struct ReconnectView {
    /// It's still there (not forgotten meanwhile).
    pub found: bool,
    /// The running VMs with a disk (or disc) on it: they hold it.
    pub users: Vec<String>,
    /// What has been waiting for it, and since when, in words ("A rescan has been waiting for it
    /// since 09:20."), when something has for long.
    pub stuck: Option<String>,
    /// The servers it's unmounted from, in that order (the coordinator last, named so).
    pub order: Vec<String>,
    /// Repair (or a Reconnect this dialog isn't following) is under way for it now.
    pub busy: bool,
    /// What frees a server still waiting for the share, run on its console: for a share mounted
    /// as files (NFS, SMB, ISO libraries); None: restarting it does.
    pub command: Option<String>,
    /// Each server's console: its control domain, and its system (for the demo's screen).
    pub consoles: HashMap<String, (String, String)>,
    pub conn: Option<Arc<dyn Connection>>,
}

pub enum ReconnectAction {
    None,
    /// Close the dialog (what's under way goes on).
    Close,
    /// Reconnect, with this new address for its server.
    Go(Option<String>),
    /// Stop: the servers it was taken off get it back.
    Stop,
}

impl ReconnectDialog {
    pub fn new(sid: u32, sr: String, name: String, was: String) -> ReconnectDialog {
        ReconnectDialog { sid, sr, name, address: was.clone(), was, editing: false, focus: false, open: false, live: None, asked: None, ended: None, console: None, typed: None }
    }

    /// Following a Reconnect under way.
    pub fn following(mut self, live: ReconnectLive, asked: Option<String>) -> ReconnectDialog {
        self.live = Some(live);
        self.asked = asked;
        self
    }

    /// Opened with the address being changed (for a check's screenshot).
    pub fn editing(mut self) -> ReconnectDialog {
        self.editing = true;
        self.address = "10.20.0.15".into();
        self
    }

    /// Opened with what it does shown (for a check's screenshot).
    pub fn explained(mut self) -> ReconnectDialog {
        self.open = true;
        self
    }

    pub fn ui(&mut self, ctx: &egui::Context, pal: &Pal, v: &ReconnectView) -> ReconnectAction {
        let mut act = ReconnectAction::None;
        let live: Option<Live> = self.live.as_ref().map(|l| l.lock().unwrap().clone());
        // the server to free (its console shown) while it's under way
        let freeing = live.as_ref().filter(|_| self.ended.is_none()).and_then(|l| l.stuck().cloned());
        let console = freeing.as_ref().filter(|_| v.command.is_some()).and_then(|x| v.consoles.get(&x.host).map(|c| (x.host.clone(), x.name.clone(), c.clone())));
        match (&console, &v.conn) {
            (Some((_, name, (dom0, os))), Some(conn)) => {
                if self.console.as_ref().map_or(true, |c| &c.vm != dom0) {
                    self.console = Some(ConsoleView::new(self.sid, dom0.clone(), name, os, conn.clone(), ctx.clone()).in_dialog());
                }
            }
            _ => self.console = None,
        }
        dialog_window(ctx, "Reconnect Storage").show(ctx, |ui| {
            ui.set_width(if self.console.is_some() { 620.0 } else { 460.0 });
            ui.spacing_mut().item_spacing.y = 6.0;
            match &live {
                None => self.ask_ui(ui, pal, v, &mut act),
                Some(l) => self.follow_ui(ui, pal, v, l, freeing.as_ref(), &mut act),
            }
        });
        act
    }

    /// Before it starts: what it does, and Reconnect.
    fn ask_ui(&mut self, ui: &mut Ui, pal: &Pal, v: &ReconnectView, act: &mut ReconnectAction) {
        ui.label(egui::RichText::new(format!("Reconnect '{}'?", self.name)).size(15.0).strong());
        let look = if self.was.is_empty() { String::new() } else { format!(", looking up {}'s address afresh", self.was) };
        soft(ui, pal, &format!("Each server unmounts it and mounts it again{}. For storage that stops answering, as after its server's address changed.", look));
        if let Some(s) = &v.stuck {
            ui.add_space(2.0);
            alert(ui, pal, false, "Not answering.", s, None);
        }
        if !v.users.is_empty() {
            ui.add_space(2.0);
            let text = format!("{}. The servers can't let go of storage that a running VM's disks are on: shut {} down first (a VM that hangs, with Force Shut Down).", v.users.join(", "), if v.users.len() == 1 { "it" } else { "them" });
            alert(ui, pal, true, if v.users.len() == 1 { "A VM uses it:" } else { "These VMs use it:" }, &text, None);
        }
        if !self.was.is_empty() {
            ui.add_space(4.0);
            self.address_ui(ui, pal, v.busy);
        }
        ui.add_space(4.0);
        let text = if self.open { "Hide what it does" } else { "What it does  ›" };
        if ui.link(egui::RichText::new(text).size(12.5).color(pal.link)).clicked() {
            self.open = !self.open;
        }
        if self.open {
            let order = match v.order.len() {
                0 => "every server it's mounted on".to_string(),
                1 => v.order[0].clone(),
                n => format!("{}, then {}", v.order[..n - 1].join(", "), v.order[n - 1]),
            };
            let free = if v.command.is_some() {
                "this window shows that server's console, with a button that types the command that frees it; then it goes on by itself"
            } else {
                "this window says which; restarting that server frees it"
            };
            let steps = [
                "Stops what the pool is still doing to it, such as a rescan waiting for it.".to_string(),
                format!("Unmounts it from {}, one at a time.", order),
                "Mounts it again, on the pool's coordinator first, then on the others.".to_string(),
                format!("A server still waiting for the share at its old address doesn't let go of it: {}.", free),
            ];
            for (i, s) in steps.iter().enumerate() {
                ui.horizontal_top(|ui| {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(format!("{}.", i + 1)).size(12.5).color(pal.ink_faint));
                    ui.add(egui::Label::new(egui::RichText::new(s).size(12.5).color(pal.ink_soft)).wrap());
                });
            }
        }
        ui.add_space(10.0);
        let problem = if self.editing { address_problem(&self.address, &self.was) } else { None };
        let can = v.found && v.users.is_empty() && problem.is_none() && !v.busy;
        dialog_buttons(ui, |ui| {
            if dialog_button(ui, pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                *act = ReconnectAction::Close;
            }
            if dialog_button(ui, pal, "connect", if v.busy { "Working…" } else { "Reconnect" }, Look::Primary, can) {
                *act = ReconnectAction::Go(self.editing.then(|| self.address.trim().to_string()));
            }
        });
    }

    /// Under way, or over: each server as it goes, and how to free one that doesn't let go.
    fn follow_ui(&mut self, ui: &mut Ui, pal: &Pal, v: &ReconnectView, l: &Live, freeing: Option<&LiveServer>, act: &mut ReconnectAction) {
        // (whether it went well, once it ended)
        let ended = self.ended.as_ref().map(|e| e.ok);
        let (title, text) = match &self.ended {
            Some(e) => (e.title.clone(), e.text.clone()),
            None => {
                // (how long, on the stages with no server's row going)
                let took = l.stage_since.map(|t| t.elapsed().as_secs()).map(|s| format!("  {}:{:02}", s / 60, s % 60)).unwrap_or_default();
                let text = match l.stage {
                    Stage::Stopping => format!("Stopping what the pool is still doing to it…{}", took),
                    Stage::Unmounting if l.stop => "Stopping: the servers it was taken off get it back.".to_string(),
                    Stage::Unmounting => "Each server unmounts it, one at a time.".to_string(),
                    Stage::Readdressing => format!("Giving it the new address, {}…{}", self.asked.as_deref().unwrap_or(""), took),
                    Stage::Mounting => "Mounting it again on each server, the coordinator first.".to_string(),
                    Stage::Ended => "Finishing…".to_string(),
                };
                (format!("Reconnecting '{}'…", self.name), text)
            }
        };
        let over = ended.is_some() || l.stage == Stage::Ended;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(title).size(15.0).strong());
            if !over {
                ui.add(crate::shown::Spinner::new().size(15.0).color(pal.ink_soft));
            }
        });
        if !text.is_empty() {
            soft(ui, pal, &text);
        }
        ui.add_space(4.0);
        for x in &l.servers {
            server_row(ui, pal, x, freeing.map_or(false, |f| f.host == x.host), over, l.stage);
        }
        if let Some(x) = freeing {
            ui.add_space(6.0);
            self.free_ui(ui, pal, v, x);
        }
        if !over {
            crate::shown::repaint_after(ui.ctx(), Duration::from_millis(250)); // the times, and the next step
        }
        ui.add_space(10.0);
        // (keys typed on the console aren't the dialog's)
        let escape = !crate::console::has_focus(ui.ctx()) && ui.input(|i| i.key_pressed(Key::Escape));
        dialog_buttons(ui, |ui| {
            if dialog_button(ui, pal, "close", "Close", Look::Plain, true) || escape {
                *act = ReconnectAction::Close;
            }
            match ended {
                Some(false) => {
                    if dialog_button(ui, pal, "retry", "Try Again", Look::Primary, v.found && v.users.is_empty()) {
                        *act = ReconnectAction::Go(self.asked.clone());
                    }
                }
                Some(_) => {}
                None if l.stage == Stage::Unmounting || l.stage == Stage::Stopping => {
                    let label = if l.stop { "Stopping…" } else { "Stop" };
                    if dialog_button(ui, pal, "revert", label, Look::Plain, !l.stop) {
                        *act = ReconnectAction::Stop;
                    }
                }
                None => {}
            }
        });
    }

    /// A server that hasn't let go: why, and its console with the command that frees it.
    fn free_ui(&mut self, ui: &mut Ui, pal: &Pal, v: &ReconnectView, x: &LiveServer) {
        let Some(cmd) = &v.command else {
            alert(ui, pal, false, &format!("{} hasn't let go of it.", x.name), &format!("If it doesn't in a few minutes, Stop, restart {} (its VMs on other storage move to other servers first), then Reconnect again.", x.name), None);
            return;
        };
        let typed = self.typed.as_ref().filter(|t| t.0 == x.host).map(|t| t.1);
        // typed, started again, and stuck once more: the command didn't free it
        let still = x.retries > 0 && x.since.elapsed() >= Duration::from_secs(SLOW_SECS);
        let headline = if still { format!("{} is still stuck.", x.name) } else { format!("{} is stuck on the share's old address.", x.name) };
        ui.label(egui::RichText::new(headline).size(13.5).strong().color(pal.ink));
        if still {
            soft(ui, pal, &format!("Look at its screen below: the command has to run after logging in as root. If it did run and {} still doesn't let go, Stop and restart that server.", x.name));
        }
        let mut clicked = false;
        step(ui, pal, 1, |ui| {
            ui.label(egui::RichText::new("Click its screen below and log in as root.").color(pal.ink_soft));
        });
        step(ui, pal, 2, |ui| {
            let label = if typed.is_some() { "Type It Again" } else { "Type the Command" };
            let tip = format!("Types {} and Enter on its console", cmd);
            if flat_button(ui, "keyboard", label, Some(pal.link), self.console.as_ref().map_or(false, |c| c.connected()), false, pal).on_hover_text(tip).clicked() {
                clicked = true;
            }
            ui.add(egui::Label::new(egui::RichText::new(cmd).font(FontId::monospace(11.5)).color(pal.ink_faint)).truncate());
        });
        let note = match typed {
            Some(_) if !still => format!("Typed. It goes on by itself once {} lets go.", x.name),
            Some(_) => String::new(),
            None => format!("It frees the storage on {}; then Reconnect goes on by itself.", x.name),
        };
        if !note.is_empty() {
            ui.label(egui::RichText::new(note).size(12.0).color(pal.ink_faint));
        }
        if clicked {
            if let Some(c) = self.console.as_mut() {
                c.type_text(&format!("{}\n", cmd));
                self.typed = Some((x.host.clone(), Instant::now()));
                if let Some(l) = &self.live {
                    if let Some(s) = l.lock().unwrap().servers.iter_mut().find(|s| s.host == x.host) {
                        s.freed = Some(Instant::now());
                    }
                }
            }
        }
        if let Some(c) = self.console.as_mut() {
            let h = (ui.ctx().content_rect().height() - 430.0).clamp(220.0, 360.0);
            let w = ui.available_width();
            ui.allocate_ui(vec2(w, h), |ui| {
                ui.set_min_size(vec2(w, h));
                c.ui(ui, pal, true);
            });
        }
    }

    /// "Address: nas.lan  ·  Change address ›"; once clicked, a box to type the new one.
    fn address_ui(&mut self, ui: &mut Ui, pal: &Pal, busy: bool) {
        if !self.editing {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Address:").color(pal.ink_soft));
                ui.label(&self.was);
                ui.add_space(6.0);
                if !busy && ui.link(egui::RichText::new("Change address  ›").size(12.5).color(pal.link)).clicked() {
                    self.editing = true;
                    self.focus = true;
                }
            });
            return;
        }
        ui.horizontal(|ui| {
            field_label(ui, "New address:", 92.0);
            let r = ui.add_enabled_ui(!busy, |ui| text_field(ui, pal, &mut self.address, 220.0, false)).inner;
            if std::mem::take(&mut self.focus) {
                r.request_focus();
            }
            if !busy && ui.link(egui::RichText::new("Keep it").size(12.5).color(pal.link)).clicked() {
                self.editing = false;
                self.address = self.was.clone();
            }
        });
        ui.horizontal(|ui| {
            ui.add_space(92.0 + ui.spacing().item_spacing.x);
            let note = match address_problem(&self.address, &self.was) {
                Some(p) if !(p.starts_with("That's") && self.address.trim() == self.was) => p.to_string(),
                _ => format!("Instead of {}. Its disks stay as they are: only where the servers look for it changes.", self.was),
            };
            ui.add(egui::Label::new(egui::RichText::new(note).size(12.0).color(pal.ink_faint)).wrap());
        });
    }
}

/// A server's row: a sign, its name, and how it's doing (with how long, while it's at it).
fn server_row(ui: &mut Ui, pal: &Pal, x: &LiveServer, freeing: bool, over: bool, stage: Stage) {
    let secs = x.since.elapsed().as_secs();
    let took = format!("{}:{:02}", secs / 60, secs % 60);
    // (sign, words, their colour)
    let (sign, words, ink) = match &x.step {
        Step::Mounted if over => ("dot", "as it was".to_string(), pal.ink_faint),
        Step::Mounted => ("dot", "waits its turn".to_string(), pal.ink_faint),
        Step::LettingGo if freeing => ("warning", format!("stuck  ·  {}", took), pal.red),
        Step::LettingGo => ("spin", format!("unmounting…  {}", took), pal.ink_soft),
        Step::Unmounted if over => ("warning", "unmounted".to_string(), pal.orange),
        Step::Unmounted if stage == Stage::Mounting => ("dot", "unmounted, waits its turn".to_string(), pal.ink_faint),
        Step::Unmounted => ("check-faint", "unmounted".to_string(), pal.ink_soft),
        Step::Mounting => ("spin", format!("mounting…  {}", took), pal.ink_soft),
        Step::Back => ("check", "mounted again".to_string(), pal.green),
        Step::Held => ("error", "didn't let go: still mounted".to_string(), pal.red),
        Step::Failed(_) => ("error", "couldn't mount it".to_string(), pal.red),
    };
    let row = ui.horizontal(|ui| {
        ui.add_space(4.0);
        let (r, _) = ui.allocate_exact_size(vec2(16.0, 18.0), Sense::hover());
        let at = Rect::from_center_size(r.center(), vec2(14.0, 14.0));
        match sign {
            "spin" => {
                ui.put(at, crate::shown::Spinner::new().size(13.0).color(pal.ink_soft));
            }
            "dot" => {
                ui.painter().circle_stroke(r.center(), 4.0, Stroke::new(1.2_f32, pal.ink_faint));
            }
            "check-faint" => paint_glyph(ui.painter(), at, "check", pal.ink_faint),
            "check" => paint_glyph(ui.painter(), at, "check", pal.green),
            "warning" => paint_glyph(ui.painter(), at, "warning", ink),
            _ => paint_glyph(ui.painter(), at, "error", pal.red),
        }
        ui.label(egui::RichText::new(&x.name).color(pal.ink));
        if x.coordinator {
            ui.label(egui::RichText::new("coordinator").size(12.0).color(pal.ink_faint));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(words).size(12.5).color(ink));
        });
    });
    if let Step::Failed(why) = &x.step {
        row.response.on_hover_text(why);
    }
}

/// A numbered step of what to do on a server's console.
pub(crate) fn step(ui: &mut Ui, pal: &Pal, n: u32, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        let (r, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
        ui.painter().circle_filled(r.center(), 9.0, pal.rail);
        ui.painter().circle_stroke(r.center(), 9.0, Stroke::new(1.0_f32, pal.border));
        ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, n.to_string(), FontId::proportional(11.5), pal.ink_soft);
        ui.add_space(2.0);
        add(ui);
    });
}

pub(crate) fn soft(ui: &mut Ui, pal: &Pal, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).color(pal.ink_soft)).wrap());
}

/// A uuid as XAPI makes them (8-4-4-4-12 hex digits): what may be typed on a server's root shell
/// in a command.
pub fn is_uuid(u: &str) -> bool {
    let b = u.as_bytes();
    b.len() == 36 && b.iter().enumerate().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { *c == b'-' } else { c.is_ascii_hexdigit() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_uuid_is_typed() {
        assert!(is_uuid("0f5a3c1e-8a7b-4c2d-9e10-2b3c4d5e6f70"));
        for u in ["", "0f5a3c1e-8a7b-4c2d-9e10-2b3c4d5e6f7", "0f5a3c1e-8a7b-4c2d-9e10-2b3c4d5e6f70; reboot", "0f5a3c1e 8a7b-4c2d-9e10-2b3c4d5e6f70", "../../../../../../root-x-4c2d-9e10-x"] {
            assert!(!is_uuid(u), "{}", u);
        }
    }
}
