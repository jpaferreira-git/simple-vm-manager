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
//! A server still waiting for the share at its old address may not let go of it: then the dialog
//! comes back saying which, with the command that frees it (to copy, and run on that server's
//! Console), and Reconnect to try again.

use crate::app::{dialog_button, dialog_buttons, dialog_window, field_label, flat_button, text_field, Look};
use crate::conn::LET_GO_SECS;
use crate::model::address_problem;
use crate::newvm::alert;
use crate::theme::Pal;
use eframe::egui::{self, FontId, Key, Rounding, Stroke, Ui};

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
    /// The last try stopped at a server that didn't let go of it.
    pub held: Option<Held>,
    copied: bool,
}

/// A server that didn't let go of the storage (see `ReconnectDialog::held`).
pub struct Held {
    /// Its name and reference.
    pub host: String,
    pub host_ref: String,
    /// What frees it, run on its Console (a share mounted as files); None: restart it.
    pub command: Option<String>,
    /// The other servers had it mounted again.
    pub others_back: bool,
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
    /// Where it's mounted on a server, by its UUID.
    pub uuid: String,
    /// Reconnect (or Repair) is under way for it now.
    pub busy: bool,
}

pub enum ReconnectAction {
    None,
    Close,
    /// Reconnect, with this new address for its server.
    Go(Option<String>),
    /// Open this server's Console (the dialog closes).
    Console(String),
}

impl ReconnectDialog {
    pub fn new(sid: u32, sr: String, name: String, was: String) -> ReconnectDialog {
        ReconnectDialog { sid, sr, name, address: was.clone(), was, editing: false, focus: false, open: false, held: None, copied: false }
    }

    /// Back after a try that a server didn't let go of: saying which, and how to free it; with
    /// the new address asked for that time, if one was.
    pub fn after(mut self, held: Held, address: Option<String>) -> ReconnectDialog {
        self.held = Some(held);
        if let Some(a) = address {
            self.editing = true;
            self.address = a;
        }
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
        dialog_window(ctx, "Reconnect Storage").show(ctx, |ui| {
            ui.set_width(460.0);
            ui.spacing_mut().item_spacing.y = 6.0;
            if let Some(h) = &self.held {
                held_ui(ui, ctx, pal, h, &self.name, &mut self.copied);
            } else {
                ui.label(egui::RichText::new(format!("Reconnect '{}'?", self.name)).size(15.0).strong());
                let look = if self.was.is_empty() { String::new() } else { format!(", looking up {}'s address afresh", self.was) };
                soft(ui, pal, &format!("Each server unmounts it and mounts it again{}. For storage that stops answering, as after its server's address changed.", look));
            }
            if let (Some(s), None) = (&v.stuck, &self.held) {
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
                let steps = [
                    "Stops what the pool is still doing to it, such as a rescan waiting for it.".to_string(),
                    format!("Unmounts it from {}.", order),
                    "Mounts it again, on the pool's coordinator first, then on the others.".to_string(),
                    format!(
                        "If a server doesn't let go of it within {} minutes, it stops there and the others get it back. Then, on that server's Console, run umount -f -l /run/sr-mount/{} and Reconnect again; if that doesn't help, restart that server.",
                        LET_GO_SECS / 60,
                        if v.uuid.is_empty() { "<its UUID>" } else { v.uuid.as_str() }
                    ),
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
                let close = if self.held.is_some() { "Close" } else { "Cancel" };
                if dialog_button(ui, pal, "close", close, Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                    act = ReconnectAction::Close;
                }
                let label = if v.busy { "Working…" } else if self.held.is_some() { "Try Again" } else { "Reconnect" };
                if dialog_button(ui, pal, "connect", label, Look::Primary, can) {
                    act = ReconnectAction::Go(self.editing.then(|| self.address.trim().to_string()));
                }
                if let Some(h) = self.held.as_ref().filter(|h| h.command.is_some()) {
                    if dialog_button(ui, pal, "console", "Open Its Console", Look::Plain, true) {
                        act = ReconnectAction::Console(h.host_ref.clone());
                    }
                }
            });
        });
        act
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

/// The server that didn't let go of it, and how to free it: the command to run on its Console
/// (with Copy), or restart it.
fn held_ui(ui: &mut Ui, ctx: &egui::Context, pal: &Pal, h: &Held, name: &str, copied: &mut bool) {
    ui.label(egui::RichText::new(format!("{} didn't let go of '{}'", h.host, name)).size(15.0).strong());
    let others = if h.others_back { " The other servers have it mounted again." } else { "" };
    soft(ui, pal, &format!("It's still waiting for the share where it mounted it, so it couldn't be unmounted there within {} minutes.{}", LET_GO_SECS / 60, others));
    let Some(cmd) = &h.command else {
        soft(ui, pal, &format!("Restart {} (its VMs on other storage move to other servers first), then try again.", h.host));
        return;
    };
    soft(ui, pal, "To free it, run this on its Console, then try again:");
    egui::Frame::none().fill(pal.rail).stroke(Stroke::new(1.0_f32, pal.border)).rounding(Rounding::same(6.0)).inner_margin(egui::Margin::symmetric(8.0, 5.0)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if *copied { "Copied" } else { "Copy" };
                if flat_button(ui, "copy", label, Some(pal.link), true, false, pal).on_hover_text("Copy the command, to paste in the server's Console (its Actions menu can type the clipboard)").clicked() {
                    ctx.copy_text(cmd.clone());
                    *copied = true;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(cmd).font(FontId::monospace(12.0)).color(pal.ink)).wrap());
                });
            });
        });
    });
    ui.label(egui::RichText::new(format!("If that doesn't help, restart {}.", h.host)).size(12.5).color(pal.ink_faint));
}

fn soft(ui: &mut Ui, pal: &Pal, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).color(pal.ink_soft)).wrap());
}
