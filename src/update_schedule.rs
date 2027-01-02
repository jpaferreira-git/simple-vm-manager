//! A pool's update at a day and time of its own: chosen in the Updates dialog (pool_update.rs) and
//! kept in this app's settings folder. XenServer installs updates only when told to, so this app
//! tells it at that time: it must be open then, on a computer that's awake. What it installs is
//! what's waiting then, restarting servers and treating the VMs that can't move as was chosen.
//! One whose time passed without it (the app closed, the computer asleep, the pool not answering)
//! never starts hours late, in the middle of the day: it says so instead, to be scheduled again.

use crate::app::{field_label, tick};
use crate::model::*;
use crate::newvm::{combo, combo_style};
use crate::pool_update::Stuck;
use crate::theme::Pal;
use eframe::egui::{self, Ui};

/// How long after its time an update may still start (the app was just opened, the pool didn't
/// answer yet…).
pub const LATE: i64 = 30 * 60;
/// The days offered, today's included.
const DAYS: i64 = 60;
const DAY: i64 = 86_400;
const LABEL_WIDTH: f32 = 22.0;

/// An update to come: the server its pool is connected through, when (seconds since 1970), and
/// how, as an update started by hand (see `Plan`).
#[derive(Clone, PartialEq, Debug)]
pub struct Scheduled {
    pub host: String,
    pub at: i64,
    pub restart: bool,
    pub stuck: Stuck,
    /// This computer is kept from going to sleep till then.
    pub awake: bool,
    /// Why it didn't start, once its time has passed without it.
    pub missed: Option<String>,
}

impl Scheduled {
    pub fn is_for(&self, host: &str) -> bool {
        self.host.eq_ignore_ascii_case(host)
    }

    /// Whether it's to come, and within `secs`.
    pub fn within(&self, secs: i64, now: i64) -> bool {
        self.missed.is_none() && self.at - now <= secs
    }
}

/// As the settings folder keeps them, one per line: server, time, whether servers restart, what
/// becomes of the VMs that can't move, whether the computer is kept awake, why it was missed.
pub fn text(list: &[Scheduled]) -> String {
    let clean = |t: &str| t.replace(['\t', '\n', '\r'], " ");
    let yes = |b: bool| if b { "yes" } else { "no" };
    list.iter()
        .map(|x| {
            let stuck = match x.stuck {
                Stuck::Keep => "keep",
                Stuck::Carry => "carry",
                Stuck::ShutDown => "shut-down",
            };
            format!("{}\t{}\t{}\t{}\t{}\t{}\n", clean(&x.host), x.at, yes(x.restart), stuck, yes(x.awake), clean(x.missed.as_deref().unwrap_or_default()))
        })
        .collect()
}

/// (A line that isn't wholly understood is left out: an update never starts on a guess.)
pub fn parse(text: &str) -> Vec<Scheduled> {
    let yes = |t: &str| match t {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    };
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let [host, at, restart, stuck, awake, missed] = f[..] else { return None };
            let stuck = match stuck {
                "keep" => Stuck::Keep,
                "carry" => Stuck::Carry,
                "shut-down" => Stuck::ShutDown,
                _ => return None,
            };
            let missed = Some(missed.trim().to_string()).filter(|m| !m.is_empty());
            (!host.trim().is_empty()).then_some(())?;
            Some(Scheduled { host: host.trim().into(), at: at.parse().ok()?, restart: yes(restart)?, stuck, awake: yes(awake)?, missed })
        })
        .collect()
}

fn file() -> Option<std::path::PathBuf> {
    crate::app::config_dir().map(|d| d.join("update-schedules.txt"))
}

pub fn load() -> Vec<Scheduled> {
    file().and_then(|f| std::fs::read_to_string(f).ok()).map(|t| parse(&t)).unwrap_or_default()
}

/// Why they couldn't be kept, if so.
pub fn save(list: &[Scheduled]) -> Result<(), String> {
    let f = file().ok_or("this computer has no settings folder")?;
    if let Some(dir) = f.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&f, text(list)).map_err(|e| format!("{}: {}", f.display(), e))
}

/// What's to be done with an update whose time has come.
#[derive(Debug, PartialEq)]
pub enum Turn {
    /// It starts, once its pool is ready for it.
    Start,
    /// It's too late for it.
    Missed,
}

/// Whether an update whose time was `at` may still start `now`, first looked at `since` (when the
/// app was opened, say, or the computer woke up): it's then given as long again to get ready.
pub fn turn(at: i64, since: i64, now: i64) -> Turn {
    if since - at > LATE || now - since > LATE {
        Turn::Missed
    } else {
        Turn::Start
    }
}

/// A local day (days since 1970) and time of day, as a time.
fn from_local(day: i64, hour: u32, min: u32, offset: &dyn Fn(i64) -> i64) -> i64 {
    let local = day * DAY + hour as i64 * 3600 + min as i64 * 60;
    local - offset(local - offset(local))
}

/// A local day beside `today`: "Today, 28 Dec", "Tomorrow, 29 Dec", "Wed, 30 Dec".
fn day_words(day: i64, today: i64) -> String {
    let (_, m, d) = civil_from_days(day);
    let name = match day - today {
        0 => "Today",
        1 => "Tomorrow",
        // (1 Jan 1970 was a Thursday)
        _ => ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][day.rem_euclid(7) as usize],
    };
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{}, {} {}", name, d, MONTHS[(m - 1) as usize])
}

/// Where this computer's own clock isn't known (see `local_offset`), times are UTC, and say so.
fn zone() -> &'static str {
    if LOCAL_TIME {
        ""
    } else {
        " UTC"
    }
}

/// When an update is to come (or was): "tomorrow, 29 Dec at 03:00".
pub fn when(at: i64, now: i64) -> String {
    let (local, today) = (at + local_offset(at), (now + local_offset(now)).div_euclid(DAY));
    let day = day_words(local.div_euclid(DAY), today).replacen("Today", "today", 1).replacen("Tomorrow", "tomorrow", 1);
    format!("{} at {:02}:{:02}{}", day, local.rem_euclid(DAY) / 3600, local.rem_euclid(3600) / 60, zone())
}

/// How long till then: "in 2 days", "in 16 hours", "in 5 minutes".
fn how_long(secs: i64) -> String {
    let n = |n: i64, one: &str| format!("in {} {}{}", n, one, if n == 1 { "" } else { "s" });
    match secs {
        s if s < 90 => "in a minute".into(),
        s if s < 90 * 60 => n((s + 30) / 60, "minute"),
        s if s < 2 * DAY => n((s + 1800) / 3600, "hour"),
        s => n((s + DAY / 2) / DAY, "day"),
    }
}

/// The day and time being chosen in the Updates dialog.
pub struct Form {
    day: i64,
    hour: u32,
    min: u32,
    pub awake: bool,
    /// One of its lists was open as it was drawn.
    pub listing: bool,
}

impl Form {
    /// For a new one: the next 03:00, at least an hour away. For one to change, its own.
    pub fn new(was: Option<&Scheduled>, now: i64) -> Form {
        match was.filter(|x| x.missed.is_none() && x.at > now) {
            Some(x) => {
                let local = x.at + local_offset(x.at);
                Form { day: local.div_euclid(DAY), hour: (local.rem_euclid(DAY) / 3600) as u32, min: (local.rem_euclid(3600) / 60) as u32, awake: x.awake, listing: false }
            }
            None => {
                let today = (now + local_offset(now)).div_euclid(DAY);
                let day = if from_local(today, 3, 0, &local_offset) >= now + 3600 { today } else { today + 1 };
                Form { day, hour: 3, min: 0, awake: was.map_or(true, |x| x.awake), listing: false }
            }
        }
    }

    pub fn at(&self) -> i64 {
        from_local(self.day, self.hour, self.min, &local_offset)
    }

    /// Whether it's still to come.
    pub fn ahead(&self, now: i64) -> bool {
        self.at() > now
    }

    /// Its day and time, and how long till then.
    pub fn when_row(&mut self, ui: &mut Ui, pal: &Pal, now: i64) {
        let today = (now + local_offset(now)).div_euclid(DAY);
        self.listing = egui::Popup::is_any_open(ui.ctx());
        ui.horizontal(|ui| {
            field_label(ui, "On", LABEL_WIDTH);
            combo_style(ui, pal);
            combo("update-day", day_words(self.day, today), 150.0).show_ui(ui, |ui| {
                for day in today..today + DAYS {
                    ui.selectable_value(&mut self.day, day, day_words(day, today));
                }
            });
            ui.label("at");
            combo("update-hour", format!("{:02}", self.hour), 64.0).show_ui(ui, |ui| {
                for h in 0..24u32 {
                    ui.selectable_value(&mut self.hour, h, format!("{:02}", h));
                }
            });
            ui.label(":");
            combo("update-min", format!("{:02}", self.min), 64.0).show_ui(ui, |ui| {
                for m in (0..60u32).step_by(5) {
                    ui.selectable_value(&mut self.min, m, format!("{:02}", m));
                }
            });
            let (text, col) = if self.ahead(now) { (format!("{}{}", zone(), how_long(self.at() - now)), pal.ink_faint) } else { ("already past".to_string(), pal.red) };
            ui.label(egui::RichText::new(text.trim()).size(12.5).color(col));
        });
    }

    /// What it takes of this computer.
    pub fn computer(&mut self, ui: &mut Ui, pal: &Pal) {
        tick(ui, pal, &mut self.awake, "Keep this computer from going to sleep till then");
        ui.add(egui::Label::new(egui::RichText::new("This app starts the update: leave it open on this computer. It installs the updates waiting then.").size(12.5).color(pal.ink_soft)).wrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_as_they_were() {
        let list = vec![
            Scheduled { host: "192.168.1.2".into(), at: 1_798_524_000, restart: true, stuck: Stuck::ShutDown, awake: true, missed: None },
            Scheduled { host: "lab".into(), at: 5, restart: false, stuck: Stuck::Carry, awake: false, missed: Some("the app was closed".into()) },
        ];
        assert_eq!(parse(&text(&list)), list);
        // a line cut short, or with a word it doesn't know, never becomes an update
        assert_eq!(parse("192.168.1.2\t1798524000\tyes\nlab\tsoon\tyes\tkeep\tyes\t\nlab\t5\tyes\tstop\tyes\t\nlab\t5\tmaybe\tkeep\tyes\t\n\t5\tyes\tkeep\tyes\t\n"), vec![]);
    }

    #[test]
    fn never_hours_late() {
        let at = 1_000_000;
        assert_eq!(turn(at, at, at), Turn::Start);
        // the app opened (or the computer woke) twenty minutes after, then the pool took a while
        assert_eq!(turn(at, at + 20 * 60, at + 45 * 60), Turn::Start);
        assert_eq!(turn(at, at + 20 * 60, at + 51 * 60), Turn::Missed);
        // opened in the morning
        assert_eq!(turn(at, at + 5 * 3600, at + 5 * 3600), Turn::Missed);
    }

    #[test]
    fn local_times() {
        // 29 Dec 2026, 03:00 in São Paulo (UTC-3)
        let day = 1_798_502_400 / DAY;
        assert_eq!(civil_from_days(day), (2026, 12, 29));
        assert_eq!(from_local(day, 3, 0, &|_| -3 * 3600), 1_798_502_400 + 6 * 3600);
        // across a change of clocks: the offset is the one in force then
        let change = 1_798_502_400;
        let offset = |t: i64| if t < change { 3600 } else { 0 };
        assert_eq!(from_local(day, 3, 0, &offset), change + 3 * 3600);
        assert_eq!(from_local(day - 1, 3, 0, &offset), change - DAY + 2 * 3600);
    }

    #[test]
    fn days_in_words() {
        let day = 1_798_502_400 / DAY; // a Tuesday
        assert_eq!(day_words(day, day), "Today, 29 Dec");
        assert_eq!(day_words(day, day - 1), "Tomorrow, 29 Dec");
        assert_eq!(day_words(day, day - 2), "Tue, 29 Dec");
        assert_eq!(how_long(30), "in a minute");
        assert_eq!(how_long(16 * 3600 + 60), "in 16 hours");
        assert_eq!(how_long(3 * DAY + 5), "in 3 days");
    }

    #[test]
    fn the_next_night() {
        let now = 1_798_524_000;
        let f = Form::new(None, now);
        assert!(f.at() >= now + 3600 && f.at() <= now + DAY + 3 * 3600, "{}", f.at() - now);
        // one to change shows its own; one missed, the next night's
        let mut x = Scheduled { host: "lab".into(), at: now + 3 * DAY + 900, restart: true, stuck: Stuck::Keep, awake: false, missed: None };
        assert_eq!(Form::new(Some(&x), now).at(), x.at);
        x.at = now - DAY;
        x.missed = Some("the app was closed".into());
        assert_eq!(Form::new(Some(&x), now).at(), f.at());
        assert!(!Form::new(Some(&x), now).awake);
    }
}
