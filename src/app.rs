//! The main window: menus, toolbar, foldable sidebar with the resource tree, header, tabs, dialogs.
//! Every colour comes from the light or dark palette (theme.rs).

use crate::conn::*;
use crate::console::{self, ConsoleView};
use crate::alerts::{AlertSettings, Severity, Watched, XenMessage};
use crate::history::{Records, Span};
use crate::ipconf::{IpAction, IpChange, IpDialog};
use crate::isolib::{mount_trouble, IsoAction, IsoDialog, MountTrouble};
use crate::license::{LicenseAction, LicenseDialog, LicenseView};
use crate::wholedisk::{WholeAction, WholeDialog, WholeView};
use crate::reconnect::{Ended, ReconnectAction, ReconnectDialog, ReconnectView};
use crate::newnet::{Editing, NetworkAction, NetworkDialog, PoolCards};
use crate::newsr::{Guest, StorageAction, StorageDialog};
use crate::newvm::{NewVmAction, NewVmDialog};
use crate::movevm::{migrate_to, MoveAction, MoveDialog, MoveManyAction, MoveManyDialog};
use crate::pool_update::{PlanSr, PlanVm, PoolUpdateAction, PoolUpdateDialog, PoolView, UpdateRun};
use crate::update_schedule::{self, Scheduled, Turn};
use crate::pool_upgrade::{UpHost, UpgradeAction, UpgradeDialog, UpgradeRun, UpgradeView};
use crate::upload::{UploadAction, UploadDialog};
use crate::xva::{ExportAction, ExportDialog, ExportManyAction, ExportManyDialog, Exported};
use crate::vmss::{EditAction, ListAction, PickAction, PickDialog, SchedNews, SchedPool, ScheduleDialog};
use details::FieldRecords;
use snapshots::SnapView;
use crate::secrets;
use crate::update;
use crate::icons::*;
use crate::model::*;
use crate::theme::{self, Edge, Pal, ThemeMode};
use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, FontFamily, FontId, Key, Modifiers, Rect, Sense, Stroke, Ui};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod alerts;
mod details;
mod host_overview;
mod overview;
mod performance;
mod advisor_page;
mod helper_page;
mod snapshots;
mod startup_page;
mod convert_page;
mod tools;
use alerts::{AlertsView, MessageCache, RulesAct, RulesDialog};
use overview::{OverviewEdit, Thumb};

pub const REFRESH_MS: u64 = 15_000; // XenConnection.HEARTBEAT_INTERVAL
pub const RECONNECT_FIRST_MS: u64 = 5_000; // XenConnection.RECONNECT_SHORT_TIMEOUT_MS
pub const RECONNECT_LATER_MS: u64 = 120_000; // XenConnection.RECONNECT_HOST_TIMEOUT_MS
pub const FETCH_TIMEOUT_MS: u64 = 30_000; // estimated
/// After the computer wakes up, a server that doesn't answer is tried at the short delay for this
/// long (the network takes a moment to come back).
const WOKE_RETRY_SHORT: Duration = Duration::from_secs(120);
/// Between two ticks, the wall clock went this much further than the monotonic one (Linux and
/// macOS don't count sleep in `Instant`)...
const SLEPT_DRIFT: Duration = Duration::from_secs(5);
/// ...or this much time passed at all (Windows counts it; the app otherwise ticks every minute at
/// most, while its window can't be seen).
const SLEPT_GAP: Duration = Duration::from_secs(150);

/// Whether the computer slept between two ticks, each on the monotonic and the wall clock.
/// Mistaking a long pause for sleep only makes the servers be looked at a little earlier.
fn slept(then: (Instant, SystemTime), now: (Instant, SystemTime)) -> bool {
    let mono = now.0.duration_since(then.0);
    let wall = now.1.duration_since(then.1).unwrap_or_default();
    mono >= SLEPT_GAP || wall > mono + SLEPT_DRIFT
}

/// How long till a pool is read again: REFRESH_MS, or a minute while the window can't be seen
/// (see shown.rs).
fn refresh_every() -> Duration {
    if crate::shown::hidden() {
        crate::shown::HIDDEN_TICK
    } else {
        Duration::from_millis(REFRESH_MS)
    }
}

/// With nothing due, the app still looks again this often while its window is seen (what's shown
/// as "… ago" moves on); while it can't be seen, every `shown::HIDDEN_TICK`.
const LOOK_EVERY: Duration = Duration::from_millis(REFRESH_MS);
/// How often a pool's updates are read (see `poll_pool_updates`).
const POOL_UPDATES_EVERY: Duration = Duration::from_secs(900);
const RAIL_WIDTH: f32 = 46.0;

#[derive(Clone, Copy, PartialEq, Debug)]
enum ConnState {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
}

struct ServerEntry {
    id: u32,
    conn: Arc<dyn Connection>,
    data: Option<PoolData>,
    state: ConnState,
    error: Option<String>,
    next_refresh: Instant,
    fetching: bool,
    /// When the fetch under way began: a re-read asked for since (next_refresh later than this)
    /// is done right after it, as what it brings may be from before what was asked about.
    fetch_started: Instant,
    ever: bool,
    failures: u32,
    /// VMs with a power action under way: what's being done ("Starting…") and the action.
    busy: HashMap<String, (String, &'static str)>,
    /// Once the first login works: (true, password) keeps the password in the keychain and
    /// reconnects at startup; (false, _) forgets any saved one. None: leave things as they are.
    pending_save: Option<(bool, String)>,
    /// Its pool's coordinator, as last seen (kept in a file): its name and where its Wake-on-LAN
    /// signal goes, to turn it on when it's off and can't be asked.
    wake: Option<(String, WakeTarget)>,
}

/// A server told to turn on, till it answers (see `check_waking`).
struct Waking {
    sid: u32,
    /// Which (None: a connection's own server, known only from the last time it answered).
    host: Option<String>,
    name: String,
    since: Instant,
    log: usize,
}

/// How long a server told to turn on is waited for, and after how long that's longer than usual.
const WAKE_LIMIT: Duration = Duration::from_secs(15 * 60);
const WAKE_SLOW_MIN: u64 = 10;

impl ServerEntry {
    /// "–  Logged in as root", after the connection's name in the tree.
    fn login_note(&self) -> String {
        format!("–  Logged in as {}", self.conn.username())
    }

    fn name(&self) -> String {
        match &self.data {
            Some(d) if !d.name.is_empty() => d.name.clone(),
            Some(d) if d.hosts.len() == 1 => d.hosts[0].name.clone(),
            _ => self.conn.hostname(),
        }
    }
}

enum Msg {
    Fetched(u32, Result<PoolData, ApiError>),
    /// A pool's Helper VM (helper_page.rs): its heartbeat and the Advisor's checklist, its
    /// settings read, a job done.
    HelperState { sid: u32, result: Result<(String, String, String), ApiError> },
    HelperRead { sid: u32, result: Result<String, ApiError> },
    HelperDone { sid: u32, log: Option<usize>, what: helper_page::Did, result: Result<String, ApiError> },
    /// VM Conversion's background work (convert_page.rs).
    Convert(convert_page::ConvMsg),
    /// A server's tool's job ended (see tools.rs), and what the system's chooser gave its dialog.
    ToolDone { sid: u32, key: String, log: usize, failed: String, then: tools::ToolThen, result: Result<String, ApiError> },
    ToolPicked(Option<PathBuf>),
    /// A Details tab's every field, read (`key`: "vm:<ref>", "host:<ref>", "pool:").
    Records { sid: u32, key: String, result: Result<Vec<(String, serde_json::Value)>, ApiError> },
    /// A network card's address (and hostname) changed, or not.
    IpDone { sid: u32, pif: String, log: usize, text: String, result: Result<(), ApiError> },
    /// A Details tab saved as a file (or not: why).
    DetailsSaved { sid: u32, server: String, title: String, path: PathBuf, result: Result<(), String> },
    /// At startup: whether there's a keychain, the passwords saved in it for earlier servers, and
    /// the servers to reconnect to.
    Keychain { available: bool, saved: Vec<(String, String, String)>, session: Vec<(String, String)> },
    KeychainError(String),
    IsoDone { sid: u32, lib: IsoLibrary, result: Result<(), ApiError> },
    /// New VM storage was made (its reference), or not; `log`: its entry in Activities.
    StorageDone { sid: u32, st: NfsStorage, log: usize, result: Result<String, ApiError> },
    /// The folders an NFS server shares, asked for by the New VM Storage dialog.
    Exports { server: String, result: Result<Vec<String>, ApiError> },
    /// A new network was made (its reference), or not; `log`: its entry in Activities.
    NetworkMade { sid: u32, nw: NewNetwork, log: usize, result: Result<String, ApiError> },
    /// A network was changed (Edit Network), or not; `log`: its entry in Activities.
    NetworkEdited { sid: u32, edit: NetworkEdit, log: usize, result: Result<(), ApiError> },
    /// A network was deleted, or not.
    NetworkDeleted { sid: u32, name: String, log: usize, result: Result<(), ApiError> },
    /// A rescan (forget false) or disconnect (forget true) of a storage ended.
    SrDone { sid: u32, sr: String, name: String, forget: bool, result: Result<(), ApiError> },
    /// Mounting a storage again ended: each server tried and how it went; `auto`: the app did it
    /// by itself on finding it unmounted.
    SrRepaired { sid: u32, sr: String, name: String, auto: bool, result: Result<Vec<(String, Result<(), ApiError>)>, ApiError> },
    /// A look for a server's disks ended (its dialog, by its token, may be closed meanwhile).
    DisksLooked { sid: u32, host: String, token: String, result: Result<(), ApiError> },
    /// Reconnect ended (with `address`, the new one asked for): see `Reconnected`.
    SrReconnected { sid: u32, sr: String, name: String, address: Option<String>, result: Result<Reconnected, ApiError> },
    /// A snapshot job on VM `vm` ended (taking one, reverting to one, deleting one): its log line,
    /// and what to call it if it failed; what's worth saying though it worked (disks left behind).
    SnapDone { sid: u32, vm: String, snap: Option<String>, log: usize, title: &'static str, text: String, result: Result<Vec<String>, ApiError> },
    /// Making a template (`template`) or a copy of VM `vm` ended: the new one, or why not.
    Made { sid: u32, vm: String, name: String, log: usize, title: &'static str, text: String, template: bool, result: Result<String, ApiError> },
    /// Deleting a template of the user's ended: the disks left behind, or why not.
    TemplateDeleted { sid: u32, tpl: String, name: String, log: usize, result: Result<Vec<String>, ApiError> },
    /// A change to a VM ended.
    Edited { sid: u32, vm: String, log: usize, text: String, result: Result<(), ApiError> },
    /// A running VM's last ten minutes, for its Overview.
    Perf { vm: String, result: Result<Perf, ApiError> },
    /// A server's last ten minutes and its VMs', for its Overview and its pool's.
    HostPerf { host: String, result: Result<HostPerf, ApiError> },
    /// A VM's or a server's records over a span, read for its Performance tab (by its reference).
    History { key: String, span: Span, result: Result<Records, ApiError> },
    /// A pool's messages (its alerts): all of them (`since` None), or the new ones.
    Messages { sid: u32, since: Option<i64>, result: Result<Vec<XenMessage>, ApiError> },
    /// Alerts dismissed on their pool, or why not.
    Dismissed { sid: u32, refs: Vec<String>, result: Result<(), ApiError> },
    /// What's set for the Alerts dialog's VM, server or storage (by its reference); and saved.
    AlertSettingsRead { obj: String, result: Result<AlertSettings, ApiError> },
    AlertSettingsSaved { obj: String, log: usize, result: Result<(), ApiError> },
    /// A pool's updates read; fetched from its channel; installed (or why not).
    PoolUpdatesRead { sid: u32, result: Result<PoolUpdates, ApiError> },
    /// This computer tried a pool's license server (for its License dialog).
    LicenseProbed { sid: u32, probe: crate::license::Probe },
    /// A pool's servers were asked to get their license again (after being pointed at the license
    /// server `moved_to`, when changed): each server's name and how it went.
    LicenseTried { sid: u32, log: usize, moved_to: Option<(String, String)>, results: Vec<(String, Result<(), ApiError>)> },
    PoolSynced { sid: u32, log: usize, result: Result<String, ApiError> },
    PoolUpdated { sid: u32, log: usize, result: Result<String, String> },
    /// A pool's Rolling Pool Upgrade ended.
    PoolUpgraded { sid: u32, log: usize, result: Result<String, String> },
    /// A server is restarting for an update, or is back from it.
    UpdateRestarting { host: String, back: bool },
    /// Making a storage the pool's default ended.
    DefaultSrSet { sid: u32, log: usize, name: String, result: Result<(), ApiError> },
    /// Moving a VM ended.
    Moved { sid: u32, vm: String, name: String, log: usize, result: Result<(), ApiError> },
    /// Asking a server to take VMs again ended.
    HostEnabled { sid: u32, host: String, name: String, log: usize, result: Result<(), ApiError> },
    /// A look at a running VM's screen, for its Overview (width, height, RGBA), or why not.
    Thumb { vm: String, result: Result<(usize, usize, Vec<u8>), String> },
    /// Saving a snapshot's description ended.
    SnapDescribed { sid: u32, vm: String, snap: String, name: String, text: String, result: Result<(), ApiError> },
    /// Snapshot schedule work done (`key` as in `sched_busy`): what to log, done or not.
    ScheduleDone { sid: u32, key: String, log: usize, done: String, failed: String, result: Result<String, ApiError> },
    /// Giving a detached library its settings back ended.
    Reattached { sid: u32, sr: String, lib: IsoLibrary, result: Result<(), ApiError> },
    /// Making a new VM ended: its name, and whether it was to start.
    /// A new VM made (its reference), or why not; `start`: it's being started next.
    VmCreated { sid: u32, name: String, start: bool, result: Result<String, ApiError> },
    /// The new VM `vm` started, or why not.
    VmStarted { sid: u32, vm: String, name: String, result: Result<(), ApiError> },
    /// Whether a storage answered, for the New VM dialog.
    SrChecked { sid: u32, sr: String, host: Option<String>, result: Result<(), ApiError> },
    /// Deleting an ISO file ended.
    IsoDeleted { sid: u32, sr: String, vdi: String, name: String, result: Result<(), ApiError> },
    /// Shutting a server down ended.
    HostShutdown { sid: u32, host: String, name: String, reboot: bool, log: usize, result: Result<(), ApiError> },
    /// A server told to turn on (`key` as in `host_waking`): through the pool, and from this
    /// computer when the pool couldn't, each when it was tried.
    PoweredOn { sid: u32, key: String, name: String, log: usize, here: Option<Result<(), ApiError>>, pool: Option<Result<(), ApiError>> },
    /// In maintenance mode now (the VMs it shut down, how many it moved), or not.
    MaintenanceIn { sid: u32, host: String, name: String, log: usize, result: Result<(Vec<String>, usize), ApiError> },
    /// Out of maintenance mode (the VMs that couldn't come back, each with why), or not.
    MaintenanceOut { sid: u32, host: String, name: String, log: usize, result: Result<Vec<String>, ApiError> },
    /// Deleting a VM ended: the disks left behind, or why it wasn't deleted.
    VmDeleted { sid: u32, vm: String, name: String, result: Result<Vec<String>, ApiError> },
    /// A link in the Upload dialog was checked.
    LinkChecked { url: String, result: Result<WebFile, String> },
    /// GitHub's latest release, or why it couldn't be had; `asked`: from Settings' Check now.
    UpdateChecked { asked: bool, result: Result<update::Release, String> },
    /// A new version is in place of this one (its file), or why not.
    UpdateInstalled { result: Result<PathBuf, String> },
    /// The file chooser closed: the file picked to upload to library `sr`, if any.
    Picked { sid: u32, sr: String, path: Option<PathBuf> },
    /// An upload to library `sr` ended.
    UploadDone { sr: String, result: Result<(), ApiError> },
    /// The file chooser for a .xva to import closed (None: nothing chosen).
    XvaPicked(Option<PathBuf>),
    /// The Save dialog for an export closed (None: cancelled).
    ExportPicked(Option<PathBuf>),
    /// The folder chooser for several snapshots' exports closed (None: cancelled).
    ExportFolderPicked(Option<PathBuf>),
    /// An export (job `log`, about `owner`) ended: the bytes saved.
    Exported { sid: u32, owner: String, log: usize, text: String, path: PathBuf, result: Result<u64, ApiError> },
    /// An import (job `log`) ended: the VM or template made, and how starting it went (if asked).
    Imported { sid: u32, log: usize, name: String, file: String, template: bool, started: Option<Result<(), ApiError>>, result: Result<String, ApiError> },
    /// Saving an ISO file's description ended.
    DescriptionDone { sid: u32, sr: String, vdi: String, name: String, text: String, result: Result<(), ApiError> },
    ActionDone { sid: u32, vm: String, log: usize, err: Option<String>, label: &'static str, op: &'static str, text: String },
}

/// A file being copied into an ISO library, from this computer or from the web.
struct Upload {
    sid: u32,
    /// The library's name.
    lib: String,
    /// The name it gets in the library.
    name: String,
    web: bool,
    /// The site it comes from (for a download).
    from: String,
    t: Arc<Transfer>,
    started: Instant,
    /// Its line in the log, finished when it ends.
    log: usize,
    /// How long it took, once it's done; its card then stays a moment, green.
    done: Option<Duration>,
    ended: Option<Instant>,
}

impl Upload {
    fn active(&self) -> bool {
        self.done.is_none()
    }
}

/// How long a finished upload's card stays.
const DONE_CARD: Duration = Duration::from_secs(8);

/// A VM New Template can be made from: its pool, the VM, its name, how it's listed, and why it
/// can't be now (a caution's title and text), if it can't.
struct TemplateSource {
    sid: u32,
    vm: String,
    name: String,
    label: String,
    why: Option<(String, String)>,
}

/// A row of a list of ISO files: its pool, its library and the file; `lib`, in the list of every
/// library, the library's name (and its pool's, with several pools).
struct IsoRow {
    sid: u32,
    sr: String,
    lib: Option<String>,
    file: IsoFile,
}

/// An ISO file's description being edited in its row.
struct IsoEdit {
    vdi: String,
    text: String,
    /// Put the cursor in the box on the next frame.
    focus: bool,
}

/// Exports saved one after the other (Export to a File… for several snapshots): the one under
/// way (by its line in the log), those still to go, and how many in all.
struct ExportBatch {
    log: usize,
    next: VecDeque<(ExportDialog, PathBuf)>,
    total: usize,
}

/// A VM or template being made when its server went quiet (or the app closed): once that
/// server's back, what's there under its name that wasn't before may be half made.
#[derive(Clone, Debug, PartialEq)]
struct Unfinished {
    host: String,
    user: String,
    name: String,
    /// What already had that name.
    before: Vec<String>,
    /// Its job ended without the server's word (or the app closed meanwhile): look once it's back.
    lost: bool,
}

#[derive(Clone)]
struct LogEntry {
    time: String,
    sid: u32,
    server: String,
    obj_ref: Option<String>,
    obj: String,
    text: String,
    status: String,
    /// When it began; and, for something that runs a while (it began "In progress"), how far its
    /// task on the server is: listed under Activities.
    started: Instant,
    progress: Option<Arc<Progress>>,
    /// Listed under Activities: something that ran a while, or a server going or coming back.
    activity: bool,
    /// Listed under Activities, but it doesn't open it by itself (see `activities_for`): a VM's
    /// plain Shut Down or Reboot, everyday and over in moments; a change to a VM's settings (its
    /// name, its description...), seen on its own page.
    quiet: bool,
    /// Opens Activities as soon as it begins, not after `WAITED`: what the user started with one
    /// click, with no dialog to show it, and that always takes a while (Instant VM).
    at_once: bool,
    /// For a job the app takes through several steps: what closing the app now would leave
    /// half done (the step under way finishes on the server, the rest doesn't happen).
    if_closed: Option<String>,
}

/// Activities opened by itself for what the user started (the log's lines from `from` on): once
/// none of them is under way (`ended`: since when), it shuts by itself after `AUTO_SHUT`, unless
/// one failed (that stays to be seen) or the mouse is on it. Opened by hand, it stays.
#[derive(Clone, Copy)]
struct AutoShut {
    from: usize,
    ended: Option<Instant>,
}

/// How long Activities, opened by itself, stays once what it was opened for has ended.
const AUTO_SHUT: Duration = Duration::from_secs(4);

/// What Activities' panel is known by among egui's popups, to open and close it by itself.
fn activities_id() -> egui::Id {
    egui::Id::new("activities")
}

/// How long something the user started runs before Activities opens by itself for it: what's
/// over sooner (saving a setting, mostly) wasn't waited for.
const WAITED: Duration = Duration::from_secs(1);

/// What Activities, waiting to open by itself for what the user started, does now.
#[derive(Debug, PartialEq)]
enum Due {
    Open,
    /// Not yet: in this long (or once the dialog in the way is closed).
    Wait(Option<Duration>),
    /// Never: it was all over in a moment.
    Drop,
}

/// `ran`: how long the one of the user's lines that's been under way longest has run (none: all
/// have ended); `failed`: one of them failed; `dialog`: a dialog is in the way. One that's
/// still going after `WAITED` opens it; all over in a moment, it doesn't, unless one failed and
/// no message says so (the failure's dialog, which is then in the way, does).
fn activities_wait(ran: Option<Duration>, failed: bool, dialog: bool) -> Due {
    match ran {
        None if failed && !dialog => Due::Open,
        None => Due::Drop,
        Some(_) if dialog => Due::Wait(None),
        Some(t) if t < WAITED => Due::Wait(Some(WAITED - t)),
        Some(_) => Due::Open,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Root,
    Category,
    Server,
    Pool,
    Host,
    Vm,
    Sr,
    Net,
    /// "Shared Storage", "Virtual Networks" or "Templates" in a pool (rref is "srs", "nets" or "tpls").
    Folder,
    /// A template the user made.
    Template,
}

#[derive(Clone)]
struct Node {
    key: String,
    text: String,
    icon: IconKind,
    kind: Kind,
    sid: Option<u32>,
    rref: Option<String>,
    /// Shown after the name in a softer colour, and not searched (who's logged in to a connection,
    /// the server a storage is in).
    note: String,
    children: Vec<Node>,
    /// In the tree but not drawn (storage, Templates and Virtual Networks, on the toolbar's pages
    /// instead): its pages still open.
    hidden: bool,
}

impl Node {
    fn new(key: String, text: String, icon: IconKind, kind: Kind, sid: Option<u32>, rref: Option<String>) -> Node {
        Node { key, text, icon, kind, sid, rref, note: String::new(), children: vec![], hidden: false }
    }
    fn find(&self, key: &str) -> Option<&Node> {
        if self.key == key {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(key))
    }
    /// The keys of this item and of everything under it that can be opened (that has something
    /// shown inside), for Expand all / Collapse all.
    fn branches(&self) -> Vec<String> {
        let mut out = vec![];
        self.branches_into(&mut out);
        out
    }
    fn branches_into(&self, out: &mut Vec<String>) {
        if self.children.iter().any(|c| !c.hidden) {
            out.push(self.key.clone());
            for c in self.children.iter().filter(|c| !c.hidden) {
                c.branches_into(out);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Tab {
    Home,
    Search,
    /// A VM's, a server's or a pool's page: what matters most, its load, and (a VM's) its main
    /// settings to change.
    Overview,
    /// A VM's or a server's load over ten minutes, two hours, a week or a year, in full.
    Performance,
    /// Every pool's alerts (All servers; the toolbar's bell, its Notifications page's first tab).
    Alerts,
    General,
    /// Their less used details (General, under another name).
    Details,
    Storage,
    Networking,
    Console,
    IsoFiles,
    /// Every pool's ISO files, by library (All servers).
    IsoLibrary,
    /// Every pool's storage for VMs' disks (All servers).
    VmStorage,
    /// Every pool's networks (All servers).
    Networks,
    Snapshots,
    /// Every pool's VMs with their snapshots and schedules (All servers; the toolbar's Snapshots).
    AllSnapshots,
    /// Every pool's snapshot schedules (the toolbar's Snapshots, its second tab).
    AllSchedules,
    /// The Templates folder's list.
    Templates,
    /// What this app did, as History: an object's (its tab), or everything (All servers: the
    /// Notifications page's second tab, after Alerts).
    Logs,
    /// Which of a pool's (or a lone server's) VMs start when it does, and in what order
    /// (startup_page.rs).
    Startup,
    /// A pool's Helper VM (helper_page.rs).
    Helper,
    /// Every pool's checklist of good practice, from its Helper VM (the toolbar's Advisor,
    /// advisor_page.rs).
    Advisor,
    /// VM Conversion (the toolbar's Convert, convert_page.rs): a source's VMs to bring over,
    /// and the conversions under way.
    Convert,
    Conversions,
}

impl Tab {
    /// A page of All servers that a toolbar button opens: not a tab in its row too, the button
    /// shown pressed instead.
    fn on_toolbar(self) -> bool {
        matches!(self, Tab::IsoLibrary | Tab::VmStorage | Tab::Templates | Tab::AllSnapshots | Tab::AllSchedules | Tab::Networks | Tab::Alerts | Tab::Logs | Tab::Convert | Tab::Conversions | Tab::Advisor)
    }

    fn label(self) -> &'static str {
        match self {
            Tab::Home => "Home",
            Tab::Search => "Search",
            Tab::Overview => "Overview",
            Tab::Performance => "Performance",
            Tab::Alerts => "Alerts",
            Tab::General => "General",
            Tab::Details => "Details",
            Tab::Storage => "Storage",
            Tab::Networking => "Networking",
            Tab::Console => "Console",
            Tab::IsoFiles => "ISO Files",
            Tab::IsoLibrary => "ISO Library",
            Tab::VmStorage => "VM Storage",
            Tab::Networks => "Networks",
            Tab::Snapshots => "Snapshots",
            // (under the Snapshots page's name)
            Tab::AllSnapshots => "VMs",
            Tab::AllSchedules => "Schedules",
            Tab::Templates => "Templates",
            Tab::Logs => "History",
            Tab::Startup => "Startup",
            Tab::Helper => "Helper",
            Tab::Advisor => "Advisor",
            // (under the VM Conversion page's name)
            Tab::Convert => "VMs",
            Tab::Conversions => "Conversions",
        }
    }
}

enum Dialog {
    None,
    /// A snapshot schedule (new or to change); the one some VMs are on.
    Schedule(Box<ScheduleDialog>),
    PickSchedule(Box<PickDialog>),
    /// A server's network card's address (and, on its management card, its hostname).
    Ip(Box<IpDialog>),
    /// A snapshot of each of several VMs: (pool, VM, its name, can hold its memory), the name,
    /// description, and whether those that can hold their memory do.
    TakeSnapshots { vms: Vec<(u32, String, String, bool)>, name: String, description: String, memory: bool, focus: bool },
    /// A VM's, a server's or a storage's alert limits, and its pool's email for alerts.
    AlertRules(Box<RulesDialog>),
    AddServer { server: String, user: String, password: String, error: String, remember: bool },
    Confirm { action: usize, sid: u32, vm: String, title: String, text: String },
    Message { title: String, text: String },
    /// A server showed another certificate than the one it had (pins.rs): its address, the
    /// certificate pinned and the one shown (SHA-256s). Trust the new one, or not.
    CertChanged { host: String, old: String, new: String },
    Iso(Box<IsoDialog>),
    NewStorage(Box<StorageDialog>),
    Upload(Box<UploadDialog>),
    /// Export: where a VM, template or snapshot is saved.
    Export(Box<ExportDialog>),
    /// Export to a File… for several snapshots of a VM: a folder, a file each.
    ExportMany(Box<ExportManyDialog>),
    /// A pool's updates: what's waiting, fetching, installing.
    PoolUpdate(Box<PoolUpdateDialog>),
    /// A pool's Rolling Pool Upgrade, to a new version (pool_upgrade.rs).
    PoolUpgrade(Box<UpgradeDialog>),
    /// A pool's license, looked at closely (license.rs).
    License(Box<LicenseDialog>),
    /// Moving a VM to another server or storage.
    MoveVm(Box<MoveDialog>),
    /// Moving several of a server's running VMs to another server (Migrate VMs).
    MoveMany(Box<MoveManyDialog>),
    NewVm(Box<NewVmDialog>),
    /// Disconnect (forget) an ISO library?
    ConfirmSr { sid: u32, sr: String, text: String },
    /// Reconnect a storage (reconnect.rs)?
    Reconnect(Box<ReconnectDialog>),
    /// Give a VM a server's whole disk, or find the server's disks first (wholedisk.rs).
    WholeDisk(Box<WholeDialog>),
    /// Deleting an ISO file: server, library, disc, its name, the question.
    ConfirmDeleteIso { sid: u32, sr: String, vdi: String, name: String, text: String },
    /// Shutting a server down: which, its name, the VMs that move elsewhere and those that stop, and
    /// whether it's the pool's coordinator (with other servers) or the only server.
    ConfirmHostShutdown { sid: u32, host: String, name: String, moving: Vec<String>, stopping: Vec<String>, coordinator: bool, alone: bool, reboot: bool },
    /// Putting a server in maintenance mode: which, its name, the VMs that move elsewhere and those
    /// that stop, and whether it's the pool's coordinator (with other servers).
    ConfirmMaintenance { sid: u32, host: String, name: String, moving: Vec<String>, stopping: Vec<String>, coordinator: bool },
    /// Taking it out: the VMs maintenance moved off it (still running elsewhere) and shut down
    /// (still off), and whether they come back.
    ExitMaintenance { sid: u32, host: String, name: String, moved: Vec<String>, stopped: Vec<String>, back: bool },
    /// A newer version: offered, downloading, or why it couldn't.
    Update(Box<UpdateDialog>),
    /// The app's settings (the gear on the toolbar); `startup`: the servers it connects to as it
    /// starts (read when it opens).
    Settings { startup: Vec<(String, String)> },
    /// Deleting a VM: whether it's on (turned off first), its disks, how many snapshots it has,
    /// and whether its disks go too (ticked to begin with).
    ConfirmDeleteVm { sid: u32, vm: String, name: String, running: bool, disks: Vec<VmDisk>, snapshots: usize, delete_disks: bool },
    /// Take Snapshot: of VM `vm`; `can_memory`: it's running, so its memory can go in too
    /// (`memory_size` of it); `focus`: put the cursor in the name on the next frame.
    TakeSnapshot { sid: u32, vm: String, vm_name: String, name: String, description: String, memory: bool, can_memory: bool, memory_size: i64, focus: bool },
    /// Reverting to snapshot `snap`: what happens, in words, and whether a snapshot of now is taken first.
    ConfirmRevert { sid: u32, snap: String, vm_name: String, snap_name: String, text: String, first: bool },
    ConfirmDeleteSnapshot { sid: u32, snap: String, vm_name: String, snap_name: String, memory: bool },
    /// Deleting several snapshots of a VM: each one's reference and name, and how many of them
    /// hold its memory.
    ConfirmDeleteSnapshots { sid: u32, snaps: Vec<(String, String)>, vm_name: String, memory: usize },
    /// Make Template: from `source` (VM `vm`, off, or one of its snapshots), `from` saying which in
    /// words; `power_cut`: a snapshot of its disks taken while it was running. `pick`: the VMs to
    /// choose from (New Template, on the Templates page), empty when it's for one VM.
    /// `convert`: the VM itself made the template (XenCenter's Convert to Template), not a copy.
    MakeTemplate { sid: u32, vm: String, source: String, from: String, name: String, description: String, power_cut: bool, focus: bool, pick: Vec<TemplateSource>, convert: bool },
    /// New Network.
    NewNetwork(Box<NetworkDialog>),
    /// Deleting a network: pool, network, its name, what happens in words.
    ConfirmDeleteNetwork { sid: u32, net: String, name: String, text: String },
    /// Copy VM: where its disks can go, and which.
    /// Copy VM, or (`template`) Copy Template.
    CopyVm { sid: u32, vm: String, vm_name: String, name: String, stores: Vec<CopyStore>, store: usize, focus: bool, template: bool },
    ConfirmDeleteTemplate { sid: u32, tpl: String, name: String, disk: i64 },
    /// Something was being made when contact with the server was lost, and is there now (maybe
    /// half made): delete it?
    ConfirmLeftover { sid: u32, name: String, refs: Vec<String>, server: String },
    /// Before a change that loses something (a disk, a network card).
    ConfirmEditVm { sid: u32, vm: String, change: VmChange, title: String, text: String },
    /// A log entry in full (from Activities or Logs): what happened, and the calls made to the
    /// server with its answers; when the Copy button was last used.
    LogDetail { index: usize, copied: Option<Instant> },
    /// Closing the app while jobs would be left half done: each one's line and what's left; the
    /// dialog that was open, back if the app stays open. Also while an update scheduled for soon
    /// needs it open (`soon`: each one's line and why).
    ConfirmClose { items: Vec<(String, String)>, soon: Vec<(String, String)>, back: Box<Dialog> },
    /// A server's tools (see tools.rs): Back Up or Restore From Backup, the Server Status
    /// Report, a pool's Change Root Password.
    Backup(Box<crate::hosttools::BackupDialog>),
    Report(Box<crate::hosttools::ReportDialog>),
    Password(Box<crate::hosttools::PasswordDialog>),
    /// Restart a server's toolstack? (`coordinator`: the pool's, which goes quiet with it.)
    ConfirmToolstack { sid: u32, host: String, name: String, coordinator: bool },
    /// Renew a server's certificate (`internal`: the one for the pool), from the alert `msg`?
    ConfirmRenewCert { sid: u32, host: String, name: String, internal: bool, msg: Option<String> },
}

/// The Update dialog: the release, this copy's file when it can replace itself, the download under
/// way, and what went wrong.
struct UpdateDialog {
    release: update::Release,
    exe: Option<PathBuf>,
    transfer: Option<Arc<Transfer>>,
    error: Option<String>,
}

enum Intent {
    /// A server's tools (tools.rs): Restart Toolstack, Renew Certificate (internal, from the
    /// alert), Back Up or Restore From Backup, the Server Status Report (of one server, or
    /// all), a pool's Change Root Password.
    AskToolstack(u32, String),
    AskRenewCert(u32, String, bool, Option<String>),
    BackupHost(u32, String, bool),
    StatusReport(u32, Option<String>),
    ChangePassword(u32),
    /// The Alerts page (the toolbar's bell).
    Alerts,
    /// Dismiss these alerts: each its pool and its message.
    DismissAlerts(Vec<(u32, String)>),
    /// The Alerts dialog for a VM, a server or a storage: its pool, XenAPI class, reference, name.
    AlertRules(u32, &'static str, String, String, Watched),
    Select(String),
    Toggle(String),
    /// Open (true) or close (false) these items of the tree: Expand all / Collapse all.
    Unfold(Vec<String>, bool),
    Action(usize),
    AddServer,
    Demo,
    Remove(u32),
    ForgetPassword(u32),
    /// The ISO Library page: every ISO file of every pool (the toolbar's ISO Library).
    IsoLibrary,
    /// The New ISO Library dialog.
    NewIsoLibrary,
    /// The VM Storage page: every storage for VMs' disks of every pool.
    VmStorage,
    /// The New VM Storage dialog.
    NewStorage,
    /// The Templates page: every pool's templates (the toolbar's Templates).
    Templates,
    /// Make Template, choosing the VM.
    NewTemplate,
    /// The Snapshots page: every pool's VMs with their snapshots (the toolbar's Snapshots).
    Snapshots,
    /// The VM Conversion page (the toolbar's Convert).
    Convert,
    /// The Advisor page (the toolbar's Advisor).
    Advisor,
    /// The Advisor's Check now, of pool `sid`'s Helper VM.
    AdvisorCheck(u32),
    /// The Helper VM of pool `sid` updated to the version this app comes with.
    HelperUpdate(u32),
    /// One of the Advisor's fixes, done on pool `sid` (the check's id, what to do).
    AdvisorFix(u32, String, crate::helper::Fix),
    /// What the owner says about one of the Advisor's checks: (pool, its key, its title, what).
    AdvisorNote(u32, String, String, crate::helper::NoteChange),
    /// A VM's Snapshots tab: pool, VM.
    OpenVmSnapshots(u32, String),
    /// The snapshot schedules (the Snapshots page's Schedules tab).
    Schedules,
    /// A new snapshot schedule for these VMs of a pool.
    NewSchedule(u32, Vec<String>),
    /// Editing a pool's snapshot schedule.
    EditSchedule(u32, String),
    /// A pool's snapshot schedule deleted, turned on or off (true: on), or run now.
    DeleteSchedule(u32, String),
    EnableSchedule(u32, String, bool),
    RunSchedule(u32, String),
    /// Choosing the snapshot schedule these VMs of a pool are on.
    PickSchedule(u32, Vec<String>),
    /// A VM of a pool taken off its snapshot schedule (its Snapshots tab's Remove).
    Unschedule(u32, String),
    /// Change IP… on a server's network card: pool, server, card (PIF).
    ChangeIp(u32, String, String),
    /// A snapshot of each of these VMs (pool, VM), asked for first.
    TakeSnapshots(Vec<(u32, String)>),
    /// The Networks page: every pool's networks (the toolbar's Networks).
    Networks,
    /// The New Network dialog.
    NewNetwork,
    /// Edit Network: pool, network.
    EditNetwork(u32, String),
    /// Ask before deleting a network: pool, network.
    AskDeleteNetwork(u32, String),
    /// A pool's updates (this pool's, else the first).
    PoolUpdates(Option<u32>),
    /// A pool's Rolling Pool Upgrade (the selected one's when None).
    PoolUpgrade(Option<u32>),
    /// A pool's license, looked at closely (this pool's, else the first).
    License(Option<u32>),
    RescanSr(u32, String),
    AskForgetSr(u32, String),
    /// Mount a storage again where it isn't (asking where it is, if the pool has forgotten).
    RepairSr(u32, String),
    /// Ask about Reconnect for a storage: each server unmounts it and mounts it again.
    AskReconnectSr(u32, String),
    /// Open the Upload dialog of an ISO library.
    Upload(u32, String),
    /// Open the New VM dialog: for this pool (else the selected one), with this ISO's disc.
    NewVm(Option<u32>, Option<String>),
    /// Ask before deleting an ISO file: server, library, disc.
    AskDeleteIso(u32, String, String),
    /// Ask before deleting a VM: server, VM.
    AskDeleteVm(u32, String),
    /// Open the Take Snapshot dialog: server, VM.
    TakeSnapshot(u32, String),
    /// Show a log entry in full.
    ShowLog(usize),
    /// Change a VM (its Overview): server, VM, the change.
    EditVm(u32, String, VmChange),
    /// Ask first, then change it (removing a disk or a card): server, VM, the change, the
    /// question's title and text.
    AskEditVm(u32, String, VmChange, String, String),
    /// Give a VM a whole disk of a server (this one's VDI), or find that server's disks first:
    /// pool, VM, server.
    AskWholeDisk(u32, String, String, Option<String>),
    /// Open the Make Template dialog: server, a VM that's off or a snapshot.
    MakeTemplate(u32, String),
    /// The same, set to turn the VM itself into the template (XenCenter's Convert to Template).
    ConvertToTemplate(u32, String),
    /// Open the Copy VM dialog: server, VM.
    CopyVm(u32, String),
    /// Export to a File… for a VM, a template or a snapshot.
    ExportVm(u32, String),
    /// Export to a File… for several snapshots of a VM: server, snapshots.
    ExportSnapshots(u32, Vec<String>),
    /// Open the New VM dialog on this template of the user's: server, template.
    NewVmFromTemplate(u32, String),
    /// XenCenter's Instant VM from Template: a VM made from it as it is, and started.
    InstantVm(u32, String),
    /// New VM from one of a VM's snapshots: pool, snapshot.
    NewVmFromSnapshot(u32, String),
    /// Ask before deleting a template of the user's: server, template.
    AskDeleteTemplate(u32, String),
    /// Ask before reverting a VM to a snapshot, or deleting one: server, snapshot.
    AskRevert(u32, String),
    AskDeleteSnapshot(u32, String),
    /// Ask before deleting several snapshots of a VM: server, snapshots.
    AskDeleteSnapshots(u32, Vec<String>),
    /// Save a snapshot's description: server, snapshot, text.
    SaveSnapshotDescription(u32, String, String),
    /// Ask before shutting a server down: pool, server.
    /// Ask before shutting a server down, or (true) restarting it.
    AskShutdownHost(u32, String, bool),
    /// A server that isn't taking VMs (disabled) takes them again.
    EnableHost(u32, String),
    /// Turn a server on (Wake-on-LAN): pool, server (None: the connection's own server, known
    /// from the last time it answered).
    PowerOn(u32, Option<String>),
    /// Ask before putting a server in maintenance mode, or taking it out: pool, server.
    AskMaintenance(u32, String),
    /// Move a VM (to this server, when it was dropped on one).
    MoveVm(u32, String, Option<String>),
    /// Move a running VM live, as said (Migrate to Server).
    MigrateVm(u32, MoveVm),
    /// Choose which of a server's running VMs to move live to another server: pool, server.
    MigrateVms(u32, String),
    /// Make a storage the pool's default.
    MakeDefaultSr(u32, String),
    /// Hide a finished upload's card.
    DismissUpload(String),
    /// Files dropped on the window.
    Dropped(Vec<PathBuf>),
    /// Stop the upload to this library.
    CancelUpload(String),
    /// Save an ISO file's description: server, library, disc, file name, text.
    SaveDescription(u32, String, String, String, String),
    Reconnect(u32),
    Refresh(Option<u32>),
    View(bool),
    Tab(Tab),
    Section(String),
    /// Open the Settings dialog.
    Settings,
    Sidebar(bool),
    SearchFromRail,
    About,
}

pub struct Startup {
    pub shot_path: Option<String>,
    pub shot_show: String,
    pub theme: Option<ThemeMode>,
    pub sidebar_open: Option<bool>,
}

pub struct App {
    servers: Vec<ServerEntry>,
    next_id: u32,
    log: Vec<LogEntry>,
    /// Jobs under way that log only when they end, by key: their "In progress" line.
    jobs: HashMap<String, usize>,
    /// Something the user started is listed under Activities from this line of the log on:
    /// Activities opens by itself to show it under way, once it's run a moment (`WAITED`) and no
    /// dialog is in the way.
    show_activities: Option<usize>,
    /// What was being made when contact was lost, kept in a file till it's sorted out.
    unfinished: Vec<Unfinished>,
    /// What's being typed on the shown VM's Overview.
    ov: OverviewEdit,
    /// Running VMs' load, by VM: when it was read, and what came (or why not).
    perf: HashMap<String, (Instant, Result<Perf, String>)>,
    perf_busy: HashSet<String>,
    /// Servers' load and their VMs', by server: when it was read, and what came (or why not).
    host_perf: HashMap<String, (Instant, Result<HostPerf, String>)>,
    host_perf_busy: HashSet<String>,
    /// The Performance tab: how far back it looks, which of its groups are open (by their keys,
    /// for every VM or server alike), and the records read for it by VM or server and span (when,
    /// and what came or why not), those being read.
    perf_span: Span,
    perf_open: HashSet<String>,
    /// The card its Network chart shows, by VM or server (by its card's key; else all its cards
    /// together).
    perf_card: HashMap<String, String>,
    history: HashMap<(String, Span), (Instant, Result<Records, String>)>,
    history_busy: HashSet<(String, Span)>,
    /// The charts last made from those records (made again from a new reading).
    perf_charts: Option<performance::PerfCharts>,
    /// Each pool's messages for people (its alerts), and the pools whose are being read; the
    /// messages being dismissed (hidden meanwhile); since when each problem this app finds has
    /// been there; the Alerts page's choices.
    messages: HashMap<u32, MessageCache>,
    messages_busy: HashSet<u32>,
    dismissing: HashSet<String>,
    app_alerts_since: HashMap<String, i64>,
    alerts_view: AlertsView,
    /// History's filters: the failed only, words in it.
    history_view: (bool, String),
    /// The last look at each running VM's screen shown in an Overview, and those being taken.
    thumbs: HashMap<String, Thumb>,
    thumb_busy: HashSet<String>,
    /// VMs with a change being made: what; and the changes waiting their turn (one at a time
    /// for each VM).
    vm_saving: HashMap<String, String>,
    edit_queue: Vec<(u32, String, VmChange)>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    selected: String,
    expanded: HashSet<String>,
    search: String,
    focus_search: bool,
    objects_view: bool,
    sidebar_open: bool,
    theme_mode: ThemeMode,
    /// The interface's size (egui's zoom factor), kept in the settings.
    zoom: f32,
    /// Look for a newer version as the app starts (Settings).
    check_updates: bool,
    /// Looking for one now; the answer to a look asked for in Settings ("You have the latest").
    update_checking: bool,
    update_note: Option<String>,
    /// A newer version found while another dialog was open: offered once it closes.
    pending_update: Option<update::Release>,
    pal: Pal,
    applied_dark: Option<bool>,
    tab: Tab,
    /// The tab shown before the console was opened (the Console button opens it, and closes it
    /// back to that).
    before_console: Tab,
    closed_sections: HashSet<String>,
    /// The Details tabs' every field, by pool and item (see `FieldRecords`), and their search.
    field_records: HashMap<(u32, String), FieldRecords>,
    details_search: String,
    /// Network cards whose address is being changed (PIFs).
    ip_busy: HashSet<String>,
    dialog: Dialog,
    console: Option<ConsoleView>,
    /// Earlier servers and the account used on each, newest first.
    known_hosts: Vec<(String, String)>,
    /// None while still asking the system whether it has a keychain.
    keychain: Option<bool>,
    /// Storage being rescanned, repaired or disconnected right now.
    sr_busy: HashSet<String>,
    /// Reconnect under way, by storage: its pool, how far it is, the new address asked for.
    reconnects: HashMap<String, (u32, ReconnectLive, Option<String>)>,
    /// (storage, server) whose freeing opened the Reconnect dialog by itself (once each).
    reconnect_shown: HashSet<(String, String)>,
    /// Mount storage again by itself on finding it unmounted (Settings).
    auto_repair: bool,
    /// The consoles share the clipboard (Settings).
    share_clipboard: bool,
    /// Storage it has done that for while it stays unmounted (once each), and what to do next.
    auto_tried: HashSet<(u32, String)>,
    auto_queue: Vec<(u32, String)>,
    /// HVM VMs found without a USB tablet (a PS/2 mouse, held by the console) and given one, once
    /// each: what's waiting to be.
    tablet_tried: HashSet<String>,
    tablet_queue: Vec<(u32, String)>,
    /// Storage checks under way for the New VM dialog: pool, storage, server.
    sr_checking: HashSet<(u32, String, Option<String>)>,
    /// The ISO file whose description is being typed in, if any.
    iso_edit: Option<IsoEdit>,
    /// Descriptions being saved, by disc, shown until the server answers.
    iso_saving: HashMap<String, String>,
    /// The snapshot whose description is being typed in, if any (keyed by the snapshot).
    snap_edit: Option<IsoEdit>,
    /// Snapshot descriptions being saved, by snapshot, shown until the server answers.
    snap_saving: HashMap<String, String>,
    /// The snapshots ticked in a VM's Snapshots tab, for the buttons over its list: one for them
    /// all, several for Export and Delete.
    snap_picks: Vec<String>,
    /// The Snapshots page: which VMs it shows, words in their names, the VMs ticked.
    snap_view: SnapView,
    /// Snapshot schedule work under way: a schedule's reference (turned on or off, deleted), or
    /// "save:<pool>" (saved), or "pick:<pool>" (VMs put on one).
    sched_busy: HashSet<String>,
    /// Tools' jobs under way: "toolstack:<host>", "backup:<host>", "restore:<host>",
    /// "report:<host>", "cert:<host>", "password:<pool>".
    tool_busy: HashSet<String>,
    /// Each pool's Helper VM: its Helper tab, and the Advisor's checklist.
    helper: HashMap<u32, helper_page::HelperView>,
    /// The VM Conversion page (convert_page.rs).
    conv: convert_page::ConvView,
    /// The connections whose pool Overview doesn't show the helper's card (helper-hidden.txt).
    helper_hidden: HashSet<String>,
    /// Snapshots being deleted.
    snap_deleting: HashSet<String>,
    /// The snapshot schedule Delete was clicked for on the Schedules tab, asked about in place.
    sched_asking: Option<String>,
    /// ISO files being deleted, by disc.
    iso_deleting: HashSet<String>,
    /// VMs being deleted right now.
    vm_deleting: HashSet<String>,
    /// VMs being made (New VM, Instant VM), by pool and name, till they're made and, when asked,
    /// started: the next one made meanwhile can't take that name (the pool's list doesn't have
    /// them yet, and a job is known by its VM's name). Some: the template an Instant VM comes
    /// from, busy (its buttons greyed) till then, so one click makes one VM.
    making: HashMap<(u32, String), Option<String>>,
    /// VMs moved one after the other (Migrate VMs), by pool: the one moving now, and those
    /// waiting their turn ("Waiting to move…" on them), each with its line under Activities.
    move_queue: HashMap<u32, (String, VecDeque<(MoveVm, usize)>)>,
    /// Servers being shut down (or restarted) right now.
    host_busy: HashSet<String>,
    /// Servers restarted from here that aren't back yet.
    host_rebooting: HashMap<String, i64>,
    /// Servers told to turn on, by reference ("srv:<id>" for a connection's own server known
    /// only from the last time).
    host_waking: HashMap<String, Waking>,
    /// The last tick on both clocks, to notice that the computer slept (see `tick`).
    last_tick: (Instant, SystemTime),
    /// When the computer last woke up: reconnecting then retries at the short delay.
    woke_at: Option<Instant>,
    /// The window couldn't be seen at the last frame (see shown.rs): when it shows again, what
    /// was put off meanwhile is done right away.
    was_hidden: bool,
    /// Servers going into maintenance mode (true) or coming out of it (false).
    host_maint: HashMap<String, bool>,
    /// Each pool's updates as last read (its /updates), and those being read; those fetching from
    /// their channel (and why the last fetch failed); updates under way.
    pool_updates: HashMap<u32, (Instant, Result<PoolUpdates, String>)>,
    pool_updates_busy: HashMap<u32, Instant>,
    pool_syncing: HashSet<u32>,
    pool_sync_error: HashMap<u32, String>,
    pool_runs: HashMap<u32, Arc<UpdateRun>>,
    /// Updates to come at a day and time of their own (update_schedule.rs); of those whose time
    /// has come, when that was first seen and what they're waiting for (by server).
    update_schedules: Vec<Scheduled>,
    updates_due: HashMap<String, (i64, String)>,
    /// The pool whose update started by itself, or didn't: shown once no other dialog is open.
    show_scheduled: Option<u32>,
    /// Scheduled updates' runs not seen yet since they ended.
    unseen_runs: HashSet<u32>,
    /// Keeps the computer awake for them.
    awake: Option<crate::awake::Awake>,
    /// Rolling Pool Upgrades under way (or ended, till their dialog's opened again), and the last
    /// question one asked that its dialog showed.
    pool_upgrades: HashMap<u32, Arc<UpgradeRun>>,
    upgrade_asked: Option<(u32, crate::pool_upgrade::Prompt)>,
    /// Servers being asked to take VMs again.
    host_enabling: HashSet<String>,
    /// A new VM to select (and the tab to show) once it's in the tree.
    pending_select: Option<(String, Tab)>,
    /// VMs being made right now (a check's screenshot waits for them).
    creating: u32,
    /// Files being uploaded, by ISO library (one at a time each).
    uploads: HashMap<String, Upload>,
    /// Exports and imports under way, by their line in the log: the bytes moved, since when, and
    /// whether it's an export (else an import).
    streams: HashMap<usize, (Arc<Transfer>, Instant, bool)>,
    /// Exports saved one after the other (several snapshots' at once): see `ExportBatch`.
    export_batches: Vec<ExportBatch>,
    /// Passwords saved in the keychain, by (server, user).
    saved: HashMap<(String, String), String>,
    shot_path: Option<String>,
    shot_show: String,
    frames: u64,
    shot_ready: bool,
    shot_requested: bool,
    shot_dialog: bool,
    started: Instant,
    /// Close anyway was chosen: the window goes without asking again.
    closing: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, start: Startup) -> App {
        crate::gpu::watch(cc);
        setup_fonts(&cc.egui_ctx);
        // Accents in text fields on Linux. A focused text field turns the input method on (fcitx5
        // on Omarchy), and the input method then puts a dead key's accent on the next letter: "´"
        // then "i" comes back from it as "í". But egui 0.29 drops everything an input method sends
        // on Linux (egui issue 5008), so those letters were lost. With the input method left off,
        // winit joins dead keys and Compose sequences itself, and "í" arrives as ordinary text.
        if cfg!(target_os = "linux") {
            cc.egui_ctx.on_end_pass("no-input-method", std::sync::Arc::new(|ctx: &egui::Context| ctx.output_mut(|o| o.ime = None)));
        }
        let shot = start.shot_path.is_some();
        if !shot {
            crate::single::watch(&cc.egui_ctx, config_dir());
            crate::shown::watch(&cc.egui_ctx);
        }
        // A check's screenshot doesn't use the person's saved settings: light theme, sidebar open,
        // unless --theme / --sidebar say otherwise.
        let saved = if shot { Settings::default() } else { load_settings() };
        let theme_mode = start.theme.unwrap_or(if shot { ThemeMode::Light } else { saved.theme });
        let (tx, rx) = mpsc::channel();
        let mut app = App {
            servers: vec![],
            next_id: 1,
            log: vec![],
            jobs: HashMap::new(),
            show_activities: None,
            unfinished: load_unfinished(),
            ov: OverviewEdit::default(),
            perf: HashMap::new(),
            perf_busy: HashSet::new(),
            host_perf: HashMap::new(),
            host_perf_busy: HashSet::new(),
            // (a check's screenshot may ask for another span: SVM_PERF_SPAN=minutes|hours|year)
            perf_span: match std::env::var("SVM_PERF_SPAN").ok().filter(|_| shot).as_deref() {
                Some("minutes") => Span::Minutes,
                Some("hours") => Span::Hours,
                Some("year") => Span::Year,
                _ => Span::Week,
            },
            perf_open: ["vms", "disk:0"].map(String::from).into_iter().collect(),
            perf_card: HashMap::new(),
            history: HashMap::new(),
            history_busy: HashSet::new(),
            perf_charts: None,
            messages: HashMap::new(),
            messages_busy: HashSet::new(),
            dismissing: HashSet::new(),
            app_alerts_since: HashMap::new(),
            alerts_view: AlertsView::default(),
            history_view: (false, String::new()),
            thumbs: HashMap::new(),
            thumb_busy: HashSet::new(),
            vm_saving: HashMap::new(),
            edit_queue: vec![],
            tx,
            rx,
            selected: "root".into(),
            expanded: ["root".to_string()].into_iter().collect(),
            search: String::new(),
            focus_search: false,
            objects_view: false,
            sidebar_open: start.sidebar_open.unwrap_or(saved.sidebar_open),
            theme_mode,
            zoom: saved.zoom,
            check_updates: saved.updates,
            update_checking: false,
            update_note: None,
            pending_update: None,
            pal: theme::LIGHT,
            applied_dark: None,
            tab: Tab::Home,
            before_console: Tab::Overview,
            closed_sections: HashSet::new(),
            field_records: HashMap::new(),
            details_search: String::new(),
            ip_busy: HashSet::new(),
            dialog: Dialog::None,
            console: None,
            known_hosts: load_history(),
            keychain: None,
            saved: HashMap::new(),
            sr_busy: HashSet::new(),
            reconnects: HashMap::new(),
            reconnect_shown: HashSet::new(),
            auto_repair: saved.repair,
            share_clipboard: saved.clipboard,
            auto_tried: HashSet::new(),
            auto_queue: vec![],
            tablet_tried: HashSet::new(),
            tablet_queue: vec![],
            sr_checking: HashSet::new(),
            iso_edit: None,
            iso_saving: HashMap::new(),
            snap_edit: None,
            snap_picks: vec![],
            snap_saving: HashMap::new(),
            snap_view: SnapView::default(),
            sched_busy: HashSet::new(),
            tool_busy: HashSet::new(),
            helper: HashMap::new(),
            conv: Default::default(),
            helper_hidden: config_dir().and_then(|d| std::fs::read_to_string(d.join("helper-hidden.txt")).ok()).map(|t| t.lines().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).collect()).unwrap_or_default(),
            sched_asking: None,
            snap_deleting: HashSet::new(),
            iso_deleting: HashSet::new(),
            vm_deleting: HashSet::new(),
            making: HashMap::new(),
            move_queue: HashMap::new(),
            host_busy: HashSet::new(),
            host_rebooting: HashMap::new(),
            host_waking: HashMap::new(),
            last_tick: (Instant::now(), SystemTime::now()),
            woke_at: None,
            was_hidden: false,
            host_maint: HashMap::new(),
            pool_updates: HashMap::new(),
            pool_updates_busy: HashMap::new(),
            pool_syncing: HashSet::new(),
            pool_sync_error: HashMap::new(),
            pool_runs: HashMap::new(),
            update_schedules: if shot { vec![] } else { update_schedule::load() },
            updates_due: HashMap::new(),
            show_scheduled: None,
            unseen_runs: HashSet::new(),
            awake: None,
            pool_upgrades: HashMap::new(),
            upgrade_asked: None,
            host_enabling: HashSet::new(),
            pending_select: None,
            creating: 0,
            closing: false,
            uploads: HashMap::new(),
            streams: HashMap::new(),
            export_batches: vec![],
            shot_path: start.shot_path,
            shot_show: start.shot_show,
            frames: 0,
            shot_ready: false,
            shot_requested: false,
            shot_dialog: false,
            started: Instant::now(),
        };
        app.apply_theme(&cc.egui_ctx);
        cc.egui_ctx.set_zoom_factor(app.zoom);
        if !shot && app.check_updates {
            app.look_for_update(false, &cc.egui_ctx);
        }
        if !shot {
            // The keychain may take a moment (or ask to be unlocked): read it in the background.
            let (tx, ctx) = (app.tx.clone(), cc.egui_ctx.clone());
            let (hosts, session) = (app.known_hosts.clone(), load_session());
            std::thread::spawn(move || {
                let available = secrets::available();
                let mut saved = vec![];
                if available {
                    let mut wanted: Vec<(String, String)> = hosts.into_iter().chain(session.iter().cloned()).collect();
                    wanted.sort();
                    wanted.dedup();
                    for (h, u) in wanted {
                        if let Some(p) = secrets::load(&h, &u) {
                            saved.push((h, u, p));
                        }
                    }
                }
                let _ = tx.send(Msg::Keychain { available, saved, session });
                ctx.request_repaint();
            });
        }
        if shot && app.shot_show == "welcome" {
            app.shot_ready = true; // Home with nothing connected
        } else if shot {
            match app.shot_show.as_str() {
                "sr-unmounted" | "sr-auto-repair" => std::env::set_var("SVM_DEMO_UNMOUNTED", "sr-iso"),
                "host-down" => std::env::set_var("SVM_DEMO_HOST_DOWN", "host-b"),
                "sr-repair-failed" => {
                    std::env::set_var("SVM_DEMO_UNMOUNTED", "sr-iso");
                    std::env::set_var("SVM_DEMO_REPAIR_FAILS", "sr-iso");
                }
                "sr-detached" => std::env::set_var("SVM_DEMO_DETACHED", "sr-iso"),
                "whole-disk-look" => std::env::set_var("SVM_DEMO_NO_SSH", "1"),
                "vm-whole-disk" | "whole-disk-add" | "whole-disk-give" | "whole-disk-delete" => std::env::set_var("SVM_DEMO_WHOLE_DISKS", "1"),
                // the NFS storage not answering (a rescan waiting for it for eleven minutes); with
                // its VMs off for Reconnect to go ahead, and held by the coordinator for -held
                "sr-stuck" | "sr-reconnect" => std::env::set_var("SVM_DEMO_STUCK", "sr-nfs"),
                "sr-reconnect-address" | "sr-reconnect-steps" | "sr-reconnecting" | "sr-reconnected" | "sr-reconnect-held" => {
                    std::env::set_var("SVM_DEMO_STUCK", "sr-nfs");
                    std::env::set_var("SVM_DEMO_HALTED", "vm-web,vm-db");
                    if app.shot_show == "sr-reconnect-held" {
                        std::env::set_var("SVM_DEMO_HELD", "sr-nfs");
                    }
                }
                _ => {}
            }
            app.add_server(Arc::new(DemoConnection::new()));
        }
        app
    }

    // ------------------------------------------------------------------ theme and settings

    fn wants_dark(&self, ctx: &egui::Context) -> bool {
        match self.theme_mode {
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
            ThemeMode::System => ctx.input(|i| i.raw.system_theme) == Some(egui::Theme::Dark),
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        let dark = self.wants_dark(ctx);
        if self.applied_dark == Some(dark) {
            return;
        }
        self.pal = if dark { theme::DARK } else { theme::LIGHT };
        ctx.set_theme(if dark { egui::ThemePreference::Dark } else { egui::ThemePreference::Light });
        ctx.set_visuals(theme::visuals(&self.pal));
        self.applied_dark = Some(dark);
    }

    fn save_settings(&self) {
        if self.shot_path.is_none() {
            save_settings(&Settings { theme: self.theme_mode, sidebar_open: self.sidebar_open, zoom: self.zoom, updates: self.check_updates, repair: self.auto_repair, clipboard: self.share_clipboard });
        }
    }

    // ------------------------------------------------------------------ servers

    fn add_server(&mut self, conn: Arc<dyn Connection>) {
        let id = self.next_id;
        self.next_id += 1;
        let host = conn.hostname();
        let wake = if conn.is_demo() { None } else { load_wake(&host) };
        self.servers.push(ServerEntry {
            id,
            conn,
            data: None,
            state: ConnState::Connecting,
            error: None,
            next_refresh: Instant::now(),
            fetching: false,
            fetch_started: Instant::now(),
            ever: false,
            failures: 0,
            busy: HashMap::new(),
            pending_save: None,
            wake,
        });
        self.add_log(id, &host, None, &host, &format!("Connecting to {}", host), "In progress");
        self.select(format!("srv:{}", id));
    }

    /// Rescans a storage, or disconnects (forgets) it, in the background.
    fn sr_job(&mut self, sid: u32, sr: String, forget: bool, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let name = s.data.as_ref().and_then(|d| d.sr(&sr)).map(|x| x.name.clone()).unwrap_or_default();
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        self.sr_busy.insert(sr.clone());
        let text = if forget { format!("Disconnecting ISO library '{}'", name) } else { format!("Rescanning '{}'", name) };
        let prog = self.job(format!("sr:{}", sr), sid, &server, Some(&sr), &name, &text);
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = if forget { conn.forget_sr(&sr) } else { conn.scan_sr(&sr) };
            let _ = tx.send(Msg::SrDone { sid, sr, name, forget, result });
            ctx.request_repaint();
        });
    }

    /// Repair: mounts a storage again where it isn't; for a library the pool has no settings for
    /// any more, asks where it is first.
    fn ask_repair(&mut self, sid: u32, sr: String, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let Some(x) = s.data.as_ref().and_then(|d| d.sr(&sr)) else { return };
        let (detached, iso, pool, uuid, name, shared) = (x.links.is_empty(), x.is_iso(), s.name(), x.uuid.clone(), x.name.clone(), x.shared);
        if !detached {
            self.repair_job(sid, sr, false, ctx);
        } else if iso {
            self.dialog = Dialog::Iso(Box::new(IsoDialog::reattach(sid, pool, sr, uuid, name, shared)));
        } else {
            let text = format!("The pool has no settings for reaching '{}' any more, so it can't be mounted again from here. Attach it again with XenCenter or xe.", name);
            self.dialog = Dialog::Message { title: "Repair".into(), text };
        }
    }

    /// Mounts a storage again where it isn't, in the background.
    fn repair_job(&mut self, sid: u32, sr: String, auto: bool, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let name = s.data.as_ref().and_then(|d| d.sr(&sr)).map(|x| x.name.clone()).unwrap_or_default();
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        self.sr_busy.insert(sr.clone());
        let text = if auto { format!("Found '{}' unmounted; mounting it again", name) } else { format!("Mounting '{}' again", name) };
        let prog = self.job(format!("sr:{}", sr), sid, &server, Some(&sr), &name, &text);
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.repair_sr(&sr);
            let _ = tx.send(Msg::SrRepaired { sid, sr, name, auto, result });
            ctx.request_repaint();
        });
    }

    /// Reconnect, in the background: each server unmounts the storage and mounts it again (with
    /// `address`, its server's new address in between). How far it is, for its dialog.
    fn reconnect_job(&mut self, sid: u32, sr: String, address: Option<String>, ctx: &egui::Context) -> ReconnectLive {
        let live = Live::new();
        let Some(s) = self.server(sid) else { return live };
        let name = s.data.as_ref().and_then(|d| d.sr(&sr)).map(|x| x.name.clone()).unwrap_or_default();
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        self.sr_busy.insert(sr.clone());
        let text = match &address {
            Some(a) => format!("Reconnecting '{}' at {}", name, a),
            None => format!("Reconnecting '{}'", name),
        };
        let prog = self.job(format!("sr:{}", sr), sid, &server, Some(&sr), &name, &text);
        self.reconnects.insert(sr.clone(), (sid, live.clone(), address.clone()));
        self.reconnect_shown.retain(|k| k.0 != sr);
        let lv = live.clone();
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.reconnect_sr(&sr, address.as_deref(), &lv);
            let _ = tx.send(Msg::SrReconnected { sid, sr, name, address, result });
            ctx.request_repaint();
        });
        live
    }

    /// A Reconnect under way whose dialog was closed, with a server that needs freeing (it hasn't
    /// let go): its dialog opens again by itself, once for that server, when no other is open.
    fn reconnect_needs_you(&mut self, ctx: &egui::Context) {
        if self.reconnects.is_empty() {
            return;
        }
        crate::shown::repaint_after(ctx, Duration::from_secs(1)); // (it's noticed without a click)
        // (seen in its dialog: closing that doesn't bring it back for the same server)
        if let Dialog::Reconnect(d) = &self.dialog {
            if let Some(host) = d.live.as_ref().and_then(|l| l.lock().unwrap().stuck().map(|x| x.host.clone())) {
                self.reconnect_shown.insert((d.sr.clone(), host));
            }
        }
        if !matches!(self.dialog, Dialog::None) {
            return;
        }
        let due = self.reconnects.iter().find_map(|(sr, (sid, live, asked))| {
            let host = live.lock().unwrap().stuck().map(|x| x.host.clone())?;
            (!self.reconnect_shown.contains(&(sr.clone(), host.clone()))).then(|| (sr.clone(), host, *sid, live.clone(), asked.clone()))
        });
        if let Some((sr, host, sid, live, asked)) = due {
            self.reconnect_shown.insert((sr.clone(), host));
            if let Some(x) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.sr(&sr)) {
                self.dialog = Dialog::Reconnect(Box::new(ReconnectDialog::new(sid, sr.clone(), x.name.clone(), x.address()).following(live, asked)));
            }
        }
    }

    /// What the Reconnect dialog shows of its storage now.
    fn reconnect_view(&self, dl: &ReconnectDialog) -> ReconnectView {
        let Some(d) = self.server(dl.sid).and_then(|s| s.data.as_ref()) else { return ReconnectView::default() };
        let Some(x) = d.sr(&dl.sr) else { return ReconnectView::default() };
        let now = unix_now();
        let running = |v: &VmInfo| matches!(v.power, PowerState::Running | PowerState::Paused);
        let mut users: Vec<String> = d.vms.iter().filter(|v| running(v) && v.disks.iter().any(|k| k.sr == x.rref)).map(|v| v.name.clone()).collect();
        // (a library's discs in running VMs' DVD drives)
        for f in &x.files {
            for (vm, _) in &f.in_drives {
                if !users.contains(vm) && d.vms.iter().any(|v| &v.name == vm && running(v)) {
                    users.push(vm.clone());
                }
            }
        }
        let stuck = x.stuck(now).map(|(what, began)| {
            let what = format!("{}{}", what[..1].to_uppercase(), &what[1..]);
            format!("{} has been waiting for it since {} ({} minutes).", what, fmt_when(began, now, local_offset(now)).trim_start_matches("Today, "), (now - began) / 60)
        });
        let mut on: Vec<&HostInfo> = x.links.iter().filter(|l| l.1).filter_map(|l| d.host(&l.0)).filter(|h| h.is_up()).collect();
        on.sort_by_key(|h| h.is_master);
        let order = on.iter().map(|h| if h.is_master && d.is_pool() { format!("{} (the coordinator, last)", h.name) } else { h.name.clone() }).collect();
        // a share mounted as files (NFS, SMB, ISO libraries) is let go of by hand on a server (as
        // root: only for a uuid that is one, never other text typed on its shell)
        let command = (matches!(x.kind.as_str(), "nfs" | "iso" | "smb" | "cifs") && crate::reconnect::is_uuid(&x.uuid)).then(|| format!("umount -f -l /run/sr-mount/{}", x.uuid));
        let consoles = d.hosts.iter().filter(|h| !h.control_domain.is_empty()).map(|h| (h.rref.clone(), (h.control_domain.clone(), format!("XenServer {}", h.version)))).collect();
        let conn = self.server(dl.sid).map(|s| s.conn.clone());
        ReconnectView { found: true, users, stuck, order, busy: self.sr_busy.contains(&x.rref) && !self.reconnects.contains_key(&x.rref), command, consoles, conn }
    }

    /// Opens the dialog that finds a server's disks, to give one to a VM: in the background the app
    /// looks at them itself (over SSH) or, when it can't, waits for what the command typed on the
    /// server's console reports.
    fn look_for_disks(&mut self, sid: u32, vm: String, host: String, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let dl = WholeDialog::look(sid, vm, host.clone());
        let (conn, tx, ctx, token, stop, by_hand) = (s.conn.clone(), self.tx.clone(), ctx.clone(), dl.token.clone(), dl.stop.clone(), dl.by_hand.clone());
        std::thread::spawn(move || {
            // (given up on once the dialog's closed, or its console asked for)
            let quit = || stop.load(std::sync::atomic::Ordering::Relaxed) || by_hand.lock().unwrap().is_some();
            if let Err(why) = conn.look_at_disks(&host, &token, &quit) {
                by_hand.lock().unwrap().get_or_insert(why);
                ctx.request_repaint();
            }
            let result = conn.find_disks(&host, &token, &stop);
            let _ = tx.send(Msg::DisksLooked { sid, host, token, result });
            ctx.request_repaint();
        });
        self.dialog = Dialog::WholeDisk(Box::new(dl));
    }

    /// What the whole disk dialog shows of its server now.
    fn whole_view(&self, dl: &WholeDialog) -> WholeView {
        let Some(s) = self.server(dl.sid) else { return WholeView::default() };
        let Some(d) = s.data.as_ref() else { return WholeView::default() };
        let (Some(v), Some(h)) = (d.vm(&dl.vm), d.host(&dl.host)) else { return WholeView::default() };
        WholeView {
            found: true,
            vm_name: v.name.clone(),
            host_name: h.name.clone(),
            console: (!h.control_domain.is_empty()).then(|| (h.control_domain.clone(), format!("XenServer {}", h.version))),
            conn: Some(s.conn.clone()),
            disks: d.whole_disks.iter().filter(|w| w.host == dl.host).map(|w| (w.clone(), d.whole_taken(w, &dl.vm), d.seen_of(w))).collect(),
            used: d.used_disks(&dl.host),
        }
    }

    /// Gives a detached library the settings typed in the Repair dialog, in the background.
    fn reattach_job(&mut self, sid: u32, sr: String, lib: IsoLibrary, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        self.sr_busy.insert(sr.clone());
        let prog = self.job(format!("sr:{}", sr), sid, &server, Some(&sr), &lib.name, &format!("Mounting '{}' again from {}", lib.name, lib.location));
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.reattach_sr(&sr, &lib);
            let _ = tx.send(Msg::Reattached { sid, sr, lib, result });
            ctx.request_repaint();
        });
    }

    /// Opens the system's file chooser (on a worker thread, so the window keeps drawing).
    fn pick_iso(&mut self, sid: u32, sr: String, ctx: &egui::Context) {
        let lib = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.sr(&sr)).map(|x| x.name.clone()).unwrap_or_default();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut dialog = rfd::AsyncFileDialog::new().set_title(format!("Upload to {}", lib)).add_filter("ISO images", &["iso", "ISO"]);
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
            if let Some(dir) = home.map(|h| h.join("Downloads")).filter(|d| d.is_dir()) {
                dialog = dialog.set_directory(dir);
            }
            let path = pollster::block_on(dialog.pick_file()).map(|f| f.path().to_path_buf());
            let _ = tx.send(Msg::Picked { sid, sr, path });
            ctx.request_repaint();
        });
    }

    /// Starts copying a file (or a link's file) into ISO library `sr` in the background. A
    /// local file keeps its own name, made into one the library takes.
    fn start_upload(&mut self, sid: u32, sr: String, src: Source, name: Option<String>, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let Some(d) = s.data.as_ref() else { return };
        let Some(x) = d.sr(&sr) else { return };
        let name = match (&src, name) {
            (_, Some(n)) => n,
            (Source::File(p), None) => iso_file_name(&p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()),
            (Source::Web { .. }, None) => return,
        };
        let (web, from) = match &src {
            Source::Web { url, .. } => (true, url.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or("").to_string()),
            Source::File(_) => (false, String::new()),
        };
        let lib = x.name.clone();
        if self.uploads.get(&sr).map_or(false, Upload::active) {
            self.dialog = Dialog::Message { title: "Upload".into(), text: format!("'{}' is already uploading a file. Wait for it to finish, then try again.", lib) };
            return;
        }
        if x.files.iter().any(|f| f.name.eq_ignore_ascii_case(&name)) {
            self.dialog = Dialog::Message { title: "Upload".into(), text: format!("There's already a file named '{}' in '{}'.", name, lib) };
            return;
        }
        // a library only one server sees takes the file on that server
        let address = x.host.as_deref().and_then(|h| d.host(h)).map(|h| h.address.clone());
        let (conn, server, tx, ctx) = (s.conn.clone(), s.name(), self.tx.clone(), ctx.clone());
        let what = if web { format!("Downloading '{}' from {} into '{}'", name, from, lib) } else { format!("Uploading '{}' to '{}'", name, lib) };
        let log = self.add_log(sid, &server, Some(&sr), &lib, &what, "In progress");
        let t = Arc::new(Transfer::default());
        self.uploads.insert(sr.clone(), Upload { sid, lib, name: name.clone(), web, from, t: t.clone(), started: Instant::now(), log, done: None, ended: None });
        std::thread::spawn(move || {
            let result = conn.upload_iso(&sr, address.as_deref(), &src, &name, &t);
            let _ = tx.send(Msg::UploadDone { sr, result });
            ctx.request_repaint();
        });
    }

    /// Checks in the background that a storage answers on a server, for the New VM dialog (one
    /// check at a time for each: a dialog opened again meanwhile gets the same one's answer).
    fn check_sr(&mut self, sid: u32, sr: String, host: Option<String>, ctx: &egui::Context) {
        let Some(conn) = self.server(sid).map(|s| s.conn.clone()) else { return };
        if !self.sr_checking.insert((sid, sr.clone(), host.clone())) {
            return;
        }
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = conn.check_sr(&sr, host.as_deref(), &HashMap::new(), &Trace::default());
            let _ = tx.send(Msg::SrChecked { sid, sr, host, result });
            ctx.request_repaint();
        });
    }

    /// Makes a VM in the background (the dialog waits, showing each call in `trace`).
    fn create_vm(&mut self, sid: u32, mut spec: NewVm, trace: Arc<Trace>, ctx: &egui::Context) -> Option<String> {
        let Some(s) = self.server(sid) else {
            if let Dialog::NewVm(d) = &mut self.dialog {
                d.failed("This pool isn't connected any more. Connect to it again, then try again.".into());
            }
            return None;
        };
        // one with this name is still being made (not in the pool's list yet): this one gets its own
        if self.making.contains_key(&(sid, spec.name.clone())) {
            let taken: Vec<String> = self.making.keys().filter(|(m, _)| *m == sid).map(|(_, n)| n.clone())
                .chain(s.data.iter().flat_map(|d| d.vms.iter().map(|v| v.name.clone()))).collect();
            spec.name = unique_name(&spec.name, &taken);
        }
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let snapshot = s.data.as_ref().map_or(false, |d| d.vms.iter().any(|v| v.snapshot(&spec.template).is_some()));
        self.creating += 1;
        self.making.insert((sid, spec.name.clone()), None);
        let what = match (spec.from_template, snapshot) {
            (true, true) => format!("Creating VM '{}' from a snapshot", spec.name),
            (true, false) => format!("Creating VM '{}' from a template", spec.name),
            _ => format!("Creating VM '{}'", spec.name),
        };
        let prog = self.job(format!("newvm:{}:{}", sid, spec.name), sid, &server, None, &spec.name, &what);
        if let Dialog::NewVm(d) = &mut self.dialog {
            d.watch(prog.clone());
        }
        if let Some(&log) = self.jobs.get(&format!("newvm:{}:{}", sid, spec.name)) {
            self.if_closed(log, format!("'{}' is left half made: when the app opens again, it asks whether to delete it.", spec.name));
        }
        self.remember_unfinished(sid, &spec.name);
        let name = spec.name.clone();
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.create_vm(&spec, &trace);
            let made = result.as_ref().ok().cloned();
            let _ = tx.send(Msg::VmCreated { sid, name: spec.name.clone(), start: spec.start, result });
            ctx.request_repaint();
            // then started, which can take a while: the dialog can close meanwhile
            if let (Some(vm), true) = (made, spec.start) {
                let result = conn.start_traced(&vm, &format!("\"{}\"", spec.name), &trace);
                let _ = tx.send(Msg::VmStarted { sid, vm, name: spec.name.clone(), result });
                ctx.request_repaint();
            }
        });
        Some(name)
    }

    /// The VM `name` is made and started (or that failed): its name is free again, and the
    /// template an Instant VM came from isn't busy any more.
    fn made_vm(&mut self, sid: u32, name: &str) {
        if let Some(Some(tpl)) = self.making.remove(&(sid, name.to_string())) {
            if let Some(s) = self.server_mut(sid) {
                s.busy.remove(&tpl);
            }
        }
    }

    /// Asks GitHub for the latest release in the background (`asked`: from Settings' Check now).
    fn look_for_update(&mut self, asked: bool, ctx: &egui::Context) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = update::latest();
            let _ = tx.send(Msg::UpdateChecked { asked, result });
            ctx.request_repaint();
        });
    }

    /// Downloads the new version into this copy's place, in the background.
    fn install_update(&mut self, ctx: &egui::Context) {
        let Dialog::Update(d) = &mut self.dialog else { return };
        let (Some(exe), Some((url, size)), Some(sig)) = (d.exe.clone(), d.release.download.clone(), d.release.signature.clone()) else { return };
        let version = d.release.version.clone();
        let t = Arc::new(Transfer::default());
        d.transfer = Some(t.clone());
        d.error = None;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = update::install(&url, &sig, &version, size, &exe, &t).map(|_| exe);
            let _ = tx.send(Msg::UpdateInstalled { result });
            ctx.request_repaint();
        });
    }

    /// Why the app shouldn't restart right now (an upload or a VM being made or deleted).
    fn update_blocked(&self) -> Option<&'static str> {
        if self.uploads.values().any(Upload::active) {
            Some("An ISO file is uploading: wait for it to finish first.")
        } else if !self.streams.is_empty() {
            Some("A VM is being exported or imported: wait for it to finish first.")
        } else if self.creating > 0 {
            Some("A new VM is being made: wait for it to finish first.")
        } else if !self.vm_deleting.is_empty() {
            Some("A VM is being deleted: wait for it to finish first.")
        } else {
            None
        }
    }

    /// Turns a server on in the background, as XenCenter does: the pool's coordinator sends it a
    /// Wake-on-LAN signal (host.power_on), from inside the servers' network. Only when the pool
    /// can't (it's the coordinator itself or a lone server, the pool doesn't answer, or it failed)
    /// does this computer send it (when its card's address is known). Then, under Activities, it's
    /// waited for till it answers (`check_waking`).
    fn power_on(&mut self, sid: u32, host: Option<String>, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let key = host.clone().unwrap_or_else(|| format!("srv:{}", sid));
        if self.host_waking.contains_key(&key) {
            return;
        }
        let connected = s.state == ConnState::Connected;
        let (name, target, through_pool) = match &host {
            Some(r) => {
                let Some(h) = s.data.as_ref().and_then(|d| d.host(r)) else { return };
                // (a coordinator whose card isn't in the last look: its address kept from before)
                let kept = s.wake.as_ref().filter(|w| h.is_master && w.0 == h.name).map(|w| w.1.clone());
                (h.name.clone(), h.wake_target().or(kept), connected && !h.is_master)
            }
            None => match &s.wake {
                Some((n, w)) => (n.clone(), Some(w.clone()), false),
                None => return,
            },
        };
        // (the demo's servers aren't on this network: nothing is sent from here)
        let target = target.filter(|_| !s.conn.is_demo());
        let (conn, server) = (s.conn.clone(), s.name());
        let log = self.add_log(sid, &server, None, &name, &format!("Turning on server '{}'", name), "In progress");
        self.log[log].activity = true;
        let prog = self.progress(log);
        self.host_waking.insert(key.clone(), Waking { sid, host: host.clone(), name: name.clone(), since: Instant::now(), log });
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let pool = match (&host, through_pool) {
                (Some(r), true) => Some(conn.power_on_host(r)),
                _ => None,
            };
            let here = match &pool {
                Some(Ok(())) => None,
                _ => target.map(|t| crate::conn::send_wake(&t)),
            };
            let _ = tx.send(Msg::PoweredOn { sid, key, name, log, here, pool });
            ctx.request_repaint();
        });
    }

    /// Servers told to turn on: done once they answer, failed when they haven't in `WAKE_LIMIT`.
    fn check_waking(&mut self) {
        let keys: Vec<String> = self.host_waking.keys().cloned().collect();
        for key in keys {
            let w = &self.host_waking[&key];
            let up = self.server(w.sid).map_or(false, |s| {
                s.state == ConnState::Connected
                    && match &w.host {
                        Some(r) => s.data.as_ref().and_then(|d| d.host(r)).map_or(false, |h| h.is_up()),
                        None => true,
                    }
            });
            if !up && w.since.elapsed() < WAKE_LIMIT {
                continue;
            }
            let Some(w) = self.host_waking.remove(&key) else { continue };
            if up {
                self.end_log(w.log, "Done", Some(format!("Turned on server '{}'", w.name)));
            } else {
                let text = format!("'{}' didn't answer within {} minutes of being told to turn on: Wake-on-LAN may be off in its firmware (BIOS or UEFI) or for its network card, or it has no power", w.name, WAKE_LIMIT.as_secs() / 60);
                self.end_log(w.log, "Failed", Some(text));
            }
        }
    }

    /// Puts a server in maintenance mode (`exit` None), or takes it out (Some: whether its VMs come
    /// back), in the background.
    fn maintenance(&mut self, sid: u32, host: String, name: String, exit: Option<bool>, ctx: &egui::Context) {
        let Some((conn, server)) = self.server(sid).map(|s| (s.conn.clone(), s.name())) else { return };
        if self.host_maint.contains_key(&host) {
            return;
        }
        let what = match exit {
            None => format!("Putting server '{}' in maintenance mode", name),
            Some(_) => format!("Taking server '{}' out of maintenance mode", name),
        };
        let log = self.add_log(sid, &server, None, &name, &what, "In progress");
        self.log[log].activity = true;
        if exit.is_none() {
            self.if_closed(log, format!("'{}' may be left not taking VMs with only some of its VMs moved off.", name));
        }
        let prog = self.progress(log);
        self.host_maint.insert(host.clone(), exit.is_none());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let msg = match exit {
                None => Msg::MaintenanceIn { result: conn.enter_maintenance(&host, true), sid, host, name, log },
                Some(back) => Msg::MaintenanceOut { result: conn.exit_maintenance(&host, back), sid, host, name, log },
            };
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }

    /// Shuts a server down, or (`reboot`) restarts it, in the background (its VMs moved or
    /// stopped first).
    fn shutdown_host(&mut self, sid: u32, host: String, name: String, reboot: bool, ctx: &egui::Context) {
        let Some((conn, server)) = self.server(sid).map(|s| (s.conn.clone(), s.name())) else { return };
        let what = format!("{} server '{}'", if reboot { "Restarting" } else { "Shutting down" }, name);
        let log = self.add_log(sid, &server, None, &name, &what, "In progress");
        self.if_closed(log, format!("'{}' may not be {}, and be left not taking VMs with only some of its VMs moved off.", name, if reboot { "restarted" } else { "shut down" }));
        let prog = self.progress(log);
        self.host_busy.insert(host.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = if reboot { conn.reboot_host(&host) } else { conn.shutdown_host(&host) };
            let _ = tx.send(Msg::HostShutdown { sid, host, name, reboot, log, result });
            ctx.request_repaint();
        });
    }

    /// Moves a VM as `m` says, in the background: its progress in Activities, "Moving…" on it.
    /// Whether it began (its pool and VM are still there).
    fn move_vm(&mut self, sid: u32, m: MoveVm, ctx: &egui::Context) -> bool {
        self.move_vm_on(sid, m, None, ctx)
    }

    /// `move_vm`, on the line it waited on under Activities (Migrate VMs), when it did.
    fn move_vm_on(&mut self, sid: u32, m: MoveVm, waited: Option<usize>, ctx: &egui::Context) -> bool {
        let Some(s) = self.server(sid) else { return false };
        let Some(d) = s.data.as_ref() else { return false };
        let Some(v) = d.vm(&m.vm) else { return false };
        let name = v.name.clone();
        let to = d.host(&m.host).map(|h| h.name.clone()).unwrap_or_default();
        let here = v.home().map_or(true, |h| h == m.host);
        let disks = m.disks.len();
        let text = match (here, disks) {
            (true, 1) => format!("Moving the disk of VM '{}' to other storage", name),
            (true, _) => format!("Moving the disks of VM '{}' to other storage", name),
            (false, 0) => format!("Moving VM '{}' to {}", name, to),
            (false, _) => format!("Moving VM '{}' and its disks to {}", name, to),
        };
        let (conn, tx, ctx, server, vm) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name(), m.vm.clone());
        let log = match waited.filter(|&l| l < self.log.len()) {
            Some(l) => {
                let e = &mut self.log[l];
                (e.text, e.started, e.if_closed) = (text, Instant::now(), None);
                l
            }
            None => self.add_log(sid, &server, Some(&vm), &name, &text, "In progress"),
        };
        if !m.running && disks > 0 {
            // a shut-down VM's disks are copied one by one and swapped in by the app
            self.if_closed(log, format!("The disk being copied is left half copied on the new storage (delete it there); '{}' keeps working from where its disks are.", name));
        }
        let prog = self.progress(log);
        if let Some(s) = self.server_mut(sid) {
            s.busy.insert(vm.clone(), ("Moving…".into(), "move"));
        }
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.move_vm(&m);
            let _ = tx.send(Msg::Moved { sid, vm, name, log, result });
            ctx.request_repaint();
        });
        true
    }

    /// Moves several VMs of a pool, one after the other (Migrate VMs): the first now, the rest
    /// waiting their turn, "Waiting to move…" on them. With some already going, they wait after
    /// those.
    fn move_many(&mut self, sid: u32, list: Vec<MoveVm>, ctx: &egui::Context) {
        let mut list: VecDeque<MoveVm> = list.into();
        if !self.move_queue.contains_key(&sid) {
            let Some(first) = list.pop_front() else { return };
            let vm = first.vm.clone();
            if !self.move_vm(sid, first, ctx) {
                return;
            }
            self.move_queue.insert(sid, (vm, VecDeque::new()));
        }
        // the others: each its line under Activities, waiting
        let mut waiting = vec![];
        for m in list {
            let Some((server, name, to)) = self.server(sid).and_then(|s| {
                let d = s.data.as_ref()?;
                Some((s.name(), d.vm(&m.vm)?.name.clone(), d.host(&m.host).map(|h| h.name.clone()).unwrap_or_default()))
            }) else {
                continue;
            };
            let log = self.add_log(sid, &server, Some(&m.vm), &name, &format!("Waiting its turn to move VM '{}' to {}", name, to), "In progress");
            self.if_closed(log, format!("'{}' isn't moved: it stays where it is.", name));
            if let Some(s) = self.server_mut(sid) {
                s.busy.insert(m.vm.clone(), ("Waiting to move…".into(), "move"));
            }
            waiting.push((m, log));
        }
        if let Some(q) = self.move_queue.get_mut(&sid) {
            q.1.extend(waiting);
        }
    }

    /// A VM of a pool's Migrate VMs has moved (or failed to): the next one waiting goes.
    fn move_next(&mut self, sid: u32, moved: &str, ctx: &egui::Context) {
        if self.move_queue.get(&sid).map_or(true, |q| q.0 != moved) {
            return;
        }
        while let Some((m, log)) = self.move_queue.get_mut(&sid).and_then(|q| q.1.pop_front()) {
            if let Some(s) = self.server_mut(sid) {
                s.busy.remove(&m.vm);
            }
            let vm = m.vm.clone();
            if self.move_vm_on(sid, m, Some(log), ctx) {
                if let Some(q) = self.move_queue.get_mut(&sid) {
                    q.0 = vm;
                }
                return;
            }
            // (it, or its pool, is gone)
            self.end_log(log, "Cancelled", None);
        }
        self.move_queue.remove(&sid);
    }

    /// Says what a snapshot job came to, in a message; several deleted at once, what each says
    /// adds up in the one message.
    fn snapshot_message(&mut self, title: &str, text: String) {
        match &mut self.dialog {
            Dialog::Message { title: was, text: said } if was == title && title == "Delete Snapshot" => {
                said.push_str("\n\n");
                said.push_str(&text);
            }
            _ => self.dialog = Dialog::Message { title: title.into(), text },
        }
    }

    /// A log entry ends: how it went, and (when given) what it says now.
    fn end_log(&mut self, log: usize, status: &str, text: Option<String>) {
        if let Some(e) = self.log.get_mut(log) {
            e.status = status.into();
            if let Some(t) = text {
                e.text = t;
            }
        }
    }

    /// A server's pool is looked at again right away.
    fn refresh_soon(&mut self, sid: u32) {
        if let Some(s) = self.server_mut(sid) {
            s.next_refresh = Instant::now();
        }
    }

    /// Each pool with an update channel has its updates read (its /updates, which asks the
    /// server only, not the channel) every fifteen minutes, and again after a fetch or an update.
    fn poll_pool_updates(&mut self, ctx: &egui::Context) {
        let due: Vec<(u32, Arc<dyn Connection>)> = self
            .servers
            .iter()
            .filter(|s| s.data.as_ref().map_or(false, |d| d.update_channel.is_some() && d.last_update_sync.is_some()))
            .filter(|s| self.pool_updates.get(&s.id).map_or(true, |(t, _)| t.elapsed() >= POOL_UPDATES_EVERY))
            .filter(|s| !self.pool_updates_busy.contains_key(&s.id) && !self.pool_syncing.contains(&s.id))
            .map(|s| (s.id, s.conn.clone()))
            .collect();
        for (sid, conn) in due {
            self.pool_updates_busy.insert(sid, Instant::now());
            let (tx, ctx) = (self.tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                let result = conn.pool_updates();
                let _ = tx.send(Msg::PoolUpdatesRead { sid, result });
                ctx.request_repaint();
            });
        }
    }

    /// A pool's updates in words, and how they stand (None when it has no channel to speak of).
    fn pool_update_status(&self, sid: u32) -> Option<(String, Standing)> {
        let d = self.server(sid)?.data.as_ref()?;
        if self.pool_runs.get(&sid).map_or(false, |r| r.ended().is_none()) {
            return Some(("Updating now…".into(), Standing::Unknown));
        }
        let found = self.pool_updates.get(&sid).and_then(|(_, r)| r.as_ref().ok());
        d.update_status(found, crate::pool_update::now())
    }

    /// Opens a pool's License dialog, and tries its license server from this computer.
    fn open_license(&mut self, sid: u32, ctx: &egui::Context) {
        let hosts = self.server(sid).and_then(|s| s.data.as_ref()).map(|d| d.hosts.clone()).unwrap_or_default();
        self.dialog = Dialog::License(Box::new(LicenseDialog::new(sid, &hosts)));
        self.license_probe(ctx);
        // (and the pool read again, for the servers' latest)
        self.refresh_soon(sid);
    }

    /// The License dialog's license server, tried from this computer in the background.
    fn license_probe(&mut self, ctx: &egui::Context) {
        let Dialog::License(d) = &self.dialog else { return };
        let (sid, (address, port)) = (d.sid, d.target());
        let conn = self.server(sid).map(|s| s.conn.clone());
        let Dialog::License(d) = &mut self.dialog else { return };
        let Some(conn) = conn.filter(|_| !address.is_empty()) else {
            (d.probe, d.probing) = (None, false);
            return;
        };
        d.probing = true;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let probe = conn.probe_license_server(&address, &port);
            let _ = tx.send(Msg::LicenseProbed { sid, probe });
            ctx.request_repaint();
        });
    }

    /// Has every server of a pool get its license again, now; first pointing them all at the
    /// license server `to` (address, port), when given.
    fn license_renew(&mut self, sid: u32, to: Option<(String, String)>, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let Some(d) = s.data.as_ref() else { return };
        let (conn, server) = (s.conn.clone(), s.name());
        let mut hosts: Vec<&HostInfo> = d.hosts.iter().filter(|h| !h.edition_name().is_empty()).collect();
        hosts.sort_by_key(|h| (!h.is_master, h.name.to_lowercase()));
        let hosts: Vec<(String, String, String)> = hosts.iter().map(|h| (h.rref.clone(), h.name.clone(), h.edition.clone())).collect();
        if hosts.is_empty() {
            return;
        }
        // (where they pointed before, to go back to)
        let before = d.hosts.iter().filter(|h| !h.license_server.is_empty()).min_by_key(|h| !h.is_master).map(|h| if h.license_port.is_empty() { h.license_server.clone() } else { format!("{}:{}", h.license_server, h.license_port) });
        let text = match &to {
            Some((a, p)) => format!(
                "Pointing {}'s servers at license server {}{}{}",
                server,
                a,
                if p.is_empty() { String::new() } else { format!(":{}", p) },
                before.map(|b| format!(" (before: {})", b)).unwrap_or_default()
            ),
            None => format!("Renewing {}'s license: each server asks its license server again", server),
        };
        let log = self.add_log(sid, &server, None, &server, &text, "In progress");
        if let Dialog::License(dl) = &mut self.dialog {
            if dl.sid == sid {
                dl.working = Some(if to.is_some() { "change" } else { "renew" });
                dl.tried = None;
            }
        }
        let prog = self.progress(log);
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let mut results: Vec<(String, Result<(), ApiError>)> = vec![];
            if let Some((a, p)) = &to {
                for (r, name, _) in &hosts {
                    if let Err(e) = conn.set_license_server(r, a, p) {
                        results.push((name.clone(), Err(e)));
                    }
                }
                // (not every one pointed there: none is asked for a license)
                if !results.is_empty() {
                    let _ = tx.send(Msg::LicenseTried { sid, log, moved_to: None, results });
                    ctx.request_repaint();
                    return;
                }
            }
            for (r, name, edition) in &hosts {
                results.push((name.clone(), conn.apply_edition(r, edition)));
            }
            let _ = tx.send(Msg::LicenseTried { sid, log, moved_to: to, results });
            ctx.request_repaint();
        });
    }

    /// What the License dialog shows of a pool.
    fn license_view(&self, sid: u32) -> LicenseView {
        let s = self.server(sid);
        let d = s.and_then(|s| s.data.as_ref());
        let mut alerts: Vec<XenMessage> = self.messages.get(&sid).map(|c| c.list.iter().filter(|m| crate::license::about_license(m)).cloned().collect()).unwrap_or_default();
        alerts.sort_by_key(|m| std::cmp::Reverse(m.time));
        LicenseView {
            pools: self.servers.iter().filter(|s| s.data.is_some()).map(|s| (s.id, s.name())).collect(),
            name: s.map(|s| s.name()).unwrap_or_default(),
            hosts: d.map(|d| d.hosts.clone()).unwrap_or_default(),
            alerts,
            names: d.map(|d| d.hosts.iter().map(|h| (h.uuid.clone(), h.name.clone())).collect()).unwrap_or_default(),
            now: unix_now(),
        }
    }

    /// What the Updates dialog shows of a pool.
    fn pool_view(&self, sid: u32) -> PoolView {
        let s = self.server(sid);
        let d = s.and_then(|s| s.data.as_ref());
        let mut hosts: Vec<(String, String, bool, bool)> = vec![];
        if let Some(d) = d {
            let mut hs: Vec<&HostInfo> = d.hosts.iter().collect();
            hs.sort_by_key(|h| (!h.is_master, h.name.to_lowercase()));
            hosts = hs.iter().map(|h| (h.rref.clone(), h.name.clone(), h.is_up(), h.pending_guidance.iter().any(|g| g.starts_with("reboot_host")))).collect();
        }
        PoolView {
            pools: self.servers.iter().filter(|s| s.data.is_some()).map(|s| (s.id, s.name())).collect(),
            name: s.map(|s| s.name()).unwrap_or_default(),
            channel: d.and_then(|d| d.update_channel.clone()),
            bundle: d.map_or(false, |d| d.update_bundle),
            xcp: d.map_or(false, |d| d.hosts.iter().any(|h| h.brand.to_lowercase().contains("xcp"))),
            status: self.pool_update_status(sid),
            found: self.pool_updates.get(&sid).map(|(_, r)| r.clone()),
            never_checked: d.map_or(false, |d| d.last_update_sync.is_none()),
            reading: self.pool_updates_busy.get(&sid).map(|t| t.elapsed()),
            vm_names: d.map(|d| d.vms.iter().map(|v| (v.rref.clone(), v.name.clone())).collect()).unwrap_or_default(),
            vms: d
                .map(|d| {
                    d.vms
                        .iter()
                        .filter(|v| v.power == PowerState::Running)
                        .map(|v| PlanVm { rref: v.rref.clone(), mem: if v.mem_actual > 0 { v.mem_actual } else { v.mem_dyn_max }, disks: v.disks.iter().filter(|k| k.kind == "Disk" && !k.vdi.is_empty()).map(|k| (k.device.clone(), k.size, k.sr.clone())).collect() })
                        .collect()
                })
                .unwrap_or_default(),
            srs: d
                .map(|d| {
                    d.srs
                        .iter()
                        .filter(|x| !x.is_iso() && x.size > 0)
                        .map(|x| match (x.kind == "udev", &x.host) {
                            // (a server's whole disk: a VM's with it can't be moved away)
                            (true, _) => PlanSr { rref: x.rref.clone(), free: 0, seen_by: vec![], live_out: false, live_in: false },
                            (_, Some(h)) => PlanSr { rref: x.rref.clone(), free: (x.size - x.used).max(0), seen_by: vec![h.clone()], live_out: x.live_out, live_in: x.live_in },
                            (_, None) => PlanSr { rref: x.rref.clone(), free: (x.size - x.used).max(0), seen_by: x.links.iter().filter(|l| l.1).map(|l| l.0.clone()).collect(), live_out: x.live_out, live_in: x.live_in },
                        })
                        .collect()
                })
                .unwrap_or_default(),
            room: d.map(|d| d.hosts.iter().filter(|h| h.is_up() && h.enabled).map(|h| (h.rref.clone(), h.mem_free)).collect()).unwrap_or_default(),
            stuck: d
                .map(|d| {
                    d.vms
                        .iter()
                        .filter(|v| matches!(v.power, PowerState::Running | PowerState::Paused) && v.host.is_some() && v.host == v.storage_host)
                        .filter_map(|v| d.host(v.host.as_deref()?).map(|h| (h.rref.clone(), h.name.clone(), v.name.clone())))
                        .collect()
                })
                .unwrap_or_default(),
            hosts,
            checking: self.pool_syncing.contains(&sid),
            check_error: self.pool_sync_error.get(&sid).cloned(),
            run: self.pool_runs.get(&sid).cloned(),
            schedule: self.schedule_of(sid).cloned(),
            waiting: s.and_then(|s| self.updates_due.get(&s.conn.hostname().to_lowercase())).map(|w| w.1.clone()),
        }
    }

    /// A pool's update to come at a day and time of its own (or that didn't start then).
    fn schedule_of(&self, sid: u32) -> Option<&Scheduled> {
        let host = self.server(sid)?.conn.hostname();
        self.update_schedules.iter().find(|x| x.is_for(&host))
    }

    /// Sets a server's update to come, or forgets it (None). The demo's is only for this session.
    fn set_schedule(&mut self, host: &str, to: Option<Scheduled>) {
        self.update_schedules.retain(|x| !x.is_for(host));
        self.update_schedules.extend(to);
        self.updates_due.remove(&host.to_lowercase());
        if self.shot_path.is_some() {
            return;
        }
        let demo: Vec<String> = self.servers.iter().filter(|s| s.conn.is_demo()).map(|s| s.conn.hostname()).collect();
        let kept: Vec<Scheduled> = self.update_schedules.iter().filter(|x| !demo.iter().any(|h| x.is_for(h))).cloned().collect();
        if let Err(e) = update_schedule::save(&kept) {
            eprintln!("Couldn't keep the scheduled updates: {}", e);
            if matches!(self.dialog, Dialog::None | Dialog::PoolUpdate(_)) {
                self.dialog = Dialog::Message { title: "Schedule Update".into(), text: format!("The change couldn't be written to this computer's settings, so it's lost if the app closes.\n\n{}", e) };
            }
        }
    }

    /// Schedules a pool's update, as chosen in its Updates dialog.
    fn schedule_update(&mut self, sid: u32, x: Scheduled) {
        let Some(server) = self.server(sid).map(|s| s.name()) else { return };
        let text = format!("Scheduled {}'s update for {}", server, update_schedule::when(x.at, unix_now()));
        self.add_log(sid, &server, None, &server, &text, "Done");
        self.set_schedule(&x.host.clone(), Some(x));
    }

    /// Starts the updates whose time has come, each once its pool is connected and its list has
    /// been read since; one that can't start in time is given up on, and says why. And keeps the
    /// computer awake for them (and while any pool's being updated).
    fn run_schedules(&mut self, ctx: &egui::Context) {
        let now = unix_now();
        // (as the app starts: once the saved servers are being connected to)
        let ready = self.keychain.is_some();
        let due: Vec<Scheduled> = self.update_schedules.iter().filter(|x| ready && x.within(0, now)).cloned().collect();
        for x in due {
            let key = x.host.to_lowercase();
            let (since, why) = self.updates_due.entry(key.clone()).or_insert_with(|| (now, "the app was closed, or this computer was asleep".into())).clone();
            let sid = self.servers.iter().find(|s| x.is_for(&s.conn.hostname())).map(|s| s.id);
            if update_schedule::turn(x.at, since, now) == Turn::Missed {
                let server = sid.and_then(|sid| self.server(sid)).map_or(x.host.clone(), |s| s.name());
                self.notice(sid.unwrap_or_default(), &server, None, &server, &format!("{}'s update, scheduled for {}, didn't start: {}", server, update_schedule::when(x.at, now), why), "Failed");
                self.set_schedule(&x.host.clone(), Some(Scheduled { missed: Some(why), ..x }));
                self.show_scheduled = sid;
                continue;
            }
            match self.start_scheduled(&x, sid, since, ctx) {
                Ok(()) => self.set_schedule(&x.host, None),
                Err(why) => {
                    self.updates_due.insert(key, (since, why));
                    crate::shown::repaint_after(ctx, Duration::from_secs(2));
                }
            }
        }
        // (its steps, or why it didn't start, in the Updates dialog: seen without looking for it)
        if let Some(sid) = self.show_scheduled.filter(|_| matches!(self.dialog, Dialog::None) && self.console.is_none()) {
            if self.server(sid).map_or(true, |s| s.data.is_some()) {
                self.show_scheduled = None;
                if self.server(sid).is_some() {
                    self.dialog = Dialog::PoolUpdate(Box::new(PoolUpdateDialog::new(sid, self.schedule_of(sid))));
                }
            }
        }
        let updating = self.pool_runs.values().any(|r| r.ended().is_none());
        let stay = updating || self.update_schedules.iter().any(|x| x.awake && x.missed.is_none());
        if stay != self.awake.is_some() && self.shot_path.is_none() {
            self.awake = stay.then(|| crate::awake::Awake::new(if updating { "A pool is being updated" } else { "A pool's update is scheduled" }));
        }
    }

    /// Starts an update whose time has come (`since`: when that was first seen), or says what it's
    /// waiting for.
    fn start_scheduled(&mut self, x: &Scheduled, sid: Option<u32>, since: i64, ctx: &egui::Context) -> Result<(), String> {
        let sid = sid.ok_or("the app wasn't connected to the pool")?;
        let s = self.server(sid).filter(|s| s.state == ConnState::Connected).ok_or("the pool didn't answer")?;
        let (server, d) = (s.name(), s.data.as_ref().ok_or("the pool didn't answer")?);
        if d.update_channel.is_none() || d.last_update_sync.is_none() {
            return Err("the pool has no updates fetched from its channel".into());
        }
        if self.pool_syncing.contains(&sid) {
            return Err("the pool was still fetching updates from its channel".into());
        }
        if self.pool_runs.get(&sid).map_or(false, |r| r.ended().is_none()) || self.pool_upgrades.get(&sid).map_or(false, |r| r.steps.ended().is_none()) {
            return Err("another update of the pool was under way".into());
        }
        // its list as it is now: one read before is read again (see poll_pool_updates); one that
        // couldn't be read, again a minute later
        let read = self.pool_updates.get(&sid).map(|(t, r)| (t.elapsed(), r.as_ref().err().cloned()));
        match read {
            Some((ago, None)) if (ago.as_secs() as i64) <= unix_now() - since => {}
            Some((ago, Some(e))) if ago < Duration::from_secs(60) => return Err(format!("its updates couldn't be read ({})", e)),
            _ => {
                self.pool_updates.remove(&sid);
                return Err("its updates were still being read".into());
            }
        }
        match self.pool_view(sid).plan(x.restart, x.stuck) {
            Some(plan) => {
                self.unseen_runs.insert(sid);
                self.update_pool(sid, plan, ctx);
            }
            None => self.notice(sid, &server, None, &server, &format!("{}'s scheduled update had nothing to install: every server is up to date", server), "Done"),
        }
        self.show_scheduled = Some(sid);
        Ok(())
    }

    /// Fetches a pool's latest updates from its channel, in the background.
    fn sync_pool(&mut self, sid: u32, ctx: &egui::Context) {
        let Some((conn, server)) = self.server(sid).map(|s| (s.conn.clone(), s.name())) else { return };
        if !self.pool_syncing.insert(sid) {
            return;
        }
        self.pool_sync_error.remove(&sid);
        let log = self.add_log(sid, &server, None, &server, &format!("Fetching {}'s updates from its channel", server), "In progress");
        let prog = self.progress(log);
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.sync_updates();
            let _ = tx.send(Msg::PoolSynced { sid, log, result });
            ctx.request_repaint();
        });
    }

    /// Updates a pool as `plan` says, in the background: its steps in the Updates dialog, the
    /// calls in Activities.
    fn update_pool(&mut self, sid: u32, plan: crate::pool_update::Plan, ctx: &egui::Context) {
        let Some((conn, server)) = self.server(sid).map(|s| (s.conn.clone(), s.name())) else { return };
        if self.pool_runs.get(&sid).map_or(false, |r| r.ended().is_none()) {
            return;
        }
        let log = self.add_log(sid, &server, None, &server, &format!("Updating {}", server), "In progress");
        self.if_closed(
            log,
            "It stops after the step under way: the servers after it aren't updated, one may be left not taking VMs, and VMs shut down for a restart aren't started again.".into(),
        );
        let prog = self.progress(log);
        let run = Arc::new(UpdateRun::new(prog.trace.clone()));
        self.pool_runs.insert(sid, run.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let say = tx.clone();
            let restarting = move |host: &str, back: bool| {
                let _ = say.send(Msg::UpdateRestarting { host: host.to_string(), back });
            };
            let result = crate::pool_update::run(conn.as_ref(), &plan, &run, &restarting);
            let _ = tx.send(Msg::PoolUpdated { sid, log, result });
            ctx.request_repaint();
        });
    }

    /// Opens a pool's Rolling Pool Upgrade: the one under way, else a new one (one that ended is
    /// behind it).
    fn open_upgrade(&mut self, sid: u32) {
        if self.pool_upgrades.get(&sid).map_or(false, |r| r.steps.ended().is_some()) {
            self.pool_upgrades.remove(&sid);
        }
        self.dialog = Dialog::PoolUpgrade(Box::new(UpgradeDialog::new(sid)));
    }

    /// What the Rolling Pool Upgrade dialog shows of a pool.
    fn upgrade_view(&self, sid: u32) -> UpgradeView {
        let s = self.server(sid);
        let d = s.and_then(|s| s.data.as_ref());
        let mut hosts: Vec<UpHost> = d.map(|d| d.hosts.iter().map(|h| UpHost { rref: h.rref.clone(), name: h.name.clone(), version: h.version.clone(), coordinator: h.is_master, up: h.is_up() }).collect()).unwrap_or_default();
        hosts.sort_by_key(|h| (!h.coordinator, h.name.to_lowercase()));
        let brand = d.and_then(|d| d.hosts.iter().min_by_key(|h| !h.is_master)).map(|h| h.brand.clone()).filter(|b| !b.is_empty()).unwrap_or_else(|| "XenServer".into());
        UpgradeView {
            pools: self.servers.iter().filter(|s| s.data.is_some()).map(|s| (s.id, s.name())).collect(),
            name: s.map(|s| s.name()).unwrap_or_default(),
            brand,
            hosts,
            vm_names: d.map(|d| d.vms.iter().map(|v| (v.rref.clone(), v.name.clone())).collect()).unwrap_or_default(),
            run: self.pool_upgrades.get(&sid).cloned(),
        }
    }

    /// Checks a pool can be upgraded as asked, in the background, into its dialog.
    fn upgrade_check(&mut self, ask: crate::pool_upgrade::Ask, ctx: &egui::Context) {
        let Dialog::PoolUpgrade(d) = &self.dialog else { return };
        let sid = d.sid;
        let Some(conn) = self.server(sid).map(|s| s.conn.clone()) else { return };
        let brand = self.upgrade_view(sid).brand;
        let slot = Arc::new(Mutex::new(None));
        if let Dialog::PoolUpgrade(d) = &mut self.dialog {
            d.checking = Some((Instant::now(), slot.clone()));
        }
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let checked = crate::pool_upgrade::check(conn.as_ref(), &ask, &brand);
            *slot.lock().unwrap() = Some(checked);
            ctx.request_repaint();
        });
    }

    /// Upgrades a pool as `plan` says, in the background: its steps in the Rolling Pool Upgrade
    /// dialog, the calls in Activities.
    fn upgrade_pool(&mut self, sid: u32, plan: crate::pool_upgrade::Plan, ctx: &egui::Context) {
        let Some((conn, server)) = self.server(sid).map(|s| (s.conn.clone(), s.name())) else { return };
        if self.pool_upgrades.get(&sid).map_or(false, |r| r.steps.ended().is_none()) {
            return;
        }
        let log = self.add_log(sid, &server, None, &server, &format!("Upgrading {} to {}", server, plan.to()), "In progress");
        self.if_closed(
            log,
            "It stops after the step under way: the server being reinstalled carries on by itself, but it may be left not taking VMs, its VMs aren't brought back, and the servers after it aren't upgraded.".into(),
        );
        let prog = self.progress(log);
        let run = Arc::new(UpgradeRun::new(UpdateRun::new(prog.trace.clone())));
        self.pool_upgrades.insert(sid, run.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let say = tx.clone();
            let restarting = move |host: &str, back: bool| {
                let _ = say.send(Msg::UpdateRestarting { host: host.to_string(), back });
            };
            let result = crate::pool_upgrade::run(conn.as_ref(), &plan, &run, &restarting);
            let _ = tx.send(Msg::PoolUpgraded { sid, log, result });
            ctx.request_repaint();
        });
    }

    /// Deletes a VM (and, with `disks`, its disks) in the background.
    fn delete_vm(&mut self, sid: u32, vm: String, name: String, disks: bool, ctx: &egui::Context) {
        let Some((conn, server)) = self.server(sid).map(|s| (s.conn.clone(), s.name())) else { return };
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        self.vm_deleting.insert(vm.clone());
        let prog = self.job(format!("vmdel:{}", vm), sid, &server, Some(&vm), &name, &format!("Deleting VM '{}'", name));
        if let Some(&log) = self.jobs.get(&format!("vmdel:{}", vm)) {
            self.if_closed(log, format!("'{}' may be left shut down, with only some of its disks deleted.", name));
        }
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.delete_vm(&vm, disks);
            let _ = tx.send(Msg::VmDeleted { sid, vm, name, result });
            ctx.request_repaint();
        });
    }

    /// Takes a snapshot of a VM in the background, its icon turning meanwhile.
    fn take_snapshot(&mut self, sid: u32, vm: String, name: String, description: String, memory: bool, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let Some(v) = s.data.as_ref().and_then(|d| d.vm(&vm)) else { return };
        let what = if memory { "with its memory" } else { "of its disks" };
        let text = format!("Taking snapshot '{}' of VM '{}' ({})", name, v.name, what);
        let (conn, tx, ctx, server, vm_name) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name(), v.name.clone());
        let log = self.add_log(sid, &server, Some(&vm), &vm_name, &text, "In progress");
        let prog = self.progress(log);
        if let Some(s) = self.server_mut(sid) {
            s.busy.insert(vm.clone(), ("Taking a snapshot…".into(), "snapshot"));
        }
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.snapshot_vm(&vm, &name, &description, memory).map(|_| vec![]);
            let _ = tx.send(Msg::SnapDone { sid, vm, snap: None, log, title: "Take Snapshot", text, result });
            ctx.request_repaint();
        });
    }

    /// Snapshot schedule work in the background (`key` as in `sched_busy`), logged as `doing`,
    /// then `done` or `failed`.
    fn schedule_job(&mut self, sid: u32, key: String, doing: String, done: String, failed: String, work: impl FnOnce(&dyn Connection) -> Result<String, ApiError> + Send + 'static, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let log = self.add_log(sid, &server, None, &server, &doing, "In progress");
        let prog = self.progress(log);
        self.sched_busy.insert(key.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = work(conn.as_ref());
            let _ = tx.send(Msg::ScheduleDone { sid, key, log, done, failed, result });
            ctx.request_repaint();
        });
    }

    fn save_schedule(&mut self, sid: u32, x: ScheduleInfo, ctx: &egui::Context) {
        // (said on this computer's clock)
        let here = match self.server(sid).and_then(|s| s.data.as_ref()) {
            Some(d) => x.here(d).summary(),
            None => x.summary(),
        };
        let (doing, done, failed) = if x.rref.is_empty() {
            (format!("Making snapshot schedule '{}'", x.name), format!("Made snapshot schedule '{}': {}", x.name, here), format!("Couldn't make snapshot schedule '{}'", x.name))
        } else {
            (format!("Saving snapshot schedule '{}'", x.name), format!("Saved snapshot schedule '{}': {}", x.name, here), format!("Couldn't save snapshot schedule '{}'", x.name))
        };
        self.schedule_job(sid, format!("save:{}", sid), doing, done, failed, move |c| c.save_schedule(&x), ctx);
    }

    fn delete_schedule(&mut self, sid: u32, vmss: String, ctx: &egui::Context) {
        let name = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.schedules.iter().find(|x| x.rref == vmss)).map(|x| x.name.clone()).unwrap_or_default();
        let (doing, done, failed) = (format!("Deleting snapshot schedule '{}'", name), format!("Deleted snapshot schedule '{}'", name), format!("Couldn't delete snapshot schedule '{}'", name));
        let r = vmss.clone();
        self.schedule_job(sid, vmss, doing, done, failed, move |c| c.delete_schedule(&r).map(|_| String::new()), ctx);
    }

    fn enable_schedule(&mut self, sid: u32, vmss: String, on: bool, ctx: &egui::Context) {
        let name = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.schedules.iter().find(|x| x.rref == vmss)).map(|x| x.name.clone()).unwrap_or_default();
        let (doing, done, failed) = if on {
            (format!("Turning on snapshot schedule '{}'", name), format!("Turned on snapshot schedule '{}'", name), format!("Couldn't turn on snapshot schedule '{}'", name))
        } else {
            (format!("Pausing snapshot schedule '{}'", name), format!("Paused snapshot schedule '{}'", name), format!("Couldn't pause snapshot schedule '{}'", name))
        };
        let r = vmss.clone();
        self.schedule_job(sid, vmss, doing, done, failed, move |c| c.set_schedule_enabled(&r, on).map(|_| String::new()), ctx);
    }

    /// Runs a snapshot schedule now (the server's vmss plugin, as at its times). The plugin
    /// answers "True", or what went wrong; a failed VM's reason is in its alert, read soon after.
    fn run_schedule(&mut self, sid: u32, vmss: String, ctx: &egui::Context) {
        let name = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.schedules.iter().find(|x| x.rref == vmss)).map(|x| x.name.clone()).unwrap_or_default();
        let (doing, done, failed) = (format!("Running snapshot schedule '{}' now", name), format!("Ran snapshot schedule '{}': its VMs' snapshots taken", name), format!("Snapshot schedule '{}' couldn't take its snapshots", name));
        let r = vmss.clone();
        self.schedule_job(sid, format!("run:{}", vmss), doing, done, failed, move |c| {
            let said = c.run_schedule(&r)?;
            match said.trim().trim_end_matches('.').trim() {
                "True" => Ok(String::new()),
                "" => Err(ApiError::other("The server's snapshot plugin says it failed. Its alert about it says why: it shows on the schedule in a moment, and under Alerts.")),
                t => Err(ApiError::other(t.to_string())),
            }
        }, ctx);
    }

    /// What the server last said about each snapshot schedule of pool `sid` (its vmss plugin's
    /// messages), by schedule.
    pub(super) fn schedule_news(&self, sid: u32) -> HashMap<String, SchedNews> {
        let mut out: HashMap<String, SchedNews> = HashMap::new();
        let (Some(d), Some(c)) = (self.server(sid).and_then(|s| s.data.as_ref()), self.messages.get(&sid)) else { return out };
        for m in c.list.iter().filter(|m| m.cls == "VMSS" && !self.dismissing.contains(&m.rref)) {
            let Some(x) = d.schedules.iter().find(|x| !x.uuid.is_empty() && x.uuid == m.obj_uuid) else { continue };
            if out.get(&x.rref).map_or(true, |n| m.time > n.time) {
                let (ok, text) = crate::alerts::schedule_said(m);
                out.insert(x.rref.clone(), SchedNews { time: m.time, ok, text });
            }
        }
        out
    }

    /// Changes a server's network card's address and its hostname in the background: the
    /// hostname first (the connection stays), then the address (which may move it).
    fn change_ip(&mut self, c: IpChange, ctx: &egui::Context) {
        let Some(s) = self.server(c.sid) else { return };
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let mut parts = vec![];
        if let Some((mode, ip, ..)) = &c.address {
            parts.push(match mode.as_str() {
                "Static" => format!("{}'s address to {}", c.device, ip),
                "DHCP" => format!("{}'s address to automatic (DHCP)", c.device),
                _ => format!("{}'s address to none", c.device),
            });
        }
        if let Some(name) = &c.hostname {
            parts.push(format!("its hostname to '{}'", name));
        }
        let text = format!("Changing {} on '{}'", parts.join(" and "), c.host_name);
        let log = self.add_log(c.sid, &server, Some(&c.host), &c.host_name, &text, "In progress");
        let prog = self.progress(log);
        self.ip_busy.insert(c.pif.clone());
        let (sid, pif) = (c.sid, c.pif.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = (|| {
                if let Some(name) = &c.hostname {
                    conn.set_hostname(&c.host, name)?;
                }
                if let Some((mode, ip, mask, gw, dns)) = &c.address {
                    conn.set_ip(&c.pif, mode, ip, mask, gw, dns)?;
                }
                Ok(())
            })();
            let _ = tx.send(Msg::IpDone { sid, pif, log, text, result });
            ctx.request_repaint();
        });
    }

    /// Puts VMs of a pool on a snapshot schedule, or on none; `key` as in `sched_busy` (pick: the
    /// Snapshot Schedule dialog's, off: a VM's Remove).
    fn set_vm_schedule(&mut self, sid: u32, key: String, vms: Vec<String>, vmss: Option<String>, ctx: &egui::Context) {
        let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { return };
        let names: Vec<String> = vms.iter().filter_map(|r| d.vm(r).map(|v| v.name.clone())).collect();
        let who = if names.len() == 1 { format!("VM '{}'", names[0]) } else { format!("{} VMs", names.len()) };
        let (doing, done, failed) = match vmss.as_deref().and_then(|r| d.schedules.iter().find(|x| x.rref == r)) {
            Some(x) => (format!("Putting {} on snapshot schedule '{}'", who, x.name), format!("Put {} on snapshot schedule '{}'", who, x.name), format!("Couldn't put {} on snapshot schedule '{}'", who, x.name)),
            None => (format!("Taking {} off snapshot schedules", who), format!("Took {} off snapshot schedules", who), format!("Couldn't take {} off snapshot schedules", who)),
        };
        self.schedule_job(sid, key, doing, done, failed, move |c| c.set_vm_schedule(&vms, vmss.as_deref()).map(|_| String::new()), ctx);
    }

    /// Reverts a VM to a snapshot in the background (with `first`, after taking a snapshot of
    /// now), its icon turning meanwhile.
    fn revert(&mut self, sid: u32, snap: String, first: bool, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let Some((v, x)) = s.data.as_ref().and_then(|d| d.vms.iter().find_map(|v| v.snapshot(&snap).map(|x| (v, x)))) else { return };
        let (vm, vm_name, snap_name) = (v.rref.clone(), v.name.clone(), x.name.clone());
        let text = format!("Reverting VM '{}' to snapshot '{}'", vm_name, snap_name);
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let log = self.add_log(sid, &server, Some(&vm), &vm_name, &text, "In progress");
        self.if_closed(log, format!("'{}' may be left reverted but shut down: start it yourself.", vm_name));
        let prog = self.progress(log);
        if let Some(s) = self.server_mut(sid) {
            s.busy.insert(vm.clone(), ("Reverting…".into(), "revert"));
        }
        let now_name = format!("Before reverting to {}", snap_name);
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = (|| {
                if first {
                    conn.snapshot_vm(&vm, &now_name, "", false)?;
                }
                conn.revert_vm(&snap)
            })()
            .map(|_| vec![]);
            let _ = tx.send(Msg::SnapDone { sid, vm, snap: Some(snap), log, title: "Revert", text, result });
            ctx.request_repaint();
        });
    }

    /// Deletes snapshots in the background, one after the other (as XenCenter does), each with
    /// its line in the log and its row saying so meanwhile.
    fn delete_snapshots(&mut self, sid: u32, snaps: Vec<String>, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let mut jobs = vec![];
        for snap in snaps {
            if self.snap_deleting.contains(&snap) {
                continue;
            }
            let Some((vm, vm_name, name)) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.vms.iter().find_map(|v| v.snapshot(&snap).map(|x| (v.rref.clone(), v.name.clone(), x.name.clone())))) else { continue };
            let text = format!("Deleting snapshot '{}' of VM '{}'", name, vm_name);
            let log = self.add_log(sid, &server, Some(&vm), &vm_name, &text, "In progress");
            let prog = self.progress(log);
            self.snap_deleting.insert(snap.clone());
            if self.snap_edit.as_ref().map_or(false, |e| e.vdi == snap) {
                self.snap_edit = None;
            }
            jobs.push((snap, vm, log, text, prog));
        }
        if jobs.is_empty() {
            return;
        }
        std::thread::spawn(move || {
            for (snap, vm, log, text, prog) in jobs {
                crate::conn::watch(&prog);
                let result = conn.delete_snapshot(&snap);
                let _ = tx.send(Msg::SnapDone { sid, vm, snap: Some(snap), log, title: "Delete Snapshot", text, result });
                ctx.request_repaint();
            }
        });
    }

    /// Makes a template from a VM that's off, or one of its snapshots, in the background, the VM's
    /// icon turning meanwhile; or (`convert`) turns the VM itself into one.
    #[allow(clippy::too_many_arguments)]
    fn make_template(&mut self, sid: u32, vm: String, source: String, name: String, description: String, convert: bool, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let Some(v) = s.data.as_ref().and_then(|d| d.vm(&vm)) else { return };
        let text = if convert { format!("Turning VM '{}' into template '{}'", v.name, name) } else { format!("Making template '{}' from VM '{}'", name, v.name) };
        let (conn, tx, ctx, server, vm_name) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name(), v.name.clone());
        let log = self.add_log(sid, &server, Some(&vm), &vm_name, &text, "In progress");
        let prog = self.progress(log);
        // (nothing new is made when it's turned into one: nothing to look for if contact's lost)
        if !convert {
            self.remember_unfinished(sid, &name);
        }
        if let Some(s) = self.server_mut(sid) {
            s.busy.insert(vm.clone(), ("Making a template…".into(), "copy"));
        }
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = if convert { conn.convert_to_template(&vm, &name, &description).map(|_| vm.clone()) } else { conn.make_template(&source, &name, &description) };
            let _ = tx.send(Msg::Made { sid, vm, name, log, title: "Make Template", text, template: true, result });
            ctx.request_repaint();
        });
    }

    /// Copies a VM that's off, or one of the user's templates, in the background, its icon
    /// turning meanwhile.
    fn copy_vm(&mut self, sid: u32, vm: String, name: String, sr: Option<String>, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let Some(d) = s.data.as_ref() else { return };
        let Some(v) = d.vm_or_template(&vm) else { return };
        let template = d.user_template(&vm).is_some();
        let onto = sr.as_deref().and_then(|r| d.sr(r)).map(|x| format!(" onto {}", x.name)).unwrap_or_default();
        let text = format!("Copying {} '{}' as '{}'{}", if template { "template" } else { "VM" }, v.name, name, onto);
        let (conn, tx, ctx, server, vm_name) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name(), v.name.clone());
        let log = self.add_log(sid, &server, Some(&vm), &vm_name, &text, "In progress");
        let prog = self.progress(log);
        self.remember_unfinished(sid, &name);
        if let Some(s) = self.server_mut(sid) {
            s.busy.insert(vm.clone(), ("Copying…".into(), "copy"));
        }
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.copy_vm(&vm, &name, sr.as_deref());
            let title = if template { "Copy Template" } else { "Copy VM" };
            let _ = tx.send(Msg::Made { sid, vm, name, log, title, text, template, result });
            ctx.request_repaint();
        });
    }

    /// The Export dialog for a VM, a template or a snapshot (`obj`): a running VM is saved from a
    /// snapshot taken for it.
    fn ask_export(&mut self, sid: u32, obj: String) {
        let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { return };
        let disks = |v: &VmInfo| v.disks.iter().filter(|k| k.kind == "Disk").map(|k| k.size).sum::<i64>();
        let dlg = if let Some(v) = d.vm(&obj) {
            let running = matches!(v.power, PowerState::Running | PowerState::Paused);
            ExportDialog::new(sid, obj.clone(), obj, Exported::Vm, v.name.clone(), String::new(), running, disks(v))
        } else if let Some(t) = d.user_template(&obj) {
            ExportDialog::new(sid, obj.clone(), obj, Exported::Template, t.name.clone(), String::new(), false, disks(t))
        } else if let Some((v, x)) = d.vms.iter().find_map(|v| v.snapshot(&obj).map(|x| (v, x))) {
            ExportDialog::new(sid, obj.clone(), v.rref.clone(), Exported::Snapshot, x.name.clone(), v.name.clone(), false, disks(v))
        } else {
            return;
        };
        self.dialog = Dialog::Export(Box::new(dlg));
    }

    /// The Export dialog for several snapshots of a VM (in the order given): a folder, a file each.
    fn ask_export_snapshots(&mut self, sid: u32, snaps: Vec<String>) {
        let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { return };
        let Some(v) = snaps.first().and_then(|r| d.vms.iter().find(|v| v.snapshot(r).is_some())) else { return };
        let picked: Vec<(String, String)> = snaps.iter().filter_map(|r| v.snapshot(r).map(|x| (x.rref.clone(), x.name.clone()))).collect();
        let disks = v.disks.iter().filter(|k| k.kind == "Disk").map(|k| k.size).sum::<i64>();
        self.dialog = Dialog::ExportMany(Box::new(ExportManyDialog::new(sid, v.rref.clone(), v.name.clone(), picked, disks)));
    }

    /// New VM, from a file, in pool `sid` (else the first connected), `path` already chosen.
    fn open_import(&mut self, sid: Option<u32>, path: Option<PathBuf>) {
        let pools: Vec<u32> = self.servers.iter().filter(|s| s.data.is_some()).map(|s| s.id).collect();
        match sid.filter(|id| pools.contains(id)).or(pools.first().copied()) {
            Some(sid) => {
                if let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) {
                    self.dialog = Dialog::NewVm(Box::new(NewVmDialog::new(sid, d, None).with_file(path)));
                }
            }
            None => self.dialog = Dialog::Message { title: "Import".into(), text: "Connect to a server first: the VM in the file goes into one of its pools.".into() },
        }
    }

    /// The system's Save dialog for an export (on a worker thread, so the window keeps drawing).
    fn pick_export_path(&mut self, dir: PathBuf, name: String, ctx: &egui::Context) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let dialog = rfd::AsyncFileDialog::new().set_title("Export to a file").add_filter("XenServer VM (.xva)", &["xva"]).set_directory(dir).set_file_name(name);
            let path = pollster::block_on(dialog.save_file()).map(|f| f.path().to_path_buf());
            let _ = tx.send(Msg::ExportPicked(path));
            ctx.request_repaint();
        });
    }

    /// The system's folder chooser for several snapshots' exports (on a worker thread too).
    fn pick_export_folder(&mut self, dir: PathBuf, ctx: &egui::Context) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let dialog = rfd::AsyncFileDialog::new().set_title("Export to a folder").set_directory(dir);
            let path = pollster::block_on(dialog.pick_folder()).map(|f| f.path().to_path_buf());
            let _ = tx.send(Msg::ExportFolderPicked(path));
            ctx.request_repaint();
        });
    }

    /// The system's file chooser for a .xva to import.
    fn pick_xva(&mut self, ctx: &egui::Context) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut dialog = rfd::AsyncFileDialog::new().set_title("Import a VM").add_filter("XenServer VM (.xva)", &["xva", "XVA"]);
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
            if let Some(dir) = home.map(|h| h.join("Downloads")).filter(|d| d.is_dir()) {
                dialog = dialog.set_directory(dir);
            }
            let path = pollster::block_on(dialog.pick_file()).map(|f| f.path().to_path_buf());
            let _ = tx.send(Msg::XvaPicked(path));
            ctx.request_repaint();
        });
    }

    /// Saves what the Export dialog says in the background, under Activities (with how much is
    /// saved, how fast, and Stop in its details). A VM or template that's off is marked busy
    /// meanwhile: the server won't start or change it while it's read. Its line in the log.
    fn start_export(&mut self, d: &ExportDialog, path: PathBuf, ctx: &egui::Context) -> Option<usize> {
        let s = self.server(d.sid)?;
        let (sid, obj, owner) = (d.sid, d.obj.clone(), d.owner.clone());
        let file = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let text = match d.kind {
            Exported::Vm => format!("Exporting VM '{}' to {}", d.name, file),
            Exported::Template => format!("Exporting template '{}' to {}", d.name, file),
            Exported::Snapshot => format!("Exporting the snapshot '{}' of '{}' to {}", d.name, d.of, file),
        };
        let about = if d.kind == Exported::Snapshot { d.of.clone() } else { d.name.clone() };
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let log = self.add_log(sid, &server, Some(&owner), &about, &text, "In progress");
        let prog = self.progress(log);
        self.if_closed(log, format!("The file {} isn't finished: what's been saved is deleted.", file));
        let t = Arc::new(Transfer::default());
        self.streams.insert(log, (t.clone(), Instant::now(), true));
        if !d.running && d.kind != Exported::Snapshot {
            if let Some(s) = self.server_mut(sid) {
                s.busy.insert(owner.clone(), ("Exporting…".into(), "download"));
            }
        }
        let (compress, via_snapshot) = (d.compress, d.running);
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.export_vm(&obj, &path, compress, via_snapshot, &t);
            let _ = tx.send(Msg::Exported { sid, owner, log, text, path, result });
            ctx.request_repaint();
        });
        Some(log)
    }

    /// Starts the next of a batch's exports (one at a time: each reads its disks off the server,
    /// and they'd only slow each other down), "(2 of 3)" on its line; the batch is kept till its
    /// last one has started. A snapshot deleted meanwhile is passed over, with a line saying so.
    fn next_export(&mut self, mut b: ExportBatch, ctx: &egui::Context) {
        while let Some((d, path)) = b.next.pop_front() {
            let Some(s) = self.server(d.sid) else { continue };
            if !s.data.as_ref().map_or(false, |sd| sd.vms.iter().any(|v| v.snapshot(&d.obj).is_some())) {
                let server = s.name();
                self.add_log(d.sid, &server, Some(&d.owner), &d.of, &format!("Didn't export the snapshot '{}' of '{}': it's no longer there", d.name, d.of), "Failed");
                continue;
            }
            let Some(log) = self.start_export(&d, path, ctx) else { continue };
            let left = b.next.len();
            if let Some(e) = self.log.get_mut(log) {
                e.text = format!("{} ({} of {})", e.text, b.total - left, b.total);
                if left > 0 {
                    if let Some(c) = e.if_closed.as_mut() {
                        c.push_str(&format!(" {} {} exported.", capitalize(&after_it(left)), if left == 1 { "isn't" } else { "aren't" }));
                    }
                }
            }
            if left > 0 {
                b.log = log;
                self.export_batches.push(b);
            }
            return;
        }
    }

    /// Brings a .xva into a pool in the background, under Activities (how much of the file is
    /// sent, how fast, and Stop in its details); started afterwards when asked.
    fn start_import(&mut self, sid: u32, imp: ImportVm, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let file = imp.file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let text = if imp.template { format!("Importing {} as template '{}'", file, imp.name) } else { format!("Importing {} as VM '{}'", file, imp.name) };
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let log = self.add_log(sid, &server, None, &imp.name, &text, "In progress");
        let prog = self.progress(log);
        self.if_closed(log, format!("The import of {} stops; the server deletes what it had of it.", file));
        let t = Arc::new(Transfer::default());
        self.streams.insert(log, (t.clone(), Instant::now(), false));
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.import_vm(&imp, &t);
            let started = match (&result, imp.start) {
                (Ok(vm), true) => Some(conn.start_traced(vm, &format!("\"{}\"", imp.name), &prog.trace)),
                _ => None,
            };
            let _ = tx.send(Msg::Imported { sid, log, name: imp.name.clone(), file, template: imp.template, started, result });
            ctx.request_repaint();
        });
    }

    /// Deletes a template of the user's and its disks in the background.
    fn delete_template(&mut self, sid: u32, tpl: String, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let Some(t) = s.data.as_ref().and_then(|d| d.user_template(&tpl)) else { return };
        let name = t.name.clone();
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let log = self.add_log(sid, &server, Some(&tpl), &name, &format!("Deleting template '{}'", name), "In progress");
        let prog = self.progress(log);
        if let Some(s) = self.server_mut(sid) {
            s.busy.insert(tpl.clone(), ("Deleting…".into(), "delete"));
        }
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.delete_vm(&tpl, true);
            let _ = tx.send(Msg::TemplateDeleted { sid, tpl, name, log, result });
            ctx.request_repaint();
        });
    }

    /// Makes a change to a VM in the background (one at a time for each VM).
    fn edit_vm(&mut self, sid: u32, vm: String, change: VmChange, ctx: &egui::Context) {
        if self.vm_saving.contains_key(&vm) {
            self.edit_queue.push((sid, vm, change));
            return;
        }
        let Some(s) = self.server(sid) else { return };
        let Some(d) = s.data.as_ref() else { return };
        let Some(v) = d.vm_or_template(&vm) else { return };
        let text = change.text_of(if d.user_template(&vm).is_some() { "template" } else { "VM" }, &v.name);
        let (conn, tx, ctx, server, vm_name) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name(), v.name.clone());
        let log = self.add_log(sid, &server, Some(&vm), &vm_name, &text, "In progress");
        // (a setting is seen being saved on the VM's page: Activities isn't opened for it; a
        // failure says so in a message)
        self.log[log].quiet = change.is_setting();
        let prog = self.progress(log);
        self.vm_saving.insert(vm.clone(), text.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.edit_vm(&vm, &change);
            let _ = tx.send(Msg::Edited { sid, vm, log, text, result });
            ctx.request_repaint();
        });
    }

    fn save_snapshot_description(&mut self, sid: u32, snap: String, text: String, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let Some((v, x)) = s.data.as_ref().and_then(|d| d.vms.iter().find_map(|v| v.snapshot(&snap).map(|x| (v, x)))) else { return };
        let (vm, name) = (v.rref.clone(), x.name.clone());
        let (conn, tx, ctx) = (s.conn.clone(), self.tx.clone(), ctx.clone());
        self.snap_saving.insert(snap.clone(), text.clone());
        std::thread::spawn(move || {
            let result = conn.set_vm_description(&snap, &text);
            let _ = tx.send(Msg::SnapDescribed { sid, vm, snap, name, text, result });
            ctx.request_repaint();
        });
    }

    /// Deletes an ISO file in the background.
    fn delete_iso(&mut self, sid: u32, sr: String, vdi: String, name: String, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let lib = s.data.as_ref().and_then(|d| d.sr(&sr)).map(|x| x.name.clone()).unwrap_or_default();
        self.iso_deleting.insert(vdi.clone());
        if self.iso_edit.as_ref().map_or(false, |e| e.vdi == vdi) {
            self.iso_edit = None;
        }
        let prog = self.job(format!("isodel:{}", vdi), sid, &server, Some(&sr), &lib, &format!("Deleting '{}' from '{}'", name, lib));
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.delete_iso(&vdi);
            let _ = tx.send(Msg::IsoDeleted { sid, sr, vdi, name, result });
            ctx.request_repaint();
        });
    }

    /// Saves an ISO file's description in the background.
    fn save_description(&mut self, sid: u32, sr: String, vdi: String, name: String, text: String, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, tx, ctx) = (s.conn.clone(), self.tx.clone(), ctx.clone());
        self.iso_saving.insert(vdi.clone(), text.clone());
        std::thread::spawn(move || {
            let result = conn.set_vdi_description(&vdi, &text);
            let _ = tx.send(Msg::DescriptionDone { sid, sr, vdi, name, text, result });
            ctx.request_repaint();
        });
    }

    /// Makes storage `sr` the pool's default in the background (`name`: its name, when the pool
    /// hasn't been read since it was made).
    fn make_default(&mut self, sid: u32, sr: String, name: Option<String>, ctx: &egui::Context) {
        let Some((conn, server, name)) = self.server(sid).and_then(|s| Some((s.conn.clone(), s.name(), name.or_else(|| Some(s.data.as_ref()?.sr(&sr)?.name.clone()))?))) else { return };
        let log = self.add_log(sid, &server, Some(&sr), &name, &format!("Making '{}' the pool's default storage", name), "In progress");
        let prog = self.progress(log);
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.make_default_sr(&sr);
            let _ = tx.send(Msg::DefaultSrSet { sid, log, name, result });
            ctx.request_repaint();
        });
    }

    /// Asks the pool to create NFS storage for VMs' disks (which mounts it everywhere) in the
    /// background.
    fn start_storage(&mut self, sid: u32, st: NfsStorage, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, server) = (s.conn.clone(), s.name());
        let log = self.add_log(sid, &server, None, &st.name, &format!("Creating storage '{}' from {}", st.name, st.location), "In progress");
        let prog = self.progress(log);
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.create_nfs_storage(&st);
            let _ = tx.send(Msg::StorageDone { sid, st, log, result });
            ctx.request_repaint();
        });
    }

    /// Each pool's network cards a VLAN can go on (its coordinator's: physical cards and bonds,
    /// with the network on each), and the VLANs it has already.
    fn network_cards(&self) -> Vec<PoolCards> {
        self.servers
            .iter()
            .filter_map(|s| {
                let d = s.data.as_ref()?;
                let coordinator = d.hosts.iter().find(|h| h.is_master).or(d.hosts.first())?;
                let cards = coordinator.nics.iter().map(|n| (n.device.clone(), n.network.clone())).collect();
                let taken = d.networks.iter().filter(|n| n.vlan >= 0).map(|n| (n.device.clone(), n.vlan, n.name.clone())).collect();
                Some(PoolCards { sid: s.id, cards, taken })
            })
            .collect()
    }

    /// Deletes network `net` of pool `sid` in the background.
    fn delete_network(&mut self, sid: u32, net: String, name: String, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, server) = (s.conn.clone(), s.name());
        let vlan = s.data.as_ref().and_then(|d| d.net(&net)).map_or(false, |n| n.vlan >= 0);
        let log = self.add_log(sid, &server, None, &name, &format!("Deleting network '{}'", name), "In progress");
        if vlan {
            self.if_closed(log, format!("'{}' may be left without its VLAN on some servers: delete it again.", name));
        }
        let prog = self.progress(log);
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.delete_network(&net);
            let _ = tx.send(Msg::NetworkDeleted { sid, name, log, result });
            ctx.request_repaint();
        });
    }

    /// Asks pool `sid` to make network `nw` in the background.
    fn start_network(&mut self, sid: u32, nw: NewNetwork, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, server) = (s.conn.clone(), s.name());
        let how = match &nw.vlan {
            Some((card, tag)) => format!(" (VLAN {} on {})", tag, card),
            None => " (private)".to_string(),
        };
        let log = self.add_log(sid, &server, None, &nw.name, &format!("Making network '{}'{}", nw.name, how), "In progress");
        if nw.vlan.is_some() {
            self.if_closed(log, format!("'{}' may be left made without its VLAN: delete it on the Networks page.", nw.name));
        }
        let prog = self.progress(log);
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.create_network(&nw);
            let _ = tx.send(Msg::NetworkMade { sid, nw, log, result });
            ctx.request_repaint();
        });
    }

    /// Asks pool `sid` to change a network as `x` says, in the background.
    fn start_network_edit(&mut self, sid: u32, x: NetworkEdit, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, server) = (s.conn.clone(), s.name());
        let was = s.data.as_ref().and_then(|d| d.net(&x.net)).map(|n| n.name.clone()).unwrap_or_else(|| x.name.clone());
        let what = match (&x.vlan, x.mtu) {
            (Some((card, tag)), _) => format!(" (to VLAN {} on {})", tag, card),
            (None, Some(mtu)) => format!(" (MTU {})", mtu),
            _ => String::new(),
        };
        let log = self.add_log(sid, &server, Some(&x.net), &was, &format!("Changing network '{}'{}", was, what), "In progress");
        if x.vlan.is_some() {
            self.if_closed(log, format!("'{}' may be left without its VLAN on some servers: edit it again.", was));
        }
        let prog = self.progress(log);
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.edit_network(&x);
            let _ = tx.send(Msg::NetworkEdited { sid, edit: x, log, result });
            ctx.request_repaint();
        });
    }

    /// Asks pool `sid` which folders NFS server `server` shares, in the background.
    fn browse_exports(&mut self, sid: u32, server: String, ctx: &egui::Context) {
        let Some(conn) = self.server(sid).map(|s| s.conn.clone()) else { return };
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = conn.nfs_exports(&server);
            let _ = tx.send(Msg::Exports { server, result });
            ctx.request_repaint();
        });
    }

    /// Asks the server to create the ISO library (which mounts the share) in the background.
    fn start_iso_library(&mut self, sid: u32, lib: IsoLibrary, ctx: &egui::Context) {
        let Some(s) = self.server(sid) else { return };
        let (conn, tx, ctx, server) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.name());
        let prog = self.job(format!("isolib:{}:{}", sid, lib.name), sid, &server, None, &lib.name, &format!("Creating ISO library '{}' from {}", lib.name, lib.location));
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let result = conn.create_iso_library(&lib);
            let _ = tx.send(Msg::IsoDone { sid, lib, result });
            ctx.request_repaint();
        });
    }

    /// Keeps a server's password in the keychain and reconnects there at startup (Some), or forgets
    /// it and doesn't (None). The keychain is written in the background.
    fn keep_password(&mut self, host: &str, user: &str, password: Option<String>) {
        let key = (host.to_string(), user.to_string());
        let (h, u, tx) = (key.0.clone(), key.1.clone(), self.tx.clone());
        match password {
            Some(p) => {
                session_add(host, user);
                if self.saved.get(&key) != Some(&p) {
                    self.saved.insert(key, p.clone());
                    std::thread::spawn(move || {
                        if let Err(e) = secrets::save(&h, &u, &p) {
                            let _ = tx.send(Msg::KeychainError(e));
                        }
                    });
                }
            }
            None => {
                session_remove(host, user);
                if self.saved.remove(&key).is_some() {
                    std::thread::spawn(move || secrets::forget(&h, &u));
                }
            }
        }
    }

    fn remove_server(&mut self, sid: u32, log: bool) {
        if let Some(i) = self.servers.iter().position(|s| s.id == sid) {
            let s = self.servers.remove(i);
            let name = s.name();
            let conn = s.conn.clone();
            std::thread::spawn(move || conn.close());
            if log {
                self.add_log(sid, &name, None, &name, &format!("Disconnected from {}", name), "Done");
            }
        }
    }

    fn connect_demo(&mut self) {
        if let Some(s) = self.servers.iter().find(|s| s.conn.is_demo()) {
            let k = format!("srv:{}", s.id);
            self.select(k);
            return;
        }
        self.add_server(Arc::new(DemoConnection::new()));
    }

    fn server(&self, sid: u32) -> Option<&ServerEntry> {
        self.servers.iter().find(|s| s.id == sid)
    }
    fn server_mut(&mut self, sid: u32) -> Option<&mut ServerEntry> {
        self.servers.iter_mut().find(|s| s.id == sid)
    }

    fn add_log(&mut self, sid: u32, server: &str, obj_ref: Option<&str>, obj: &str, text: &str, status: &str) -> usize {
        self.log.push(LogEntry {
            time: clock_text(),
            sid,
            server: server.into(),
            obj_ref: obj_ref.map(String::from),
            obj: obj.into(),
            text: text.into(),
            status: status.into(),
            started: Instant::now(),
            progress: (status == "In progress").then(Progress::new),
            activity: status == "In progress",
            quiet: false,
            at_once: false,
            if_closed: None,
        });
        self.log.len() - 1
    }

    /// What job `log` would leave half done if the app closed now (see `LogEntry::if_closed`).
    fn if_closed(&mut self, log: usize, text: String) {
        if let Some(e) = self.log.get_mut(log) {
            e.if_closed = Some(text);
        }
    }

    /// What closing the app now would leave half done: each job's line and what's left, the
    /// uploads too (their bytes come from here). Jobs that are one task on the server aren't
    /// here: the server finishes them by itself.
    fn halfway(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .log
            .iter()
            .filter(|e| e.status == "In progress")
            .filter_map(|e| e.if_closed.as_ref().map(|t| (format!("{}.", e.text), t.clone())))
            .collect();
        for u in self.uploads.values().filter(|u| u.active()) {
            out.push((format!("Uploading '{}' to '{}'.", u.name, u.lib), "The file is left unfinished in the library: delete it there.".into()));
        }
        out
    }

    /// The updates to come within a day, which closing the app would keep from starting.
    fn needed_soon(&self) -> Vec<(String, String)> {
        let now = unix_now();
        self.update_schedules
            .iter()
            .filter(|x| x.within(86_400, now))
            .map(|x| {
                let server = self.servers.iter().find(|s| x.is_for(&s.conn.hostname())).map_or(x.host.clone(), |s| s.name());
                (format!("{}'s update is scheduled for {}.", server, update_schedule::when(x.at, now)), "It starts only if the app is open then.".to_string())
            })
            .collect()
    }

    /// Something worth seeing under Activities that wasn't a job (a server gone, or back).
    fn notice(&mut self, sid: u32, server: &str, obj_ref: Option<&str>, obj: &str, text: &str, status: &str) {
        let i = self.add_log(sid, server, obj_ref, obj, text, status);
        self.log[i].activity = true;
    }

    /// Notes that a VM or template named `name` is being made on server `sid` (what already has
    /// that name, too), in case contact is lost meanwhile.
    fn remember_unfinished(&mut self, sid: u32, name: &str) {
        let Some(s) = self.server(sid).filter(|s| !s.conn.is_demo()) else { return };
        let (host, user) = (s.conn.hostname(), s.conn.username());
        let before = s.data.as_ref().map(|d| d.vms.iter().chain(&d.user_templates).filter(|v| v.name == name).map(|v| v.rref.clone()).collect()).unwrap_or_default();
        self.unfinished.retain(|u| !(u.host == host && u.name == name));
        self.unfinished.push(Unfinished { host, user, name: name.into(), before, lost: false });
        save_unfinished(&self.unfinished);
    }

    /// It was made, or what was made was taken away again: nothing to look for.
    fn forget_unfinished(&mut self, sid: u32, name: &str) {
        let Some(host) = self.server(sid).map(|s| s.conn.hostname()) else { return };
        let before = self.unfinished.len();
        self.unfinished.retain(|u| !(u.host == host && u.name == name));
        if self.unfinished.len() != before {
            save_unfinished(&self.unfinished);
        }
    }

    /// Its job lost contact: looked for once the server's back.
    fn lost_unfinished(&mut self, sid: u32, name: &str) {
        let Some(host) = self.server(sid).map(|s| s.conn.hostname()) else { return };
        for u in self.unfinished.iter_mut().filter(|u| u.host == host && u.name == name) {
            u.lost = true;
        }
    }

    /// Server `sid` answers again: anything left half made there under a lost job's name is
    /// offered for deleting (one at a time); a name with nothing new under it is let go.
    fn check_unfinished(&mut self, sid: u32) {
        let Some(s) = self.server(sid) else { return };
        let Some(d) = s.data.as_ref() else { return };
        let (host, user, server) = (s.conn.hostname(), s.conn.username(), s.name());
        let mut found = None;
        let mut gone = vec![];
        for (i, u) in self.unfinished.iter().enumerate().filter(|(_, u)| u.lost && u.host == host && u.user == user) {
            let left: Vec<String> = d.vms.iter().chain(&d.user_templates).filter(|v| v.name == u.name && !u.before.contains(&v.rref)).map(|v| v.rref.clone()).collect();
            if left.is_empty() {
                gone.push(i);
            } else if found.is_none() {
                found = Some((i, left));
            }
        }
        for &i in gone.iter().rev() {
            let u = self.unfinished.remove(i);
            self.add_log(sid, &server, None, &u.name, &format!("Nothing was left of '{}', which was being made when contact was lost", u.name), "Done");
        }
        if let Some((i, refs)) = found.filter(|_| matches!(self.dialog, Dialog::None)) {
            let i = i - gone.iter().filter(|&&g| g < i).count();
            let u = self.unfinished.remove(i);
            self.dialog = Dialog::ConfirmLeftover { sid, name: u.name, refs, server };
        }
        if !gone.is_empty() || matches!(self.dialog, Dialog::ConfirmLeftover { .. }) {
            save_unfinished(&self.unfinished);
        }
    }

    /// What the job logged as `log` reports its progress to (its thread calls `watch` with it).
    fn progress(&self, log: usize) -> Arc<Progress> {
        self.log.get(log).and_then(|e| e.progress.clone()).unwrap_or_else(Progress::new)
    }

    /// Starts a job known by `key` (one at a time per key): its log line, "In progress" and under
    /// Activities till `job_done`; what its thread reports progress to.
    fn job(&mut self, key: String, sid: u32, server: &str, obj_ref: Option<&str>, obj: &str, text: &str) -> Arc<Progress> {
        let log = self.add_log(sid, server, obj_ref, obj, text, "In progress");
        self.jobs.insert(key, log);
        self.progress(log)
    }

    /// Ends the job known by `key`: its line says how it went (a new line when there was none).
    fn job_done(&mut self, key: &str, sid: u32, server: &str, obj_ref: Option<&str>, obj: &str, text: &str, status: &str) {
        match self.jobs.remove(key).and_then(|i| self.log.get_mut(i)) {
            Some(e) => {
                e.text = text.into();
                e.status = status.into();
                if obj_ref.is_some() {
                    e.obj_ref = obj_ref.map(String::from);
                }
            }
            None => {
                self.add_log(sid, server, obj_ref, obj, text, status);
            }
        }
    }

    /// What the user just did logged its lines from `from` on: one that runs a while (listed under
    /// Activities) has Activities open by itself, so it's seen going (not with --screenshot: the
    /// check shows what it asks for).
    fn activities_for(&mut self, from: usize) {
        if self.shot_path.is_some() || self.show_activities.is_some() {
            return;
        }
        self.show_activities = (from..self.log.len()).find(|&i| self.log[i].activity && !self.log[i].quiet && self.log[i].status == "In progress");
    }

    /// Whether Activities opens by itself now (from which line of the log on it's for):
    /// something the user started (or that came of it) has been under way a while (`WAITED`:
    /// what's over in a moment wasn't waited for), and no dialog's in the way. A dialog that
    /// shows the job itself (New VM, a pool's Updates) says it goes on under Activities once
    /// it's closed: then it opens.
    fn activities_due(&mut self, ctx: &egui::Context) -> Option<usize> {
        let from = self.show_activities?;
        // (one menu or list at a time is open: what the user has open meanwhile goes first)
        if egui::Popup::is_any_open(ctx) && !egui::Popup::is_id_open(ctx, activities_id()) {
            return None;
        }
        let mine = || self.log.iter().skip(from).filter(|e| e.activity && !e.quiet);
        let ran = mine().filter(|e| e.status == "In progress").map(|e| if e.at_once { e.started.elapsed().max(WAITED) } else { e.started.elapsed() }).max();
        let failed = mine().any(|e| e.status == "Failed");
        let dialog = !matches!(self.dialog, Dialog::None) || self.conv.dialog.is_some();
        match activities_wait(ran, failed, dialog) {
            Due::Wait(later) => {
                if let Some(t) = later {
                    crate::shown::repaint_after(ctx, t);
                }
                None
            }
            Due::Drop => {
                self.show_activities = None;
                None
            }
            Due::Open => {
                self.show_activities = None;
                Some(from)
            }
        }
    }

    /// The computer woke up: every server is looked at again right away (its connection may have
    /// gone while asleep), and one that doesn't answer yet (the network comes back a moment after)
    /// is tried again soon, not only after the long delay.
    fn on_wake(&mut self, now: Instant) {
        self.woke_at = Some(now);
        for s in self.servers.iter_mut() {
            if s.state != ConnState::Disconnected {
                s.failures = 0;
                s.next_refresh = now;
            }
        }
    }

    /// The window can be seen again (see shown.rs): a server last read longer ago than a refresh
    /// is read now. Charts, thumbnails and the console's picture come by themselves, being due.
    fn on_shown(&mut self) {
        let now = Instant::now();
        for s in self.servers.iter_mut() {
            if s.state != ConnState::Disconnected && !s.fetching && now.duration_since(s.fetch_started) >= Duration::from_millis(REFRESH_MS) {
                s.next_refresh = s.next_refresh.min(now);
            }
        }
    }

    /// When the app should look again with nothing else happening: the next pool reading, messages
    /// reading or updates check due, or `LOOK_EVERY` (a minute while the window can't be seen).
    /// Everything else wakes it by itself: a reading or job that ends, what's shown asking for its
    /// next frame (a chart's next reading, a progress), the window shown again, the mouse, a key.
    fn next_look(&self) -> Duration {
        let now = Instant::now();
        let hidden = crate::shown::hidden();
        let reads = self.servers.iter().filter(|s| !s.fetching && s.state != ConnState::Disconnected).map(|s| s.next_refresh);
        let updates = self
            .servers
            .iter()
            .filter(|s| s.data.as_ref().map_or(false, |d| d.update_channel.is_some() && d.last_update_sync.is_some()))
            .filter(|s| !self.pool_updates_busy.contains_key(&s.id) && !self.pool_syncing.contains(&s.id))
            .filter_map(|s| self.pool_updates.get(&s.id).map(|(t, _)| *t + POOL_UPDATES_EVERY));
        let due = reads.chain(updates).chain(self.messages_due()).min().map(|t| t.saturating_duration_since(now));
        let mut wait = if hidden { crate::shown::HIDDEN_TICK } else { LOOK_EVERY };
        if let Some(d) = due {
            wait = wait.min(d);
        }
        // (an update to come; one whose time has come asks for its own looks)
        let clock = unix_now();
        if let Some(at) = self.update_schedules.iter().filter(|x| x.missed.is_none() && x.at > clock).map(|x| x.at).min() {
            wait = wait.min(Duration::from_secs((at - clock) as u64));
        }
        // frames that can't be drawn (the screen off): looked at again once they'd have stopped
        if let Some(d) = crate::gpu::cant_draw_for() {
            wait = wait.min(d + Duration::from_millis(100));
        }
        wait
    }

    fn tick(&mut self, ctx: &egui::Context) {
        if !self.host_waking.is_empty() {
            self.check_waking();
            crate::shown::repaint_after(ctx, Duration::from_secs(1));
        }
        let now = Instant::now();
        if slept(self.last_tick, (now, SystemTime::now())) {
            self.on_wake(now);
        }
        self.last_tick = (now, SystemTime::now());
        // a server whose certificate changed: asked about once nothing else is open
        if matches!(self.dialog, Dialog::None) {
            if let Some((host, old, new)) = crate::pins::changed() {
                self.dialog = Dialog::CertChanged { host, old, new };
            }
        }
        for s in self.servers.iter_mut() {
            if !s.fetching && now >= s.next_refresh && s.state != ConnState::Disconnected {
                s.fetching = true;
                s.fetch_started = now;
                let (conn, tx, ctx, id) = (s.conn.clone(), self.tx.clone(), ctx.clone(), s.id);
                std::thread::spawn(move || {
                    let r = conn.fetch(FETCH_TIMEOUT_MS);
                    let _ = tx.send(Msg::Fetched(id, r));
                    ctx.request_repaint();
                });
            }
        }
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Fetched(id, r) => self.on_fetched(id, r),
                Msg::Convert(m) => self.on_convert_msg(m, ctx),
                Msg::IpDone { sid, pif, log, text, result } => {
                    self.ip_busy.remove(&pif);
                    self.refresh_soon(sid);
                    match result {
                        Ok(()) => {
                            self.end_log(log, "Done", Some(text.replacen("Changing", "Changed", 1)));
                            if matches!(&self.dialog, Dialog::Ip(d) if d.pif == pif) {
                                self.dialog = Dialog::None;
                            }
                        }
                        Err(e) => {
                            self.end_log(log, "Failed", Some(format!("{}: {}", text, e.message())));
                            if self.shot_path.is_none() {
                                self.dialog = Dialog::Message { title: "Change IP".into(), text: format!("{} failed.\n\n{}", text, e.message()) };
                            }
                        }
                    }
                }
                Msg::Records { sid, key, result } => {
                    let e = self.field_records.entry((sid, key)).or_default();
                    e.loading = false;
                    e.at = Some(Instant::now());
                    match result {
                        Ok(recs) => (e.recs, e.error) = (recs, None),
                        Err(err) => e.error = Some(err.message()),
                    }
                }
                Msg::DetailsSaved { sid, server, title, path, result } => match result {
                    Ok(()) => {
                        self.add_log(sid, &server, None, &title, &format!("Exported the details of '{}' to {}", title, path.display()), "Done");
                    }
                    Err(why) => {
                        self.add_log(sid, &server, None, &title, &format!("Couldn't export the details of '{}': {}", title, why), "Failed");
                        self.dialog = Dialog::Message { title: "Export Details".into(), text: format!("Couldn't save {}.\n\n{}", path.display(), why) };
                    }
                },
                Msg::Keychain { available, saved, session } => {
                    self.keychain = Some(available);
                    self.saved = saved.into_iter().map(|(h, u, p)| ((h, u), p)).collect();
                    // reconnect to the servers left connected last time, without moving the selection
                    let selected = self.selected.clone();
                    for (h, u) in session {
                        let known = self.servers.iter().any(|s| !s.conn.is_demo() && s.conn.hostname().eq_ignore_ascii_case(&h));
                        if let (false, Some(p)) = (known, self.saved.get(&(h.clone(), u.clone())).cloned()) {
                            self.add_server(Arc::new(RealConnection::new(&h, &u, &p).with_members(load_members(&h))));
                        }
                    }
                    self.selected = selected;
                }
                Msg::StorageDone { sid, st, log, result } => {
                    match result {
                        Ok(sr) => {
                            self.end_log(log, "Done", None);
                            if matches!(self.dialog, Dialog::NewStorage(_)) {
                                self.dialog = Dialog::None;
                            }
                            self.refresh_soon(sid);
                            if st.make_default {
                                // (it's in the pool once the pool's read again: its name said here)
                                self.make_default(sid, sr, Some(st.name.clone()), ctx);
                            }
                        }
                        Err(e) => {
                            self.end_log(log, "Failed", Some(format!("Couldn't create storage '{}' from {}: {}", st.name, st.location, e.message())));
                            if let Dialog::NewStorage(d) = &mut self.dialog {
                                d.failed(&st, &e);
                            }
                        }
                    }
                }
                Msg::NetworkMade { sid, nw, log, result } => match result {
                    Ok(_) => {
                        self.end_log(log, "Done", None);
                        if matches!(self.dialog, Dialog::NewNetwork(_)) {
                            self.dialog = Dialog::None;
                        }
                        self.refresh_soon(sid);
                    }
                    Err(e) => {
                        self.end_log(log, "Failed", Some(format!("Couldn't make network '{}': {}", nw.name, e.message())));
                        if let Dialog::NewNetwork(d) = &mut self.dialog {
                            d.failed(&nw, &e);
                        }
                    }
                },
                Msg::NetworkEdited { sid, edit, log, result } => {
                    match result {
                        Ok(()) => {
                            self.end_log(log, "Done", None);
                            if matches!(self.dialog, Dialog::NewNetwork(_)) {
                                self.dialog = Dialog::None;
                            }
                        }
                        Err(e) => {
                            let text = self.log.get(log).map(|l| l.text.replacen("Changing", "Couldn't change", 1)).unwrap_or_default();
                            self.end_log(log, "Failed", Some(format!("{}: {}", text, e.message())));
                            if let Dialog::NewNetwork(d) = &mut self.dialog {
                                d.edit_failed(&edit, &e);
                            }
                        }
                    }
                    self.refresh_soon(sid);
                }
                Msg::NetworkDeleted { sid, name, log, result } => {
                    match result {
                        Ok(()) => self.end_log(log, "Done", None),
                        Err(e) => {
                            let why = match e.code.as_str() {
                                "NETWORK_CONTAINS_VIF" => "cards are still on it (a VM's, a template's or a snapshot's): move or remove them first".to_string(),
                                "NETWORK_CONTAINS_PIF" => "it's a network card's own network: it goes only with the card".to_string(),
                                _ => e.message(),
                            };
                            self.end_log(log, "Failed", Some(format!("Couldn't delete network '{}': {}", name, why)));
                            self.dialog = Dialog::Message { title: "Delete Network".into(), text: format!("Couldn't delete '{}': {}.", name, why) };
                        }
                    }
                    self.refresh_soon(sid);
                }
                Msg::Exports { server, result } => {
                    if let Dialog::NewStorage(d) = &mut self.dialog {
                        d.exports_found(&server, result);
                    }
                }
                Msg::IsoDone { sid, lib, result } => {
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    match result {
                        Ok(()) => {
                            self.job_done(&format!("isolib:{}:{}", sid, lib.name), sid, &server, None, &lib.name, &format!("Created ISO library '{}' from {}", lib.name, lib.location), "Done");
                            if matches!(self.dialog, Dialog::Iso(_)) {
                                self.dialog = Dialog::None;
                            }
                            if let Some(s) = self.server_mut(sid) {
                                s.next_refresh = Instant::now(); // show it right away
                            }
                        }
                        Err(e) => {
                            self.job_done(&format!("isolib:{}:{}", sid, lib.name), sid, &server, None, &lib.name, &format!("Couldn't create ISO library '{}': {}", lib.name, e.message()), "Failed");
                            if let Dialog::Iso(d) = &mut self.dialog {
                                d.failed(&lib, &e);
                            }
                        }
                    }
                }
                Msg::SrDone { sid, sr, name, forget, result } => {
                    self.sr_busy.remove(&sr);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    let what = if forget { "Disconnected ISO library" } else { "Rescanned" };
                    match result {
                        Ok(()) => {
                            self.job_done(&format!("sr:{}", sr), sid, &server, Some(&sr), &name, &format!("{} '{}'", what, name), "Done");
                            if forget && self.selected == format!("sr:{}:{}", sid, sr) {
                                self.select(format!("srv:{}", sid));
                            }
                        }
                        Err(e) => {
                            let why = if e.code == "VDI_IN_USE" || e.details.join(" ").to_lowercase().contains("in use") {
                                "A VM still has a disc from this library in its DVD drive. Eject it first, then try again.".to_string()
                            } else if e.code == "SR_HAS_NO_PBDS" {
                                "It isn't mounted on the pool's coordinator, so the pool can't look at it. Repair mounts it again.".to_string()
                            } else if !forget && e.code == "CONNECTION" && e.details.join(" ").contains("still going on the server") {
                                // the share doesn't answer where the servers mounted it
                                "It hasn't answered in 2 minutes: its server may have a new address, or be off. Reconnect, beside its tabs, mounts it again on each server.".to_string()
                            } else {
                                e.message()
                            };
                            let title = if forget { "Disconnect ISO Library" } else { "Rescan" };
                            self.job_done(&format!("sr:{}", sr), sid, &server, Some(&sr), &name, &format!("Couldn't {} '{}': {}", if forget { "disconnect" } else { "rescan" }, name, why), "Failed");
                            self.dialog = Dialog::Message { title: title.into(), text: format!("Couldn't {} '{}'.\n\n{}", if forget { "disconnect" } else { "rescan" }, name, why) };
                        }
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::SrRepaired { sid, sr, name, auto, result } => {
                    self.sr_busy.remove(&sr);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    let nfs = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.sr(&sr)).map_or(false, |x| x.share.starts_with("NFS"));
                    let tried = result.unwrap_or_else(|e| vec![(String::new(), Err(e))]);
                    let mounted: Vec<String> = tried.iter().filter(|t| t.1.is_ok()).map(|t| t.0.clone()).collect();
                    // done by itself: said first, as the line may be cut short
                    let found = if auto { format!("Found '{}' unmounted; ", name) } else { String::new() };
                    match tried.into_iter().find_map(|(h, r)| r.err().map(|e| (h, e))) {
                        None => {
                            let on = if mounted.is_empty() { String::new() } else { format!(" on {}", mounted.join(", ")) };
                            let text = if auto { format!("{}mounted it again{}", found, on) } else { format!("Mounted '{}' again{}", name, on) };
                            self.job_done(&format!("sr:{}", sr), sid, &server, Some(&sr), &name, &text, "Done");
                        }
                        Some((host, e)) => {
                            let place = if host.is_empty() { String::new() } else { format!(" on {}", host) };
                            let text = if auto { format!("{}couldn't mount it again{}: {}", found, place, e.message()) } else { format!("Couldn't mount '{}' again{}: {}", name, place, e.message()) };
                            self.job_done(&format!("sr:{}", sr), sid, &server, Some(&sr), &name, &text, "Failed");
                            if !auto {
                                let also = if mounted.is_empty() { String::new() } else { format!("\n\nIt's mounted on {} now.", mounted.join(", ")) };
                                self.dialog = Dialog::Message { title: "Repair".into(), text: format!("Couldn't mount '{}'{}.\n\n{}{}", name, place, mount_problem(&e, nfs), also) };
                            }
                        }
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::DisksLooked { sid, host, token, result } => {
                    let waits = matches!(&self.dialog, Dialog::WholeDisk(dl) if dl.token == token);
                    // (closed before it was done: nothing to say)
                    if !waits && matches!(&result, Err(e) if e.code == STOPPED) {
                        continue;
                    }
                    let (server, name) = self.server(sid).map(|s| (s.name(), s.data.as_ref().and_then(|d| d.host(&host)).map(|h| h.name.clone()).unwrap_or_default())).unwrap_or_default();
                    let why = result.err().map(|e| edit_problem(&e));
                    match &why {
                        None => self.add_log(sid, &server, Some(&host), &name, &format!("Looked for the disks in '{}'", name), "Done"),
                        Some(y) => self.add_log(sid, &server, Some(&host), &name, &format!("Looking for the disks in '{}': {}", name, y), "Failed"),
                    };
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                    if let Dialog::WholeDisk(dl) = &mut self.dialog {
                        if waits {
                            dl.looked(why.map_or(Ok(()), Err));
                        }
                    }
                }
                Msg::SrReconnected { sid, sr, name, address, result } => {
                    self.sr_busy.remove(&sr);
                    let live = self.reconnects.remove(&sr).map(|r| r.1);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    let d = self.server(sid).and_then(|s| s.data.as_ref());
                    let x = d.and_then(|d| d.sr(&sr));
                    let nfs = x.map_or(false, |x| x.share.starts_with("NFS"));
                    let coordinator = d.and_then(|d| d.hosts.iter().find(|h| h.is_master)).map(|h| h.name.clone()).unwrap_or_else(|| "the coordinator".into());
                    let was = x.map(|x| x.address()).unwrap_or_default();
                    let key = format!("sr:{}", sr);
                    // (the activity's line, and how its dialog says it)
                    let (line, ended) = match result {
                        Err(e) => {
                            let why = if e.code == "SR_HAS_NO_PBDS" { "The pool has no settings for reaching it any more: attach it again (an ISO library's Repair asks where it is).".to_string() } else { e.message() };
                            (format!("Couldn't reconnect '{}': {}", name, why), Ended { ok: false, title: format!("Couldn't reconnect '{}'", name), text: why })
                        }
                        Ok(r) => {
                            let mounted: Vec<String> = r.mounts.iter().filter(|m| m.1.is_ok()).map(|m| m.0.clone()).collect();
                            let back = if mounted.is_empty() { String::new() } else { format!(" The servers it had been taken off have it mounted again: {}.", mounted.join(", ")) };
                            let unmounted = r.mounts.iter().find_map(|(h, m)| m.as_ref().err().map(|e| (h.clone(), e.clone())));
                            if let Some((host, e)) = r.held {
                                let (short, todo) = match e.code.as_str() {
                                    STOPPED => (format!("stopped; {} still has it mounted", host), format!("{} still has it mounted, as before.{}", host, back)),
                                    HELD => (format!("{} didn't let go of it", host), format!("{} didn't let go of it in {} minutes, so it's as it was.{} Try again to free it from here.", host, GIVE_UP_SECS / 60, back)),
                                    "VDI_IN_USE" => (format!("a running VM on {} has a disk on it", host), format!("A running VM on {} has a disk on it. Shut down the VMs that use it (or move their disks elsewhere), then try again.{}", host, back)),
                                    "OTHER_OPERATION_IN_PROGRESS" => (
                                        "the pool is still busy with it".to_string(),
                                        format!("Something the pool is doing to it (such as a rescan waiting for it) wouldn't stop. Restart the toolstack on {} (Restart Toolstack, in its Actions menu), then try again.{}", coordinator, back),
                                    ),
                                    _ => (format!("{} couldn't unmount it", host), format!("{} couldn't unmount it: {}{}", host, e.message(), back)),
                                };
                                let title = if e.code == STOPPED { "Stopped".to_string() } else { format!("Couldn't reconnect '{}'", name) };
                                (format!("Couldn't reconnect '{}': {}", name, short), Ended { ok: false, title, text: todo })
                            } else if let Some((host, e)) = unmounted {
                                let also = if mounted.is_empty() { String::new() } else { format!(" It's mounted on {} now.", mounted.join(", ")) };
                                let at = match (&address, &r.address) {
                                    (Some(a), None) => format!(" at {}", a),
                                    _ => String::new(),
                                };
                                (
                                    format!("Reconnecting '{}': couldn't mount it again{} on {}: {}", name, at, host, e.message()),
                                    Ended { ok: false, title: format!("Couldn't mount '{}' again{} on {}", name, at, host), text: format!("{}{}", mount_problem(&e, nfs), also) },
                                )
                            } else if let Some(e) = r.address {
                                let why = e.message();
                                (
                                    format!("Reconnected '{}', but couldn't change its address: {}", name, why),
                                    Ended { ok: true, title: format!("Reconnected '{}', but not at the new address", name), text: format!("It's mounted as it was. {}", why) },
                                )
                            } else {
                                let at = address.as_ref().map(|a| format!(" at {}", a)).unwrap_or_default();
                                let on = if mounted.is_empty() { String::new() } else { format!(": mounted again on {}", mounted.join(", ")) };
                                let text = if mounted.is_empty() { "No server had it mounted, and none could mount it.".to_string() } else { "Each server looked its address up afresh.".to_string() };
                                (format!("Reconnected '{}'{}{}", name, at, on), Ended { ok: true, title: format!("Reconnected '{}'{}", name, at), text })
                            }
                        }
                    };
                    let status = if ended.ok && !line.contains("couldn't") { "Done" } else { "Failed" };
                    self.job_done(&key, sid, &server, Some(&sr), &name, &line, status);
                    // its dialog says how it went; a failure opens it again when it was closed
                    match &mut self.dialog {
                        Dialog::Reconnect(dl) if dl.sr == sr && dl.live.is_some() => dl.ended = Some(ended),
                        Dialog::None if status == "Failed" => {
                            let mut dl = ReconnectDialog::new(sid, sr.clone(), name.clone(), was);
                            if let Some(l) = live {
                                dl = dl.following(l, address.clone());
                                dl.ended = Some(ended);
                            }
                            self.dialog = Dialog::Reconnect(Box::new(dl));
                        }
                        _ => {}
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::Reattached { sid, sr, lib, result } => {
                    self.sr_busy.remove(&sr);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    match result {
                        Ok(()) => {
                            self.job_done(&format!("sr:{}", sr), sid, &server, Some(&sr), &lib.name, &format!("Mounted '{}' again from {}", lib.name, lib.location), "Done");
                            if matches!(self.dialog, Dialog::Iso(_)) {
                                self.dialog = Dialog::None;
                            }
                        }
                        Err(e) => {
                            self.job_done(&format!("sr:{}", sr), sid, &server, Some(&sr), &lib.name, &format!("Couldn't mount '{}' from {}: {}", lib.name, lib.location, e.message()), "Failed");
                            if let Dialog::Iso(d) = &mut self.dialog {
                                d.failed(&lib, &e);
                            }
                        }
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::XvaPicked(path) => {
                    if let (Some(p), Dialog::NewVm(d)) = (path, &mut self.dialog) {
                        d.set_file(p);
                    }
                }
                Msg::ExportPicked(path) => {
                    if let (Some(p), Dialog::Export(d)) = (path, &mut self.dialog) {
                        d.chose(p);
                    }
                }
                Msg::ExportFolderPicked(path) => {
                    if let (Some(p), Dialog::ExportMany(d)) = (path, &mut self.dialog) {
                        d.chose(p);
                    }
                }
                Msg::Exported { sid, owner, log, text, path, result } => {
                    self.streams.remove(&log);
                    if let Some(s) = self.server_mut(sid) {
                        s.busy.remove(&owner);
                    }
                    // one of several saved one after the other: the next goes once it's saved; once
                    // it's stopped or has failed, those left don't (said on its line)
                    let batch = self.export_batches.iter().position(|b| b.log == log).map(|i| self.export_batches.remove(i));
                    let left = batch.as_ref().map_or(0, |b| b.next.len());
                    match result {
                        Ok(bytes) => {
                            let took = fmt_took(self.log.get(log).map(|e| e.started.elapsed()).unwrap_or_default());
                            let folder = path.parent().map(short_home).unwrap_or_default();
                            self.end_log(log, "Done", Some(format!("{} in {} ({}, in {})", text.replacen("Exporting", "Exported", 1), folder, fmt_bytes(bytes as i64), took)));
                            if let Some(b) = batch {
                                self.next_export(b, ctx);
                            }
                        }
                        Err(e) if e.code == CANCELLED => {
                            let stopped = text.replacen("Exporting", "Stopped exporting", 1);
                            let rest = if left > 0 { format!("; {} weren't exported either", after_it(left)) } else { String::new() };
                            self.end_log(log, "Cancelled", Some(format!("{}: nothing was kept{}", stopped, rest)));
                        }
                        Err(e) => {
                            let why = export_problem(&e);
                            let rest = if left > 0 { format!(" ({} weren't exported)", after_it(left)) } else { String::new() };
                            self.end_log(log, "Failed", Some(format!("{}: {}{}", text.replacen("Exporting", "Couldn't export", 1), why, rest)));
                            if self.shot_path.is_none() {
                                let rest = if left > 0 { format!("\n\n{} {} exported.", capitalize(&after_it(left)), if left == 1 { "wasn't" } else { "weren't" }) } else { String::new() };
                                self.dialog = Dialog::Message { title: "Export".into(), text: format!("{} failed.\n\n{}{}", text, why, rest) };
                            }
                        }
                    }
                }
                Msg::Imported { sid, log, name, file, template, started, result } => {
                    self.streams.remove(&log);
                    self.refresh_soon(sid);
                    let what = if template { "template" } else { "VM" };
                    match result {
                        Ok(made) => {
                            let took = fmt_took(self.log.get(log).map(|e| e.started.elapsed()).unwrap_or_default());
                            let mut line = format!("Imported {} as {} '{}' (in {})", file, what, name, took);
                            let mut status = "Done";
                            match started {
                                Some(Ok(())) => line.push_str(", and started it"),
                                Some(Err(e)) => {
                                    line.push_str(&format!(", but it didn't start: {}", e.message()));
                                    status = "Failed";
                                }
                                None => {}
                            }
                            if let Some(e) = self.log.get_mut(log) {
                                e.obj_ref = Some(made.clone());
                            }
                            self.end_log(log, status, Some(line));
                            if template {
                                self.expanded.insert("cat:tpls".into());
                            }
                        }
                        Err(e) if e.code == CANCELLED => self.end_log(log, "Cancelled", Some(format!("Stopped importing {}: nothing of it was kept", file))),
                        Err(e) => {
                            let why = export_problem(&e);
                            self.end_log(log, "Failed", Some(format!("Couldn't import {}: {}", file, why)));
                            if self.shot_path.is_none() {
                                self.dialog = Dialog::Message { title: "Import".into(), text: format!("Importing {} failed.\n\n{}", file, why) };
                            }
                        }
                    }
                }
                Msg::Picked { sid, sr, path } => {
                    if let Some(p) = path {
                        // (the file the user chose: its upload is theirs, as if just clicked)
                        let ctx = ctx.clone();
                        let from = self.log.len();
                        self.start_upload(sid, sr, Source::File(p), None, &ctx);
                        self.activities_for(from);
                    }
                }
                Msg::VmCreated { sid, name, start, result } => {
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    if result.is_err() || !start {
                        self.creating = self.creating.saturating_sub(1);
                        self.made_vm(sid, &name);
                    }
                    match result {
                        Ok(vm) => {
                            self.forget_unfinished(sid, &name);
                            self.job_done(&format!("newvm:{}:{}", sid, name), sid, &server, Some(&vm), &name, &format!("Created VM '{}'", name), "Done");
                            if start {
                                self.job(format!("start:{}", vm), sid, &server, Some(&vm), &name, &format!("Starting VM '{}'", name));
                                // the dialog waits for the start, but can be closed
                                if let Dialog::NewVm(d) = &mut self.dialog {
                                    d.starting(vm.clone());
                                }
                            } else if matches!(self.dialog, Dialog::NewVm(_)) {
                                self.dialog = Dialog::None;
                            }
                            // shown once the next refresh brings it
                            self.pending_select = Some((format!("vm:{}:{}", sid, vm), Tab::General));
                        }
                        Err(e) => {
                            // lost contact: something may be left half made, to offer deleting
                            // once the server is back; otherwise what was made was taken away
                            if matches!(e.code.as_str(), LOST_CONTACT | "CONNECTION") {
                                self.lost_unfinished(sid, &name);
                            } else {
                                self.forget_unfinished(sid, &name);
                            }
                            let why = create_problem(&e);
                            self.job_done(&format!("newvm:{}:{}", sid, name), sid, &server, None, &name, &format!("Couldn't create VM '{}': {}", name, why), "Failed");
                            match &mut self.dialog {
                                Dialog::NewVm(d) => d.failed(why),
                                // its dialog was closed: said here, unless another dialog is open
                                Dialog::None => self.dialog = Dialog::Message { title: "New VM".into(), text: format!("Couldn't create '{}'.\n\n{}", name, why) },
                                _ => {}
                            }
                        }
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::SrChecked { sid, sr, host, result } => {
                    self.sr_checking.remove(&(sid, sr.clone(), host.clone()));
                    if let Dialog::NewVm(d) = &mut self.dialog {
                        if d.sid == sid {
                            d.checked(sr, host, result);
                        }
                    }
                }
                Msg::VmStarted { sid, vm, name, result } => {
                    self.creating = self.creating.saturating_sub(1);
                    self.made_vm(sid, &name);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    // still watching it in the dialog?
                    let watching = matches!(&self.dialog, Dialog::NewVm(d) if d.made_vm() == Some(vm.as_str()));
                    match result {
                        Ok(()) => {
                            self.job_done(&format!("start:{}", vm), sid, &server, Some(&vm), &name, &format!("Started VM '{}'", name), "Done");
                            // running now, before the refresh says so (its console opens straight away)
                            if let Some(v) = self.server_mut(sid).and_then(|s| s.data.as_mut()).and_then(|d| d.vms.iter_mut().find(|v| v.rref == vm)) {
                                v.power = PowerState::Running;
                            }
                            if watching {
                                self.dialog = Dialog::None;
                                self.pending_select = Some((format!("vm:{}:{}", sid, vm), Tab::Console));
                            }
                        }
                        Err(e) => {
                            let why = create_problem(&e);
                            self.job_done(&format!("start:{}", vm), sid, &server, Some(&vm), &name, &format!("Couldn't start VM '{}': {}", name, why), "Failed");
                            match &mut self.dialog {
                                Dialog::NewVm(d) if watching => d.not_started(why),
                                // its dialog was closed: said here, unless another dialog is open
                                Dialog::None => self.dialog = Dialog::Message { title: "New VM".into(), text: format!("'{}' was created, but it couldn't start.\n\n{}", name, why) },
                                _ => {}
                            }
                        }
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::IsoDeleted { sid, sr, vdi, name, result } => {
                    self.iso_deleting.remove(&vdi);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    let lib = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.sr(&sr)).map(|x| x.name.clone()).unwrap_or_default();
                    match result {
                        Ok(()) => {
                            // gone from the list right away; the next refresh agrees
                            if let Some(x) = self.server_mut(sid).and_then(|s| s.data.as_mut()).and_then(|d| d.srs.iter_mut().find(|x| x.rref == sr)) {
                                x.files.retain(|f| f.vdi != vdi);
                            }
                            self.job_done(&format!("isodel:{}", vdi), sid, &server, Some(&sr), &lib, &format!("Deleted '{}' from '{}'", name, lib), "Done");
                        }
                        Err(e) => {
                            let why = delete_problem(&e);
                            self.job_done(&format!("isodel:{}", vdi), sid, &server, Some(&sr), &lib, &format!("Couldn't delete '{}' from '{}': {}", name, lib, why), "Failed");
                            self.dialog = Dialog::Message { title: "Delete ISO File".into(), text: format!("Couldn't delete '{}'.\n\n{}", name, why) };
                        }
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::HostShutdown { sid, host, name, reboot, log, result } => {
                    self.host_busy.remove(&host);
                    match result {
                        Ok(()) if reboot => {
                            if let Some(e) = self.log.get_mut(log) {
                                e.status = "Done".into();
                            }
                            // restarting: its going away and coming back are expected
                            self.host_rebooting.insert(host.clone(), crate::pool_update::now());
                        }
                        Ok(()) => {
                            if let Some(e) = self.log.get_mut(log) {
                                e.status = "Done".into();
                            }
                            // off now, before the next look says so
                            if let Some(h) = self.server_mut(sid).and_then(|s| s.data.as_mut()).and_then(|d| d.hosts.iter_mut().find(|h| h.rref == host)) {
                                (h.enabled, h.live) = (false, false);
                            }
                        }
                        Err(e) => {
                            let why = host_problem(&e);
                            if let Some(l) = self.log.get_mut(log) {
                                l.status = "Failed".into();
                                l.text = format!("{}: {}", l.text, why);
                            }
                            let (title, verb) = if reboot { ("Restart Server", "restart") } else { ("Shut Down Server", "shut down") };
                            self.dialog = Dialog::Message { title: title.into(), text: format!("Couldn't {} '{}'; it's taking new VMs again.\n\n{}", verb, name, why) };
                        }
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::PoweredOn { sid, key, name, log, here, pool } => {
                    let sent = [&here, &pool].iter().any(|r| matches!(r, Some(Ok(()))));
                    // (one that answered meanwhile is done already)
                    let waiting = self.host_waking.get(&key).map_or(false, |w| w.log == log);
                    if sent && waiting {
                        self.end_log(log, "In progress", Some(format!("Turning on server '{}': waiting for it to answer", name)));
                    } else if !sent && waiting {
                        self.host_waking.remove(&key);
                        let mut why = vec![];
                        if let Some(Err(e)) = &pool {
                            why.push(format!("The pool couldn't send it the signal: {}", host_problem(e)));
                        }
                        if let Some(Err(e)) = &here {
                            why.push(format!("This computer couldn't send it either: {}", e.message()));
                        }
                        if why.is_empty() {
                            why.push("Its network card's address isn't known here, and the pool can't be asked while it doesn't answer.".into());
                        }
                        self.end_log(log, "Failed", Some(format!("Couldn't turn on '{}'", name)));
                        self.dialog = Dialog::Message { title: "Power On".into(), text: format!("Couldn't turn on '{}'.\n\n{}", name, why.join("\n\n")) };
                    }
                    self.refresh_soon(sid);
                }
                Msg::MaintenanceIn { sid, host, name, log, result } => {
                    self.host_maint.remove(&host);
                    match result {
                        Ok((stopped, moved)) => {
                            let mut parts = vec![];
                            if moved > 0 {
                                parts.push(format!("{} VM{} moved off", moved, if moved == 1 { "" } else { "s" }));
                            }
                            if !stopped.is_empty() {
                                parts.push(format!("{} shut down", stopped.len()));
                            }
                            let more = if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(", ")) };
                            self.end_log(log, "Done", Some(format!("Server '{}' is in maintenance mode{}", name, more)));
                            // so till the next look says it
                            if let Some(h) = self.server_mut(sid).and_then(|s| s.data.as_mut()).and_then(|d| d.hosts.iter_mut().find(|h| h.rref == host)) {
                                (h.enabled, h.maintenance) = (false, true);
                            }
                        }
                        Err(e) => {
                            let why = host_problem(&e);
                            self.end_log(log, "Failed", Some(format!("Couldn't put '{}' in maintenance mode: {}", name, why)));
                            self.dialog = Dialog::Message { title: "Maintenance Mode".into(), text: format!("Couldn't put '{}' in maintenance mode.\n\n{}", name, why) };
                        }
                    }
                    self.refresh_soon(sid);
                }
                Msg::MaintenanceOut { sid, host, name, log, result } => {
                    self.host_maint.remove(&host);
                    match result {
                        Ok(failed) => {
                            if failed.is_empty() {
                                self.end_log(log, "Done", Some(format!("Server '{}' is out of maintenance mode", name)));
                            } else {
                                self.end_log(log, "Done", Some(format!("Server '{}' is out of maintenance mode; not all its VMs came back", name)));
                                self.dialog = Dialog::Message { title: "Exit Maintenance Mode".into(), text: format!("'{}' takes VMs again, but these didn't come back:\n\n{}", name, failed.join("\n")) };
                            }
                            if let Some(h) = self.server_mut(sid).and_then(|s| s.data.as_mut()).and_then(|d| d.hosts.iter_mut().find(|h| h.rref == host)) {
                                (h.enabled, h.maintenance) = (true, false);
                            }
                        }
                        Err(e) => {
                            let why = host_problem(&e);
                            self.end_log(log, "Failed", Some(format!("Couldn't take '{}' out of maintenance mode: {}", name, why)));
                            self.dialog = Dialog::Message { title: "Exit Maintenance Mode".into(), text: format!("Couldn't take '{}' out of maintenance mode.\n\n{}", name, why) };
                        }
                    }
                    self.refresh_soon(sid);
                }
                Msg::VmDeleted { sid, vm, name, result } => {
                    self.vm_deleting.remove(&vm);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    match result {
                        Ok(left) => {
                            // gone from the tree right away (the next refresh agrees), its server shown
                            if let Some(d) = self.server_mut(sid).and_then(|s| s.data.as_mut()) {
                                d.vms.retain(|v| v.rref != vm);
                            }
                            if self.selected == format!("vm:{}:{}", sid, vm) {
                                self.select(format!("srv:{}", sid));
                            }
                            if left.is_empty() {
                                self.job_done(&format!("vmdel:{}", vm), sid, &server, None, &name, &format!("Deleted VM '{}'", name), "Done");
                            } else {
                                let text = format!("Deleted VM '{}', but not all its disks: {}", name, left.join("; "));
                                self.job_done(&format!("vmdel:{}", vm), sid, &server, None, &name, &text, "Done");
                                self.dialog = Dialog::Message { title: "Delete VM".into(), text: format!("'{}' was deleted, but these disks couldn't be:\n\n{}", name, left.join("\n")) };
                            }
                        }
                        Err(e) => {
                            let why = delete_vm_problem(&e);
                            self.job_done(&format!("vmdel:{}", vm), sid, &server, Some(&vm), &name, &format!("Couldn't delete VM '{}': {}", name, why), "Failed");
                            self.dialog = Dialog::Message { title: "Delete VM".into(), text: format!("Couldn't delete '{}'.\n\n{}", name, why) };
                        }
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::UpdateChecked { asked, result } => {
                    self.update_checking = false;
                    let current = env!("CARGO_PKG_VERSION");
                    match result {
                        Ok(r) if update::newer(&r.version, current) => {
                            self.update_note = asked.then(|| format!("Version {} is out.", r.version));
                            self.pending_update = Some(r);
                            if asked {
                                // asked for in Settings: shown now, in its place
                                self.dialog = Dialog::None;
                            }
                        }
                        Ok(_) => self.update_note = asked.then(|| format!("You have the latest version ({}).", current)),
                        // a look as the app starts that fails says nothing (offline, say)
                        Err(e) => self.update_note = asked.then(|| format!("Couldn't look: {}", e)),
                    }
                }
                Msg::UpdateInstalled { result } => match result {
                    Ok(exe) => {
                        // the new version starts, this one closes
                        let args: Vec<String> = std::env::args().skip(1).collect();
                        match std::process::Command::new(&exe).args(args).env(crate::single::TAKING_OVER, "1").spawn() {
                            Ok(_) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                            Err(e) => {
                                if let Dialog::Update(d) = &mut self.dialog {
                                    d.transfer = None;
                                    d.error = Some(format!("It's updated, but the new version didn't start ({}). Close the app and open it again.", e));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if let Dialog::Update(d) = &mut self.dialog {
                            d.transfer = None;
                            d.error = Some(e);
                        }
                    }
                },
                Msg::LinkChecked { url, result } => {
                    if let Dialog::Upload(d) = &mut self.dialog {
                        d.answer(&url, result);
                    }
                }
                Msg::UploadDone { sr, result } => {
                    let Some(mut u) = self.uploads.remove(&sr) else { continue };
                    let verb = if u.web { "download" } else { "upload" };
                    let (status, text) = match &result {
                        Ok(()) if u.web => ("Done", format!("Downloaded '{}' from {} into '{}'", u.name, u.from, u.lib)),
                        Ok(()) => ("Done", format!("Uploaded '{}' to '{}'", u.name, u.lib)),
                        Err(e) if e.code == CANCELLED => ("Cancelled", format!("Cancelled the {} of '{}' to '{}'", verb, u.name, u.lib)),
                        Err(e) => ("Failed", format!("Couldn't {} '{}' to '{}': {}", verb, u.name, u.lib, upload_problem(e))),
                    };
                    if let Some(entry) = self.log.get_mut(u.log) {
                        entry.status = status.into();
                        entry.text = text;
                    }
                    if let (Err(e), "Failed") = (&result, status) {
                        self.dialog = Dialog::Message { title: "Upload".into(), text: format!("Couldn't {} '{}' to '{}'.\n\n{}", verb, u.name, u.lib, upload_problem(e)) };
                    }
                    if let Some(s) = self.server_mut(u.sid) {
                        s.next_refresh = Instant::now(); // the new disc shows up
                    }
                    if result.is_ok() {
                        // its card stays a moment, green
                        u.done = Some(u.started.elapsed());
                        u.ended = Some(Instant::now());
                        self.uploads.insert(sr, u);
                    }
                }
                Msg::DescriptionDone { sid, sr, vdi, name, text, result } => {
                    self.iso_saving.remove(&vdi);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    match result {
                        Ok(()) => {
                            // show it right away; the next refresh reads it back from the server
                            if let Some(f) = self.server_mut(sid).and_then(|s| s.data.as_mut()).and_then(|d| d.srs.iter_mut().find(|x| x.rref == sr)).and_then(|x| x.files.iter_mut().find(|f| f.vdi == vdi)) {
                                f.description = text;
                            }
                            self.add_log(sid, &server, Some(&sr), &name, &format!("Changed the description of '{}'", name), "Done");
                        }
                        Err(e) => {
                            self.add_log(sid, &server, Some(&sr), &name, &format!("Couldn't change the description of '{}': {}", name, e.message()), "Failed");
                            self.dialog = Dialog::Message { title: "Description".into(), text: format!("Couldn't change the description of '{}'.\n\n{}", name, e.message()) };
                        }
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now();
                    }
                }
                Msg::SnapDone { sid, vm, snap, log, title, text, result } => {
                    if let Some(s) = self.server_mut(sid) {
                        // (deleting one doesn't make its VM busy: what does, a revert say, goes on)
                        if title != "Delete Snapshot" {
                            s.busy.remove(&vm);
                        }
                        s.next_refresh = Instant::now(); // re-read right away
                    }
                    if let Some(x) = &snap {
                        self.snap_deleting.remove(x);
                        // gone: off its VM's list now, not at the next read
                        if title == "Delete Snapshot" && result.is_ok() {
                            if let Some(v) = self.server_mut(sid).and_then(|s| s.data.as_mut()).and_then(|d| d.vms.iter_mut().find(|v| v.rref == vm)) {
                                v.snapshots.retain(|y| y.rref != *x);
                                if v.parent.as_ref() == Some(x) {
                                    v.parent = None;
                                }
                            }
                        }
                    }
                    let shot = self.shot_path.is_some();
                    match result {
                        Ok(left) => {
                            if let Some(e) = self.log.get_mut(log) {
                                e.status = "Done".into();
                            }
                            if !left.is_empty() && !shot {
                                let text = format!("The snapshot is gone, but some of its disks couldn't be deleted:\n\n{}", left.join("\n"));
                                self.snapshot_message(title, text);
                            }
                        }
                        Err(e) => {
                            let (status, why) = if e.code == NOT_RESTARTED {
                                // put back, but it didn't start again
                                ("Done", format!("put back, but couldn't start it again: {}", e.details.join(" ")))
                            } else {
                                ("Failed", snapshot_problem(&e))
                            };
                            if let Some(l) = self.log.get_mut(log) {
                                l.status = status.into();
                                l.text = format!("{}: {}", l.text, why);
                            }
                            if !shot {
                                let text = if e.code == NOT_RESTARTED {
                                    format!("{}: done, but it couldn't be started again.\n\n{}", text, e.details.join(" "))
                                } else {
                                    format!("{} failed.\n\n{}", text, why)
                                };
                                self.snapshot_message(title, text);
                            }
                        }
                    }
                }
                Msg::Made { sid, vm, name, log, title, text, template, result } => {
                    if let Some(s) = self.server_mut(sid) {
                        s.busy.remove(&vm);
                        s.next_refresh = Instant::now(); // re-read right away
                    }
                    match &result {
                        Err(e) if matches!(e.code.as_str(), LOST_CONTACT | "CONNECTION") => self.lost_unfinished(sid, &name),
                        _ => self.forget_unfinished(sid, &name),
                    }
                    match result {
                        Ok(made) => {
                            if let Some(e) = self.log.get_mut(log) {
                                e.status = "Done".into();
                            }
                            // the new one opened, once the server's been read again
                            // (a template: the Templates page, where it's listed)
                            if template {
                                self.expanded.insert("cat:tpls".into());
                                self.pending_select = Some(("root".into(), Tab::Templates));
                            } else {
                                self.pending_select = Some((format!("vm:{}:{}", sid, made), Tab::General));
                            }
                        }
                        Err(e) => {
                            let why = snapshot_problem(&e);
                            if let Some(l) = self.log.get_mut(log) {
                                l.status = "Failed".into();
                                l.text = format!("{}: {}", l.text, why);
                            }
                            if self.shot_path.is_none() {
                                self.dialog = Dialog::Message { title: title.into(), text: format!("{} failed.\n\n{}", text, why) };
                            }
                        }
                    }
                }
                Msg::TemplateDeleted { sid, tpl, name, log, result } => {
                    if let Some(s) = self.server_mut(sid) {
                        s.busy.remove(&tpl);
                        s.next_refresh = Instant::now();
                    }
                    match result {
                        Ok(left) => {
                            if let Some(d) = self.server_mut(sid).and_then(|s| s.data.as_mut()) {
                                d.user_templates.retain(|t| t.rref != tpl);
                            }
                            if self.selected == format!("tpl:{}:{}", sid, tpl) {
                                self.select(format!("srv:{}", sid));
                            }
                            if let Some(e) = self.log.get_mut(log) {
                                e.status = "Done".into();
                                if !left.is_empty() {
                                    e.text = format!("{}, but not all its disks: {}", e.text, left.join("; "));
                                }
                            }
                            if !left.is_empty() {
                                self.dialog = Dialog::Message { title: "Delete Template".into(), text: format!("'{}' was deleted, but these disks couldn't be:\n\n{}", name, left.join("\n")) };
                            }
                        }
                        Err(e) => {
                            let why = delete_vm_problem(&e);
                            if let Some(l) = self.log.get_mut(log) {
                                l.status = "Failed".into();
                                l.text = format!("{}: {}", l.text, why);
                            }
                            self.dialog = Dialog::Message { title: "Delete Template".into(), text: format!("Couldn't delete '{}'.\n\n{}", name, why) };
                        }
                    }
                }
                Msg::Edited { sid, vm, log, text, result } => {
                    self.vm_saving.remove(&vm);
                    // the next change for it, if one's waiting
                    if let Some(i) = self.edit_queue.iter().position(|q| q.1 == vm) {
                        let (qsid, qvm, change) = self.edit_queue.remove(i);
                        self.edit_vm(qsid, qvm, change, ctx);
                    }
                    if let Some(s) = self.server_mut(sid) {
                        s.next_refresh = Instant::now(); // re-read right away
                    }
                    match result {
                        Ok(()) => {
                            if let Some(e) = self.log.get_mut(log) {
                                e.status = "Done".into();
                            }
                            if self.ov.vm == vm {
                                self.ov.done();
                            }
                        }
                        Err(e) => {
                            let why = edit_problem(&e);
                            if let Some(l) = self.log.get_mut(log) {
                                l.status = "Failed".into();
                                l.text = format!("{}: {}", l.text, why);
                            }
                            if self.shot_path.is_none() {
                                let template = self.server(sid).and_then(|s| s.data.as_ref()).map_or(false, |d| d.user_template(&vm).is_some());
                                let title = if template { "Change Template" } else { "Change VM" };
                                self.dialog = Dialog::Message { title: title.into(), text: format!("{} failed.\n\n{}", text, why) };
                            }
                        }
                    }
                }
                Msg::Perf { vm, result } => {
                    self.perf_busy.remove(&vm);
                    self.perf.insert(vm, (Instant::now(), result.map_err(|e| e.message())));
                }
                Msg::HostPerf { host, result } => {
                    self.host_perf_busy.remove(&host);
                    self.host_perf.insert(host, (Instant::now(), result.map_err(|e| e.message())));
                }
                Msg::Messages { sid, since, result } => self.take_messages(sid, since, result),
                Msg::Dismissed { sid, refs, result } => self.dismissed(sid, refs, result),
                Msg::AlertSettingsRead { obj, result } => self.alert_rules_read(obj, result),
                Msg::AlertSettingsSaved { obj, log, result } => self.alert_rules_saved(obj, log, result),
                Msg::History { key, span, result } => {
                    self.history_busy.remove(&(key.clone(), span));
                    let result = result.map_err(|e| e.message());
                    // a failed read again keeps what was read before (said once that's old)
                    match (self.history.get_mut(&(key.clone(), span)), result) {
                        (Some(old), Err(_)) if old.1.is_ok() => old.0 = Instant::now(),
                        (_, result) => {
                            self.history.insert((key, span), (Instant::now(), result));
                        }
                    }
                }
                Msg::LicenseProbed { sid, probe } => {
                    if let Dialog::License(d) = &mut self.dialog {
                        if d.sid == sid && d.target().0 == probe.address {
                            d.probe = Some(probe);
                            d.probing = false;
                        }
                    }
                }
                Msg::LicenseTried { sid, log, moved_to, results } => {
                    let failed: Vec<String> = results.iter().filter_map(|(n, r)| r.as_ref().err().map(|e| format!("{}: {}", n, license_problem(e)))).collect();
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    match (&moved_to, failed.is_empty()) {
                        (_, true) => self.end_log(log, "Done", None),
                        (Some((a, _)), false) => {
                            let before = self.log.get(log).and_then(|e| e.text.split_once("(before: ").map(|(_, b)| b.trim_end_matches(')').to_string()));
                            let back = before.map(|b| format!(" (before: {}; Change, in its License dialog, can put that back)", b)).unwrap_or_default();
                            self.end_log(log, "Failed", Some(format!("{}'s servers now point at license server {}{}, but not every one got a license from it. {}", server, a, back, failed.join("; "))))
                        }
                        (None, false) => self.end_log(log, "Failed", Some(format!("Not every server of {} got its license again. {}", server, failed.join("; ")))),
                    }
                    let mut probe = false;
                    if let Dialog::License(d) = &mut self.dialog {
                        if d.sid == sid {
                            d.working = None;
                            d.tried = Some(results.iter().map(|(n, r)| (n.clone(), r.as_ref().map(|_| ()).map_err(license_problem))).collect());
                            if let Some((a, p)) = &moved_to {
                                d.changed_to(a, p);
                                probe = true;
                            }
                        }
                    }
                    if probe {
                        self.license_probe(ctx);
                    }
                    self.refresh_soon(sid);
                }
                Msg::PoolUpdatesRead { sid, result } => {
                    self.pool_updates_busy.remove(&sid);
                    let result = result.map_err(|e| if e.code == "NO_REPOSITORY_ENABLED" { "its update channel hasn't been fetched from yet".to_string() } else { e.message() });
                    self.pool_updates.insert(sid, (Instant::now(), result));
                }
                Msg::PoolSynced { sid, log, result } => {
                    self.pool_syncing.remove(&sid);
                    self.pool_updates.remove(&sid); // read again
                    self.refresh_soon(sid);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    match result {
                        Ok(_) => {
                            self.pool_sync_error.remove(&sid);
                            self.end_log(log, "Done", None);
                        }
                        Err(e) => {
                            self.pool_sync_error.insert(sid, e.message());
                            self.end_log(log, "Failed", Some(format!("Couldn't fetch {}'s updates: {}", server, e.message())));
                        }
                    }
                }
                Msg::PoolUpdated { sid, log, result } => {
                    self.pool_updates.remove(&sid);
                    self.refresh_soon(sid);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    match &result {
                        Ok(said) => self.end_log(log, "Done", Some(format!("Updated {}: {}", server, said))),
                        Err(why) => self.end_log(log, "Failed", Some(format!("Couldn't update {}: {}", server, why))),
                    }
                    if let Some(run) = self.pool_runs.get(&sid) {
                        run.finish(result);
                    }
                }
                Msg::PoolUpgraded { sid, log, result } => {
                    self.pool_updates.remove(&sid);
                    self.refresh_soon(sid);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    match &result {
                        Ok(said) => self.end_log(log, "Done", Some(format!("Rolling Pool Upgrade of {}: {}", server, said))),
                        Err(why) => self.end_log(log, "Failed", Some(format!("Couldn't upgrade {}: {}", server, why))),
                    }
                    if let Some(run) = self.pool_upgrades.get(&sid) {
                        run.steps.finish(result);
                    }
                }
                Msg::DefaultSrSet { sid, log, name, result } => {
                    match result {
                        Ok(()) => self.end_log(log, "Done", None),
                        Err(e) => self.end_log(log, "Failed", Some(format!("Couldn't make '{}' the pool's default storage: {}", name, e.message()))),
                    }
                    self.refresh_soon(sid);
                }
                Msg::Moved { sid, vm, name, log, result } => {
                    if let Some(s) = self.server_mut(sid) {
                        s.busy.remove(&vm);
                    }
                    match result {
                        Ok(()) => self.end_log(log, "Done", None),
                        Err(e) => {
                            let sr_name = |r: &str| self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.sr(r)).map_or("That storage".to_string(), |x| x.name.clone());
                            let why = match e.code.as_str() {
                                "SR_DOES_NOT_SUPPORT_MIGRATION" => {
                                    let sr = sr_name(e.details.first().map_or("", |x| x.as_str()));
                                    if e.details.iter().any(|d| d == "VDI_MIRROR_IN") {
                                        format!("{} can't take a disk while its VM runs (its kind of storage doesn't support live storage migration). Choose other storage, or shut the VM down to move its disks there.", sr)
                                    } else {
                                        format!("{} can't send a disk away while its VM runs (its kind of storage doesn't support live storage migration). Shut the VM down to move its disks.", sr)
                                    }
                                }
                                "STORAGE_GONE" => format!("{} is storage that no longer exists, and XenServer uses it when moving a VM's disks. Make another storage the pool's default (Make Default, on its page), then move it again.", e.details.first().cloned().unwrap_or_default()),
                                // a setting pointing to storage that's gone (the pool's default storage…)
                                "HANDLE_INVALID" if e.details.first().map_or(false, |c| c == "SR") => {
                                    let r = e.details.get(1).cloned().unwrap_or_default();
                                    let what = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.gone_storage().into_iter().find(|g| g.1 == r)).map(|g| g.0);
                                    match what {
                                        Some(w) => format!("{} is storage that no longer exists, and XenServer uses it when moving a VM's disks (for its snapshots and saved memory). Set another in XenCenter (the pool's or the server's Properties), or with xe, then move it again.", w),
                                        None => "XenServer was pointed to storage that no longer exists (the pool's default storage, a server's storage for suspended VMs, or one of the VM's snapshots). Check those in XenCenter, then move it again.".to_string(),
                                    }
                                }
                                _ => e.message(),
                            };
                            self.end_log(log, "Failed", Some(format!("Couldn't move VM '{}': {}", name, why)));
                            if matches!(self.dialog, Dialog::None) {
                                self.dialog = Dialog::Message { title: "Move VM".into(), text: format!("Couldn't move '{}'; it stays where it was.\n\n{}", name, why) };
                            }
                        }
                    }
                    self.refresh_soon(sid);
                    self.move_next(sid, &vm, ctx);
                }
                Msg::HostEnabled { sid, host, name, log, result } => {
                    self.host_enabling.remove(&host);
                    match result {
                        Ok(()) => {
                            self.end_log(log, "Done", None);
                            if let Some(h) = self.server_mut(sid).and_then(|s| s.data.as_mut()).and_then(|d| d.hosts.iter_mut().find(|h| h.rref == host)) {
                                h.enabled = true;
                            }
                        }
                        Err(e) => self.end_log(log, "Failed", Some(format!("'{}' still isn't taking VMs: {}", name, host_problem(&e)))),
                    }
                    self.refresh_soon(sid);
                }
                Msg::UpdateRestarting { host, back } => {
                    if back {
                        self.host_rebooting.remove(&host);
                    } else {
                        self.host_rebooting.insert(host, crate::pool_update::now());
                    }
                }
                Msg::Thumb { vm, result } => {
                    self.thumb_busy.remove(&vm);
                    let t = self.thumbs.entry(vm.clone()).or_default();
                    t.at = Some(Instant::now());
                    match result {
                        Ok((w, h, rgba)) => {
                            t.dark = rgba.chunks_exact(4).all(|p| p[0] < 6 && p[1] < 6 && p[2] < 6);
                            let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                            match &mut t.tex {
                                Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
                                None => t.tex = Some(ctx.load_texture(format!("thumb-{}", vm), img, egui::TextureOptions::LINEAR).into()),
                            }
                            t.error = None;
                        }
                        Err(e) => t.error = Some(e),
                    }
                }
                Msg::ToolDone { sid, key, log, failed, then, result } => self.tool_done(sid, key, log, failed, then, result, ctx),
                Msg::ToolPicked(path) => self.tool_picked(path),
                Msg::HelperState { sid, result } => self.helper_state_done(sid, result),
                Msg::HelperRead { sid, result } => self.helper_read_done(sid, result),
                Msg::HelperDone { sid, log, what, result } => self.helper_done(sid, log, what, result),
                Msg::ScheduleDone { sid, key, log, done, failed, result } => {
                    self.sched_busy.remove(&key);
                    if let Some(e) = self.log.get_mut(log) {
                        match &result {
                            Ok(_) => (e.text, e.status) = (done, "Done".into()),
                            Err(err) => (e.text, e.status) = (format!("{}: {}", failed, err.message()), "Failed".into()),
                        }
                    }
                    self.refresh_soon(sid);
                    match &result {
                        // its dialog is done with
                        Ok(_) if key.starts_with("save:") => {
                            if matches!(self.dialog, Dialog::Schedule(_)) {
                                self.dialog = Dialog::None;
                            }
                        }
                        Ok(_) if key.starts_with("off:") => {
                            // off it now, not at the next read
                            let vm = key.splitn(3, ':').nth(2).unwrap_or_default().to_string();
                            if let Some(d) = self.server_mut(sid).and_then(|s| s.data.as_mut()) {
                                for x in d.schedules.iter_mut() {
                                    x.vms.retain(|r| *r != vm);
                                }
                                if let Some(v) = d.vms.iter_mut().find(|v| v.rref == vm) {
                                    v.schedule = None;
                                }
                            }
                        }
                        Ok(_) if key.starts_with("pick:") => {
                            if matches!(self.dialog, Dialog::PickSchedule(_)) {
                                self.dialog = Dialog::None;
                            }
                            self.snap_view.picked.clear();
                        }
                        Ok(_) => {}
                        Err(e) => {
                            // said in a dialog, unless another one (not a schedule's) is open
                            if matches!(self.dialog, Dialog::None | Dialog::Schedule(_) | Dialog::PickSchedule(_)) {
                                self.dialog = Dialog::Message { title: "Snapshot Schedules".into(), text: format!("{}.\n\n{}", failed, schedule_problem(e)) };
                            }
                        }
                    }
                }
                Msg::SnapDescribed { sid, vm, snap, name, text, result } => {
                    self.snap_saving.remove(&snap);
                    let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                    match result {
                        Ok(()) => {
                            // show it right away; the next refresh reads it back from the server
                            if let Some(x) = self.server_mut(sid).and_then(|s| s.data.as_mut()).and_then(|d| d.vms.iter_mut().find(|v| v.rref == vm)).and_then(|v| v.snapshots.iter_mut().find(|x| x.rref == snap)) {
                                x.description = text;
                            }
                            self.add_log(sid, &server, Some(&vm), &name, &format!("Changed the description of snapshot '{}'", name), "Done");
                        }
                        Err(e) => {
                            self.add_log(sid, &server, Some(&vm), &name, &format!("Couldn't change the description of snapshot '{}': {}", name, e.message()), "Failed");
                            self.dialog = Dialog::Message { title: "Description".into(), text: format!("Couldn't change the description of '{}'.\n\n{}", name, e.message()) };
                        }
                    }
                }
                Msg::KeychainError(e) => {
                    self.dialog = Dialog::Message { title: "Remember password".into(), text: format!("Couldn't save the password in the system's keychain.\n\n{}", e) };
                }
                Msg::ActionDone { sid, vm, log, err, label, op, text } => {
                    if let Some(s) = self.server_mut(sid) {
                        s.busy.remove(&vm);
                        s.next_refresh = Instant::now(); // re-read right away
                        // its new state shown now, not the old one until that refresh comes
                        let now = match op {
                            "start" | "resume" | "clean_reboot" | "hard_reboot" => Some(PowerState::Running),
                            "clean_shutdown" | "hard_shutdown" => Some(PowerState::Halted),
                            "suspend" => Some(PowerState::Suspended),
                            _ => None,
                        };
                        if let (None, Some(p)) = (&err, now) {
                            if let Some(v) = s.data.as_mut().and_then(|d| d.vms.iter_mut().find(|v| v.rref == vm)) {
                                v.power = p;
                            }
                        }
                    }
                    if let Some(e) = self.log.get_mut(log) {
                        e.status = if err.is_none() { "Done".into() } else { "Failed".into() };
                        if let Some(er) = &err {
                            e.text = format!("{}: {}", e.text, er);
                        }
                    }
                    if let (Some(er), None) = (err, &self.shot_path) {
                        self.dialog = Dialog::Message { title: label.into(), text: format!("{} failed.\n\n{}", text, er) };
                    }
                }
            }
        }
        for (sid, sr) in std::mem::take(&mut self.auto_queue) {
            if !self.sr_busy.contains(&sr) {
                self.repair_job(sid, sr, true, ctx);
            }
        }
        for (sid, vm) in std::mem::take(&mut self.tablet_queue) {
            self.edit_vm(sid, vm, VmChange::UsbTablet, ctx);
        }
    }

    fn on_fetched(&mut self, id: u32, r: Result<PoolData, ApiError>) {
        let shot = self.shot_path.is_some();
        let Some(idx) = self.servers.iter().position(|s| s.id == id) else { return };
        match r {
            Ok(d) => {
                // storage found unmounted is mounted again, once while it stays so (not the
                // detached kind: that needs to be told where it is)
                if self.auto_repair && (!shot || self.shot_show == "sr-auto-repair") {
                    for x in &d.srs {
                        let key = (id, x.rref.clone());
                        match d.sr_trouble(x) {
                            Some(t) if !t.detached => {
                                if self.auto_tried.insert(key.clone()) {
                                    self.auto_queue.push(key);
                                }
                            }
                            _ => {
                                self.auto_tried.remove(&key);
                            }
                        }
                    }
                }
                // a VM whose mouse is a PS/2 mouse (no USB tablet) gets a USB tablet, from its next
                // start, once: its pointer then follows yours and the console never holds the mouse
                if !shot {
                    for v in d.vms.iter().filter(|v| v.virt_mode == "HVM" && !v.usb_tablet) {
                        if self.tablet_tried.insert(v.rref.clone()) {
                            self.tablet_queue.push((id, v.rref.clone()));
                        }
                    }
                }
                // servers that stopped answering (or came back) since the last look: said under
                // Activities (a server shut down from here is expected, not a failure)
                let before: HashMap<String, bool> = self.servers[idx].data.as_ref().map(|o| o.hosts.iter().map(|h| (h.rref.clone(), h.is_up())).collect()).unwrap_or_default();
                let mut changes: Vec<(String, String, String, &str)> = vec![];
                for h in &d.hosts {
                    let was = before.get(&h.rref).copied().unwrap_or(true);
                    if was && !h.is_up() {
                        let rebooting = self.host_rebooting.contains_key(&h.rref);
                        let expected = (self.host_busy.contains(&h.rref) || rebooting) && !h.live;
                        let what = if rebooting { "is restarting" } else if h.live { "isn't answering" } else { "is off" };
                        changes.push((h.rref.clone(), h.name.clone(), format!("{} {}", h.name, what), if expected { "Done" } else { "Failed" }));
                    } else if !was && h.is_up() && !self.host_waking.contains_key(&h.rref) {
                        let back = if self.host_rebooting.remove(&h.rref).is_some() { "is back" } else { "answers again" };
                        changes.push((h.rref.clone(), h.name.clone(), format!("{} {}", h.name, back), "Done"));
                    } else if h.is_up() && self.host_rebooting.get(&h.rref).map_or(false, |since| h.boot_time.map_or(false, |b| b >= since - 60)) {
                        // back without being seen gone: the coordinator, whose restart took the
                        // connection with it (it started after it was told to restart)
                        self.host_rebooting.remove(&h.rref);
                        changes.push((h.rref.clone(), h.name.clone(), format!("{} is back", h.name), "Done"));
                    }
                }
                let s = &mut self.servers[idx];
                s.fetching = false;
                let first = !s.ever;
                let was_reconnecting = s.state == ConnState::Reconnecting;
                let host_keys: Vec<String> = d.hosts.iter().map(|h| format!("host:{}:{}", id, h.rref)).collect();
                // the pool's servers' addresses, kept for logging in elsewhere should this one go
                let members: Vec<String> = d.hosts.iter().map(|h| h.address.clone()).filter(|a| !a.is_empty()).collect();
                let members_changed = s.data.as_ref().map_or(true, |old| old.hosts.iter().map(|h| h.address.clone()).filter(|a| !a.is_empty()).collect::<Vec<_>>() != members);
                if members_changed && !s.conn.is_demo() && !shot {
                    save_members(&s.conn.hostname(), &members);
                }
                // its coordinator's name and Wake-on-LAN address, kept for turning it on
                let wake = d.hosts.iter().find(|h| h.is_master).and_then(|h| h.wake_target().map(|w| (h.name.clone(), w)));
                if wake.is_some() && wake != s.wake {
                    if !s.conn.is_demo() && !shot {
                        save_wake(&s.conn.hostname(), wake.as_ref());
                    }
                    s.wake = wake;
                }
                s.data = Some(d);
                s.state = ConnState::Connected;
                s.error = None;
                s.failures = 0;
                s.ever = true;
                // a re-read asked for while this was being read (a snapshot deleted, say) is done
                // now: this may be from before it
                let asked = s.next_refresh > s.fetch_started;
                s.next_refresh = if asked { Instant::now() } else { Instant::now() + refresh_every() };
                let name = s.name();
                let is_demo = s.conn.is_demo();
                let (host, user) = (s.conn.hostname(), s.conn.username());
                if first {
                    if let Some(e) = self.log.iter_mut().rev().find(|e| e.sid == id && e.status == "In progress" && e.text.starts_with("Connecting to")) {
                        e.status = "Done".into();
                    }
                    self.add_log(id, &name, None, &name, &format!("Connected to {}", name), "Done");
                    if !is_demo {
                        remember_host(&host, &user);
                        self.known_hosts = load_history();
                        if let Some((remember, password)) = self.servers[idx].pending_save.take() {
                            if self.keychain != Some(false) {
                                self.keep_password(&host, &user, remember.then_some(password));
                            }
                        }
                    }
                    self.expanded.insert(format!("srv:{}", id));
                    self.expanded.extend(host_keys);
                    if shot && is_demo {
                        match self.shot_show.as_str() {
                            "home" | "iso-library" | "vm-storage" | "new-storage" | "new-storage-inside" | "new-storage-error" => self.select("root".into()),
                            "storage" | "pool" | "pool-details" | "pool-updates" | "pool-updating" | "pool-update-stopped" | "pool-update-schedule" | "pool-update-scheduled" | "pool-update-missed" | "pool-upgrade" | "pool-upgrade-checked" | "pool-upgrade-blocked" | "pool-upgrading" | "pool-upgrade-by-hand" | "status-report" | "root-password" | "pool-actions" | "helper" | "startup" | "license" | "license-renewed" | "license-changed" | "license-details" | "license-change" => self.select(format!("srv:{}", id)),
                            "isos" | "iso-disconnect" | "iso-delete" | "iso-describe" | "iso-upload" | "iso-upload-choose" | "iso-upload-web" | "iso-upload-done" | "sr-unmounted" | "sr-detached" | "sr-auto-repair" | "sr-repair-failed" => self.select(format!("sr:{}:sr-iso", id)),
                            "search" | "logs" => self.select("root".into()),
                            "host-down" => self.select(format!("host:{}:host-b", id)),
                            "host-slow-restart" => {
                                // told to restart fourteen minutes ago, not back since
                                self.host_rebooting.insert("host-b".into(), crate::pool_update::now() - 14 * 60);
                                self.select(format!("host:{}:host-b", id));
                            }
                            "host" | "host-details" | "change-ip" | "host-shutdown" | "host-restart" | "host-maintenance" | "host-performance" | "host-performance-card" | "host-performance-cards" | "backup" | "restore" | "toolstack" | "renew-cert" | "host-actions" | "migrate-vms" | "migrate-vms-ticked" => self.select(format!("host:{}:host-a", id)),
                            // (with SVM_DEMO_OFF=host-b, or SVM_DEMO_MAINTENANCE=host-b)
                            "host-off" | "host-in-maintenance" | "host-exit-maintenance" | "migrate-vms-local" => self.select(format!("host:{}:host-b", id)),
                            "host-waking" => {
                                // told to turn on twelve minutes ago, no answer since
                                let log = self.add_log(id, "Demo Pool", None, "demo-host-02", "Turning on server 'demo-host-02': waiting for it to answer", "In progress");
                                self.log[log].activity = true;
                                let since = Instant::now().checked_sub(Duration::from_secs(12 * 60)).unwrap_or_else(Instant::now);
                                self.host_waking.insert("host-b".into(), Waking { sid: id, host: Some("host-b".into()), name: "demo-host-02".into(), since, log });
                                self.select(format!("host:{}:host-b", id));
                            }
                            "templates" | "networks" | "networks-sorted" | "delete-network" | "new-network" | "new-network-error" => self.select("root".into()),
                            "template" | "template-tip" | "copy-template" | "instant-vm" => self.select(format!("tpl:{}:tpl-web", id)),
                            // a running VM chosen: it can't be made a template now
                            "new-template" => self.select(format!("vm:{}:vm-web", id)),
                            "make-template" | "make-template-convert" | "template-converted" | "copy-vm" | "copy-vm-thin" | "template-made" | "vm-off" | "vm-edited" | "move-vm-off" => self.select(format!("vm:{}:vm-desk", id)),
                            "vm-whole-disk" | "whole-disk-add" | "whole-disk-delete" => self.select(format!("vm:{}:vm-db", id)),
                            "move-vm-local" | "vm-usb" => self.select(format!("vm:{}:vm-mail", id)),
                            // (Web Server: running)
                            "vm-actions" | "console-actions" | "console-actions-windows" => self.select(format!("vm:{}:vm-web", id)),
                            "sr-shared" | "sr-stuck" | "sr-reconnect" | "sr-reconnect-address" | "sr-reconnect-steps" | "sr-reconnecting" | "sr-reconnected" | "sr-reconnect-held" => self.select(format!("sr:{}:sr-nfs", id)),
                            "vm-bios" => self.select(format!("vm:{}:vm-db", id)),
                            "objects" => {
                                self.objects_view = true;
                                self.expanded.insert("cat:vms".into());
                                self.select(format!("vm:{}:vm-web", id));
                            }
                            _ => self.select(format!("vm:{}:vm-web", id)),
                        }
                        self.shot_ready = true;
                    }
                } else if was_reconnecting {
                    self.add_log(id, &name, None, &name, &format!("Connection to {} is back", name), "Done");
                }
                self.check_unfinished(id);
                let name = self.servers[idx].name();
                for (h, host, text, status) in changes {
                    self.notice(id, &name, Some(&h), &host, &text, status);
                }
                // a refresh asked for: how it went, servers not answering said
                let key = format!("refresh:{}", id);
                if self.jobs.contains_key(&key) {
                    let down: Vec<String> = self.servers[idx].data.as_ref().map(|d| d.hosts.iter().filter(|h| !h.is_up()).map(|h| format!("{} {}", h.name, if h.live { "isn't answering" } else { "is off" })).collect()).unwrap_or_default();
                    if down.is_empty() {
                        self.job_done(&key, id, &name, None, &name, &format!("Refreshed {}", name), "Done");
                    } else {
                        self.job_done(&key, id, &name, None, &name, &format!("Refreshed {}, but {}", name, down.join("; ")), "Failed");
                    }
                }
            }
            Err(e) => {
                let msg = e.message();
                let key = format!("refresh:{}", id);
                if self.jobs.contains_key(&key) {
                    let name = self.servers[idx].name();
                    self.job_done(&key, id, &name, None, &name, &format!("Couldn't refresh {}: {}", name, msg), "Failed");
                }
                let s = &mut self.servers[idx];
                s.fetching = false;
                s.failures += 1;
                let host = s.conn.hostname();
                let user = s.conn.username();
                if !s.ever {
                    s.state = ConnState::Disconnected;
                    s.error = Some(msg.clone());
                    if let Some(l) = self.log.iter_mut().rev().find(|l| l.sid == id && l.status == "In progress") {
                        l.status = "Failed".into();
                    }
                    self.add_log(id, &host, None, &host, &format!("Couldn't connect to {}: {}", host, msg), "Failed");
                    if !shot {
                        if e.code == crate::conn::CERT_CHANGED {
                            // (Dialog::CertChanged asks about it)
                        } else if e.code == "SESSION_AUTHENTICATION_FAILED" {
                            self.remove_server(id, false);
                            self.dialog = Dialog::AddServer { server: host, user, password: String::new(), error: msg, remember: self.keychain != Some(false) };
                        } else {
                            self.dialog = Dialog::Message { title: "Connect to Server".into(), text: format!("Couldn't connect to {}.\n\n{}", host, msg) };
                        }
                    }
                } else {
                    let name = s.name();
                    let first_loss = s.state != ConnState::Reconnecting;
                    s.state = ConnState::Reconnecting;
                    s.error = Some(msg.clone());
                    // first retry after the short delay, later ones after the long one
                    let just_woke = self.woke_at.map_or(false, |t| t.elapsed() < WOKE_RETRY_SHORT);
                    let delay = if s.failures <= 1 || just_woke { RECONNECT_FIRST_MS } else { RECONNECT_LATER_MS };
                    s.next_refresh = Instant::now() + Duration::from_millis(delay);
                    if first_loss {
                        self.add_log(id, &name, None, &name, &format!("Lost the connection to {}: {}", name, msg), "Reconnecting");
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------ selection

    fn select(&mut self, key: String) {
        if key == self.selected {
            return;
        }
        self.iso_edit = None;
        self.selected = key;
    }

    /// The storage a tree node stands for, with its server.
    /// The user's template a tree node stands for, with its server.
    fn template_of<'a>(&'a self, node: &Node) -> Option<(&'a ServerEntry, &'a VmInfo)> {
        if node.kind != Kind::Template {
            return None;
        }
        let s = self.server(node.sid?)?;
        Some((s, s.data.as_ref()?.user_template(node.rref.as_deref()?)?))
    }

    fn sr_of<'a>(&'a self, node: &Node) -> Option<(&'a ServerEntry, &'a SrInfo)> {
        if node.kind != Kind::Sr {
            return None;
        }
        let s = self.server(node.sid?)?;
        Some((s, s.data.as_ref()?.sr(node.rref.as_deref()?)?))
    }

    fn host_of<'a>(&'a self, node: &Node) -> Option<(&'a ServerEntry, &'a HostInfo)> {
        if node.kind != Kind::Host {
            return None;
        }
        let s = self.server(node.sid?)?;
        Some((s, s.data.as_ref()?.host(node.rref.as_deref()?)?))
    }

    /// What the Console tab shows for a node: a VM's own screen, or a server's text console (its
    /// control domain's): the pool, the VM to connect to, a name and system for the demo's
    /// screen, and whether it's on (a server always is).
    fn console_target(&self, node: &Node) -> Option<(u32, String, String, String, PowerState)> {
        if let Some((s, _, vm)) = self.vm_of(node) {
            return Some((s.id, vm.rref.clone(), vm.name.clone(), vm.os.clone(), vm.power));
        }
        let (s, h) = self.host_of(node)?;
        Some((s.id, h.control_domain.clone(), h.name.clone(), format!("XenServer {}", h.version), PowerState::Running))
    }

    /// Whether a VM can be exported now: off or suspended as it is, running from a snapshot.
    fn export_ok(&self, node: &Node) -> bool {
        self.vm_of(node).map_or(false, |(s, d, v)| {
            let state = match v.power {
                PowerState::Halted | PowerState::Suspended => true,
                PowerState::Running | PowerState::Paused => v.can_snapshot(),
                _ => false,
            };
            state && v.whole_disk().is_none() && !s.busy.contains_key(&v.rref) && d.host_down_for(v).is_none()
        })
    }

    fn vm_of<'a>(&'a self, node: &Node) -> Option<(&'a ServerEntry, &'a PoolData, &'a VmInfo)> {
        if node.kind != Kind::Vm {
            return None;
        }
        let s = self.server(node.sid?)?;
        let d = s.data.as_ref()?;
        let v = d.vm(node.rref.as_deref()?)?;
        Some((s, d, v))
    }

    /// The VM a tree node stands for, or the user's template (both have an Overview), with its
    /// server and pool; true for a template.
    fn vm_or_template_of<'a>(&'a self, node: &Node) -> Option<(&'a ServerEntry, &'a PoolData, &'a VmInfo, bool)> {
        if let Some((s, d, v)) = self.vm_of(node) {
            return Some((s, d, v, false));
        }
        let (s, t) = self.template_of(node)?;
        Some((s, s.data.as_ref()?, t, true))
    }

    fn can_run(&self, a: &VmAction, node: &Node) -> bool {
        self.vm_of(node).map_or(false, |(s, d, v)| a.can_run(v, d, s.busy.contains_key(&v.rref)))
    }

    // ------------------------------------------------------------------ tree

    fn vm_text(_s: &ServerEntry, v: &VmInfo) -> String {
        v.name.clone()
    }
    /// A server's icon: an orange dot when it's on but doesn't take new VMs (disabled, or in
    /// maintenance mode), a red one when it's off; a red ring turning while it shuts down, a green
    /// one while it restarts.
    fn host_icon(&self, h: &HostInfo) -> IconKind {
        if self.host_rebooting.contains_key(&h.rref) || self.host_waking.contains_key(&h.rref) {
            IconKind::Busy(Tone::Green)
        } else if self.host_maint.contains_key(&h.rref) {
            IconKind::Busy(Tone::Orange)
        } else if self.host_busy.contains(&h.rref) {
            IconKind::Busy(Tone::Red)
        } else if h.enabled && h.is_up() {
            IconKind::Host
        } else if h.is_up() {
            IconKind::HostDisabled
        } else {
            IconKind::HostOff
        }
    }

    /// A VM's icon, or, while a power action is under way, a ring turning in that action's colour.
    /// A VM's icon, or, while a power action is under way, a ring turning in that action's colour;
    /// grey (unknown) while the server it runs on is off or not answering.
    fn vm_icon(s: &ServerEntry, v: &VmInfo) -> IconKind {
        match s.busy.get(&v.rref) {
            Some((_, op)) => IconKind::Busy(Tone::of_action(op)),
            None if s.data.as_ref().map_or(false, |d| d.host_down_for(v).is_some()) => IconKind::Vm(PowerState::Unknown),
            None => IconKind::Vm(v.power),
        }
    }

    fn build_tree(&self) -> Node {
        let mut root = Node::new("root".into(), "All servers".into(), IconKind::Home, Kind::Root, None, None);
        if self.objects_view {
            let mut cats = vec![
                Node::new("cat:pools".into(), "Pools".into(), IconKind::Pool, Kind::Category, None, None),
                Node::new("cat:hosts".into(), "Servers".into(), IconKind::Host, Kind::Category, None, None),
                Node::new("cat:vms".into(), "Virtual machines".into(), IconKind::Vm(PowerState::Running), Kind::Category, None, None),
                Node::new("cat:srs".into(), "Storage".into(), IconKind::Sr, Kind::Category, None, None),
                Node::new("cat:nets".into(), "Networks".into(), IconKind::Net, Kind::Category, None, None),
                Node::new("cat:tpls".into(), "Templates".into(), IconKind::Template, Kind::Category, None, None),
            ];
            for s in &self.servers {
                let id = s.id;
                let Some(d) = &s.data else {
                    cats[1].children.push(Node::new(format!("srv:{}", id), format!("{}  (not connected)", s.conn.hostname()), IconKind::ServerDown, Kind::Server, Some(id), None));
                    continue;
                };
                if d.is_pool() {
                    let mut pn = Node::new(format!("srv:{}", id), s.name(), IconKind::Pool, Kind::Pool, Some(id), None);
                    pn.note = s.login_note();
                    cats[0].children.push(pn);
                }
                for h in &d.hosts {
                    let icon = self.host_icon(h);
                    let mut hn = Node::new(format!("host:{}:{}", id, h.rref), h.name.clone(), icon, Kind::Host, Some(id), Some(h.rref.clone()));
                    if !d.is_pool() {
                        hn.note = s.login_note();
                    }
                    cats[1].children.push(hn);
                }
                for v in &d.vms {
                    cats[2].children.push(Node::new(format!("vm:{}:{}", id, v.rref), Self::vm_text(s, v), Self::vm_icon(s, v), Kind::Vm, Some(id), Some(v.rref.clone())));
                }
                for x in d.srs.iter().filter(|x| !x.is_empty_drive()) {
                    let mut n = Node::new(format!("sr:{}:{}", id, x.rref), x.name.clone(), sr_icon(d, x, self.sr_busy.contains(&x.rref)), Kind::Sr, Some(id), Some(x.rref.clone()));
                    n.note = sr_owner_note(d, x);
                    cats[3].children.push(n);
                }
                for t in &d.user_templates {
                    cats[5].children.push(template_node(id, s, t));
                }
                for n in &d.networks {
                    cats[4].children.push(Node::new(format!("net:{}:{}", id, n.rref), n.name.clone(), IconKind::Net, Kind::Net, Some(id), Some(n.rref.clone())));
                }
            }
            for c in cats.iter_mut() {
                // (the same name, as each server's "Local storage": by server)
                c.children.sort_by_key(|n| (n.text.to_lowercase(), n.note.to_lowercase()));
                c.text = format!("{} ({})", c.text, c.children.len());
            }
            root.children = cats;
        } else {
            for s in &self.servers {
                let id = s.id;
                let skey = format!("srv:{}", id);
                let Some(d) = &s.data else {
                    let what = if s.state == ConnState::Connecting { "connecting…" } else { "not connected" };
                    let icon = if s.state == ConnState::Connecting { IconKind::Busy(Tone::Accent) } else { IconKind::ServerDown };
                    root.children.push(Node::new(skey, format!("{}  ({})", s.conn.hostname(), what), icon, Kind::Server, Some(id), None));
                    continue;
                };
                let suffix = if s.state == ConnState::Reconnecting { "  (reconnecting…)" } else { "" };
                let mut vms: Vec<&VmInfo> = d.vms.iter().collect();
                vms.sort_by_key(|v| v.name.to_lowercase());
                let mut srs: Vec<&SrInfo> = d.srs.iter().filter(|x| !x.is_empty_drive()).collect();
                srs.sort_by_key(|x| x.name.to_lowercase());
                let mut nets: Vec<&NetInfo> = d.networks.iter().collect();
                nets.sort_by_key(|n| n.name.to_lowercase());
                let vm_node = |v: &VmInfo| Node::new(format!("vm:{}:{}", id, v.rref), Self::vm_text(s, v), Self::vm_icon(s, v), Kind::Vm, Some(id), Some(v.rref.clone()));
                let mut tpls: Vec<Node> = d.user_templates.iter().map(|t| template_node(id, s, t)).collect();
                tpls.sort_by_key(|n| n.text.to_lowercase());
                // storage isn't drawn: it's on the VM Storage and ISO Library pages, and on the
                // server's and the pool's Overview
                let sr_node = |x: &SrInfo| {
                    let mut n = Node::new(format!("sr:{}:{}", id, x.rref), x.name.clone(), sr_icon(d, x, self.sr_busy.contains(&x.rref)), Kind::Sr, Some(id), Some(x.rref.clone()));
                    n.hidden = true;
                    n
                };
                let folder = |what: &str, label: &str, kids: Vec<Node>| {
                    let mut f = Node::new(format!("folder:{}:{}", id, what), format!("{} ({})", label, kids.len()), IconKind::Folder, Kind::Folder, Some(id), Some(what.to_string()));
                    f.children = kids;
                    // storage, templates and networks have their own pages on the toolbar
                    f.hidden = matches!(what, "srs" | "tpls" | "nets");
                    f
                };
                // Each server holds its VMs (and, not drawn, its own storage: local disks, DVD
                // drives, USB); the pool holds the VMs that aren't running anywhere (and, not drawn,
                // the shared storage, the templates and the networks, each in a folder).
                let mut top;
                if d.is_pool() {
                    let icon = if s.state == ConnState::Reconnecting { IconKind::ServerDown } else { IconKind::Pool };
                    top = Node::new(skey, format!("{}{}", s.name(), suffix), icon, Kind::Pool, Some(id), None);
                    for h in &d.hosts {
                        let icon = self.host_icon(h);
                        let mut hn = Node::new(format!("host:{}:{}", id, h.rref), h.name.clone(), icon, Kind::Host, Some(id), Some(h.rref.clone()));
                        hn.children.extend(vms.iter().filter(|v| v.home() == Some(h.rref.as_str())).map(|v| vm_node(v)));
                        hn.children.extend(srs.iter().filter(|x| x.host.as_deref() == Some(h.rref.as_str())).map(|x| sr_node(x)));
                        top.children.push(hn);
                    }
                    top.children.extend(vms.iter().filter(|v| v.home().and_then(|h| d.host(h)).is_none()).map(|v| vm_node(v)));
                    if !tpls.is_empty() {
                        top.children.push(folder("tpls", "Templates", tpls.clone()));
                    }
                    let shared: Vec<Node> = srs.iter().filter(|x| x.host.as_deref().and_then(|h| d.host(h)).is_none()).map(|x| sr_node(x)).collect();
                    if !shared.is_empty() {
                        top.children.push(folder("srs", "Shared Storage", shared));
                    }
                } else {
                    let h = &d.hosts[0];
                    let icon = if s.state == ConnState::Reconnecting { IconKind::ServerDown } else { IconKind::Host };
                    top = Node::new(skey, format!("{}{}", h.name, suffix), icon, Kind::Host, Some(id), Some(h.rref.clone()));
                    top.children.extend(vms.iter().map(|v| vm_node(v)));
                    top.children.extend(srs.iter().map(|x| sr_node(x)));
                    if !tpls.is_empty() {
                        top.children.push(folder("tpls", "Templates", tpls.clone()));
                    }
                }
                top.note = s.login_note();
                if !nets.is_empty() {
                    let kids = nets.iter().map(|n| Node::new(format!("net:{}:{}", id, n.rref), n.name.clone(), IconKind::Net, Kind::Net, Some(id), Some(n.rref.clone()))).collect();
                    top.children.push(folder("nets", "Virtual Networks", kids));
                }
                root.children.push(top);
            }
        }
        let f = self.search.trim().to_lowercase();
        if !f.is_empty() {
            prune(&mut root.children, &f);
        }
        root
    }

    // ------------------------------------------------------------------ actions

    fn request_action(&mut self, i: usize, sel: &Node) {
        let a = &ACTIONS[i];
        let Some((s, d, vm)) = self.vm_of(sel) else {
            return;
        };
        let busy = s.busy.contains_key(&vm.rref);
        if busy && !a.can_run(vm, d, true) {
            return;
        }
        if let Some(reason) = a.cant_run_reason(vm, d, busy) {
            self.dialog = Dialog::Message { title: a.label.into(), text: format!("Can't {} '{}'. {}", a.label.to_lowercase(), vm.name, reason) };
            return;
        }
        let (sid, vref) = (s.id, vm.rref.clone());
        if a.confirm {
            let mut q = format!("Are you sure you want to {} the VM '{}'?", a.label.to_lowercase(), vm.name);
            if a.is_force() {
                q.push_str("\n\nThis is like pulling the power plug: unsaved work inside the VM may be lost.");
            }
            self.dialog = Dialog::Confirm { action: i, sid, vm: vref, title: a.label.into(), text: q };
        } else {
            self.run_action(i, sid, vref);
        }
    }

    fn run_action(&mut self, i: usize, sid: u32, vref: String) {
        let a = &ACTIONS[i];
        let Some(s) = self.server(sid) else { return };
        let Some(vm) = s.data.as_ref().and_then(|d| d.vm(&vref)) else { return };
        let text = format!("{} VM '{}'", a.verb, vm.name);
        let (vm_name, server_name, conn) = (vm.name.clone(), s.name(), s.conn.clone());
        let log = self.add_log(sid, &server_name, Some(&vref), &vm_name, &text, "In progress");
        // (a plain Shut Down or Reboot is seen on the VM itself: Activities isn't opened for it;
        // the forced ones, Start and the rest open it)
        self.log[log].quiet = matches!(a.op, "clean_shutdown" | "clean_reboot");
        let prog = self.progress(log);
        if let Some(s) = self.server_mut(sid) {
            s.busy.insert(vref.clone(), (format!("{}…", a.verb), a.op));
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            crate::conn::watch(&prog);
            let r = conn.run_action(&vref, &ACTIONS[i]);
            let _ = tx.send(Msg::ActionDone { sid, vm: vref, log, err: r.err().map(|e| e.message()), label: ACTIONS[i].label, op: ACTIONS[i].op, text });
        });
    }

    fn apply(&mut self, intents: Vec<Intent>, sel: &Node, ctx: &egui::Context) {
        for it in intents {
            match it {
                Intent::Select(k) => self.select(k),
                Intent::Toggle(k) => {
                    if !self.expanded.remove(&k) {
                        self.expanded.insert(k);
                    }
                }
                Intent::Unfold(keys, open) => {
                    if open {
                        self.expanded.extend(keys);
                    } else {
                        // All servers stays open: what's at the top is still seen
                        for k in keys.iter().filter(|k| *k != "root") {
                            self.expanded.remove(k);
                        }
                    }
                }
                Intent::Action(i) => self.request_action(i, sel),
                Intent::AddServer => self.dialog = Dialog::AddServer { server: String::new(), user: "root".into(), password: String::new(), error: String::new(), remember: self.keychain != Some(false) },
                Intent::RescanSr(sid, sr) => self.sr_job(sid, sr, false, ctx),
                Intent::RepairSr(sid, sr) => self.ask_repair(sid, sr, ctx),
                Intent::AskReconnectSr(sid, sr) => {
                    if let Some(x) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.sr(&sr)) {
                        let mut d = ReconnectDialog::new(sid, sr.clone(), x.name.clone(), x.address());
                        // one under way: followed again
                        if let Some((_, live, asked)) = self.reconnects.get(&sr) {
                            d = d.following(live.clone(), asked.clone());
                        }
                        self.dialog = Dialog::Reconnect(Box::new(d));
                    }
                }
                Intent::SaveDescription(sid, sr, vdi, name, text) => self.save_description(sid, sr, vdi, name, text, ctx),
                Intent::Upload(sid, sr) => {
                    if let Some(x) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.sr(&sr)) {
                        let existing = x.files.iter().map(|f| f.name.clone()).collect();
                        self.dialog = Dialog::Upload(Box::new(UploadDialog::new(sid, sr, x.name.clone(), existing)));
                    }
                }
                Intent::NewVm(sid, iso) => {
                    let sid = sid.or(sel.sid).filter(|id| self.server(*id).map_or(false, |s| s.data.is_some()));
                    let sid = sid.or_else(|| self.servers.iter().find(|s| s.data.is_some()).map(|s| s.id));
                    if let Some(d) = sid.and_then(|id| self.server(id)).and_then(|s| s.data.as_ref()) {
                        self.dialog = Dialog::NewVm(Box::new(NewVmDialog::new(sid.unwrap_or_default(), d, iso.as_deref())));
                    }
                }
                Intent::AskDeleteIso(sid, sr, vdi) => {
                    let found = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.sr(&sr)).and_then(|x| x.files.iter().find(|f| f.vdi == vdi).map(|f| (x, f)));
                    if let Some((x, f)) = found {
                        let place = if x.location.is_empty() { String::new() } else { format!(" {}", x.location) };
                        let mut text = format!("Are you sure you want to delete '{}'?\n\nThe file ({}) is deleted from the share{}. This can't be undone.", f.name, fmt_bytes(f.size), place);
                        let parked: Vec<&str> = f.in_drives.iter().filter(|d| !d.1).map(|d| d.0.as_str()).collect();
                        if !parked.is_empty() {
                            let which = if parked.len() == 1 { "which is shut down" } else { "which are shut down" };
                            text.push_str(&format!("\n\nIt's in the DVD drive of {}, {}: the drive is left empty.", parked.join(", "), which));
                        }
                        self.dialog = Dialog::ConfirmDeleteIso { sid, sr, vdi, name: f.name.clone(), text };
                    }
                }
                Intent::MoveVm(sid, vm, to) => {
                    let Some(s) = self.server(sid) else { continue };
                    let busy = s.busy.contains_key(&vm) || self.vm_deleting.contains(&vm);
                    let Some(d) = s.data.as_ref() else { continue };
                    let Some(v) = d.vm(&vm) else { continue };
                    self.dialog = Dialog::MoveVm(Box::new(MoveDialog::new(sid, d, v, to.as_deref(), busy)));
                }
                Intent::MigrateVm(sid, m) => {
                    self.move_vm(sid, m, ctx);
                }
                Intent::MigrateVms(sid, host) => {
                    let Some(s) = self.server(sid) else { continue };
                    let Some(d) = s.data.as_ref() else { continue };
                    let busy = |vm: &str| s.busy.contains_key(vm) || self.vm_deleting.contains(vm);
                    self.dialog = Dialog::MoveMany(Box::new(MoveManyDialog::new(sid, d, &host, busy)));
                }
                Intent::MakeDefaultSr(sid, sr) => self.make_default(sid, sr, None, ctx),
                Intent::EnableHost(sid, host) => {
                    let Some((conn, server, name)) = self.server(sid).and_then(|s| Some((s.conn.clone(), s.name(), s.data.as_ref()?.host(&host)?.name.clone()))) else { continue };
                    if self.host_enabling.insert(host.clone()) {
                        let log = self.add_log(sid, &server, None, &name, &format!("Letting '{}' take VMs again", name), "In progress");
                        self.if_closed(log, format!("'{}' may stay not taking VMs (it was still starting): use Take VMs again later.", name));
                        let prog = self.progress(log);
                        let (tx, ctx) = (self.tx.clone(), ctx.clone());
                        std::thread::spawn(move || {
                            crate::conn::watch(&prog);
                            let result = conn.enable_host(&host);
                            let _ = tx.send(Msg::HostEnabled { sid, host, name, log, result });
                            ctx.request_repaint();
                        });
                    }
                }
                Intent::AskShutdownHost(sid, host, reboot) => {
                    if let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) {
                        if let Some(h) = d.host(&host) {
                            let (moving, stopping) = leaving(d, &host);
                            let (coordinator, alone) = (h.is_master && d.hosts.len() > 1, d.hosts.len() == 1);
                            self.dialog = Dialog::ConfirmHostShutdown { sid, host, name: h.name.clone(), moving, stopping, coordinator, alone, reboot };
                        }
                    }
                }
                Intent::PowerOn(sid, host) => self.power_on(sid, host, ctx),
                Intent::AskMaintenance(sid, host) => {
                    let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { continue };
                    let Some(h) = d.host(&host) else { continue };
                    let dialog = if h.in_maintenance() {
                        // what it moved off and still runs elsewhere, and what it shut down and is still off
                        let vm = |u: &String| d.vms.iter().find(|v| &v.uuid == u);
                        let moved = h.maint_moved.iter().filter_map(vm).filter(|v| v.power == PowerState::Running && v.host.as_deref() != Some(host.as_str())).map(|v| v.name.clone()).collect();
                        let stopped = h.maint_stopped.iter().filter_map(vm).filter(|v| v.power == PowerState::Halted).map(|v| v.name.clone()).collect();
                        Dialog::ExitMaintenance { sid, host: host.clone(), name: h.name.clone(), moved, stopped, back: true }
                    } else {
                        let (moving, stopping) = leaving(d, &host);
                        Dialog::ConfirmMaintenance { sid, host: host.clone(), name: h.name.clone(), moving, stopping, coordinator: h.is_master && d.hosts.len() > 1 }
                    };
                    self.dialog = dialog;
                }
                Intent::AskDeleteVm(sid, vm) => {
                    if self.server(sid).map_or(false, |s| s.busy.contains_key(&vm)) {
                        continue;
                    }
                    if let Some(v) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.vm(&vm)) {
                        let disks: Vec<VmDisk> = v.disks.iter().filter(|k| k.kind == "Disk").cloned().collect();
                        let running = v.power != PowerState::Halted;
                        self.dialog = Dialog::ConfirmDeleteVm { sid, vm, name: v.name.clone(), running, disks, snapshots: v.snapshots.len(), delete_disks: true };
                    }
                }
                Intent::TakeSnapshot(sid, vm) => {
                    if let Some(v) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.vm(&vm)) {
                        let name = fmt_date_time(unix_now(), local_offset(unix_now()));
                        let can_memory = v.can("checkpoint");
                        let memory_size = if v.mem_actual > 0 { v.mem_actual } else { v.mem_dyn_max };
                        self.dialog = Dialog::TakeSnapshot { sid, vm, vm_name: v.name.clone(), name, description: String::new(), memory: false, can_memory, memory_size, focus: true };
                    }
                }
                Intent::AskRevert(sid, snap) => {
                    if let Some((v, x)) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.vms.iter().find_map(|v| v.snapshot(&snap).map(|x| (v, x)))) {
                        let mut parts = vec!["What changed since then is lost.".to_string()];
                        if v.power != PowerState::Halted {
                            parts.push("It's on: it's turned off first, the hard way.".into());
                        }
                        parts.push(if x.memory {
                            "Then it resumes right where it was then, its programs still open.".into()
                        } else if x.was_running {
                            "Then it starts again, as it was running then.".into()
                        } else {
                            "It stays off, as it was then.".into()
                        });
                        self.dialog = Dialog::ConfirmRevert { sid, snap, vm_name: v.name.clone(), snap_name: x.name.clone(), text: parts.join(" "), first: true };
                    }
                }
                Intent::AskDeleteSnapshot(sid, snap) => {
                    if let Some((v, x)) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.vms.iter().find_map(|v| v.snapshot(&snap).map(|x| (v, x)))) {
                        self.dialog = Dialog::ConfirmDeleteSnapshot { sid, snap, vm_name: v.name.clone(), snap_name: x.name.clone(), memory: x.memory };
                    }
                }
                Intent::AskDeleteSnapshots(sid, snaps) => {
                    let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { continue };
                    let Some(v) = snaps.first().and_then(|r| d.vms.iter().find(|v| v.snapshot(r).is_some())) else { continue };
                    let them: Vec<&SnapshotInfo> = snaps.iter().filter_map(|r| v.snapshot(r)).collect();
                    let memory = them.iter().filter(|x| x.memory).count();
                    let snaps = them.iter().map(|x| (x.rref.clone(), x.name.clone())).collect();
                    self.dialog = Dialog::ConfirmDeleteSnapshots { sid, snaps, vm_name: v.name.clone(), memory };
                }
                Intent::SaveSnapshotDescription(sid, snap, text) => self.save_snapshot_description(sid, snap, text, ctx),
                i @ (Intent::MakeTemplate(..) | Intent::ConvertToTemplate(..)) => {
                    let (sid, source, convert) = match i {
                        Intent::ConvertToTemplate(sid, vm) => (sid, vm, true),
                        Intent::MakeTemplate(sid, source) => (sid, source, self.shot_show == "make-template-convert"),
                        _ => continue,
                    };
                    let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { continue };
                    let date = fmt_date_time(unix_now(), local_offset(unix_now()));
                    if let Some(v) = d.vm(&source) {
                        let (name, description) = (format!("{} template", v.name), format!("From '{}', {}", v.name, date));
                        self.dialog = Dialog::MakeTemplate { sid, vm: v.rref.clone(), source, from: format!("'{}'", v.name), name, description, power_cut: false, focus: true, pick: vec![], convert };
                    } else if let Some((v, x)) = d.vms.iter().find_map(|v| v.snapshot(&source).map(|x| (v, x))) {
                        let (name, description) = (format!("{} – {}", v.name, x.name), format!("From the snapshot '{}' of '{}'", x.name, v.name));
                        let from = format!("the snapshot '{}' of '{}'", x.name, v.name);
                        self.dialog = Dialog::MakeTemplate { sid, vm: v.rref.clone(), source, from, name, description, power_cut: x.was_running, focus: true, pick: vec![], convert: false };
                    }
                }
                Intent::CopyVm(sid, vm) => {
                    let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { continue };
                    let Some(v) = d.vm_or_template(&vm) else { continue };
                    let template = d.user_template(&vm).is_some();
                    // where its disks can go: where they are (an instant copy), or other storage for
                    // disks that the server holding them also sees (a full copy)
                    let disks: Vec<&crate::model::VmDisk> = v.disks.iter().filter(|k| k.kind == "Disk").collect();
                    let now: Option<&SrInfo> = disks.first().and_then(|k| d.sr(&k.sr));
                    let store = |x: &SrInfo, instant: bool| CopyStore {
                        rref: x.rref.clone(),
                        name: x.name.clone(),
                        instant,
                        thin: x.is_thin(),
                        free: (x.size - x.used).max(0),
                        // an instant copy's disks stay where each is; a full copy's all go there
                        need: disks.iter().filter(|k| !instant || k.sr == x.rref).map(|k| k.size).sum(),
                        written: if disks.iter().all(|k| k.used > 0) { disks.iter().filter(|k| !instant || k.sr == x.rref).map(|k| k.used).sum() } else { 0 },
                    };
                    let mut stores: Vec<CopyStore> = vec![];
                    if let Some(x) = now {
                        stores.push(store(x, true));
                    }
                    let mut others: Vec<&SrInfo> = d
                        .srs
                        .iter()
                        .filter(|x| !x.is_iso() && x.kind != "udev" && x.size > 0 && Some(x.rref.as_str()) != now.map(|n| n.rref.as_str()))
                        .filter(|x| match (now.and_then(|n| n.host.as_deref()), x.host.as_deref()) {
                            (Some(a), Some(b)) => a == b,
                            _ => true,
                        })
                        .collect();
                    others.sort_by_key(|x| (x.host.is_some(), -(x.size - x.used)));
                    stores.extend(others.iter().map(|x| store(x, false)));
                    let taken: Vec<String> = if template { &d.user_templates } else { &d.vms }.iter().map(|v| v.name.clone()).collect();
                    let name = unique_name(&format!("{} (copy)", v.name), &taken);
                    // (the copy-vm-thin screenshot: onto thin storage, the NFS share)
                    let store = if self.shot_show == "copy-vm-thin" { stores.iter().position(|s| !s.instant && s.thin).unwrap_or(0) } else { 0 };
                    self.dialog = Dialog::CopyVm { sid, vm, vm_name: v.name.clone(), name, stores, store, focus: true, template };
                }
                Intent::ExportVm(sid, obj) => self.ask_export(sid, obj),
                Intent::ExportSnapshots(sid, snaps) => self.ask_export_snapshots(sid, snaps),
                Intent::ShowLog(index) => self.dialog = Dialog::LogDetail { index, copied: None },
                Intent::EditVm(sid, vm, change) => self.edit_vm(sid, vm, change, ctx),
                Intent::AskWholeDisk(sid, vm, host, Some(vdi)) => self.dialog = Dialog::WholeDisk(Box::new(WholeDialog::give(sid, vm, host, vdi))),
                Intent::AskWholeDisk(sid, vm, host, None) => self.look_for_disks(sid, vm, host, ctx),
                Intent::AskEditVm(sid, vm, change, title, text) => self.dialog = Dialog::ConfirmEditVm { sid, vm, change, title, text },
                i @ (Intent::AskToolstack(..) | Intent::AskRenewCert(..) | Intent::BackupHost(..) | Intent::StatusReport(..) | Intent::ChangePassword(..)) => self.open_tool(i),
                Intent::NewVmFromSnapshot(sid, snap) => {
                    if let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) {
                        self.dialog = Dialog::NewVm(Box::new(NewVmDialog::new(sid, d, None).with_snapshot(d, &snap)));
                    }
                }
                Intent::InstantVm(sid, tpl) => {
                    // one VM a click: the template is busy till the last one's made and started
                    if self.server(sid).map_or(true, |s| s.busy.contains_key(&tpl)) {
                        continue;
                    }
                    let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { continue };
                    match NewVmDialog::instant(sid, d, &tpl) {
                        Ok(spec) => {
                            let Some(name) = self.create_vm(sid, spec, Arc::new(Trace::default()), ctx) else { continue };
                            self.making.insert((sid, name.clone()), Some(tpl.clone()));
                            if let Some(s) = self.server_mut(sid) {
                                s.busy.insert(tpl.clone(), (format!("Making VM '{}'…", name), "instant"));
                            }
                            // no dialog shows it going: Activities, at once
                            if let Some(&log) = self.jobs.get(&format!("newvm:{}:{}", sid, name)) {
                                self.log[log].at_once = true;
                            }
                        }
                        Err(why) => {
                            let name = d.user_template(&tpl).map(|t| t.name.clone()).unwrap_or_default();
                            self.dialog = Dialog::Message { title: "Instant VM".into(), text: format!("A VM can't be made from '{}' as it is.\n\n{}\n\nNew VM from Template… lets you choose its settings.", name, why) };
                        }
                    }
                }
                Intent::NewVmFromTemplate(sid, tpl) => {
                    if let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) {
                        self.dialog = Dialog::NewVm(Box::new(NewVmDialog::new(sid, d, None).with_template(&tpl)));
                    }
                }
                Intent::AskDeleteTemplate(sid, tpl) => {
                    if let Some(t) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.user_template(&tpl)) {
                        let disk = t.disks.iter().filter(|k| k.kind == "Disk").map(|k| k.size).sum();
                        self.dialog = Dialog::ConfirmDeleteTemplate { sid, tpl, name: t.name.clone(), disk };
                    }
                }
                Intent::DismissUpload(sr) => {
                    self.uploads.remove(&sr);
                }
                Intent::CancelUpload(sr) => {
                    if let Some(u) = self.uploads.get(&sr) {
                        u.t.cancel.store(true, Ordering::Relaxed);
                    }
                }
                // a VM's or a disk's file from another hypervisor: the VM Conversion page
                Intent::Dropped(paths) if paths.iter().any(|p| crate::convert::files::is_convertible(p)) => {
                    self.select("root".into());
                    self.tab = Tab::Convert;
                    self.convert_files(paths, ctx);
                }
                // a .xva dropped on the window: New VM, from that file
                Intent::Dropped(paths) if paths.iter().any(|p| p.extension().map_or(false, |e| e.eq_ignore_ascii_case("xva"))) => {
                    let p = paths.into_iter().find(|p| p.extension().map_or(false, |e| e.eq_ignore_ascii_case("xva")));
                    self.open_import(sel.sid, p);
                }
                Intent::Dropped(paths) => match self.drop_library(sel).map(|(sid, sr, _)| (sid, sr)) {
                    Some((sid, sr)) => {
                        let mut isos = paths.into_iter().filter(|p| p.extension().map_or(false, |e| e.eq_ignore_ascii_case("iso")));
                        match isos.next() {
                            Some(p) => self.start_upload(sid, sr, Source::File(p), None, ctx),
                            None => self.dialog = Dialog::Message { title: "Upload".into(), text: "Only .iso files can go in an ISO library.".into() },
                        }
                    }
                    None => self.dialog = Dialog::Message { title: "Upload".into(), text: "To upload a file, select an ISO library in the tree (or its card on the ISO Library page), then drop the file on the window.".into() },
                },
                Intent::AskForgetSr(sid, sr) => {
                    if let Some(x) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.sr(&sr)) {
                        let place = if x.location.is_empty() { String::new() } else { format!(" {}", x.location) };
                        let text = format!("Are you sure you want to disconnect the ISO library '{}'?\n\nThe pool stops using the share{}. The ISO files on it aren't deleted, and you can add it again with New ISO Library (on the ISO Library page).", x.name, place);
                        self.dialog = Dialog::ConfirmSr { sid, sr, text };
                    }
                }
                Intent::PoolUpdates(sid) => {
                    let pools: Vec<u32> = self.servers.iter().filter(|s| s.data.is_some()).map(|s| s.id).collect();
                    if let Some(sid) = sid.or(sel.sid).filter(|id| pools.contains(id)).or(pools.first().copied()) {
                        // an update that ended is behind it: the list again (a scheduled one's shown
                        // once first: it ran by itself)
                        if self.pool_runs.get(&sid).map_or(false, |r| r.ended().is_some()) && !self.unseen_runs.remove(&sid) {
                            self.pool_runs.remove(&sid);
                        }
                        self.dialog = Dialog::PoolUpdate(Box::new(PoolUpdateDialog::new(sid, self.schedule_of(sid))));
                    }
                }
                Intent::PoolUpgrade(sid) => {
                    let pools: Vec<u32> = self.servers.iter().filter(|s| s.data.is_some()).map(|s| s.id).collect();
                    if let Some(sid) = sid.or(sel.sid).filter(|id| pools.contains(id)).or(pools.first().copied()) {
                        self.open_upgrade(sid);
                    }
                }
                Intent::License(sid) => {
                    let pools: Vec<u32> = self.servers.iter().filter(|s| s.data.is_some()).map(|s| s.id).collect();
                    if let Some(sid) = sid.or(sel.sid).filter(|id| pools.contains(id)).or(pools.first().copied()) {
                        self.open_license(sid, ctx);
                    }
                }
                // the toolbar's ISO Library and VM Storage: All servers' page of them
                Intent::IsoLibrary => {
                    self.select("root".into());
                    self.tab = Tab::IsoLibrary;
                }
                Intent::VmStorage => {
                    self.select("root".into());
                    self.tab = Tab::VmStorage;
                }
                Intent::Templates => {
                    self.select("root".into());
                    self.tab = Tab::Templates;
                }
                Intent::Snapshots => {
                    self.select("root".into());
                    self.tab = Tab::AllSnapshots;
                }
                Intent::Advisor => {
                    self.select("root".into());
                    self.tab = Tab::Advisor;
                }
                Intent::AdvisorCheck(sid) => self.helper_ask(sid, "advice", ctx),
                Intent::HelperUpdate(sid) => self.helper_ask(sid, "update", ctx),
                Intent::AdvisorFix(sid, id, fix) => self.advisor_fix(sid, id, fix, ctx),
                Intent::AdvisorNote(sid, key, title, change) => self.advisor_note(sid, key, title, change, ctx),
                Intent::Convert => {
                    self.select("root".into());
                    if !matches!(self.tab, Tab::Convert | Tab::Conversions) {
                        self.tab = Tab::Convert;
                    }
                    self.convert_open(ctx);
                }
                Intent::OpenVmSnapshots(sid, vm) => {
                    self.select(format!("vm:{}:{}", sid, vm));
                    self.tab = Tab::Snapshots;
                }
                Intent::Schedules => {
                    self.select("root".into());
                    self.tab = Tab::AllSchedules;
                }
                Intent::NewSchedule(sid, vms) => {
                    let shift = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.schedule_shift());
                    self.dialog = Dialog::Schedule(Box::new(ScheduleDialog::new(sid, None, vms, shift)));
                }
                Intent::EditSchedule(sid, vmss) => {
                    if let Some((x, d)) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.schedules.iter().find(|x| x.rref == vmss).map(|x| (x, d))) {
                        self.dialog = Dialog::Schedule(Box::new(ScheduleDialog::new(sid, Some(x), vec![], d.schedule_shift())));
                    }
                }
                Intent::DeleteSchedule(sid, vmss) => self.delete_schedule(sid, vmss, ctx),
                Intent::EnableSchedule(sid, vmss, on) => self.enable_schedule(sid, vmss, on, ctx),
                Intent::RunSchedule(sid, vmss) => self.run_schedule(sid, vmss, ctx),
                Intent::PickSchedule(sid, vms) => {
                    let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { continue };
                    // the schedule they're all on, if they are
                    let on: Vec<Option<String>> = vms.iter().map(|r| d.vm(r).and_then(|v| v.schedule.clone())).collect();
                    let now = on.first().cloned().flatten().filter(|first| on.iter().all(|x| x.as_deref() == Some(first.as_str())));
                    self.dialog = Dialog::PickSchedule(Box::new(PickDialog::new(sid, vms, now)));
                }
                Intent::ChangeIp(sid, host, pif) => {
                    let d = self.server(sid).and_then(|s| s.data.as_ref());
                    if let Some((d, h, n)) = d.and_then(|d| d.host(&host).and_then(|h| h.nics.iter().find(|n| n.pif == pif).map(|n| (d, h, n)))) {
                        self.dialog = Dialog::Ip(Box::new(IpDialog::new(sid, d, h, n)));
                    }
                }
                Intent::Unschedule(sid, vm) => self.set_vm_schedule(sid, format!("off:{}:{}", sid, vm), vec![vm], None, ctx),
                Intent::TakeSnapshots(list) => {
                    let vms: Vec<(u32, String, String, bool)> = list
                        .iter()
                        .filter_map(|(sid, vm)| {
                            let s = self.server(*sid)?;
                            let v = s.data.as_ref()?.vm(vm)?;
                            (v.can_snapshot() && !s.busy.contains_key(vm)).then(|| (*sid, vm.clone(), v.name.clone(), v.can("checkpoint")))
                        })
                        .collect();
                    if vms.is_empty() {
                        self.dialog = Dialog::Message { title: "Take Snapshot".into(), text: "None of them can have a snapshot taken now (busy, their server isn't there, or they have a server's whole disk).".into() };
                    } else {
                        let name = fmt_date_time(unix_now(), local_offset(unix_now()));
                        self.dialog = Dialog::TakeSnapshots { vms, name, description: String::new(), memory: false, focus: true };
                    }
                }
                Intent::Networks => {
                    self.select("root".into());
                    self.tab = Tab::Networks;
                }
                Intent::Alerts => {
                    self.select("root".into());
                    self.tab = Tab::Alerts;
                }
                Intent::DismissAlerts(list) => self.dismiss_alerts(list, ctx),
                Intent::AlertRules(sid, cls, obj, name, watched) => self.open_alert_rules(sid, cls, obj, name, watched, ctx),
                Intent::NewTemplate => {
                    // every VM of every pool, the ones that can't be made a template now saying why
                    let mut pick: Vec<TemplateSource> = vec![];
                    let pools = self.servers.iter().filter(|s| s.data.is_some()).count();
                    for s in &self.servers {
                        let Some(d) = s.data.as_ref() else { continue };
                        for v in &d.vms {
                            let why = if let Some(b) = s.busy.get(&v.rref) {
                                Some((format!("'{}' is busy.", v.name), format!("It's {}: wait till that's done.", b.0.trim_end_matches('…').to_lowercase())))
                            } else if v.whole_disk().is_some() {
                                Some((format!("'{}' can't be a template.", v.name), format!("{}.", WHOLE_DISK_TIP)))
                            } else if v.power != PowerState::Halted {
                                Some((
                                    format!("'{}' is {}.", v.name, v.power.label().to_lowercase()),
                                    format!("A template is made from a shut-down VM: shut '{}' down first, or make the template from one of its snapshots (on its Snapshots tab).", v.name),
                                ))
                            } else {
                                None
                            };
                            let state = if v.power == PowerState::Halted { String::new() } else { format!("  ({})", v.power.label().to_lowercase()) };
                            let label = if pools > 1 { format!("{}  ·  {}{}", v.name, s.name(), state) } else { format!("{}{}", v.name, state) };
                            pick.push(TemplateSource { sid: s.id, vm: v.rref.clone(), name: v.name.clone(), label, why });
                        }
                    }
                    pick.sort_by_key(|p| (p.why.is_some(), p.label.to_lowercase()));
                    // the selected VM first, if it's one; else the first that can be
                    let first = sel.rref.as_ref().filter(|_| sel.kind == Kind::Vm).and_then(|r| pick.iter().position(|p| &p.vm == r)).unwrap_or(0);
                    if let Some(p) = pick.get(first) {
                        let date = fmt_date_time(unix_now(), local_offset(unix_now()));
                        let (sid, vm, name, description) = (p.sid, p.vm.clone(), format!("{} template", p.name), format!("From '{}', {}", p.name, date));
                        let from = format!("'{}'", p.name);
                        self.dialog = Dialog::MakeTemplate { sid, vm: vm.clone(), source: vm, from, name, description, power_cut: false, focus: true, pick, convert: false };
                    } else {
                        self.dialog = Dialog::Message { title: "New Template".into(), text: "There's no VM to make a template from yet.".into() };
                    }
                }
                Intent::AskDeleteNetwork(sid, net) => {
                    let Some(n) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.net(&net)) else { continue };
                    // what changes, what doesn't, and how to have it back (it's only offered while no
                    // VM's or template's card is on it)
                    let text = if n.vlan >= 0 {
                        format!(
                            "The pool stops using VLAN {vlan} on {card}, on every server.\n\n\
                             No VM or template has a card on it, so nothing loses its connection; {card} and its other networks go on as they are. Your switch isn't changed: VLAN {vlan} stays set up there.\n\n\
                             To have it back, make it again with New Network (VLAN {vlan} on {card}).",
                            vlan = n.vlan,
                            card = n.device
                        )
                    } else {
                        "No VM or template has a card on it, so nothing loses its connection. It's private (no card): nothing outside the servers is involved.\n\nTo have it back, make it again with New Network.".to_string()
                    };
                    self.dialog = Dialog::ConfirmDeleteNetwork { sid, net, name: n.name.clone(), text };
                }
                Intent::NewNetwork => {
                    let pools: Vec<(u32, String)> = self.servers.iter().filter(|s| s.data.is_some()).map(|s| (s.id, s.name())).collect();
                    let sid = sel.sid.filter(|id| pools.iter().any(|p| p.0 == *id)).or(pools.first().map(|p| p.0));
                    if let Some(sid) = sid {
                        let cards = self.network_cards();
                        self.dialog = Dialog::NewNetwork(Box::new(NetworkDialog::new(sid, pools, cards)));
                    }
                }
                Intent::EditNetwork(sid, net) => {
                    let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) else { continue };
                    let Some(n) = d.net(&net).cloned() else { continue };
                    // the running VMs with a card on it
                    let running: Vec<String> = d.vms.iter().filter(|v| matches!(v.power, PowerState::Running | PowerState::Paused) && v.nics.iter().any(|c| c.net == net)).map(|v| v.name.clone()).collect();
                    let pools: Vec<(u32, String)> = self.servers.iter().filter(|s| s.data.is_some()).map(|s| (s.id, s.name())).collect();
                    self.dialog = Dialog::NewNetwork(Box::new(NetworkDialog::edit(sid, pools, self.network_cards(), Editing { was: n, running })));
                }
                Intent::NewIsoLibrary => {
                    let pools: Vec<(u32, String)> = self.servers.iter().filter(|s| s.data.is_some()).map(|s| (s.id, s.name())).collect();
                    let sid = sel.sid.filter(|id| pools.iter().any(|p| p.0 == *id)).or(pools.first().map(|p| p.0));
                    if let Some(sid) = sid {
                        self.dialog = Dialog::Iso(Box::new(IsoDialog::new(sid, pools)));
                    }
                }
                Intent::NewStorage => {
                    // each pool, and whether its default storage is shared already
                    let pools: Vec<(u32, String, bool)> = self
                        .servers
                        .iter()
                        .filter_map(|s| s.data.as_ref().map(|d| (s.id, s.name(), d.default_sr.as_deref().and_then(|r| d.sr(r)).map_or(false, |x| x.shared))))
                        .collect();
                    let sid = sel.sid.filter(|id| pools.iter().any(|p| p.0 == *id)).or(pools.first().map(|p| p.0));
                    if let Some(sid) = sid {
                        self.dialog = Dialog::NewStorage(Box::new(StorageDialog::new(sid, pools)));
                    }
                }
                Intent::ForgetPassword(sid) => {
                    if let Some(s) = self.server(sid) {
                        let (h, u) = (s.conn.hostname(), s.conn.username());
                        self.keep_password(&h, &u, None);
                    }
                }
                Intent::Demo => self.connect_demo(),
                Intent::Remove(sid) => {
                    if let Some(s) = self.server(sid).filter(|s| !s.conn.is_demo()) {
                        session_remove(&s.conn.hostname(), &s.conn.username());
                    }
                    self.remove_server(sid, true);
                }
                Intent::Reconnect(sid) => {
                    if let Some(s) = self.server(sid) {
                        let (h, u) = (s.conn.hostname(), s.conn.username());
                        self.remove_server(sid, false);
                        let password = self.saved.get(&(h.clone(), u.clone())).cloned().unwrap_or_default();
                        self.dialog = Dialog::AddServer { server: h, user: u, password, error: String::new(), remember: self.keychain != Some(false) };
                    }
                }
                Intent::Refresh(only) => {
                    let ids: Vec<(u32, String)> = self.servers.iter().filter(|s| only.map_or(true, |o| o == s.id)).map(|s| (s.id, s.name())).collect();
                    for (id, name) in ids {
                        // said under Activities: how it went, servers not answering included
                        if !self.jobs.contains_key(&format!("refresh:{}", id)) {
                            self.job(format!("refresh:{}", id), id, &name, None, &name, &format!("Refreshing {}", name));
                        }
                        if let Some(s) = self.server_mut(id) {
                            s.next_refresh = Instant::now();
                            if s.state == ConnState::Disconnected {
                                s.state = ConnState::Connecting;
                            }
                        }
                    }
                }
                Intent::View(objects) => self.objects_view = objects,
                Intent::Tab(t) => {
                    if t == Tab::Console && self.tab != Tab::Console {
                        self.before_console = self.tab;
                    }
                    self.tab = t;
                }
                Intent::Section(name) => {
                    if !self.closed_sections.remove(&name) {
                        self.closed_sections.insert(name);
                    }
                }
                Intent::Settings => self.dialog = Dialog::Settings { startup: load_session() },
                Intent::Sidebar(open) => {
                    self.sidebar_open = open;
                    self.save_settings();
                }
                Intent::SearchFromRail => {
                    self.sidebar_open = true;
                    self.focus_search = true;
                    self.save_settings();
                }
                Intent::About => {
                    self.dialog = Dialog::Message {
                        title: "About".into(),
                        text: format!("Simple VM Manager {}\n\n{}", env!("CARGO_PKG_VERSION"), "A simpler console for virtualization servers: add servers, browse their pools, servers, virtual machines, storage and networks, and start, stop, restart, suspend or resume virtual machines.\n\nRuns on Windows, Linux and macOS, in a light or dark theme. It talks to servers over HTTPS (port 443) and accepts their certificates without asking."),
                    }
                }
            }
        }
    }

    /// The first section starts open and the others closed, as in the original; clicks are remembered.
    /// Every section starts open; the ones folded are remembered.
    fn section_open(&self, name: &str) -> bool {
        !self.closed_sections.contains(name)
    }

    // ------------------------------------------------------------------ drawing

    /// `open_activities`: Activities opens by itself, for the log's lines from there on (see
    /// `activities_due`).
    fn toolbar(&self, ui: &mut Ui, sel: &Node, open_activities: Option<usize>, out: &mut Vec<Intent>) {
        let pal = self.pal;
        // (A VM's power actions are next to its tabs: see tab_actions; the theme is in Settings.)
        // When the window is too narrow for every label, the app's name in the corner goes first;
        // then buttons show only their icons (the label becomes a tooltip): Advisor first (rank
        // 1), then New VM, ISO Library, VM Storage and the rest (rank 2), then Connect too.
        let fits = |level: u8, name: bool| {
            let w = |l: &str, rank: u8| if level >= rank { 32.0 } else { tool_width(ui, l) } + 2.0;
            let buttons: f32 = w("Connect", 3) + w("New VM", 2) + w("Convert", 2) + w("ISO Library", 2) + w("VM Storage", 2) + w("Templates", 2) + w("Snapshots", 2) + w("Networks", 2) + w("Updates", 2) + w("Advisor", 1) + w("Alerts", 2);
            36.0 + 40.0 + 10.0 + 16.0 + buttons + if name { 160.0 } else { 0.0 } <= ui.available_width() // 160: the app's name
        };
        let (level, with_name) = [(0, true), (0, false), (1, false), (2, true), (2, false), (3, true)].into_iter().find(|&(l, n)| fits(l, n)).unwrap_or((3, false));
        let compact = |rank: u8| level >= rank;
        // the All servers page shown, its button pressed
        // (the Snapshots page's two tabs, one button)
        let page = (sel.kind == Kind::Root && self.tab.on_toolbar()).then_some(match self.tab {
            Tab::AllSchedules => Tab::AllSnapshots,
            Tab::Conversions => Tab::Convert,
            // (History, the bell's page's second tab)
            Tab::Logs => Tab::Alerts,
            t => t,
        });
        let on = |t: Tab| page == Some(t);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if icon_button(ui, "settings", &pal, true, false).on_hover_text("Settings").clicked() {
                out.push(Intent::Settings);
            }
            self.activities_button(ui, open_activities, out);
            // Settings and Activities, then the buttons that make things
            ui.add_space(2.0);
            vsep(ui, &pal);
            ui.add_space(2.0);
            if tool_button(ui, "connect", "Connect", true, false, compact(3), &pal).clicked() {
                out.push(Intent::AddServer);
            }
            let has_pool = self.servers.iter().any(|s| s.data.is_some());
            if tool_button(ui, "newvm", "New VM", has_pool, false, compact(2), &pal).on_hover_text("Create a virtual machine that installs from an ISO file").clicked() {
                out.push(Intent::NewVm(sel.sid, None));
            }
            if tool_button(ui, "convert", "Convert", true, on(Tab::Convert), compact(2), &pal).on_hover_text("Bring VMs over from VMware, Proxmox, or disk files (.ova, .vmdk, .vhdx, .qcow2…)").clicked() {
                out.push(Intent::Convert);
            }
            if tool_button(ui, "iso", "ISO Library", has_pool, on(Tab::IsoLibrary), compact(2), &pal).on_hover_text("Your installation discs (.iso files) in every library, and adding a library").clicked() {
                out.push(Intent::IsoLibrary);
            }
            if tool_button(ui, "storage", "VM Storage", has_pool, on(Tab::VmStorage), compact(2), &pal).on_hover_text("Where your VMs' disks are, and adding shared storage for them").clicked() {
                out.push(Intent::VmStorage);
            }
            if tool_button(ui, "templates", "Templates", has_pool, on(Tab::Templates), compact(2), &pal).on_hover_text("Your templates, and making one from a VM").clicked() {
                out.push(Intent::Templates);
            }
            if tool_button(ui, "snapshots", "Snapshots", has_pool, on(Tab::AllSnapshots), compact(2), &pal).on_hover_text("Every VM's snapshots, and the schedules that take them").clicked() {
                out.push(Intent::Snapshots);
            }
            if tool_button(ui, "networks", "Networks", has_pool, on(Tab::Networks), compact(2), &pal).on_hover_text("Your VMs' networks, and adding one").clicked() {
                out.push(Intent::Networks);
            }
            // a pool's updates: a red dot when one has security updates waiting, a yellow one (the
            // network tiles' "out") when one has others, or a server to restart for them
            let worst = self.servers.iter().filter_map(|s| self.pool_update_status(s.id)).map(|st| st.1).filter(|st| matches!(st, Standing::Pending | Standing::Bad)).max();
            let resp = tool_button(ui, "updates", "Updates", has_pool, false, compact(2), &pal);
            if let Some(st) = worst {
                ui.painter().circle_filled(resp.rect.min + vec2(24.0, 6.0), 4.0, if st == Standing::Bad { pal.red } else { pal.orange });
            }
            let tip = match worst {
                Some(Standing::Bad) => "Install your pools' updates: one has security updates waiting",
                Some(_) => "Install your pools' updates: one has updates waiting",
                None => "Install your pools' updates",
            };
            if resp.on_hover_text(tip).clicked() {
                out.push(Intent::PoolUpdates(sel.sid));
            }
            // the Advisor: a dot as the updates' (red: something to fix; yellow: to look at), from
            // each pool's Helper VM
            let worst = self.helper.values().filter_map(|v| v.advice.as_ref()).map(|a| a.counts()).fold((0, 0), |w, c| (w.0 + c.0, w.1 + c.1));
            let resp = tool_button(ui, "advisor", "Advisor", has_pool, on(Tab::Advisor), compact(1), &pal);
            if worst != (0, 0) {
                ui.painter().circle_filled(resp.rect.min + vec2(24.0, 6.0), 4.0, if worst.0 > 0 { pal.red } else { pal.orange });
            }
            let tip = match worst {
                (0, 0) => "Advisor: your pools checked against good practice, by their Helper VM".to_string(),
                (0, w) => format!("Advisor: {} thing{} to look at", w, if w == 1 { "" } else { "s" }),
                (b, _) => format!("Advisor: {} thing{} to fix", b, if b == 1 { "" } else { "s" }),
            };
            if resp.on_hover_text(tip).clicked() {
                out.push(Intent::Advisor);
            }
            // alerts: a bell, with how many need attention (red when one's critical)
            let need: Vec<Severity> = self.alert_rows().into_iter().map(|r| r.sev).filter(|s| s.needs_attention()).collect();
            let resp = tool_button(ui, "alerts", "Alerts", true, on(Tab::Alerts), compact(2), &pal);
            if !need.is_empty() {
                let text = if need.len() > 99 { "99+".to_string() } else { need.len().to_string() };
                let col = if need.contains(&Severity::Critical) { pal.red } else { pal.orange };
                let g = ui.painter().layout_no_wrap(text, FontId::new(10.0, FontFamily::Name("bold".into())), Color32::WHITE);
                let at = if compact(2) { resp.rect.center() + vec2(8.0, -8.0) } else { resp.rect.min + vec2(23.0, 8.0) };
                let pill = Rect::from_center_size(at, vec2((g.size().x + 8.0).max(15.0), 15.0));
                ui.painter().rect(pill, CornerRadius::same(8), col, Stroke::new(1.5_f32, pal.toolbar), egui::StrokeKind::Middle);
                ui.painter().galley(pill.center() - g.size() / 2.0, g, Color32::WHITE);
            }
            let tip = match need.len() {
                0 => "Alerts: nothing needs your attention".to_string(),
                1 => "Alerts: 1 needs your attention".to_string(),
                n => format!("Alerts: {} need your attention", n),
            };
            if resp.on_hover_text(tip).clicked() {
                out.push(Intent::Alerts);
            }
            // the app's name in the right corner (when there's room); a click shows About
            if !with_name {
                return;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                let font = FontId::new(15.5, FontFamily::Name("bold".into()));
                let text = egui::RichText::new("Simple VM Manager").font(font).color(pal.ink);
                let name = ui.add(egui::Label::new(text).sense(Sense::click())).on_hover_text("About Simple VM Manager").on_hover_cursor(egui::CursorIcon::PointingHand);
                if name.clicked() {
                    out.push(Intent::About);
                }
            });
        });
    }

    /// How many minutes server `h` has been restarting, when that's longer than a server usually
    /// takes (ten minutes).
    fn slow_restart(&self, h: &HostInfo) -> Option<i64> {
        let since = *self.host_rebooting.get(&h.rref)?;
        let minutes = (crate::pool_update::now() - since) / 60;
        (minutes >= 10).then_some(minutes)
    }

    /// What's wrong with a pool right now, for its Details (each what it's about, and what's
    /// wrong): the connection lost, servers off or not answering, storage not mounted where it
    /// should be, its license running out or run out, its servers on different versions.
    fn pool_issues(&self, s: &ServerEntry) -> Vec<(String, String)> {
        let mut out = vec![];
        let Some(d) = &s.data else { return out };
        // (a server restarting, as asked, isn't a problem; nor is the connection its coordinator's
        // restart takes with it)
        let restarting = |h: &HostInfo| self.host_rebooting.contains_key(&h.rref);
        if s.state == ConnState::Reconnecting && !d.hosts.iter().any(|h| h.is_master && restarting(h)) {
            out.push(("Connection".to_string(), "Lost; reconnecting…".to_string()));
        }
        for h in &d.hosts {
            if let Some(m) = self.slow_restart(h) {
                out.push((h.name.clone(), format!("Taking long to restart: {} minutes since it was told to (look at its screen)", m)));
            }
        }
        for h in d.hosts.iter().filter(|h| h.is_up() && !h.enabled && !h.in_maintenance() && !restarting(h) && !self.host_busy.contains(&h.rref) && !self.host_maint.contains_key(&h.rref)) {
            out.push((h.name.clone(), "Is on but isn't taking new VMs (its Overview has Take VMs again)".to_string()));
        }
        for h in d.hosts.iter().filter(|h| !h.is_up() && !restarting(h) && !self.host_waking.contains_key(&h.rref)) {
            let unknown = d.vms.iter().filter(|v| d.host_down_for(v).map_or(false, |x| x.rref == h.rref)).count();
            let what = if h.live { "Isn't answering" } else { "Is off" };
            let more = match unknown {
                0 => String::new(),
                1 => ": 1 VM's state is unknown".to_string(),
                n => format!(": {} VMs' state is unknown", n),
            };
            out.push((h.name.clone(), format!("{}{}", what, more)));
        }
        for x in &d.srs {
            if let Some(t) = d.sr_trouble(x) {
                out.push((x.name.clone(), if t.nowhere { "Isn't mounted".to_string() } else { "Isn't mounted on every server".to_string() }));
            } else if let Some((what, began)) = x.stuck(unix_now()) {
                out.push((x.name.clone(), format!("Isn't answering: {} has waited for it for {} minutes (its page has Reconnect)", what, (unix_now() - began) / 60)));
            }
        }
        // settings pointing to storage that's gone: the pool's together when they're the same
        let mut seen: Vec<String> = vec![];
        for (what, r) in d.gone_storage() {
            let pools = what.starts_with("The pool's");
            if pools && seen.contains(&r) {
                continue;
            }
            seen.push(r);
            let what = if pools && what.contains("default") { "Default storage".to_string() } else { what };
            out.push((what, "No longer exists: use Make Default on another storage".to_string()));
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|t| t.as_secs() as i64).unwrap_or(0);
        if let Some((text, standing)) = d.license(now) {
            let trial = d.hosts.iter().any(|h| ["trial", "free"].iter().any(|w| h.edition.to_lowercase().contains(w)));
            if standing == Standing::Bad || (standing == Standing::Watch && !trial) {
                out.push(("License".to_string(), text));
            }
        }
        let versions = d.versions();
        if versions.len() > 1 {
            out.push(("Version".to_string(), format!("Its servers are on different versions: {}", versions.join(", "))));
        }
        out
    }

    /// What's wrong right now, for Activities: connections lost, servers off or not answering
    /// (with the VMs whose state that makes unknown), storage that isn't mounted where it should
    /// be. Each with the tree item it's about, and a softer second line.
    fn problems(&self) -> Vec<(String, String, String)> {
        let mut out = vec![];
        for s in &self.servers {
            let Some(d) = &s.data else {
                if s.state == ConnState::Disconnected {
                    out.push((format!("srv:{}", s.id), format!("Not connected to {}", s.conn.hostname()), s.error.clone().unwrap_or_default()));
                }
                continue;
            };
            // a restart that's taking long
            for h in &d.hosts {
                if let Some(m) = self.slow_restart(h) {
                    out.push((format!("host:{}:{}", s.id, h.rref), format!("{} is taking long to restart", h.name), format!("{} minutes since it was told to; look at its screen", m)));
                }
            }
            // (a server restarting, as asked, isn't a problem; nor the connection its coordinator's
            // restart takes with it)
            let restarting = |h: &HostInfo| self.host_rebooting.contains_key(&h.rref);
            if s.state == ConnState::Reconnecting && !d.hosts.iter().any(|h| h.is_master && restarting(h)) {
                out.push((format!("srv:{}", s.id), format!("Lost the connection to {}", s.name()), "Reconnecting…".into()));
            }
            for h in d.hosts.iter().filter(|h| !h.is_up() && !restarting(h) && !self.host_waking.contains_key(&h.rref)) {
                let what = if h.live { "isn't answering" } else { "is off" };
                let vms: Vec<&str> = d.vms.iter().filter(|v| d.host_down_for(v).map_or(false, |x| x.rref == h.rref)).map(|v| v.name.as_str()).collect();
                let detail = match vms.len() {
                    0 => String::new(),
                    1 => format!("{}'s state is unknown", vms[0]),
                    _ => format!("{} VMs' state is unknown: {}", vms.len(), vms.join(", ")),
                };
                out.push((format!("host:{}:{}", s.id, h.rref), format!("{} {}", h.name, what), detail));
            }
            // storage past the "fuller than" limit set on it, when the pool can't watch that itself
            // (nor its Helper VM, while it's looking: it raises it as the pool's)
            let now = unix_now();
            let helper_watches = self.helper.get(&s.id).and_then(|v| v.status()).is_some_and(|st| st.fresh(now));
            for x in d.srs.iter().filter(|x| !x.stats && x.size > 0 && !helper_watches) {
                let Some((limit, _)) = x.fill_limit else { continue };
                let full = x.used as f64 / x.size as f64;
                if full > limit {
                    let name = match x.host.as_deref().and_then(|h| d.host(h)) {
                        Some(h) => format!("{} on {}", x.name, h.name),
                        None => x.name.clone(),
                    };
                    let detail = format!("Your limit: {}%. The pool can't watch how full this kind of storage is, so this app does, while it's open", typed_pct(limit));
                    out.push((format!("sr:{}:{}", s.id, x.rref), format!("{} is {}% full", name, (full * 100.0).round()), detail));
                }
            }
            for x in &d.srs {
                if let Some(t) = d.sr_trouble(x) {
                    let detail = if t.detached { "The pool has no settings for it: Repair asks where it is".to_string() } else { "Repair, on its page, mounts it again".to_string() };
                    out.push((format!("sr:{}:{}", s.id, x.rref), format!("{} isn't mounted{}", x.name, if t.nowhere { "" } else { " everywhere" }), detail));
                } else if let Some((what, began)) = x.stuck(now) {
                    let detail = format!("{}{} has waited for it for {} minutes, as when its server's address changed. Reconnect, on its page, mounts it again", what[..1].to_uppercase(), &what[1..], (now - began) / 60);
                    out.push((format!("sr:{}:{}", s.id, x.rref), format!("{} isn't answering", x.name), detail));
                }
            }
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|t| t.as_secs() as i64).unwrap_or(0);
            match d.license(now) {
                Some((text, Standing::Bad)) => out.push((format!("srv:{}", s.id), format!("{}'s license ran out", s.name()), text)),
                Some((text, Standing::Watch)) if d.license(now + 30 * 86_400).map_or(false, |l| l.1 == Standing::Bad) => out.push((format!("srv:{}", s.id), format!("{}'s license runs out soon", s.name()), text)),
                _ => {}
            }
        }
        out
    }

    /// Activities, by the gear: what's under way (a ring turning, with how many), each with its
    /// server, how long it's been, how far it is when the server says, and a warning while the
    /// server doesn't answer; then the last few that ended, and a way to the whole log. `open`:
    /// it opens by itself, as a click on it would (something the user started is under way, logged
    /// from that line on), and shuts by itself once that's ended (see `AutoShut`).
    fn activities_button(&self, ui: &mut Ui, open: Option<usize>, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let running: Vec<usize> = (0..self.log.len()).filter(|&i| self.log[i].status == "In progress" && self.log[i].activity).collect();
        let ended: Vec<usize> = (0..self.log.len()).rev().filter(|&i| self.log[i].status != "In progress" && self.log[i].activity).take(5).collect();
        let slot = ui.painter().add(egui::Shape::Noop);
        let inner = |ui: &mut Ui, out: &mut Vec<Intent>| {
            ui.set_min_width(440.0);
            ui.set_max_width(440.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(egui::RichText::new("Activities").font(FontId::new(13.5, FontFamily::Name("bold".into()))).color(pal.ink));
            ui.add_space(2.0);
            // an entry, clickable for its details: its mark, its text (two lines at most), then
            // its server, how long, how far, and a warning while the server doesn't answer
            let entry = |ui: &mut Ui, i: usize, out: &mut Vec<Intent>| {
                let e = &self.log[i];
                let running = e.status == "In progress";
                let p = e.progress.as_ref();
                // an upload's own progress (how much of how much, and how fast), else the server
                // task's (with the bytes it copies, when known)
                let upload = self.uploads.values().find(|u| u.log == i && u.active()).and_then(|u| {
                    let (sent, total) = (u.t.sent.load(Ordering::Relaxed) as i64, u.t.total.load(Ordering::Relaxed) as i64);
                    let secs = u.started.elapsed().as_secs_f64();
                    (total > 0).then(|| (sent, total, (secs >= 2.0 && sent > 0).then(|| sent as f64 / secs)))
                });
                // an export's or import's bytes: of how much for an import; an export's size isn't
                // known till it ends, so its bar is the server's own progress
                let stream = self.streams.get(&i).map(|(t, since, _)| {
                    let (sent, total) = (t.sent.load(Ordering::Relaxed) as i64, t.total.load(Ordering::Relaxed) as i64);
                    let secs = since.elapsed().as_secs_f64();
                    (t.fraction(), sent, total, (secs >= 2.0 && sent > 0).then(|| sent as f64 / secs))
                });
                let upload = upload.or_else(|| stream.filter(|s| s.2 > 0).map(|(_, sent, total, rate)| (sent, total, rate)));
                let fraction = upload.map(|(sent, total, _)| sent as f32 / total as f32).or_else(|| stream.and_then(|s| s.0));
                let fraction = if running { fraction.or_else(|| p.and_then(|p| p.fraction())) } else { None };
                let saved = stream.filter(|s| s.2 == 0 && s.1 > 0 && running).map(|s| (s.1, s.3));
                let copied = if running { upload.map(|(s, t, _)| (s, t)).or_else(|| p.and_then(|p| p.copied())) } else { None };
                let rate = if running { upload.and_then(|u| u.2).or_else(|| p.and_then(|p| p.rate())) } else { None };
                let w = ui.available_width();
                // an ended one's time at the right, on its first line
                let time = (!running).then(|| ui.painter().layout_no_wrap(e.time.clone(), FontId::proportional(12.5), pal.ink_faint));
                let time_w = time.as_ref().map_or(0.0, |t| t.size().x + 12.0);
                let ink = if running || e.status == "Failed" { pal.ink } else { pal.ink_soft };
                let mut job = egui::text::LayoutJob::simple(e.text.clone(), FontId::proportional(13.0), ink, w - 30.0 - time_w);
                job.wrap.max_rows = 2;
                job.wrap.overflow_character = Some('…');
                let g = ui.painter().layout_job(job);
                let mut detail = vec![];
                if running {
                    detail.push(e.server.clone());
                    detail.push(fmt_took(e.started.elapsed()));
                    if let Some(f) = fraction {
                        detail.push(format!("{}%", (f * 100.0).round()));
                    }
                    if let Some((done, total)) = copied {
                        detail.push(format!("{} of {}", fmt_bytes(done), fmt_bytes(total)));
                    }
                    if let Some((done, _)) = saved {
                        detail.push(format!("{} saved", fmt_bytes(done)));
                    }
                    if let Some(r) = rate.or_else(|| saved.and_then(|s| s.1)) {
                        detail.push(format!("{}/s", fmt_bytes(r as i64)));
                    }
                }
                let quiet = p.and_then(|p| p.silent_for()).filter(|d| running && d.as_secs() >= 5);
                // the text, its details under it, then the bar with room above and below
                let h = 4.0 + g.size().y + if running { 20.0 } else { 0.0 } + if fraction.is_some() { 10.0 } else { 0.0 } + 6.0;
                let (r, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
                if resp.hovered() {
                    ui.painter().rect_filled(r, CornerRadius::same(5), pal.hover);
                }
                let top = r.min + vec2(0.0, 4.0);
                let mark = Rect::from_min_size(top + vec2(4.0, 1.0), vec2(16.0, 16.0));
                if running {
                    paint_icon(ui.painter(), mark, IconKind::Busy(Tone::Accent), &pal, pal.surface);
                } else {
                    ui.painter().circle_filled(mark.center(), 3.5, status_color(&e.status, &pal));
                }
                let gh = g.size().y;
                let first = g.rows.first().map_or(gh, |r| r.rect().height());
                ui.painter().galley(top + vec2(26.0, 0.0), g, ink);
                if let Some(t) = time {
                    ui.painter().galley(pos2(r.max.x - 6.0 - t.size().x, top.y + (first - t.size().y) / 2.0), t, pal.ink_faint);
                }
                let mut y = top.y + gh + 3.0;
                if running {
                    let d = ui.painter().text(pos2(top.x + 26.0, y), Align2::LEFT_TOP, detail.join("  ·  "), FontId::proportional(12.0), pal.ink_soft);
                    if let Some(q) = quiet {
                        let left = LOST_AFTER.saturating_sub(q).as_secs();
                        ui.painter().text(pos2(d.max.x + 10.0, y), Align2::LEFT_TOP, format!("no answer for {} s, gives up in {} s", q.as_secs(), left), FontId::proportional(12.0), pal.orange);
                    }
                    y += 23.0;
                }
                if let Some(f) = fraction {
                    let bar = Rect::from_min_size(pos2(top.x + 26.0, y), vec2(w - 34.0, 4.0));
                    ui.painter().rect_filled(bar, CornerRadius::same(2), pal.border);
                    ui.painter().rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * f.clamp(0.0, 1.0), 4.0)), CornerRadius::same(2), pal.accent);
                }
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Show what happened, and what the server said").clicked() {
                    out.push(Intent::ShowLog(i));
                    crate::menus::close(ui);
                }
            };
            // always two parts: what's under way (or that nothing is), then what ended
            let none = |ui: &mut Ui, text: &str| {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.add_space(26.0);
                    ui.label(egui::RichText::new(text).size(13.0).color(pal.ink_soft));
                });
                ui.add_space(4.0);
            };
            ui.label(egui::RichText::new("Under way").size(12.0).color(pal.ink_faint));
            if running.is_empty() {
                none(ui, "Nothing under way right now.");
            }
            for &i in &running {
                entry(ui, i, out);
                crate::shown::repaint_after(ui.ctx(), Duration::from_millis(500));
            }
            ui.add_space(4.0);
            ui.separator();
            ui.label(egui::RichText::new("Ended").size(12.0).color(pal.ink_faint));
            if ended.is_empty() {
                none(ui, "Nothing has ended yet.");
            }
            for &i in &ended {
                entry(ui, i, out);
            }
            ui.add_space(4.0);
            ui.separator();
            if ui.add(egui::Label::new(egui::RichText::new("All of it in History").size(12.5).color(pal.accent)).sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                out.push(Intent::Select("root".into()));
                out.push(Intent::Tab(Tab::Logs));
                crate::menus::close(ui);
            }
        };
        // with room around it
        let body = |ui: &mut Ui, out: &mut Vec<Intent>| {
            egui::Frame::NONE.inner_margin(egui::Margin::symmetric(6, 4)).show(ui, |ui| inner(ui, out));
        };
        // (where it's shown, when it is: for the mouse on it)
        let (button, shown) = crate::menus::menu(ui, Some(activities_id()), egui::Button::new("").frame(false).min_size(vec2(32.0, 30.0)), |ui| {
            body(ui, out);
            ui.min_rect()
        });
        let r = button.rect;
        let ctx = ui.ctx().clone();
        let auto = egui::Id::new("activities-auto-shut");
        match (shown, ctx.data(|d| d.get_temp::<AutoShut>(auto))) {
            // shut (a click elsewhere, Esc, its button): nothing left to shut by itself
            (None, Some(_)) => ctx.data_mut(|d| d.remove::<AutoShut>(auto)),
            // a dialog came meanwhile (Reconnect's, back by itself for a server to free): it
            // would only hide that
            (Some(_), Some(_)) if !matches!(self.dialog, Dialog::None) => {
                egui::Popup::close_id(&ctx, activities_id());
                ctx.data_mut(|d| d.remove::<AutoShut>(auto));
                ctx.request_repaint();
            }
            (Some(shown), Some(mut a)) => {
                let mine = || self.log.iter().skip(a.from).filter(|e| e.activity);
                let now = Instant::now();
                if mine().any(|e| e.status == "In progress") {
                    a.ended = None;
                    ctx.data_mut(|d| d.insert_temp(auto, a));
                } else if mine().any(|e| e.status == "Failed") {
                    // one failed: it stays, to be seen, till it's closed
                    ctx.data_mut(|d| d.remove::<AutoShut>(auto));
                } else {
                    // (the mouse on it holds it open; the wait starts again once it's off)
                    let over = ctx.pointer_hover_pos().is_some_and(|p| shown.expand(10.0).contains(p));
                    let ended = if over { now } else { a.ended.unwrap_or(now) };
                    if now.duration_since(ended) >= AUTO_SHUT {
                        egui::Popup::close_id(&ctx, activities_id());
                        ctx.data_mut(|d| d.remove::<AutoShut>(auto));
                        ctx.request_repaint();
                    } else {
                        a.ended = Some(ended);
                        ctx.data_mut(|d| d.insert_temp(auto, a));
                        crate::shown::repaint_after(&ctx, AUTO_SHUT - now.duration_since(ended));
                    }
                }
            }
            _ => {}
        }
        if let Some(from) = open.filter(|_| shown.is_none()) {
            // opened as a click opens it, shown from the next frame on; a click elsewhere or Esc
            // closes it as usual
            egui::Popup::open_id(&ctx, activities_id());
            ctx.data_mut(|d| d.insert_temp(auto, AutoShut { from, ended: None }));
            ctx.request_repaint();
        }
        if button.hovered() || shown.is_some() {
            ui.painter().set(slot, egui::epaint::RectShape::filled(r, CornerRadius::same(6), pal.hover));
        }
        if self.shot_path.is_some() && matches!(self.shot_show.as_str(), "activities" | "activities-moving" | "exporting" | "importing" | "snapshots-exporting" | "snapshots-deleted") {
            // the check's screenshot shows it open
            egui::Area::new(egui::Id::new("activities-shot")).order(egui::Order::Foreground).fixed_pos(r.left_bottom() + vec2(0.0, 4.0)).show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| body(ui, &mut vec![]));
            });
        }
        let icon = Rect::from_center_size(r.center(), vec2(16.0, 16.0));
        if running.is_empty() {
            paint_glyph(ui.painter(), icon, "activity", pal.ink_soft);
        } else {
            paint_icon(ui.painter(), icon, IconKind::Busy(Tone::Accent), &pal, pal.toolbar);
            // how many, in a small badge
            let b = pos2(r.max.x - 7.0, r.min.y + 7.0);
            ui.painter().circle_filled(b, 6.5, pal.accent);
            ui.painter().text(b, Align2::CENTER_CENTER, running.len().to_string(), FontId::proportional(9.5), Color32::WHITE);
        }
        let tip = match running.len() {
            0 => "Activities".to_string(),
            1 => "Activities: 1 under way".to_string(),
            n => format!("Activities: {} under way", n),
        };
        button.on_hover_text(tip);
    }

    /// The unfolded sidebar: search box, the Infrastructure / Objects switch, and the resource tree.
    fn sidebar(&mut self, ui: &mut Ui, tree: &Node, out: &mut Vec<Intent>) {
        let pal = self.pal;
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::Frame::NONE.inner_margin(egui::Margin::symmetric(6, 6)).show(ui, |ui| {
            ui.horizontal(|ui| {
                let w = ui.available_width() - 30.0;
                egui::Frame::NONE
                    .fill(pal.input)
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(6, 3))
                    .edge(Stroke::new(1.0_f32, pal.border_strong))
                    .show(ui, |ui| {
                        ui.set_width(w - 14.0);
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(16.0, 18.0), Sense::hover());
                            paint_search(ui.painter(), r, pal.ink_soft);
                            let resp = ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search...").frame(false).desired_width(f32::INFINITY));
                            if self.focus_search {
                                resp.request_focus();
                                self.focus_search = false;
                            }
                        });
                    });
                if chevron_button(ui, &pal, true).on_hover_text("Fold the sidebar").clicked() {
                    out.push(Intent::Sidebar(false));
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                // Infrastructure | Objects: a two-part switch, the chosen half raised.
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width() - 32.0, 28.0), Sense::hover());
                ui.painter().rect_filled(r, CornerRadius::same(7), pal.rail);
                let half = r.width() / 2.0;
                for (i, (label, objects)) in [("Infrastructure", false), ("Objects", true)].into_iter().enumerate() {
                    let hr = Rect::from_min_size(pos2(r.min.x + i as f32 * half, r.min.y), vec2(half, r.height())).shrink(2.5);
                    let resp = ui.interact(hr, ui.id().with(("view", label)), Sense::click());
                    let on = self.objects_view == objects;
                    if on {
                        ui.painter().rect(hr, CornerRadius::same(5), pal.surface, Stroke::new(1.0_f32, pal.border), egui::StrokeKind::Middle);
                    }
                    let col = if on || resp.hovered() { pal.ink } else { pal.ink_soft };
                    ui.painter().text(hr.center(), Align2::CENTER_CENTER, label, FontId::proportional(12.5), col);
                    if resp.clicked() {
                        out.push(Intent::View(objects));
                    }
                }
                // Expand all while anything is closed, Collapse all once everything is open (not
                // while searching: everything found is shown open then)
                let searching = !self.search.trim().is_empty();
                let (closed, open) = self.unfold_state(tree);
                // (nothing in the tree at all: shown as Expand all, greyed)
                let more = !closed.is_empty() || open.is_empty();
                let enabled = !searching && !(closed.is_empty() && open.is_empty());
                let resp = unfold_button(ui, &pal, more, enabled);
                let resp = if searching {
                    resp.on_hover_text("While searching, everything found is shown open")
                } else {
                    resp.on_hover_text(if more { "Expand all" } else { "Collapse all" })
                };
                if enabled && resp.clicked() {
                    out.push(if more { Intent::Unfold(closed, true) } else { Intent::Unfold(open, false) });
                }
            });
        });
        let tree_h = ui.available_height().max(50.0);
        egui::ScrollArea::both().max_height(tree_h).min_scrolled_height(tree_h).auto_shrink([false; 2]).show(ui, |ui| {
            ui.add_space(2.0);
            self.tree_ui(ui, tree, 0, out);
        });
    }

    /// The folded sidebar: a narrow strip of icon buttons.
    fn rail(&self, ui: &mut Ui, out: &mut Vec<Intent>) {
        let pal = self.pal;
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.add_space(6.0);
            if icon_button(ui, "sidebar", &pal, true, false).on_hover_text("Show the sidebar").clicked() {
                out.push(Intent::Sidebar(true));
            }
            if rail_icon(ui, &pal, RailIcon::Search, false).on_hover_text("Search").clicked() {
                out.push(Intent::SearchFromRail);
            }
            ui.add_space(4.0);
            if rail_icon(ui, &pal, RailIcon::Icon(IconKind::Home), !self.objects_view).on_hover_text("Infrastructure").clicked() {
                out.push(Intent::View(false));
                out.push(Intent::Sidebar(true));
            }
            if rail_icon(ui, &pal, RailIcon::Icon(IconKind::Vm(PowerState::Running)), self.objects_view).on_hover_text("Objects").clicked() {
                out.push(Intent::View(true));
                out.push(Intent::Sidebar(true));
            }
            ui.add_space(4.0);
            if rail_icon(ui, &pal, RailIcon::Tool("connect"), false).on_hover_text("Connect").clicked() {
                out.push(Intent::AddServer);
            }
        });
    }

    /// Of the items of `tree` that can be opened: those closed now, and those open (but All
    /// servers, which Collapse all leaves open).
    fn unfold_state(&self, tree: &Node) -> (Vec<String>, Vec<String>) {
        let (closed, mut open): (Vec<String>, Vec<String>) = tree.branches().into_iter().partition(|k| !self.expanded.contains(k));
        open.retain(|k| k != "root");
        (closed, open)
    }

    fn tree_ui(&self, ui: &mut Ui, node: &Node, depth: usize, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let row_h = 22.0;
        // a VM can be dragged onto a server of its pool, to move it there
        let draggable = node.kind == Kind::Vm && node.sid.is_some() && node.rref.is_some();
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width().max(200.0), row_h), if draggable { Sense::click_and_drag() } else { Sense::click() });
        let p = ui.painter();
        let x0 = rect.min.x + 6.0 + depth as f32 * 16.0;
        let selected = node.key == self.selected;
        let has_kids = node.children.iter().any(|c| !c.hidden);
        let open = has_kids && (self.expanded.contains(&node.key) || !self.search.trim().is_empty());
        let font = FontId::proportional(13.0);
        let mut tw = p.layout_no_wrap(node.text.clone(), font.clone(), pal.ink).size().x;
        let note_x = tw + 8.0;
        if !node.note.is_empty() {
            tw += 8.0 + p.layout_no_wrap(node.note.clone(), font.clone(), pal.ink_soft).size().x;
        }
        let row = Rect::from_min_size(pos2(x0 + 14.0, rect.min.y + 1.0), vec2((tw + 32.0).min(rect.max.x - x0 - 16.0), row_h - 2.0));
        let bg = if selected {
            pal.accent
        } else if resp.hovered() {
            pal.hover
        } else {
            pal.sidebar
        };
        if selected || resp.hovered() {
            p.rect_filled(row, CornerRadius::same(5), bg);
        }
        if has_kids {
            let c = pos2(x0 + 5.0, rect.center().y);
            let s = Stroke::new(1.4_f32, pal.ink_soft);
            let pts = if open {
                vec![c + vec2(-3.5, -1.5), c + vec2(0.0, 2.0), c + vec2(3.5, -1.5)]
            } else {
                vec![c + vec2(-1.5, -3.5), c + vec2(2.0, 0.0), c + vec2(-1.5, 3.5)]
            };
            p.add(egui::Shape::line(pts, s));
        }
        let icon_bg = if selected || resp.hovered() { bg } else { pal.sidebar };
        paint_icon(p, Rect::from_min_size(pos2(x0 + 18.0, rect.min.y + 3.0), vec2(16.0, 16.0)), node.icon, &pal, icon_bg);
        let text_col = if selected { pal.on_accent } else { pal.ink };
        p.text(pos2(x0 + 40.0, rect.center().y), Align2::LEFT_CENTER, &node.text, font.clone(), text_col);
        // The note is cut short with "…" when the sidebar is too narrow for it.
        let note_room = rect.max.x - (x0 + 40.0 + note_x) - 6.0;
        if !node.note.is_empty() && note_room > 24.0 {
            let note_col = if selected { pal.on_accent.gamma_multiply(0.8) } else { pal.ink_soft };
            let mut job = egui::text::LayoutJob::simple_singleline(node.note.clone(), font, note_col);
            job.wrap = egui::text::TextWrapping { max_width: note_room, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
            let g = p.layout_job(job);
            p.galley(pos2(x0 + 40.0 + note_x, rect.center().y - g.size().y / 2.0), g, note_col);
        }
        if let (true, Some(sid), Some(vm)) = (draggable, node.sid, node.rref.clone()) {
            resp.dnd_set_drag_payload(DragVm { sid, vm, name: node.text.clone() });
        }
        if draggable && resp.dragged() {
            // what's held, by the pointer
            if let Some(at) = ui.ctx().pointer_hover_pos() {
                let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("drag-vm")));
                let g = painter.layout_no_wrap(format!("Move '{}' to a server…", node.text), FontId::proportional(12.5), pal.on_accent);
                let r = Rect::from_min_size(at + vec2(14.0, 10.0), g.size() + vec2(16.0, 8.0));
                painter.rect_filled(r, CornerRadius::same(6), pal.accent);
                painter.galley(r.min + vec2(8.0, 4.0), g, pal.on_accent);
            }
        }
        if node.kind == Kind::Host {
            // a VM of its pool held over it: outlined; dropped: the Move dialog, to it
            if resp.dnd_hover_payload::<DragVm>().map_or(false, |p| Some(p.sid) == node.sid) {
                p.rect_stroke(row, CornerRadius::same(5), Stroke::new(1.5_f32, pal.accent), egui::StrokeKind::Middle);
            }
            if let Some(p) = resp.dnd_release_payload::<DragVm>() {
                if Some(p.sid) == node.sid {
                    out.push(Intent::Select(format!("vm:{}:{}", p.sid, p.vm)));
                    out.push(Intent::MoveVm(p.sid, p.vm.clone(), node.rref.clone()));
                }
            }
        }
        if resp.clicked() {
            let on_chevron = has_kids && resp.interact_pointer_pos().map_or(false, |pp| pp.x < x0 + 13.0);
            out.push(if on_chevron { Intent::Toggle(node.key.clone()) } else { Intent::Select(node.key.clone()) });
            // All servers is its Home: from a page the toolbar opened (Snapshots, ISO Library…) too
            if !on_chevron && node.kind == Kind::Root {
                out.push(Intent::Tab(Tab::Home));
            }
        }
        if resp.double_clicked() && has_kids {
            out.push(Intent::Toggle(node.key.clone()));
        }
        if resp.secondary_clicked() {
            out.push(Intent::Select(node.key.clone()));
        }
        // No menu at all (not even an empty one) for networks, the folders, and a server's own
        // storage (local disks, DVD drives, USB): shared storage has Reconnect.
        let has_menu = match node.kind {
            Kind::Net | Kind::Folder => false,
            Kind::Template => true,
            Kind::Sr => self.sr_of(node).map_or(false, |(_, x)| x.is_iso() || x.can_reconnect()),
            _ => true,
        };
        if !has_menu {
            if open {
                for c in node.children.iter().filter(|c| !c.hidden) {
                    self.tree_ui(ui, c, depth + 1, out);
                }
            }
            return;
        }
        crate::menus::context(&resp, |ui| match node.kind {
            Kind::Template => {
                if let (Some(sid), Some(t)) = (node.sid, node.rref.clone()) {
                    let busy = self.server(sid).map_or(false, |s| s.busy.contains_key(&t));
                    if ui.add_enabled(!busy, egui::Button::new("New VM from Template…")).clicked() {
                        out.push(Intent::NewVmFromTemplate(sid, t.clone()));
                        crate::menus::close(ui);
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Instant VM from Template")).on_hover_text(INSTANT_TIP).clicked() {
                        out.push(Intent::InstantVm(sid, t.clone()));
                        crate::menus::close(ui);
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Copy Template…")).clicked() {
                        out.push(Intent::CopyVm(sid, t.clone()));
                        crate::menus::close(ui);
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Export to a File…")).clicked() {
                        out.push(Intent::ExportVm(sid, t.clone()));
                        crate::menus::close(ui);
                    }
                    ui.separator();
                    if ui.add_enabled(!busy, egui::Button::new(egui::RichText::new("Delete Template…").color(self.pal.red))).clicked() {
                        out.push(Intent::AskDeleteTemplate(sid, t));
                        crate::menus::close(ui);
                    }
                }
            }
            Kind::Sr => {
                // what its page has beside the tabs: an ISO library's actions, Repair when it
                // isn't mounted somewhere, Reconnect
                if let Some((s, x)) = self.sr_of(node) {
                    let (sid, sr, iso) = (s.id, x.rref.clone(), x.is_iso());
                    let trouble = s.data.as_ref().and_then(|d| d.sr_trouble(x));
                    let busy = self.sr_busy.contains(&sr);
                    let uploading = self.uploads.get(&sr).map_or(false, Upload::active);
                    if iso && ui.add_enabled(!busy && !uploading && trouble.is_none(), egui::Button::new("Upload…")).clicked() {
                        out.push(Intent::Upload(sid, sr.clone()));
                        crate::menus::close(ui);
                    }
                    if let Some(t) = &trouble {
                        let label = if busy { "Working…" } else if t.detached { "Repair…" } else { "Repair" };
                        if ui.add_enabled(!busy, egui::Button::new(label)).clicked() {
                            out.push(Intent::RepairSr(sid, sr.clone()));
                            crate::menus::close(ui);
                        }
                    } else if x.stuck(unix_now()).is_some() {
                        // (a rescan would only wait as well)
                    } else if ui.add_enabled(!busy, egui::Button::new(if busy { "Working…" } else { "Rescan" })).clicked() {
                        out.push(Intent::RescanSr(sid, sr.clone()));
                        crate::menus::close(ui);
                    }
                    // (one under way: shown again)
                    let following = self.reconnects.contains_key(&sr);
                    if x.can_reconnect() && ui.add_enabled((!busy && !uploading) || following, egui::Button::new("Reconnect…")).on_hover_text("Each server unmounts it and mounts it again, looking up its address afresh").clicked() {
                        out.push(Intent::AskReconnectSr(sid, sr.clone()));
                        crate::menus::close(ui);
                    }
                    if iso {
                        ui.separator();
                        if ui.add_enabled(!busy && !uploading, egui::Button::new(egui::RichText::new("Disconnect…").color(self.pal.red))).clicked() {
                            out.push(Intent::AskForgetSr(sid, sr));
                            crate::menus::close(ui);
                        }
                    }
                }
            }
            Kind::Vm => {
                for (i, a) in ACTIONS.iter().enumerate() {
                    if ui.add_enabled(self.can_run(a, node), egui::Button::new(a.label).shortcut_text(a.shortcut.text())).clicked() {
                        out.push(Intent::Select(node.key.clone()));
                        out.push(Intent::Action(i));
                        crate::menus::close(ui);
                    }
                }
                if let (Some(sid), Some(vm)) = (node.sid, node.rref.clone()) {
                    ui.separator();
                    let pal = self.pal;
                    let deleting = self.vm_deleting.contains(&vm);
                    // Delete waits while it's moving, copying, taking a snapshot, starting…
                    let busy = self.server(sid).and_then(|s| s.busy.get(&vm)).map(|b| busy_tip(&b.0));
                    let snap_ok = self.vm_of(node).map_or(false, |(s, d, v)| v.can_snapshot() && !s.busy.contains_key(&v.rref) && d.host_down_for(v).is_none());
                    // (one with a server's whole disk: no snapshots, no copies)
                    let whole = self.vm_of(node).map_or(false, |x| x.2.whole_disk().is_some());
                    let tip = |why: &'static str| if whole { WHOLE_DISK_TIP } else { why };
                    if ui.add_enabled(snap_ok && !deleting, egui::Button::new("Take Snapshot…")).on_disabled_hover_text(tip(NOT_NOW)).clicked() {
                        out.push(Intent::Select(node.key.clone()));
                        out.push(Intent::TakeSnapshot(sid, vm.clone()));
                        crate::menus::close(ui);
                    }
                    let move_ok = self.vm_of(node).map_or(false, |(s, d, v)| matches!(v.power, PowerState::Running | PowerState::Halted) && !s.busy.contains_key(&v.rref) && d.host_down_for(v).is_none());
                    // while it runs: Migrate to Server, its pool's servers (one click moves it live)
                    if let Some((s, d, v)) = self.vm_of(node).filter(|x| x.2.power == PowerState::Running) {
                        let busy = s.busy.contains_key(&v.rref) || deleting;
                        ui.add_enabled_ui(move_ok && !deleting, |ui| {
                            ui.menu_button("Migrate to Server", |ui| {
                                if let Some(go) = tools::migrate_rows(ui, &pal, sid, &vm, &migrate_to(d, v, busy)) {
                                    out.push(Intent::Select(node.key.clone()));
                                    out.push(go);
                                }
                            });
                        });
                    }
                    if ui.add_enabled(move_ok && !deleting, egui::Button::new("Move…")).clicked() {
                        out.push(Intent::Select(node.key.clone()));
                        out.push(Intent::MoveVm(sid, vm.clone(), None));
                        crate::menus::close(ui);
                    }
                    let off = !whole && self.vm_of(node).map_or(false, |(s, _, v)| v.power == PowerState::Halted && !s.busy.contains_key(&v.rref));
                    for (label, intent) in [("Copy VM…", Intent::CopyVm(sid, vm.clone())), ("Make Template…", Intent::MakeTemplate(sid, vm.clone())), ("Convert to Template…", Intent::ConvertToTemplate(sid, vm.clone()))] {
                        if ui.add_enabled(off && !deleting, egui::Button::new(label)).on_disabled_hover_text(tip(SHUT_DOWN_FIRST)).clicked() {
                            out.push(Intent::Select(node.key.clone()));
                            out.push(intent);
                            crate::menus::close(ui);
                        }
                    }
                    if ui.add_enabled(self.export_ok(node) && !deleting, egui::Button::new("Export to a File…")).on_disabled_hover_text(tip(CANT_EXPORT)).clicked() {
                        out.push(Intent::Select(node.key.clone()));
                        out.push(Intent::ExportVm(sid, vm.clone()));
                        crate::menus::close(ui);
                    }
                    let del = ui.add_enabled(!deleting && busy.is_none(), egui::Button::new(egui::RichText::new("Delete VM…").color(pal.red)));
                    if del.on_disabled_hover_text(busy.as_deref().unwrap_or("")).clicked() {
                        out.push(Intent::Select(node.key.clone()));
                        out.push(Intent::AskDeleteVm(sid, vm));
                        crate::menus::close(ui);
                    }
                }
            }
            Kind::Root | Kind::Category => {
                if ui.button("Connect…").clicked() {
                    out.push(Intent::AddServer);
                    crate::menus::close(ui);
                }
                if ui.button("Connect to Demo Server").clicked() {
                    out.push(Intent::Demo);
                    crate::menus::close(ui);
                }
                if node.kind == Kind::Root {
                    // the whole tree, like the button beside Infrastructure | Objects
                    let searching = !self.search.trim().is_empty();
                    let (closed, open) = self.unfold_state(node);
                    ui.separator();
                    if ui.add_enabled(!searching && !closed.is_empty(), egui::Button::new("Expand All")).clicked() {
                        out.push(Intent::Unfold(closed, true));
                        crate::menus::close(ui);
                    }
                    if ui.add_enabled(!searching && !open.is_empty(), egui::Button::new("Collapse All")).clicked() {
                        out.push(Intent::Unfold(open, false));
                        crate::menus::close(ui);
                    }
                }
            }
            _ => {
                if let Some(sid) = node.sid {
                    let st = self.server(sid).map(|s| (s.state, s.conn.is_demo()));
                    if let Some((ConnState::Disconnected, false)) = st {
                        if ui.button("Connect again…").clicked() {
                            out.push(Intent::Reconnect(sid));
                            crate::menus::close(ui);
                        }
                    }
                    let has_data = self.server(sid).map_or(false, |s| s.data.is_some());
                    if has_data && ui.button("New VM…").clicked() {
                        out.push(Intent::NewVm(Some(sid), None));
                        crate::menus::close(ui);
                    }
                    if ui.button("Refresh Now").clicked() {
                        out.push(Intent::Refresh(Some(sid)));
                        crate::menus::close(ui);
                    }
                    let has_saved = self.server(sid).map_or(false, |s| self.saved.contains_key(&(s.conn.hostname(), s.conn.username())));
                    if has_saved && ui.button("Forget saved password").clicked() {
                        out.push(Intent::ForgetPassword(sid));
                        crate::menus::close(ui);
                    }
                    let label = if matches!(st, Some((ConnState::Disconnected, _))) { "Remove" } else { "Disconnect" };
                    if ui.button(label).clicked() {
                        out.push(Intent::Remove(sid));
                        crate::menus::close(ui);
                    }
                }
            }
        });
        if open {
            for c in node.children.iter().filter(|c| !c.hidden) {
                self.tree_ui(ui, c, depth + 1, out);
            }
        }
    }

    /// The selected item's name (bold, with softer details beside it) and its tabs, on one line when
    /// they fit and on two otherwise. Returns the room left right of the tabs.
    /// The connection whose own page (its pool, or its one server) `sel` is, and whether it's
    /// connected (not just listed after failing).
    fn root_of(&self, sel: &Node) -> Option<(u32, bool)> {
        let sid = sel.sid?;
        if !matches!(sel.kind, Kind::Pool | Kind::Host) || sel.key != format!("srv:{}", sid) {
            return None;
        }
        self.server(sid).map(|s| (sid, s.state != ConnState::Disconnected))
    }

    /// Whether the selected server can be told to turn on from here: pool, server (None: the
    /// connection's own, known only from the last time), its button's tip, and whether it can be
    /// clicked now. A server that's off; or the coordinator while the pool doesn't answer through
    /// it (it may be off).
    fn power_on_of(&self, sel: &Node) -> Option<(u32, Option<String>, String, bool)> {
        if let Some((s, h)) = self.host_of(sel) {
            let lost = h.is_master && s.state != ConnState::Connected;
            let off = !h.live && !h.unreachable && !self.host_busy.contains(&h.rref);
            if !(off || lost) {
                return None;
            }
            let waking = self.host_waking.contains_key(&h.rref);
            let pool = s.state == ConnState::Connected && !h.is_master;
            let known = h.wake_target().is_some() || (h.is_master && s.wake.is_some());
            let tip = if waking {
                "Turning on…".to_string()
            } else if pool {
                let by = s.data.as_ref().and_then(|d| d.hosts.iter().find(|x| x.is_master)).map_or("the pool's coordinator".to_string(), |c| format!("{}, the pool's coordinator", c.name));
                format!("Tries to turn {} on with Wake-on-LAN, sent by {} (as XenCenter does)", h.name, by)
            } else if known {
                format!("Tries to turn {} on with Wake-on-LAN, sent from this computer: it only reaches the server on the same network", h.name)
            } else {
                "Its network card's address isn't known here: turn it on at the server".to_string()
            };
            return Some((s.id, Some(h.rref.clone()), tip, !waking && (pool || known)));
        }
        let (sid, _) = self.root_of(sel)?;
        let s = self.server(sid).filter(|s| s.data.is_none() && s.state != ConnState::Connected)?;
        let (name, _) = s.wake.as_ref()?;
        let waking = self.host_waking.contains_key(&format!("srv:{}", sid));
        Some((sid, None, if waking { "Turning on…".into() } else { format!("Tries to turn {} on with Wake-on-LAN, sent from this computer: it only reaches the server on the same network", name) }, !waking))
    }

    /// How wide the buttons at the right end of the tab row are, as icons (0: none): a VM's power
    /// actions and Delete, a connection's Disconnect, and a console's keyboard.
    fn tab_actions_width(&self, sel: &Node, current: Tab) -> f32 {
        // buttons, each `TOOL_BTN` and a gap
        let mut w = self.quick_width(sel, current);
        if self.vm_of(sel).is_some() || self.host_of(sel).is_some() || self.power_on_of(sel).is_some() {
            w += ACTIONS_BTN + TOOL_GAP; // its Actions: power, snapshots, move… (the keys too)
        }
        if self.root_of(sel).is_some() {
            w += ACTIONS_BTN + TOOL_GAP; // its Actions (Disconnect in them)
        }
        if self.tabs_for(sel).contains(&Tab::Console) {
            w += CONSOLE_BTN + TOOL_GAP; // Console, before the separator
        }
        if w > 0.0 {
            w + SEP_W + 8.0
        } else {
            0.0
        }
    }

    /// The icons left of a VM's Console and Actions, for what's used most (also in the Actions),
    /// left to right: Shut Down while it runs (Start while it's off); while its console's shown,
    /// Ctrl+Alt+Del and this computer's clipboard (pasted on a Windows VM with VM Tools, typed
    /// elsewhere). Their names show when the mouse is over them.
    fn quick_actions(&self, sel: &Node, current: Tab) -> Vec<Quick> {
        let mut q = vec![];
        let Some((_, _, v)) = self.vm_of(sel) else { return q };
        match v.power {
            PowerState::Running => q.push(Quick::ShutDown),
            PowerState::Halted => q.push(Quick::Start),
            _ => {}
        }
        if current == Tab::Console && self.console.is_some() {
            q.push(Quick::CtrlAltDel);
            // (the demo's Windows VMs aren't running: its screenshot gives Web Server VM Tools)
            let shot = self.shot_path.is_some() && self.shot_show == "console-actions-windows";
            let vm_tools = (v.tools_installed && v.os.to_lowercase().contains("windows")) || shot;
            q.push(if vm_tools { Quick::Paste } else { Quick::Type });
        }
        q
    }

    /// How wide those buttons are, with their gaps.
    fn quick_width(&self, sel: &Node, current: Tab) -> f32 {
        self.quick_actions(sel, current).len() as f32 * (SQUARE.x + TOOL_GAP)
    }

    /// At the right end of the tab row, after a separator: a VM's or a server's Console, lit while
    /// it's shown (a click then goes back to the tab before), and its Actions: everything it can
    /// do, by name (a VM's power actions, snapshots, move, copy, export, delete; a server's
    /// restart, shut down, maintenance mode and tools, or Power On; the keys the desktop keeps
    /// while its console's shown). A pool's Actions hold its tools and Disconnect. When the row
    /// hasn't the `need`ed room, Console goes into the Actions too.
    fn tab_actions(&mut self, ui: &mut Ui, free: Rect, sel: &Node, current: Tab, need: f32, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let console_to = self.tabs_for(sel).contains(&Tab::Console).then(|| if current == Tab::Console { self.before_console } else { Tab::Console });
        let vm = self.vm_of(sel).map(|(s, _, v)| (s.id, v.rref.clone()));
        // each power action shown: which, whether it can run, and its Force partner's
        let actions: Vec<(usize, bool, Option<(usize, bool)>)> = match self.vm_of(sel).map(|x| x.2) {
            Some(v) => ACTIONS
                .iter()
                .enumerate()
                .filter(|(_, a)| a.on_toolbar(Some(v)))
                .map(|(i, a)| (i, self.can_run(a, sel), force_of(a.op).map(|f| (f, self.can_run(&ACTIONS[f], sel)))))
                .collect(),
            None => vec![],
        };
        // the power menu's entries (None: a line), the Force ones last
        let mut entries: Vec<Option<(usize, bool)>> = actions.iter().map(|&(i, ok, _)| Some((i, ok))).collect();
        entries.push(None);
        entries.extend(actions.iter().filter_map(|&(_, _, force)| force).map(Some));
        let deleting = vm.as_ref().map_or(false, |(_, r)| self.vm_deleting.contains(r));
        // Delete waits while it's moving, copying, taking a snapshot, starting…
        let busy = self.vm_of(sel).and_then(|(s, _, v)| s.busy.get(&v.rref)).map(|b| busy_tip(&b.0));
        let snap_ok = self.vm_of(sel).map_or(false, |(s, d, v)| v.can_snapshot() && !s.busy.contains_key(&v.rref) && d.host_down_for(v).is_none());
        // Copy VM and Make Template: only while it's off
        // (one with a server's whole disk: no snapshots, no copies)
        let whole = self.vm_of(sel).map_or(false, |x| x.2.whole_disk().is_some());
        let tip = |why: &'static str| if whole { WHOLE_DISK_TIP } else { why };
        let off = !whole && self.vm_of(sel).map_or(false, |(s, _, v)| v.power == PowerState::Halted && !s.busy.contains_key(&v.rref));
        let export_ok = self.export_ok(sel);
        // Move: running or off, nothing under way, its server there
        let move_ok = self.vm_of(sel).map_or(false, |(s, d, v)| matches!(v.power, PowerState::Running | PowerState::Halted) && !s.busy.contains_key(&v.rref) && d.host_down_for(v).is_none());
        // Migrate to Server, while it runs: its pool's servers, one click moving it to one live
        let migrate = self.vm_of(sel).filter(|x| x.2.power == PowerState::Running).map(|(s, d, v)| {
            let busy = s.busy.contains_key(&v.rref) || deleting;
            (move_ok && !deleting, migrate_to(d, v, busy))
        });
        // a server's Migrate VMs: some of the VMs running on it moved live to another server
        let migrate_vms = self.host_of(sel).and_then(|(s, h)| {
            let d = s.data.as_ref()?;
            let runs = d.vms.iter().any(|v| v.power == PowerState::Running && v.host.as_deref() == Some(h.rref.as_str()));
            let other = d.hosts.iter().any(|o| o.rref != h.rref && o.is_up() && o.enabled);
            Some(match (runs, other) {
                (false, _) => (false, "No VM runs on it"),
                (true, false) => (false, "Its pool has no other server that's on and taking VMs"),
                (true, true) => (true, "It's off, or something's under way on it"),
            })
        });
        let root = self.root_of(sel).map(|(sid, connected)| (sid, if connected { "Disconnect" } else { "Remove" }, self.server(sid).map(|s| s.name()).unwrap_or_default()));
        // a server: Power On while it's off (or its pool, through it, doesn't answer); else
        // Maintenance Mode, Restart and Shut Down, while it's on and nothing's under way on it
        let wake = self.power_on_of(sel);
        let host = self.host_of(sel).filter(|_| wake.is_none()).map(|(s, h)| {
            let idle = !self.host_busy.contains(&h.rref) && !self.host_rebooting.contains_key(&h.rref) && !self.host_maint.contains_key(&h.rref);
            (s.id, h.rref.clone(), h.is_up() && idle, h.in_maintenance())
        });
        let maint_tip = |on: bool, maint: bool| match (on, maint) {
            (false, _) => "It's off",
            (true, true) => "Take it out of maintenance mode…",
            (true, false) => "Maintenance mode: move its VMs off, take no new ones…",
        };
        // a server's tools, in its Actions (twice for a check's screenshot, which shows them open)
        let mut tools = host.as_ref().map(|(sid, href, on, _)| self.host_entries(*sid, href, *on));
        let shot = self.shot_path.is_some() && matches!(self.shot_show.as_str(), "vm-actions" | "host-actions" | "console-actions" | "console-actions-windows");
        let shot_tools = if shot { host.as_ref().map(|(sid, href, on, _)| self.host_entries(*sid, href, *on)) } else { None };
        // the buttons beside a VM's Actions
        let quick = self.quick_actions(sel, current);
        let quick_w = self.quick_width(sel, current);
        // Shut Down and Start: which, and whether it can run now
        let power_of = |op: &str| ACTIONS.iter().position(|a| a.op == op).map(|i| (i, self.can_run(&ACTIONS[i], sel)));
        let (shut_down, start) = (power_of("clean_shutdown"), power_of("start"));
        let mut console = if current == Tab::Console { self.console.as_mut() } else { None };
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(free).layout(egui::Layout::right_to_left(egui::Align::Center)));
        let ui = &mut child;
        ui.spacing_mut().item_spacing.x = TOOL_GAP;
        // a connection's Actions: its tools (the pool's, and its server's when it's one on its
        // own), then Disconnect (Remove, once it's disconnected)
        if let Some((sid, label, name)) = &root {
            let on = *label == "Disconnect" && self.server(*sid).map_or(false, |s| s.data.is_some());
            let mut entries = self.pool_entries(*sid, on);
            if let Some((_, h)) = self.host_of(sel) {
                entries.extend(self.host_entries(*sid, &h.rref, h.is_up()));
            }
            let tip = format!("Change the root password, a status report, disconnect from {}…", name);
            let shot = (self.shot_path.is_some() && self.shot_show == "pool-actions").then(|| self.pool_entries(*sid, on));
            let r = actions_menu_tip(ui, &pal, &tip, |ui| {
                tools::tool_entries(ui, &pal, entries, out);
                ui.separator();
                tools::red_entry(ui, &pal, "disconnect", label, Intent::Remove(*sid), out);
            });
            if let Some(entries) = shot {
                // the check's screenshot shows it open
                egui::Area::new(egui::Id::new("pool-actions-shot")).order(egui::Order::Foreground).fixed_pos(pos2(r.max.x - 236.0, r.max.y + 4.0)).show(ui.ctx(), |ui| {
                    egui::Frame::menu(ui.style()).show(ui, |ui| {
                        ui.set_max_width(236.0);
                        tools::tool_entries(ui, &pal, entries, &mut vec![]);
                        ui.separator();
                        tools::red_entry(ui, &pal, "disconnect", label, Intent::Remove(*sid), &mut vec![]);
                    });
                });
            }
            vsep(ui, &pal);
            return;
        }
        // a VM's or a server's Actions: everything it can do, by name (Console in them too when
        // the row hasn't the room for its own button)
        // (the buttons beside it go first when there isn't the room for all)
        let show_quick = free.width() >= need;
        let inside = free.width() < need - quick_w;
        let (vsid, vref) = vm.clone().unwrap_or_default();
        let menu = |ui: &mut Ui, out: &mut Vec<Intent>, console: Option<&mut ConsoleView>, tools: Option<Vec<tools::Entry>>| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.set_min_width(240.0);
            if inside {
                if let Some(to) = console_to {
                    let label = if current == Tab::Console { "Close Console" } else { "Console" };
                    tools::tool_entries(ui, &pal, vec![("console", label, Intent::Tab(to), true, "")], out);
                    ui.separator();
                }
            }
            // a server: Power On while it's off; else Restart, Shut Down, Maintenance Mode, then
            // its tools
            if let Some((sid, href, tip, ok)) = &wake {
                tools::menu_row(ui, &pal, tools::Icon::Tool("power_on"), "Power On", "", *ok, tip, Intent::PowerOn(*sid, href.clone()), out);
            }
            if let Some((sid, href, on, maint)) = &host {
                let why = "It's off, or something's under way on it";
                tools::menu_row(ui, &pal, tools::Icon::Tool("clean_reboot"), "Restart…", "", *on, why, Intent::AskShutdownHost(*sid, href.clone(), true), out);
                tools::menu_row(ui, &pal, tools::Icon::Tool("clean_shutdown"), "Shut Down…", "", *on, why, Intent::AskShutdownHost(*sid, href.clone(), false), out);
                let label = if *maint { "Exit Maintenance Mode…" } else { "Maintenance Mode…" };
                tools::menu_row(ui, &pal, tools::Icon::Glyph("wrench", pal.orange), label, "", *on, maint_tip(*on, *maint), Intent::AskMaintenance(*sid, href.clone()), out);
                if let Some((can, why)) = migrate_vms {
                    let ok = *on && can;
                    let r = ui.scope(|ui| tools::action_row(ui, &pal, tools::Icon::Glyph("move", pal.accent), "Migrate VMs…", "", ok, why));
                    if ok {
                        r.response.on_hover_text("Move some of the VMs running on it to another server, live: they keep running");
                    }
                    if r.inner {
                        out.push(Intent::MigrateVms(*sid, href.clone()));
                    }
                }
                if let Some(rows) = tools {
                    ui.separator();
                    tools::tool_entries(ui, &pal, rows, out);
                }
            }
            // a VM: its power actions (the Force ones after a line), Take Snapshot, Move, Copy
            // VM, Make Template, Export, and Delete last
            if vm.is_some() {
                for e in &entries {
                    match *e {
                        Some((i, ok)) => power_row(ui, &pal, i, ok, out),
                        None => {
                            ui.separator();
                        }
                    }
                }
                ui.separator();
                tools::tool_entries(ui, &pal, vec![("camera", "Take Snapshot…", Intent::TakeSnapshot(vsid, vref.clone()), snap_ok && !deleting, tip(NOT_NOW))], out);
                if let Some((ok, targets)) = &migrate {
                    tools::submenu_row(ui, &pal, "move", "Migrate to Server", *ok, |ui| out.extend(tools::migrate_rows(ui, &pal, vsid, &vref, targets)));
                }
                let rows: Vec<tools::Entry> = vec![
                    ("move", "Move…", Intent::MoveVm(vsid, vref.clone(), None), move_ok && !deleting, NOT_NOW),
                    ("copy", "Copy VM…", Intent::CopyVm(vsid, vref.clone()), off && !deleting, tip(SHUT_DOWN_FIRST)),
                    ("template", "Make Template…", Intent::MakeTemplate(vsid, vref.clone()), off && !deleting, tip(SHUT_DOWN_FIRST)),
                    ("template", "Convert to Template…", Intent::ConvertToTemplate(vsid, vref.clone()), off && !deleting, tip(SHUT_DOWN_FIRST)),
                    ("download", "Export to a File…", Intent::ExportVm(vsid, vref.clone()), export_ok && !deleting, tip(CANT_EXPORT)),
                ];
                tools::tool_entries(ui, &pal, rows, out);
            }
            // while its console's shown: this computer's clipboard pasted (a Windows VM with VM
            // Tools) or typed there (the only ways it gets there: no key pastes it), and the keys
            // the desktop keeps
            if let Some(c) = console {
                ui.separator();
                let on = c.connected();
                let why = "The console isn't connected";
                if c.vm_tools {
                    let r = ui.scope(|ui| tools::action_row(ui, &pal, tools::Icon::Glyph("paste", pal.accent), "Paste the clipboard", "", on, why));
                    if r.inner {
                        c.paste_clipboard(ui.ctx());
                    }
                    if on {
                        r.response.on_hover_text("Gives the text on this computer's clipboard to the VM's XenServer VM Tools and presses Ctrl+V: at once, accents and all. Older VM Tools and the login screen don't take it: Type the clipboard does");
                    }
                }
                let (glyph, tip) = if c.vm_tools {
                    ("keyboard", "Types the text on this computer's clipboard, a key for each character: when Paste the clipboard does nothing (older VM Tools, the login screen)")
                } else {
                    ("paste", "Types the text on this computer's clipboard, a key for each character: for a Linux console, an installer, a login screen…")
                };
                let r = ui.scope(|ui| tools::action_row(ui, &pal, tools::Icon::Glyph(glyph, pal.accent), "Type the clipboard", "", on, why));
                if r.inner {
                    c.type_clipboard(ui.ctx());
                }
                if on {
                    r.response.on_hover_text(tip);
                }
                if tools::action_row(ui, &pal, tools::Icon::Glyph("keyboard", pal.accent), "Send Ctrl+Alt+Del", "", on, why) {
                    c.send_ctrl_alt_del();
                }
                tools::submenu_row(ui, &pal, "keyboard", "Send other keys", on, |ui| c.keys_menu(ui));
            }
            if vm.is_some() {
                ui.separator();
                tools::red_entry_if(ui, &pal, "trash", "Delete VM…", Intent::AskDeleteVm(vsid, vref.clone()), !deleting && busy.is_none(), busy.as_deref().unwrap_or(""), out);
            }
        };
        let any = vm.is_some() || host.is_some() || wake.is_some();
        if any || (inside && console_to.is_some()) {
            let tip = if vm.is_some() {
                "Power, snapshots, move, copy, export, delete"
            } else if host.is_some() {
                "Restart, shut down, maintenance mode, its toolstack, backups, a status report"
            } else {
                "Turn it on, and more"
            };
            let r = actions_menu_tip(ui, &pal, tip, |ui| menu(ui, out, console.as_deref_mut(), tools.take()));
            if shot {
                // the check's screenshot shows it open
                egui::Area::new(egui::Id::new("actions-shot")).order(egui::Order::Foreground).fixed_pos(pos2(r.max.x - 256.0, r.max.y + 4.0)).show(ui.ctx(), |ui| {
                    egui::Frame::menu(ui.style()).show(ui, |ui| {
                        ui.set_max_width(256.0);
                        menu(ui, &mut vec![], console.as_deref_mut(), shot_tools);
                    });
                });
            }
        }
        if !inside {
            if let Some(to) = console_to {
                let on = current == Tab::Console;
                if console_button(ui, &pal, on).on_hover_text(if on { "Back to where you were" } else { "Its screen, to work in it" }).clicked() {
                    out.push(Intent::Tab(to));
                }
            }
        }
        if show_quick {
            // left of the Console and Actions, icons alone (their names when the mouse is over
            // them), drawn right to left
            for q in quick.iter().rev() {
                let on = console.as_ref().map_or(false, |c| c.connected());
                let (glyph, tint, ok) = match q {
                    Quick::ShutDown => ("power", pal.red, shut_down.map_or(false, |a| a.1)),
                    Quick::Start => ("power", pal.green, start.map_or(false, |a| a.1)),
                    Quick::CtrlAltDel => ("cad", pal.accent, on),
                    Quick::Paste => ("paste", pal.accent, on),
                    Quick::Type => ("keyboard", pal.accent, on),
                };
                if flat_button(ui, glyph, q.label(), Some(tint), ok, true, &pal).clicked() {
                    match q {
                        Quick::ShutDown => out.extend(shut_down.map(|a| Intent::Action(a.0))),
                        Quick::Start => out.extend(start.map(|a| Intent::Action(a.0))),
                        _ => {
                            if let Some(c) = console.as_deref_mut() {
                                match q {
                                    Quick::CtrlAltDel => c.send_ctrl_alt_del(),
                                    Quick::Paste => c.paste_clipboard(ui.ctx()),
                                    _ => c.type_clipboard(ui.ctx()),
                                }
                            }
                        }
                    }
                }
            }
        }
        vsep(ui, &pal);
    }

    /// The header and the tabs, on one line when they and the buttons at the row's right end fit
    /// (`room`: the width those want, and the least they can take, as one Actions menu),
    /// otherwise the tabs on a line of their own.
    fn header_and_tabs(&mut self, ui: &mut Ui, sel: &Node, tabs: &[Tab], current: Tab, room: (f32, f32), out: &mut Vec<Intent>) -> Rect {
        let (actions, least) = room;
        let pal = self.pal;
        let (title, sub) = self.header_text(sel);
        // a page of All servers the toolbar opens (or Logs): its own name and icon, not "All servers"
        let page = (sel.kind == Kind::Root).then(|| root_page(current)).flatten();
        let (title, sub) = match page {
            Some((name, _)) => (name.to_string(), String::new()),
            None => (title, sub),
        };
        let tool = page.map(|p| p.1);
        // a pool with something wrong: a dot on its Details, which says what
        let dot = (sel.kind == Kind::Pool && sel.sid.and_then(|id| self.server(id)).map_or(false, |s| !self.pool_issues(s).is_empty())).then_some(Tab::Details);
        let (title_font, sub_font, tab_font) = (FontId::new(16.0, FontFamily::Name("bold".into())), FontId::proportional(13.0), FontId::proportional(13.5));
        let width = |t: &str, f: &FontId| ui.painter().layout_no_wrap(t.to_string(), f.clone(), pal.ink).size().x;
        // a VM's name, with a pencil to rename it (or the box it's being renamed in)
        let rename = self.renamable(sel);
        let title_w = match &rename {
            Some((_, vm, _)) if self.ov.vm == *vm && self.ov.name.is_some() => rename_box_width(width(&title, &title_font)),
            Some(_) => width(&title, &title_font) + 28.0,
            None => width(&title, &title_font),
        };
        let head_w = 36.0 + title_w + if sub.is_empty() { 0.0 } else { 10.0 + width(&sub, &sub_font) };
        let tabs_w: f32 = tabs.iter().map(|t| width(t.label(), &tab_font) + 20.0).sum();
        let avail = ui.available_width();
        let hairline = |ui: &Ui, r: Rect| ui.painter().line_segment([r.left_bottom() - vec2(0.0, 0.5), r.right_bottom() - vec2(0.0, 0.5)], Stroke::new(1.0_f32, pal.border));
        // everything on one line, the details beside the name giving way first if need be
        let bare_w = 36.0 + title_w;
        let one_line = if head_w + 28.0 + tabs_w + 24.0 + actions <= avail {
            Some((head_w, sub.clone()))
        } else if actions > 0.0 && bare_w + 28.0 + tabs_w + 24.0 + actions <= avail {
            Some((bare_w, String::new()))
        } else {
            None
        };
        if let Some((used, sub)) = one_line {
            let (row, _) = ui.allocate_exact_size(vec2(avail, 46.0), Sense::hover());
            hairline(ui, row);
            self.paint_header(ui, row, sel, tool, &title, &sub, row.center().y, rename, out);
            self.paint_tabs(ui, row, row.min.x + used + 28.0, tabs, current, dot, out)
        } else {
            // the actions go after the tabs when there's room; otherwise on the name's line (whose
            // details beside the name give way if need be), still as icons; failing both, they
            // fold into one button after the tabs
            // (all of them, or the one Actions menu they fold into, on the name's line when they
            // don't fit after the tabs)
            let strip_room = avail - 2.0 - tabs_w - 16.0;
            let head_room = avail - bare_w - 14.0;
            let on_head = actions > 0.0 && strip_room < actions && head_room >= least;
            let takes = if head_room >= actions { actions } else { least };
            let sub = if on_head && avail - head_w - 14.0 < takes { String::new() } else { sub };
            let used = if sub.is_empty() { bare_w } else { head_w };
            let (head, _) = ui.allocate_exact_size(vec2(avail, 38.0), Sense::hover());
            self.paint_header(ui, head, sel, tool, &title, &sub, head.center().y + 2.0, rename, out);
            let (strip, _) = ui.allocate_exact_size(vec2(avail, 32.0), Sense::hover());
            hairline(ui, strip);
            // the tabs closer together if need be, to leave the buttons the least they take
            let keep = if on_head || actions <= 0.0 { 0.0 } else { least + 16.0 };
            let mut after_tabs = self.paint_tabs(ui, Rect::from_min_max(strip.min, pos2(strip.max.x - keep, strip.max.y)), strip.min.x + 2.0, tabs, current, dot, out);
            after_tabs.max.x = strip.max.x - 6.0;
            if on_head {
                Rect::from_min_max(pos2(head.min.x + used + 8.0, head.min.y + 4.0), pos2(head.max.x - 6.0, head.max.y))
            } else {
                after_tabs
            }
        }
    }

    /// The header's icon, title and details. A VM's name (`rename`) has a pencil after it: a click
    /// on either turns it into a box to type a new one in (Enter or a click elsewhere saves it,
    /// Esc puts it back); while a change is being saved, a spinner instead.
    #[allow(clippy::too_many_arguments)]
    fn paint_header(&mut self, ui: &mut Ui, r: Rect, sel: &Node, tool: Option<&str>, title: &str, sub: &str, mid: f32, rename: Option<(u32, String, bool)>, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let p = ui.painter().clone();
        let font = FontId::new(16.0, FontFamily::Name("bold".into()));
        // (a toolbar page's: its button's icon, in its colour)
        match tool {
            Some("activity") => paint_glyph(&p, Rect::from_center_size(pos2(r.min.x + 20.0, mid), vec2(16.0, 16.0)), "activity", pal.ink_soft),
            Some(op) => paint_tool(&p, Rect::from_center_size(pos2(r.min.x + 20.0, mid), vec2(22.0, 22.0)), op, true, &pal),
            None => paint_icon(&p, Rect::from_center_size(pos2(r.min.x + 20.0, mid), vec2(16.0, 16.0)), sel.icon, &pal, pal.window),
        }
        let g = p.layout_no_wrap(title.to_string(), font.clone(), pal.ink);
        let mut w = g.size().x;
        let x = r.min.x + 36.0;
        match rename {
            Some((sid, vm, _)) if self.ov.vm == vm && self.ov.name.is_some() => {
                w = rename_box_width(w);
                let room = Rect::from_min_size(pos2(x - 7.0, mid - 15.0), vec2(w + 7.0, 30.0));
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(room).layout(egui::Layout::left_to_right(egui::Align::Center)));
                let text = self.ov.name.as_mut().unwrap();
                let field = child.add(egui::TextEdit::singleline(text).font(font).desired_width(room.width() - 14.0).margin(vec2(6.0, 3.0)));
                if self.ov.focus {
                    field.request_focus();
                    // all of it picked, to type over
                    if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), field.id) {
                        let end = egui::text::CCursor::new(text.chars().count());
                        state.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), end)));
                        state.store(ui.ctx(), field.id);
                    }
                    self.ov.focus = false;
                }
                if field.lost_focus() {
                    let typed = self.ov.name.take().unwrap_or_default();
                    let n = typed.trim().to_string();
                    if !ui.input(|i| i.key_pressed(Key::Escape)) && !n.is_empty() && n != title {
                        out.push(Intent::EditVm(sid, vm, VmChange::Name(n)));
                    }
                }
            }
            Some((_, vm, free)) => {
                p.galley(pos2(x, mid - g.size().y / 2.0), g, pal.ink);
                let pen = Rect::from_center_size(pos2(x + w + 15.0, mid), vec2(22.0, 22.0));
                if self.vm_saving.contains_key(&vm) {
                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(pen.shrink(4.0)));
                    child.add(crate::shown::Spinner::new().size(13.0));
                } else {
                    let hit = Rect::from_min_max(pos2(x, r.min.y + 6.0), pos2(pen.max.x, r.max.y - 6.0));
                    let resp = ui.interact(hit, ui.id().with("rename"), if free { Sense::click() } else { Sense::hover() });
                    let hot = free && resp.hovered();
                    if hot {
                        p.rect_filled(pen, CornerRadius::same(5), pal.hover);
                    }
                    paint_glyph(&p, Rect::from_center_size(pen.center(), vec2(14.0, 14.0)), "edit", if hot { pal.ink } else if free { pal.ink_soft } else { pal.ink_faint });
                    let resp = resp.on_hover_text(if free { "Rename" } else { "It can't be renamed while something's being done to it" });
                    if free && resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        if self.ov.vm != vm {
                            self.ov = OverviewEdit { vm: vm.clone(), ..Default::default() };
                        }
                        (self.ov.name, self.ov.focus) = (Some(title.to_string()), true);
                    }
                }
                w += 28.0;
            }
            None => p.galley(pos2(x, mid - g.size().y / 2.0), g, pal.ink),
        }
        p.text(pos2(x + 10.0 + w, mid + 1.0), Align2::LEFT_CENTER, sub, FontId::proportional(13.0), pal.ink_soft);
    }

    /// The VM whose name the header shows, to rename it there: its server, it, and whether it can
    /// be now (not while something's being done to it, or its server isn't there).
    fn renamable(&self, sel: &Node) -> Option<(u32, String, bool)> {
        if !matches!(sel.kind, Kind::Vm | Kind::Template) {
            return None;
        }
        let s = self.server(sel.sid?)?;
        let v = s.data.as_ref()?.vm_or_template(sel.rref.as_deref()?)?;
        let down = s.data.as_ref()?.host_down_for(v).is_some();
        Some((s.id, v.rref.clone(), !s.busy.contains_key(&v.rref) && !self.vm_saving.contains_key(&v.rref) && !down))
    }

    /// The header's title and the details shown beside it.
    fn header_text(&self, sel: &Node) -> (String, String) {
        let s = sel.sid.and_then(|id| self.server(id));
        let recon = s.map_or(false, |s| s.state == ConnState::Reconnecting).then(|| "reconnecting…".to_string());
        let join = |parts: Vec<Option<String>>| parts.into_iter().flatten().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("  ·  ");
        match (sel.kind, s.and_then(|s| s.data.as_ref().map(|d| (s, d)))) {
            (Kind::Root, _) => ("All servers".into(), String::new()),
            (Kind::Category, _) => (sel.text.clone(), String::new()),
            (Kind::Folder, Some((s, _))) => {
                let what = match sel.rref.as_deref() {
                    Some("nets") => "Virtual Networks",
                    Some("tpls") => "Templates",
                    _ => "Shared Storage",
                };
                (what.into(), join(vec![Some(format!("in {}", s.name())), recon]))
            }
            (Kind::Vm, Some((_, d))) => {
                let v = sel.rref.as_deref().and_then(|r| d.vm(r));
                let on = v.and_then(|v| v.host.as_deref()).and_then(|h| d.host(h)).map(|h| format!("on {}", h.name));
                // (a power action under way shows as the icon turning)
                (v.map_or_else(|| sel.text.clone(), |v| v.name.clone()), join(vec![on, recon]))
            }
            (Kind::Template, Some((_, d))) => {
                let t = sel.rref.as_deref().and_then(|r| d.user_template(r));
                (t.map_or_else(|| sel.text.clone(), |t| t.name.clone()), join(vec![Some("template".into()), t.map(|t| t.os.clone()), recon]))
            }
            (Kind::Pool, Some((s, d))) => (s.name(), join(vec![Some(format!("{} servers", d.hosts.len())), recon])),
            (Kind::Host, Some((_, d))) => {
                let h = sel.rref.as_deref().and_then(|r| d.host(r));
                let role = h.filter(|h| h.is_master).map(|_| "pool coordinator".to_string());
                (h.map(|h| h.name.clone()).unwrap_or_default(), join(vec![role, recon]))
            }
            (_, Some(_)) => (sel.text.clone(), join(vec![recon])),
            (_, None) => {
                let what = if s.map_or(false, |s| s.state == ConnState::Connecting) { "connecting…" } else { "not connected" };
                (s.map(|s| s.conn.hostname()).unwrap_or_default(), what.into())
            }
        }
    }

    fn tabs_for(&self, sel: &Node) -> Vec<Tab> {
        let has_data = sel.sid.and_then(|id| self.server(id)).map_or(false, |s| s.data.is_some());
        match sel.kind {
            // (Logs, as History: the bell's page's second tab, and Activities' "All of it in History")
            Kind::Root => vec![Tab::Home, Tab::IsoLibrary, Tab::VmStorage, Tab::Templates, Tab::AllSnapshots, Tab::AllSchedules, Tab::Networks, Tab::Logs, Tab::Alerts, Tab::Convert, Tab::Conversions, Tab::Advisor],
            Kind::Category => vec![Tab::Home, Tab::Search, Tab::Logs],
            Kind::Sr if self.sr_of(sel).map_or(false, |(_, x)| x.is_iso()) => vec![Tab::General, Tab::IsoFiles, Tab::Logs],
            Kind::Folder if sel.rref.as_deref() == Some("nets") => vec![Tab::Networking],
            Kind::Folder if sel.rref.as_deref() == Some("tpls") => vec![Tab::Templates],
            // (changed on its Overview, as a VM is; Details: all of it as text)
            Kind::Template => vec![Tab::Overview, Tab::Logs, Tab::Details],
            Kind::Folder => vec![Tab::Storage],
            _ if !has_data => vec![Tab::General, Tab::Logs],
            Kind::Vm => vec![Tab::Overview, Tab::Performance, Tab::Snapshots, Tab::Console, Tab::Logs, Tab::Details],
            // (a server in no pool has the pool's Startup tab)
            Kind::Host if !sel.sid.and_then(|id| self.server(id)).and_then(|s| s.data.as_ref()).is_some_and(|d| d.is_pool()) => vec![Tab::Overview, Tab::Performance, Tab::Storage, Tab::Startup, Tab::Console, Tab::Logs, Tab::Details],
            Kind::Host => vec![Tab::Overview, Tab::Performance, Tab::Storage, Tab::Console, Tab::Logs, Tab::Details],
            Kind::Pool => vec![Tab::Overview, Tab::Storage, Tab::Startup, Tab::Logs, Tab::Details, Tab::Helper],
            _ => vec![Tab::General, Tab::Logs],
        }
    }

    /// The tabs as text from `x` along `row`, the current one underlined in the accent colour;
    /// returns the room left on their right.
    fn paint_tabs(&self, ui: &mut Ui, row: Rect, x: f32, tabs: &[Tab], current: Tab, dot: Option<Tab>, out: &mut Vec<Intent>) -> Rect {
        let pal = self.pal;
        // closer together when they don't all fit (a narrow window), then smaller
        let room = row.max.x - x - 4.0;
        let n = tabs.len().max(1) as f32;
        let words = |size: f32| -> f32 { tabs.iter().map(|t| ui.painter().layout_no_wrap(t.label().into(), FontId::proportional(size), pal.ink).size().x).sum() };
        let size = if words(13.5) + 10.0 * n <= room { 13.5 } else { 12.5 };
        let pad = ((room - words(size)) / n).clamp(8.0, 20.0);
        let font = FontId::proportional(size);
        let mut x = x;
        for t in tabs {
            let tw = ui.painter().layout_no_wrap(t.label().into(), font.clone(), pal.ink).size().x;
            let r = Rect::from_min_size(pos2(x, row.min.y), vec2(tw + pad, row.height()));
            let resp = ui.interact(r, ui.id().with(t.label()), Sense::click());
            let on = *t == current;
            let col = if on || resp.hovered() { pal.ink } else { pal.ink_soft };
            ui.painter().text(pos2(r.center().x, r.center().y - 1.0), Align2::CENTER_CENTER, t.label(), font.clone(), col);
            if dot == Some(*t) {
                // something there needs attention
                ui.painter().circle_filled(pos2(r.center().x + tw / 2.0 + 5.0, r.center().y - 7.0), 3.5, pal.orange);
            }
            if on {
                let line = Rect::from_center_size(pos2(r.center().x, row.max.y - 1.0), vec2(tw + 4.0, 2.5));
                ui.painter().rect_filled(line, CornerRadius::same(2), pal.accent);
            }
            if resp.clicked() {
                out.push(Intent::Tab(*t));
            }
            x += r.width();
        }
        Rect::from_min_max(pos2(x + 10.0, row.min.y + 2.0), pos2(row.max.x - 6.0, row.max.y - 3.0))
    }

    /// The Home tab: an overview of everything connected, or a first step when nothing is.
    fn home(&self, ui: &mut Ui, out: &mut Vec<Intent>) {
        if self.servers.is_empty() {
            self.welcome(ui, out);
            return;
        }
        let pal = self.pal;
        let connected: Vec<&ServerEntry> = self.servers.iter().filter(|s| s.data.is_some()).collect();
        let hosts: Vec<(&ServerEntry, &HostInfo)> = connected.iter().flat_map(|s| s.data.iter().flat_map(move |d| d.hosts.iter().map(move |h| (*s, h)))).collect();
        let vms: Vec<&VmInfo> = connected.iter().flat_map(|s| s.data.iter().flat_map(|d| d.vms.iter())).collect();
        let count = |p: PowerState| vms.iter().filter(|v| v.power == p).count();
        let (mem_used, mem_total) = hosts.iter().fold((0i64, 0i64), |(u, t), (_, h)| (u + (h.mem_total - h.mem_free).max(0), t + h.mem_total));
        let srs: Vec<&SrInfo> = connected.iter().flat_map(|s| s.data.iter().flat_map(|d| d.srs.iter())).filter(|x| x.size > 0 && x.kind != "iso" && x.kind != "udev").collect();
        let (st_used, st_total) = srs.iter().fold((0i64, 0i64), |(u, t), x| (u + x.used, t + x.size));
        let frac = |u: i64, t: i64| if t > 0 { (u as f32 / t as f32).clamp(0.0, 1.0) } else { 0.0 };
        let not_connected = self.servers.len() - connected.len();
        let pools = connected.len();
        let mut server_note = format!("in {} {}", pools, if pools == 1 { "pool" } else { "pools" });
        if not_connected > 0 {
            server_note.push_str(&format!("  ·  {} not connected", not_connected));
        }
        let cards: [(&str, String, String, Option<f32>); 4] = [
            ("Servers", hosts.len().to_string(), server_note, None),
            ("Virtual machines", format!("{} running", count(PowerState::Running)), format!("{} in all  ·  {} off  ·  {} suspended", vms.len(), count(PowerState::Halted), count(PowerState::Suspended)), None),
            ("Memory in use", format!("{}%", (frac(mem_used, mem_total) * 100.0).round()), format!("{} of {}", fmt_bytes(mem_used), fmt_bytes(mem_total)), Some(frac(mem_used, mem_total))),
            ("Storage in use", format!("{}%", (frac(st_used, st_total) * 100.0).round()), format!("{} of {}", fmt_bytes(st_used), fmt_bytes(st_total)), Some(frac(st_used, st_total))),
        ];
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let full = ui.available_width();
            let (pad, gap) = (16.0, 12.0);
            let w = full - 2.0 * pad;
            ui.add_space(16.0);

            // the summary cards, as many per row as fit
            let cols = (((w + gap) / (190.0 + gap)).floor() as usize).clamp(1, 4);
            let (card_w, card_h) = ((w - gap * (cols - 1) as f32) / cols as f32, 104.0);
            let rows = (cards.len() + cols - 1) / cols;
            let (area, _) = ui.allocate_exact_size(vec2(full, rows as f32 * (card_h + gap) - gap), Sense::hover());
            let p = ui.painter().clone();
            for (i, (title, value, note, bar)) in cards.iter().enumerate() {
                let r = Rect::from_min_size(area.min + vec2(pad + (i % cols) as f32 * (card_w + gap), (i / cols) as f32 * (card_h + gap)), vec2(card_w, card_h));
                p.rect(r, CornerRadius::same(10), pal.surface, Stroke::new(1.0_f32, pal.border), egui::StrokeKind::Middle);
                p.text(r.min + vec2(16.0, 16.0), Align2::LEFT_TOP, *title, FontId::proportional(12.5), pal.ink_soft);
                p.text(r.min + vec2(16.0, 36.0), Align2::LEFT_TOP, value, FontId::new(24.0, FontFamily::Name("bold".into())), pal.ink);
                let note_y = if bar.is_some() { r.max.y - 34.0 } else { r.max.y - 26.0 };
                let mut job = egui::text::LayoutJob::simple_singleline(note.clone(), FontId::proportional(12.0), pal.ink_soft);
                job.wrap = egui::text::TextWrapping { max_width: r.width() - 32.0, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                p.galley(pos2(r.min.x + 16.0, note_y), p.layout_job(job), pal.ink_soft);
                if let Some(f) = bar {
                    usage_bar(&p, Rect::from_min_size(pos2(r.min.x + 16.0, r.max.y - 16.0), vec2(r.width() - 32.0, 5.0)), *f, &pal);
                }
            }

            // every server, with its load
            ui.add_space(26.0);
            home_title(ui, "Servers", pad, &pal);
            let row_h = 44.0;
            let listed = hosts.len() + not_connected;
            let (list, _) = ui.allocate_exact_size(vec2(full, listed as f32 * row_h), Sense::hover());
            let list = Rect::from_min_max(list.min + vec2(pad, 0.0), list.max - vec2(pad, 0.0));
            ui.painter().rect(list, CornerRadius::same(10), pal.surface, Stroke::new(1.0_f32, pal.border), egui::StrokeKind::Middle);
            let mut y = list.min.y;
            let mut divider = false;
            for (s, h) in &hosts {
                let r = Rect::from_min_size(pos2(list.min.x, y), vec2(list.width(), row_h));
                let resp = ui.interact(r, ui.id().with(("home-host", s.id, h.rref.as_str())), Sense::click());
                let p = ui.painter();
                if divider {
                    p.line_segment([pos2(r.min.x + 14.0, r.min.y), pos2(r.max.x - 14.0, r.min.y)], Stroke::new(1.0_f32, pal.border));
                }
                divider = true;
                if resp.hovered() {
                    p.rect_filled(r.shrink(2.0), CornerRadius::same(8), pal.hover);
                }
                let icon = self.host_icon(h);
                paint_icon(p, Rect::from_center_size(pos2(r.min.x + 24.0, r.center().y), vec2(16.0, 16.0)), icon, &pal, if resp.hovered() { pal.hover } else { pal.surface });
                let g = p.layout_no_wrap(h.name.clone(), FontId::proportional(13.5), pal.ink);
                let name_w = g.size().x;
                p.galley(pos2(r.min.x + 42.0, r.center().y - g.size().y / 2.0), g, pal.ink);
                let running = s.data.as_ref().map_or(0, |d| d.vms.iter().filter(|v| v.host.as_deref() == Some(h.rref.as_str()) && v.power == PowerState::Running).count());
                let mf = frac((h.mem_total - h.mem_free).max(0), h.mem_total);
                // on the right: the memory in use; then, when there's room, the pool and its VMs
                let bar_w = (r.width() * 0.22).clamp(70.0, 140.0);
                let pct = format!("{}%", (mf * 100.0).round());
                p.text(pos2(r.max.x - 16.0, r.center().y), Align2::RIGHT_CENTER, &pct, FontId::proportional(12.5), pal.ink_soft);
                let bar = Rect::from_min_size(pos2(r.max.x - 56.0 - bar_w, r.center().y - 2.5), vec2(bar_w, 5.0));
                usage_bar(p, bar, mf, &pal);
                let detail = format!("{}  ·  {} VM{} running", s.name(), running, if running == 1 { "" } else { "s" });
                let room = bar.min.x - 20.0 - (r.min.x + 52.0 + name_w);
                if room > 60.0 {
                    let mut job = egui::text::LayoutJob::simple_singleline(detail, FontId::proportional(12.5), pal.ink_soft);
                    job.wrap = egui::text::TextWrapping { max_width: room, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                    let g = p.layout_job(job);
                    p.galley(pos2(r.min.x + 52.0 + name_w, r.center().y - g.size().y / 2.0), g, pal.ink_soft);
                }
                if resp.on_hover_text(format!("Memory in use: {} of {}", fmt_bytes((h.mem_total - h.mem_free).max(0)), fmt_bytes(h.mem_total))).clicked() {
                    out.push(Intent::Select(format!("host:{}:{}", s.id, h.rref)));
                }
                y += row_h;
            }
            for s in self.servers.iter().filter(|s| s.data.is_none()) {
                let r = Rect::from_min_size(pos2(list.min.x, y), vec2(list.width(), row_h));
                let p = ui.painter();
                if divider {
                    p.line_segment([pos2(r.min.x + 14.0, r.min.y), pos2(r.max.x - 14.0, r.min.y)], Stroke::new(1.0_f32, pal.border));
                }
                divider = true;
                paint_icon(p, Rect::from_center_size(pos2(r.min.x + 24.0, r.center().y), vec2(16.0, 16.0)), IconKind::ServerDown, &pal, pal.surface);
                p.text(pos2(r.min.x + 42.0, r.center().y), Align2::LEFT_CENTER, s.conn.hostname(), FontId::proportional(13.5), pal.ink);
                let what = if s.state == ConnState::Connecting { "Connecting…" } else { "Not connected" };
                p.text(pos2(r.max.x - 16.0, r.center().y), Align2::RIGHT_CENTER, what, FontId::proportional(12.5), pal.ink_soft);
                y += row_h;
            }

            // the latest things that happened
            ui.add_space(26.0);
            home_title(ui, "Recent activity", pad, &pal);
            let recent: Vec<&LogEntry> = self.log.iter().rev().take(6).collect();
            let (list, _) = ui.allocate_exact_size(vec2(full, recent.len().max(1) as f32 * 36.0), Sense::hover());
            let list = Rect::from_min_max(list.min + vec2(pad, 0.0), list.max - vec2(pad, 0.0));
            let p = ui.painter();
            p.rect(list, CornerRadius::same(10), pal.surface, Stroke::new(1.0_f32, pal.border), egui::StrokeKind::Middle);
            if recent.is_empty() {
                p.text(pos2(list.min.x + 16.0, list.center().y), Align2::LEFT_CENTER, "Nothing yet", FontId::proportional(13.0), pal.ink_soft);
            }
            for (i, e) in recent.iter().enumerate() {
                let r = Rect::from_min_size(pos2(list.min.x, list.min.y + i as f32 * 36.0), vec2(list.width(), 36.0));
                if i > 0 {
                    p.line_segment([pos2(r.min.x + 14.0, r.min.y), pos2(r.max.x - 14.0, r.min.y)], Stroke::new(1.0_f32, pal.border));
                }
                p.circle_filled(pos2(r.min.x + 20.0, r.center().y), 3.5, status_color(&e.status, &pal));
                let tg = p.layout_no_wrap(e.time.clone(), FontId::proportional(12.0), pal.ink_soft);
                let tw = tg.size().x;
                p.galley(pos2(r.max.x - 16.0 - tw, r.center().y - tg.size().y / 2.0), tg, pal.ink_soft);
                let mut job = egui::text::LayoutJob::simple_singleline(e.text.clone(), FontId::proportional(13.0), pal.ink);
                job.wrap = egui::text::TextWrapping { max_width: (r.width() - 70.0 - tw).max(20.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                let g = p.layout_job(job);
                p.galley(pos2(r.min.x + 34.0, r.center().y - g.size().y / 2.0), g, pal.ink);
            }

            // ways in
            ui.add_space(22.0);
            ui.horizontal(|ui| {
                ui.add_space(pad);
                ui.spacing_mut().item_spacing.x = 18.0;
                for (label, intent) in [("Connect to a server", Intent::AddServer), ("Try the demo server", Intent::Demo), ("About this app", Intent::About)] {
                    if ui.link(egui::RichText::new(label).color(pal.link)).clicked() {
                        out.push(intent);
                    }
                }
            });
            ui.add_space(20.0);
        });
    }

    /// Home with no servers at all: what the app does, and the ways to start.
    fn welcome(&self, ui: &mut Ui, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let avail = ui.available_rect_before_wrap();
        let col_w = avail.width().min(440.0) - 32.0;
        let top = avail.min.y + (avail.height() * 0.5 - 230.0).max(24.0);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_size(pos2(avail.center().x - col_w / 2.0, top), vec2(col_w, 420.0))).layout(egui::Layout::top_down(egui::Align::Center)));
        let ui = &mut child;
        // the picture spans about 3..168 across and 5..181 down from where it's drawn
        let (art, _) = ui.allocate_exact_size(vec2(172.0, 182.0), Sense::hover());
        paint_cloud(ui.painter(), art.min + vec2(-1.0, -4.0), &pal);
        ui.add_space(12.0);
        ui.label(egui::RichText::new("Welcome to Simple VM Manager").font(FontId::new(20.0, FontFamily::Name("bold".into()))).color(pal.ink));
        ui.add_space(8.0);
        ui.label(egui::RichText::new("Connect to a XenServer or XCP-ng server to see its pools, servers, virtual machines, storage and networks, and to use your VMs' consoles.").color(pal.ink_soft));
        ui.add_space(20.0);
        if dialog_button(ui, &pal, "connect", "Connect to a server", Look::Primary, true) {
            out.push(Intent::AddServer);
        }
        ui.add_space(10.0);
        if ui.link(egui::RichText::new("Try the demo server").color(pal.link)).clicked() {
            out.push(Intent::Demo);
        }
        ui.add_space(4.0);
        if ui.link(egui::RichText::new("About this app").color(pal.link)).clicked() {
            out.push(Intent::About);
        }
    }

    /// Every VM of every server; a click opens it.
    fn search_tab(&self, ui: &mut Ui, out: &mut Vec<Intent>) {
        let mut keys = vec![];
        let mut rows = vec![];
        for s in &self.servers {
            let Some(d) = &s.data else { continue };
            let mut vms: Vec<&VmInfo> = d.vms.iter().collect();
            vms.sort_by_key(|v| v.name.to_lowercase());
            for v in vms {
                keys.push(format!("vm:{}:{}", s.id, v.rref));
                rows.push(vec![
                    Cell::Icon(Self::vm_icon(s, v), v.name.clone()),
                    Cell::Text(v.power.label().into()),
                    Cell::Text(s.name()),
                    Cell::Text(v.host.as_deref().and_then(|h| d.host(h)).map(|h| h.name.clone()).unwrap_or_else(|| "—".into())),
                    Cell::Text(v.vcpus.to_string()),
                    Cell::Text(fmt_bytes(v.mem_dyn_max)),
                    Cell::Text(or(&v.ip, "—").into()),
                ]);
            }
        }
        if let Some(i) = self.table(ui, "vms", &["Name", "State", "Pool or server", "Running on", "CPUs", "Memory", "IP address"], &rows, true) {
            out.push(Intent::Select(keys[i].clone()));
        }
    }

    fn general_sections(&self, sel: &Node) -> Vec<(String, Vec<(String, String)>)> {
        let mut secs: Vec<(String, Vec<(String, String)>)> = vec![];
        fn row(a: &str, b: String) -> (String, String) {
            (a.to_string(), b)
        }
        let Some(s) = sel.sid.and_then(|id| self.server(id)) else { return secs };
        let Some(d) = &s.data else {
            let status = if s.state == ConnState::Connecting { "Connecting…" } else { "Not connected" };
            let mut g = vec![row("Server", s.conn.hostname()), row("Username", s.conn.username()), row("Status", status.into())];
            if let Some(e) = &s.error {
                g.push(row("Problem", e.clone()));
            }
            secs.push(("General".into(), g));
            return secs;
        };
        let r = sel.rref.as_deref().unwrap_or("");
        match sel.kind {
            Kind::Pool => {
                let master = d.hosts.iter().find(|h| h.is_master);
                let running = d.vms.iter().filter(|v| v.power == PowerState::Running).count();
                let issues = self.pool_issues(s);
                if !issues.is_empty() {
                    secs.push(("Needs attention".into(), issues));
                }
                let (n, up) = (d.hosts.len(), d.hosts.iter().filter(|h| h.is_up()).count());
                let state = match up {
                    k if k == n => if n == 1 { "On".to_string() } else { format!("On: all {} servers", n) },
                    0 => "No server is on".to_string(),
                    k => format!("{} of {} servers on", k, n),
                };
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|t| t.as_secs() as i64).unwrap_or(0);
                let on: Vec<&HostInfo> = d.hosts.iter().filter(|h| h.is_up()).collect();
                secs.push((
                    "General".into(),
                    vec![
                        row("Name", s.name()),
                        row("State", state),
                        row("Pool coordinator", master.map(|h| format!("{}  ({})", h.name, h.address)).unwrap_or_default()),
                        row("Version", d.versions().join(", ")),
                        row("License", d.license(now).map_or("None needed".to_string(), |l| l.0)),
                        row("Servers", n.to_string()),
                        row("Virtual machines", format!("{} ({} running)", d.vms.len(), running)),
                        row("Default storage", match d.default_sr.as_deref() {
                            None => "None".to_string(),
                            Some(r) => d.sr(r).map_or("Storage that no longer exists".to_string(), |x| x.name.clone()),
                        }),
                        row("CPUs", format!("{} in all", d.hosts.iter().map(|h| h.cpu_count).sum::<i64>())),
                        row("Memory", format!("{} in all, {} free", fmt_bytes(d.hosts.iter().map(|h| h.mem_total).sum()), fmt_bytes(on.iter().map(|h| h.mem_free).sum()))),
                    ],
                ));
                let status = format!("{:?}{}", s.state, s.error.as_ref().map(|e| format!(": {}", e)).unwrap_or_default());
                let mut c = vec![row("Connected to", s.conn.hostname()), row("Logged in as", s.conn.username()), row("Status", status)];
                // the certificate it's held to (pins.rs), to compare with the server's own screen
                if let Some(fp) = crate::pins::pinned(&s.conn.hostname()) {
                    c.push(row("Certificate (SHA-256)", crate::pins::shown(&fp)));
                }
                secs.push(("Connection".into(), c));
                secs.push(("Resources".into(), vec![row("Storage repositories", d.srs.len().to_string()), row("Networks", d.networks.len().to_string())]));
            }
            Kind::Host => {
                if let Some(h) = d.host(r) {
                    let running = d.vms.iter().filter(|v| v.host.as_deref() == Some(h.rref.as_str()) && v.power == PowerState::Running).count();
                    secs.push((
                        "General".into(),
                        vec![
                            row("Name", h.name.clone()),
                            row("Description", h.description.clone()),
                            row("Address", h.address.clone()),
                            row("Role", if h.is_master { "Pool coordinator".into() } else { "Pool member".into() }),
                            row(
                                "Status",
                                if !h.live {
                                    "Off".into()
                                } else if h.unreachable {
                                    "Not answering (the pool takes ten minutes to notice)".into()
                                } else {
                                    "On".into()
                                },
                            ),
                            row("Enabled", if h.enabled { "Yes".into() } else if h.in_maintenance() { "No (maintenance mode)".into() } else { "No".into() }),
                            row("Power on", match h.power_on_mode.as_str() {
                                "" => "Not set up (Power On sets Wake-on-LAN)".into(),
                                "wake-on-lan" => "Wake-on-LAN".into(),
                                m => m.to_string(),
                            }),
                            row("Version", h.version.clone()),
                            row("Running VMs", running.to_string()),
                            row("UUID", h.uuid.clone()),
                        ],
                    ));
                    secs.push(("CPUs".into(), vec![row("Count", h.cpu_count.to_string()), row("Model", h.cpu_model.clone())]));
                    secs.push(("Memory".into(), vec![row("Total", fmt_bytes(h.mem_total)), row("Free", fmt_bytes(h.mem_free))]));
                    // the VMs set to start when it does: those that belong with it, and on the
                    // coordinator those that can start on any server
                    let mut auto: Vec<&VmInfo> = d.vms.iter().filter(|v| v.auto_power_on && (v.home() == Some(h.rref.as_str()) || (v.home().is_none() && h.is_master))).collect();
                    auto.sort_by_key(|v| v.name.to_lowercase());
                    let starts = if auto.is_empty() {
                        vec![row("None", "A VM starts with its server when that's switched on in its Overview, under Startup".into())]
                    } else {
                        auto.iter().map(|v| row(&v.name, format!("{}{}", v.power.label(), if v.home().is_none() { "  ·  on any server in the pool" } else { "" }))).collect()
                    };
                    secs.push(("Starts with this server".into(), starts));
                }
            }
            Kind::Vm => {
                if let Some(v) = d.vm(r) {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|t| t.as_secs() as i64).unwrap_or(0);
                    let running = matches!(v.power, PowerState::Running | PowerState::Paused);
                    let mut g = vec![row("Name", v.name.clone())];
                    if !v.description.is_empty() {
                        g.push(row("Description", v.description.clone()));
                    }
                    if !v.tags.is_empty() {
                        g.push(row("Tags", v.tags.join(", ")));
                    }
                    if !v.folder.is_empty() {
                        g.push(row("Folder", v.folder.clone()));
                    }
                    g.push(row("Operating system", or(&v.os, "Unknown").into()));
                    if !v.kernel.is_empty() {
                        g.push(row("Kernel", v.kernel.clone()));
                    }
                    g.push(row("UUID", v.uuid.clone()));
                    secs.push(("General".into(), g));

                    let state = match (s.busy.get(&v.rref), d.host_down_for(v)) {
                        (Some(b), _) => b.0.clone(),
                        (None, Some(h)) => format!("Unknown: {} {} (it was {} there)", h.name, if h.live { "isn't answering" } else { "is off" }, v.power.label().to_lowercase()),
                        (None, None) => v.power.label().into(),
                    };
                    let mut st = vec![row("Power state", state)];
                    let host_name = |h: Option<&str>| h.and_then(|h| d.host(h)).map(|h| h.name.clone());
                    if running {
                        st.push(row("Running on", host_name(v.host.as_deref()).unwrap_or_default()));
                        if let Some(t) = v.started {
                            st.push(row("Up for", fmt_duration(now - t)));
                        }
                    } else {
                        st.push(row("Home server", host_name(v.home()).unwrap_or_else(|| "Any server in the pool".into())));
                    }
                    st.push(row(if v.ips.len() > 1 { "IP addresses" } else { "IP address" }, if v.ips.is_empty() { or(&v.ip, "None").into() } else { v.ips.join(", ") }));
                    let tools = match (v.tools_installed, v.tools.is_empty()) {
                        (false, _) => "Not installed".to_string(),
                        (true, true) => "Installed".to_string(),
                        (true, false) => format!("Installed ({})", v.tools),
                    };
                    st.push(row("Guest tools", tools));
                    secs.push(("Status".into(), st));

                    let cpus = if v.vcpus_max > v.vcpus { format!("{} (up to {})", v.vcpus, v.vcpus_max) } else { v.vcpus.to_string() };
                    let memory = if v.mem_dyn_min > 0 && v.mem_dyn_min < v.mem_dyn_max { format!("{} – {} (dynamic)", fmt_bytes(v.mem_dyn_min), fmt_bytes(v.mem_dyn_max)) } else { fmt_bytes(v.mem_dyn_max) };
                    let mut cm = vec![row("Virtual CPUs", cpus), row("Memory", memory)];
                    if v.mem_static_max > v.mem_dyn_max {
                        cm.push(row("Maximum memory", fmt_bytes(v.mem_static_max)));
                    }
                    if running && v.mem_actual > 0 {
                        cm.push(row("Memory now", fmt_bytes(v.mem_actual)));
                    }
                    secs.push(("CPU and memory".into(), cm));

                    let yes_no = |b: bool| if b { "Yes".to_string() } else { "No".to_string() };
                    let mut boot = vec![];
                    if !v.virt_mode.is_empty() {
                        boot.push(row("Virtualization", v.virt_mode.clone()));
                    }
                    if !v.firmware.is_empty() {
                        boot.push(row("Firmware", v.firmware.clone()));
                    }
                    if !v.secure_boot.is_empty() {
                        boot.push(row("Secure Boot", v.secure_boot.clone()));
                    }
                    if !v.boot_order.is_empty() {
                        boot.push(row("Boot order", v.boot_order.clone()));
                    }
                    boot.push(row("Starts with the server", yes_no(v.auto_power_on)));
                    boot.push(row("High availability", if v.ha.is_empty() { "Off".into() } else { v.ha.clone() }));
                    secs.push(("Boot and virtualization".into(), boot));

                    // each disk and DVD drive, at its position, and each network card
                    let mut dev = vec![];
                    for k in &v.disks {
                        let what = if k.kind == "Disk" {
                            format!("{}  ·  {}  ·  {}", or(&k.name, "Disk"), fmt_bytes(k.size), or(&k.sr_name, "unknown storage"))
                        } else if k.name.is_empty() || k.name == "(empty)" {
                            "Empty".to_string()
                        } else {
                            format!("{}  ·  {}", k.name, k.sr_name)
                        };
                        dev.push(row(&format!("{} {}", if k.kind == "Disk" { "Disk" } else { "DVD drive" }, k.device), what));
                    }
                    for n in &v.nics {
                        dev.push(row(&format!("Network card {}", n.device), format!("{}  ·  {}{}", or(&n.network, "no network"), n.mac, if n.ip.is_empty() { String::new() } else { format!("  ·  {}", n.ip) })));
                    }
                    dev.push(row("Snapshots", v.snapshots.len().to_string()));
                    secs.push(("Devices".into(), dev));
                }
            }
            Kind::Sr => {
                if let Some(x) = d.sr(r) {
                    let mut g = vec![row("Name", x.name.clone())];
                    if !x.description.is_empty() {
                        g.push(row("Description", x.description.clone()));
                    }
                    g.push(row("Type", if x.is_iso() { "ISO library".into() } else { x.kind.clone() }));
                    if !x.location.is_empty() {
                        g.push(row("Location", x.location.clone()));
                    }
                    if !x.device.is_empty() {
                        g.push(row("Device", x.device.clone()));
                    }
                    if !x.share.is_empty() {
                        g.push(row("Connection", x.share.clone()));
                    }
                    if x.is_iso() {
                        g.push(row("ISO files", x.files.len().to_string()));
                    }
                    g.push(row("Shared", if x.shared { "Yes".into() } else { "No".into() }));
                    if x.kind != "udev" {
                        g.push(row("Status", sr_status(d, x)));
                    }
                    g.push(row("UUID", x.uuid.clone()));
                    secs.push(("General".into(), g));
                    let pct = if x.size > 0 { format!(" ({}%)", 100 * x.used / x.size) } else { String::new() };
                    secs.push(("Size".into(), vec![row("Size", fmt_bytes(x.size)), row("Used", format!("{}{}", fmt_bytes(x.used), pct)), row("Free", fmt_bytes((x.size - x.used).max(0)))]));
                }
            }
            Kind::Template => {
                if let Some(t) = d.user_template(r) {
                    let mut g = vec![row("Name", t.name.clone())];
                    if !t.description.is_empty() {
                        g.push(row("Description", t.description.clone()));
                    }
                    g.push(row("Operating system", or(&t.os, "Unknown").into()));
                    g.push(row("UUID", t.uuid.clone()));
                    secs.push(("General".into(), g));
                    let memory = if t.mem_dyn_min > 0 && t.mem_dyn_min < t.mem_dyn_max { format!("{} – {} (dynamic)", fmt_bytes(t.mem_dyn_min), fmt_bytes(t.mem_dyn_max)) } else { fmt_bytes(t.mem_dyn_max) };
                    secs.push(("CPU and memory".into(), vec![row("Virtual CPUs", t.vcpus.to_string()), row("Memory", memory)]));
                    let mut dev = vec![];
                    for k in t.disks.iter().filter(|k| k.kind == "Disk") {
                        dev.push(row(&format!("Disk {}", k.device), format!("{}  ·  on {}", fmt_bytes(k.size), or(&k.sr_name, "unknown storage"))));
                    }
                    let mut nets: Vec<String> = t.nics.iter().map(|n| n.network.clone()).filter(|n| !n.is_empty()).collect();
                    nets.dedup();
                    dev.push(row("Network interfaces", if nets.is_empty() { t.nics.len().to_string() } else { format!("{}  ·  {}", t.nics.len(), nets.join(", ")) }));
                    let mut boot = vec![];
                    if !t.firmware.is_empty() {
                        boot.push(row("Firmware", t.firmware.clone()));
                    }
                    if !t.boot_order.is_empty() {
                        boot.push(row("Boot order", t.boot_order.clone()));
                    }
                    secs.push(("Devices".into(), dev));
                    if !boot.is_empty() {
                        secs.push(("Boot".into(), boot));
                    }
                }
            }
            Kind::Net => {
                if let Some(n) = d.net(r) {
                    secs.push((
                        "General".into(),
                        vec![row("Name", n.name.clone()), row("Description", n.description.clone()), row("Bridge", n.bridge.clone()), row("MTU", n.mtu.to_string()), row("UUID", n.uuid.clone())],
                    ));
                }
            }
            _ => {}
        }
        secs
    }

    /// The General tab: cards of details that fold, one under another, no wider than reads well.
    /// Clicking a value copies it.
    /// Its sections as cards, one under the other, in the middle 80% of the page (all of it in a
    /// narrow window).
    fn general(&self, ui: &mut Ui, sel: &Node, out: &mut Vec<Intent>) {
        let secs = self.general_sections(sel);
        self.cards(ui, &secs, "", out);
    }

    /// Sections as cards of label and value rows, each folding at its title; a value's click
    /// copies it. With `q` (lower case) searched for, every card is open and what's found marked.
    fn cards(&self, ui: &mut Ui, secs: &[(String, Vec<(String, String)>)], q: &str, out: &mut Vec<Intent>) {
        const HEAD: f32 = 38.0;
        const ROW: f32 = 25.0;
        let pal = self.pal;
        let mark = pal.accent.gamma_multiply(if pal.dark { 0.45 } else { 0.28 });
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            let full = ui.available_width();
            let gap = 12.0;
            let (x0, card_w) = details::card_span(full);
            let origin = ui.cursor().min + vec2(x0, 14.0);
            let mut total = 0.0;
            let mut cards = vec![];
            for (name, rows) in secs {
                let open = !q.is_empty() || self.section_open(name);
                let h = HEAD + if open { rows.len() as f32 * ROW + 10.0 } else { 0.0 };
                cards.push((Rect::from_min_size(origin + vec2(0.0, total), vec2(card_w, h)), name, rows, open));
                total += h + gap;
            }
            ui.allocate_exact_size(vec2(full, total + 24.0), Sense::hover());
            // one label column for every card (so the values line up), as wide as the widest label
            let key_font = FontId::proportional(12.5);
            let widest = secs.iter().flat_map(|(_, rows)| rows.iter()).map(|(k, _)| ui.painter().layout_no_wrap(k.clone(), key_font.clone(), pal.ink).size().x).fold(0.0, f32::max);
            let label_w = (widest + 28.0).clamp(100.0, (card_w * 0.42).clamp(100.0, 220.0));
        let title_font = FontId::new(13.5, FontFamily::Name("bold".into()));
            for (r, name, rows, open) in cards {
                let p = ui.painter().clone();
                p.rect(r, CornerRadius::same(8), pal.surface, Stroke::new(1.0_f32, pal.border), egui::StrokeKind::Middle);
                let head = Rect::from_min_size(r.min, vec2(r.width(), HEAD));
                let hresp = ui.interact(head, ui.id().with(("sec", name.as_str())), Sense::click());
                if hresp.hovered() {
                    let round = if open { CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 } } else { CornerRadius::same(8) };
                    p.rect_filled(head.shrink(1.0), round, pal.hover);
                }
                // what needs attention: its title with the dot its tab has
                let t = p.text(pos2(head.min.x + 16.0, head.center().y), Align2::LEFT_CENTER, name, title_font.clone(), pal.ink);
                if name == "Needs attention" {
                    p.circle_filled(pos2(t.max.x + 9.0, t.center().y), 3.5, pal.orange);
                }
                let c = pos2(head.max.x - 20.0, head.center().y);
                let chev = if open { vec![c + vec2(-4.0, -2.0), c + vec2(0.0, 2.0), c + vec2(4.0, -2.0)] } else { vec![c + vec2(-2.0, -4.0), c + vec2(2.0, 0.0), c + vec2(-2.0, 4.0)] };
                p.add(egui::Shape::line(chev, Stroke::new(1.4_f32, pal.ink_soft)));
                if hresp.clicked() && q.is_empty() {
                    out.push(Intent::Section(name.clone()));
                }
                if !open {
                    continue;
                }
                p.line_segment([pos2(r.min.x + 16.0, head.max.y), pos2(r.max.x - 16.0, head.max.y)], Stroke::new(1.0_f32, pal.border));
                let mut y = head.max.y + 5.0;
                let clip = ui.clip_rect();
                for (k, v) in rows {
                    let rr = Rect::from_min_size(pos2(r.min.x, y), vec2(r.width(), ROW));
                    // (only the rows in view are drawn: a record has hundreds)
                    if rr.max.y < clip.min.y || rr.min.y > clip.max.y {
                        y += ROW;
                        continue;
                    }
                    // (a long label, such as a VM's name, cut short: in full under the mouse)
                    let kg = p.layout_job(details::marked(k, q, key_font.clone(), pal.ink_soft, mark, label_w - 10.0));
                    let kr = Rect::from_min_size(pos2(r.min.x + 16.0, rr.center().y - kg.size().y / 2.0), kg.size());
                    if kg.elided {
                        ui.interact(kr, ui.id().with(("key", name.as_str(), k.as_str())), Sense::hover()).on_hover_text(k.as_str());
                    }
                    p.galley(kr.min, kg, pal.ink_soft);
                    let vx = r.min.x + 16.0 + label_w;
                    // a pool's License: a click looks into it (the License dialog), after its value
                    let license = k == "License" && (name == "General" || name == "Needs attention") && v != "None needed";
                    let room = r.max.x - 14.0 - vx - if license { 112.0 } else { 0.0 };
                    let g = p.layout_job(details::marked(v, q, FontId::proportional(13.0), pal.ink, mark, room));
                    let vr = Rect::from_min_size(pos2(vx, rr.center().y - g.size().y / 2.0), g.size());
                    p.galley(vr.min, g, pal.ink);
                    if license {
                        let lg = p.layout_no_wrap("Look into it  ›".to_string(), FontId::proportional(12.5), pal.link);
                        let at = pos2(vr.max.x + 14.0, rr.center().y - lg.size().y / 2.0);
                        if at.x + lg.size().x <= r.max.x - 10.0 {
                            let resp = ui.interact(Rect::from_min_size(at, lg.size()).expand(3.0), ui.id().with(("license", name.as_str())), Sense::click()).on_hover_text("What each server has, its license server, why it stands so, and what to do").on_hover_cursor(egui::CursorIcon::PointingHand);
                            p.galley(at, lg, pal.link);
                            if resp.clicked() {
                                out.push(Intent::License(None));
                            }
                        }
                    }
                    if !v.is_empty() {
                        let vresp = ui.interact(vr, ui.id().with(("val", name.as_str(), k.as_str())), Sense::click()).on_hover_text(format!("{}\nClick to copy", v));
                        if vresp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if vresp.clicked() {
                            ui.ctx().copy_text(v.clone());
                        }
                    }
                    y += ROW;
                }
            }
        });
    }

    /// A table: muted headings over a hairline, rows that light up under the mouse, cells cut short
    /// with "…"; in a wide window the columns spread out over all of it. Returns the row clicked,
    /// when `clickable`.
    fn table(&self, ui: &mut Ui, id: &str, headers: &[&str], rows: &[Vec<Cell>], clickable: bool) -> Option<usize> {
        self.table_with(ui, id, headers, rows, clickable, &mut |_, _, _, _, _| {})
    }

    /// A table whose `Cell::Custom` cells are drawn by `custom(ui, row, column, rect, row hovered)`.
    /// The row given to `table_pick` for it this frame is tinted (the one ticked).
    fn table_with(&self, ui: &mut Ui, id: &str, headers: &[&str], rows: &[Vec<Cell>], clickable: bool, custom: &mut dyn FnMut(&mut Ui, usize, usize, Rect, bool)) -> Option<usize> {
        let pal = self.pal;
        let (head_font, font) = (FontId::new(12.0, FontFamily::Name("bold".into())), FontId::proportional(13.0));
        let measure = |t: &str, f: &FontId| ui.painter().layout_no_wrap(t.to_string(), f.clone(), pal.ink).size().x;
        let mut widths: Vec<f32> = headers.iter().map(|h| measure(h, &head_font)).collect();
        for r in rows {
            for (i, c) in r.iter().enumerate().take(widths.len()) {
                let w = match c.plain() {
                    Cell::By(..) => 0.0,
                    Cell::Text(t) => measure(t, &font),
                    Cell::Usage(_, t) => 120.0 + measure(t, &font),
                    Cell::Status(t) => 16.0 + measure(t, &font),
                    Cell::Icon(_, t) => 24.0 + measure(t, &font),
                    Cell::Custom(w) => *w,
                };
                widths[i] = widths[i].max(w.min(380.0));
            }
        }
        let pad = 14.0;
        let mut widths: Vec<f32> = widths.iter().map(|w| w + 2.0 * pad).collect();
        let mut clicked = None;
        egui::ScrollArea::both().id_salt(id).auto_shrink([false; 2]).show(ui, |ui| {
            let avail = ui.available_width();
            let sum: f32 = widths.iter().sum();
            if sum < avail {
                // Room to spare (a wide window): the columns with words in them share it, each in
                // proportion to its width, as a web page's table does; a usage bar's column and a
                // column of buttons (no heading) keep theirs.
                let flex: Vec<usize> = (0..widths.len()).filter(|&i| !headers.get(i).map_or(true, |h| h.is_empty()) && !rows.iter().any(|r| matches!(r.get(i).map(Cell::plain), Some(Cell::Usage(..))))).collect();
                let base: f32 = flex.iter().map(|&i| widths[i]).sum();
                if base > 0.0 {
                    let grow = (avail - sum) / base;
                    for &i in &flex {
                        widths[i] += widths[i] * grow;
                    }
                } else if let Some(last) = widths.last_mut() {
                    *last += avail - sum;
                }
            } else {
                // Too wide (a narrow window): cut the widest columns short, their text ending in "…",
                // but not below 120 points, and never a usage bar's; only past that does the table
                // scroll sideways.
                let least = 120.0 + 2.0 * pad;
                let fixed: Vec<bool> = (0..widths.len()).map(|i| rows.iter().any(|r| matches!(r.get(i).map(Cell::plain), Some(Cell::Usage(..))))).collect();
                let mut over = sum - avail;
                while over > 0.5 {
                    let Some(wi) = (0..widths.len()).filter(|&i| !fixed[i] && widths[i] > least).max_by(|&a, &b| widths[a].total_cmp(&widths[b])) else { break };
                    let next = (0..widths.len()).filter(|&i| widths[i] < widths[wi]).map(|i| widths[i]).fold(least, f32::max);
                    let cut = over.min(widths[wi] - least).min((widths[wi] - next).max(1.0));
                    widths[wi] -= cut;
                    over -= cut;
                }
            }
            // widths the user set by dragging a header's edge (for this table, this session)
            let set_id = egui::Id::new(("column-widths", id));
            let mut set: Vec<Option<f32>> = ui.data(|d| d.get_temp(set_id)).unwrap_or_default();
            set.resize(widths.len(), None);
            for (w, s) in widths.iter_mut().zip(&set) {
                if let Some(s) = s {
                    *w = *s;
                }
            }
            let sum: f32 = widths.iter().sum();
            if sum < avail && set.iter().any(|s| s.is_some()) {
                if let Some(last) = widths.last_mut() {
                    *last += avail - sum;
                }
            }
            let total_w = widths.iter().sum::<f32>();
            let (head_h, row_h) = (32.0, 34.0);
            ui.add_space(4.0);
            let (area, _) = ui.allocate_exact_size(vec2(total_w, head_h + rows.len().max(1) as f32 * row_h), Sense::hover());
            let xs: Vec<f32> = widths.iter().scan(area.min.x, |x, w| {
                let at = *x;
                *x += w;
                Some(at)
            }).collect();
            let p = ui.painter().clone();
            // a click on a heading sorts by its column: up, then down, then as it came
            let sort_id = egui::Id::new(("table-sort", id));
            let mut sort: Option<(usize, bool)> = ui.data(|d| d.get_temp(sort_id)).flatten();
            for (i, h) in headers.iter().enumerate() {
                let sortable = !h.is_empty() && rows.iter().any(|r| r.get(i).and_then(Cell::key).is_some());
                let cell = Rect::from_min_size(pos2(xs[i] + 4.0, area.min.y), vec2((widths[i] - 8.0).max(1.0), head_h));
                let resp = if sortable { Some(ui.interact(cell, ui.id().with((id, "head", i)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand)) } else { None };
                let hot = resp.as_ref().map_or(false, |r| r.hovered());
                let t = p.text(pos2(xs[i] + pad, area.min.y + head_h / 2.0), Align2::LEFT_CENTER, *h, head_font.clone(), if hot { pal.ink } else { pal.ink_soft });
                if let Some((_, up)) = sort.filter(|s| s.0 == i) {
                    let c = pos2(t.max.x + 9.0, t.center().y);
                    let pts = if up { vec![c + vec2(-3.5, 2.0), c + vec2(3.5, 2.0), c + vec2(0.0, -2.5)] } else { vec![c + vec2(-3.5, -2.0), c + vec2(3.5, -2.0), c + vec2(0.0, 2.5)] };
                    p.add(egui::Shape::convex_polygon(pts, pal.accent, Stroke::NONE));
                }
                if resp.map_or(false, |r| r.clicked()) {
                    sort = match sort {
                        Some((c, true)) if c == i => Some((i, false)),
                        Some((c, false)) if c == i => None,
                        _ => Some((i, true)),
                    };
                    ui.data_mut(|d| d.insert_temp(sort_id, sort));
                }
            }
            // the rows in that order (those with nothing to sort by last, either way)
            let mut order: Vec<usize> = (0..rows.len()).collect();
            if let Some((col, up)) = sort {
                let keys: Vec<Option<SortKey>> = rows.iter().map(|r| r.get(col).and_then(Cell::key)).collect();
                order.sort_by(|&a, &b| match (&keys[a], &keys[b]) {
                    (Some(x), Some(y)) => {
                        let o = key_order(x, y);
                        if up { o } else { o.reverse() }
                    }
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                });
            }
            // each column's right edge in the header can be dragged to resize it (a double click
            // gives it back its own width)
            for i in 0..widths.len().saturating_sub(1) {
                let x = xs[i] + widths[i];
                let grip = Rect::from_min_max(pos2(x - 4.0, area.min.y + 4.0), pos2(x + 4.0, area.min.y + head_h - 4.0));
                let resp = ui.interact(grip, ui.id().with((id, "grip", i)), Sense::click_and_drag()).on_hover_cursor(egui::CursorIcon::ResizeColumn);
                if resp.hovered() || resp.dragged() {
                    p.line_segment([pos2(x, grip.min.y), pos2(x, grip.max.y)], Stroke::new(2.0_f32, pal.accent));
                } else {
                    p.line_segment([pos2(x, grip.min.y + 4.0), pos2(x, grip.max.y - 4.0)], Stroke::new(1.0_f32, pal.border));
                }
                // the width from where the drag began (the same however often a frame is laid out)
                let from_id = ui.id().with((id, "grip-from", i));
                if resp.drag_started() {
                    if let Some(at) = resp.interact_pointer_pos() {
                        ui.data_mut(|d| d.insert_temp(from_id, (widths[i], at.x)));
                    }
                }
                if resp.dragged() {
                    if let (Some((base, from)), Some(at)) = (ui.data(|d| d.get_temp::<(f32, f32)>(from_id)), resp.interact_pointer_pos()) {
                        set[i] = Some((base + at.x - from).max(48.0));
                        ui.data_mut(|d| d.insert_temp(set_id, set.clone()));
                    }
                }
                if resp.double_clicked() {
                    set[i] = None;
                    ui.data_mut(|d| d.insert_temp(set_id, set.clone()));
                }
            }
            p.line_segment([pos2(area.min.x, area.min.y + head_h - 0.5), pos2(area.max.x, area.min.y + head_h - 0.5)], Stroke::new(1.0_f32, pal.border));
            // a tick box over a column of them (see `table_head_tick`): ticks every row, or none
            let head_tick: Option<Ticked> = ui.data(|d| d.get_temp(egui::Id::new(("table-head-tick", id)))).flatten();
            if let (Some(state), Some(&x0), Some(true)) = (head_tick, xs.first(), headers.first().map(|h| h.is_empty())) {
                let b = Rect::from_center_size(pos2(x0 + pad + 9.0, area.min.y + head_h / 2.0), vec2(16.0, 16.0));
                let tip = if state == Ticked::All { "Untick them all" } else { "Tick them all" };
                let resp = ui.interact(b.expand(4.0), ui.id().with((id, "head-tick")), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip);
                paint_tick_box(&p, b, state, resp.hovered(), &pal);
                if resp.clicked() {
                    ui.data_mut(|d| d.insert_temp(egui::Id::new(("table-head-ticked", id)), true));
                }
            }
            if rows.is_empty() {
                p.text(pos2(area.min.x + pad, area.min.y + head_h + row_h / 2.0), Align2::LEFT_CENTER, "Nothing to show", font.clone(), pal.ink_soft);
            }
            let picked: Vec<usize> = ui.data(|d| d.get_temp(egui::Id::new(("table-picked", id)))).unwrap_or_default();
            // (each row is known by where it is in `rows`, wherever it's shown)
            for (di, &ri) in order.iter().enumerate() {
                let r = &rows[ri];
                let rr = Rect::from_min_size(pos2(area.min.x, area.min.y + head_h + di as f32 * row_h), vec2(total_w, row_h));
                let resp = ui.interact(rr, ui.id().with((id, ri)), if clickable { Sense::click() } else { Sense::hover() });
                // (the pointer may be on a button in the row, which then counts as hovered instead)
                let hot = resp.hovered() || ui.rect_contains_pointer(rr);
                if picked.contains(&ri) {
                    let tint = if pal.dark { 0.18 } else { 0.10 } + if hot { 0.06 } else { 0.0 };
                    p.rect_filled(rr.shrink2(vec2(2.0, 2.0)), CornerRadius::same(6), pal.accent.gamma_multiply(tint));
                } else if hot {
                    p.rect_filled(rr.shrink2(vec2(2.0, 2.0)), CornerRadius::same(6), pal.hover);
                } else if di > 0 {
                    p.line_segment([pos2(rr.min.x + pad, rr.min.y), pos2(rr.max.x - pad, rr.min.y)], Stroke::new(1.0_f32, pal.border.gamma_multiply(0.6)));
                }
                if resp.clicked() {
                    clicked = Some(ri);
                }
                for (i, c) in r.iter().enumerate().take(widths.len()) {
                    let mut x = xs[i] + pad;
                    let room = widths[i] - 2.0 * pad;
                    let cy = rr.center().y;
                    let text = match c.plain() {
                        Cell::By(..) => continue,
                        Cell::Text(t) => t,
                        Cell::Usage(f, t) => {
                            usage_bar(&p, Rect::from_min_size(pos2(x, cy - 2.5), vec2(110.0, 5.0)), *f, &pal);
                            x += 120.0;
                            t
                        }
                        Cell::Status(t) => {
                            p.circle_filled(pos2(x + 4.0, cy), 3.5, status_color(t, &pal));
                            x += 16.0;
                            t
                        }
                        Cell::Icon(k, t) => {
                            paint_icon(&p, Rect::from_center_size(pos2(x + 8.0, cy), vec2(16.0, 16.0)), *k, &pal, if hot { pal.hover } else { pal.window });
                            x += 24.0;
                            t
                        }
                        Cell::Custom(_) => {
                            custom(ui, ri, i, Rect::from_min_size(pos2(x, rr.min.y), vec2(room, row_h)), hot);
                            continue;
                        }
                    };
                    let mut job = egui::text::LayoutJob::simple_singleline(text.clone(), font.clone(), pal.ink);
                    job.wrap = egui::text::TextWrapping { max_width: (room - (x - xs[i] - pad)).max(10.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                    let g = p.layout_job(job);
                    p.galley(pos2(x, cy - g.size().y / 2.0), g, pal.ink);
                }
            }
        });
        clicked
    }

    fn storage(&self, ui: &mut Ui, sel: &Node) {
        let Some(d) = sel.sid.and_then(|id| self.server(id)).and_then(|s| s.data.as_ref()) else { return };
        if sel.kind == Kind::Vm {
            let rows = sel
                .rref
                .as_deref()
                .and_then(|r| d.vm(r))
                .map(|v| v.disks.iter().map(|k| vec![k.device.clone(), k.name.clone(), if k.size > 0 { fmt_bytes(k.size) } else { "—".into() }, k.sr_name.clone(), k.kind.clone()]).collect())
                .unwrap_or_default();
            self.table(ui, "disks", &["Position", "Name", "Size", "Storage", "Type"], &text_rows(rows), false);
        } else {
            // A server's own storage and the shared storage; the Shared Storage folder only the latter.
            let owner = match sel.kind {
                Kind::Host => sel.rref.clone(),
                Kind::Folder => Some(String::new()),
                _ => None,
            };
            let rows = d
                .srs
                .iter()
                .filter(|x| !x.is_empty_drive())
                .filter(|x| match &owner {
                    None => true,
                    Some(h) => x.host.as_deref().and_then(|xh| d.host(xh)).map_or(true, |xh| !h.is_empty() && xh.rref == *h),
                })
                .map(|x| {
                    // a drive with a disc in it is always "full": just its size
                    let usage = if x.kind == "udev" {
                        Cell::Text(fmt_bytes(x.size))
                    } else if x.size > 0 {
                        Cell::Usage((x.used as f32 / x.size as f32).clamp(0.0, 1.0), format!("{} of {}", fmt_bytes(x.used), fmt_bytes(x.size)))
                    } else {
                        Cell::Text("—".into())
                    };
                    vec![Cell::Text(x.name.clone()), Cell::Text(x.kind.clone()), usage, Cell::Text(fmt_bytes((x.size - x.used).max(0))), Cell::Text(if x.shared { "Yes".into() } else { "No".into() })]
                })
                .collect::<Vec<_>>();
            self.table(ui, "srs", &["Name", "Type", "Used", "Free", "Shared"], &rows, false);
        }
    }

    fn networking(&self, ui: &mut Ui, sel: &Node) {
        let Some(d) = sel.sid.and_then(|id| self.server(id)).and_then(|s| s.data.as_ref()) else { return };
        if sel.kind == Kind::Vm {
            let rows = sel
                .rref
                .as_deref()
                .and_then(|r| d.vm(r))
                .map(|v| v.nics.iter().map(|n| vec![n.device.clone(), n.mac.clone(), n.network.clone(), or(&n.ip, "—").to_string()]).collect())
                .unwrap_or_default();
            self.table(ui, "nics", &["Device", "MAC address", "Network", "IP address"], &text_rows(rows), false);
        } else {
            let rows = d.networks.iter().map(|n| vec![n.name.clone(), n.bridge.clone(), n.mtu.to_string(), n.description.clone()]).collect();
            self.table(ui, "nets", &["Name", "Bridge", "MTU", "Description"], &text_rows(rows), false);
        }
    }

    /// An ISO library's discs, each with its description and a pencil to edit it there and then.
    fn iso_files(&mut self, ui: &mut Ui, sel: &Node, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let Some((s, x)) = self.sr_of(sel) else { return };
        let (sid, sr, files) = (s.id, x.rref.clone(), x.files.clone());
        let total: i64 = files.iter().map(|f| f.size).sum();
        ui.add_space(10.0);
        let count = format!("{} ISO file{}  ·  {}", files.len(), if files.len() == 1 { "" } else { "s" }, fmt_bytes(total));
        ui.label(egui::RichText::new(count).color(pal.ink_soft));
        ui.label(egui::RichText::new("If your file isn't in the list below, try rescanning the folder.").size(12.0).color(pal.ink_faint));
        if let Some(u) = self.uploads.get(&sr) {
            ui.add_space(8.0);
            self.upload_card(ui, &sr, u, out);
        }
        let rows = files.into_iter().map(|file| IsoRow { sid, sr: sr.clone(), lib: None, file }).collect();
        self.iso_table(ui, "isos", rows, out);
    }

    /// ISO files in a table: each one's name, (in the list of every library) its library, size,
    /// description with a pencil to edit it there and then, and at the end New VM and the bin.
    fn iso_table(&mut self, ui: &mut Ui, id: &str, files: Vec<IsoRow>, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let with_lib = files.iter().any(|f| f.lib.is_some());
        let font = FontId::proportional(13.0);
        let measure = |t: &str| ui.painter().layout_no_wrap(t.to_string(), font.clone(), pal.ink).size().x;
        let rows: Vec<Vec<Cell>> = files
            .iter()
            .map(|r| {
                let f = &r.file;
                let editing = self.iso_edit.as_ref().map_or(false, |e| e.vdi == f.vdi);
                let desc_w = if editing { 240.0 } else { (measure(&f.description) + 34.0).min(380.0) };
                let mut cells = vec![Cell::Icon(IconKind::IsoSr, f.name.clone())];
                if let Some(lib) = &r.lib {
                    cells.push(Cell::by_text(lib, Cell::Custom(measure(lib).min(260.0))));
                }
                let desc = if f.description.trim().is_empty() { Cell::Custom(desc_w) } else { Cell::by_text(&f.description, Cell::Custom(desc_w)) };
                cells.extend([Cell::Text(fmt_bytes(f.size)), desc, Cell::Custom(56.0)]);
                cells
            })
            .collect();
        let headers: &[&str] = if with_lib { &["Name", "Library", "Size", "Description", ""] } else { &["Name", "Size", "Description", ""] };
        let (lib_col, end_col) = if with_lib { (Some(1), 4) } else { (None, 3) };
        let mut edit = self.iso_edit.take();
        let (mut close, mut save, mut delete, mut new_from, mut go) = (false, None, None, None, None);
        let (saving, deleting) = (&self.iso_saving, &self.iso_deleting);
        self.table_with(ui, id, headers, &rows, false, &mut |ui, row, col, r, hot| {
            let IsoRow { sid, sr, lib, file: f } = &files[row];
            let gone = deleting.contains(&f.vdi);
            if Some(col) == lib_col {
                // the library, a link to its page
                let resp = ui.interact(r, ui.id().with(("lib", row)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Open this library");
                let text = lib.clone().unwrap_or_default();
                let mut job = egui::text::LayoutJob::simple_singleline(text, font.clone(), if resp.hovered() { pal.accent } else { pal.ink });
                job.wrap = egui::text::TextWrapping { max_width: r.width().max(10.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                let g = ui.painter().layout_job(job);
                ui.painter().galley(pos2(r.min.x, r.center().y - g.size().y / 2.0), g, pal.ink);
                if resp.clicked() {
                    go = Some(format!("sr:{}:{}", sid, sr));
                }
                return;
            }
            if col == end_col {
                // the bin, at the row's end: faint, red under the mouse; off while a running VM holds the disc
                if gone {
                    return;
                }
                // a new VM that installs from this ISO
                let nb = Rect::from_center_size(pos2(r.max.x - 43.0, r.center().y), vec2(26.0, 26.0));
                let nresp = ui.interact(nb, ui.id().with(("newvm", &f.vdi)), Sense::click()).on_hover_text("Create a VM that installs from this ISO");
                if nresp.hovered() {
                    ui.painter().rect_filled(nb, CornerRadius::same(5), pal.border);
                }
                paint_glyph(ui.painter(), Rect::from_center_size(nb.center(), vec2(16.0, 16.0)), "newvm", if nresp.hovered() { pal.accent } else if hot { pal.ink_soft } else { pal.ink_faint });
                if nresp.clicked() {
                    new_from = Some((*sid, f.vdi.clone()));
                }
                let held = f.held_by();
                let can = f.can_delete && held.is_empty();
                let b = Rect::from_center_size(pos2(r.max.x - 13.0, r.center().y), vec2(26.0, 26.0));
                let resp = ui.interact(b, ui.id().with(("delete", &f.vdi)), if can { Sense::click() } else { Sense::hover() });
                let tip = if !held.is_empty() {
                    format!("In the DVD drive of {}, which is running: eject it there before deleting it", held.join(", "))
                } else if !f.can_delete {
                    "The server doesn't allow deleting this file right now".to_string()
                } else {
                    "Delete this file from the share".to_string()
                };
                let resp = resp.on_hover_text(tip);
                if can && resp.hovered() {
                    ui.painter().rect_filled(b, CornerRadius::same(5), pal.red.gamma_multiply(if pal.dark { 0.25 } else { 0.12 }));
                }
                let colour = if !can {
                    pal.ink_faint.gamma_multiply(0.45)
                } else if resp.hovered() {
                    pal.red
                } else if hot {
                    pal.ink_soft
                } else {
                    pal.ink_faint
                };
                paint_glyph(ui.painter(), Rect::from_center_size(b.center(), vec2(16.0, 16.0)), "trash", colour);
                if resp.clicked() {
                    delete = Some((*sid, sr.clone(), f.vdi.clone()));
                }
                return;
            }
            if gone {
                ui.painter().text(pos2(r.min.x, r.center().y), Align2::LEFT_CENTER, "Deleting…", font.clone(), pal.ink_faint);
                return;
            }
            if let Some(e) = edit.as_mut().filter(|e| e.vdi == f.vdi) {
                // a text box, then Save and Cancel; Enter saves, Esc cancels
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(r).layout(egui::Layout::left_to_right(egui::Align::Center)));
                child.spacing_mut().item_spacing.x = 4.0;
                let field = text_field(&mut child, &pal, &mut e.text, (r.width() - 64.0).clamp(80.0, 520.0), false);
                if e.focus {
                    field.request_focus();
                    e.focus = false;
                }
                let enter = field.lost_focus() && child.input(|i| i.key_pressed(Key::Enter));
                let ok = flat_button(&mut child, "check", "Save", Some(pal.green), true, true, &pal).clicked();
                let cancel = flat_button(&mut child, "close", "Cancel", None, true, true, &pal).clicked() || child.input(|i| i.key_pressed(Key::Escape));
                if ok || enter {
                    let text = e.text.trim().to_string();
                    if text != f.description {
                        save = Some((*sid, sr.clone(), f.vdi.clone(), f.name.clone(), text));
                    }
                }
                close |= ok || enter || cancel;
                return;
            }
            // the description (or the one being saved, faded), then the pencil
            let pending = saving.get(&f.vdi);
            let (text, col) = match pending {
                Some(t) => (t.as_str(), pal.ink_faint),
                None if f.description.is_empty() => ("—", pal.ink_faint),
                None => (f.description.as_str(), pal.ink),
            };
            let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font.clone(), col);
            job.wrap = egui::text::TextWrapping { max_width: (r.width() - 34.0).max(10.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
            let g = ui.painter().layout_job(job);
            let end = r.min.x + g.size().x;
            ui.painter().galley(pos2(r.min.x, r.center().y - g.size().y / 2.0), g, col);
            if pending.is_some() {
                return;
            }
            let b = Rect::from_center_size(pos2(end + 19.0, r.center().y), vec2(26.0, 26.0));
            let resp = ui.interact(b, ui.id().with(("describe", &f.vdi)), Sense::click()).on_hover_text("Edit the description");
            if resp.hovered() {
                ui.painter().rect_filled(b, CornerRadius::same(5), pal.border);
            }
            paint_glyph(ui.painter(), Rect::from_center_size(b.center(), vec2(16.0, 16.0)), "edit", if hot { pal.ink_soft } else { pal.ink_faint });
            if resp.clicked() {
                edit = Some(IsoEdit { vdi: f.vdi.clone(), text: f.description.clone(), focus: true });
            }
        });
        self.iso_edit = if close { None } else { edit };
        if let Some((sid, sr, vdi, name, text)) = save {
            out.push(Intent::SaveDescription(sid, sr, vdi, name, text));
        }
        if let Some((sid, sr, vdi)) = delete {
            out.push(Intent::AskDeleteIso(sid, sr, vdi));
        }
        if let Some((sid, vdi)) = new_from {
            out.push(Intent::NewVm(Some(sid), Some(vdi)));
        }
        if let Some(key) = go {
            out.push(Intent::Select(key));
        }
    }

    /// Where a file dropped on the window goes: the ISO library selected, or on the ISO Library
    /// page the only library there is (pool id, library, its name).
    fn drop_library(&self, sel: &Node) -> Option<(u32, String, String)> {
        if let Some((s, x)) = self.sr_of(sel).filter(|(_, x)| x.is_iso()) {
            return Some((s.id, x.rref.clone(), x.name.clone()));
        }
        if sel.kind != Kind::Root || self.tab != Tab::IsoLibrary {
            return None;
        }
        match self.iso_libraries().as_slice() {
            [(sid, _, x)] => Some((*sid, x.rref.clone(), x.name.clone())),
            _ => None,
        }
    }

    /// Every connected pool's ISO libraries: (pool id, pool name, library), the pools in their
    /// order, each one's libraries by name.
    fn iso_libraries(&self) -> Vec<(u32, String, SrInfo)> {
        let mut out = vec![];
        for s in &self.servers {
            let Some(d) = &s.data else { continue };
            let mut libs: Vec<&SrInfo> = d.srs.iter().filter(|x| x.is_iso()).collect();
            libs.sort_by_key(|x| x.name.to_lowercase());
            out.extend(libs.into_iter().map(|x| (s.id, s.name(), x.clone())));
        }
        out
    }

    /// All servers' ISO Library page: every pool's ISO libraries, where each one is and how it's
    /// doing (a click opens it), then every ISO file in them, by name, with its library. New ISO
    /// Library, Upload and Rescan are next to the tabs.
    fn iso_library_page(&mut self, ui: &mut Ui, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let libs = self.iso_libraries();
        let pools = libs.iter().map(|l| l.0).collect::<HashSet<_>>().len();
        ui.add_space(10.0);
        if libs.is_empty() {
            ui.label(egui::RichText::new("No ISO library yet").color(pal.ink_soft));
            let text = "An ISO library is a shared folder with installation discs (.iso files), on a NAS or a Windows computer: your servers mount it to install new VMs from. Add one with New ISO Library.";
            ui.add(egui::Label::new(egui::RichText::new(text).size(12.0).color(pal.ink_faint)).wrap());
            return;
        }
        let count: usize = libs.iter().map(|l| l.2.files.len()).sum();
        let total: i64 = libs.iter().flat_map(|l| l.2.files.iter()).map(|f| f.size).sum();
        let head = format!(
            "{} ISO file{}  ·  {}  ·  in {} librar{}",
            count,
            if count == 1 { "" } else { "s" },
            fmt_bytes(total),
            libs.len(),
            if libs.len() == 1 { "y" } else { "ies" }
        );
        ui.label(egui::RichText::new(head).color(pal.ink_soft));
        ui.label(egui::RichText::new("If your file isn't in the list below, rescan its library.").size(12.0).color(pal.ink_faint));
        for (_, _, x) in &libs {
            if let Some(u) = self.uploads.get(&x.rref) {
                ui.add_space(8.0);
                self.upload_card(ui, &x.rref, u, out);
            }
        }
        ui.add_space(12.0);
        self.library_cards(ui, &libs, pools > 1, out);
        ui.add_space(8.0);
        // each file's library, when there's more than the one on the card above
        let several = libs.len() > 1;
        let mut rows: Vec<IsoRow> = libs
            .iter()
            .flat_map(|(sid, pool, x)| {
                let lib = if pools > 1 { format!("{}  ·  {}", x.name, pool) } else { x.name.clone() };
                x.files.iter().map(move |f| IsoRow { sid: *sid, sr: x.rref.clone(), lib: several.then(|| lib.clone()), file: f.clone() })
            })
            .collect();
        rows.sort_by_key(|r| r.file.name.to_lowercase());
        self.iso_table(ui, "all-isos", rows, out);
    }

    /// Next to the ISO Library page's tabs: Upload (into which library, when there are several),
    /// Rescan (every library) and New ISO Library.
    fn iso_library_actions(&self, ui: &mut Ui, free: Rect, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let libs = self.iso_libraries();
        // the ones that can take a file now: mounted, nothing under way
        let ready: Vec<&(u32, String, SrInfo)> = libs
            .iter()
            .filter(|(sid, _, x)| {
                let mounted = self.server(*sid).and_then(|s| s.data.as_ref()).map_or(false, |d| d.sr_trouble(x).is_none());
                mounted && !self.sr_busy.contains(&x.rref) && !self.uploads.get(&x.rref).map_or(false, Upload::active)
            })
            .collect();
        let busy = libs.iter().any(|l| self.sr_busy.contains(&l.2.rref));
        let pools = libs.iter().map(|l| l.0).collect::<HashSet<_>>().len();
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(free).layout(egui::Layout::right_to_left(egui::Align::Center)));
        child.spacing_mut().item_spacing.x = 4.0;
        let need = flat_button_width(&child, "New ISO Library") + flat_button_width(&child, "Working…") + flat_button_width(&child, "Upload") + 16.0 + SEP_W;
        let compact = free.width() < need;
        let has_pool = self.servers.iter().any(|s| s.data.is_some());
        if flat_button(&mut child, "plus", "New ISO Library", Some(pal.accent), has_pool, compact, &pal).on_hover_text("Add a shared folder with .iso files, from a Windows or NFS share").clicked() {
            out.push(Intent::NewIsoLibrary);
        }
        if !libs.is_empty() {
            let tip = "Look for ISO files added to or removed from every library";
            if flat_button(&mut child, "rescan", if busy { "Working…" } else { "Rescan" }, None, !busy && !ready.is_empty(), compact, &pal).on_hover_text(tip).clicked() {
                out.extend(ready.iter().map(|(sid, _, x)| Intent::RescanSr(*sid, x.rref.clone())));
            }
            let tip = if ready.is_empty() { "No library can take a file now" } else { "Add an .iso file from this computer or from a link on the web" };
            let up = flat_button(&mut child, "upload", "Upload", None, !ready.is_empty(), compact, &pal).on_hover_text(tip).on_disabled_hover_text(tip);
            let menu = child.id().with("upload-to");
            if up.clicked() {
                match ready.as_slice() {
                    [(sid, _, x)] => out.push(Intent::Upload(*sid, x.rref.clone())),
                    _ => {}
                }
            }
            // into which library
            crate::menus::list(menu, up.clicked() && ready.len() > 1, &up, |ui| {
                ui.set_min_width(200.0);
                ui.label(egui::RichText::new("Upload to").size(12.0).color(pal.ink_soft));
                for (sid, pool, x) in &ready {
                    let label = if pools > 1 { format!("{}  ·  {}", x.name, pool) } else { x.name.clone() };
                    if ui.button(label).clicked() {
                        out.push(Intent::Upload(*sid, x.rref.clone()));
                    }
                }
            });
        }
        vsep(&mut child, &pal);
    }

    /// The libraries side by side, each a card: its icon (how it's doing), its name, where it is,
    /// and how many files it has (or that it isn't mounted); a click opens it.
    fn library_cards(&self, ui: &mut Ui, libs: &[(u32, String, SrInfo)], name_pool: bool, out: &mut Vec<Intent>) {
        let pal = self.pal;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 10.0);
            let w = ((ui.available_width() - 20.0) / 3.0).clamp(220.0, 300.0).min(ui.available_width());
            for (sid, pool, x) in libs {
                let Some(d) = self.server(*sid).and_then(|s| s.data.as_ref()) else { continue };
                let (r, resp) = ui.allocate_exact_size(vec2(w, 58.0), Sense::click());
                let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                let p = ui.painter();
                let bg = if resp.hovered() { pal.hover } else { pal.surface };
                p.rect(r, CornerRadius::same(10), bg, Stroke::new(1.0_f32, pal.border.gamma_multiply(0.7)), egui::StrokeKind::Middle);
                paint_icon(p, Rect::from_min_size(r.min + vec2(14.0, 13.0), vec2(16.0, 16.0)), sr_icon(d, x, self.sr_busy.contains(&x.rref)), &pal, bg);
                let trouble = d.sr_trouble_words(x, unix_now());
                let files = x.files.len();
                let (state, col) = match trouble {
                    Some(t) => (t.to_string(), pal.red),
                    None => (format!("{} file{}", files, if files == 1 { "" } else { "s" }), pal.ink_soft),
                };
                let st = p.text(pos2(r.max.x - 14.0, r.min.y + 21.0), Align2::RIGHT_CENTER, &state, FontId::proportional(12.5), col);
                let (g, _) = overview::fit(p, &x.name, FontId::new(14.0, FontFamily::Name("bold".into())), pal.ink, (st.min.x - r.min.x - 50.0).max(30.0));
                p.galley(pos2(r.min.x + 38.0, r.min.y + 21.0 - g.size().y / 2.0), g, pal.ink);
                let place = [x.location.as_str(), if name_pool { pool.as_str() } else { "" }].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("  ·  ");
                let place = if place.is_empty() { x.share.clone() } else { place };
                let (g, _) = overview::fit(p, &place, FontId::proportional(12.0), pal.ink_faint, r.width() - 52.0);
                p.galley(pos2(r.min.x + 38.0, r.min.y + 40.0 - g.size().y / 2.0), g, pal.ink_faint);
                let tip = [x.name.clone(), x.location.clone(), x.share.clone()].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
                if resp.on_hover_text(tip).clicked() {
                    out.push(Intent::Select(format!("sr:{}:{}", sid, x.rref)));
                }
            }
        });
    }

    /// All servers' VM Storage page: every pool's storage for VMs' disks, where it is, its kind,
    /// how full it is, which one is the pool's default (Make Default on the others); a click opens
    /// one. A pool with no shared storage is told what that costs. New VM Storage is next to the
    /// tabs.
    fn vm_storage_page(&mut self, ui: &mut Ui, out: &mut Vec<Intent>) {
        let pal = self.pal;
        struct Store {
            sid: u32,
            pool: String,
            x: SrInfo,
            /// Where it is in words (its server and disk, or its share), and in full for its tooltip.
            place: String,
            full: String,
            default: bool,
            trouble: Option<&'static str>,
        }
        let mut stores: Vec<Store> = vec![];
        let mut unshared: Vec<String> = vec![];
        for s in &self.servers {
            let Some(d) = &s.data else { continue };
            let mut mine: Vec<Store> = d
                .srs
                .iter()
                .filter(|x| !x.is_iso() && x.kind != "udev")
                .map(|x| {
                    let server = x.host.as_deref().and_then(|h| d.host(h)).map_or(String::new(), |h| h.name.clone());
                    let (place, full) = if x.shared || x.host.is_none() {
                        (or(&x.location, "Every server").to_string(), [x.location.as_str(), x.share.as_str()].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n"))
                    } else {
                        let disk = device_words(&x.device);
                        let place = [server.as_str(), disk.as_str()].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("  ·  ");
                        (place, [server.clone(), x.device.replace(',', "\n")].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n"))
                    };
                    Store {
                        sid: s.id,
                        pool: s.name(),
                        place,
                        full,
                        default: d.default_sr.as_deref() == Some(x.rref.as_str()),
                        trouble: d.sr_trouble_words(x, unix_now()),
                        x: x.clone(),
                    }
                })
                .collect();
            // shared first, then each server's, by name
            mine.sort_by_key(|t| (!t.x.shared, t.place.to_lowercase(), t.x.name.to_lowercase()));
            if d.hosts.len() > 1 && !mine.iter().any(|t| t.x.shared) {
                unshared.push(s.name());
            }
            stores.extend(mine);
        }
        let pools = stores.iter().map(|t| t.sid).collect::<HashSet<_>>().len();
        ui.add_space(10.0);
        let (used, size) = stores.iter().filter(|t| t.trouble.is_none()).fold((0i64, 0i64), |(u, z), t| (u + t.x.used, z + t.x.size));
        let head = format!("{} storage{} for VMs' disks  ·  {} of {} used", stores.len(), if stores.len() == 1 { "" } else { "s" }, fmt_bytes(used), fmt_bytes(size));
        ui.label(egui::RichText::new(head).color(pal.ink_soft));
        let hint = match unshared.as_slice() {
            [] => "The default storage is where new VMs' disks go, and what suspending and moving VMs use.".to_string(),
            [one] if pools <= 1 => format!("'{}' has no shared storage: a VM moves to another server only by copying its disks. New VM Storage adds an NFS folder that all its servers share.", one),
            names => format!("{} have no shared storage: a VM moves to another server only by copying its disks. New VM Storage adds an NFS folder that all of a pool's servers share.", names.iter().map(|n| format!("'{}'", n)).collect::<Vec<_>>().join(", ")),
        };
        ui.add(egui::Label::new(egui::RichText::new(hint).size(12.0).color(pal.ink_faint)).wrap());
        ui.add_space(6.0);
        let font = FontId::proportional(13.0);
        let measure = |t: &str| ui.painter().layout_no_wrap(t.to_string(), font.clone(), pal.ink).size().x;
        let rows: Vec<Vec<Cell>> = stores
            .iter()
            .map(|t| {
                let usage = match t.trouble {
                    Some(why) => Cell::Text(why.to_string()),
                    None if t.x.size > 0 => Cell::Usage((t.x.used as f32 / t.x.size as f32).clamp(0.0, 1.0), format!("{} of {}", fmt_bytes(t.x.used), fmt_bytes(t.x.size))),
                    None => Cell::Text("—".into()),
                };
                let mut cells = vec![Cell::by_text(&t.x.name, Cell::Custom(24.0 + measure(&t.x.name)))];
                if pools > 1 {
                    cells.push(Cell::Text(t.pool.clone()));
                }
                // the last: Default on the pool's default, Make Default on the others under the mouse
                cells.extend([Cell::Text(sr_kind_words(&t.x)), Cell::by_text(&t.place, Cell::Custom(measure(&t.place).min(300.0))), usage, Cell::Custom(104.0)]);
                cells
            })
            .collect();
        let headers: &[&str] = if pools > 1 { &["Name", "Pool", "Type", "Where", "Used", ""] } else { &["Name", "Type", "Where", "Used", ""] };
        let end = headers.len() - 1;
        let place_col = if pools > 1 { 3 } else { 2 };
        let mut make: Option<(u32, String)> = None;
        let clicked = self.table_with(ui, "all-srs", headers, &rows, true, &mut |ui, row, col, r, hot| {
            let t = &stores[row];
            let Some(d) = self.server(t.sid).and_then(|s| s.data.as_ref()) else { return };
            if col == 0 {
                // its icon and its name
                paint_icon(ui.painter(), Rect::from_min_size(pos2(r.min.x, r.center().y - 8.0), vec2(16.0, 16.0)), sr_icon(d, &t.x, false), &pal, if hot { pal.hover } else { pal.window });
                let (g, _) = overview::fit(ui.painter(), &t.x.name, font.clone(), pal.ink, (r.width() - 24.0).max(20.0));
                ui.painter().galley(pos2(r.min.x + 24.0, r.center().y - g.size().y / 2.0), g, pal.ink);
            } else if col == place_col {
                // where it is, cut short to fit; all of it (the disk's whole path) under the mouse
                let (g, _) = overview::fit(ui.painter(), &t.place, font.clone(), pal.ink, r.width().max(20.0));
                let hit = Rect::from_min_size(pos2(r.min.x, r.center().y - g.size().y / 2.0), g.size());
                ui.painter().galley(hit.min, g, pal.ink);
                if !t.full.is_empty() {
                    ui.interact(hit, ui.id().with(("place", row)), Sense::hover()).on_hover_text(&t.full);
                }
            } else if col == end && t.default {
                let tip = "The pool's default storage: new VMs' disks, suspended VMs' memory and crash dumps go here";
                let w = host_overview::pill(ui.painter(), &pal, pos2(r.min.x, r.center().y), "Default", pal.green);
                ui.interact(Rect::from_min_size(pos2(r.min.x, r.center().y - 9.0), vec2(w, 18.0)), ui.id().with(("default", row)), Sense::hover()).on_hover_text(tip);
            } else if col == end && t.trouble.is_none() && t.x.size > 0 {
                // Make Default: faint till the row's under the mouse
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(r.expand2(vec2(8.0, 0.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
                let tip = "Make this the pool's default storage: for new VMs' disks, suspended VMs' memory and crash dumps (moving a running VM's disks uses it too)";
                if hot && flat_button(&mut child, "check", "Make Default", Some(pal.green), true, false, &pal).on_hover_text(tip).clicked() {
                    make = Some((t.sid, t.x.rref.clone()));
                }
            }
        });
        if let Some((sid, sr)) = make {
            out.push(Intent::MakeDefaultSr(sid, sr));
        } else if let Some(i) = clicked {
            out.push(Intent::Select(format!("sr:{}:{}", stores[i].sid, stores[i].x.rref)));
        }
    }

    /// A VM's snapshot schedule, in a box over its snapshots (as the alerts at a page's top): its
    /// name, when it runs, how many it keeps and when it last ran, or what went wrong; at its end,
    /// Run now, Edit and Remove (off it) as icons. Blue while it runs as it should; orange when
    /// it's paused or its last run failed; grey on none, with Schedule….
    fn schedule_box(&self, ui: &mut Ui, sid: u32, vm: &str, x: Option<&ScheduleInfo>, others: &[String], off: Option<&str>, out: &mut Vec<Intent>) {
        let pal = self.pal;
        // its times on this computer's clock
        let shift = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.schedule_shift()).unwrap_or(0);
        let news = x.and_then(|x| self.schedule_news(sid).remove(&x.rref));
        let failed = x.and_then(|x| crate::vmss::failure(x, news.as_ref()));
        let warn = x.map_or(false, |x| !x.enabled) || failed.is_some();
        // (fill, edge, the second line's ink)
        let (fill, edge, soft) = match (x.is_some(), warn, pal.dark) {
            (false, _, _) => (pal.surface, pal.border, pal.ink_soft),
            (true, true, true) => (Color32::from_rgb(42, 36, 27), Color32::from_rgb(91, 67, 32), Color32::from_rgb(182, 169, 143)),
            (true, true, false) => (Color32::from_rgb(255, 247, 222), Color32::from_rgb(236, 200, 128), Color32::from_rgb(120, 92, 40)),
            (true, false, true) => (Color32::from_rgb(25, 36, 52), Color32::from_rgb(42, 72, 112), Color32::from_rgb(150, 170, 198)),
            (true, false, false) => (Color32::from_rgb(237, 244, 254), Color32::from_rgb(176, 204, 240), Color32::from_rgb(68, 96, 138)),
        };
        let removing = self.sched_busy.contains(&format!("off:{}:{}", sid, vm));
        let running = x.map_or(false, |x| self.sched_busy.contains(&format!("run:{}", x.rref)));
        egui::Frame::NONE.fill(fill).corner_radius(CornerRadius::same(12)).inner_margin(egui::Margin::symmetric(14, 10)).edge(Stroke::new(1.0_f32, edge)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let (r, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                let clock = match (x.is_some(), warn) {
                    (false, _) => pal.ink_faint,
                    (true, true) => pal.orange,
                    (true, false) => pal.accent,
                };
                paint_glyph(ui.painter(), r, "clock", clock);
                // the buttons' room at the end
                let room = (ui.available_width() - if x.is_some() { 3.0 * 30.0 + 10.0 } else { flat_button_width(ui, "Schedule…") + 10.0 }).max(120.0);
                ui.vertical(|ui| {
                    ui.set_max_width(room);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let bold = FontId::new(13.5, FontFamily::Name("bold".into()));
                    match x {
                        Some(x) => {
                            ui.label(egui::RichText::new(format!("On the schedule '{}'", x.name)).font(bold).color(pal.ink));
                            let mut line = format!("{}  ·  {}", x.shifted(shift).summary(), crate::vmss::last_ran(x));
                            if !x.enabled {
                                line = format!("Paused: it takes no snapshots  ·  {}", x.shifted(shift).summary());
                            }
                            ui.add(egui::Label::new(egui::RichText::new(line).size(12.5).color(soft)).wrap());
                            if let Some(n) = failed {
                                let when = fmt_when(n.time, unix_now(), local_offset(n.time)).to_lowercase();
                                ui.add(egui::Label::new(egui::RichText::new(format!("Its run {} failed: {}", when, n.text)).size(12.5).color(pal.red)).wrap());
                            }
                            if running {
                                ui.label(egui::RichText::new("Taking its snapshots now…").size(12.5).color(soft));
                            }
                        }
                        None => {
                            ui.label(egui::RichText::new("No snapshot schedule").font(bold).color(pal.ink));
                            ui.label(egui::RichText::new("Only the snapshots you take.").size(12.5).color(soft));
                        }
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    match x {
                        Some(x) => {
                            let free = !removing && !running;
                            let tip = format!("Take it off '{}': no more snapshots taken by themselves. The snapshots it took stay, and so does the schedule{}.", x.name, if others.is_empty() { "" } else { ", for its other VMs" });
                            if crate::vmss::glyph_button(ui, &pal, "close", &tip, true, free) {
                                out.push(Intent::Unschedule(sid, vm.to_string()));
                            }
                            if crate::vmss::glyph_button(ui, &pal, "edit", "Edit its schedule: when it runs, how many it keeps, its VMs…", false, free) {
                                out.push(Intent::EditSchedule(sid, x.rref.clone()));
                            }
                            let tip = match crate::vmss::run_off(x) {
                                Some(why) => why.to_string(),
                                None if others.is_empty() => "Run it now: a snapshot of this VM, as at its times".to_string(),
                                None => format!("Run it now: a snapshot of this VM and of {}, as at its times", crate::vmss::names_of(others)),
                            };
                            if crate::vmss::glyph_button(ui, &pal, "camera", &tip, false, free && crate::vmss::run_off(x).is_none()) {
                                out.push(Intent::RunSchedule(sid, x.rref.clone()));
                            }
                            if removing || running {
                                ui.add(crate::shown::Spinner::new().size(13.0));
                            }
                        }
                        None => {
                            let tip = off.unwrap_or("Put it on a snapshot schedule: it takes snapshots by itself and keeps the last few");
                            if flat_button(ui, "clock", "Schedule…", Some(pal.accent), off.is_none(), false, &pal).on_hover_text(tip).clicked() {
                                out.push(Intent::PickSchedule(sid, vec![vm.to_string()]));
                            }
                        }
                    }
                });
            });
        });
    }

    /// The Snapshots tab: a VM's snapshots, the newest first, each with a tick box, when it was
    /// taken, what it holds and a description that's edited in place. Over the list, labelled
    /// buttons act on the ones ticked: with one, Revert, New VM, Make Template, Export, Delete;
    /// with several, Export and Delete (each of them, one after the other). The one the VM's
    /// current state comes from says "Now". Taking one is the camera by the power buttons (and
    /// here, while there are none).
    fn snapshots_tab(&mut self, ui: &mut Ui, sel: &Node, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let Some((s, _, v)) = self.vm_of(sel) else { return };
        let (sid, vref, snaps, parent) = (s.id, v.rref.clone(), v.snapshots.clone(), v.parent.clone());
        let doing = s.busy.get(&v.rref).map(|b| b.0.clone());
        let gone = self.vm_of(sel).map_or(false, |(_, d, v)| d.host_down_for(v).is_some());
        let can_take = v.can_snapshot() && doing.is_none() && !gone;
        let whole = v.whole_disk().is_some();
        // the snapshot schedule it's on (and its other VMs' names), and why the pool can't have
        // them, if it can't
        let (sched, others, sched_off) = self.vm_of(sel).map_or((None, vec![], None), |(_, d, v)| {
            let x = v.schedule.as_deref().and_then(|r| d.schedules.iter().find(|x| x.rref == r)).cloned();
            let others: Vec<String> = x.as_ref().map(|x| x.vms.iter().filter(|r| **r != v.rref).filter_map(|r| d.vm(r).map(|o| o.name.clone())).collect()).unwrap_or_default();
            (x, others, d.schedules_off.clone())
        });
        ui.add_space(10.0);
        if let Some(what) = &doing {
            ui.horizontal(|ui| {
                ui.add(crate::shown::Spinner::new().size(14.0));
                ui.label(egui::RichText::new(what.as_str()).color(pal.ink_soft));
            });
            ui.add_space(4.0);
        }
        self.schedule_box(ui, sid, &vref, sched.as_ref(), &others, sched_off.as_deref(), out);
        ui.add_space(2.0);
        if snaps.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.set_max_width(420.0);
                ui.label(egui::RichText::new("No snapshots yet").size(15.0).color(pal.ink));
                ui.add_space(4.0);
                ui.add(egui::Label::new(egui::RichText::new("A snapshot keeps this VM's disks (and, if you like, its memory) as they are now, so you can come back to this moment later.").color(pal.ink_soft)).wrap());
                ui.add_space(10.0);
                if flat_button(ui, "camera", "Take Snapshot…", Some(pal.accent), can_take, false, &pal).clicked() {
                    out.push(Intent::TakeSnapshot(sid, vref.clone()));
                }
                if whole {
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(egui::RichText::new(format!("{}.", WHOLE_DISK_TIP)).size(12.5).color(pal.ink_soft)).wrap());
                }
            });
            return;
        }
        // the ones ticked, as listed (those of another VM, gone or being deleted aren't), and the
        // buttons over the list that act on them: on one, all of them; on several, Export and Delete
        let deleting = &self.snap_deleting;
        self.snap_picks.retain(|r| snaps.iter().any(|x| x.rref == *r) && !deleting.contains(r));
        let picked: Vec<SnapshotInfo> = snaps.iter().filter(|x| self.snap_picks.contains(&x.rref)).cloned().collect();
        let one = (picked.len() == 1).then(|| picked[0].clone());
        let refs: Vec<String> = picked.iter().map(|x| x.rref.clone()).collect();
        let n = picked.len();
        // (their labels in full, shorter in a narrower window, and on two lines in a narrow one:
        // always with their words)
        // (New Snapshot first, for the VM, needing no tick; a hairline, then the ones that act
        // on the ticked snapshot)
        const FULL: [&str; 6] = ["New Snapshot…", "Revert…", "New VM…", "Make Template…", "Export to a File…", "Delete…"];
        const SHORT: [&str; 6] = ["New Snapshot", "Revert", "New VM", "Template", "Export", "Delete"];
        let need = |l: &[&str; 6]| l.iter().map(|l| flat_button_width(ui, l)).sum::<f32>() + 6.0 * 7.0 + 2.0 * 9.0;
        let room = ui.available_width();
        let labels = if room >= need(&FULL) { FULL } else { SHORT };
        let one_line = room >= need(&SHORT);
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.set_min_height(28.0);
            ui.spacing_mut().item_spacing.x = 6.0;
            let busy = doing.is_some();
            let ok = one.is_some() && !busy;
            let disks = ok && one.as_ref().map_or(false, |x| !x.memory);
            // why one is off: nothing ticked, several (for those that take one), the VM busy, or
            // (New VM, Make Template) its memory
            let tip = |t: &str| -> String {
                if n == 0 {
                    "Tick a snapshot in the list first".into()
                } else if busy {
                    format!("Wait until the VM is done: {}", doing.as_deref().unwrap_or_default())
                } else {
                    t.into()
                }
            };
            let just_one = |t: &str| -> String {
                if n > 1 { format!("This takes one snapshot: tick just one ({} are ticked)", n) } else { tip(t) }
            };
            let memory = |what: &str, t: &str| -> String {
                if ok && !disks { format!("{} come from snapshots of the disks only (this one holds its memory too)", what) } else { just_one(t) }
            };
            // (a hairline between groups; on a line of its own, no hairline)
            let hairline = |ui: &mut Ui| {
                if one_line {
                    let (bar, _) = ui.allocate_exact_size(vec2(3.0, 26.0), Sense::hover());
                    ui.painter().line_segment([pos2(bar.center().x, bar.min.y + 5.0), pos2(bar.center().x, bar.max.y - 5.0)], Stroke::new(1.0_f32, pal.border));
                }
            };
            let take_tip = if busy {
                format!("Wait until the VM is done: {}", doing.as_deref().unwrap_or_default())
            } else if gone {
                "Not now: its server isn't there".into()
            } else if whole {
                WHOLE_DISK_TIP.into()
            } else if !can_take {
                "This VM can't have a snapshot taken now".into()
            } else {
                "Take a snapshot of the VM as it is now".into()
            };
            if flat_button(ui, "camera", labels[0], Some(pal.accent), can_take, false, &pal).on_hover_text(take_tip).clicked() {
                out.push(Intent::TakeSnapshot(sid, vref.clone()));
            }
            hairline(ui);
            // (reverting deletes the disks the VM has now, which the pool can't do with a server's
            // whole disk: it would stop halfway)
            let revert_tip = if whole { "The VM has a server's whole disk: take it off first (its data stays), then revert".to_string() } else { just_one("Put the VM back as it was when this snapshot was taken (it asks first)") };
            if flat_button(ui, "revert", labels[1], Some(pal.orange), ok && !whole, false, &pal).on_hover_text(revert_tip).clicked() {
                out.extend(one.as_ref().map(|x| Intent::AskRevert(sid, x.rref.clone())));
            }
            if flat_button(ui, "newvm", labels[2], Some(pal.accent), disks, false, &pal).on_hover_text(memory("New VMs", "A new VM from this snapshot: its disks as they were then")).clicked() {
                out.extend(one.as_ref().map(|x| Intent::NewVmFromSnapshot(sid, x.rref.clone())));
            }
            if flat_button(ui, "template", labels[3], Some(pal.accent), disks, false, &pal).on_hover_text(memory("Templates", "A template from this snapshot")).clicked() {
                out.extend(one.as_ref().map(|x| Intent::MakeTemplate(sid, x.rref.clone())));
            }
            let export_tip = if n > 1 { format!("Save these {} snapshots on this computer, each in a .xva file of its own", n) } else { "Save this snapshot in a .xva file on this computer".into() };
            if flat_button(ui, "download", labels[4], Some(pal.accent), n > 0 && !busy, false, &pal).on_hover_text(tip(&export_tip)).clicked() {
                out.push(if n == 1 { Intent::ExportVm(sid, refs[0].clone()) } else { Intent::ExportSnapshots(sid, refs.clone()) });
            }
            // (a hairline, then the one that takes them away)
            hairline(ui);
            let delete_tip = match n {
                0 => tip(""),
                1 => "Delete this snapshot, with its copies of the disks (it asks first)".into(),
                _ => format!("Delete these {} snapshots, with their copies of the disks (it asks first)", n),
            };
            if flat_button(ui, "trash", labels[5], Some(pal.red), n > 0, false, &pal).on_hover_text(delete_tip).clicked() {
                out.push(if n == 1 { Intent::AskDeleteSnapshot(sid, refs[0].clone()) } else { Intent::AskDeleteSnapshots(sid, refs.clone()) });
            }
        });
        // how many, and what to do (with one ticked, what Revert does; with several, which buttons
        // act on them)
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let mut count = format!("{} snapshot{}", snaps.len(), if snaps.len() == 1 { "" } else { "s" });
            if n > 0 {
                count.push_str(&format!("  ·  {} ticked", n));
            }
            ui.label(egui::RichText::new(count).size(12.0).color(pal.ink_soft));
            let hint = match (n, snaps.len()) {
                (1, _) => "·  Revert puts the VM back as it was then; what changed since is lost.".to_string(),
                (0, 1) => "·  Tick it to use Revert and the buttons after it.".to_string(),
                (0, _) => "·  Tick one to use Revert and the buttons after it, or several to export or delete them at once.".to_string(),
                (_, _) => "·  Export and Delete act on each of them, one after the other; the others take just one.".to_string(),
            };
            ui.label(egui::RichText::new(hint).size(12.0).color(pal.ink_faint));
        });
        let now = unix_now();
        let offset = local_offset(now);
        let font = FontId::proportional(13.0);
        let measure = |t: &str| ui.painter().layout_no_wrap(t.to_string(), font.clone(), pal.ink).size().x;
        const PILL: f32 = 42.0;
        // the tick box and the name always show: in a narrower window "Holds" goes (a memory module
        // after the time instead), then the description (shown over the name instead)
        #[derive(Clone, Copy, PartialEq)]
        enum Col {
            Tick,
            Name,
            Taken,
            Holds,
            Description,
        }
        let avail = ui.available_width();
        let cols: Vec<Col> = if avail >= 620.0 {
            vec![Col::Tick, Col::Name, Col::Taken, Col::Holds, Col::Description]
        } else if avail >= 460.0 {
            vec![Col::Tick, Col::Name, Col::Taken, Col::Description]
        } else {
            vec![Col::Tick, Col::Name, Col::Taken]
        };
        let headers: Vec<&str> = cols
            .iter()
            .map(|c| match c {
                Col::Name => "Name",
                Col::Taken => "Taken",
                Col::Holds => "Holds",
                Col::Description => "Description",
                Col::Tick => "",
            })
            .collect();
        let rows: Vec<Vec<Cell>> = snaps
            .iter()
            .map(|x| {
                cols.iter()
                    .map(|c| match c {
                        Col::Tick => Cell::Custom(18.0),
                        Col::Name => Cell::by_text(&x.name, Cell::Custom(24.0 + measure(&x.name) + if parent.as_deref() == Some(x.rref.as_str()) { PILL + 8.0 } else { 0.0 })),
                        Col::Taken => {
                            let when = x.time.map(|t| fmt_when(t, now, offset)).unwrap_or_else(|| "—".into());
                            let c = Cell::Custom(measure(&when) + if x.memory && !cols.contains(&Col::Holds) { 26.0 } else { 0.0 });
                            match x.time {
                                Some(t) => Cell::by_num(t as f64, c),
                                None => c,
                            }
                        }
                        Col::Holds => Cell::Text(if x.memory { "Disks and memory" } else { "Disks" }.into()),
                        Col::Description => {
                            let editing = self.snap_edit.as_ref().map_or(false, |e| e.vdi == x.rref);
                            let c = Cell::Custom(if editing { 240.0 } else { (measure(&x.description) + 34.0).min(380.0) });
                            if x.description.trim().is_empty() { c } else { Cell::by_text(&x.description, c) }
                        }
                    })
                    .collect()
            })
            .collect();
        let mut edit = self.snap_edit.take();
        let (mut close, mut save, mut tick) = (false, None, None);
        let (saving, deleting) = (&self.snap_saving, &self.snap_deleting);
        let (with_description, with_holds) = (cols.contains(&Col::Description), cols.contains(&Col::Holds));
        let on = refs.clone();
        table_pick(ui, "snaps", snaps.iter().enumerate().filter(|(_, x)| on.contains(&x.rref)).map(|(i, _)| i).collect());
        // (and a tick box over theirs, to tick them all or none)
        let live = snaps.iter().filter(|x| !self.snap_deleting.contains(&x.rref)).count();
        table_head_tick(ui, "snaps", if n == 0 { Ticked::None } else if n >= live { Ticked::All } else { Ticked::Some });
        let clicked = self.table_with(ui, "snaps", &headers, &rows, true, &mut |ui, row, col, r, hot| {
            let x = &snaps[row];
            let gone = deleting.contains(&x.rref);
            let p = ui.painter().clone();
            let current = parent.as_deref() == Some(x.rref.as_str());
            if cols[col] == Col::Tick {
                // its tick box (square: several can be ticked)
                if gone {
                    return;
                }
                let b = Rect::from_center_size(pos2(r.min.x + 9.0, r.center().y), vec2(16.0, 16.0));
                let resp = ui.interact(b.expand(4.0), ui.id().with(("pick", &x.rref)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                paint_tick_box(&p, b, if on.contains(&x.rref) { Ticked::All } else { Ticked::None }, resp.hovered() || hot, &pal);
                if resp.clicked() {
                    tick = Some(x.rref.clone());
                }
                return;
            }
            if cols[col] == Col::Name {
                // the camera (a clock on one its schedule took), the name (cut short if need
                // be), and "Now" on the one the VM's current state comes from
                let icon = Rect::from_min_size(pos2(r.min.x, r.center().y - 8.0), vec2(16.0, 16.0));
                if x.scheduled {
                    paint_glyph(&p, icon, "clock", pal.accent);
                    ui.interact(icon, ui.id().with(("auto", &x.rref)), Sense::hover()).on_hover_text("Taken by its snapshot schedule, which deletes it once it has more than it keeps");
                } else {
                    paint_icon(&p, icon, IconKind::Snapshot, &pal, pal.window);
                }
                let colour = if gone { pal.ink_faint } else { pal.ink };
                let mut job = egui::text::LayoutJob::simple_singleline(x.name.clone(), font.clone(), colour);
                job.wrap = egui::text::TextWrapping { max_width: (r.width() - 24.0 - if current { PILL + 8.0 } else { 0.0 }).max(20.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                let g = p.layout_job(job);
                let end = r.min.x + 24.0 + g.size().x;
                p.galley(pos2(r.min.x + 24.0, r.center().y - g.size().y / 2.0), g, colour);
                if !with_description && !x.description.is_empty() {
                    ui.interact(Rect::from_min_max(r.min, pos2(end, r.max.y)), ui.id().with(("name", &x.rref)), Sense::hover()).on_hover_text(x.description.as_str());
                }
                if current {
                    let pill = Rect::from_min_size(pos2(end + 8.0, r.center().y - 9.0), vec2(PILL, 18.0));
                    p.rect_filled(pill, CornerRadius::same(9), pal.accent.gamma_multiply(if pal.dark { 0.3 } else { 0.15 }));
                    p.text(pill.center(), Align2::CENTER_CENTER, "Now", FontId::proportional(11.5), pal.accent);
                    ui.interact(pill, ui.id().with(("now", &x.rref)), Sense::hover()).on_hover_text("The VM's current state comes from this snapshot");
                }
                return;
            }
            if cols[col] == Col::Taken {
                // when, then (with no Holds column) a memory module on one that holds its memory
                let when = x.time.map(|t| fmt_when(t, now, offset)).unwrap_or_else(|| "—".into());
                let chip = x.memory && !with_holds;
                let mut job = egui::text::LayoutJob::simple_singleline(when, font.clone(), pal.ink);
                job.wrap = egui::text::TextWrapping { max_width: (r.width() - if chip { 26.0 } else { 0.0 }).max(20.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                let g = p.layout_job(job);
                let end = r.min.x + g.size().x;
                p.galley(pos2(r.min.x, r.center().y - g.size().y / 2.0), g, pal.ink);
                if chip {
                    let m = Rect::from_center_size(pos2(end + 16.0, r.center().y), vec2(16.0, 16.0));
                    paint_glyph(&p, m, "memory", pal.ink_soft);
                    ui.interact(m.expand(3.0), ui.id().with(("mem", &x.rref)), Sense::hover()).on_hover_text("Holds its memory too: reverting resumes the VM where it was");
                }
                return;
            }
            // the description
            if gone {
                p.text(pos2(r.min.x, r.center().y), Align2::LEFT_CENTER, "Deleting…", font.clone(), pal.ink_faint);
                return;
            }
            if let Some(e) = edit.as_mut().filter(|e| e.vdi == x.rref) {
                // a text box, then Save and Cancel; Enter saves, Esc cancels
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(r).layout(egui::Layout::left_to_right(egui::Align::Center)));
                child.spacing_mut().item_spacing.x = 4.0;
                let field = text_field(&mut child, &pal, &mut e.text, (r.width() - 64.0).clamp(80.0, 520.0), false);
                if e.focus {
                    field.request_focus();
                    e.focus = false;
                }
                let enter = field.lost_focus() && child.input(|i| i.key_pressed(Key::Enter));
                let ok = flat_button(&mut child, "check", "Save", Some(pal.green), true, true, &pal).clicked();
                let cancel = flat_button(&mut child, "close", "Cancel", None, true, true, &pal).clicked() || child.input(|i| i.key_pressed(Key::Escape));
                if ok || enter {
                    let text = e.text.trim().to_string();
                    if text != x.description {
                        save = Some((x.rref.clone(), text));
                    }
                }
                close |= ok || enter || cancel;
                return;
            }
            let pending = saving.get(&x.rref);
            let (text, col) = match pending {
                Some(t) => (t.as_str(), pal.ink_faint),
                None if x.description.is_empty() => ("—", pal.ink_faint),
                None => (x.description.as_str(), pal.ink),
            };
            let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font.clone(), col);
            job.wrap = egui::text::TextWrapping { max_width: (r.width() - 34.0).max(10.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
            let g = p.layout_job(job);
            let end = r.min.x + g.size().x;
            p.galley(pos2(r.min.x, r.center().y - g.size().y / 2.0), g, col);
            if pending.is_some() {
                return;
            }
            let b = Rect::from_center_size(pos2(end + 19.0, r.center().y), vec2(26.0, 26.0));
            let resp = ui.interact(b, ui.id().with(("describe", &x.rref)), Sense::click()).on_hover_text("Edit the description");
            if resp.hovered() {
                p.rect_filled(b, CornerRadius::same(5), pal.border);
            }
            paint_glyph(&p, Rect::from_center_size(b.center(), vec2(16.0, 16.0)), "edit", if hot { pal.ink_soft } else { pal.ink_faint });
            if resp.clicked() {
                edit = Some(IsoEdit { vdi: x.rref.clone(), text: x.description.clone(), focus: true });
            }
        });
        self.snap_edit = if close { None } else { edit };
        if let Some((snap, text)) = save {
            out.push(Intent::SaveSnapshotDescription(sid, snap, text));
        }
        // a click on its box (or on its row with Ctrl, ⌘ on a Mac) ticks it or unticks it, the
        // others staying as they are; a click elsewhere on its row ticks it alone (or unticks it,
        // if it was the only one); the box in the heading ticks them all, or none
        let picks = &mut self.snap_picks;
        let row = clicked.map(|i| snaps[i].rref.clone()).filter(|r| !self.snap_deleting.contains(r));
        let ctrl = ui.input(|i| i.modifiers.command);
        if table_head_ticked(ui, "snaps") {
            *picks = if n >= live { vec![] } else { snaps.iter().filter(|x| !self.snap_deleting.contains(&x.rref)).map(|x| x.rref.clone()).collect() };
        } else if let Some(r) = tick.or_else(|| row.clone().filter(|_| ctrl)) {
            if !picks.contains(&r) {
                picks.push(r);
            } else {
                picks.retain(|x| *x != r);
            }
        } else if let Some(r) = row {
            *picks = if *picks == [r.clone()] { vec![] } else { vec![r] };
        }
    }

    /// Templates made from VMs: a pool's (its Templates folder), or every pool's (the toolbar's
    /// Templates, All servers' tab), each with New VM, Copy, Export and Delete at the row's end;
    /// a click opens one.
    fn templates_tab(&mut self, ui: &mut Ui, sel: &Node, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let all = sel.kind == Kind::Root;
        // (pool, its name, the template, busy)
        let mut tpls: Vec<(u32, String, VmInfo, bool)> = vec![];
        for s in self.servers.iter().filter(|s| all || Some(s.id) == sel.sid) {
            let Some(d) = s.data.as_ref() else { continue };
            tpls.extend(d.user_templates.iter().map(|t| (s.id, s.name(), t.clone(), s.busy.contains_key(&t.rref))));
        }
        tpls.sort_by_key(|t| t.2.name.to_lowercase());
        let pools = tpls.iter().map(|t| t.0).collect::<HashSet<_>>().len();
        ui.add_space(10.0);
        ui.label(egui::RichText::new(format!("{} template{}", tpls.len(), if tpls.len() == 1 { "" } else { "s" })).color(pal.ink_soft));
        ui.label(egui::RichText::new("Made from your VMs, to make new VMs from: New Template picks the VM.").size(12.0).color(pal.ink_faint));
        // the commands that generalize a VM before (Make Template shows them too), always at hand
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            ui.label(egui::RichText::new("Generalize the VM first, in it:").size(12.0).color(pal.ink_faint));
            copy_link(ui, &pal, "Windows command", &generalize_command(true), GENERALIZE_TIP);
            copy_link(ui, &pal, "Linux command", &generalize_command(false), GENERALIZE_TIP);
        });
        let wide = ui.available_width() >= 640.0;
        let mut headers = vec!["Name"];
        if all && pools > 1 {
            headers.push("Pool");
        }
        headers.extend(["System", "Size", "Created"]);
        if wide {
            headers.push("Description");
        }
        headers.push("");
        let offset = local_offset(unix_now());
        let rows: Vec<Vec<Cell>> = tpls
            .iter()
            .map(|(_, pool, t, _)| {
                let disk: i64 = t.disks.iter().filter(|k| k.kind == "Disk").map(|k| k.size).sum();
                let mut r = vec![Cell::Icon(IconKind::Template, t.name.clone())];
                if all && pools > 1 {
                    r.push(Cell::Text(pool.clone()));
                }
                // the day it was made
                let created = match t.created {
                    Some(c) => Cell::by_num(c as f64, Cell::Text(fmt_date_time(c, offset).split(',').next().unwrap_or_default().to_string())),
                    None => Cell::Text("—".into()),
                };
                r.extend([
                    Cell::Text(or(&t.os, "—").into()),
                    Cell::Text(format!("{} CPU{}  ·  {}  ·  {} disk", t.vcpus, if t.vcpus == 1 { "" } else { "s" }, fmt_bytes(t.mem_dyn_max), fmt_bytes(disk))),
                    created,
                ]);
                if wide {
                    r.push(Cell::Text(or(&t.description, "—").into()));
                }
                r.push(Cell::Custom(116.0));
                r
            })
            .collect();
        let (mut new_vm, mut delete, mut export, mut copy) = (None, None, None, None);
        let opened = self.table_with(ui, "tpls", &headers, &rows, true, &mut |ui, row, _col, r, hot| {
            let (sid, _, t, busy) = &tpls[row];
            if *busy {
                return;
            }
            let p = ui.painter().clone();
            let xb = Rect::from_center_size(pos2(r.max.x - 43.0, r.center().y), vec2(26.0, 26.0));
            let xresp = ui.interact(xb, ui.id().with(("texport", &t.rref)), Sense::click()).on_hover_text("Export this template to a file…");
            if xresp.hovered() {
                p.rect_filled(xb, CornerRadius::same(5), pal.border);
            }
            paint_glyph(&p, Rect::from_center_size(xb.center(), vec2(16.0, 16.0)), "download", if xresp.hovered() { pal.accent } else if hot { pal.ink_soft } else { pal.ink_faint });
            if xresp.clicked() {
                export = Some((*sid, t.rref.clone()));
            }
            let cb = Rect::from_center_size(pos2(r.max.x - 73.0, r.center().y), vec2(26.0, 26.0));
            let cresp = ui.interact(cb, ui.id().with(("tcopy", &t.rref)), Sense::click()).on_hover_text("Copy this template…");
            if cresp.hovered() {
                p.rect_filled(cb, CornerRadius::same(5), pal.border);
            }
            paint_glyph(&p, Rect::from_center_size(cb.center(), vec2(16.0, 16.0)), "copy", if cresp.hovered() { pal.accent } else if hot { pal.ink_soft } else { pal.ink_faint });
            if cresp.clicked() {
                copy = Some((*sid, t.rref.clone()));
            }
            let nb = Rect::from_center_size(pos2(r.max.x - 103.0, r.center().y), vec2(26.0, 26.0));
            let nresp = ui.interact(nb, ui.id().with(("tnew", &t.rref)), Sense::click()).on_hover_text("Make a VM from this template…");
            if nresp.hovered() {
                p.rect_filled(nb, CornerRadius::same(5), pal.border);
            }
            paint_glyph(&p, Rect::from_center_size(nb.center(), vec2(16.0, 16.0)), "newvm", if nresp.hovered() { pal.accent } else if hot { pal.ink_soft } else { pal.ink_faint });
            if nresp.clicked() {
                new_vm = Some((*sid, t.rref.clone()));
            }
            let b = Rect::from_center_size(pos2(r.max.x - 13.0, r.center().y), vec2(26.0, 26.0));
            let resp = ui.interact(b, ui.id().with(("tdel", &t.rref)), Sense::click()).on_hover_text("Delete this template…");
            if resp.hovered() {
                p.rect_filled(b, CornerRadius::same(5), pal.red.gamma_multiply(if pal.dark { 0.25 } else { 0.12 }));
            }
            paint_glyph(&p, Rect::from_center_size(b.center(), vec2(16.0, 16.0)), "trash", if resp.hovered() { pal.red } else if hot { pal.ink_soft } else { pal.ink_faint });
            if resp.clicked() {
                delete = Some((*sid, t.rref.clone()));
            }
        });
        if let Some((sid, t)) = new_vm {
            out.push(Intent::NewVmFromTemplate(sid, t));
        } else if let Some((sid, t)) = export {
            out.push(Intent::ExportVm(sid, t));
        } else if let Some((sid, t)) = copy {
            out.push(Intent::CopyVm(sid, t));
        } else if let Some((sid, t)) = delete {
            out.push(Intent::AskDeleteTemplate(sid, t));
        } else if let Some(i) = opened {
            out.push(Intent::Select(format!("tpl:{}:{}", tpls[i].0, tpls[i].2.rref)));
        }
    }

    /// All servers' Networks tab (the toolbar's Networks): every pool's networks, each with how it
    /// reaches outside (a VLAN on a card, a card, or none: private), its bridge, MTU and
    /// description. New Network is next to the tabs.
    fn networks_page(&self, ui: &mut Ui, out: &mut Vec<Intent>) {
        let pal = self.pal;
        // (pool, its name, the network, why it can't be deleted now)
        let mut nets: Vec<(u32, String, NetInfo, Option<String>)> = vec![];
        for s in &self.servers {
            let Some(d) = s.data.as_ref() else { continue };
            for n in &d.networks {
                let users: Vec<&str> = d.vms.iter().chain(&d.user_templates).filter(|v| v.nics.iter().any(|c| c.net == n.rref)).map(|v| v.name.as_str()).collect();
                let why = if !n.device.is_empty() && n.vlan < 0 {
                    Some(format!("It's {}'s own network: it goes only with the card", n.device))
                } else if !users.is_empty() {
                    let more = if users.len() > 3 { format!(" and {} more", users.len() - 3) } else { String::new() };
                    Some(format!("Cards are on it ({}{}): move or remove them first", users.iter().take(3).map(|u| format!("'{}'", u)).collect::<Vec<_>>().join(", "), more))
                } else {
                    None
                };
                nets.push((s.id, s.name(), n.clone(), why));
            }
        }
        nets.sort_by_key(|t| t.2.name.to_lowercase());
        let pools = self.servers.iter().filter(|s| s.data.is_some()).count();
        ui.add_space(10.0);
        ui.label(egui::RichText::new(format!("{} network{}", nets.len(), if nets.len() == 1 { "" } else { "s" })).color(pal.ink_soft));
        ui.label(egui::RichText::new("The networks your VMs' cards join: on a server's network card (or a VLAN of one), or private to each server.").size(12.0).color(pal.ink_faint));
        let mut headers = vec!["Name"];
        if pools > 1 {
            headers.push("Pool");
        }
        headers.extend(["Connection", "Bridge", "MTU", "Description", ""]);
        let rows: Vec<Vec<Cell>> = nets
            .iter()
            .map(|(_, pool, n, _)| {
                let mut r = vec![Cell::Icon(IconKind::Net, n.name.clone())];
                if pools > 1 {
                    r.push(Cell::Text(pool.clone()));
                }
                r.extend([Cell::Text(n.connection()), Cell::Text(n.bridge.clone()), Cell::Text(n.mtu.to_string()), Cell::Text(or(&n.description, "—").into()), Cell::Custom(56.0)]);
                r
            })
            .collect();
        let mut delete = None;
        let mut edit = None;
        let opened = self.table_with(ui, "all-nets", &headers, &rows, true, &mut |ui, row, _col, r, hot| {
            let (sid, _, n, why) = &nets[row];
            // the pencil: Edit Network
            let e = Rect::from_center_size(pos2(r.max.x - 43.0, r.center().y), vec2(26.0, 26.0));
            let resp = ui.interact(e, ui.id().with(("nedit", &n.rref)), Sense::click()).on_hover_text("Edit this network: its name, description, MTU or VLAN");
            if resp.hovered() {
                ui.painter().rect_filled(e, CornerRadius::same(5), pal.hover);
            }
            paint_glyph(ui.painter(), Rect::from_center_size(e.center(), vec2(16.0, 16.0)), "edit", if resp.hovered() { pal.ink } else if hot { pal.ink_soft } else { pal.ink_faint });
            if resp.clicked() {
                edit = Some((*sid, n.rref.clone()));
            }
            // the bin: red under the mouse; off, saying why, for a card's own network or one in use
            let b = Rect::from_center_size(pos2(r.max.x - 13.0, r.center().y), vec2(26.0, 26.0));
            let resp = ui.interact(b, ui.id().with(("ndel", &n.rref)), if why.is_none() { Sense::click() } else { Sense::hover() });
            let resp = resp.on_hover_text(why.as_deref().unwrap_or("Delete this network…"));
            if why.is_none() && resp.hovered() {
                ui.painter().rect_filled(b, CornerRadius::same(5), pal.red.gamma_multiply(if pal.dark { 0.25 } else { 0.12 }));
            }
            let colour = if why.is_some() {
                pal.ink_faint.gamma_multiply(0.45)
            } else if resp.hovered() {
                pal.red
            } else if hot {
                pal.ink_soft
            } else {
                pal.ink_faint
            };
            paint_glyph(ui.painter(), Rect::from_center_size(b.center(), vec2(16.0, 16.0)), "trash", colour);
            if resp.clicked() {
                delete = Some((*sid, n.rref.clone()));
            }
        });
        if let Some((sid, net)) = delete.clone() {
            out.push(Intent::AskDeleteNetwork(sid, net));
        }
        // (a click on the row opens it too)
        if let Some((sid, net)) = edit.or_else(|| opened.filter(|_| delete.is_none()).map(|i| (nets[i].0, nets[i].2.rref.clone()))) {
            out.push(Intent::EditNetwork(sid, net));
        }
    }

    /// An upload's progress: the file, a bar (blue, then green when it's done), how much and how
    /// fast, and Cancel; once done, it stays a few seconds with how long it took.
    fn upload_card(&self, ui: &mut Ui, sr: &str, u: &Upload, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let (sent, total) = (u.t.sent.load(Ordering::Relaxed), u.t.total.load(Ordering::Relaxed));
        let (finishing, cancelling) = (u.t.finishing.load(Ordering::Relaxed), u.t.cancel.load(Ordering::Relaxed));
        let done = u.done.is_some();
        let frac = if done { 1.0 } else if total > 0 { (sent as f64 / total as f64) as f32 } else { 0.0 };
        let secs = u.started.elapsed().as_secs_f64().max(0.001);
        let speed = sent as f64 / secs;
        let detail = if let Some(took) = u.done {
            format!("{} in {}  ·  now in {}", fmt_bytes(total as i64), fmt_took(took), u.lib)
        } else if cancelling {
            "Cancelling, and removing the unfinished file…".to_string()
        } else if finishing {
            "Finishing on the server…".to_string()
        } else if total == 0 || sent == 0 {
            if u.web { "Starting the download…".to_string() } else { "Starting…".to_string() }
        } else {
            let left = (total - sent.min(total)) as f64 / speed.max(1.0);
            let left = if left < 60.0 { format!("about {} s left", left.ceil() as u64) } else { format!("about {} min left", (left / 60.0).ceil() as u64) };
            format!("{} of {}  ·  {}/s  ·  {}", fmt_bytes(sent as i64), fmt_bytes(total as i64), fmt_bytes(speed as i64), left)
        };
        let title = match (done, u.web) {
            (false, false) => format!("Uploading {}", u.name),
            (false, true) => format!("Downloading {} from {}", u.name, u.from),
            (true, false) => format!("Uploaded {}", u.name),
            (true, true) => format!("Downloaded {}", u.name),
        };
        egui::Frame::NONE.fill(pal.surface).corner_radius(CornerRadius::same(8)).inner_margin(egui::Margin::symmetric(12, 10)).edge(Stroke::new(1.0_f32, pal.border)).show(ui, |ui| {
            ui.set_width(ui.available_width()); // as wide as the list under it
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                let (glyph, col) = match (done, u.web) {
                    (true, _) => ("check", pal.green),
                    (false, true) => ("download", pal.accent),
                    (false, false) => ("upload", pal.accent),
                };
                paint_glyph(ui.painter(), r, glyph, col);
                // the title gives way to the button when the window is narrow
                let button = if done { 28.0 } else { flat_button_width(ui, "Cancel") };
                let room = (ui.available_width() - button - 8.0).max(40.0);
                ui.allocate_ui_with_layout(vec2(room, 20.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(title).color(pal.ink)).truncate());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if done {
                        if flat_button(ui, "close", "Dismiss", None, true, true, &pal).clicked() {
                            out.push(Intent::DismissUpload(sr.to_string()));
                        }
                    } else if flat_button(ui, "close", "Cancel", None, !finishing && !cancelling, false, &pal).on_hover_text("Stop; the unfinished file is removed from the share").clicked() {
                        out.push(Intent::CancelUpload(sr.to_string()));
                    }
                });
            });
            ui.add_space(4.0);
            let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
            progress_bar(ui.painter(), bar, frac, if done { pal.green } else { pal.accent }, &pal);
            ui.add_space(4.0);
            ui.label(egui::RichText::new(detail).size(12.0).color(pal.ink_soft));
        });
    }

    /// The VM's screen. A shut down or suspended VM has none: offer to start or resume it.
    fn console_tab(&mut self, ui: &mut Ui, sel: &Node, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let Some((sid, vref, name, os, power)) = self.console_target(sel) else { return };
        let Some(conn) = self.server(sid).map(|s| s.conn.clone()) else { return };
        if vref.is_empty() {
            // a server whose control domain the pool didn't list
            self.console = None;
            ui.vertical_centered(|ui| {
                ui.add_space(80.0);
                ui.label(egui::RichText::new("This server's console isn't available.").size(15.0).color(pal.ink_soft));
            });
            return;
        }
        if !matches!(power, PowerState::Running | PowerState::Paused) {
            self.console = None;
            let (text, op) = match power {
                PowerState::Suspended => ("This VM is suspended. Resume it to see its console.", "resume"),
                _ => ("This VM is shut down. Start it to see its console.", "start"),
            };
            let action = ACTIONS.iter().position(|a| a.op == op);
            ui.vertical_centered(|ui| {
                ui.add_space(80.0);
                ui.label(egui::RichText::new(text).size(15.0).color(pal.ink_soft));
                ui.add_space(12.0);
                if let Some(i) = action {
                    if dialog_button(ui, &pal, op, ACTIONS[i].label, Look::Primary, self.can_run(&ACTIONS[i], sel)) {
                        out.push(Intent::Action(i));
                    }
                }
            });
            return;
        }
        if self.console.as_ref().map_or(true, |c| c.sid != sid || c.vm != vref) {
            self.console = Some(ConsoleView::new(sid, vref, &name, &os, conn, ui.ctx().clone()));
        }
        let usb_tablet = self.vm_of(sel).map_or(true, |(_, _, v)| v.usb_tablet || v.virt_mode != "HVM");
        // a Windows VM with its VM Tools: Paste the clipboard gives them this computer's
        let vm_tools = self.vm_of(sel).map_or(false, |(_, _, v)| v.tools_installed && v.os.to_lowercase().contains("windows"));
        if let Some(c) = self.console.as_mut() {
            let allow_keyboard = matches!(self.dialog, Dialog::None);
            c.share_clipboard = self.share_clipboard;
            // (the demo's Windows VMs aren't running: its screenshot gives Web Server VM Tools)
            c.vm_tools = vm_tools || (self.shot_path.is_some() && self.shot_show == "console-actions-windows");
            c.usb_tablet = usb_tablet;
            c.ui(ui, &pal, allow_keyboard);
        }
    }

    /// The Logs tab: the newest first (for a VM, its own); a click on one shows it in full, with
    /// what the server said.
    /// History: what this app did since it opened (an object's, or everything on All servers),
    /// newest first: everything or the failed only, words in it; a line opens its details.
    fn logs(&mut self, ui: &mut Ui, sel: &Node, out: &mut Vec<Intent>) {
        let pal = self.pal;
        let mine: Vec<usize> = (0..self.log.len())
            .rev()
            .filter(|&i| {
                let e = &self.log[i];
                match sel.sid {
                    Some(sid) => e.sid == sid && (sel.kind != Kind::Vm || e.obj_ref.as_deref() == sel.rref.as_deref()),
                    None => true,
                }
            })
            .collect();
        let failed = mine.iter().filter(|&&i| self.log[i].status == "Failed").count();
        let (mut only_failed, mut search) = self.history_view.clone();
        let root = sel.kind == Kind::Root;
        ui.add_space(if root { 18.0 } else { 10.0 });
        // (All servers': lined up with the Alerts tab's)
        let pad = if root { 28.0 } else { 0.0 };
        let mut open = None;
        ui.horizontal(|ui| {
            ui.add_space(pad);
            ui.vertical(|ui| {
                ui.set_width(ui.available_width() - pad);
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(12.0, 8.0);
                    let labels = [format!("Everything  {}", mine.len()), format!("Failed  {}", failed)];
                    if let Some(i) = performance::segmented(ui, &pal, &labels, if only_failed { 1 } else { 0 }) {
                        only_failed = i == 1;
                    }
                    search_box(ui, &pal, &mut search, "Search history", 200.0);
                });
                ui.add_space(8.0);
                let what = if root { "What this app did since it opened, newest first" } else { "What this app did here since it opened, newest first" };
                ui.add(egui::Label::new(egui::RichText::new(format!("{}: a line shows what it asked the servers and what they said. What's under way is under Activities too; what needs attention, under Alerts.", what)).size(12.0).color(pal.ink_faint)).wrap());
                ui.add_space(6.0);
                let q = search.trim().to_lowercase();
                let shown: Vec<usize> = mine
                    .iter()
                    .copied()
                    .filter(|&i| !only_failed || self.log[i].status == "Failed")
                    .filter(|&i| {
                        let e = &self.log[i];
                        q.is_empty() || [&e.text, &e.obj, &e.server, &e.status].iter().any(|t| t.to_lowercase().contains(&q))
                    })
                    .collect();
                if shown.is_empty() {
                    ui.add_space(10.0);
                    let none = match (mine.is_empty(), only_failed) {
                        (true, _) => "Nothing yet.",
                        (false, true) if q.is_empty() => "Nothing failed.",
                        _ => "Nothing matches.",
                    };
                    ui.label(egui::RichText::new(none).color(pal.ink_soft));
                    return;
                }
                let rows: Vec<Vec<Cell>> = shown
                    .iter()
                    .map(|&i| {
                        let e = &self.log[i];
                        let mut r = vec![Cell::Text(e.time.clone())];
                        if root {
                            r.push(Cell::Text(e.server.clone()));
                        }
                        r.extend([Cell::Text(e.obj.clone()), Cell::Text(e.text.clone()), Cell::Status(e.status.clone())]);
                        r
                    })
                    .collect();
                let headers: &[&str] = if root { &["Time", "Server", "Object", "What happened", "Result"] } else { &["Time", "Object", "What happened", "Result"] };
                open = self.table(ui, "logs", headers, &rows, true).map(|r| shown[r]);
            });
        });
        self.history_view = (only_failed, search);
        if let Some(i) = open {
            out.push(Intent::ShowLog(i));
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let mut close = false;
        // from Certificate Changed: the address, and the certificate trusted (None: not trusted)
        let mut cert: Option<(String, Option<String>)> = None;
        let mut add: Option<(String, String, String, bool)> = None;
        let mut iso: Option<(u32, IsoLibrary)> = None;
        let mut reattach: Option<(u32, String, IsoLibrary)> = None;
        // from the Close question: close anyway (true) or stay (false)
        let mut close_app: Option<bool> = None;
        // from New VM Storage: make it (pool, settings), or ask a server for its folders
        let mut storage: Option<(u32, NfsStorage)> = None;
        let mut browse: Option<(u32, String)> = None;
        let mut network: Option<(u32, NewNetwork)> = None;
        let mut network_edit: Option<(u32, NetworkEdit)> = None;
        let mut delete_net: Option<(u32, String, String)> = None;
        // the pool's own VM that the server typed in New VM Storage is, if it's one
        let guest: Option<Guest> = match &self.dialog {
            Dialog::NewStorage(d) => self.server(d.sid).and_then(|s| s.data.as_ref()).and_then(|pd| {
                let (v, sure) = pd.vm_at(&d.server())?;
                let host = v.host.as_deref().or(v.home()).and_then(|h| pd.host(h)).map_or("a server of the pool".to_string(), |h| h.name.clone());
                Some(Guest { vm: v.name.clone(), host, sure })
            }),
            _ => None,
        };
        let mut forget_sr: Option<(u32, String)> = None;
        let mut delete_iso: Option<(u32, String, String, String)> = None;
        // from the Delete VM question: server, VM, its name, whether its disks go too
        let mut delete_vm: Option<(u32, String, String, bool)> = None;
        // from the snapshot dialogs: take one (server, VM, name, description, memory), revert to
        // one (server, snapshot, a snapshot of now first), delete one (server, snapshot)
        let mut take_snap: Option<(u32, String, String, String, bool)> = None;
        // from the snapshot schedule dialogs, and Take Snapshot for several VMs
        let (mut sched_edit, mut sched_pick) = (None, None);
        let mut ip_action: Option<IpAction> = None;
        let mut take_many: Option<(Vec<(u32, String, String, bool)>, String, String, bool)> = None;
        let mut revert_to: Option<(u32, String, bool)> = None;
        let mut delete_snap: Option<(u32, String)> = None;
        let mut delete_snaps: Option<(u32, Vec<String>)> = None;
        // from the template and copy dialogs
        let mut make_tpl: Option<(u32, String, String, String, String, bool)> = None;
        let mut copy_to: Option<(u32, String, String, Option<String>)> = None;
        let mut delete_tpl: Option<(u32, String)> = None;
        // something left half made, to delete: server, what, its name
        let mut leftover: Option<(u32, Vec<String>, String)> = None;
        // a change asked about, now to make
        let mut edit_now: Option<(u32, String, VmChange)> = None;
        // from the Shut Down Server question: pool, server, its name
        let mut shutdown_host: Option<(u32, String, String, bool)> = None;
        // from Maintenance Mode's questions: pool, server, its name; and None to go in, or
        // Some(whether its VMs come back) to come out
        let mut maint: Option<(u32, String, String, Option<bool>)> = None;
        let mut save_rules = false;
        // from Settings: the theme and size chosen, a saved password to forget
        let mut theme: Option<ThemeMode> = None;
        let mut zoom: Option<f32> = None;
        let mut forget: Option<(String, String)> = None;
        // from Settings and the Update dialog
        let mut updates_on = self.check_updates;
        let mut repair_on = self.auto_repair;
        let mut clipboard_on = self.share_clipboard;
        let mut check_now = false;
        let mut start_update = false;
        let (update_checking, update_note, blocked) = (self.update_checking, self.update_note.clone(), self.update_blocked());
        let (theme_mode, zoom_now) = (self.theme_mode, self.zoom);
        let saved_keys: Vec<(String, String)> = self.saved.keys().cloned().collect();
        // Settings' Licenses: each connected pool's (with its standing), and the one to look into
        let now_secs = unix_now();
        let licenses: Vec<(u32, String, String, Standing)> = self.servers.iter().filter_map(|s| s.data.as_ref().and_then(|d| d.license(now_secs)).map(|(t, st)| (s.id, s.name(), t, st))).collect();
        let mut look_license: Option<u32> = None;
        let mut new_vm: Option<(u32, NewVm, Arc<Trace>)> = None;
        // New VM, from a file: the file chooser, or the import to start
        let mut pick_xva = false;
        let mut import: Option<(u32, ImportVm)> = None;
        // the Export dialog: its Save dialog, or the export to start (and where)
        let mut export_browse: Option<(PathBuf, String)> = None;
        let mut export_now: Option<PathBuf> = None;
        // from the Export dialog for several snapshots: the folder Browse opens in; Export
        let (mut export_folder, mut export_many): (Option<PathBuf>, bool) = (None, false);
        let mut stop_stream: Option<usize> = None;
        // storage the New VM dialog wants checked: pool, storage, server
        let mut checks: Vec<(u32, String, Option<String>)> = vec![];
        // from the Upload dialog: the file chooser (None), or a link's file and its name
        let mut upload: Option<(u32, String, Option<(Source, String)>)> = None;
        let (keychain, saved) = (self.keychain, self.saved.clone());
        let mut confirm: Option<(usize, u32, String)> = None;
        let hosts = self.known_hosts.clone();
        let red = self.pal.red;
        let pal = self.pal;
        let detail: Option<LogEntry> = match &self.dialog {
            Dialog::LogDetail { index, .. } => self.log.get(*index).cloned(),
            _ => None,
        };
        let upload_fraction = |i: usize| self.uploads.values().find(|u| u.log == i && u.active()).and_then(|u| {
            let (sent, total) = (u.t.sent.load(Ordering::Relaxed), u.t.total.load(Ordering::Relaxed));
            (total > 0).then(|| sent as f32 / total as f32)
        });
        let detail_fraction = match &self.dialog {
            Dialog::LogDetail { index, .. } => upload_fraction(*index).or_else(|| self.streams.get(index).and_then(|s| s.0.fraction())),
            _ => None,
        };
        // an export or import shown in full can be stopped there
        let detail_stream: Option<(usize, bool)> = match &self.dialog {
            Dialog::LogDetail { index, .. } => self.streams.get(index).map(|s| (*index, s.2)),
            _ => None,
        };
        // the Updates dialog: what it shows of its pool, and what's asked of it
        let pool_view = match &self.dialog {
            Dialog::PoolUpdate(d) => Some(self.pool_view(d.sid)),
            _ => None,
        };
        let mut pool_action = PoolUpdateAction::None;
        // an upgrade by hand that asks something new: its dialog opens (when no other is), so the
        // question isn't missed
        let asking = self.pool_upgrades.iter().find_map(|(sid, r)| r.asking().map(|p| (*sid, p)));
        if asking.is_none() {
            self.upgrade_asked = None;
        } else if asking != self.upgrade_asked {
            if matches!(self.dialog, Dialog::None) {
                if let Some((sid, _)) = &asking {
                    self.dialog = Dialog::PoolUpgrade(Box::new(UpgradeDialog::new(*sid)));
                }
            }
            if matches!(self.dialog, Dialog::PoolUpgrade(_)) {
                self.upgrade_asked = asking;
            }
        }
        // the Rolling Pool Upgrade dialog: what it shows of its pool, and what's asked of it
        let upgrade_view = match &self.dialog {
            Dialog::PoolUpgrade(d) => Some(self.upgrade_view(d.sid)),
            _ => None,
        };
        let mut upgrade_action = UpgradeAction::None;
        // the License dialog: what it shows of its pool, and what's asked of it
        let license_view = match &self.dialog {
            Dialog::License(d) => Some(self.license_view(d.sid)),
            _ => None,
        };
        let mut license_action = LicenseAction::None;
        // the Reconnect dialog: what it shows of its storage, and what's asked of it
        let reconnect_view = match &self.dialog {
            Dialog::Reconnect(d) => Some(self.reconnect_view(d)),
            _ => None,
        };
        let mut reconnect_action = ReconnectAction::None;
        // the whole disk dialog: its server's disks, and what's asked of it
        let whole_view = match &self.dialog {
            Dialog::WholeDisk(d) => Some(self.whole_view(d)),
            _ => None,
        };
        let mut whole_action = WholeAction::None;
        let mut move_action: Option<(u32, MoveAction)> = None;
        let mut many_action: Option<(u32, MoveManyAction)> = None;
        // Move: the servers' load, read every few seconds while it's open, for its CPU bar
        let move_load = match &self.dialog {
            Dialog::MoveVm(m) => self.server(m.sid).and_then(|s| {
                let d = s.data.as_ref()?;
                let v = d.vm(&m.vm)?;
                let want: Vec<(String, String, String)> = d.hosts.iter().filter(|h| h.is_up()).map(|h| (h.rref.clone(), h.uuid.clone(), h.address.clone())).collect();
                Some((s.conn.clone(), want, v.uuid.clone(), v.host.clone()))
            }),
            _ => None,
        };
        if let Some((conn, want, uuid, home)) = move_load {
            self.poll_hosts(ctx, &conn, want);
            // the last half minute or so, so a moment's spike doesn't decide it
            let recent = |v: &[f64]| (!v.is_empty()).then(|| v.iter().rev().take(6).sum::<f64>() / v.len().min(6) as f64);
            let load = self.host_perf.iter().filter_map(|(h, (_, r))| r.as_ref().ok().and_then(|p| recent(&p.host.cpu)).map(|c| (h.clone(), c))).collect();
            let own = home.and_then(|h| self.host_perf.get(&h)).and_then(|(_, r)| r.as_ref().ok()).and_then(|p| p.vm(&uuid)).and_then(|p| recent(&p.cpu));
            if let Dialog::MoveVm(m) = &mut self.dialog {
                m.set_load(load, own);
            }
        }
        // a server's tool's dialog (tools.rs)
        let tool_step = self.tool_dialog(ctx);
        match &mut self.dialog {
            Dialog::Backup(_) | Dialog::Report(_) | Dialog::Password(_) | Dialog::ConfirmToolstack { .. } | Dialog::ConfirmRenewCert { .. } => {}
            Dialog::MoveVm(d) => {
                move_action = Some((d.sid, d.ui(ctx, &pal)));
            }
            Dialog::MoveMany(d) => {
                many_action = Some((d.sid, d.ui(ctx, &pal)));
            }
            Dialog::Schedule(d) => {
                let pool = self.servers.iter().find(|s| s.id == d.sid).and_then(|s| s.data.as_ref().map(|data| SchedPool { sid: s.id, data }));
                let saving = self.sched_busy.contains(&format!("save:{}", d.sid));
                sched_edit = Some(d.ui(ctx, &pal, pool.as_ref(), saving));
            }
            Dialog::PickSchedule(d) => {
                let pool = self.servers.iter().find(|s| s.id == d.sid).and_then(|s| s.data.as_ref().map(|data| SchedPool { sid: s.id, data }));
                let saving = self.sched_busy.contains(&format!("pick:{}", d.sid));
                sched_pick = Some(d.ui(ctx, &pal, pool.as_ref(), saving));
            }
            Dialog::Ip(d) => {
                let saving = self.ip_busy.contains(&d.pif);
                ip_action = Some(d.ui(ctx, &pal, saving));
            }
            Dialog::TakeSnapshots { vms, name, description, memory, focus } => {
                dialog_window(ctx, "Take Snapshots").show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.spacing_mut().item_spacing.y = 8.0;
                    let names: Vec<String> = vms.iter().map(|v| v.2.clone()).collect();
                    let n = vms.len();
                    let what = if *memory { "disks and memory" } else { "disks" };
                    let who = if n == 1 { format!("'{}'", names[0]) } else { format!("{} VMs ({})", n, crate::vmss::names_of(&names)) };
                    ui.add(egui::Label::new(egui::RichText::new(format!("Keeps the {} of {} as they are now, each in a snapshot of its own.", what, who)).color(pal.ink_soft)).wrap());
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        field_label(ui, "Name:", LABEL_WIDTH);
                        let r = text_field(ui, &pal, name, ui.available_width(), false);
                        if *focus {
                            r.request_focus();
                            *focus = false;
                        }
                    });
                    ui.horizontal(|ui| {
                        field_label(ui, "Description:", LABEL_WIDTH);
                        text_field(ui, &pal, description, ui.available_width(), false);
                    });
                    let running = vms.iter().filter(|v| v.3).count();
                    if running > 0 {
                        ui.horizontal(|ui| {
                            ui.add_space(LABEL_WIDTH + ui.spacing().item_spacing.x);
                            let label = if running == n { "Include their memory".to_string() } else { format!("Include the memory of the {} running", running) };
                            tick(ui, &pal, memory, label);
                        });
                        ui.horizontal(|ui| {
                            ui.add_space(LABEL_WIDTH + ui.spacing().item_spacing.x + 2.0);
                            ui.add(egui::Label::new(egui::RichText::new("Reverting to one then resumes its VM right where it was. Each pauses while its memory is written to disk.").size(12.0).color(pal.ink_soft)).wrap());
                        });
                    }
                    ui.add_space(4.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        let ready = !name.trim().is_empty();
                        let label = if n == 1 { "Take Snapshot".to_string() } else { format!("Take {} Snapshots", n) };
                        if dialog_button(ui, &pal, "camera", &label, Look::Primary, ready) || (ready && ui.input(|i| i.key_pressed(Key::Enter))) {
                            take_many = Some((vms.clone(), name.trim().to_string(), description.trim().to_string(), *memory));
                        }
                    });
                });
            }
            Dialog::PoolUpdate(d) => {
                if let Some(v) = &pool_view {
                    pool_action = d.ui(ctx, &pal, v);
                }
            }
            Dialog::PoolUpgrade(d) => {
                if let Some(v) = &upgrade_view {
                    upgrade_action = d.ui(ctx, &pal, v);
                    // (a screenshot's: checked, then started, as if clicked)
                    if self.shot_path.is_some() && matches!(upgrade_action, UpgradeAction::None) && matches!(self.shot_show.as_str(), "pool-upgrade-checked" | "pool-upgrade-blocked" | "pool-upgrading" | "pool-upgrade-by-hand") {
                        upgrade_action = d.next_for_shot(v, matches!(self.shot_show.as_str(), "pool-upgrading" | "pool-upgrade-by-hand"));
                    }
                }
            }
            Dialog::License(d) => {
                if let Some(v) = &license_view {
                    license_action = d.ui(ctx, &pal, v);
                }
            }
            Dialog::Reconnect(d) => {
                if let Some(v) = &reconnect_view {
                    reconnect_action = d.ui(ctx, &pal, v);
                }
            }
            Dialog::WholeDisk(d) => {
                if let Some(v) = &whole_view {
                    whole_action = d.ui(ctx, &pal, v);
                }
            }
            Dialog::None => {}
            Dialog::AddServer { server, user, password, error, remember } => {
                dialog_window(ctx, "Connect to Server").show(ctx, |ui| {
                    ui.set_width(400.0);
                    ui.spacing_mut().item_spacing.y = 8.0;
                    ui.label("Type the name or IP address of the server, and the account you use to sign in to it.");
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        // wider by the credentials box's inset, so every box starts at the same x
                        field_label(ui, "Server:", LABEL_WIDTH + GROUP_INSET);
                        let w = ui.available_width() - FIELD_HEIGHT - ui.spacing().item_spacing.x;
                        let field = text_field(ui, &pal, server, w, false).rect;
                        // Earlier servers: a small ▾ button opens the list under the box.
                        let (r, resp) = ui.allocate_exact_size(vec2(FIELD_HEIGHT, FIELD_HEIGHT), Sense::click());
                        let p = ui.painter();
                        p.rect(r, CornerRadius::same(5), if resp.hovered() { pal.hover } else { pal.input }, Stroke::new(1.0_f32, pal.border_strong), egui::StrokeKind::Middle);
                        let c = r.center();
                        p.add(egui::Shape::line(vec![pos2(c.x - 4.0, c.y - 2.0), pos2(c.x, c.y + 2.0), pos2(c.x + 4.0, c.y - 2.0)], Stroke::new(1.6_f32, pal.ink_soft)));
                        let popup = ui.make_persistent_id("known-hosts");
                        let clicked = resp.on_hover_text("Earlier servers").clicked();
                        let anchor = ui.interact(field.union(r), popup.with("anchor"), Sense::hover());
                        crate::menus::list(popup, clicked, &anchor, |ui| {
                            ui.set_min_width(field.union(r).width() - 12.0);
                            for (h, u) in &hosts {
                                let label = egui::RichText::new(format!("{}   ", h)).color(pal.ink);
                                let resp = ui.horizontal(|ui| {
                                    let r = ui.selectable_label(false, label);
                                    ui.label(egui::RichText::new(u).color(pal.ink_soft));
                                    r
                                });
                                if resp.inner.clicked() {
                                    // the account used there, and its saved password
                                    *server = h.clone();
                                    *user = u.clone();
                                    *password = saved.get(&(h.clone(), u.clone())).cloned().unwrap_or_default();
                                }
                            }
                            if hosts.is_empty() {
                                ui.label(egui::RichText::new("No earlier servers").color(pal.ink_soft));
                            }
                        });
                    });
                    egui::Frame::group(ui.style()).inner_margin(theme::inside(egui::Margin::same(GROUP_INSET as i8 - 1), 1.0)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 8.0;
                        ui.label(egui::RichText::new("User login credentials").color(pal.ink_soft));
                        ui.horizontal(|ui| {
                            field_label(ui, "Username:", LABEL_WIDTH);
                            text_field(ui, &pal, user, ui.available_width(), false);
                        });
                        ui.horizontal(|ui| {
                            field_label(ui, "Password:", LABEL_WIDTH);
                            text_field(ui, &pal, password, ui.available_width(), true);
                        });
                    });
                    // Remember password: kept in the system's keychain, and the server reconnects at startup.
                    let can_save = keychain != Some(false);
                    ui.horizontal(|ui| {
                        ui.add_space(GROUP_INSET);
                        ui.add_enabled_ui(can_save, |ui| tick(ui, &pal, remember, "Remember password"));
                    });
                    let note = if can_save {
                        "Saved in your system's keychain. The app connects to this server again each time it starts."
                    } else {
                        "There's no keychain on this system to keep it in (such as GNOME Keyring, KWallet or KeePassXC)."
                    };
                    ui.horizontal(|ui| {
                        ui.add_space(GROUP_INSET + 24.0);
                        ui.add(egui::Label::new(egui::RichText::new(note).size(12.0).color(pal.ink_soft)).wrap());
                    });
                    if !error.is_empty() {
                        ui.colored_label(red, error.as_str());
                    }
                    ui.add_space(4.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) {
                            close = true;
                        }
                        let ok = !server.trim().is_empty() && !user.trim().is_empty();
                        let enter = ui.input(|i| i.key_pressed(Key::Enter));
                        if dialog_button(ui, &pal, "connect", "Connect", Look::Primary, ok) || (ok && enter) {
                            if server.trim().contains(' ') {
                                *error = "A server name can't contain spaces.".into();
                            } else {
                                add = Some((server.trim().to_string(), user.trim().to_string(), password.clone(), *remember && can_save));
                            }
                        }
                    });
                });
            }
            Dialog::Confirm { action, sid, vm, title, text } => {
                dialog_window(ctx, title.as_str()).show(ctx, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(text.as_str());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "No", Look::Plain, true) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "check", "Yes", Look::Primary, true) {
                            confirm = Some((*action, *sid, vm.clone()));
                        }
                    });
                });
            }
            Dialog::ConfirmClose { items, soon, .. } => {
                dialog_window(ctx, "Close Simple VM Manager?").show(ctx, |ui| {
                    ui.set_width(480.0);
                    ui.spacing_mut().item_spacing.y = 8.0;
                    if !items.is_empty() {
                        let intro = if items.len() == 1 { "This stops halfway if the app closes now:" } else { "These stop halfway if the app closes now:" };
                        ui.add(egui::Label::new(intro).wrap());
                    }
                    egui::ScrollArea::vertical().max_height(320.0).auto_shrink([false, true]).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 8.0;
                        for (what, left) in items.iter().chain(soon.iter()) {
                            crate::newvm::alert(ui, &pal, false, what, left, None);
                        }
                    });
                    if !items.is_empty() {
                        ui.add(egui::Label::new(egui::RichText::new("Anything else under way goes on on the servers by itself.").size(12.5).color(pal.ink_soft)).wrap());
                    }
                    ui.add_space(4.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Close anyway", Look::Danger, true) {
                            close_app = Some(true);
                        }
                        if dialog_button(ui, &pal, "check", "Keep it open", Look::Primary, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close_app = Some(false);
                        }
                    });
                });
            }
            Dialog::NewNetwork(d) => match d.ui(ctx, &pal) {
                NetworkAction::Close => close = true,
                NetworkAction::Create(sid, nw) => network = Some((sid, nw)),
                NetworkAction::Edit(sid, x) => network_edit = Some((sid, x)),
                NetworkAction::None => {}
            },
            Dialog::NewStorage(d) => match d.ui(ctx, &pal, guest.as_ref()) {
                StorageAction::Close => close = true,
                StorageAction::Create(sid, st) => storage = Some((sid, st)),
                StorageAction::Browse(sid, server) => browse = Some((sid, server)),
                StorageAction::None => {}
            },
            Dialog::Iso(d) => match d.ui(ctx, &pal) {
                IsoAction::Close => close = true,
                IsoAction::Create(sid, lib) => iso = Some((sid, lib)),
                IsoAction::Reattach(sid, sr, lib) => reattach = Some((sid, sr, lib)),
                IsoAction::None => {}
            },
            Dialog::Export(d) => match d.ui(ctx, &pal) {
                ExportAction::None => {}
                ExportAction::Close => close = true,
                ExportAction::Browse => export_browse = Some(d.browse_start()),
                ExportAction::Export(p) => export_now = Some(p),
            },
            Dialog::ExportMany(d) => match d.ui(ctx, &pal) {
                ExportManyAction::None => {}
                ExportManyAction::Close => close = true,
                ExportManyAction::Browse(dir) => export_folder = Some(dir),
                ExportManyAction::Export => export_many = true,
            },
            Dialog::NewVm(d) => {
                match d.ui(ctx, &pal) {
                    NewVmAction::None => {}
                    NewVmAction::Close => close = true,
                    NewVmAction::Create(sid, spec) => {
                        let trace = Arc::new(Trace::default());
                        d.creating(trace.clone());
                        new_vm = Some((sid, spec, trace));
                    }
                    NewVmAction::PickFile => pick_xva = true,
                    NewVmAction::Import(sid, imp) => {
                        import = Some((sid, imp));
                        close = true;
                    }
                }
                let sid = d.sid;
                checks.extend(d.wanted_checks().into_iter().map(|(sr, host)| (sid, sr, host)));
            }
            Dialog::Upload(d) => {
                let (sid, sr) = (d.sid, d.sr.clone());
                match d.ui(ctx, &pal) {
                    UploadAction::None => {}
                    UploadAction::Close => close = true,
                    UploadAction::PickLocal => upload = Some((sid, sr, None)),
                    UploadAction::Check(url) => {
                        let (tx, ctx) = (self.tx.clone(), ctx.clone());
                        std::thread::spawn(move || {
                            let result = probe_url(&url);
                            let _ = tx.send(Msg::LinkChecked { url, result });
                            ctx.request_repaint();
                        });
                    }
                    UploadAction::Download { url, name, size } => upload = Some((sid, sr, Some((Source::Web { url, size }, name)))),
                }
            }
            Dialog::ConfirmDeleteIso { sid, sr, vdi, name, text } => {
                dialog_window(ctx, "Delete ISO File").show(ctx, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(text.as_str());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        // Esc or Cancel keep it; only a click on the red button deletes
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "trash", "Delete", Look::Danger, true) {
                            delete_iso = Some((*sid, sr.clone(), vdi.clone(), name.clone()));
                        }
                    });
                });
            }
            Dialog::ConfirmDeleteVm { sid, vm, name, running, disks, snapshots, delete_disks } => {
                dialog_window(ctx, "Delete VM").show(ctx, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(format!("Are you sure you want to delete '{}'?", name));
                    if *running {
                        ui.add_space(8.0);
                        ui.label("It's on: it's turned off first, the way pulling the plug would, without shutting its system down.");
                    }
                    // (a server's whole disk isn't the VM's to delete)
                    let (whole, disks): (Vec<&VmDisk>, Vec<&VmDisk>) = disks.iter().partition(|k| k.whole);
                    if !disks.is_empty() {
                        ui.add_space(8.0);
                        let size = fmt_bytes(disks.iter().map(|k| k.size).sum());
                        let text = match disks.as_slice() {
                            [one] if !one.sr_name.is_empty() => format!("Delete its disk too ({}, on {})", size, one.sr_name),
                            [_] => format!("Delete its disk too ({})", size),
                            many => format!("Delete its {} disks too ({} in all)", many.len(), size),
                        };
                        tick(ui, &pal, delete_disks, text);
                    }
                    for k in whole {
                        ui.add_space(8.0);
                        ui.add(egui::Label::new(format!("The whole disk {} ({}) stays in its server, with everything on it.", k.name, fmt_bytes(k.size))).wrap());
                    }
                    ui.add_space(8.0);
                    let mut rest = vec![];
                    if *snapshots > 0 {
                        rest.push(if *snapshots == 1 { "Its snapshot is deleted too.".to_string() } else { format!("Its {} snapshots are deleted too.", snapshots) });
                    }
                    rest.push("ISO files in its DVD drive aren't touched. This can't be undone.".into());
                    ui.label(egui::RichText::new(rest.join(" ")).color(pal.ink_soft));
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        // Esc or Cancel keep it; only a click on the red button deletes
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "trash", if *running { "Shut down and delete" } else { "Delete" }, Look::Danger, true) {
                            delete_vm = Some((*sid, vm.clone(), name.clone(), *delete_disks && !disks.is_empty()));
                        }
                    });
                });
            }
            Dialog::TakeSnapshot { sid, vm, vm_name, name, description, memory, can_memory, memory_size, focus } => {
                dialog_window(ctx, "Take Snapshot").show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.spacing_mut().item_spacing.y = 8.0;
                    let what = if *memory { "disks and memory" } else { "disks" };
                    ui.add(egui::Label::new(egui::RichText::new(format!("Keeps the {} of '{}' as they are now, to come back to later.", what, vm_name)).color(pal.ink_soft)).wrap());
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        field_label(ui, "Name:", LABEL_WIDTH);
                        let r = text_field(ui, &pal, name, ui.available_width(), false);
                        if *focus {
                            r.request_focus();
                            *focus = false;
                        }
                    });
                    ui.horizontal(|ui| {
                        field_label(ui, "Description:", LABEL_WIDTH);
                        text_field(ui, &pal, description, ui.available_width(), false);
                    });
                    if *can_memory {
                        ui.horizontal(|ui| {
                            ui.add_space(LABEL_WIDTH + ui.spacing().item_spacing.x);
                            tick(ui, &pal, memory, "Include its memory");
                        });
                        ui.horizontal(|ui| {
                            ui.add_space(LABEL_WIDTH + ui.spacing().item_spacing.x + 2.0);
                            let note = format!("Reverting to it then resumes the VM right where it was. It pauses while its {} of memory is written to disk.", fmt_bytes(*memory_size));
                            ui.add(egui::Label::new(egui::RichText::new(note).size(12.0).color(pal.ink_soft)).wrap());
                        });
                    }
                    ui.add_space(4.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        let ready = !name.trim().is_empty();
                        let enter = ui.input(|i| i.key_pressed(Key::Enter));
                        if dialog_button(ui, &pal, "camera", "Take Snapshot", Look::Primary, ready) || (ready && enter) {
                            take_snap = Some((*sid, vm.clone(), name.trim().to_string(), description.trim().to_string(), *memory && *can_memory));
                        }
                    });
                });
            }
            Dialog::ConfirmRevert { sid, snap, vm_name, snap_name, text, first } => {
                dialog_window(ctx, "Revert to Snapshot").show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.add(egui::Label::new(format!("Revert '{}' to its snapshot '{}'?", vm_name, snap_name)).wrap());
                    ui.add_space(8.0);
                    ui.add(egui::Label::new(egui::RichText::new(text.as_str()).color(pal.ink_soft)).wrap());
                    ui.add_space(8.0);
                    tick(ui, &pal, first, "Take a snapshot of now first, to be able to come back");
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "revert", "Revert", if *first { Look::Primary } else { Look::Danger }, true) {
                            revert_to = Some((*sid, snap.clone(), *first));
                        }
                    });
                });
            }
            Dialog::ConfirmDeleteSnapshot { sid, snap, vm_name, snap_name, memory } => {
                dialog_window(ctx, "Delete Snapshot").show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.add(egui::Label::new(format!("Delete the snapshot '{}' of '{}'?", snap_name, vm_name)).wrap());
                    ui.add_space(8.0);
                    let mine = if *memory { "Its copies of the disks and its saved memory go" } else { "Its copies of the disks go" };
                    let text = format!("{}; the VM itself isn't touched. The space comes back once the storage has merged the disks, in a few minutes. This can't be undone.", mine);
                    ui.add(egui::Label::new(egui::RichText::new(text).color(pal.ink_soft)).wrap());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "trash", "Delete", Look::Danger, true) {
                            delete_snap = Some((*sid, snap.clone()));
                        }
                    });
                });
            }
            Dialog::ConfirmDeleteSnapshots { sid, snaps, vm_name, memory } => {
                dialog_window(ctx, "Delete Snapshots").show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.add(egui::Label::new(format!("Delete these {} snapshots of '{}'?", snaps.len(), vm_name)).wrap());
                    ui.add_space(6.0);
                    // their names (the first eight, then how many more)
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for (_, name) in snaps.iter().take(8) {
                        ui.horizontal(|ui| {
                            paint_icon(ui.painter(), Rect::from_min_size(ui.cursor().min + vec2(4.0, 1.0), vec2(16.0, 16.0)), IconKind::Snapshot, &pal, pal.window);
                            ui.add_space(26.0);
                            ui.add(egui::Label::new(egui::RichText::new(name.as_str()).color(pal.ink)).truncate());
                        });
                    }
                    if snaps.len() > 8 {
                        ui.label(egui::RichText::new(format!("and {} more", snaps.len() - 8)).color(pal.ink_soft));
                    }
                    ui.spacing_mut().item_spacing.y = 8.0;
                    ui.add_space(8.0);
                    let theirs = match *memory {
                        0 => "Their copies of the disks go".to_string(),
                        m if m == snaps.len() => "Their copies of the disks and their saved memory go".to_string(),
                        1 => "Their copies of the disks go, and the saved memory of the one that has it".to_string(),
                        m => format!("Their copies of the disks go, and the saved memory of the {} that have it", m),
                    };
                    let text = format!("{}; the VM itself isn't touched. They're deleted one after the other; the space comes back once the storage has merged the disks, in a few minutes. This can't be undone.", theirs);
                    ui.add(egui::Label::new(egui::RichText::new(text).color(pal.ink_soft)).wrap());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "trash", &format!("Delete {}", snaps.len()), Look::Danger, true) {
                            delete_snaps = Some((*sid, snaps.iter().map(|x| x.0.clone()).collect()));
                        }
                    });
                });
            }
            Dialog::MakeTemplate { sid, vm, source, from, name, description, power_cut, focus, pick, convert } => {
                dialog_window(ctx, if pick.is_empty() { "Make Template" } else { "New Template" }).show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.spacing_mut().item_spacing.y = 8.0;
                    // why the VM chosen can't be made a template now, if it can't
                    let mut blocked: Option<(String, String)> = None;
                    // (from the VM itself, not a snapshot: it can be made the template, as
                    // XenCenter's Convert to Template does)
                    let whole = *source == *vm;
                    *convert &= whole;
                    if pick.is_empty() {
                        let intro = match (*convert, whole) {
                            (true, _) => format!("{} itself becomes the template, to make new VMs from: nothing is copied, and it's no longer a VM.", from),
                            (false, true) => format!("A template from {} (it stays as it is), to make new VMs from. Its disks are copied in an instant on their own storage.", from),
                            (false, false) => format!("A template from {}, to make new VMs from. Its disks are copied in an instant on their own storage.", from),
                        };
                        ui.add(egui::Label::new(egui::RichText::new(intro).color(pal.ink_soft)).wrap());
                    } else {
                        let intro = if *convert {
                            "A template is a shut-down VM that new VMs are made from. The VM chosen becomes the template itself: nothing is copied, and it's no longer a VM."
                        } else {
                            "A template is a shut-down VM's copy that new VMs are made from; the VM stays as it is. Its disks are copied in an instant on their own storage."
                        };
                        ui.add(egui::Label::new(egui::RichText::new(intro).color(pal.ink_soft)).wrap());
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            field_label(ui, "VM:", LABEL_WIDTH);
                            crate::newvm::combo_style(ui, &pal);
                            let now = pick.iter().position(|p| p.sid == *sid && p.vm == *vm).unwrap_or(0);
                            let mut chosen = now;
                            crate::newvm::combo("tpl-vm", pick[now].label.clone(), ui.available_width()).show_ui(ui, |ui| {
                                for (i, p) in pick.iter().enumerate() {
                                    let text = egui::RichText::new(p.label.as_str()).color(if p.why.is_some() { pal.ink_soft } else { pal.ink });
                                    ui.selectable_value(&mut chosen, i, text);
                                }
                            });
                            if chosen != now {
                                // its name and description follow, unless they were changed
                                let (old, new) = (&pick[now], &pick[chosen]);
                                if *name == format!("{} template", old.name) {
                                    *name = format!("{} template", new.name);
                                }
                                let was = format!("From '{}', ", old.name);
                                if description.starts_with(&was) {
                                    *description = format!("From '{}', {}", new.name, &description[was.len()..]);
                                }
                                (*sid, *vm, *source) = (new.sid, new.vm.clone(), new.vm.clone());
                                *from = format!("'{}'", new.name);
                            }
                        });
                        blocked = pick.iter().find(|p| p.sid == *sid && p.vm == *vm).and_then(|p| p.why.clone());
                    }
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        field_label(ui, "Name:", LABEL_WIDTH);
                        let r = text_field(ui, &pal, name, ui.available_width(), false);
                        if *focus {
                            r.request_focus();
                            *focus = false;
                        }
                    });
                    ui.horizontal(|ui| {
                        field_label(ui, "Description:", LABEL_WIDTH);
                        text_field(ui, &pal, description, ui.available_width(), false);
                    });
                    if whole {
                        ui.horizontal(|ui| {
                            field_label(ui, "From:", LABEL_WIDTH);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 4.0;
                                ui.radio_value(convert, false, "A copy of the VM, which stays as it is");
                                ui.radio_value(convert, true, "Turn the VM itself into the template").on_hover_text("XenCenter's Convert to Template: nothing is copied, so it's done in a moment, and the VM is gone from the list");
                            });
                        });
                    }
                    ui.add_space(2.0);
                    if let Some((title, text)) = &blocked {
                        crate::newvm::alert(ui, &pal, false, title, text, None);
                    } else {
                        if *power_cut {
                            crate::newvm::alert(ui, &pal, false, "Taken while the VM was running.", "VMs made from it start as after a power cut: they check their disks, and programs that were busy may need to recover.", None);
                        }
                        generalize_steps(ui, &pal);
                    }
                    ui.add_space(4.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        let ready = !name.trim().is_empty() && blocked.is_none();
                        if dialog_button(ui, &pal, "template", "Make Template", Look::Primary, ready) || (ready && ui.input(|i| i.key_pressed(Key::Enter))) {
                            make_tpl = Some((*sid, vm.clone(), source.clone(), name.trim().to_string(), description.trim().to_string(), *convert));
                        }
                    });
                });
            }
            Dialog::CopyVm { sid, vm, vm_name, name, stores, store, focus, template } => {
                dialog_window(ctx, if *template { "Copy Template" } else { "Copy VM" }).show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.spacing_mut().item_spacing.y = 8.0;
                    let intro = if *template {
                        format!("A new template just like '{}', with its own disks, to change without touching this one.", vm_name)
                    } else {
                        format!("A new VM just like '{}', with its own disks; it starts off. New network cards get new addresses.", vm_name)
                    };
                    ui.add(egui::Label::new(egui::RichText::new(intro).color(pal.ink_soft)).wrap());
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        field_label(ui, "Name:", LABEL_WIDTH);
                        let r = text_field(ui, &pal, name, ui.available_width(), false);
                        if *focus {
                            r.request_focus();
                            *focus = false;
                        }
                    });
                    if !stores.is_empty() {
                        ui.horizontal(|ui| {
                            field_label(ui, "Disks on:", LABEL_WIDTH);
                            crate::newvm::combo_style(ui, &pal);
                            let shown = stores.get(*store).map(|s| s.label()).unwrap_or_default();
                            crate::newvm::combo("copy-sr", shown, ui.available_width()).show_ui(ui, |ui| {
                                for (i, s) in stores.iter().enumerate() {
                                    ui.selectable_value(store, i, s.label());
                                }
                            });
                        });
                    }
                    let chosen = stores.get(*store);
                    let note = chosen.map_or_else(|| CopyStore::INSTANT.to_string(), |s| s.note());
                    ui.add(egui::Label::new(egui::RichText::new(note).size(12.0).color(pal.ink_soft)).wrap());
                    let short = chosen.and_then(|s| s.short());
                    if let Some(why) = &short {
                        ui.add(egui::Label::new(egui::RichText::new(why.as_str()).size(12.5).color(pal.red)).wrap());
                    }
                    ui.add_space(4.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        let ready = !name.trim().is_empty() && short.is_none();
                        if dialog_button(ui, &pal, "copy", "Copy", Look::Primary, ready) || (ready && ui.input(|i| i.key_pressed(Key::Enter))) {
                            let sr = stores.get(*store).filter(|s| !s.instant).map(|s| s.rref.clone());
                            copy_to = Some((*sid, vm.clone(), name.trim().to_string(), sr));
                        }
                    });
                });
            }
            Dialog::ConfirmDeleteNetwork { sid, net, name, text } => {
                dialog_window(ctx, "Delete Network").show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.add(egui::Label::new(format!("Delete the network '{}'?", name)).wrap());
                    ui.add_space(8.0);
                    ui.add(egui::Label::new(egui::RichText::new(text.as_str()).color(pal.ink_soft)).wrap());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "trash", "Delete", Look::Danger, true) {
                            delete_net = Some((*sid, net.clone(), name.clone()));
                        }
                    });
                });
            }
            Dialog::ConfirmDeleteTemplate { sid, tpl, name, disk } => {
                dialog_window(ctx, "Delete Template").show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.add(egui::Label::new(format!("Delete the template '{}'?", name)).wrap());
                    ui.add_space(8.0);
                    let text = format!("Its disks ({}) go too. VMs already made from it aren't touched. This can't be undone.", fmt_bytes(*disk));
                    ui.add(egui::Label::new(egui::RichText::new(text).color(pal.ink_soft)).wrap());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "trash", "Delete", Look::Danger, true) {
                            delete_tpl = Some((*sid, tpl.clone()));
                        }
                    });
                });
            }
            Dialog::ConfirmLeftover { sid, name, refs, server } => {
                dialog_window(ctx, "Left Half Made?").show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.add(egui::Label::new(format!("'{}' was being made when contact with {} was lost.", name, server)).wrap());
                    ui.add_space(8.0);
                    let what = if refs.len() == 1 { "It's there now, but it may be incomplete (its disks only partly copied)" } else { "There are a few of them now, maybe incomplete" };
                    ui.add(egui::Label::new(egui::RichText::new(format!("{}. Delete it, with its disks? To keep it, check that it works first.", what)).color(pal.ink_soft)).wrap());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "check", "Keep it", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "trash", "Delete", Look::Danger, true) {
                            leftover = Some((*sid, refs.clone(), name.clone()));
                        }
                    });
                });
            }
            Dialog::ConfirmHostShutdown { sid, host, name, moving, stopping, coordinator, alone, reboot } => {
                dialog_window(ctx, if *reboot { "Restart Server" } else { "Shut Down Server" }).show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.label(format!("Are you sure you want to {} {}?", if *reboot { "restart" } else { "shut down" }, name));
                    ui.add_space(8.0);
                    let soft = |ui: &mut Ui, text: String| {
                        ui.add(egui::Label::new(egui::RichText::new(text).color(pal.ink_soft)).wrap());
                    };
                    if moving.is_empty() && stopping.is_empty() {
                        soft(ui, "No VMs are running on it.".into());
                    }
                    if !moving.is_empty() {
                        let stay = if *reboot { " They stay there once it's back." } else { "" };
                        soft(ui, format!("These move to the pool's other servers first: {}.{}", moving.join(", "), stay));
                    }
                    if !stopping.is_empty() {
                        if !moving.is_empty() {
                            ui.add_space(4.0);
                        }
                        let why = if *alone { "there's no other server to take them" } else { "their disks are on this server's own storage" };
                        soft(ui, format!("These are shut down, as {}: {}. One without guest tools is turned off the hard way.", why, stopping.join(", ")));
                    }
                    let while_ = if *reboot { "While it restarts" } else { "While it's off" };
                    if *coordinator {
                        ui.add_space(8.0);
                        crate::newvm::alert(ui, &pal, false, "It's the pool's coordinator.", &format!("{}, the pool's other servers can't be managed, from this app or XenCenter.", while_), None);
                    } else if *alone {
                        ui.add_space(8.0);
                        let until = if *reboot { "until it's back, in a few minutes" } else { "until it's back on" };
                        crate::newvm::alert(ui, &pal, false, "It's the only server.", &format!("This app loses its connection to it {}.", until), None);
                    }
                    ui.add_space(8.0);
                    let in_maintenance = self.servers.iter().find(|s| s.id == *sid).and_then(|s| s.data.as_ref()).and_then(|d| d.host(host)).map_or(false, |h| h.in_maintenance());
                    if *reboot && in_maintenance {
                        soft(ui, "It's back in a few minutes, still in maintenance mode; Activities says when it answers.".into());
                    } else if *reboot {
                        soft(ui, "It's back in a few minutes, taking new VMs again; Activities says when it answers.".into());
                    } else {
                        soft(ui, "To turn it on again: Power On here (Wake-on-LAN, when its firmware has it on), or its power button.".into());
                    }
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        // Esc or Cancel keep it on; only a click on the red button shuts it down
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        let (glyph, label) = if *reboot { ("retry", "Restart") } else { ("power", "Shut Down") };
                        if dialog_button(ui, &pal, glyph, label, Look::Danger, true) {
                            shutdown_host = Some((*sid, host.clone(), name.clone(), *reboot));
                        }
                    });
                });
            }
            Dialog::ConfirmMaintenance { sid, host, name, moving, stopping, coordinator } => {
                dialog_window(ctx, "Maintenance Mode").show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.label(format!("Put {} in maintenance mode?", name));
                    ui.add_space(8.0);
                    let soft = |ui: &mut Ui, text: String| {
                        ui.add(egui::Label::new(egui::RichText::new(text).color(pal.ink_soft)).wrap());
                    };
                    soft(ui, "It stops taking new VMs, and stays so till you take it out of maintenance mode.".into());
                    ui.add_space(4.0);
                    if moving.is_empty() && stopping.is_empty() {
                        soft(ui, "No VMs are running on it.".into());
                    }
                    if !moving.is_empty() {
                        soft(ui, format!("These move to the pool's other servers: {}.", moving.join(", ")));
                    }
                    if !stopping.is_empty() {
                        let why = if moving.is_empty() && !leaving_somewhere(&self.servers, *sid, host) { "there's no other server to take them" } else { "their disks are on this server's own storage" };
                        soft(ui, format!("These are shut down, as {}: {}. One without guest tools is turned off the hard way.", why, stopping.join(", ")));
                    }
                    if *coordinator {
                        ui.add_space(4.0);
                        soft(ui, "It stays the pool's coordinator: the pool is still managed through it.".into());
                    }
                    if !moving.is_empty() || !stopping.is_empty() {
                        ui.add_space(4.0);
                        soft(ui, "When it comes out, they can come back to it.".into());
                    }
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        let look = if stopping.is_empty() { Look::Primary } else { Look::Danger };
                        if dialog_button(ui, &pal, "wrench", "Enter Maintenance Mode", look, true) {
                            maint = Some((*sid, host.clone(), name.clone(), None));
                        }
                    });
                });
            }
            Dialog::AlertRules(d) => match alerts::rules_window(ctx, &pal, d) {
                RulesAct::Close => close = true,
                RulesAct::Save => save_rules = true,
                RulesAct::Nothing => {}
            },
            Dialog::ExitMaintenance { sid, host, name, moved, stopped, back } => {
                dialog_window(ctx, "Exit Maintenance Mode").show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.label(format!("Take {} out of maintenance mode?", name));
                    ui.add_space(8.0);
                    let soft = |ui: &mut Ui, text: String| {
                        ui.add(egui::Label::new(egui::RichText::new(text).color(pal.ink_soft)).wrap());
                    };
                    soft(ui, "It takes new VMs again.".into());
                    if !moved.is_empty() || !stopped.is_empty() {
                        ui.add_space(8.0);
                        let n = moved.len() + stopped.len();
                        tick(ui, &pal, back, if n == 1 { "Bring back the VM it had".to_string() } else { format!("Bring back the {} VMs it had", n) });
                        ui.horizontal(|ui| {
                            ui.add_space(24.0);
                            ui.vertical(|ui| {
                                if !moved.is_empty() {
                                    soft(ui, format!("Moved back to it, without stopping: {}.", moved.join(", ")));
                                }
                                if !stopped.is_empty() {
                                    soft(ui, format!("Started on it again: {}.", stopped.join(", ")));
                                }
                            });
                        });
                    }
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "wrench", "Exit Maintenance Mode", Look::Primary, true) {
                            maint = Some((*sid, host.clone(), name.clone(), Some(*back && !(moved.is_empty() && stopped.is_empty()))));
                        }
                    });
                });
            }
            Dialog::Update(d) => {
                let current = env!("CARGO_PKG_VERSION");
                dialog_window(ctx, "Update").show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.label(egui::RichText::new(format!("Simple VM Manager {} is out", d.release.version)).font(FontId::new(15.0, FontFamily::Name("bold".into()))).color(pal.ink));
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(format!("You have {}.", current)).color(pal.ink_soft));
                        if !d.release.page.is_empty() {
                            ui.hyperlink_to("What's new", &d.release.page);
                        }
                    });
                    ui.add_space(10.0);
                    let can = d.exe.is_some() && d.release.download.is_some() && d.release.signature.is_some();
                    if let Some(t) = &d.transfer {
                        // downloading: the bar, then "starting"
                        let (sent, total) = (t.sent.load(Ordering::Relaxed), t.total.load(Ordering::Relaxed).max(1));
                        let done = t.finishing.load(Ordering::Relaxed);
                        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
                        progress_bar(ui.painter(), r, (sent as f32 / total as f32).min(1.0), if done { pal.green } else { pal.blue }, &pal);
                        ui.add_space(4.0);
                        let what = if done { "Starting the new version…".to_string() } else { format!("Downloading…  {} of {}", fmt_bytes(sent as i64), fmt_bytes(total as i64)) };
                        ui.label(egui::RichText::new(what).size(12.5).color(pal.ink_soft));
                        crate::shown::repaint_after(ctx, Duration::from_millis(100));
                    } else if !can {
                        let why = if d.release.download.is_none() {
                            "There's no ready-made copy for this kind of computer: get it from the release page."
                        } else if d.release.signature.is_none() {
                            "This version isn't signed yet (that comes a few minutes after it's out): try again in a little while."
                        } else {
                            "This copy can't update itself: it was installed by the system's package manager, or runs from a build of the source. Update it the way you installed it, e.g. in your copy of the source: git pull && makepkg -si (or ./install.sh)."
                        };
                        ui.add(egui::Label::new(egui::RichText::new(why).color(pal.ink_soft)).wrap());
                    } else {
                        ui.add(egui::Label::new(egui::RichText::new("Update downloads it from GitHub, puts it in this one's place and opens it again. Your servers and settings stay as they are.").color(pal.ink_soft)).wrap());
                    }
                    if let Some(e) = &d.error {
                        ui.add_space(6.0);
                        ui.add(egui::Label::new(egui::RichText::new(format!("Couldn't update. {}", e)).color(pal.red)).wrap());
                    }
                    if let (Some(why), true, None) = (blocked, can, &d.transfer) {
                        ui.add_space(6.0);
                        ui.add(egui::Label::new(egui::RichText::new(why).size(12.5).color(pal.caution_ink)).wrap());
                    }
                    ui.add_space(14.0);
                    dialog_buttons(ui, |ui| {
                        if let Some(t) = &d.transfer {
                            if !t.finishing.load(Ordering::Relaxed) && dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) {
                                t.cancel.store(true, Ordering::Relaxed);
                            }
                            return;
                        }
                        if can {
                            if dialog_button(ui, &pal, "close", "Later", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                                close = true;
                            }
                            let label = if d.error.is_some() { "Try again" } else { "Update" };
                            if dialog_button(ui, &pal, "download", label, Look::Primary, blocked.is_none()) {
                                start_update = true;
                            }
                        } else {
                            if dialog_button(ui, &pal, "close", "Close", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                                close = true;
                            }
                            if crate::update::web_page(&d.release.page) && dialog_button(ui, &pal, "globe", "Open the release page", Look::Primary, true) {
                                ctx.open_url(egui::OpenUrl::new_tab(&d.release.page));
                                close = true;
                            }
                        }
                    });
                });
            }
            Dialog::Settings { startup } => {
                dialog_window(ctx, "Settings").show(ctx, |ui| {
                    ui.set_width(440.0);
                    let label_w = 70.0;
                    let heading = |ui: &mut Ui, text: &str| {
                        ui.label(egui::RichText::new(text).font(FontId::new(14.0, FontFamily::Name("bold".into()))).color(pal.ink));
                        ui.add_space(8.0);
                    };
                    let note = |ui: &mut Ui, text: &str| {
                        ui.horizontal(|ui| {
                            ui.add_space(label_w + ui.spacing().item_spacing.x + 2.0);
                            ui.add(egui::Label::new(egui::RichText::new(text).size(12.0).color(pal.ink_soft)).wrap());
                        });
                    };
                    heading(ui, "Appearance");
                    ui.horizontal(|ui| {
                        field_label(ui, "Theme:", label_w);
                        let modes = [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System];
                        let mut chosen = modes.iter().position(|m| *m == theme_mode).unwrap_or(2);
                        if crate::isolib::segmented(ui, &pal, &["Light", "Dark", "System"], &mut chosen, ui.available_width()) {
                            theme = Some(modes[chosen]);
                        }
                    });
                    ui.add_space(2.0);
                    note(ui, "System follows your desktop's light or dark setting.");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        field_label(ui, "Size:", label_w);
                        let mut chosen = ZOOMS.iter().enumerate().min_by(|a, b| (a.1 - zoom_now).abs().total_cmp(&(b.1 - zoom_now).abs())).map_or(1, |(i, _)| i);
                        let names: Vec<String> = ZOOMS.iter().map(|z| format!("{:.0}%", z * 100.0)).collect();
                        let names: Vec<&str> = names.iter().map(String::as_str).collect();
                        if crate::isolib::segmented(ui, &pal, &names, &mut chosen, ui.available_width()) {
                            zoom = Some(ZOOMS[chosen]);
                        }
                    });
                    ui.add_space(2.0);
                    note(ui, "How big everything is drawn. Ctrl + and Ctrl - change it too.");
                    ui.add_space(18.0);

                    heading(ui, "Saved passwords");
                    let mut rows: Vec<&(String, String)> = saved_keys.iter().collect();
                    rows.sort();
                    match keychain {
                        None => note_left(ui, &pal, "Looking at the system's keychain…"),
                        Some(false) => note_left(ui, &pal, "This system has no keychain (Secret Service), so passwords can't be saved."),
                        Some(true) if rows.is_empty() => note_left(ui, &pal, "None yet. Tick Remember password when you connect to keep one."),
                        Some(true) => {
                            egui::Frame::NONE.edge(Stroke::new(1.0_f32, pal.border)).corner_radius(CornerRadius::same(8)).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = 0.0;
                                for (n, (h, u)) in rows.iter().map(|k| (&k.0, &k.1)).enumerate() {
                                    if n > 0 {
                                        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                                        ui.painter().line_segment([r.left_center(), r.right_center()], Stroke::new(1.0_f32, pal.border));
                                    }
                                    let w = ui.available_width();
                                    ui.allocate_ui_with_layout(vec2(w, 40.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                        ui.add_space(12.0);
                                        let at_start = startup.iter().any(|(sh, su)| sh.eq_ignore_ascii_case(h) && su == u);
                                        // one line or two, in the middle of the row
                                        let (big, small) = ui.fonts_mut(|f| (f.row_height(&egui::TextStyle::Body.resolve(ui.style())), f.row_height(&FontId::proportional(11.5))));
                                        let tall = big + if at_start { small + 1.0 } else { 0.0 };
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            ui.add_space(((40.0 - tall) / 2.0).max(0.0));
                                            ui.label(egui::RichText::new(format!("{}  ·  {}", h, u)).color(pal.ink));
                                            if at_start {
                                                ui.label(egui::RichText::new("Connects when the app starts").size(11.5).color(pal.ink_soft));
                                            }
                                        });
                                        let rest = ui.available_width();
                                        ui.allocate_ui_with_layout(vec2(rest, 40.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            ui.add_space(6.0);
                                            let tip = "Delete this password from the keychain; the app stops connecting here when it starts";
                                            if flat_button(ui, "trash", "Forget", Some(pal.red), true, false, &pal).on_hover_text(tip).clicked() {
                                                forget = Some(((*h).clone(), (*u).clone()));
                                            }
                                        });
                                    });
                                }
                            });
                        }
                    }
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("Passwords are kept in your system's keychain, never in the app's own files.").size(12.0).color(pal.ink_soft));
                    ui.add_space(18.0);

                    heading(ui, "Storage");
                    tick(ui, &pal, &mut repair_on, "Mount storage again when it's found unmounted");
                    ui.add_space(2.0);
                    ui.add(egui::Label::new(egui::RichText::new("As after a server started while the share was off. Each is tried once while it stays so; History says how it went.").size(12.0).color(pal.ink_soft)).wrap());
                    ui.add_space(18.0);

                    heading(ui, "Console");
                    tick(ui, &pal, &mut clipboard_on, "Put what's copied in a console on this computer's clipboard");
                    ui.add_space(2.0);
                    ui.add(egui::Label::new(egui::RichText::new("Text copied in a console (a Windows VM with XenServer VM Tools, or text selected on a server's) comes onto this computer's clipboard. No key pastes this computer's clipboard into a console: Type the clipboard, in Actions, types it there.").size(12.0).color(pal.ink_soft)).wrap());
                    ui.add_space(18.0);

                    // each connected pool's license: a click looks into it
                    if !licenses.is_empty() {
                        heading(ui, "XenServer licenses");
                        // its name and a way in on one line, how it stands under it
                        for (sid, name, text, st) in &licenses {
                            ui.horizontal(|ui| {
                                let (r, _) = ui.allocate_exact_size(vec2(12.0, 18.0), Sense::hover());
                                ui.painter().circle_filled(r.center(), 4.0, crate::pool_update::tone(&pal, *st));
                                ui.label(egui::RichText::new(name.as_str()).color(pal.ink));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.add(egui::Label::new(egui::RichText::new("Look into it  ›").size(13.0).color(pal.link)).sense(Sense::click())).on_hover_text("What each server has, its license server, why it stands so, and what to do; and changing the license server").on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                        look_license = Some(*sid);
                                    }
                                });
                            });
                            ui.horizontal(|ui| {
                                ui.add_space(12.0 + ui.spacing().item_spacing.x);
                                ui.add(egui::Label::new(egui::RichText::new(text.as_str()).size(12.5).color(pal.ink_soft)).wrap());
                            });
                        }
                        ui.add_space(18.0);
                    }

                    heading(ui, "Updates");
                    tick(ui, &pal, &mut updates_on, "Look for a new version when the app starts");
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let label = if update_checking { "Looking…" } else { "Check now" };
                        if flat_button(ui, "rescan", label, None, !update_checking, false, &pal).on_hover_text("Ask GitHub for the latest version").clicked() {
                            check_now = true;
                        }
                        if let Some(n) = &update_note {
                            ui.add(egui::Label::new(egui::RichText::new(n.as_str()).size(12.5).color(pal.ink_soft)).wrap());
                        } else {
                            ui.label(egui::RichText::new(format!("This is version {}.", env!("CARGO_PKG_VERSION"))).size(12.5).color(pal.ink_soft));
                        }
                    });
                    ui.add_space(14.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "check", "Close", Look::Primary, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                    });
                });
                if let Some(k) = &forget {
                    startup.retain(|(h, u)| !(h.eq_ignore_ascii_case(&k.0) && *u == k.1));
                }
            }
            Dialog::ConfirmSr { sid, sr, text } => {
                dialog_window(ctx, "Disconnect ISO Library").show(ctx, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(text.as_str());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        // Esc or Cancel keep it; only a click on the red button disconnects
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        if dialog_button(ui, &pal, "disconnect", "Disconnect", Look::Danger, true) {
                            forget_sr = Some((*sid, sr.clone()));
                        }
                    });
                });
            }
            Dialog::ConfirmEditVm { sid, vm, change, title, text } => {
                dialog_window(ctx, title.as_str()).show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.add(egui::Label::new(text.as_str()).wrap());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "close", "Cancel", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                        // (a whole disk isn't deleted, only taken off)
                        let (glyph, label, look) = if matches!(change, VmChange::RemoveWhole { .. }) { ("check", "Take It Off", Look::Primary) } else { ("trash", "Remove", Look::Danger) };
                        if dialog_button(ui, &pal, glyph, label, look, true) {
                            edit_now = Some((*sid, vm.clone(), change.clone()));
                        }
                    });
                });
            }
            Dialog::LogDetail { copied, .. } => match &detail {
                None => close = true,
                Some(e) => {
                    let running = e.status == "In progress";
                    dialog_window(ctx, if e.progress.is_some() { "Activity" } else { "Log Entry" }).show(ctx, |ui| {
                        ui.set_width(560.0);
                        ui.spacing_mut().item_spacing.y = 6.0;
                        // what happened, after its result's dot (a ring while it runs)
                        ui.horizontal_top(|ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(18.0, 20.0), Sense::hover());
                            let icon = Rect::from_center_size(r.center(), vec2(14.0, 14.0));
                            if running {
                                paint_icon(ui.painter(), icon, IconKind::Busy(Tone::Accent), &pal, pal.surface);
                            } else {
                                ui.painter().circle_filled(icon.center(), 4.5, status_color(&e.status, &pal));
                            }
                            ui.add(egui::Label::new(egui::RichText::new(e.text.as_str()).font(FontId::new(14.0, FontFamily::Name("bold".into()))).color(pal.ink)).wrap());
                        });
                        let mut facts = vec![("Server", e.server.clone()), ("About", e.obj.clone()), ("At", e.time.clone())];
                        facts.push(("Result", if running { format!("Under way for {}", fmt_took(e.started.elapsed())) } else { e.status.clone() }));
                        let fraction = detail_fraction.or_else(|| e.progress.as_ref().and_then(|p| p.fraction()));
                        if let (true, Some(f)) = (running, fraction) {
                            facts.push(("Progress", format!("{}%", (f * 100.0).round())));
                        }
                        if let Some(quiet) = e.progress.as_ref().and_then(|p| p.silent_for()).filter(|d| running && d.as_secs() >= 5) {
                            facts.push(("Server", format!("no answer for {} s; given up at {} s", quiet.as_secs(), LOST_AFTER.as_secs())));
                        }
                        egui::Grid::new("log-facts").num_columns(2).spacing(vec2(16.0, 4.0)).show(ui, |ui| {
                            for (k, v) in facts.iter().filter(|(_, v)| !v.is_empty()) {
                                ui.label(egui::RichText::new(*k).color(pal.ink_soft));
                                ui.add(egui::Label::new(v.as_str()).wrap());
                                ui.end_row();
                            }
                        });
                        ui.add_space(6.0);
                        // the calls made to the server, and its answers; a call left without one
                        // (the demo's) gets the result
                        let lines = e.progress.as_ref().map(|p| p.trace.lines()).unwrap_or_default();
                        if lines.is_empty() {
                            ui.label(egui::RichText::new(if running { "Nothing asked of the server yet." } else { "Nothing was asked of the server for this." }).color(pal.ink_soft));
                        } else {
                            let shown = Trace::default();
                            for (k, l) in &lines {
                                shown.push(*k, l.clone());
                            }
                            if !running && lines.last().map_or(false, |l| l.0 == Said::Asked) {
                                shown.push(if e.status == "Failed" { Said::Error } else { Said::Answer }, if e.status == "Failed" { e.text.clone() } else { "OK".into() });
                            }
                            crate::newvm::transcript(ui, &pal, &shown, copied, running, None);
                        }
                        if running {
                            crate::shown::repaint_after(ui.ctx(), Duration::from_millis(500));
                        }
                        ui.add_space(8.0);
                        dialog_buttons(ui, |ui| {
                            if dialog_button(ui, &pal, "check", "Close", Look::Primary, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                                close = true;
                            }
                            if let (Some((log, export)), true) = (detail_stream, running) {
                                let label = if export { "Stop Export" } else { "Stop Import" };
                                if dialog_button(ui, &pal, "close", label, Look::Danger, true) {
                                    stop_stream = Some(log);
                                }
                            }
                        });
                    });
                }
            },
            Dialog::CertChanged { host, old, new } => {
                dialog_window(ctx, "Certificate Changed").show(ctx, |ui| {
                    ui.set_max_width(460.0);
                    ui.label(egui::RichText::new(format!("{} isn't showing the certificate it had before.", host)).strong());
                    ui.add_space(4.0);
                    ui.add(egui::Label::new("Nothing was sent to it. If you renewed its certificate, or reinstalled the server, trust the new one. If not, don't: someone between this computer and the server may be posing as it, to take the password.").wrap());
                    ui.add_space(6.0);
                    // (to compare with the server's own, for who wants to)
                    egui::CollapsingHeader::new(egui::RichText::new("The certificates").size(12.5).color(pal.ink_soft)).id_salt("cert-changed-fps").default_open(false).show(ui, |ui| {
                        for (what, fp) in [("Before", old.as_str()), ("Now", new.as_str())] {
                            ui.label(egui::RichText::new(what).size(12.0).color(pal.ink_soft));
                            ui.label(egui::RichText::new(crate::pins::shown(fp)).font(FontId::monospace(10.5)).color(pal.ink_soft));
                        }
                    });
                    ui.add_space(10.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "check", "Trust the New Certificate", Look::Primary, true) {
                            cert = Some((host.clone(), Some(new.clone())));
                        }
                        if dialog_button(ui, &pal, "close", "Don't Trust It", Look::Plain, true) || ui.input(|i| i.key_pressed(Key::Escape)) {
                            cert = Some((host.clone(), None));
                        }
                    });
                });
            }
            Dialog::Message { title, text } => {
                dialog_window(ctx, title.as_str()).show(ctx, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(text.as_str());
                    ui.add_space(12.0);
                    dialog_buttons(ui, |ui| {
                        if dialog_button(ui, &pal, "check", "OK", Look::Primary, true) {
                            close = true;
                        }
                    });
                });
            }
        }
        // (the screenshot of an update under way: it starts once the list is read)
        // (and one that stops: a VM can't move, and none is to be shut down)
        let shot_update = matches!(self.shot_show.as_str(), "pool-updating" | "pool-update-stopped");
        if self.shot_path.is_some() && shot_update && matches!(pool_action, PoolUpdateAction::None) {
            if let Some(v) = pool_view.as_ref().filter(|v| v.run.is_none()) {
                if let Some(plan) = v.plan(true, if self.shot_show == "pool-updating" { crate::pool_update::Stuck::Carry } else { crate::pool_update::Stuck::Keep }) {
                    pool_action = PoolUpdateAction::Install(plan);
                }
            }
        }
        match move_action {
            Some((_, MoveAction::Close)) => close = true,
            Some((sid, MoveAction::Move(m))) => {
                close = true;
                self.move_vm(sid, m, ctx);
            }
            _ => {}
        }
        match many_action {
            Some((_, MoveManyAction::Close)) => close = true,
            Some((sid, MoveManyAction::Move(list))) => {
                close = true;
                self.move_many(sid, list, ctx);
            }
            _ => {}
        }
        if let Some(sid) = look_license {
            self.open_license(sid, ctx);
        }
        match reconnect_action {
            ReconnectAction::None => {}
            ReconnectAction::Close => close = true,
            ReconnectAction::Go(address) => {
                if let Dialog::Reconnect(d) = &self.dialog {
                    let (sid, sr) = (d.sid, d.sr.clone());
                    // the dialog stays, following it
                    let live = self.reconnect_job(sid, sr, address.clone(), ctx);
                    if let Dialog::Reconnect(d) = &mut self.dialog {
                        let (sid, sr, name, was) = (d.sid, d.sr.clone(), d.name.clone(), d.was.clone());
                        **d = ReconnectDialog::new(sid, sr, name, was).following(live, address);
                    }
                }
            }
            ReconnectAction::Stop => {
                if let Some(l) = match &self.dialog {
                    Dialog::Reconnect(d) => d.live.clone(),
                    _ => None,
                } {
                    l.lock().unwrap().stop = true;
                }
            }
        }
        match whole_action {
            WholeAction::None => {}
            WholeAction::Close => close = true,
            WholeAction::Look => {
                if let Dialog::WholeDisk(d) = &self.dialog {
                    let (sid, vm, host) = (d.sid, d.vm.clone(), d.host.clone());
                    self.look_for_disks(sid, vm, host, ctx);
                }
            }
            WholeAction::Give(vdi, name) => {
                if let Dialog::WholeDisk(d) = &self.dialog {
                    edit_now = Some((d.sid, d.vm.clone(), VmChange::AddWhole { vdi, name }));
                }
            }
        }
        match license_action {
            LicenseAction::None => {}
            LicenseAction::Close => close = true,
            LicenseAction::Pick(sid) => self.open_license(sid, ctx),
            LicenseAction::Test => {
                if let Dialog::License(d) = &self.dialog {
                    let sid = d.sid;
                    self.refresh_soon(sid);
                    // its alerts read again too
                    if let Some(c) = self.messages.get_mut(&sid) {
                        c.full_at = Instant::now().checked_sub(Duration::from_secs(3600)).unwrap_or(c.full_at);
                    }
                }
                self.license_probe(ctx);
            }
            LicenseAction::Renew => {
                if let Dialog::License(d) = &self.dialog {
                    let sid = d.sid;
                    self.license_renew(sid, None, ctx);
                }
            }
            LicenseAction::Change(address, port) => {
                if let Dialog::License(d) = &self.dialog {
                    let sid = d.sid;
                    self.license_renew(sid, Some((address, port)), ctx);
                }
            }
        }
        match pool_action {
            PoolUpdateAction::None => {}
            PoolUpdateAction::Close => {
                close = true;
                if let Dialog::PoolUpdate(d) = &self.dialog {
                    let sid = d.sid;
                    if self.pool_runs.get(&sid).map_or(false, |r| r.ended().is_some()) {
                        self.unseen_runs.remove(&sid);
                    }
                }
            }
            PoolUpdateAction::Pick(sid) => self.dialog = Dialog::PoolUpdate(Box::new(PoolUpdateDialog::new(sid, self.schedule_of(sid)))),
            PoolUpdateAction::Reread => {
                if let Dialog::PoolUpdate(d) = &self.dialog {
                    let sid = d.sid;
                    self.pool_updates.remove(&sid);
                }
            }
            PoolUpdateAction::Check => {
                if let Dialog::PoolUpdate(d) = &self.dialog {
                    let sid = d.sid;
                    self.sync_pool(sid, ctx);
                }
            }
            PoolUpdateAction::Install(plan) => {
                if let Dialog::PoolUpdate(d) = &self.dialog {
                    let sid = d.sid;
                    // (done by hand: not again at its time)
                    if let Some(host) = self.schedule_of(sid).map(|x| x.host.clone()) {
                        self.set_schedule(&host, None);
                    }
                    self.unseen_runs.remove(&sid);
                    self.update_pool(sid, plan, ctx);
                }
            }
            PoolUpdateAction::Schedule { at, restart, stuck, awake } => {
                if let Dialog::PoolUpdate(d) = &self.dialog {
                    let sid = d.sid;
                    if let Some(host) = self.server(sid).map(|s| s.conn.hostname()) {
                        self.schedule_update(sid, Scheduled { host, at, restart, stuck, awake, missed: None });
                    }
                }
            }
            PoolUpdateAction::Unschedule => {
                if let Dialog::PoolUpdate(d) = &self.dialog {
                    let sid = d.sid;
                    if let Some(x) = self.schedule_of(sid).cloned() {
                        if x.missed.is_none() {
                            let server = self.server(sid).map(|s| s.name()).unwrap_or_default();
                            self.add_log(sid, &server, None, &server, &format!("Cancelled {}'s update scheduled for {}", server, update_schedule::when(x.at, unix_now())), "Done");
                        }
                        self.set_schedule(&x.host, None);
                    }
                }
            }
            PoolUpdateAction::Upgrade => {
                if let Dialog::PoolUpdate(d) = &self.dialog {
                    let sid = d.sid;
                    self.open_upgrade(sid);
                }
            }
        }
        match upgrade_action {
            UpgradeAction::None => {}
            UpgradeAction::Close => close = true,
            UpgradeAction::Pick(sid) => self.open_upgrade(sid),
            UpgradeAction::Check(ask) => self.upgrade_check(ask, ctx),
            UpgradeAction::Start(plan) => {
                if let Dialog::PoolUpgrade(d) = &self.dialog {
                    let sid = d.sid;
                    self.upgrade_pool(sid, plan, ctx);
                }
            }
        }
        if let Some((host, trusted)) = cert {
            close = true;
            match trusted {
                Some(fp) => {
                    crate::pins::trust(&host, &fp);
                    let sid = self.servers.iter().find(|s| s.conn.hostname().eq_ignore_ascii_case(&host)).map_or(0, |s| s.id);
                    self.add_log(sid, &host, None, &host, &format!("Trusted {}'s new certificate", host), "Done");
                    // the servers not connected try again now
                    for s in self.servers.iter_mut().filter(|s| s.state != ConnState::Connected) {
                        s.next_refresh = Instant::now();
                        if s.state == ConnState::Disconnected {
                            s.state = ConnState::Connecting;
                        }
                    }
                }
                None => crate::pins::dismiss(&host),
            }
        }
        if close {
            self.dialog = Dialog::None;
        }
        match tool_step {
            crate::hosttools::ToolAction::None => {}
            crate::hosttools::ToolAction::Close => self.dialog = Dialog::None,
            crate::hosttools::ToolAction::Browse => self.tool_browse(ctx),
            crate::hosttools::ToolAction::Go => self.tool_go(ctx),
        }
        // from the Close question: stay (the dialog that was open comes back), or go
        match close_app {
            Some(false) => {
                if let Dialog::ConfirmClose { back, .. } = std::mem::replace(&mut self.dialog, Dialog::None) {
                    self.dialog = *back;
                }
            }
            Some(true) => {
                self.closing = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            None => {}
        }
        if let Some((h, u, p, remember)) = add {
            self.dialog = Dialog::None;
            if let Some(dup) = self.servers.iter().find(|s| !s.conn.is_demo() && s.conn.hostname().eq_ignore_ascii_case(&h)).map(|s| s.id) {
                self.remove_server(dup, false);
            }
            self.add_server(Arc::new(RealConnection::new(&h, &u, &p).with_members(load_members(&h))));
            if let Some(s) = self.servers.last_mut() {
                // (the keychain may still be being looked for; only a missing one rules saving out)
                s.pending_save = (self.keychain != Some(false)).then_some((remember, p));
            }
        }
        if let Some((sid, lib)) = iso {
            self.start_iso_library(sid, lib, ctx);
        }
        if let Some((sid, st)) = storage {
            self.start_storage(sid, st, ctx);
        }
        if let Some((sid, nw)) = network {
            self.start_network(sid, nw, ctx);
        }
        if let Some((sid, x)) = network_edit {
            self.start_network_edit(sid, x, ctx);
        }
        if let Some((sid, net, name)) = delete_net {
            self.dialog = Dialog::None;
            self.delete_network(sid, net, name, ctx);
        }
        if let Some((sid, server)) = browse {
            self.browse_exports(sid, server, ctx);
        }
        if let Some((sid, sr, lib)) = reattach {
            self.reattach_job(sid, sr, lib, ctx);
        }
        if let Some((sid, sr, web)) = upload {
            self.dialog = Dialog::None;
            match web {
                None => self.pick_iso(sid, sr, ctx),
                Some((src, name)) => self.start_upload(sid, sr, src, Some(name), ctx),
            }
        }
        if let Some((sid, spec, trace)) = new_vm {
            self.create_vm(sid, spec, trace, ctx);
        }
        if pick_xva {
            self.pick_xva(ctx);
        }
        if let Some((sid, imp)) = import {
            self.start_import(sid, imp, ctx);
        }
        if let Some((dir, name)) = export_browse {
            self.pick_export_path(dir, name, ctx);
        }
        if let Some(path) = export_now {
            if let Dialog::Export(d) = std::mem::replace(&mut self.dialog, Dialog::None) {
                self.start_export(&d, path, ctx);
            }
        }
        if let Some(dir) = export_folder {
            self.pick_export_folder(dir, ctx);
        }
        if export_many {
            if let Dialog::ExportMany(d) = std::mem::replace(&mut self.dialog, Dialog::None) {
                let jobs: VecDeque<(ExportDialog, PathBuf)> = d.jobs().into();
                let total = jobs.len();
                self.next_export(ExportBatch { log: 0, next: jobs, total }, ctx);
            }
        }
        if let Some(log) = stop_stream {
            if let Some((t, _, _)) = self.streams.get(&log) {
                t.cancel.store(true, Ordering::Relaxed);
            }
        }
        for (sid, sr, host) in checks {
            self.check_sr(sid, sr, host, ctx);
        }
        if let Some((sid, sr, vdi, name)) = delete_iso {
            self.dialog = Dialog::None;
            self.delete_iso(sid, sr, vdi, name, ctx);
        }
        if updates_on != self.check_updates {
            self.check_updates = updates_on;
            self.save_settings();
        }
        if repair_on != self.auto_repair {
            self.auto_repair = repair_on;
            self.auto_tried.clear();
            self.save_settings();
        }
        if clipboard_on != self.share_clipboard {
            self.share_clipboard = clipboard_on;
            self.save_settings();
        }
        if check_now {
            self.update_note = None;
            self.look_for_update(true, ctx);
        }
        if start_update {
            self.install_update(ctx);
        }
        if let Some(m) = theme {
            self.theme_mode = m;
            self.apply_theme(ctx);
            self.save_settings();
        }
        if let Some(z) = zoom {
            self.zoom = z;
            ctx.set_zoom_factor(z);
            self.save_settings();
        }
        if let Some((h, u)) = forget {
            self.keep_password(&h, &u, None);
        }
        if let Some((sid, host, name, reboot)) = shutdown_host {
            self.dialog = Dialog::None;
            self.shutdown_host(sid, host, name, reboot, ctx);
        }
        if let Some((sid, host, name, exit)) = maint {
            self.dialog = Dialog::None;
            self.maintenance(sid, host, name, exit, ctx);
        }
        if save_rules {
            self.save_alert_rules(ctx);
        }
        if let Some((sid, vm, name, disks)) = delete_vm {
            self.dialog = Dialog::None;
            self.delete_vm(sid, vm, name, disks, ctx);
        }
        if let Some((sid, vm, name, description, memory)) = take_snap {
            self.dialog = Dialog::None;
            self.take_snapshot(sid, vm, name, description, memory, ctx);
        }
        if let Some((vms, name, description, memory)) = take_many {
            self.dialog = Dialog::None;
            for (sid, vm, _, can_memory) in vms {
                self.take_snapshot(sid, vm, name.clone(), description.clone(), memory && can_memory, ctx);
            }
            self.snap_view.picked.clear();
        }
        match sched_edit {
            Some(EditAction::Close) => self.dialog = Dialog::None,
            Some(EditAction::Save(sid, x)) => self.save_schedule(sid, x, ctx),
            Some(EditAction::None) | None => {}
        }
        match ip_action {
            Some(IpAction::Close) => self.dialog = Dialog::None,
            Some(IpAction::Save(c)) => self.change_ip(c, ctx),
            Some(IpAction::None) | None => {}
        }
        match sched_pick {
            Some(PickAction::Close) => self.dialog = Dialog::None,
            Some(PickAction::Set(sid, vms, vmss)) => self.set_vm_schedule(sid, format!("pick:{}", sid), vms, vmss, ctx),
            Some(PickAction::New(sid, vms)) => {
                let shift = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.schedule_shift());
                self.dialog = Dialog::Schedule(Box::new(ScheduleDialog::new(sid, None, vms, shift)));
            }
            Some(PickAction::Edit(sid, vmss)) => {
                if let Some((x, d)) = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.schedules.iter().find(|x| x.rref == vmss).map(|x| (x, d))) {
                    self.dialog = Dialog::Schedule(Box::new(ScheduleDialog::new(sid, Some(x), vec![], d.schedule_shift())));
                }
            }
            Some(PickAction::None) | None => {}
        }
        if let Some((sid, snap, first)) = revert_to {
            self.dialog = Dialog::None;
            self.revert(sid, snap, first, ctx);
        }
        if let Some((sid, snap)) = delete_snap {
            self.dialog = Dialog::None;
            self.delete_snapshots(sid, vec![snap], ctx);
        }
        if let Some((sid, snaps)) = delete_snaps {
            self.dialog = Dialog::None;
            self.delete_snapshots(sid, snaps, ctx);
        }
        if let Some((sid, vm, source, name, description, convert)) = make_tpl {
            self.dialog = Dialog::None;
            self.make_template(sid, vm, source, name, description, convert, ctx);
        }
        if let Some((sid, vm, name, sr)) = copy_to {
            self.dialog = Dialog::None;
            self.copy_vm(sid, vm, name, sr, ctx);
        }
        if let Some((sid, tpl)) = delete_tpl {
            self.dialog = Dialog::None;
            self.delete_template(sid, tpl, ctx);
        }
        if let Some((sid, vm, change)) = edit_now {
            self.dialog = Dialog::None;
            self.edit_vm(sid, vm, change, ctx);
        }
        if let Some((sid, refs, name)) = leftover {
            self.dialog = Dialog::None;
            for r in refs {
                self.delete_vm(sid, r, name.clone(), true, ctx);
            }
        }
        if let Some((sid, sr)) = forget_sr {
            self.dialog = Dialog::None;
            self.sr_job(sid, sr, true, ctx);
        }
        if let Some((a, sid, vm)) = confirm {
            self.dialog = Dialog::None;
            self.run_action(a, sid, vm);
        }
    }

    fn shortcuts(&self, ctx: &egui::Context, sel: &Node) -> Vec<Intent> {
        let mut out = vec![];
        if !matches!(self.dialog, Dialog::None) || console::has_focus(ctx) {
            return out; // keys go to the dialog, or to the VM's console
        }
        let keys = [(Key::B, Shortcut::CtrlB), (Key::E, Shortcut::CtrlE), (Key::R, Shortcut::CtrlR), (Key::Y, Shortcut::CtrlY)];
        for (k, sc) in keys {
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, k)) {
                // Ctrl+Y belongs to Suspend and Resume: use the one that can run for this VM.
                let pick = ACTIONS.iter().position(|a| a.shortcut == sc && self.can_run(a, sel));
                let first = ACTIONS.iter().position(|a| a.shortcut == sc);
                if let Some(i) = pick.or(first) {
                    out.push(Intent::Action(i));
                }
            }
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F5)) {
            out.push(Intent::Refresh(None));
        }
        out
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.shot_path.clone() else { return };
        ctx.request_repaint();
        self.frames += 1;
        // SVM_SHOT_WAIT: at least this many seconds first (to see something long, like an update)
        let wait = std::env::var("SVM_SHOT_WAIT").ok().and_then(|w| w.parse::<u64>().ok()).unwrap_or(0);
        let timed_out = self.started.elapsed() > Duration::from_secs(20 + wait);
        let settled = self.creating == 0
            && self.pending_select.is_none()
            && self.sr_checking.is_empty()
            && (self.sr_busy.is_empty() || matches!(self.shot_show.as_str(), "sr-reconnecting" | "sr-reconnect-held"))
            && self.auto_queue.is_empty()
            // nothing under way, and no look at the server due (one is right after a job)
            && self.vm_saving.is_empty()
            && self.edit_queue.is_empty()
            && self.field_records.values().all(|e| !e.loading)
            && self.servers.iter().all(|s| (s.busy.is_empty() || matches!(self.shot_show.as_str(), "activities-moving" | "close-asked" | "exporting")) && !s.fetching && s.next_refresh > Instant::now());
        if !self.shot_requested && ((self.shot_ready && self.frames >= 120 && settled && self.started.elapsed() >= Duration::from_secs(wait)) || timed_out) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            self.shot_requested = true;
        }
        let image = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = image {
            let [w, h] = img.size;
            let mut buf = Vec::with_capacity(w * h * 4);
            for c in &img.pixels {
                buf.extend_from_slice(&c.to_array());
            }
            if let Some(dir) = std::path::Path::new(&path).parent() {
                if !dir.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(dir);
                }
            }
            match image::RgbaImage::from_raw(w as u32, h as u32, buf) {
                Some(rgba) => {
                    if let Err(e) = rgba.save_with_format(&path, image::ImageFormat::Png) {
                        eprintln!("Screenshot failed: {}", e);
                    }
                }
                None => eprintln!("Screenshot failed: bad image size"),
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        crate::gpu::let_go();
        // the GPU was lost while the computer slept: this window can't draw anymore, so a new copy
        // of the app takes over (reconnecting as at any start) and this one closes; a job that
        // would be left half done (an upload…) is let finish first
        if crate::gpu::device_lost() && !self.closing && self.shot_path.is_none() {
            if !self.halfway().is_empty() {
                ctx.request_repaint_after(Duration::from_secs(1));
            } else if crate::gpu::relaunch() {
                self.closing = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        // another copy was started: this window comes forward instead
        if crate::single::show_asked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        self.apply_theme(ctx); // follows the system theme when set to "Same as the system"
        // a newer version found: offered when nothing else is asked
        if matches!(self.dialog, Dialog::None) {
            if let Some(release) = self.pending_update.take() {
                self.dialog = Dialog::Update(Box::new(UpdateDialog { release, exe: update::replaceable(), transfer: None, error: None }));
            }
        }
        // Ctrl + / Ctrl - change the size too: remembered like the choice in Settings
        let zoom = ctx.zoom_factor();
        if (zoom - self.zoom).abs() > 0.001 {
            self.zoom = zoom;
            self.save_settings();
        }
        let pal = self.pal;
        // the window shows again: what was put off while it couldn't be seen is done now
        crate::shown::note_frame(ctx);
        let hidden = crate::shown::hidden();
        if self.was_hidden && !hidden {
            self.on_shown();
        }
        self.was_hidden = hidden;
        self.tick(ctx);
        self.run_schedules(ctx);
        self.poll_pool_updates(ctx);
        self.poll_messages(ctx);
        self.note_app_alerts();
        self.reconnect_needs_you(ctx);
        // what's logged from here on in this frame comes of what the user does (a click, a key,
        // a dialog's button), not of the app's own work (that's above): see `activities_for`
        let user_from = self.log.len();
        let open_activities = self.activities_due(ctx);
        let tree = self.build_tree();
        if let Some((key, tab)) = self.pending_select.clone() {
            if tree.find(&key).is_some() {
                self.pending_select = None;
                self.select(key);
                self.tab = tab;
            }
        }
        let sel = tree.find(&self.selected).cloned().unwrap_or_else(|| tree.clone());
        if sel.key != self.selected {
            self.selected = sel.key.clone();
        }
        // A console stays connected while its VM or server is selected (on any of its tabs).
        let target = self.console_target(&sel).map(|t| (t.0, t.1));
        if self.console.as_ref().map_or(false, |c| target.as_ref() != Some(&(c.sid, c.vm.clone()))) {
            self.console = None;
        }
        let mut out = self.shortcuts(ctx, &sel);
        // files dropped on the window go to the selected ISO library (winit 0.30 delivers drops on
        // Windows, macOS and X11, not on Wayland: there, Upload's file chooser is the way)
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() {
            out.push(Intent::Dropped(dropped));
        }
        self.uploads.retain(|_, u| u.ended.map_or(true, |t| t.elapsed() < DONE_CARD));
        if !self.uploads.is_empty() {
            crate::shown::repaint_after(ctx, Duration::from_millis(250)); // the progress moves, a finished card goes
        }
        // closing while a job would be left half done (an upload, a VM being made, a pool's
        // update…): asked first; what's one task on the server goes on by itself, unasked
        if !self.closing && self.shot_path.is_none() && ctx.input(|i| i.viewport().close_requested()) {
            let (items, soon) = (self.halfway(), self.needed_soon());
            if !items.is_empty() || !soon.is_empty() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                let back = match std::mem::replace(&mut self.dialog, Dialog::None) {
                    Dialog::ConfirmClose { back, .. } => back,
                    other => Box::new(other),
                };
                self.dialog = Dialog::ConfirmClose { items, soon, back };
            }
        }
        // --show add-server | confirm | about: a check's screenshot with that dialog open.
        if self.shot_ready && !self.shot_dialog {
            self.shot_dialog = true;
            match self.shot_show.as_str() {
                "add-server" => out.push(Intent::AddServer),
                "cert-changed" => self.dialog = Dialog::CertChanged { host: "192.168.60.2".into(), old: crate::pins::fingerprint(b"before"), new: crate::pins::fingerprint(b"now") },
                "confirm" => out.extend(ACTIONS.iter().position(|a| a.confirm && self.can_run(a, &sel)).map(Intent::Action)),
                "about" => out.push(Intent::About),
                "sr-detached" | "sr-repair-failed" => out.extend(sel.sid.map(|sid| Intent::RepairSr(sid, "sr-iso".into()))),
                // Reconnect's question (with the address being changed, or what it does shown),
                // and how it went (with SVM_SHOT_WAIT): Activities, or the coordinator holding it
                "sr-reconnect" | "sr-reconnect-address" | "sr-reconnect-steps" => {
                    if let Some(x) = sel.sid.and_then(|sid| self.server(sid)).and_then(|s| s.data.as_ref()).and_then(|d| d.sr("sr-nfs")) {
                        let d = ReconnectDialog::new(sel.sid.unwrap_or_default(), x.rref.clone(), x.name.clone(), x.address());
                        self.dialog = Dialog::Reconnect(Box::new(match self.shot_show.as_str() {
                            "sr-reconnect-address" => d.editing(),
                            "sr-reconnect-steps" => d.explained(),
                            _ => d,
                        }));
                    }
                }
                // its dialog following it (with SVM_SHOT_WAIT: a moment in, after it, or a server
                // holding it, SLOW_SECS in)
                "sr-reconnecting" | "sr-reconnected" | "sr-reconnect-held" => {
                    if let Some(x) = sel.sid.and_then(|sid| self.server(sid)).and_then(|s| s.data.as_ref()).and_then(|d| d.sr("sr-nfs")) {
                        let (sid, name, was) = (sel.sid.unwrap_or_default(), x.name.clone(), x.address());
                        let live = self.reconnect_job(sid, "sr-nfs".into(), None, ctx);
                        self.dialog = Dialog::Reconnect(Box::new(ReconnectDialog::new(sid, "sr-nfs".into(), name, was).following(live, None)));
                    }
                }
                "snapshots" => out.push(Intent::Tab(Tab::Snapshots)),
                // the pool's Helper tab (with SVM_DEMO_HELPER: it has a Helper VM)
                "helper" => out.push(Intent::Tab(Tab::Helper)),
                // the pool's Startup tab (with SVM_DEMO_HELPER: with an order; SVM_DEMO_STARTUP:
                // the pool has it off, high availability on, the Helper VM silent)
                "startup" => out.push(Intent::Tab(Tab::Startup)),
                // the Advisor (with SVM_DEMO_HELPER), its first check opened (or SVM_SHOT_CHECK's,
                // its fix asked about with SVM_SHOT_CONFIRM)
                "advisor" => {
                    out.push(Intent::Advisor);
                    if let Some(sid) = sel.sid.or(self.servers.first().map(|s| s.id)) {
                        let id = std::env::var("SVM_SHOT_CHECK").unwrap_or_else(|_| "snapshot_schedules".into());
                        ctx.data_mut(|d| d.insert_temp(egui::Id::new(("advisor-open", sid, id.as_str())), true));
                        if std::env::var("SVM_SHOT_CONFIRM").is_ok() {
                            ctx.data_mut(|d| d.insert_temp(egui::Id::new(("advisor-confirm", sid, id.as_str())), true));
                        }
                    }
                }
                // a server's tools' dialogs (demo-host-01's), a pool's
                "backup" | "restore" => out.extend(sel.sid.map(|sid| Intent::BackupHost(sid, "host-a".into(), self.shot_show == "restore"))),
                "toolstack" => out.extend(sel.sid.map(|sid| Intent::AskToolstack(sid, "host-a".into()))),
                "renew-cert" => out.extend(sel.sid.map(|sid| Intent::AskRenewCert(sid, "host-a".into(), false, None))),
                "status-report" => out.extend(sel.sid.map(|sid| Intent::StatusReport(sid, None))),
                "root-password" => out.extend(sel.sid.map(Intent::ChangePassword)),
                // Web Server's Add USB device, open
                // Database's Add disk open on demo-host-01's whole disks; finding them on its console;
                // giving one
                "whole-disk-add" => ctx.data_mut(|d| d.insert_temp(egui::Id::new(overview::SHOT_WHOLE_ADD), true)),
                "whole-disk-look" => out.extend(sel.sid.map(|sid| Intent::AskWholeDisk(sid, "vm-web".into(), "host-a".into(), None))),
                "whole-disk-give" => out.extend(sel.sid.map(|sid| Intent::AskWholeDisk(sid, "vm-web".into(), "host-a".into(), Some("sr-whole-host-a-1".into())))),
                "whole-disk-delete" => out.extend(sel.sid.map(|sid| Intent::AskDeleteVm(sid, "vm-db".into()))),
                "vm-usb-add" => ctx.data_mut(|d| d.insert_temp(egui::Id::new(overview::SHOT_USB_ADD), true)),
                // a VM's Snapshots tab whose schedule's last run failed; one on no schedule
                "snapshots-failed" => out.extend(sel.sid.map(|sid| Intent::OpenVmSnapshots(sid, "vm-db".into()))),
                "snapshots-unscheduled" => out.extend(sel.sid.map(|sid| Intent::OpenVmSnapshots(sid, "vm-desk".into()))),
                "snapshots-picked" => {
                    out.push(Intent::Tab(Tab::Snapshots));
                    self.snap_picks = vec!["vm-web-snap-2".into()];
                }
                // three of the Web Server's snapshots ticked; and Delete's and Export's dialogs for
                // them, their exports going one after the other (with SVM_SHOT_WAIT), and them
                // deleted one after the other (Activities open)
                "snapshots-several" | "snapshots-delete-several" | "snapshots-export-several" | "snapshots-exporting" | "snapshots-deleted" => {
                    out.push(Intent::Tab(Tab::Snapshots));
                    let three: Vec<String> = ["vm-web-auto-1", "vm-web-snap-2", "vm-web-snap-1"].iter().map(|r| r.to_string()).collect();
                    self.snap_picks = three.clone();
                    if let Some(sid) = sel.sid {
                        match self.shot_show.as_str() {
                            "snapshots-delete-several" => out.push(Intent::AskDeleteSnapshots(sid, three)),
                            "snapshots-export-several" => out.push(Intent::ExportSnapshots(sid, three)),
                            "snapshots-deleted" => self.delete_snapshots(sid, three, ctx),
                            "snapshots-exporting" => {
                                self.ask_export_snapshots(sid, three);
                                if let Dialog::ExportMany(mut d) = std::mem::replace(&mut self.dialog, Dialog::None) {
                                    let dir = std::env::temp_dir().join("svm-demo");
                                    let _ = std::fs::create_dir_all(&dir);
                                    d.chose(dir);
                                    let jobs: VecDeque<_> = d.jobs().into();
                                    let total = jobs.len();
                                    self.next_export(ExportBatch { log: 0, next: jobs, total }, ctx);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                // the VM Conversion page: its VMs (two ticked), the Convert dialog's two steps, and
                // a conversion under way (with SVM_SHOT_WAIT)
                "convert" | "convert-wizard" | "convert-prepare" | "conversions" => {
                    out.push(Intent::Convert);
                    self.conv.shot = Some(self.shot_show.clone());
                }
                // the page before any source or file: what it's for
                "convert-empty" => out.push(Intent::Convert),
                // the Snapshots page, and snapshot schedules
                "snapshots-page" => out.push(Intent::Snapshots),
                "snapshots-ticked" => {
                    out.push(Intent::Snapshots);
                    if let Some(sid) = sel.sid {
                        self.snap_view.picked.extend(["vm-web", "vm-db", "vm-desk"].map(|v| (sid, v.to_string())));
                    }
                }
                "schedules" => {
                    out.push(Intent::Snapshots);
                    out.push(Intent::Schedules);
                }
                "change-ip" => {
                    let dlg = sel.sid.and_then(|sid| {
                        let d = self.server(sid)?.data.as_ref()?;
                        let h = d.host("host-a")?;
                        let mut dlg = IpDialog::new(sid, d, h, h.nics.iter().find(|n| n.management)?);
                        dlg.typed_ip("10.20.0.21");
                        Some(dlg)
                    });
                    if let Some(dlg) = dlg {
                        self.dialog = Dialog::Ip(Box::new(dlg));
                    }
                }
                "schedule-edit" => {
                    out.push(Intent::Snapshots);
                    out.push(Intent::Schedules);
                    out.extend(sel.sid.map(|sid| Intent::EditSchedule(sid, "vmss-nightly".into())));
                }
                "schedule-new" => {
                    out.push(Intent::Snapshots);
                    out.extend(sel.sid.map(|sid| Intent::NewSchedule(sid, vec!["vm-desk".into(), "vm-build".into()])));
                }
                "schedule-pick" => {
                    out.push(Intent::Tab(Tab::Snapshots));
                    out.extend(sel.sid.map(|sid| Intent::PickSchedule(sid, vec!["vm-web".into()])));
                }
                "take-snapshots" => {
                    out.push(Intent::Snapshots);
                    out.extend(sel.sid.map(|sid| Intent::TakeSnapshots(["vm-web", "vm-db", "vm-desk"].map(|v| (sid, v.to_string())).to_vec())));
                }
                "vm-performance" | "host-performance" | "host-performance-cards" => out.push(Intent::Tab(Tab::Performance)),
                "host-performance-card" => {
                    out.push(Intent::Tab(Tab::Performance));
                    self.perf_card.insert("host-a".into(), "pif:eth1".into());
                }
                "alerts" | "alerts-all" => {
                    out.push(Intent::Alerts);
                    self.alerts_view.every = self.shot_show == "alerts-all";
                    self.alerts_view.open = Some("msg:OpaqueRef:demo-message-2".into());
                }
                "alert-rules" => out.extend(sel.sid.map(|sid| Intent::AlertRules(sid, "VM", "vm-web".into(), "Web Server".into(), Watched::Vm))),
                // demo-host-02's local storage's (with SVM_DEMO_NO_SR_STATS: the app watches it)
                "sr-alert-rules" => out.extend(sel.sid.map(|sid| Intent::AlertRules(sid, "SR", "sr-local2".into(), "Local storage".into(), Watched::Sr))),
                // (one dismissed as the window opens: it's gone from the page, the count and the server)
                "alerts-dismissed" => {
                    out.push(Intent::Alerts);
                    out.extend(sel.sid.map(|sid| Intent::DismissAlerts(vec![(sid, "OpaqueRef:demo-message-1".into())])));
                }
                "details" | "host-details" | "pool-details" => out.push(Intent::Tab(Tab::Details)),
                "details-search" => {
                    out.push(Intent::Tab(Tab::Details));
                    self.details_search = "memory".into();
                }
                "pool-updates" | "pool-updating" | "pool-update-stopped" => out.push(Intent::PoolUpdates(sel.sid)),
                // its update being scheduled, scheduled, and one that didn't start
                "pool-update-schedule" => self.dialog = Dialog::PoolUpdate(Box::new(PoolUpdateDialog::new(sel.sid.unwrap_or_default(), None).scheduling())),
                "pool-update-scheduled" | "pool-update-missed" => {
                    if let Some((sid, host)) = sel.sid.and_then(|sid| self.server(sid)).map(|s| (s.id, s.conn.hostname())) {
                        let missed = (self.shot_show == "pool-update-missed").then(|| "the app was closed, or this computer was asleep".to_string());
                        let at = unix_now() + if missed.is_some() { -5 * 3600 } else { 16 * 3600 };
                        self.set_schedule(&host, Some(Scheduled { host: host.clone(), at: at - at.rem_euclid(3600), restart: true, stuck: crate::pool_update::Stuck::Carry, awake: true, missed }));
                        out.push(Intent::PoolUpdates(Some(sid)));
                    }
                }
                // Rolling Pool Upgrade: the address typed; checked (a VM that can't move stopping it,
                // or to be shut down for it); under way by itself; by hand, waiting on its question
                "pool-upgrade" | "pool-upgrade-checked" | "pool-upgrade-blocked" | "pool-upgrading" | "pool-upgrade-by-hand" => {
                    if let Some(sid) = sel.sid {
                        let how = if self.shot_show == "pool-upgrade-by-hand" { crate::pool_upgrade::How::ByHand } else { crate::pool_upgrade::How::ByItself };
                        let stuck = if self.shot_show == "pool-upgrade-blocked" { crate::pool_update::Stuck::Keep } else { crate::pool_update::Stuck::ShutDown };
                        self.dialog = Dialog::PoolUpgrade(Box::new(UpgradeDialog::new(sid).shot(how, "http://files.demo.lan/xenserver9/", stuck)));
                    }
                }
                // the License dialog (SVM_DEMO_LICENSE=grace|unreachable|soon|expired|trial says how it
                // stands); with why and what to do shown, or the license server's fields; the
                // servers asked again, or pointed at another license server
                "license" | "license-renewed" | "license-changed" | "license-details" | "license-change" => {
                    if let Some(sid) = sel.sid {
                        self.open_license(sid, ctx);
                        match self.shot_show.as_str() {
                            "license-renewed" => self.license_renew(sid, None, ctx),
                            "license-changed" => self.license_renew(sid, Some(("licenses2.demo.lan".into(), String::new())), ctx),
                            _ => {}
                        }
                        if let Dialog::License(d) = &mut self.dialog {
                            d.open = self.shot_show == "license-details";
                            d.editing |= self.shot_show == "license-change";
                        }
                    }
                }
                "move-vm" => out.extend(sel.sid.map(|sid| Intent::MoveVm(sid, "vm-web".into(), Some("host-b".into())))),
                "move-vm-local" => out.extend(sel.sid.map(|sid| Intent::MoveVm(sid, "vm-mail".into(), Some("host-a".into())))),
                "move-vm-off" => out.extend(sel.sid.map(|sid| Intent::MoveVm(sid, "vm-desk".into(), Some("host-b".into())))),
                // Migrate VMs, from the first server: none ticked, or both its VMs; from the
                // second, its VM on its own storage (its disk copied on the way)
                "migrate-vms" | "migrate-vms-ticked" | "migrate-vms-local" => {
                    if let Some(s) = sel.sid.and_then(|sid| self.server(sid)) {
                        if let Some(d) = s.data.as_ref() {
                            let (from, ticked): (&str, &[&str]) = match self.shot_show.as_str() {
                                "migrate-vms-ticked" => ("host-a", &["vm-web", "vm-db"]),
                                "migrate-vms-local" => ("host-b", &["vm-mail"]),
                                _ => ("host-a", &[]),
                            };
                            self.dialog = Dialog::MoveMany(Box::new(MoveManyDialog::new(s.id, d, from, |_| false).ticked(ticked)));
                        }
                    }
                }
                "new-vm-template" => out.extend(sel.sid.map(|sid| Intent::NewVmFromTemplate(sid, "tpl-web".into()))),
                "new-vm-cloud-init" | "new-vm-user-data" => {
                    if let Some(sid) = sel.sid {
                        if let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) {
                            let dlg = NewVmDialog::new(sid, d, None).with_template("tpl-web").with_cloud_init("joao", "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIM2v3kq7Yw joao@laptop");
                            let dlg = if self.shot_show == "new-vm-user-data" { dlg.with_own_user_data() } else { dlg };
                            self.dialog = Dialog::NewVm(Box::new(dlg));
                        }
                    }
                }
                "new-vm-copying" => {
                    let snap = sel.sid.and_then(|sid| self.server(sid)?.data.as_ref()?.vm("vm-web")?.snapshots.iter().find(|x| !x.memory).map(|x| (sid, x.rref.clone())));
                    if let Some((sid, x)) = snap {
                        if let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) {
                            let dlg = NewVmDialog::new(sid, d, None).with_snapshot(d, &x).shot_copying();
                            self.dialog = Dialog::NewVm(Box::new(dlg));
                        }
                    }
                }
                "new-vm-snapshot" => {
                    // the Web Server's latest snapshot of its disks only
                    let snap = sel.sid.and_then(|sid| self.server(sid)?.data.as_ref()?.vm("vm-web")?.snapshots.iter().find(|x| !x.memory).map(|x| (sid, x.rref.clone())));
                    out.extend(snap.map(|(sid, x)| Intent::NewVmFromSnapshot(sid, x)));
                }
                "make-template" | "make-template-convert" => out.extend(sel.sid.map(|sid| Intent::MakeTemplate(sid, "vm-desk".into()))),
                "copy-template" => out.extend(sel.sid.map(|sid| Intent::CopyVm(sid, "tpl-web".into()))),
                // a template's Overview with "To change what's installed in it" open
                "template-tip" => self.ov = crate::app::overview::OverviewEdit { vm: "tpl-web".into(), tip: true, ..Default::default() },
                // a real one made in the demo, as its Instant VM button does
                "instant-vm" => out.extend(sel.sid.map(|sid| Intent::InstantVm(sid, "tpl-web".into()))),
                "template-converted" => {
                    // a VM turned into a template in the demo, as Make Template's choice does
                    if let Some(sid) = sel.sid {
                        self.make_template(sid, "vm-desk".into(), "vm-desk".into(), "Test Desktop template".into(), "Windows 11, sysprepped".into(), true, ctx);
                    }
                }
                "make-template-snapshot" => {
                    out.push(Intent::Tab(Tab::Snapshots));
                    out.extend(sel.sid.map(|sid| Intent::MakeTemplate(sid, "vm-web-snap-2".into())));
                }
                "copy-vm" | "copy-vm-thin" => out.extend(sel.sid.map(|sid| Intent::CopyVm(sid, "vm-desk".into()))),
                "log-detail" => {
                    // a copy that lost its server part way, as it'd be logged
                    if let Some(sid) = sel.sid {
                        let text = "Copying VM 'Test Desktop' as 'Test Desktop (copy)' onto Shared NFS storage: demo-host-01 stopped answering for 100 seconds (it may have lost power), so this was given up on.";
                        let i = self.add_log(sid, "Demo Pool", Some("vm-desk"), "Test Desktop", text, "In progress");
                        let p = self.progress(i);
                        p.trace.push(Said::Asked, "VM.copy  OpaqueRef:5f0c2a9e-vm-desk  \"Test Desktop (copy)\"  OpaqueRef:8b1d44c0-sr-nfs");
                        p.trace.push(Said::Note, "No answer from the server while asking how it's going: Couldn't connect to 10.20.0.11: timed out");
                        p.trace.push(Said::Error, "Error code: LOST_CONTACT");
                        p.trace.push(Said::Error, "demo-host-01");
                        self.log[i].status = "Failed".into();
                        self.dialog = Dialog::LogDetail { index: i, copied: None };
                    }
                }
                "vm-edited" => {
                    // real changes made in the demo, one after another, as the Overview makes them
                    if let Some(sid) = sel.sid {
                        let vm = "vm-desk".to_string();
                        for change in [
                            VmChange::Description("Windows 11, for trying updates first".into()),
                            VmChange::Resources { vcpus: 4, cores_per_socket: 4, memory: 6 * 1024 * 1024 * 1024 },
                            VmChange::AddDisk { name: "Test Desktop disk 1".into(), size: 20 * 1024 * 1024 * 1024, sr: "sr-local1".into() },
                            VmChange::Dvd { vbd: "vm-desk-vbd-3".into(), iso: Some("sr-iso-vdi-4".into()) },
                            VmChange::AddNic { net: "net-1".into() },
                            VmChange::AutoPowerOn(true),
                        ] {
                            self.edit_vm(sid, vm.clone(), change, ctx);
                        }
                    }
                }
                "close-asked" => {
                    // closing while a shut-down VM's disk is being copied and a snapshot reverted
                    if let Some(sid) = sel.sid {
                        let vdi = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.vm("vm-desk")).and_then(|v| v.disks.iter().find(|k| k.kind == "Disk").map(|k| k.vdi.clone()));
                        if let Some(vdi) = vdi {
                            self.move_vm(sid, MoveVm { vm: "vm-desk".into(), host: "host-b".into(), disks: vec![(vdi, "sr-nfs".into())], eject: None, running: false }, ctx);
                        }
                        self.revert(sid, "vm-web-snap-2".into(), false, ctx);
                        let items = self.halfway();
                        self.dialog = Dialog::ConfirmClose { items, soon: self.needed_soon(), back: Box::new(Dialog::None) };
                    }
                }
                "activities-moving" => {
                    // a running VM going to the other server with its disk, still under way when
                    // the screenshot's taken (with SVM_DEMO_SLOW and SVM_SHOT_WAIT)
                    if let Some(sid) = sel.sid {
                        let vdi = self.server(sid).and_then(|s| s.data.as_ref()).and_then(|d| d.vm("vm-mail")).and_then(|v| v.disks.iter().find(|k| k.kind == "Disk").map(|k| k.vdi.clone()));
                        if let Some(vdi) = vdi {
                            self.move_vm(sid, MoveVm { vm: "vm-mail".into(), host: "host-a".into(), disks: vec![(vdi, "sr-local1".into())], eject: None, running: true }, ctx);
                        }
                    }
                }
                "export" => out.extend(sel.sid.map(|sid| Intent::ExportVm(sid, "vm-web".into()))),
                "export-off" => out.extend(sel.sid.map(|sid| Intent::ExportVm(sid, "vm-desk".into()))),
                "new-vm-import" => self.open_import(sel.sid, demo_xva()),
                "exporting" => {
                    // a VM that's off being saved, under way when the screenshot's taken (with
                    // SVM_DEMO_SLOW and SVM_SHOT_WAIT), and Activities open
                    if let Some(sid) = sel.sid {
                        self.ask_export(sid, "vm-desk".into());
                        if let Dialog::Export(d) = std::mem::replace(&mut self.dialog, Dialog::None) {
                            let to = std::env::temp_dir().join("svm-demo").join("Test Desktop.xva");
                            self.start_export(&d, to, ctx);
                        }
                    }
                }
                "importing" => {
                    // the demo's file going into the pool, Activities open
                    if let (Some(sid), Some(file)) = (sel.sid, demo_xva()) {
                        let imp = ImportVm { file, name: "Home Assistant".into(), sr: "sr-nfs".into(), start: true, ..Default::default() };
                        self.start_import(sid, imp, ctx);
                    }
                }
                "activities" => {
                    // two real jobs in the demo, for Activities to show
                    if let Some(sid) = sel.sid {
                        self.copy_vm(sid, "vm-desk".into(), "Test Desktop (copy)".into(), Some("sr-nfs".into()), ctx);
                        self.take_snapshot(sid, "vm-web".into(), "Before nginx 1.26".into(), String::new(), true, ctx);
                    }
                }
                "template-made" => {
                    // a real one made in the demo, as the dialog's Make Template does
                    if let Some(sid) = sel.sid {
                        self.make_template(sid, "vm-desk".into(), "vm-desk".into(), "Test Desktop template".into(), "Windows 11, sysprepped".into(), false, ctx);
                    }
                }
                "snapshot-taken" => {
                    // a real one taken in the demo, as the dialog's Take Snapshot does
                    out.push(Intent::Tab(Tab::Snapshots));
                    if let Some(sid) = sel.sid {
                        self.take_snapshot(sid, "vm-web".into(), "Before nginx 1.26".into(), "Config backed up in /root".into(), true, ctx);
                    }
                }
                "snapshot-take" | "snapshot-revert" | "snapshot-delete" => {
                    out.push(Intent::Tab(Tab::Snapshots));
                    if let Some(sid) = sel.sid {
                        out.push(match self.shot_show.as_str() {
                            "snapshot-take" => Intent::TakeSnapshot(sid, "vm-web".into()),
                            "snapshot-revert" => Intent::AskRevert(sid, "vm-web-snap-2".into()),
                            _ => Intent::AskDeleteSnapshot(sid, "vm-web-snap-3".into()),
                        });
                    }
                }
                "sr-auto-repair" => out.push(Intent::Tab(Tab::Logs)),
                // (and its Actions open over it)
                "console" | "console-actions" | "console-actions-windows" => out.push(Intent::Tab(Tab::Console)),
                "update" | "update-progress" => {
                    let release = update::Release { version: "9.9.0".into(), page: "https://github.com/jpaferreira-git/simple-vm-manager/releases".into(), download: Some(("https://example.invalid/a.tar.gz".into(), 9_540_306)), signature: Some("https://example.invalid/a.tar.gz.minisig".into()) };
                    let transfer = (self.shot_show == "update-progress").then(|| {
                        let t = Arc::new(Transfer::default());
                        t.total.store(9_540_306, Ordering::Relaxed);
                        t.sent.store(4_100_000, Ordering::Relaxed);
                        t
                    });
                    self.dialog = Dialog::Update(Box::new(UpdateDialog { release, exe: Some(PathBuf::from("/tmp/simple-vm-manager")), transfer, error: None }));
                }
                "settings" => {
                    // two made-up saved passwords, one connecting at startup
                    self.keychain = Some(true);
                    self.saved.insert(("10.20.0.11".into(), "root".into()), String::new());
                    self.saved.insert(("lab-xen.example.net".into(), "admin".into()), String::new());
                    self.dialog = Dialog::Settings { startup: vec![("10.20.0.11".into(), "root".into())] };
                }
                "vm-busy" => {
                    // one VM starting, another shutting down: their icons turning
                    if let Some(s) = sel.sid.and_then(|id| self.server_mut(id)) {
                        s.busy.insert("vm-desk".into(), ("Starting…".into(), "start"));
                        s.busy.insert("vm-web".into(), ("Shutting down…".into(), "clean_shutdown"));
                    }
                }
                "host-console" => {
                    if let Some(sid) = sel.sid {
                        out.push(Intent::Select(format!("host:{}:host-a", sid)));
                        out.push(Intent::Tab(Tab::Console));
                    }
                }
                "iso" => out.push(Intent::NewIsoLibrary),
                "iso-library" => out.push(Intent::IsoLibrary),
                "templates" => out.push(Intent::Templates),
                "networks" => out.push(Intent::Networks),
                // Edit Network, on the demo's VLAN
                "edit-network" => {
                    out.push(Intent::Networks);
                    out.extend(sel.sid.or(self.servers.first().map(|s| s.id)).map(|sid| Intent::EditNetwork(sid, "net-2".into())));
                }
                "delete-network" => {
                    out.push(Intent::Networks);
                    out.extend(sel.sid.or(self.servers.first().map(|s| s.id)).map(|sid| Intent::AskDeleteNetwork(sid, "net-2".into())));
                }
                "networks-sorted" => {
                    // sorted by MTU, the largest first (as two clicks on its heading do)
                    out.push(Intent::Networks);
                    ctx.data_mut(|d| d.insert_temp(egui::Id::new(("table-sort", "all-nets")), Some((3usize, false))));
                }
                "new-template" => out.push(Intent::NewTemplate),
                "new-network" | "new-network-error" => {
                    out.push(Intent::Networks);
                    let pools: Vec<(u32, String)> = self.servers.iter().filter(|s| s.data.is_some()).map(|s| (s.id, s.name())).collect();
                    if let Some(&(sid, _)) = pools.first() {
                        let error = self.shot_show == "new-network-error";
                        // (VLAN 666 is taken in the demo)
                        let mut d = NetworkDialog::new(sid, pools, self.network_cards()).filled("VNET-iot", if error { "666" } else { "30" }, "192.168.30.0/24");
                        if error {
                            if let NetworkAction::Create(sid, nw) = d.submit() {
                                self.start_network(sid, nw, ctx);
                            }
                        }
                        self.dialog = Dialog::NewNetwork(Box::new(d));
                    }
                }
                "vm-storage" => out.push(Intent::VmStorage),
                "new-storage" | "new-storage-inside" | "new-storage-error" => {
                    out.push(Intent::VmStorage);
                    if let Some(sid) = self.servers.iter().find(|s| s.data.is_some()).map(|s| s.id) {
                        let pools = vec![(sid, self.server(sid).map(|s| s.name()).unwrap_or_default(), false)];
                        let found = vec!["/mnt/tank/backups".to_string(), "/mnt/tank/isos".into(), "/mnt/tank/vms".into()];
                        let mut d = match self.shot_show.as_str() {
                            "new-storage" => StorageDialog::new(sid, pools).filled("nas:/mnt/tank/vms", Some(found)),
                            // the address of one of the demo's VMs
                            "new-storage-inside" => StorageDialog::new(sid, pools).filled("10.20.1.22:/mnt/tank/vms", None),
                            _ => StorageDialog::new(sid, pools).filled("unreachable:/mnt/tank/vms", None),
                        };
                        if self.shot_show == "new-storage-error" {
                            if let StorageAction::Create(sid, st) = d.submit() {
                                self.start_storage(sid, st, ctx);
                            }
                        }
                        self.dialog = Dialog::NewStorage(Box::new(d));
                    }
                }
                "iso-advanced" | "iso-error" => {
                    let pools: Vec<(u32, String)> = self.servers.iter().filter(|s| s.data.is_some()).map(|s| (s.id, s.name())).collect();
                    if let Some(&(sid, _)) = pools.first() {
                        let error = self.shot_show == "iso-error";
                        let mut d = IsoDialog::new(sid, pools).filled("\\\\nas\\isos", "joao", if error { "wrong" } else { "" }, !error);
                        if error {
                            if let IsoAction::Create(sid, lib) = d.submit() {
                                self.start_iso_library(sid, lib, ctx);
                            }
                        }
                        self.dialog = Dialog::Iso(Box::new(d));
                    }
                }
                "storage" => out.push(Intent::Tab(Tab::Storage)),
                "search" => out.push(Intent::Tab(Tab::Search)),
                "logs" => out.push(Intent::Tab(Tab::Logs)),
                "isos" => out.push(Intent::Tab(Tab::IsoFiles)),
                "iso-disconnect" => {
                    out.push(Intent::Tab(Tab::IsoFiles));
                    if let Some(sid) = sel.sid {
                        out.push(Intent::AskForgetSr(sid, "sr-iso".into()));
                    }
                }
                "iso-upload" => {
                    out.push(Intent::Tab(Tab::IsoFiles));
                    if let Some(sid) = sel.sid {
                        self.start_upload(sid, "sr-iso".into(), Source::File(PathBuf::from("/nonexistent/Win11_24H2_English_x64 (1).iso")), None, ctx);
                    }
                }
                "iso-upload-choose" | "iso-upload-web" => {
                    out.push(Intent::Tab(Tab::IsoFiles));
                    if let Some(sid) = sel.sid {
                        let d = UploadDialog::new(sid, "sr-iso".into(), "ISO library".into(), vec![]);
                        let d = if self.shot_show == "iso-upload-web" {
                            let url = "https://releases.ubuntu.com/24.04/ubuntu-24.04.3-live-server-amd64.iso";
                            d.with_link(url, WebFile { name: "ubuntu-24.04.3-live-server-amd64.iso".into(), size: 3_213_064_192 })
                        } else {
                            d
                        };
                        self.dialog = Dialog::Upload(Box::new(d));
                    }
                }
                "iso-upload-done" => {
                    out.push(Intent::Tab(Tab::IsoFiles));
                    if let Some(sid) = sel.sid {
                        let t = Arc::new(Transfer::default());
                        t.total.store(3_213_064_192, Ordering::Relaxed);
                        let now = Instant::now();
                        let (name, from) = ("ubuntu-24.04.3-live-server-amd64.iso".to_string(), "releases.ubuntu.com".to_string());
                        let u = Upload { sid, lib: "ISO library".into(), name, web: true, from, t, started: now, log: 0, done: Some(Duration::from_secs(74)), ended: Some(now + Duration::from_secs(30)) };
                        self.uploads.insert("sr-iso".into(), u);
                    }
                }
                "new-vm" | "new-vm-advanced" | "new-vm-custom" | "new-vm-no-start" | "new-vm-created" | "new-vm-offline" => {
                    if self.shot_show == "new-vm-offline" {
                        // the demo's ISO library doesn't answer
                        std::env::set_var("SVM_DEMO_OFFLINE", "sr-iso");
                    }
                    if let Some(sid) = sel.sid {
                        if let Some(d) = self.server(sid).and_then(|s| s.data.as_ref()) {
                            let iso = d.sr("sr-iso").and_then(|x| x.files.get(2)).map(|f| f.vdi.clone());
                            let dlg = NewVmDialog::new(sid, d, iso.as_deref());
                            let dlg = match self.shot_show.as_str() {
                                "new-vm-advanced" => dlg.with_advanced(),
                                // more memory than a server has free
                                "new-vm-custom" => dlg.with_custom(4, 160, 80),
                                // Create clicked with that: made, but it can't start
                                "new-vm-no-start" => dlg.with_custom(4, 160, 80).pressed(),
                                // Create clicked as it comes: made, started, its console open
                                "new-vm-created" => dlg.pressed(),
                                _ => dlg,
                            };
                            self.dialog = Dialog::NewVm(Box::new(dlg));
                        }
                    }
                }
                "host-shutdown" | "host-restart" => {
                    if let Some(sid) = sel.sid {
                        out.push(Intent::AskShutdownHost(sid, "host-a".into(), self.shot_show == "host-restart"));
                    }
                }
                "host-maintenance" | "host-exit-maintenance" => {
                    if let Some(sid) = sel.sid {
                        out.push(Intent::AskMaintenance(sid, if self.shot_show == "host-maintenance" { "host-a" } else { "host-b" }.into()));
                    }
                }
                "vm-delete" => {
                    if let Some(sid) = sel.sid {
                        out.push(Intent::AskDeleteVm(sid, "vm-web".into()));
                    }
                }
                "iso-delete" => {
                    out.push(Intent::Tab(Tab::IsoFiles));
                    if let Some(sid) = sel.sid {
                        out.push(Intent::AskDeleteIso(sid, "sr-iso".into(), "sr-iso-vdi-1".into()));
                    }
                }
                "vm-rename" => {
                    self.ov = OverviewEdit { vm: "vm-web".into(), name: Some("Web Server".into()), focus: true, ..Default::default() };
                }
                "iso-describe" => {
                    out.push(Intent::Tab(Tab::IsoFiles));
                    self.iso_edit = Some(IsoEdit { vdi: "sr-iso-vdi-1".into(), text: "Rocky Linux 9, minimal install".into(), focus: true });
                }
                _ => {}
            }
        }

        let tools_frame = egui::Frame::NONE.fill(pal.toolbar).inner_margin(egui::Margin::symmetric(6, 4)); // (egui draws the line between panels)
        egui::TopBottomPanel::top("tools").frame(tools_frame).show(ctx, |ui| self.toolbar(ui, &sel, open_activities, &mut out));

        // The sidebar folds to a narrow strip of icons, with a short animation.
        let rail = egui::SidePanel::left("rail").resizable(false).exact_width(RAIL_WIDTH).frame(egui::Frame::NONE.fill(pal.rail));
        let full = egui::SidePanel::left("tree").resizable(true).default_width(290.0).width_range(200.0..=560.0).frame(egui::Frame::NONE.fill(pal.sidebar));
        let open = self.sidebar_open;
        egui::SidePanel::show_animated_between(ctx, open, rail, full, |ui, how_expanded| {
            if how_expanded < 0.5 {
                self.rail(ui, &mut out);
            } else {
                self.sidebar(ui, &tree, &mut out);
            }
        });

        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(pal.window)).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let tabs = self.tabs_for(&sel);
            let current = if tabs.contains(&self.tab) { self.tab } else { tabs[0] };
            // a console kept open on another tab doesn't hold the mouse
            if current != Tab::Console {
                if let Some(c) = self.console.as_mut() {
                    c.release_mouse();
                }
            }
            let actions = self.tab_actions_width(&sel, current);
            // (a VM's or a server's console is a button at the row's end, not a tab among the others;
            // All servers' pages that the toolbar opens are its buttons only)
            // (All servers: Home alone; a page the toolbar opens, none, but the Snapshots page's
            // two: its VMs' snapshots, and the schedules)
            let shown: Vec<Tab> = match (sel.kind, current) {
                (Kind::Root, Tab::AllSnapshots | Tab::AllSchedules) => vec![Tab::AllSnapshots, Tab::AllSchedules],
                (Kind::Root, Tab::Convert | Tab::Conversions) => vec![Tab::Convert, Tab::Conversions],
                (Kind::Root, Tab::Alerts | Tab::Logs) => vec![Tab::Alerts, Tab::Logs],
                (Kind::Root, Tab::Home) => vec![Tab::Home],
                (Kind::Root, _) => vec![],
                _ => tabs.iter().copied().filter(|t| *t != Tab::Console).collect(),
            };
            // the least room they take: all in one Actions menu (a connection's, its one button)
            let least = if self.root_of(&sel).is_some() { actions } else { (ACTIONS_BTN + TOOL_GAP + SEP_W + 8.0).min(actions) };
            // (the Alerts page's Dismiss all: room for it, its icon at least)
            // (a template's five: room for their icons at least)
            let page = if sel.kind == Kind::Root && matches!(current, Tab::Alerts | Tab::AllSchedules | Tab::Convert | Tab::Conversions) {
                SQUARE.x + SEP_W + 12.0
            } else if sel.kind == Kind::Template {
                5.0 * (SQUARE.x + 4.0) + SEP_W + 12.0
            } else {
                0.0
            };
            let free = self.header_and_tabs(ui, &sel, &shown, current, (actions.max(page), least.max(page)), &mut out);
            if sel.kind == Kind::Root && current == Tab::Alerts {
                self.alerts_actions(ui, free, &mut out);
            } else if sel.kind == Kind::Root && current == Tab::AllSchedules {
                self.schedules_actions(ui, free, &mut out);
            } else if sel.kind == Kind::Root && matches!(current, Tab::Convert | Tab::Conversions) {
                self.convert_actions(ui, free, current == Tab::Conversions);
            } else if actions > 0.0 {
                self.tab_actions(ui, free, &sel, current, actions, &mut out);
            } else if sel.kind == Kind::Root && current == Tab::IsoLibrary {
                self.iso_library_actions(ui, free, &mut out);
            } else if sel.kind == Kind::Root && matches!(current, Tab::VmStorage | Tab::Templates | Tab::Networks) {
                // the page's one action: adding to it
                let (label, tip, intent) = match current {
                    Tab::VmStorage => ("New VM Storage", "Add an NFS folder that every server of a pool shares, for VMs' disks", Intent::NewStorage),
                    Tab::Templates => ("New Template", "Make a template from one of your VMs, to make new VMs from", Intent::NewTemplate),
                    _ => ("New Network", "Add a network for VMs' cards: a VLAN on a network card, or a private one", Intent::NewNetwork),
                };
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(free).layout(egui::Layout::right_to_left(egui::Align::Center)));
                child.spacing_mut().item_spacing.x = 4.0;
                let has_pool = self.servers.iter().any(|s| s.data.is_some());
                let compact = free.width() < flat_button_width(&child, label) + 16.0 + SEP_W;
                if flat_button(&mut child, "plus", label, Some(pal.accent), has_pool, compact, &pal).on_hover_text(tip).clicked() {
                    out.push(intent);
                }
                vsep(&mut child, &pal);
            } else if let Some((sid, n, users)) = (sel.kind == Kind::Net).then(|| sel.sid.zip(sel.rref.clone())).flatten().and_then(|(sid, r)| {
                let d = self.server(sid)?.data.as_ref()?;
                let users = d.vms.iter().chain(&d.user_templates).filter(|v| v.nics.iter().any(|c| c.net == r)).count();
                d.net(&r).cloned().map(|n| (sid, n, users))
            }) {
                // a network's: Edit, and Delete (not a card's own, nor one with cards on it)
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(free).layout(egui::Layout::right_to_left(egui::Align::Center)));
                child.spacing_mut().item_spacing.x = 4.0;
                let compact = free.width() < flat_button_width(&child, "Delete") + flat_button_width(&child, "Edit") + 16.0 + SEP_W;
                let why = if !n.device.is_empty() && n.vlan < 0 {
                    Some(format!("It's {}'s own network: it goes only with the card", n.device))
                } else if users > 0 {
                    Some("Cards are on it: move or remove them first".to_string())
                } else {
                    None
                };
                let tip = why.clone().unwrap_or_else(|| "Delete this network…".into());
                if flat_button(&mut child, "trash", "Delete", Some(pal.red), why.is_none(), compact, &pal).on_hover_text(&tip).on_disabled_hover_text(&tip).clicked() {
                    out.push(Intent::AskDeleteNetwork(sid, n.rref.clone()));
                }
                if flat_button(&mut child, "edit", "Edit", Some(pal.accent), true, compact, &pal).on_hover_text("Its name, description, MTU or VLAN").clicked() {
                    out.push(Intent::EditNetwork(sid, n.rref.clone()));
                }
                vsep(&mut child, &pal);
            } else if let Some((s, t)) = self.template_of(&sel) {
                // a template's: New VM from it (choosing its settings, or at once as it is), a
                // copy of it, saved to a file, and Delete
                let (sid, tref, busy) = (s.id, t.rref.clone(), s.busy.contains_key(&t.rref) || self.vm_saving.contains_key(&t.rref));
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(free).layout(egui::Layout::right_to_left(egui::Align::Center)));
                child.spacing_mut().item_spacing.x = 4.0;
                let labels = ["Delete", "Export", "Copy", "Instant VM", "New VM"];
                let compact = free.width() < labels.iter().map(|l| flat_button_width(&child, l)).sum::<f32>() + 16.0 + SEP_W;
                if flat_button(&mut child, "trash", "Delete", Some(pal.red), !busy, compact, &pal).on_hover_text("Delete this template and its disks; VMs made from it aren't touched").clicked() {
                    out.push(Intent::AskDeleteTemplate(sid, tref.clone()));
                }
                if flat_button(&mut child, "download", "Export", None, !busy, compact, &pal).on_hover_text("Save this template to a file on this computer").clicked() {
                    out.push(Intent::ExportVm(sid, tref.clone()));
                }
                if flat_button(&mut child, "copy", "Copy", None, !busy, compact, &pal).on_hover_text("Make another template just like this one, to change without touching it").clicked() {
                    out.push(Intent::CopyVm(sid, tref.clone()));
                }
                let doing = s.busy.get(&tref).map(|b| format!("{}: see Activities", b.0)).unwrap_or_else(|| "Busy right now".into());
                if flat_button(&mut child, "instant", "Instant VM", Some(pal.accent), !busy, compact, &pal).on_hover_text(INSTANT_TIP).on_disabled_hover_text(doing).clicked() {
                    out.push(Intent::InstantVm(sid, tref.clone()));
                }
                if flat_button(&mut child, "newvm", "New VM", Some(pal.accent), !busy, compact, &pal).on_hover_text("Make a VM from this template, choosing its settings").clicked() {
                    out.push(Intent::NewVmFromTemplate(sid, tref));
                }
                vsep(&mut child, &pal);
            } else if let Some((s, x, trouble)) = self.sr_of(&sel).map(|(s, x)| (s, x, s.data.as_ref().and_then(|d| d.sr_trouble(x)))).filter(|(_, x, t)| x.is_iso() || t.is_some()) {
                // an ISO library's actions, Repair for storage that isn't mounted somewhere, and
                // Reconnect, next to its tabs
                let (sid, sr, iso, broken) = (s.id, x.rref.clone(), x.is_iso(), trouble.is_some());
                let stuck = x.stuck(unix_now()).is_some();
                let busy = self.sr_busy.contains(&sr);
                let uploading = self.uploads.get(&sr).map_or(false, Upload::active);
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(free).layout(egui::Layout::right_to_left(egui::Align::Center)));
                child.spacing_mut().item_spacing.x = 4.0;
                // with their names when there's room, otherwise as icons
                let mut need = flat_button_width(&child, "Working…") + 16.0 + SEP_W;
                if iso {
                    need += flat_button_width(&child, "Disconnect") + flat_button_width(&child, "Upload");
                }
                if x.can_reconnect() {
                    need += flat_button_width(&child, "Reconnect…");
                }
                let compact = free.width() < need;
                if iso && flat_button(&mut child, "disconnect", "Disconnect", Some(pal.red), !busy && !uploading, compact, &pal).on_hover_text("Stop using this library; nothing on the share is deleted").clicked() {
                    out.push(Intent::AskForgetSr(sid, sr.clone()));
                }
                let following = self.reconnects.contains_key(&sr);
                if x.can_reconnect() && reconnect_button(&mut child, &pal, stuck && !broken, (!busy && !uploading) || following, compact).clicked() {
                    out.push(Intent::AskReconnectSr(sid, sr.clone()));
                }
                if broken {
                    if flat_button(&mut child, "connect", if busy { "Working…" } else { "Repair" }, Some(pal.green), !busy, compact, &pal).on_hover_text("Mount it again on the servers where it isn't").clicked() {
                        out.push(Intent::RepairSr(sid, sr.clone()));
                    }
                } else if stuck {
                    // (a rescan would only wait as well)
                } else if flat_button(&mut child, "rescan", if busy { "Working…" } else { "Rescan" }, None, !busy, compact, &pal).on_hover_text("Look for ISO files added to or removed from the share").clicked() {
                    out.push(Intent::RescanSr(sid, sr.clone()));
                }
                let tip = if broken { "It isn't mounted: Repair it first" } else { "Add an .iso file from this computer or from a link on the web" };
                if iso && flat_button(&mut child, "upload", "Upload", None, !busy && !uploading && !broken, compact, &pal).on_hover_text(tip).on_disabled_hover_text(tip).clicked() {
                    out.push(Intent::Upload(sid, sr));
                }
                vsep(&mut child, &pal);
            } else if let Some((s, x)) = self.sr_of(&sel).filter(|(_, x)| !x.is_iso() && x.kind != "udev" && x.size > 0) {
                // storage for disks: made the pool's default (where new disks, suspended VMs'
                // memory and crash dumps go)
                let (sid, sr) = (s.id, x.rref.clone());
                let default = s.data.as_ref().map_or(false, |d| d.default_sr.as_deref() == Some(sr.as_str()) && d.suspend_sr.as_deref().map_or(true, |r| r == sr));
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(free).layout(egui::Layout::right_to_left(egui::Align::Center)));
                child.spacing_mut().item_spacing.x = 4.0;
                let reconnect = x.can_reconnect();
                let compact = free.width() < flat_button_width(&child, "Make Default") + flat_button_width(&child, "Alerts…") + if reconnect { flat_button_width(&child, "Reconnect…") + 4.0 } else { 0.0 } + 20.0 + SEP_W;
                let (label, tip) = if default {
                    ("Default", "This is the pool's default storage")
                } else {
                    ("Make Default", "Make this the pool's default storage: for new VMs' disks, suspended VMs' memory and crash dumps (moving a running VM's disks uses it too)")
                };
                if flat_button(&mut child, "check", label, Some(pal.green), !default, compact, &pal).on_hover_text(tip).on_disabled_hover_text(tip).clicked() {
                    out.push(Intent::MakeDefaultSr(sid, sr.clone()));
                }
                let tip = "Get an alert when it's fuller than a limit you set (the pool watches, also while this app is closed)";
                if flat_button(&mut child, "bell", "Alerts…", Some(pal.orange), true, compact, &pal).on_hover_text(tip).clicked() {
                    out.push(Intent::AlertRules(sid, "SR", sr.clone(), x.name.clone(), Watched::Sr));
                }
                if reconnect && reconnect_button(&mut child, &pal, x.stuck(unix_now()).is_some(), !self.sr_busy.contains(&sr) || self.reconnects.contains_key(&sr), compact).clicked() {
                    out.push(Intent::AskReconnectSr(sid, sr));
                }
                vsep(&mut child, &pal);
            }
            ui.spacing_mut().item_spacing.y = 4.0;
            let margin = if current == Tab::General || current == Tab::Home { 0.0 } else { 10.0 };
            egui::Frame::NONE.inner_margin(egui::Margin::symmetric(margin as i8, 0)).show(ui, |ui| match current {
                Tab::Home => self.home(ui, &mut out),
                Tab::Search => self.search_tab(ui, &mut out),
                Tab::Details if matches!(sel.kind, Kind::Vm | Kind::Host | Kind::Pool) => self.details_tab(ui, &sel, &mut out),
                Tab::General | Tab::Details => self.general(ui, &sel, &mut out),
                Tab::Overview if sel.kind == Kind::Host => self.host_overview(ui, &sel, &mut out),
                Tab::Overview if sel.kind == Kind::Pool => self.pool_overview(ui, &sel, &mut out),
                Tab::Overview => self.overview(ui, &sel, &mut out),
                Tab::Performance => self.performance(ui, &sel, &mut out),
                Tab::Alerts => self.alerts_page(ui, &mut out),
                Tab::Storage => self.storage(ui, &sel),
                Tab::Networking => self.networking(ui, &sel),
                Tab::Console => self.console_tab(ui, &sel, &mut out),
                Tab::IsoFiles => self.iso_files(ui, &sel, &mut out),
                Tab::IsoLibrary => self.iso_library_page(ui, &mut out),
                Tab::VmStorage => self.vm_storage_page(ui, &mut out),
                Tab::Networks => self.networks_page(ui, &mut out),
                Tab::Snapshots => self.snapshots_tab(ui, &sel, &mut out),
                Tab::AllSnapshots => self.snapshots_page(ui, &mut out),
                Tab::AllSchedules => self.schedules_page(ui, &mut out),
                Tab::Templates => self.templates_tab(ui, &sel, &mut out),
                Tab::Logs => self.logs(ui, &sel, &mut out),
                Tab::Startup => self.startup_page(ui, &sel, &mut out),
                Tab::Helper => self.helper_page(ui, &sel, &mut out),
                Tab::Advisor => self.advisor_page(ui, &mut out),
                Tab::Convert => self.convert_page(ui, &mut out),
                Tab::Conversions => self.conversions_page(ui, &mut out),
            });
        });

        self.dialogs(ctx);
        self.convert_dialogs(ctx);
        self.apply(out, &sel, ctx);
        self.activities_for(user_from);
        // files dragged over the window: say where they'd go
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let convertible = ctx.input(|i| i.raw.hovered_files.iter().any(|f| f.path.as_deref().map_or(false, crate::convert::files::is_convertible)));
            let text = match self.drop_library(&sel) {
                _ if convertible => "Drop to convert it into a VM (VM Conversion)".to_string(),
                Some((_, _, name)) => format!("Drop to upload to {}", name),
                None => "Select an ISO library first, then drop the file on it".to_string(),
            };
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drop-files")));
            let r = ctx.content_rect();
            p.rect_filled(r, 0.0, Color32::from_black_alpha(150));
            p.rect_stroke(r.shrink(14.0), CornerRadius::same(12), Stroke::new(2.0_f32, pal.accent), egui::StrokeKind::Middle);
            p.text(r.center(), Align2::CENTER_CENTER, text, FontId::proportional(18.0), Color32::WHITE);
        }
        // the console's thread follows its screen closely only while it's shown
        if let Some(c) = &self.console {
            c.note_frame(ctx);
        }
        self.screenshot(ctx);
        // the next look: only when something's due (a check's screenshot counts its frames, so it
        // keeps the steady four a second)
        ctx.request_repaint_after(if self.shot_path.is_some() { Duration::from_millis(250) } else { self.next_look() });
    }

    /// For --screenshot: no mouse there (one resting where the window opens would leave a row or a
    /// button lit up in it); with SVM_SHOT_WHEEL, the mouse over the middle of the window and a
    /// turn of its wheel every half second (the console's wheel, checked against a VNC server).
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        if self.shot_path.is_none() {
            return;
        }
        raw.events.retain(|e| !matches!(e, egui::Event::PointerMoved(_) | egui::Event::PointerButton { .. } | egui::Event::MouseWheel { .. }));
        if std::env::var("SVM_SHOT_WHEEL").is_err() {
            raw.events.push(egui::Event::PointerGone);
            return;
        }
        let at = raw.screen_rect.map_or(pos2(700.0, 420.0), |r| pos2(r.center().x + 120.0, r.center().y));
        raw.events.push(egui::Event::PointerMoved(at));
        if self.frames % 30 == 15 {
            let up = (self.frames / 30) % 2 == 0;
            raw.events.push(egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: vec2(0.0, if up { 1.0 } else { -1.0 }), modifiers: Modifiers::NONE });
        }
    }

    /// Closing: each server's session is ended there (logged out), all at once and for three
    /// seconds at most, rather than left for the server to drop a day later.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.log_out_all(Duration::from_secs(3));
    }
}

impl App {
    /// Logs out of every server, waiting up to `wait` for them to answer.
    fn log_out_all(&mut self, wait: Duration) {
        let (tx, rx) = std::sync::mpsc::channel();
        let n = self.servers.len();
        for s in &self.servers {
            let (conn, tx) = (s.conn.clone(), tx.clone());
            std::thread::spawn(move || {
                conn.close();
                let _ = tx.send(());
            });
        }
        let end = Instant::now() + wait;
        for _ in 0..n {
            if rx.recv_timeout(end.saturating_duration_since(Instant::now())).is_err() {
                break;
            }
        }
    }
}

pub(crate) const FIELD_HEIGHT: f32 = 26.0;
pub(crate) const LABEL_WIDTH: f32 = 80.0;
pub(crate) const GROUP_INSET: f32 = 11.0; // a group box's margin plus its 1px border

/// A dialog window: centred, fixed size, with room around its contents.
pub(crate) fn dialog_window(ctx: &egui::Context, title: &str) -> egui::Window<'static> {
    egui::Window::new(title.to_string())
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .frame(egui::Frame::window(&ctx.style()).inner_margin(theme::inside(egui::Margin::same(14), 1.0)))
}

/// A left-aligned field label of fixed width, so the boxes after it line up.
pub(crate) fn field_label(ui: &mut Ui, text: &str, width: f32) {
    ui.allocate_ui_with_layout(vec2(width, FIELD_HEIGHT), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_size(vec2(width, FIELD_HEIGHT));
        ui.label(text);
    });
}

/// A one-line text box with a visible border (blue while typing), drawn like the sidebar's search
/// box. egui's own box has no border until hovered, and its focus outline is white.
pub(crate) fn text_field(ui: &mut Ui, pal: &Pal, text: &mut String, width: f32, password: bool) -> egui::Response {
    let bg = ui.painter().add(egui::Shape::Noop);
    let size = vec2(width, FIELD_HEIGHT);
    let field = egui::TextEdit::singleline(text).password(password).frame(false).margin(egui::Margin::symmetric(7, 0)).min_size(size).vertical_align(egui::Align::Center);
    let edit = ui.add_sized(size, field);
    let stroke = Stroke::new(1.0_f32, if edit.has_focus() { pal.accent } else { pal.border_strong });
    ui.painter().set(bg, egui::epaint::RectShape::new(edit.rect, CornerRadius::same(5), pal.input, stroke, egui::StrokeKind::Middle));
    edit
}

/// A tick box that reads clearly: ticked, it's filled with the accent colour and a white tick;
/// unticked, an empty box with a visible outline (the accent colour under the mouse). egui's own
/// is grey on grey either way, and looks switched off.
pub(crate) fn tick(ui: &mut Ui, pal: &Pal, on: &mut bool, text: impl Into<egui::WidgetText>) -> egui::Response {
    const SIZE: f32 = 16.0;
    const GAP: f32 = 8.0;
    let text: egui::WidgetText = text.into();
    let galley = (!text.is_empty()).then(|| text.into_galley(ui, None, ui.available_width() - SIZE - GAP, egui::TextStyle::Button));
    let mut want = vec2(SIZE, ui.spacing().interact_size.y);
    if let Some(g) = &galley {
        want.x += GAP + g.size().x;
        want.y = want.y.max(g.size().y);
    }
    let (rect, mut resp) = ui.allocate_exact_size(want, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *on, galley.as_ref().map_or("", |g| g.text())));
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let b = Rect::from_center_size(pos2(rect.left() + SIZE / 2.0, rect.center().y), vec2(SIZE, SIZE));
        let hovered = resp.hovered() && ui.is_enabled();
        if *on {
            // a touch lighter under the mouse
            let fill = if hovered { pal.accent.lerp_to_gamma(Color32::WHITE, 0.15) } else { pal.accent };
            p.rect(b, CornerRadius::same(4), fill, Stroke::NONE, egui::StrokeKind::Middle);
            let at = |x: f32, y: f32| pos2(b.left() + x * SIZE, b.top() + y * SIZE);
            p.add(egui::Shape::line(vec![at(0.25, 0.52), at(0.43, 0.70), at(0.76, 0.31)], Stroke::new(2.0_f32, pal.on_accent)));
        } else {
            let line = if hovered { pal.accent } else { pal.grey };
            p.rect(b.shrink(0.75), CornerRadius::same(4), pal.input, Stroke::new(1.5_f32, line), egui::StrokeKind::Middle);
        }
        if let Some(g) = galley {
            p.galley(pos2(b.right() + GAP, rect.center().y - g.size().y / 2.0), g, pal.ink);
        }
    }
    resp
}

/// A search box: a light outline that stays as it is under the mouse (the accent colour while
/// typing in it), its hint inside while it's empty.
pub(crate) fn search_box(ui: &mut Ui, pal: &Pal, text: &mut String, hint: &str, width: f32) -> egui::Response {
    let bg = ui.painter().add(egui::Shape::Noop);
    let row = ui.text_style_height(&egui::TextStyle::Body);
    let pad = egui::Margin::symmetric(8, 6);
    let edit = ui.add_sized([width, row + 12.0], egui::TextEdit::singleline(text).hint_text(hint).frame(false).margin(pad));
    let stroke = Stroke::new(1.0_f32, if edit.has_focus() { pal.accent } else { pal.border_strong });
    ui.painter().set(bg, egui::epaint::RectShape::new(edit.rect, CornerRadius::same(6), pal.input, stroke, egui::StrokeKind::Middle));
    edit
}

/// The row of buttons at the bottom of a dialog, right-aligned and one row tall. (A bare
/// right-to-left layout would stretch an auto-sized window to the whole screen height.)
pub(crate) fn dialog_buttons(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(vec2(ui.available_width(), FIELD_HEIGHT), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        add(ui);
    });
}

/// How a dialog button looks: outlined; filled with the accent colour (the main choice: Connect,
/// Yes, OK); or red (a choice that takes something away, like Disconnect).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Look {
    Plain,
    Primary,
    Danger,
}

/// A dialog button: an icon (a `paint_glyph` name), then its label.
pub(crate) fn dialog_button(ui: &mut Ui, pal: &Pal, glyph: &str, label: &str, look: Look, enabled: bool) -> bool {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let content = 22.0 + ui.painter().layout_no_wrap(label.to_string(), font.clone(), pal.ink).size().x;
    let filled = enabled && look != Look::Plain;
    let b = match look {
        _ if !filled => egui::Button::new("").stroke(Stroke::new(1.0_f32, pal.border_strong)),
        Look::Danger => egui::Button::new("").fill(pal.red),
        _ => egui::Button::new("").fill(pal.accent),
    };
    let resp = ui.add_enabled(enabled, b.min_size(vec2((content + 28.0).max(80.0), FIELD_HEIGHT)).corner_radius(CornerRadius::same(5)));
    let (text, icon) = if filled {
        (pal.on_accent, pal.on_accent)
    } else if enabled {
        (pal.ink, pal.ink_soft)
    } else {
        (pal.ink_faint, pal.ink_faint)
    };
    let (x, cy) = (resp.rect.center().x - content / 2.0, resp.rect.center().y);
    let bg = match look {
        _ if !filled => ui.style().interact(&resp).weak_bg_fill,
        Look::Danger => pal.red,
        _ => pal.accent,
    };
    paint_glyph_on(ui.painter(), Rect::from_center_size(pos2(x + 8.0, cy), vec2(16.0, 16.0)), glyph, icon, bg);
    ui.painter().text(pos2(x + 22.0, cy), Align2::LEFT_CENTER, label, font, text);
    resp.clicked()
}

/// How wide a labelled toolbar button is.
fn tool_width(ui: &Ui, label: &str) -> f32 {
    32.0 + ui.painter().layout_no_wrap(label.to_string(), FontId::proportional(13.0), Color32::WHITE).size().x + 10.0
}

/// A thin rounded progress bar filled to `frac` in `col` (blue under way, green when done).
fn progress_bar(p: &egui::Painter, r: Rect, frac: f32, col: Color32, pal: &Pal) {
    let round = CornerRadius::same((r.height() / 2.0).ceil() as u8);
    p.rect_filled(r, round, pal.border);
    if frac > 0.0 {
        p.rect_filled(Rect::from_min_size(r.min, vec2((r.width() * frac.clamp(0.0, 1.0)).max(r.height()), r.height())), round, col);
    }
}

/// Why snapshot schedule work failed, in plain words where it's a known reason.
fn schedule_problem(e: &ApiError) -> String {
    match e.code.as_str() {
        "LICENCE_RESTRICTION" => "The pool's license doesn't include snapshot schedules.".into(),
        "VMSS_SCHEDULE_FIELD_INVALID" | "INVALID_VALUE" => format!("The server didn't take its settings: {}", e.message()),
        _ => e.message(),
    }
}

/// "45 s", "3 min 20 s", "1 h 05 min".
pub(crate) fn fmt_took(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{} s", s.max(1)),
        60..=3599 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {:02} min", s / 3600, s % 3600 / 60),
    }
}

/// Why making or starting a VM failed, in plain words where the server's answer is a known one.
fn create_problem(e: &ApiError) -> String {
    let all = format!("{} {}", e.code, e.details.join(" ")).to_lowercase();
    match e.code.as_str() {
        "HOST_NOT_ENOUGH_FREE_MEMORY" => "No server has enough free memory for it right now. Pick a smaller size, or stop another VM, then start it.".into(),
        NOT_ANSWERING => format!("{} is offline: it didn't answer in {} seconds, so nothing was made. Turn it on, or pick another, then try again.", e.details.first().map_or("The storage", |n| n.as_str()), CHECK_SECS),
        NOT_PLUGGED => format!("{} isn't mounted on the server the VM is for, so nothing was made. Repair, on its page, mounts it again; or pick another server, then try again.", e.details.first().map_or("The storage", |n| n.as_str())),
        "SR_FULL" => "There isn't enough room on the storage for its disk.".into(),
        "RBAC_PERMISSION_DENIED" | "PERMISSION_DENIED" => "Your account isn't allowed to do that.".into(),
        "VM_SECUREBOOT_CERTIFICATES_MISSING" | "POOL_SECURE_BOOT_CERTIFICATES_MISSING" => {
            "UEFI Secure Boot needs the pool's certificates, which aren't installed. Choose plain UEFI under Advanced, or install them on the pool (secureboot-certs install).".into()
        }
        _ if all.contains("secureboot") || all.contains("secure boot") => {
            "UEFI Secure Boot couldn't be set up on this pool. Choose plain UEFI under Advanced, or install the pool's certificates (secureboot-certs install).".into()
        }
        _ if all.contains("no space") || all.contains("insufficient space") => "There isn't enough room on the storage for its disk.".into(),
        _ => e.message(),
    }
}

/// Why shutting a server down failed, in plain words where the server's answer is a known one.
/// The VMs running on server `host` that would leave it as it's emptied: those that move to the
/// pool's other servers, and those shut down (their disks on its own storage, or no other server
/// to take them). Their names.
fn leaving(d: &PoolData, host: &str) -> (Vec<String>, Vec<String>) {
    let others = d.hosts.iter().any(|o| o.rref != host && o.enabled && o.is_up());
    let mut moving = vec![];
    let mut stopping = vec![];
    for v in d.vms.iter().filter(|v| v.host.as_deref() == Some(host) && matches!(v.power, PowerState::Running | PowerState::Paused)) {
        if others && v.storage_host.as_deref() != Some(host) {
            moving.push(v.name.clone());
        } else {
            stopping.push(v.name.clone());
        }
    }
    (moving, stopping)
}

/// Whether pool `sid` has another server, on and taking VMs, for server `host`'s VMs to go to.
fn leaving_somewhere(servers: &[ServerEntry], sid: u32, host: &str) -> bool {
    servers.iter().find(|s| s.id == sid).and_then(|s| s.data.as_ref()).map_or(false, |d| d.hosts.iter().any(|o| o.rref != host && o.enabled && o.is_up()))
}

/// Why a server got no license, in words.
fn license_problem(e: &ApiError) -> String {
    let details = e.details.iter().map(|d| d.trim()).filter(|d| !d.is_empty()).collect::<Vec<_>>().join(", ");
    match e.code.as_str() {
        "LICENSE_CHECKOUT_ERROR" if details.is_empty() => "the license server gave no license".into(),
        "LICENSE_CHECKOUT_ERROR" => format!("the license server gave no license ({})", details),
        "LICENSE_PROCESSING_ERROR" => "it couldn't make sense of the license it got".into(),
        "MISSING_CONNECTION_DETAILS" => "it has no license server set".into(),
        "INVALID_EDITION" => format!("it doesn't take that edition ({})", details),
        _ => e.message(),
    }
}

fn host_problem(e: &ApiError) -> String {
    match e.code.as_str() {
        "HOST_NOT_ENOUGH_FREE_MEMORY" | "NO_HOSTS_AVAILABLE" => "The pool's other servers haven't the memory free to take its VMs. Shut some VMs down, then try again.".into(),
        "HOST_NOT_LIVE" => "It isn't answering: it may be off already.".into(),
        "RBAC_PERMISSION_DENIED" | "PERMISSION_DENIED" => "Your account isn't allowed to do that.".into(),
        "OTHER_OPERATION_IN_PROGRESS" => "The server is busy with something else. Wait a moment, then try again.".into(),
        _ => e.message(),
    }
}

/// Why deleting a VM failed, in plain words where the server's answer is a known one.
fn delete_vm_problem(e: &ApiError) -> String {
    match e.code.as_str() {
        "OPERATION_BLOCKED" => "This VM is protected from being deleted (its blocked operations include destroy). Lift that first, in XenCenter or with xe vm-param-clear, then try again.".into(),
        "VM_BAD_POWER_STATE" => "It couldn't be turned off first. Shut it down, then try again.".into(),
        "OTHER_OPERATION_IN_PROGRESS" => "The server is busy with something else on this VM. Wait a moment, then try again.".into(),
        _ => e.message(),
    }
}

/// Why deleting an ISO file failed, in plain words where the server's answer is a known one.
fn delete_problem(e: &ApiError) -> String {
    let all = format!("{} {}", e.code, e.details.join(" ")).to_lowercase();
    if e.code == "VDI_IN_USE" {
        "A running VM has this disc in its DVD drive. Eject it there first, then try again.".into()
    } else if all.contains("vdidelete") || all.contains("permission denied") || all.contains("read-only") || all.contains("vdi deletion failed") {
        "The server couldn't delete the file on the share: the account this library uses to reach the share can't change files there. Give it write access on the NAS, or delete the file on the share yourself and Rescan.".into()
    } else if e.code == "VM_BAD_POWER_STATE" {
        "A VM that has this disc in its drive is suspended, so the disc can't be taken out. Resume or shut down that VM first.".into()
    } else {
        e.message()
    }
}

/// Why an upload failed, in plain words where the server's answer is a known one.
fn upload_problem(e: &ApiError) -> String {
    let all = format!("{} {}", e.code, e.details.join(" ")).to_lowercase();
    if all.contains("already exists") {
        "There's already a file with that name in the library.".into()
    } else if all.contains("could not create file") || all.contains("permission denied") || all.contains("read-only") {
        "The server couldn't create the file on the share: the account this library uses to reach the share can't write there. Give it write access on the NAS, or copy the file to the share yourself and Rescan.".into()
    } else if all.contains("no space") {
        "The share is out of space.".into()
    } else if all.contains("operation_not_supported") || all.contains("not supported") {
        "This library doesn't take new files from the server. Copy the file to the share yourself, then Rescan.".into()
    } else {
        e.message()
    }
}

/// A VM being dragged in the tree (onto a server, to move it there).
struct DragVm {
    sid: u32,
    vm: String,
    #[allow(dead_code)]
    name: String,
}

/// Storage's tree icon: a disc for ISO libraries, a drum for the rest.
/// A user's template in the tree (a ring turning while a VM is made from it or it's deleted).
fn template_node(sid: u32, s: &ServerEntry, t: &VmInfo) -> Node {
    let icon = if s.busy.contains_key(&t.rref) { IconKind::Busy(Tone::Accent) } else { IconKind::Template };
    Node::new(format!("tpl:{}:{}", sid, t.rref), t.name.clone(), icon, Kind::Template, Some(sid), Some(t.rref.clone()))
}

/// A storage's icon: a ring turning while it's rescanned, repaired, reconnected or disconnected;
/// otherwise a green dot when it's mounted on a server that's up, a red one when its server is off
/// or not answering, a "!" when it isn't mounted where it should be or doesn't answer. A server's
/// own storage (local disks, DVD drives, USB) has none.
/// Why Delete waits, from what the VM is busy with ("Moving…" → "It's moving: delete it once
/// that's done").
fn busy_tip(doing: &str) -> String {
    format!("It's {}: delete it once that's done", doing.trim_end_matches('…').to_lowercase())
}

/// Where Copy VM can put the copy's disks.
#[derive(Clone)]
struct CopyStore {
    rref: String,
    name: String,
    /// Where they are now: an instant copy, sharing the original's disks.
    instant: bool,
    /// A disk on it takes only what's written on it; on LVM (thick) its whole size.
    thin: bool,
    free: i64,
    /// The size of the disks that go there (all of them, or for an instant copy those on it).
    need: i64,
    /// What's written on them (on thin storage), 0 when not known.
    written: i64,
}

impl CopyStore {
    const INSTANT: &'static str = "The copy shares the original's disks until either changes them, so it's ready at once and takes no room to begin with.";

    fn label(&self) -> String {
        if self.instant {
            format!("{}  ·  where it is, an instant copy", self.name)
        } else {
            format!("{}  ·  {}, {} free", self.name, if self.thin { "thin" } else { "thick" }, fmt_bytes(self.free))
        }
    }

    /// What the copy takes there, in words.
    fn note(&self) -> String {
        let need = fmt_bytes(self.need);
        match (self.instant, self.thin) {
            (_, _) if self.need == 0 => "It has no disks there: only the VM itself is copied.".into(),
            (true, true) => Self::INSTANT.into(),
            (true, false) => format!("It's ready at once, sharing the original's disks until either changes them; but on LVM storage the copy's disks take their whole size from the start: {}.", need),
            (false, true) if self.written > 0 => format!("Only what's been written on its disks is copied there, and takes room: about {} ({} in all).", fmt_bytes(self.written), need),
            (false, true) => {
                let more = if self.need > self.free { format!(" It has {} free: enough only if less than that is written on them.", fmt_bytes(self.free)) } else { String::new() };
                format!("Only what's been written on its disks is copied there, and takes room: at most their size, {}.{}", need, more)
            }
            (false, false) => format!("Its disks take their whole size there, {}, however little is written on them; copying takes as long as writing that out.", need),
        }
    }

    /// Why it can't go there: on LVM each disk takes its whole size, and there isn't that; on thin
    /// storage what's written on them, when that's known.
    fn short(&self) -> Option<String> {
        if !self.thin && self.need > self.free {
            Some(format!("{} has only {} free; the copy's disks need {}.", self.name, fmt_bytes(self.free), fmt_bytes(self.need)))
        } else if self.thin && !self.instant && self.written > self.free {
            Some(format!("{} has only {} free; what's written on the copy's disks comes to about {}.", self.name, fmt_bytes(self.free), fmt_bytes(self.written)))
        } else {
            None
        }
    }
}

/// A storage's kind in a word or two: "NFS (v3)", "LVM", "iSCSI"… (a server's own storage says
/// it's local where it says which server it's in)
fn sr_kind_words(x: &SrInfo) -> String {
    match x.kind.as_str() {
        "nfs" if !x.share.is_empty() => x.share.clone(),
        "nfs" => "NFS".into(),
        "lvm" => "LVM".into(),
        "ext" => "EXT".into(),
        "xfs" => "XFS".into(),
        "largeblock" => "LVM (4K)".into(),
        "file" => "Folder".into(),
        "lvmoiscsi" => "iSCSI".into(),
        "lvmohba" => "Fibre Channel".into(),
        "gfs2" => "GFS2 (shared disk)".into(),
        "smb" => "SMB".into(),
        "zfs" => "ZFS".into(),
        k => k.to_string(),
    }
}

fn sr_icon(d: &PoolData, x: &SrInfo, busy: bool) -> IconKind {
    if busy {
        return IconKind::Busy(Tone::Accent);
    }
    if x.is_local() {
        return if x.is_iso() { IconKind::IsoSr } else { IconKind::Sr };
    }
    let health = match d.sr_trouble(x) {
        Some(t) if t.nowhere => SrHealth::Nowhere,
        Some(_) => SrHealth::Partly,
        None if x.stuck(unix_now()).is_some() => SrHealth::Stuck,
        None if mounted_on_up(d, x).next().is_some() => SrHealth::Up,
        None => SrHealth::Off,
    };
    IconKind::Storage { iso: x.is_iso(), health }
}

/// "(tico)", after the name of a server's own storage in the Objects view: every server has a
/// "Local storage". Empty for shared storage.
fn sr_owner_note(d: &PoolData, x: &SrInfo) -> String {
    x.host.as_deref().and_then(|h| d.host(h)).map_or(String::new(), |h| format!("({})", h.name))
}

/// The servers that are up and have the storage mounted.
fn mounted_on_up<'a>(d: &'a PoolData, x: &'a SrInfo) -> impl Iterator<Item = &'a HostInfo> {
    x.links.iter().filter(|l| l.1).filter_map(|l| d.host(&l.0)).filter(|h| h.is_up())
}

/// Where a storage is mounted, in words.
fn sr_status(d: &PoolData, x: &SrInfo) -> String {
    let name = |h: &str| match d.host(h) {
        Some(h) if h.is_master && d.is_pool() => format!("{} (coordinator)", h.name),
        Some(h) => h.name.clone(),
        None => h.to_string(),
    };
    let now = unix_now();
    if let (None, Some((what, began))) = (d.sr_trouble(x), x.stuck(now)) {
        let when = fmt_when(began, now, local_offset(now));
        return format!("Not answering: {} has waited for it since {}", what, when.trim_start_matches("Today, "));
    }
    match d.sr_trouble(x) {
        None => {
            let on: Vec<String> = mounted_on_up(d, x).map(|h| name(&h.rref)).collect();
            let down = x.links.iter().filter_map(|l| d.host(&l.0)).find(|h| !h.is_up());
            match (on.len(), down) {
                (0, Some(h)) if h.live => format!("Not available: {} isn't answering", h.name),
                (0, Some(h)) => format!("Not available: {} is off", h.name),
                (0, None) => "Not mounted".into(),
                (n, _) if n > 1 && n == d.hosts.len() => format!("Mounted on all {} servers", n),
                _ => format!("Mounted on {}", on.join(", ")),
            }
        }
        Some(t) if t.detached => "Detached: the pool has no settings for reaching it. Repair asks where it is.".into(),
        Some(t) if t.nowhere => "Not mounted on any server. Repair mounts it again.".into(),
        Some(t) => format!("Not mounted on {}. Repair mounts it there.", t.missing.iter().map(|h| name(h)).collect::<Vec<_>>().join(", ")),
    }
}

/// Why a storage couldn't be mounted again, in plain words where the mount's message is a known
/// one, then the server's own words.
fn mount_problem(e: &ApiError, nfs: bool) -> String {
    let plain = match mount_trouble(e) {
        Some(MountTrouble::Refused) if nfs => "The NFS server refused the XenServer hosts: check that its export still allows their addresses.",
        Some(MountTrouble::Refused) => "The share refused the user name and password the pool has for it. If they changed, disconnect the library and add it again with New ISO Library (on the ISO Library page).",
        Some(MountTrouble::NotFound) => "The share or its folder isn't there any more.",
        Some(MountTrouble::Unreachable) => "The XenServer hosts couldn't reach the share's address. It answering this computer isn't enough: the hosts have to reach it themselves.",
        Some(MountTrouble::Unsupported) => "The share no longer speaks the protocol version set for it.",
        None => return e.message(),
    };
    format!("{}\n\n{}", plain, e.message())
}

/// A cell of a table.
enum Cell {
    Text(String),
    /// A bar filled to the fraction, then a caption ("120 GB of 900 GB").
    Usage(f32, String),
    /// A log entry's result, after a coloured dot.
    Status(String),
    /// An icon, then the text.
    Icon(IconKind, String),
    /// Drawn by the caller (see `table_with`), at least this wide.
    Custom(f32),
    /// A cell sorted by this rather than by what it shows (a date, a size; a Custom cell's text).
    By(SortKey, Box<Cell>),
}

/// What a column is sorted by: a number, or words (numbers in them as numbers: "VM 2" before
/// "VM 10").
#[derive(Clone, Debug, PartialEq)]
enum SortKey {
    Num(f64),
    Text(String),
}

impl Cell {
    /// Sorted by `n`.
    fn by_num(n: f64, c: Cell) -> Cell {
        Cell::By(SortKey::Num(n), Box::new(c))
    }
    /// Sorted by `t`.
    fn by_text(t: &str, c: Cell) -> Cell {
        Cell::By(SortKey::Text(t.to_lowercase()), Box::new(c))
    }
    /// The cell as drawn.
    fn plain(&self) -> &Cell {
        match self {
            Cell::By(_, c) => c.plain(),
            c => c,
        }
    }
    /// What it's sorted by; None for nothing ("—", empty, or drawn by the caller with no key),
    /// which goes last. A size ("4.8 GB") counts as its bytes, a plain number as a number.
    fn key(&self) -> Option<SortKey> {
        let t = match self {
            Cell::By(k, _) => return Some(k.clone()),
            Cell::Usage(f, _) => return Some(SortKey::Num(*f as f64)),
            Cell::Custom(_) => return None,
            Cell::Text(t) | Cell::Status(t) | Cell::Icon(_, t) => t.trim(),
        };
        if t.is_empty() || t == "—" {
            return None;
        }
        if let Some((n, unit)) = t.split_once(' ') {
            let mult = match unit {
                "B" => 1.0,
                "KB" => 1024.0,
                "MB" => 1024f64.powi(2),
                "GB" => 1024f64.powi(3),
                "TB" => 1024f64.powi(4),
                "PB" => 1024f64.powi(5),
                _ => 0.0,
            };
            if let (Ok(n), true) = (n.parse::<f64>(), mult > 0.0) {
                return Some(SortKey::Num(n * mult));
            }
        }
        match t.parse::<f64>() {
            Ok(n) => Some(SortKey::Num(n)),
            Err(_) => Some(SortKey::Text(t.to_lowercase())),
        }
    }
}

/// Two keys in order: numbers as numbers, words with the numbers in them as numbers.
fn key_order(a: &SortKey, b: &SortKey) -> std::cmp::Ordering {
    match (a, b) {
        (SortKey::Num(x), SortKey::Num(y)) => x.total_cmp(y),
        (SortKey::Num(_), SortKey::Text(_)) => std::cmp::Ordering::Less,
        (SortKey::Text(_), SortKey::Num(_)) => std::cmp::Ordering::Greater,
        (SortKey::Text(x), SortKey::Text(y)) => natural_order(x, y),
    }
}

/// Words in order, a run of digits counting as its number ("10.20.1.9" before "10.20.1.10").
fn natural_order(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let run = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.peek().copied().filter(|c| c.is_ascii_digit()) {
                        s.push(c);
                        it.next();
                    }
                    s.trim_start_matches('0').to_string()
                };
                let (m, n) = (run(&mut a), run(&mut b));
                let o = m.len().cmp(&n.len()).then_with(|| m.cmp(&n));
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                a.next();
                b.next();
            }
        }
    }
}

fn text_rows(rows: Vec<Vec<String>>) -> Vec<Vec<Cell>> {
    rows.into_iter().map(|r| r.into_iter().map(Cell::Text).collect()).collect()
}

/// A frameless button, an icon then its label, with a soft background under the mouse. `tint`
/// colours the icon (red for one that takes something away); `compact` shows only the icon, with
/// the label as its tooltip.
/// A page's content in a column centred in the window, as wide as it reads well: `max` at most,
/// with `pad` at least on either side.
pub(crate) fn centered<R>(ui: &mut Ui, max: f32, pad: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let w = (ui.available_width() - 2.0 * pad).min(max);
    ui.horizontal(|ui| {
        ui.add_space(((ui.available_width() - w) / 2.0).max(pad));
        ui.vertical(|ui| {
            ui.set_width(w);
            add(ui)
        })
        .inner
    })
    .inner
}

/// Reconnect, beside a storage's tabs: green when it isn't answering (what it needs then).
fn reconnect_button(ui: &mut Ui, pal: &Pal, needed: bool, enabled: bool, compact: bool) -> egui::Response {
    let tip = if needed {
        "It isn't answering: each server unmounts it and mounts it again, looking up its address afresh"
    } else {
        "Each server unmounts it and mounts it again, looking up its address afresh: for storage that stops answering, as after its server's address changed"
    };
    flat_button(ui, "connect", "Reconnect…", needed.then_some(pal.green), enabled, compact, pal).on_hover_text(tip)
}

pub(crate) fn flat_button(ui: &mut Ui, glyph: &str, label: &str, tint: Option<Color32>, enabled: bool, compact: bool, pal: &Pal) -> egui::Response {
    let font = FontId::proportional(13.0);
    let size = if compact { SQUARE } else { vec2(flat_button_width(ui, label), 26.0) };
    let (r, mut resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let bg = if enabled && resp.hovered() { pal.hover } else { pal.window };
    if enabled && resp.hovered() {
        ui.painter().rect_filled(r, CornerRadius::same(if compact { 6 } else { 5 }), pal.hover);
    }
    let icon = if enabled { tint.unwrap_or(pal.ink_soft) } else { pal.ink_faint };
    let at = if compact { r.center() } else { pos2(r.min.x + 18.0, r.center().y) };
    paint_glyph_on(ui.painter(), Rect::from_center_size(at, vec2(16.0, 16.0)), glyph, icon, bg);
    if compact {
        resp = resp.on_hover_text(label);
    } else {
        ui.painter().text(pos2(r.min.x + 32.0, r.center().y), Align2::LEFT_CENTER, label, font, if enabled { pal.ink } else { pal.ink_faint });
    }
    resp
}

/// Tints rows `rows` of the table `id` (by where they are in its `rows`) as the ones ticked, from
/// this frame on.
fn table_pick(ui: &Ui, id: &str, rows: Vec<usize>) {
    ui.data_mut(|d| d.insert_temp(egui::Id::new(("table-picked", id)), rows));
}

/// Puts a tick box in the heading of table `id`'s first column (a column of tick boxes, with no
/// heading), from this frame on: how many of its rows are ticked, None, Some or All.
fn table_head_tick(ui: &Ui, id: &str, state: Ticked) {
    ui.data_mut(|d| d.insert_temp(egui::Id::new(("table-head-tick", id)), Some(state)));
}

/// Whether the tick box in table `id`'s heading was clicked this frame (asked once).
fn table_head_ticked(ui: &Ui, id: &str) -> bool {
    ui.data_mut(|d| d.remove_temp::<bool>(egui::Id::new(("table-head-ticked", id)))).unwrap_or(false)
}

/// How many of a list's rows are ticked.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ticked {
    None,
    Some,
    All,
}

/// A square tick box: empty (its edge darker when `hot`), ticked, or (some of a list ticked) a dash.
fn paint_tick_box(p: &egui::Painter, b: Rect, state: Ticked, hot: bool, pal: &Pal) {
    match state {
        Ticked::None => {
            p.rect_stroke(b, CornerRadius::same(4), Stroke::new(1.2_f32, if hot { pal.ink_soft } else { pal.border_strong }), egui::StrokeKind::Middle);
        }
        Ticked::All => {
            p.rect_filled(b, CornerRadius::same(4), pal.accent);
            paint_glyph(p, b.shrink(1.0), "check", pal.on_accent);
        }
        Ticked::Some => {
            p.rect_filled(b, CornerRadius::same(4), pal.accent);
            p.line_segment([pos2(b.min.x + 4.0, b.center().y), pos2(b.max.x - 4.0, b.center().y)], Stroke::new(2.0_f32, pal.on_accent));
        }
    }
}

/// "the snapshot after it", "the 3 snapshots after it": what's left of a batch of exports.
fn after_it(n: usize) -> String {
    if n == 1 {
        "the snapshot after it".into()
    } else {
        format!("the {} snapshots after it", n)
    }
}

/// A sentence's start: its first letter a capital.
fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// How wide a `flat_button` with its label is: 10 + icon 16 + 6 + label + 10.
fn flat_button_width(ui: &Ui, label: &str) -> f32 {
    42.0 + ui.painter().layout_no_wrap(label.to_string(), FontId::proportional(13.0), Color32::WHITE).size().x
}

/// A thin rounded bar filled to `frac`: accent blue, orange past 80%, red past 90%.
fn usage_bar(p: &egui::Painter, r: Rect, frac: f32, pal: &Pal) {
    let round = CornerRadius::same((r.height() / 2.0).ceil() as u8);
    p.rect_filled(r, round, pal.border);
    let col = if frac > 0.9 { pal.red } else if frac > 0.8 { pal.orange } else { pal.accent };
    if frac > 0.0 {
        p.rect_filled(Rect::from_min_size(r.min, vec2((r.width() * frac).max(r.height()), r.height())), round, col);
    }
}

/// A Home section's small heading.
fn home_title(ui: &mut Ui, text: &str, pad: f32, pal: &Pal) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    ui.painter().text(pos2(r.min.x + pad + 2.0, r.min.y + 6.0), Align2::LEFT_TOP, text, FontId::new(13.5, FontFamily::Name("bold".into())), pal.ink);
}

/// The dot colour for a log entry's result.
fn status_color(status: &str, pal: &Pal) -> Color32 {
    match status {
        "Done" => pal.green,
        "Failed" => pal.red,
        _ => pal.orange,
    }
}

/// The width of the small arrow next to Shut Down and Reboot that opens their Force menu.
/// A compact flat button's size (an icon alone, its name as its tip).
const SQUARE: egui::Vec2 = vec2(32.0, 30.0);
/// The size of every button at the tab row's end (power, Take Snapshot, Copy, Delete, Restart,
/// Shut Down, the keyboard): room for an icon and a menu's arrow.
const TOOL_BTN: egui::Vec2 = vec2(46.0, 30.0);
/// The gap between them.
const TOOL_GAP: f32 = 4.0;
/// A separator before a group of buttons, with its gap.
const SEP_W: f32 = 11.0;

/// A labelled toolbar button with a theme-coloured glyph; `compact` shows only the glyph, with the
/// label as a tooltip.
/// The interface sizes Settings offers.
const ZOOMS: [f32; 4] = [0.9, 1.0, 1.1, 1.25];

/// A grey line of explanation, from the left edge.
fn note_left(ui: &mut Ui, pal: &Pal, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).size(12.5).color(pal.ink_soft)).wrap());
}

/// Force Shut Down for Shut Down, Force Reboot for Reboot: in the menu of the small arrow beside it.
fn force_of(op: &str) -> Option<usize> {
    match op {
        "clean_shutdown" => ACTIONS.iter().position(|a| a.op == "hard_shutdown"),
        "clean_reboot" => ACTIONS.iter().position(|a| a.op == "hard_reboot"),
        _ => None,
    }
}

/// Why Copy VM and Make Template wait for a VM to be off.
const SHUT_DOWN_FIRST: &str = "Shut it down first: a copy of a running VM is like one after a power cut";

/// The scripts that generalize a VM before it's made a template (generalize/ in the repository,
/// where people can improve them): Make Template shows the command that downloads and runs the
/// one for the VM's system. Copies of the app out there use these paths: keep them.
fn generalize_page() -> String {
    format!("https://github.com/{}/tree/main/generalize", crate::update::REPO)
}

/// The command to paste in the VM: Windows' (for a Command Prompt or PowerShell as administrator;
/// TLS 1.2 named, as older Windows PowerShell doesn't use it by itself) or Linux's (curl, or wget
/// where there's no curl, as on Debian).
fn generalize_command(windows: bool) -> String {
    // (from this version's tag, which doesn't move, not from main: what's run as root is what this
    // version was released with)
    let raw = format!("https://raw.githubusercontent.com/{}/v{}/generalize", crate::update::REPO, env!("CARGO_PKG_VERSION"));
    if windows {
        format!("powershell -NoProfile -Command \"[Net.ServicePointManager]::SecurityProtocol='Tls12'; irm -UseBasicParsing {}/windows.ps1 | iex\"", raw)
    } else {
        format!("u={}/linux.sh; (curl -fsSL $u || wget -qO- $u) | sudo bash", raw)
    }
}

/// Make Template's caution: generalize the VM first (one line in the caution colours), then a
/// bullet for Windows and one for Linux, each with the command that runs its script in a box with
/// Copy beside it, and a link to what the scripts do.
fn generalize_steps(ui: &mut Ui, pal: &Pal) {
    crate::newvm::alert(ui, pal, false, "Generalize it first, so its copies don't clash.", "Paste this in the VM: it runs our generalize script, which shuts the VM down when done.", None);
    ui.add_space(2.0);
    // "•  Windows, in a command prompt…": the system's name in bold
    let bullet = |ui: &mut Ui, os: &str, text: &str| {
        let mut job = egui::text::LayoutJob::default();
        let fmt = |family: FontFamily, color: Color32| egui::TextFormat { font_id: FontId::new(13.0, family), color, ..Default::default() };
        job.append(&format!("•  {}", os), 0.0, fmt(FontFamily::Name("bold".into()), pal.ink));
        job.append(&format!(", {}", text), 0.0, fmt(FontFamily::Proportional, pal.ink_soft));
        ui.label(job);
    };
    let indented = |ui: &mut Ui, command: &str| {
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.vertical(|ui| copy_command(ui, pal, command));
        });
    };
    ui.spacing_mut().item_spacing.y = 4.0;
    bullet(ui, "Windows", "in a Command Prompt or PowerShell as administrator:");
    indented(ui, &generalize_command(true));
    ui.add_space(2.0);
    bullet(ui, "Linux", "in a terminal or its console:");
    indented(ui, &generalize_command(false));
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        if ui.link(egui::RichText::new("What the scripts do  ›").size(12.0).color(pal.link)).on_hover_text(generalize_page()).clicked() {
            helper_page::open_url(&generalize_page());
        }
    });
    ui.add_space(6.0);
}

/// A command in a box, on one line (cut in the middle when it's longer: all of it on hover), with
/// Copy beside it ("Copied" for a moment after).
fn copy_command(ui: &mut Ui, pal: &Pal, command: &str) {
    let id = egui::Id::new(("copied", command));
    let now = ui.input(|i| i.time);
    let copied = ui.ctx().data(|d| d.get_temp::<f64>(id)).map_or(false, |t| now - t < 2.0);
    if copied {
        crate::shown::repaint_after(ui.ctx(), Duration::from_millis(300));
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        // (room for "Copied" too, so the dialog doesn't widen when it shows)
        let button_w = 92.0;
        let w = (ui.available_width() - button_w - 6.0).max(120.0);
        egui::Frame::NONE
            .fill(if pal.dark { Color32::from_rgb(15, 16, 19) } else { Color32::from_rgb(250, 250, 251) })
            .corner_radius(CornerRadius::same(5))
            .inner_margin(egui::Margin::symmetric(8, 5))
            .edge(Stroke::new(1.0_f32, pal.border))
            .show(ui, |ui| {
                ui.set_width(w - 16.0);
                let font = FontId::monospace(12.0);
                let char_w = ui.fonts_mut(|f| f.glyph_width(&font, 'x')).max(1.0);
                let shown = elide_middle(command, ((w - 16.0) / char_w).floor() as usize);
                let r = ui.add(egui::Label::new(egui::RichText::new(&shown).font(font).color(pal.ink)).extend());
                if shown != command {
                    r.on_hover_text(command);
                }
            });
        let (glyph, label) = if copied { ("check", "Copied") } else { ("copy", "Copy") };
        ui.allocate_ui_with_layout(vec2(button_w, 30.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            if flat_button(ui, glyph, label, Some(if copied { pal.green } else { pal.link }), true, false, pal).on_hover_text("Copy the command, to paste it in the VM").clicked() {
                ui.ctx().copy_text(command.to_string());
                ui.ctx().data_mut(|d| d.insert_temp(id, now));
            }
        });
    });
}

/// Said beside the generalize commands' Copy links (a VM's Overview, the Templates page).
const GENERALIZE_TIP: &str = "Paste it in the VM before Make Template: each VM made from the template then gets its own identity. It shuts the VM down when done";

/// The width of a Copy link (`copy_link_at`): its glyph and its label, or "Copied" if longer.
fn copy_link_width(ui: &Ui, label: &str) -> f32 {
    let w = |t: &str| ui.painter().layout_no_wrap(t.to_string(), FontId::proportional(13.5), Color32::WHITE).size().x;
    20.0 + w(label).max(w("Copied"))
}

/// A link that copies `command`: the copy glyph and `label` ("Copied" with a tick for a moment
/// after), from `at`'s left, at its mid-height; the command and `tip` on hover.
fn copy_link_at(ui: &mut Ui, pal: &Pal, at: Rect, label: &str, command: &str, tip: &str) {
    let id = egui::Id::new(("copied", command));
    let now = ui.input(|i| i.time);
    let copied = ui.ctx().data(|d| d.get_temp::<f64>(id)).map_or(false, |t| now - t < 2.0);
    if copied {
        crate::shown::repaint_after(ui.ctx(), Duration::from_millis(300));
    }
    let (glyph, text, col) = if copied { ("check", "Copied", pal.green) } else { ("copy", label, pal.link) };
    let g = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(13.5), col);
    let y = at.center().y;
    let hit = Rect::from_min_size(pos2(at.min.x - 2.0, y - 11.0), vec2(copy_link_width(ui, label) + 4.0, 22.0));
    let resp = ui.interact(hit, ui.id().with(("copy-link", command)), Sense::click()).on_hover_text(format!("{}.\n\n{}", tip, command)).on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.hovered() {
        ui.painter().rect_filled(hit, CornerRadius::same(5), pal.hover);
    }
    paint_glyph(ui.painter(), Rect::from_center_size(pos2(at.min.x + 7.0, y), vec2(14.0, 14.0)), glyph, col);
    ui.painter().galley(pos2(at.min.x + 20.0, y - g.size().y / 2.0), g, col);
    if resp.clicked() {
        ui.ctx().copy_text(command.to_string());
        ui.ctx().data_mut(|d| d.insert_temp(id, now));
    }
}

/// `copy_link_at` in the room it takes, where the layout puts it.
fn copy_link(ui: &mut Ui, pal: &Pal, label: &str, command: &str, tip: &str) {
    let (r, _) = ui.allocate_exact_size(vec2(copy_link_width(ui, label), 24.0), Sense::hover());
    copy_link_at(ui, pal, r, label, command, tip);
}

/// `text` in at most `max` characters: its start and its end, with "…" in between when it's longer
/// (a command's end says what it runs, so it keeps more of that).
fn elide_middle(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max || max < 8 {
        return text.to_string();
    }
    let tail = (max - 1) * 3 / 5;
    let head = max - 1 - tail;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[chars.len() - tail..]);
    out
}

/// What Instant VM from Template does.
const INSTANT_TIP: &str = "Instant VM: make a new VM from it as it is (its CPUs, memory, disks and cards) and start that VM, in one click. The template itself never runs";

/// Why a snapshot or a move waits.
const NOT_NOW: &str = "Not now: it's busy, or its server isn't there";

/// Why Export waits: the VM is busy, its server is down, or it's in a state it can't be saved in.
const CANT_EXPORT: &str = "It can't be exported right now (busy, or its server isn't answering)";

/// A power action's row in a menu: its coloured icon, its name, its shortcut.
fn power_row(ui: &mut Ui, pal: &Pal, i: usize, ok: bool, out: &mut Vec<Intent>) {
    let a = &ACTIONS[i];
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), if ok { Sense::click() } else { Sense::hover() });
    if ok && resp.hovered() {
        ui.painter().rect_filled(r, CornerRadius::same(5), pal.hover);
    }
    paint_tool(ui.painter(), Rect::from_min_size(r.min + vec2(4.0, 5.0), vec2(20.0, 20.0)), a.op, ok, pal);
    let ink = if ok { pal.ink } else { pal.ink_faint };
    ui.painter().text(pos2(r.min.x + 32.0, r.center().y), Align2::LEFT_CENTER, a.label, FontId::proportional(13.0), ink);
    ui.painter().text(pos2(r.max.x - 8.0, r.center().y), Align2::RIGHT_CENTER, a.shortcut.text(), FontId::proportional(12.0), pal.ink_faint);
    if ok && resp.clicked() {
        out.push(Intent::Action(i));
        crate::menus::close(ui);
    }
}

/// How wide the Console button is.
const CONSOLE_BTN: f32 = 104.0;

/// The Console button before the tab row's separator: a terminal's black with a white prompt and
/// name, in both themes; ringed in the accent colour while the console is shown (as the tab it
/// stands for).
fn console_button(ui: &mut Ui, pal: &Pal, on: bool) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(CONSOLE_BTN, TOOL_BTN.y), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let p = ui.painter();
    let pill = Rect::from_center_size(r.center(), vec2(r.width() - 2.0, 26.0));
    let hot = resp.hovered();
    let fill = if hot { Color32::from_rgb(44, 48, 56) } else { Color32::from_rgb(16, 18, 22) };
    let ink = Color32::from_rgb(242, 244, 247);
    p.rect_filled(pill, CornerRadius::same(7), fill);
    if on {
        p.rect_stroke(pill.expand(1.0), CornerRadius::same(8), Stroke::new(2.0_f32, pal.accent), egui::StrokeKind::Middle);
    } else if pal.dark {
        // (an edge, to stand out on a dark toolbar)
        p.rect_stroke(pill, CornerRadius::same(7), Stroke::new(1.0_f32, Color32::from_white_alpha(28)), egui::StrokeKind::Middle);
    }
    let font = FontId::new(13.0, FontFamily::Monospace);
    let text = p.layout_no_wrap("Console".into(), font, ink);
    // a prompt, ">_", then its name
    let x = pill.center().x - (12.0 + 8.0 + text.size().x) / 2.0;
    let c = pos2(x + 4.0, pill.center().y);
    let s = Stroke::new(1.6_f32, ink);
    p.line_segment([c + vec2(-2.5, -3.5), c + vec2(1.0, 0.0)], s);
    p.line_segment([c + vec2(1.0, 0.0), c + vec2(-2.5, 3.5)], s);
    p.line_segment([c + vec2(3.0, 4.0), c + vec2(8.0, 4.0)], s);
    p.galley(pos2(x + 20.0, pill.center().y - text.size().y / 2.0), text, ink);
    resp
}

/// A button beside a VM's Actions (`quick_actions`).
#[derive(Clone, Copy, PartialEq)]
enum Quick {
    ShutDown,
    Start,
    CtrlAltDel,
    /// This computer's clipboard to a Windows VM's VM Tools, then Ctrl+V.
    Paste,
    /// This computer's clipboard typed, a key for each character.
    Type,
}

impl Quick {
    /// Its name, shown when the mouse is over it.
    fn label(self) -> &'static str {
        match self {
            Quick::ShutDown => "Shut Down",
            Quick::Start => "Start",
            Quick::CtrlAltDel => "Send Ctrl+Alt+Del",
            Quick::Paste => "Paste the clipboard (VM Tools)",
            Quick::Type => "Type the clipboard",
        }
    }
}

/// How wide the Actions button is.
const ACTIONS_BTN: f32 = 116.0;

/// The Actions button at the tab row's end: "Actions" and an arrow on a soft grey pill; a click
/// opens what `add` puts in its menu. Where it is.
pub(super) fn actions_menu_tip(ui: &mut Ui, pal: &Pal, tip: &str, add: impl FnOnce(&mut Ui)) -> Rect {
    let slot = ui.painter().add(egui::Shape::Noop);
    let (button, shown) = crate::menus::menu(ui, None, egui::Button::new("").frame(false).min_size(vec2(ACTIONS_BTN, TOOL_BTN.y)), |ui| {
        ui.set_min_width(210.0);
        add(ui);
    });
    let r = button.rect;
    let pill = Rect::from_center_size(r.center(), vec2(r.width() - 2.0, 26.0));
    let fill = pal.ink_soft.gamma_multiply(match (pal.dark, button.hovered() || shown.is_some()) {
        (true, false) => 0.18,
        (true, true) => 0.30,
        (false, false) => 0.12,
        (false, true) => 0.22,
    });
    ui.painter().set(slot, egui::epaint::RectShape::filled(pill, CornerRadius::same(7), fill));
    let p = ui.painter();
    let font = FontId::new(13.0, FontFamily::Name("bold".into()));
    let text = p.layout_no_wrap("Actions".into(), font, pal.ink);
    // a lightning bolt, "Actions", the arrow
    let x = pill.center().x - (text.size().x + 16.0 + 18.0) / 2.0;
    let b = pos2(x + 6.0, pill.center().y);
    let bolt = vec![b + vec2(1.5, -6.5), b + vec2(-3.5, 1.0), b + vec2(-0.2, 1.0), b + vec2(-1.5, 6.5), b + vec2(3.5, -1.0), b + vec2(0.2, -1.0)];
    p.add(egui::Shape::convex_polygon(bolt, pal.accent, Stroke::NONE));
    let x = x + 18.0;
    p.galley(pos2(x, pill.center().y - text.size().y / 2.0), text.clone(), pal.ink);
    let c = pos2(x + text.size().x + 10.0, pill.center().y);
    p.add(egui::Shape::line(vec![pos2(c.x - 3.5, c.y - 1.5), pos2(c.x, c.y + 2.0), pos2(c.x + 3.5, c.y - 1.5)], Stroke::new(1.4_f32, pal.ink_soft)));
    button.on_hover_text(tip);
    r
}

/// A small borderless glyph button (an X to put something away); whether it was clicked.
pub(super) fn glyph_button_small(ui: &mut Ui, pal: &Pal, glyph: &str, tip: &str) -> bool {
    let (r, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(r, CornerRadius::same(6), pal.hover);
    }
    paint_glyph(ui.painter(), Rect::from_center_size(r.center(), vec2(13.0, 13.0)), glyph, pal.ink_soft);
    resp.on_hover_text(tip).clicked()
}

/// A thin upright line before a group of buttons.
fn vsep(ui: &mut Ui, pal: &Pal) {
    let (r, _) = ui.allocate_exact_size(vec2(SEP_W - 2.0, 18.0), Sense::hover());
    ui.painter().line_segment([r.center_top(), r.center_bottom()], Stroke::new(1.0_f32, pal.border));
}

/// `active`: the page it opens is the one shown (pressed: a soft background).
/// An All servers page with a name of its own (a toolbar button's): its name, and its button's
/// icon (`paint_tool`'s op).
fn root_page(tab: Tab) -> Option<(&'static str, &'static str)> {
    match tab {
        Tab::IsoLibrary => Some(("ISO Library", "iso")),
        Tab::VmStorage => Some(("VM Storage", "storage")),
        Tab::Templates => Some(("Templates", "templates")),
        Tab::AllSnapshots | Tab::AllSchedules => Some(("Snapshots", "snapshots")),
        Tab::Networks => Some(("Networks", "networks")),
        Tab::Convert | Tab::Conversions => Some(("VM Conversion", "convert")),
        Tab::Advisor => Some(("Advisor", "advisor")),
        Tab::Alerts | Tab::Logs => Some(("Notifications", "alerts")),
        _ => None,
    }
}

fn tool_button(ui: &mut Ui, op: &str, label: &str, enabled: bool, active: bool, compact: bool, pal: &Pal) -> egui::Response {
    let w = if compact { SQUARE.x } else { tool_width(ui, label) };
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, mut resp) = ui.allocate_exact_size(vec2(w, SQUARE.y), sense);
    let p = ui.painter();
    if enabled && resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(6), pal.hover);
    } else if active {
        p.rect_filled(rect, CornerRadius::same(6), pal.nav_on);
    }
    if compact {
        paint_tool(p, Rect::from_center_size(rect.center(), vec2(22.0, 22.0)), op, enabled, pal);
        resp = resp.on_hover_text(label);
    } else {
        paint_tool(p, Rect::from_min_size(rect.min + vec2(4.0, 4.0), vec2(22.0, 22.0)), op, enabled, pal);
        p.text(pos2(rect.min.x + 32.0, rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(13.0), if enabled { pal.ink } else { pal.ink_faint });
    }
    resp
}

/// A square icon-only button (used for the sidebar toggle).
fn icon_button(ui: &mut Ui, op: &str, pal: &Pal, enabled: bool, active: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 30.0), Sense::click());
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(6), pal.hover);
    } else if active {
        p.rect_filled(rect, CornerRadius::same(6), pal.nav_on);
    }
    paint_tool(p, Rect::from_center_size(rect.center(), vec2(22.0, 22.0)), op, enabled, pal);
    resp
}

/// The small « button that folds the sidebar.
fn chevron_button(ui: &mut Ui, pal: &Pal, left: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 26.0), Sense::click());
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(5), pal.hover);
    }
    let c = rect.center();
    let s = Stroke::new(1.6_f32, pal.ink_soft);
    let d = if left { 1.0 } else { -1.0 };
    for off in [-2.5f32, 2.5] {
        let x = c.x + off;
        p.add(egui::Shape::line(vec![pos2(x + 2.5 * d, c.y - 4.5), pos2(x - 2.5 * d, c.y), pos2(x + 2.5 * d, c.y + 4.5)], s));
    }
    resp
}

/// The small button beside Infrastructure | Objects that opens everything in the tree (two
/// chevrons pointing away from a line) or closes it again (pointing at it).
fn unfold_button(ui: &mut Ui, pal: &Pal, more: bool, enabled: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 28.0), if enabled { Sense::click() } else { Sense::hover() });
    let p = ui.painter();
    if enabled && resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(5), pal.hover);
    }
    let c = rect.center();
    let s = Stroke::new(1.6_f32, if enabled { pal.ink_soft } else { pal.ink_faint });
    p.line_segment([pos2(c.x - 5.5, c.y), pos2(c.x + 5.5, c.y)], s);
    let (tip, ends) = if more { (7.5f32, 4.0f32) } else { (3.0f32, 6.5f32) };
    for d in [-1.0f32, 1.0] {
        p.add(egui::Shape::line(vec![pos2(c.x - 3.5, c.y + d * ends), pos2(c.x, c.y + d * tip), pos2(c.x + 3.5, c.y + d * ends)], s));
    }
    resp
}

enum RailIcon {
    Icon(IconKind),
    Tool(&'static str),
    Search,
}

/// One button of the folded sidebar.
fn rail_icon(ui: &mut Ui, pal: &Pal, icon: RailIcon, active: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
    let p = ui.painter();
    let bg = if active {
        pal.nav_on
    } else if resp.hovered() {
        pal.hover
    } else {
        pal.rail
    };
    if active || resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(7), bg);
    }
    if active {
        p.rect_filled(Rect::from_min_size(pos2(rect.min.x - 5.0, rect.min.y + 8.0), vec2(3.0, 18.0)), CornerRadius::same(2), pal.accent);
    }
    match icon {
        RailIcon::Icon(k) => paint_icon(p, Rect::from_center_size(rect.center(), vec2(16.0, 16.0)), k, pal, bg),
        RailIcon::Tool(op) => paint_tool(p, Rect::from_center_size(rect.center(), vec2(22.0, 22.0)), op, true, pal),
        RailIcon::Search => paint_search(p, Rect::from_center_size(rect.center(), vec2(18.0, 18.0)), pal.icon),
    }
    resp
}

/// Keeps only items whose name holds the search text, with the folders above them.
/// Search: keeps what matches and what holds something shown that matches (what isn't drawn, as
/// storage, doesn't keep its server in the list).
fn prune(nodes: &mut Vec<Node>, f: &str) {
    for n in nodes.iter_mut() {
        prune(&mut n.children, f);
    }
    nodes.retain(|n| n.children.iter().any(|c| !c.hidden) || n.text.to_lowercase().contains(f));
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Why a change to a VM failed, in plain words where the server's answer is a known one.
fn edit_problem(e: &ApiError) -> String {
    match e.code.as_str() {
        "VM_BAD_POWER_STATE" => "The VM has to be shut down for that.".into(),
        "SR_BACKEND_FAILURE_44" => "There isn't enough free space on the storage for that.".into(),
        "VDI_IN_USE" => "Something else is using the disk right now.".into(),
        "DEVICE_DETACH_REJECTED" | "DEVICE_DETACH_TIMEOUT" => "The VM didn't let go of it: something in it may still be using it. Stop using it there, or shut the VM down, then try again.".into(),
        "OPERATION_NOT_ALLOWED" | "OTHER_OPERATION_IN_PROGRESS" => "Something else is being done to the VM right now. Wait for it to finish, then try again.".into(),
        "MESSAGE_METHOD_UNKNOWN" => "This server's version can't do that.".into(),
        _ => e.message(),
    }
}

/// A .xva for the screenshot checks (in the system's temporary folder): a VM's settings, no disks.
fn demo_xva() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join("svm-demo");
    std::fs::create_dir_all(&dir).ok()?;
    let p = dir.join("Home Assistant.xva");
    let info = crate::xva::XvaInfo {
        name: "Home Assistant".into(),
        description: "Home automation".into(),
        os: "Home Assistant OS 16.2".into(),
        vcpus: 2,
        memory: 4 << 30,
        disks: vec![32 << 30],
        used: 6 << 30,
        nets: vec!["Pool-wide network 0".into()],
        ..Default::default()
    };
    crate::xva::write_xva(&p, &info).ok()?;
    Some(p)
}

/// A folder as it's shown: the home folder as "~".
fn short_home(p: &Path) -> String {
    let full = p.display().to_string();
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && full.starts_with(&h) => format!("~{}", &full[h.len()..]),
        _ => full,
    }
}

/// A fraction as a percentage to type or read: "90", "2.5".
fn typed_pct(f: f64) -> String {
    let p = (f * 1000.0).round() / 10.0;
    if p.fract() == 0.0 { format!("{}", p as i64) } else { format!("{}", p) }
}

/// Why an export or import failed, in words.
fn export_problem(e: &ApiError) -> String {
    match e.code.as_str() {
        "VM_BAD_POWER_STATE" => "The VM's state changed meanwhile: try again.".into(),
        "SR_FULL" | "SR_BACKEND_FAILURE_44" => "There isn't room for its disks on that storage.".into(),
        "IMPORT_INCOMPATIBLE_VERSION" => "It was exported from a newer XenServer than this pool's.".into(),
        "IMPORT_ERROR" => format!("The server couldn't read the file ({}). Is it whole?", e.details.join(" ").trim()),
        "OTHER_OPERATION_IN_PROGRESS" => "Something else is being done with it right now: try again when it's finished.".into(),
        LOST_CONTACT => "The server stopped answering.".into(),
        _ => e.message(),
    }
}

/// Why taking, reverting to or deleting a snapshot failed, in plain words where the server's
/// answer is a known one.
fn snapshot_problem(e: &ApiError) -> String {
    match e.code.as_str() {
        "SR_BACKEND_FAILURE_44" => "There isn't enough free space on the storage for the snapshot's copies of the disks.".into(),
        "SR_BACKEND_FAILURE_109" => "A disk has too many snapshots in a row. Delete some of this VM's snapshots, give the storage a few minutes to merge the disks, then try again.".into(),
        "SR_OPERATION_NOT_SUPPORTED" => "The storage its disks are on can't take snapshots.".into(),
        "OTHER_OPERATION_IN_PROGRESS" | "OPERATION_NOT_ALLOWED" => "Something else is being done to the VM right now. Wait for it to finish, then try again.".into(),
        "VM_CHECKPOINT_SUSPEND_FAILED" | "VM_CHECKPOINT_RESUME_FAILED" => "Its memory couldn't be saved (its guest tools may be missing or busy). Try without its memory.".into(),
        "VM_REVERT_FAILED" => "The server couldn't put the VM back; it's been left off.".into(),
        _ => e.message(),
    }
}

/// The time now, as the logs show it: by this computer's clock ("14:59:24"); in UTC, said so,
/// where its time zone can't be had.
fn clock_text() -> String {
    let now = unix_now();
    fmt_clock(now, local_offset(now), !LOCAL_TIME)
}

/// The box a VM's name is typed in, in the header: room for the name and some more.
fn rename_box_width(name_w: f32) -> f32 {
    (name_w + 60.0).clamp(220.0, 420.0)
}

pub(crate) fn config_dir() -> Option<std::path::PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(std::path::PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
    }?;
    let dir = base.join("SimpleVMManager");
    // while the app was briefly called XenCraft, its settings, servers and sessions lived there:
    // they move back once
    let old = base.join("XenCraft");
    if !dir.exists() && old.is_dir() {
        let _ = std::fs::rename(&old, &dir);
    }
    Some(dir)
}

struct Settings {
    theme: ThemeMode,
    sidebar_open: bool,
    /// The interface's size, 1.0 being the system's own (Settings, or Ctrl + / Ctrl -).
    zoom: f32,
    /// Look on GitHub for a newer version as the app starts.
    updates: bool,
    /// Mount storage again on finding it unmounted.
    repair: bool,
    /// The consoles share the clipboard with this computer (copies come here; a Windows VM gets
    /// this computer's).
    clipboard: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { theme: ThemeMode::System, sidebar_open: true, zoom: 1.0, updates: true, repair: true, clipboard: true }
    }
}

fn load_settings() -> Settings {
    let mut s = Settings::default();
    let Some(dir) = config_dir() else { return s };
    for line in std::fs::read_to_string(dir.join("settings.txt")).unwrap_or_default().lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "theme" => s.theme = ThemeMode::parse(v).unwrap_or(s.theme),
                "sidebar" => s.sidebar_open = v.trim() != "folded",
                "updates" => s.updates = v.trim() != "off",
                "repair" => s.repair = v.trim() != "off",
                "clipboard" => s.clipboard = v.trim() != "off",
                "zoom" => s.zoom = v.trim().parse::<f32>().ok().filter(|z| (0.5..=3.0).contains(z)).unwrap_or(1.0),
                _ => {}
            }
        }
    }
    s
}

fn save_settings(s: &Settings) {
    let Some(dir) = config_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let on = |b: bool| if b { "on" } else { "off" };
    let text = format!("theme={}\nsidebar={}\nzoom={:.2}\nupdates={}\nrepair={}\nclipboard={}\n", s.theme.as_str(), if s.sidebar_open { "open" } else { "folded" }, s.zoom, on(s.updates), on(s.repair), on(s.clipboard));
    let _ = std::fs::write(dir.join("settings.txt"), text);
}

/// Earlier servers and the account used on each, newest first.
/// What was being made when contact was lost (or the app closed), one per line: server, user,
/// name, and what already had the name. Read at startup as lost: the app was away meanwhile.
fn load_unfinished() -> Vec<Unfinished> {
    let Some(dir) = config_dir() else { return vec![] };
    parse_unfinished(&std::fs::read_to_string(dir.join("unfinished.txt")).unwrap_or_default())
}

fn parse_unfinished(text: &str) -> Vec<Unfinished> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let (host, user, name) = (f.next()?, f.next()?, f.next()?);
            let before = f.next().unwrap_or_default().split(',').filter(|r| !r.is_empty()).map(String::from).collect();
            Some(Unfinished { host: host.into(), user: user.into(), name: name.into(), before, lost: true })
        })
        .collect()
}

fn save_unfinished(list: &[Unfinished]) {
    let Some(dir) = config_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("unfinished.txt"), unfinished_text(list));
}

fn unfinished_text(list: &[Unfinished]) -> String {
    let clean = |t: &str| t.replace(['\t', '\n'], " ");
    list.iter().map(|u| format!("{}\t{}\t{}\t{}\n", clean(&u.host), clean(&u.user), clean(&u.name), u.before.join(","))).collect()
}

fn load_history() -> Vec<(String, String)> {
    let Some(dir) = config_dir() else { return vec![] };
    let text = std::fs::read_to_string(dir.join("servers.txt")).unwrap_or_default();
    let mut out: Vec<(String, String)> = vec![];
    for line in text.lines() {
        let mut parts = line.split('\t');
        let h = parts.next().unwrap_or("").trim().to_string();
        let u = parts.next().unwrap_or("root").trim().to_string();
        if !h.is_empty() && !out.iter().any(|(x, _)| *x == h) {
            out.push((h, if u.is_empty() { "root".into() } else { u }));
        }
    }
    out
}

/// The servers to connect to at startup (their passwords are in the keychain, not here).
fn load_session() -> Vec<(String, String)> {
    let Some(dir) = config_dir() else { return vec![] };
    std::fs::read_to_string(dir.join("session.txt"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(h, u)| (h.trim().to_string(), u.trim().to_string()))
        .filter(|(h, u)| !h.is_empty() && !u.is_empty())
        .collect()
}

fn save_session(list: &[(String, String)]) {
    let Some(dir) = config_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let text: Vec<String> = list.iter().map(|(h, u)| format!("{}\t{}", h, u)).collect();
    let _ = std::fs::write(dir.join("session.txt"), text.join("\n"));
}

fn session_add(host: &str, user: &str) {
    let mut list = load_session();
    list.retain(|(h, _)| !h.eq_ignore_ascii_case(host));
    list.push((host.to_string(), user.to_string()));
    save_session(&list);
}

fn session_remove(host: &str, user: &str) {
    let mut list = load_session();
    list.retain(|(h, u)| !(h.eq_ignore_ascii_case(host) && u == user));
    save_session(&list);
}

/// The pool servers' addresses last seen through `host` (members.txt: the server, a tab, the
/// addresses with commas).
fn load_members(host: &str) -> Vec<String> {
    let Some(dir) = config_dir() else { return vec![] };
    std::fs::read_to_string(dir.join("members.txt"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .find(|(h, _)| h.trim().eq_ignore_ascii_case(host))
        .map(|(_, m)| m.split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect())
        .unwrap_or_default()
}

fn save_members(host: &str, members: &[String]) {
    let Some(dir) = config_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let f = dir.join("members.txt");
    let mut lines = vec![format!("{}\t{}", host, members.join(","))];
    for line in std::fs::read_to_string(&f).unwrap_or_default().lines() {
        if !line.split('\t').next().unwrap_or("").trim().eq_ignore_ascii_case(host) && lines.len() < 20 {
            lines.push(line.to_string());
        }
    }
    let _ = std::fs::write(f, lines.join("\n"));
}

/// The pool coordinator last seen through `host`, and where its Wake-on-LAN signal goes (wake.txt:
/// the server, its coordinator's name, the card's address, the broadcast address; tabs between).
fn load_wake(host: &str) -> Option<(String, WakeTarget)> {
    let dir = config_dir()?;
    std::fs::read_to_string(dir.join("wake.txt")).ok()?.lines().find_map(|l| {
        let f: Vec<&str> = l.split('\t').collect();
        (f.len() >= 4 && f[0].trim().eq_ignore_ascii_case(host) && parse_mac(f[2]).is_some()).then(|| (f[1].to_string(), WakeTarget { mac: f[2].trim().to_string(), broadcast: f[3].trim().to_string() }))
    })
}

fn save_wake(host: &str, wake: Option<&(String, WakeTarget)>) {
    let Some(dir) = config_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let f = dir.join("wake.txt");
    let clean = |t: &str| t.replace(['\t', '\n'], " ");
    let mut lines: Vec<String> = wake.map(|(n, w)| format!("{}\t{}\t{}\t{}", clean(host), clean(n), clean(&w.mac), clean(&w.broadcast))).into_iter().collect();
    for line in std::fs::read_to_string(&f).unwrap_or_default().lines() {
        if !line.split('\t').next().unwrap_or("").trim().eq_ignore_ascii_case(host) && lines.len() < 20 {
            lines.push(line.to_string());
        }
    }
    let _ = std::fs::write(f, lines.join("\n"));
}

fn remember_host(host: &str, user: &str) {
    let Some(dir) = config_dir() else { return };
    let f = dir.join("servers.txt");
    let mut lines = vec![format!("{}\t{}", host, user)];
    for line in std::fs::read_to_string(&f).unwrap_or_default().lines() {
        if line.split('\t').next().unwrap_or("").trim() != host && lines.len() < 20 {
            lines.push(line.to_string());
        }
    }
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(f, lines.join("\n"));
}

/// Inter for all text, bundled so the app looks the same on every system (assets/fonts, SIL Open
/// Font License); its SemiBold for titles. egui's own fonts stay behind it for symbols Inter lacks.
fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("inter".into(), egui::FontData::from_static(include_bytes!("../assets/fonts/Inter-Regular.ttf")).into());
    fonts.font_data.insert("inter-semibold".into(), egui::FontData::from_static(include_bytes!("../assets/fonts/Inter-SemiBold.ttf")).into());
    let regular = fonts.families.entry(FontFamily::Proportional).or_default();
    regular.insert(0, "inter".into());
    let mut bold = regular.clone();
    bold.insert(0, "inter-semibold".into());
    fonts.families.insert(FontFamily::Name("bold".into()), bold);
    ctx.set_fonts(fonts);
    // (each theme's own sizes, as its screens were made with)
    for (which, size, small, title) in [(egui::Theme::Light, 12.5, 9.0, FontFamily::Proportional), (egui::Theme::Dark, 13.0, 11.0, FontFamily::Name("bold".into()))] {
        ctx.style_mut_of(which, |s| {
            use egui::TextStyle::*;
            s.text_styles.insert(Body, FontId::proportional(size));
            s.text_styles.insert(Button, FontId::proportional(size));
            s.text_styles.insert(Small, FontId::proportional(small));
            s.text_styles.insert(Monospace, FontId::monospace(12.0));
            s.text_styles.insert(Heading, FontId::new(18.0, title.clone()));
            // a dialog's or a menu's line counts in its margin (see `theme::Edge`)
            s.spacing.window_margin = theme::inside(s.spacing.window_margin, 1.0);
            s.spacing.menu_margin = theme::inside(s.spacing.menu_margin, 1.0);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_all_opens_only_what_has_something_shown_inside() {
        let n = |key: &str| Node::new(key.into(), key.into(), IconKind::Folder, Kind::Folder, None, None);
        let mut root = n("root");
        let mut pool = n("srv:1");
        let mut host = n("host:1:a");
        host.children.push(n("vm:1:a"));
        pool.children.push(host);
        pool.children.push(n("host:1:b")); // nothing on it: nothing to open
        let mut nets = n("folder:1:nets");
        nets.children.push(n("net:1:a"));
        nets.hidden = true; // not drawn: not opened either
        pool.children.push(nets);
        root.children.push(pool);
        assert_eq!(root.branches(), vec!["root", "srv:1", "host:1:a"]);
        assert!(n("root").branches().is_empty());
    }

    #[test]
    fn a_servers_own_storage_says_whose_it_is() {
        let host = |r: &str, name: &str| HostInfo { rref: r.into(), name: name.into(), ..Default::default() };
        let d = PoolData { hosts: vec![host("a", "tico"), host("b", "teco")], ..Default::default() };
        let sr = |host: Option<&str>| SrInfo { name: "Local storage".into(), shared: host.is_none(), host: host.map(String::from), ..Default::default() };
        assert_eq!(sr_owner_note(&d, &sr(Some("a"))), "(tico)");
        assert_eq!(sr_owner_note(&d, &sr(Some("b"))), "(teco)");
        // shared, or its server isn't in the pool any more
        assert_eq!(sr_owner_note(&d, &sr(None)), "");
        assert_eq!(sr_owner_note(&d, &sr(Some("gone"))), "");
    }

    #[test]
    fn generalize_commands_run_the_scripts_in_the_repository() {
        let (win, linux) = (generalize_command(true), generalize_command(false));
        let at = format!("/v{}/generalize/", env!("CARGO_PKG_VERSION"));
        assert!(win.ends_with(&format!("{}windows.ps1 | iex\"", at)), "{}", win);
        assert!(linux.contains(&format!("{}linux.sh;", at)) && linux.ends_with("| sudo bash"), "{}", linux);
        // the scripts are there, at those paths (copies of the app out there use them)
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("generalize");
        assert!(dir.join("windows.ps1").is_file() && dir.join("linux.sh").is_file());
        // one line each: a console takes them as they are
        assert!(!win.contains('\n') && !linux.contains('\n'));
    }

    #[test]
    fn long_commands_are_cut_in_the_middle() {
        assert_eq!(elide_middle("short", 20), "short");
        let cut = elide_middle("powershell -NoProfile -Command irm https://x/generalize/windows.ps1 | iex", 30);
        assert_eq!(cut.chars().count(), 30);
        assert!(cut.starts_with("powershell -") && cut.ends_with("windows.ps1 | iex") && cut.contains('…'), "{}", cut);
    }

    #[test]
    fn activities_opens_only_for_what_is_waited_for() {
        let ms = Duration::from_millis;
        // under way: not at once, but once it's run a moment
        assert_eq!(activities_wait(Some(ms(0)), false, false), Due::Wait(Some(WAITED)));
        assert_eq!(activities_wait(Some(ms(400)), false, false), Due::Wait(Some(WAITED - ms(400))));
        assert_eq!(activities_wait(Some(WAITED), false, false), Due::Open);
        assert_eq!(activities_wait(Some(ms(5000)), true, false), Due::Open);
        // a dialog in the way: once it's closed
        assert_eq!(activities_wait(Some(ms(5000)), false, true), Due::Wait(None));
        // over in a moment: never; a failure is shown, unless its message says it
        assert_eq!(activities_wait(None, false, false), Due::Drop);
        assert_eq!(activities_wait(None, true, false), Due::Open);
        assert_eq!(activities_wait(None, true, true), Due::Drop);
        assert_eq!(activities_wait(None, false, true), Due::Drop);
        // a VM's settings never open it; its disks can take a while
        assert!(VmChange::Description("Web".into()).is_setting());
        assert!(VmChange::Name("Web 2".into()).is_setting());
        assert!(VmChange::Resources { vcpus: 2, cores_per_socket: 1, memory: 1 << 30 }.is_setting());
        assert!(!VmChange::AddDisk { name: "Data".into(), size: 1 << 30, sr: "sr".into() }.is_setting());
        assert!(!VmChange::GrowDisk { vdi: "vdi".into(), size: 1 << 30 }.is_setting());
    }

    #[test]
    fn sleep_is_noticed_from_the_clocks() {
        let (t0, w0) = (Instant::now(), SystemTime::now());
        let s = Duration::from_secs;
        assert!(!slept((t0, w0), (t0 + s(15), w0 + s(15)))); // a normal tick
        assert!(!slept((t0, w0), (t0 + s(60), w0 + s(60)))); // a tick while the window can't be seen
        assert!(slept((t0, w0), (t0 + s(1), w0 + s(3600)))); // Linux, macOS: Instant stood still
        assert!(slept((t0, w0), (t0 + s(3600), w0 + s(3600)))); // Windows: both went on
        assert!(!slept((t0, w0), (t0 + s(15), w0))); // the clock was set back
    }

    #[test]
    fn copy_says_what_it_takes() {
        const GB: i64 = 1 << 30;
        let to = |instant: bool, thin: bool, free: i64| CopyStore { rref: "sr".into(), name: "Local storage".into(), instant, thin, free: free * GB, need: 64 * GB, written: 0 };
        // thin: only what's written goes, so a short store is only warned about
        assert!(to(false, true, 900).note().starts_with("Only what's been written"));
        assert!(to(false, true, 20).note().ends_with("enough only if less than that is written on them."));
        assert_eq!(to(false, true, 20).short(), None);
        // thick (LVM): the whole size, here or on other storage, and it has to fit
        assert!(to(false, false, 900).note().starts_with("Its disks take their whole size there, 64"));
        assert!(to(true, false, 900).note().contains("on LVM storage"));
        assert_eq!(to(true, false, 20).short().as_deref(), Some("Local storage has only 20 GB free; the copy's disks need 64 GB."));
        assert_eq!(to(true, true, 0).note(), CopyStore::INSTANT);
        assert_eq!(to(false, false, 900).label(), "Local storage  ·  thick, 900 GB free");
        // thin, and what's written known: that's what has to fit
        let known = |free: i64| CopyStore { written: 22 * GB, ..to(false, true, free) };
        assert_eq!(known(900).note(), "Only what's been written on its disks is copied there, and takes room: about 22 GB (64 GB in all).");
        assert_eq!(known(55).short(), None);
        assert_eq!(known(20).short().as_deref(), Some("Local storage has only 20 GB free; what's written on the copy's disks comes to about 22 GB."));
    }

    #[test]
    fn columns_sort_as_people_expect() {
        use std::cmp::Ordering::*;
        // numbers in words as numbers; addresses part by part
        assert_eq!(natural_order("vm 2", "vm 10"), Less);
        assert_eq!(natural_order("10.20.1.9", "10.20.1.10"), Less);
        assert_eq!(natural_order("vnet-casa", "vnet-citrix"), Less);
        assert_eq!(natural_order("disk 007", "disk 7"), Equal);
        // sizes as bytes, plain numbers as numbers, nothing as nothing
        let k = |t: &str| Cell::Text(t.into()).key();
        assert_eq!(key_order(&k("661 MB").unwrap(), &k("1.8 GB").unwrap()), Less);
        assert_eq!(key_order(&k("9000").unwrap(), &k("1500").unwrap()), Greater);
        assert_eq!(k("—"), None);
        assert_eq!(Cell::by_num(5.0, Cell::Custom(10.0)).key(), Some(SortKey::Num(5.0)));
        assert_eq!(Cell::Custom(10.0).key(), None);
    }

    #[test]
    fn unfinished_round_trip() {
        let list = vec![
            Unfinished { host: "10.0.0.5".into(), user: "root".into(), name: "Web 2".into(), before: vec![], lost: false },
            Unfinished { host: "home".into(), user: "root".into(), name: "Desk\tcopy".into(), before: vec!["OpaqueRef:a".into(), "OpaqueRef:b".into()], lost: false },
        ];
        let back = parse_unfinished(&unfinished_text(&list));
        assert_eq!(back.len(), 2);
        // read back as lost: the app was away meanwhile
        assert!(back.iter().all(|u| u.lost));
        assert_eq!((back[0].name.as_str(), back[0].before.len()), ("Web 2", 0));
        assert_eq!((back[1].name.as_str(), back[1].before.clone()), ("Desk copy", vec!["OpaqueRef:a".to_string(), "OpaqueRef:b".to_string()]));
    }
}
