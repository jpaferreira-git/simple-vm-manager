//! A server's whole disk given to a VM (Add disk on the VM's Overview, Whole disk): the VM reads
//! and writes the physical disk itself, as a NAS (TrueNAS, say) wants its disks. XenCenter has
//! nothing for it: it's done by hand, in the server's shell.
//!
//! XenServer hands a disk over through storage of type udev: a folder on the server whose entries
//! are links to disks, each a disc (VDI) of that storage. "Removable storage" is one, for USB
//! drives. For the disks inside a server this app has another, "Whole disks", on FOLDER, whose
//! links are named after each disk's maker, model and serial number: a disk keeps its link (and
//! the VM keeps its disk) when the server names it otherwise after a restart (sda, sdb…).
//!
//! The pool's API can't list a server's disks, nor make those links. So, once for each server
//! (and again when a disk is put in), a command does, on the server (see `look_command`): it
//! looks at each disk, links the ones the server doesn't use itself, and leaves what it saw in the
//! server's other_config (REPORT_KEY), where the app finds it. It writes nothing on any disk. The
//! app runs it over SSH with the pool's own login (`Connection::look_at_disks`); where it can't
//! (SSH turned off, a login that isn't root), the user logs in as root on the server's console,
//! in this dialog, and a button types it there.

use crate::app::{dialog_button, dialog_buttons, dialog_window, flat_button, Look};
use crate::conn::Connection;
use crate::console::ConsoleView;
use crate::icons::paint_glyph;
use crate::model::*;
use crate::newvm::alert;
use crate::reconnect::{soft, step};
use crate::theme::Pal;
use eframe::egui::{self, pos2, vec2, Align2, CornerRadius, FontId, Key, Rect, Sense, Stroke, Ui};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Where the links are on a server.
pub const FOLDER: &str = "/srv/whole-disks";
/// The storage made on that folder.
pub const STORAGE: &str = "Whole disks";
/// The key of a server's other_config with what the command saw.
pub const REPORT_KEY: &str = "svm-whole-disks";

/// The command that looks at a server's disks, links the ones it doesn't use, and reports. One
/// line, for its root shell (over SSH, or typed on its console). `token` (letters and digits) comes back in the report, so it's
/// known to be this look's.
///
/// For each disk (sd…, nvme…; not the ones reached over a network, which other servers may use):
/// `n` is its lasting name in /dev/disk/by-id. It's then
/// - `known`, when the server already has it in "Removable storage" (a USB drive, or one linked
///   there by hand): it isn't linked again, so it can't be given twice;
/// - its link's name, when it was linked before (also while a VM has it and keeps LVM or RAID of
///   its own on it: the link stays);
/// - `used`, unless it can be opened exclusively (the kernel refuses while it, or a part of it,
///   is mounted, or part of LVM, RAID, multipath or ZFS in use) and nothing on it says it's part
///   of LVM, RAID or multipath, in use or not (a storage unplugged for now). LVM's bare label,
///   with no volume group, doesn't count: XenServer leaves one on the disk of a storage it
///   destroyed. Anything that can't be told (no lasting name, no python) counts as used;
/// - linked now, else.
///
/// Its report: the token, then for each disk "; name size model contents state" (see
/// `parse_report`).
pub fn look_command(token: &str) -> String {
    const COMMAND: &str = concat!(
        r#"(d=FOLDER; r=TOKEN; mkdir -p $d; for k in $(lsblk -dnro NAME,TRAN | grep -Ev ' (iscsi|fc|fcoe)$' | grep -Eo '^(sd|nvme)[a-z0-9]+'); do "#,
        r#"n=$(for i in $(ls /dev/disk/by-id | grep -E '^(ata|nvme|scsi|wwn)-' | grep -v -e -part -e eui); do [ "$(readlink -f /dev/disk/by-id/$i)" = /dev/$k ] && echo $i; done | head -1); "#,
        r#"u=$(lsblk -nro TYPE,FSTYPE,MOUNTPOINT /dev/$k); s=used; "#,
        r#"[ "$(echo $u)" = "disk LVM2_member" ] && [ "$(echo $(pvs --noheadings -o pv_name,vg_name /dev/$k 2>/dev/null))" = /dev/$k ] && u=disk; "#,
        r#"if [ -e /dev/xapi/block/$k ]; then s=known; elif [ -z "$n" ] || [ -z "$u" ]; then s=used; elif [ -L "$d/$n" ]; then s=$n; "#,
        r#"elif echo "$u" | grep -Eq 'LVM|raid|mpath|lvm|crypt|/|SWAP'; then s=used; "#,
        r#"elif $(command -v python3 || command -v python) -c "import os; os.open('/dev/$k', os.O_RDONLY | os.O_EXCL)" 2>/dev/null; then ln -s /dev/disk/by-id/$n $d/$n && s=$n; fi; "#,
        r#"r="$r; $(lsblk -dnrbo NAME,SIZE,MODEL /dev/$k) $(lsblk -nro TYPE,FSTYPE /dev/$k | tr ' \n' ':,') $s"; done; "#,
        r#". /etc/xensource-inventory; xe host-param-set uuid=$INSTALLATION_UUID other-config:KEY="$r" && echo Done.)"#
    );
    COMMAND.replace("FOLDER", FOLDER).replace("TOKEN", token).replace("KEY", REPORT_KEY)
}

/// A new token for a look.
pub fn new_token() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    format!("L{}", now)
}

/// What a disk is to its server, as the command saw it.
#[derive(Clone, Debug, PartialEq)]
pub enum DiskState {
    /// The server uses it itself (its system, or a storage).
    Used,
    /// In "Removable storage" already.
    Known,
    /// Linked in FOLDER, by this name.
    Linked(String),
}

/// A server's disk, as the command saw it.
#[derive(Clone, Debug, PartialEq)]
pub struct SeenDisk {
    /// What the server called it then ("sda"): it may be another's name after a restart.
    pub dev: String,
    pub size: i64,
    pub model: String,
    /// The file systems (and the like) found on it: "zfs_member", "ntfs"…
    pub contents: Vec<String>,
    /// It's divided in partitions.
    pub parts: bool,
    pub state: DiskState,
}

/// The command's report: its token, and the server's disks. None when it isn't one.
pub fn parse_report(text: &str) -> Option<(String, Vec<SeenDisk>)> {
    let mut it = text.split(';').map(str::trim);
    let token = it.next().filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric()))?.to_string();
    let disks = it
        .filter_map(|x| {
            // (lsblk leaves the model out when it has none; its spaces are "\x20")
            let w: Vec<&str> = x.split_whitespace().collect();
            let (dev, size, contents, state) = match w.len() {
                4 | 5 => (w[0], w[1].parse::<i64>().ok()?, w[w.len() - 2], w[w.len() - 1]),
                _ => return None,
            };
            let model = if w.len() == 5 { unescape(w[2]) } else { String::new() };
            // "disk:,part:zfs_member,part:,"
            let kinds: Vec<(&str, &str)> = contents.split(',').filter(|c| !c.is_empty()).map(|c| c.split_once(':').unwrap_or((c, ""))).collect();
            let mut found: Vec<String> = vec![];
            for f in kinds.iter().map(|k| k.1.trim_end_matches(':')).filter(|f| !f.is_empty()) {
                if !found.iter().any(|x| x == f) {
                    found.push(f.to_string());
                }
            }
            let state = match state {
                "used" => DiskState::Used,
                "known" => DiskState::Known,
                name => DiskState::Linked(name.to_string()),
            };
            Some(SeenDisk { dev: dev.into(), size, model, contents: found, parts: kinds.iter().any(|k| k.0 == "part"), state })
        })
        .collect();
    Some((token, disks))
}

/// lsblk's "\x20" (and the like) as the characters they are.
fn unescape(t: &str) -> String {
    let mut out = String::new();
    let mut rest = t;
    while let Some(i) = rest.find("\\x") {
        out.push_str(&rest[..i]);
        match rest.get(i + 2..i + 4).and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(b) if b.is_ascii() => {
                out.push(b as char);
                rest = &rest[i + 4..];
            }
            _ => {
                out.push_str("\\x");
                rest = &rest[i + 2..];
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// What people call a whole disk: its maker and model, from its link's name
/// ("ata-WDC_WD161KRYZ-01AGBB0_2PGXXXXX" → "WDC WD161KRYZ-01AGBB0"), or from what the server says
/// of its hardware ("ATA model WDC WD161KRYZ-01 rev 1H01 type 0" → "WDC WD161KRYZ-01"); else
/// `label`, the pool's name for it ("SCSI 0:0:0:0").
pub fn disk_name(path: &str, label: &str, hardware: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or("");
    let given = |l: &str| !l.is_empty() && !l.starts_with('/') && !["SCSI ", "USB ", "IDE ", "Unrecognised"].iter().any(|p| l.starts_with(p));
    if given(label) {
        return label.to_string(); // named by someone (or by this app, when it was given)
    }
    if path.starts_with(FOLDER) {
        let words = device_words(&format!("/dev/disk/by-id/{}", file));
        // (a SAS disk's lasting name may be just a number, "scsi-35000c500a1b2c3d4")
        if !words.trim_start_matches("wwn-0x").chars().all(|c| c.is_ascii_hexdigit()) {
            return words;
        }
    }
    if let Some(rest) = hardware.find("model ").map(|i| &hardware[i + 6..]) {
        let model = rest.split(" rev ").next().unwrap_or(rest).split(" type ").next().unwrap_or(rest).trim();
        if !model.is_empty() {
            return model.to_string();
        }
    }
    if label.is_empty() { file.to_string() } else { label.to_string() }
}

/// A linked disk's serial number, from its link's name: it's printed on the disk too, to tell two
/// of the same model apart.
pub fn serial_of(path: &str) -> Option<&str> {
    let file = path.strip_prefix(FOLDER)?.trim_start_matches('/');
    file.rsplit_once('_').map(|x| x.1).filter(|s| s.len() >= 8 && s.chars().any(|c| c.is_ascii_digit()))
}

/// What's on a disk, as far as could be seen, in words: a caution before it's given.
pub fn contents_words(x: &SeenDisk) -> String {
    let name = |f: &str| match f {
        "zfs_member" => "ZFS".to_string(),
        "ntfs" => "Windows (NTFS)".to_string(),
        "vfat" => "FAT".to_string(),
        "LVM2_member" => "LVM".to_string(),
        "linux_raid_member" => "Linux RAID".to_string(),
        f => f.to_string(),
    };
    match (x.contents.as_slice(), x.parts) {
        ([], false) => "It looked empty: no partitions or file system were seen on it.".into(),
        ([], true) => "It has partitions: there may be data on it.".into(),
        (f, _) => format!("There's something on it already: {}.", f.iter().map(|f| name(f)).collect::<Vec<_>>().join(", ")),
    }
}

impl PoolData {
    /// What the command saw on server `host` last time, if it was ever run there.
    pub fn seen_disks(&self, host: &str) -> Option<Vec<SeenDisk>> {
        parse_report(&self.host(host)?.disk_report).map(|r| r.1)
    }

    /// What the command saw of a whole disk.
    pub fn seen_of(&self, w: &WholeDisk) -> Option<SeenDisk> {
        let file = w.path.rsplit('/').next().unwrap_or("").to_string();
        let ours = w.path.starts_with(FOLDER);
        self.seen_disks(&w.host)?.into_iter().find(|x| match &x.state {
            DiskState::Linked(name) => ours && *name == file,
            _ => !ours && x.dev == file && x.size == w.size,
        })
    }

    /// The storage of server `host`'s that's on its disk `dev`: "sda", or its lasting name (a disk
    /// has several: they end in its serial number).
    fn storage_on(&self, host: &str, dev: &str) -> Option<&SrInfo> {
        let serial = dev.rsplit('_').next().filter(|x| x.len() >= 8 && x.len() < dev.len());
        let on = |device: &str| {
            let d = device.trim().rsplit('/').next().unwrap_or("");
            // ("sda3" is on "sda", "nvme0n1p3" on "nvme0n1", "ata-X-part3" on "ata-X")
            let part = |rest: &str| rest.trim_start_matches("-part").trim_start_matches('p').chars().all(|c| c.is_ascii_digit());
            d.strip_prefix(dev).map_or(false, part) || serial.map_or(false, |s| d.rsplit_once(s).map_or(false, |(_, rest)| rest.is_empty() || rest.starts_with("-part")))
        };
        self.srs.iter().find(|x| x.kind != "udev" && x.host.as_deref() == Some(host) && x.device.split(',').any(on))
    }

    /// Why a whole disk can't be given to VM `vm` now, if it can't: another VM has it, or a
    /// storage was made on it since it was linked.
    pub fn whole_taken(&self, w: &WholeDisk, vm: &str) -> Option<String> {
        if let Some(other) = &w.vm {
            return Some(if other == vm { "this VM has it".into() } else { format!("{}'s", self.vm(other).map_or("another VM", |v| v.name.as_str())) });
        }
        let file = w.path.rsplit('/').next().unwrap_or("");
        let dev = self.seen_of(w).map(|x| x.dev);
        let sr = self.storage_on(&w.host, file).or_else(|| self.storage_on(&w.host, dev.as_deref()?))?;
        Some(format!("storage {}", sr.name))
    }

    /// The disks of server `host` that it uses itself, as last seen: each one's name, and what for.
    pub fn used_disks(&self, host: &str) -> Vec<(SeenDisk, String)> {
        let seen = self.seen_disks(host).unwrap_or_default();
        seen.into_iter()
            .filter(|x| x.state == DiskState::Used)
            .map(|x| {
                let by = self.storage_on(host, &x.dev).map_or("in use by the server".to_string(), |s| format!("storage {}", s.name));
                (x, by)
            })
            .collect()
    }
}

// ---------------------------------------------------------------- the dialog

/// What the dialog is at.
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    /// Finding the server's disks: the app by itself, or with the command on its console.
    Look,
    /// The disks it has: one to give.
    Choose,
}

pub struct WholeDialog {
    pub sid: u32,
    pub vm: String,
    pub host: String,
    /// This look's (see `look_command`).
    pub token: String,
    /// The look waits for the server's report until this says to stop.
    pub stop: Arc<AtomicBool>,
    /// The command is for the user to run, on the server's console: why the app couldn't itself
    /// ("" when they asked for the console). None while it's looking.
    pub by_hand: Arc<Mutex<Option<String>>>,
    stage: Stage,
    /// Why the look failed, when it did.
    failed: Option<String>,
    /// The disk picked (its VDI).
    picked: String,
    console: Option<ConsoleView>,
    typed: bool,
}

/// What the dialog shows of its pool, read afresh each time it's drawn.
#[derive(Default)]
pub struct WholeView {
    /// The VM and the server are still there.
    pub found: bool,
    pub vm_name: String,
    pub host_name: String,
    /// The server's console (its control domain), and its system (for the demo's screen).
    pub console: Option<(String, String)>,
    pub conn: Option<Arc<dyn Connection>>,
    /// Its whole disks: each, why it can't be given (when it can't), and what was seen on it.
    pub disks: Vec<(WholeDisk, Option<String>, Option<SeenDisk>)>,
    /// Those the server uses itself, and what for.
    pub used: Vec<(SeenDisk, String)>,
}

pub enum WholeAction {
    None,
    Close,
    /// Look for the server's disks (again).
    Look,
    /// Give the VM this disk (its VDI, its name).
    Give(String, String),
}

impl Drop for WholeDialog {
    /// Closed: nothing waits for the server's report any more.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl WholeDialog {
    /// Giving a disk of server `host` to `vm`: `picked` (its VDI).
    pub fn give(sid: u32, vm: String, host: String, picked: String) -> WholeDialog {
        WholeDialog { sid, vm, host, token: new_token(), stop: Default::default(), by_hand: Default::default(), stage: Stage::Choose, failed: None, picked, console: None, typed: false }
    }

    /// Finding the disks of server `host` first.
    pub fn look(sid: u32, vm: String, host: String) -> WholeDialog {
        let mut d = WholeDialog::give(sid, vm, host, String::new());
        d.stage = Stage::Look;
        d
    }

    /// The look this dialog waits for ended: with its disks, or why not.
    pub fn looked(&mut self, result: Result<(), String>) {
        self.console = None;
        self.stage = Stage::Choose;
        self.failed = result.err();
    }

    pub fn ui(&mut self, ctx: &egui::Context, pal: &Pal, v: &WholeView) -> WholeAction {
        let mut act = WholeAction::None;
        let by_hand = self.by_hand.lock().unwrap().clone().filter(|_| self.stage == Stage::Look);
        if by_hand.is_some() && self.console.is_none() {
            if let (Some((dom0, os)), Some(conn)) = (&v.console, &v.conn) {
                self.console = Some(ConsoleView::new(self.sid, dom0.clone(), &v.host_name, os, conn.clone(), ctx.clone()).in_dialog());
            }
        }
        dialog_window(ctx, "Give a Whole Disk").show(ctx, |ui| {
            ui.set_width(if by_hand.is_some() { 620.0 } else { 460.0 });
            ui.spacing_mut().item_spacing.y = 6.0;
            match (self.stage, &by_hand) {
                (Stage::Look, None) => self.looking_ui(ui, pal, v, &mut act),
                (Stage::Look, Some(why)) => self.by_hand_ui(ui, pal, v, why, &mut act),
                (Stage::Choose, _) => self.choose_ui(ui, pal, v, &mut act),
            }
        });
        act
    }

    /// The app is looking at the server's disks by itself.
    fn looking_ui(&mut self, ui: &mut Ui, pal: &Pal, v: &WholeView, act: &mut WholeAction) {
        ui.horizontal(|ui| {
            ui.add(crate::shown::Spinner::new().size(15.0).color(pal.ink_soft));
            ui.label(egui::RichText::new(format!("Finding the disks in {}…", v.host_name)).size(15.0).strong());
        });
        soft(ui, pal, "Over SSH, with this pool's login. Nothing on the disks changes.");
        if ui.link(egui::RichText::new("Use its console instead  ›").size(12.5).color(pal.link)).clicked() {
            self.by_hand.lock().unwrap().get_or_insert_with(String::new);
        }
        ui.add_space(10.0);
        dialog_buttons(ui, |ui| {
            if dialog_button(ui, pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                *act = WholeAction::Close;
            }
        });
    }

    /// The server's console, and the command that finds its disks; `why` the app couldn't by
    /// itself.
    fn by_hand_ui(&mut self, ui: &mut Ui, pal: &Pal, v: &WholeView, why: &str, act: &mut WholeAction) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("Find the disks in {}", v.host_name)).size(15.0).strong());
            if self.typed {
                ui.add(crate::shown::Spinner::new().size(15.0).color(pal.ink_soft));
            }
        });
        if !why.is_empty() {
            alert(ui, pal, false, "The app couldn't look by itself.", why, None);
        }
        soft(ui, pal, "A command on its console finds them. Nothing on the disks changes.");
        ui.add_space(2.0);
        step(ui, pal, 1, |ui| {
            ui.label(egui::RichText::new("Click its screen below and log in as root.").color(pal.ink_soft));
        });
        let mut clicked = false;
        step(ui, pal, 2, |ui| {
            let label = if self.typed { "Type It Again" } else { "Type the Command" };
            let on = self.console.as_ref().map_or(false, |c| c.connected());
            let tip = format!("Types this, and Enter, on its console:\n\n{}", look_command(&self.token));
            if flat_button(ui, "keyboard", label, Some(pal.link), on, false, pal).on_hover_text(tip).clicked() {
                clicked = true;
            }
            let note = if self.typed { "Typed. Its disks show here once it's done." } else { "Then its disks show here." };
            ui.label(egui::RichText::new(note).size(12.0).color(pal.ink_faint));
        });
        if clicked {
            if let Some(c) = self.console.as_mut() {
                c.type_text(&format!("{}\n", look_command(&self.token)));
                self.typed = true;
            }
        }
        if let Some(c) = self.console.as_mut() {
            let h = (ui.ctx().content_rect().height() - 330.0).clamp(220.0, 360.0);
            let w = ui.available_width();
            ui.allocate_ui(vec2(w, h), |ui| {
                ui.set_min_size(vec2(w, h));
                c.ui(ui, pal, true);
            });
        }
        ui.add_space(10.0);
        // (keys typed on the console aren't the dialog's)
        let escape = !crate::console::has_focus(ui.ctx()) && ui.input(|i| i.key_pressed(Key::Escape));
        dialog_buttons(ui, |ui| {
            if dialog_button(ui, pal, "close", "Cancel", Look::Plain, true) || escape {
                *act = WholeAction::Close;
            }
        });
    }

    /// The server's disks, and what giving one means.
    fn choose_ui(&mut self, ui: &mut Ui, pal: &Pal, v: &WholeView, act: &mut WholeAction) {
        ui.label(egui::RichText::new(format!("Give '{}' a whole disk of {}", v.vm_name, v.host_name)).size(15.0).strong());
        if let Some(why) = &self.failed {
            ui.add_space(2.0);
            alert(ui, pal, true, "Couldn't find its disks.", why, None);
        }
        ui.add_space(4.0);
        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (w, why, _) in &v.disks {
                let sub = [serial_of(&w.path).map(String::from), why.clone()].into_iter().flatten().collect::<Vec<_>>().join("  ·  ");
                if disk_row(ui, pal, &w.name, w.size, &sub, self.picked == w.vdi, why.is_none()) {
                    self.picked = w.vdi.clone();
                }
            }
            for (x, by) in &v.used {
                let name = if x.model.is_empty() { &x.dev } else { &x.model };
                disk_row(ui, pal, name, x.size, by, false, false);
            }
        });
        if v.disks.is_empty() && v.used.is_empty() && self.failed.is_none() {
            soft(ui, pal, "No disks were found in it.");
        } else if !v.disks.iter().any(|d| d.1.is_none()) && self.failed.is_none() {
            soft(ui, pal, "None of its disks is free. Add one to the server, then look again.");
        }
        if ui.link(egui::RichText::new("Look again  ›").size(12.5).color(pal.link)).on_hover_text(format!("Finds the disks in {} again, as after adding one", v.host_name)).clicked() {
            *act = WholeAction::Look;
        }
        let chosen = v.disks.iter().find(|d| d.0.vdi == self.picked && d.1.is_none());
        if let Some((_, _, seen)) = chosen {
            ui.add_space(4.0);
            let there = seen.as_ref().map(|x| format!("{} ", contents_words(x))).unwrap_or_default();
            alert(ui, pal, false, "The VM can erase it.", &format!("{}What '{}' writes goes straight on the disk.", there, v.vm_name), None);
            soft(ui, pal, &format!("With it, the VM stays on {}: it can't move to another server, nor be snapshotted, copied or exported.", v.host_name));
        }
        ui.add_space(10.0);
        dialog_buttons(ui, |ui| {
            if dialog_button(ui, pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                *act = WholeAction::Close;
            }
            if dialog_button(ui, pal, "plus", "Give Disk", Look::Primary, v.found && chosen.is_some()) {
                if let Some((w, _, _)) = chosen {
                    *act = WholeAction::Give(w.vdi.clone(), w.name.clone());
                }
            }
        });
    }
}

/// A disk in the list: its name and size, and why it can't be given (`sub`).
fn disk_row(ui: &mut Ui, pal: &Pal, name: &str, size: i64, sub: &str, on: bool, enabled: bool) -> bool {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), if enabled { Sense::click() } else { Sense::hover() });
    let p = ui.painter();
    if on {
        p.rect(r, CornerRadius::same(6), pal.hover, Stroke::new(1.0_f32, pal.accent), egui::StrokeKind::Middle);
    } else if enabled && resp.hovered() {
        p.rect_filled(r, CornerRadius::same(6), pal.hover);
    }
    let at = pos2(r.min.x + 17.0, r.center().y);
    if on {
        p.circle(at, 5.0, pal.accent, Stroke::NONE);
    } else if enabled {
        p.circle_stroke(at, 5.0, Stroke::new(1.2_f32, pal.ink_faint));
    } else {
        paint_glyph(p, Rect::from_center_size(at, vec2(13.0, 13.0)), "lock", pal.ink_faint);
    }
    let ink = if enabled { pal.ink } else { pal.ink_faint };
    let right = p.text(pos2(r.max.x - 10.0, r.center().y), Align2::RIGHT_CENTER, fmt_bytes(size), FontId::proportional(12.5), if enabled { pal.ink_soft } else { pal.ink_faint }).min.x;
    let mut job = egui::text::LayoutJob::default();
    let part = |size: f32, color| egui::TextFormat { font_id: FontId::proportional(size), color, valign: egui::Align::Center, ..Default::default() };
    job.append(name, 0.0, part(13.5, ink));
    if !sub.is_empty() {
        job.append(sub, 10.0, part(12.0, pal.ink_faint));
    }
    job.wrap = egui::text::TextWrapping::truncate_at_width(right - r.min.x - 42.0);
    let g = p.layout_job(job);
    p.galley(pos2(r.min.x + 32.0, r.center().y - g.size().y / 2.0), g, ink);
    resp.on_hover_text(if sub.is_empty() { name.to_string() } else { format!("{}  ·  {}", name, sub) }).clicked() && enabled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report() {
        let r = "L17; sda 512110190592 SPCC\\x20Solid\\x20State\\x20Disk disk:LVM2_member,lvm:xfs, used; sdb 16000900661248 WDC\\x20WD161KRYZ disk:,part:,part:zfs_member, ata-WDC_WD161KRYZ_2PGXXXXX; sdc 62008590336 disk:, known; nvme0n1 256060514304 SK disk:, used";
        let (token, disks) = parse_report(r).unwrap();
        assert_eq!(token, "L17");
        assert_eq!(disks.len(), 4);
        assert_eq!((disks[0].dev.as_str(), disks[0].model.as_str(), &disks[0].state), ("sda", "SPCC Solid State Disk", &DiskState::Used));
        assert_eq!((disks[1].size, disks[1].parts, &disks[1].state), (16000900661248, true, &DiskState::Linked("ata-WDC_WD161KRYZ_2PGXXXXX".into())));
        assert_eq!(disks[1].contents, ["zfs_member"]);
        assert_eq!((disks[2].model.as_str(), disks[2].parts, &disks[2].state), ("", false, &DiskState::Known));
        assert_eq!(contents_words(&disks[1]), "There's something on it already: ZFS.");
        assert_eq!(contents_words(&disks[2]), "It looked empty: no partitions or file system were seen on it.");
        // (no disks at all, and not a report)
        assert_eq!(parse_report("L17").unwrap().1, vec![]);
        assert!(parse_report("").is_none());
        assert!(parse_report("rm -rf; sda").is_none());
    }

    /// What's typed on a root shell: one line of plain characters, with nothing the shell would
    /// take for its history ("!"), and short enough for a terminal's line.
    #[test]
    fn command() {
        let c = look_command("L17");
        assert!(c.chars().all(|x| (' '..='~').contains(&x)) && !c.contains('!'), "{}", c);
        assert!(c.len() < 2000, "{}", c.len());
        assert!(c.contains("r=L17;") && c.contains("d=/srv/whole-disks;") && c.contains("other-config:svm-whole-disks="));
        assert!(!["FOLDER", "TOKEN", "KEY"].iter().any(|x| c.contains(x)), "{}", c);
        assert!(new_token().chars().all(|x| x.is_ascii_alphanumeric()));
    }

    #[test]
    fn names() {
        assert_eq!(disk_name("/srv/whole-disks/ata-WDC_WD161KRYZ-01AGBB0_2PGXXXXX", "SCSI 0:0:0:0", "ATA model WDC WD161KRYZ-01 rev 1H01 type 0"), "WDC WD161KRYZ-01AGBB0");
        assert_eq!(disk_name("/srv/whole-disks/scsi-35000c500a1b2c3d4", "SCSI 0:0:0:0", "SEAGATE model ST4000NM0023 rev 0004 type 0"), "ST4000NM0023");
        assert_eq!(disk_name("/dev/xapi/block/sda", "SCSI 0:0:0:0", "ATA model WDC WD161KRYZ-01 rev 1H01 type 0"), "WDC WD161KRYZ-01");
        assert_eq!(disk_name("/dev/xapi/block/sda", "SCSI 0:0:0:0", ""), "SCSI 0:0:0:0");
        assert_eq!(disk_name("/dev/xapi/block/sda", "Tank", "ATA model X rev 1 type 0"), "Tank");
        assert_eq!(disk_name("/srv/whole-disks/nvme-SKHynix_HFS256GD9TNI-L2B0B_CS05N524114005F54", "Unrecognised bus type ", ""), "SKHynix HFS256GD9TNI-L2B0B");
    }

    #[test]
    fn serials() {
        assert_eq!(serial_of("/srv/whole-disks/ata-WDC_WD80EFPX-68C4ZN0_WD-CA2AK7TJ"), Some("WD-CA2AK7TJ"));
        assert_eq!(serial_of("/srv/whole-disks/scsi-35000c500a1b2c3d4"), None);
        assert_eq!(serial_of("/dev/xapi/block/sda"), None);
    }

    /// A disk that became a storage since it was linked isn't offered, by whichever of its names
    /// the storage has it.
    #[test]
    fn taken() {
        let disk = |file: &str| WholeDisk { vdi: "v".into(), sr: "w".into(), host: "h".into(), path: format!("{}/{}", FOLDER, file), size: 1 << 40, ..Default::default() };
        let pool = |device: &str, report: &str| PoolData {
            hosts: vec![HostInfo { rref: "h".into(), disk_report: report.into(), ..Default::default() }],
            srs: vec![SrInfo { rref: "s".into(), name: "Data".into(), kind: "ext".into(), host: Some("h".into()), device: device.into(), ..Default::default() }],
            vms: vec![VmInfo { rref: "other".into(), name: "NAS".into(), ..Default::default() }],
            ..Default::default()
        };
        let w = disk("ata-WDC_WD80_VK0ABCDE1");
        let report = "L1; sdb 1099511627776 WDC disk:, ata-WDC_WD80_VK0ABCDE1; sdc 5 X disk:LVM2_member, used";
        let why = |device: &str| pool(device, report).whole_taken(&w, "vm");
        assert_eq!(why("/dev/disk/by-id/ata-WDC_WD80_VK0ABCDE1-part1").as_deref(), Some("storage Data"));
        assert_eq!(why("/dev/disk/by-id/scsi-SATA_WDC_WD80_VK0ABCDE1").as_deref(), Some("storage Data"));
        assert_eq!(why("/dev/sdb").as_deref(), Some("storage Data"));
        assert_eq!(why("/dev/sdb1").as_deref(), Some("storage Data"));
        assert_eq!(why("/dev/sda3"), None);
        assert_eq!(why("/dev/disk/by-id/ata-WDC_WD80_VK0ZZZZZ9-part3"), None);
        assert_eq!(why(""), None);
        // another VM's, or this one's
        let d = pool("", report);
        assert_eq!(d.whole_taken(&WholeDisk { vm: Some("other".into()), ..w.clone() }, "vm").as_deref(), Some("NAS's"));
        assert_eq!(d.whole_taken(&WholeDisk { vm: Some("vm".into()), ..w.clone() }, "vm").as_deref(), Some("this VM has it"));
        // and those the server uses: by which storage
        assert_eq!(pool("/dev/sdc", report).used_disks("h")[0].1, "storage Data");
        assert_eq!(d.used_disks("h")[0].1, "in use by the server");
    }
}
