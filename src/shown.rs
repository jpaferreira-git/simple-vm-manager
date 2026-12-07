// Whether the window can be seen, so the app does less while it can't (the battery lasts longer).
//
// The app draws only when something changes or a reading is due. While the window can't be seen
// (on a workspace that isn't on screen, under another window in full screen, minimized, or with the
// screen off), it also leaves out what's only there to be looked at: the charts' and the VM
// thumbnails' readings, the console's picture, the turning of busy marks. The pools are read once a
// minute instead of every 15 s, and what's put off is done right away once the window shows again.
// Jobs under way (uploads, updates, conversions) go on as before.
//
// Hyprland keeps drawing a window whose workspace isn't on screen, so drawing can't tell. There, the
// app follows Hyprland's own events (its socket2), which only come when something changes. Elsewhere,
// a minimized window counts, and so do frames that can't be drawn (gpu.rs): the screen off or locked.

use eframe::egui;
use egui::{emath::lerp, vec2, Color32, Pos2, Rect, Response, Sense, Shape, Stroke, Ui, Widget, WidgetInfo, WidgetType};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How often the app looks at the pools (and anything else that was due) while it can't be seen.
pub const HIDDEN_TICK: Duration = Duration::from_secs(60);

/// Hyprland says the window isn't on screen.
static OFF_SCREEN: AtomicBool = AtomicBool::new(false);
/// The window is minimized (where the system says so).
static MINIMIZED: AtomicBool = AtomicBool::new(false);

/// Whether the window can't be seen now.
pub fn hidden() -> bool {
    OFF_SCREEN.load(Ordering::Relaxed) || MINIMIZED.load(Ordering::Relaxed) || crate::gpu::cant_draw()
}

/// At each frame: what the system says of the window.
pub fn note_frame(ctx: &egui::Context) {
    MINIMIZED.store(ctx.input(|i| i.viewport().minimized == Some(true)), Ordering::Relaxed);
}

/// A frame after `d`, for something that's only looked at (a chart's next reading, a progress, a
/// time that changes): put off to `HIDDEN_TICK` while the window can't be seen.
#[track_caller]
pub fn repaint_after(ctx: &egui::Context, d: Duration) {
    ctx.request_repaint_after(if hidden() { d.max(HIDDEN_TICK) } else { d });
}

/// The next frame for something that moves (a busy mark turning): none while the window can't be
/// seen (it's drawn still, and moves again once seen).
#[track_caller]
pub fn animate(ctx: &egui::Context) {
    if !hidden() {
        ctx.request_repaint();
    }
}

/// egui's spinner, which turns only while the window can be seen (egui's own asks for every frame).
#[must_use = "put it in a ui with `ui.add(spinner)`"]
#[derive(Default)]
pub struct Spinner {
    size: Option<f32>,
    color: Option<Color32>,
}

impl Spinner {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn size(mut self, size: f32) -> Self {
        self.size = Some(size);
        self
    }

    #[inline]
    pub fn color(mut self, color: impl Into<Color32>) -> Self {
        self.color = Some(color.into());
        self
    }

    pub fn paint_at(&self, ui: &Ui, rect: Rect) {
        if !ui.is_rect_visible(rect) {
            return;
        }
        animate(ui.ctx());
        let color = self.color.unwrap_or_else(|| ui.visuals().strong_text_color());
        let radius = (rect.height() / 2.0) - 2.0;
        let n_points = 20;
        let time = ui.input(|i| i.time);
        let start_angle = time * std::f64::consts::TAU;
        let end_angle = start_angle + 240f64.to_radians() * time.sin();
        let points: Vec<Pos2> = (0..n_points)
            .map(|i| {
                let angle = lerp(start_angle..=end_angle, i as f64 / n_points as f64);
                let (sin, cos) = angle.sin_cos();
                rect.center() + radius * vec2(cos as f32, sin as f32)
            })
            .collect();
        ui.painter().add(Shape::line(points, Stroke::new(3.0_f32, color)));
    }
}

impl Widget for Spinner {
    fn ui(self, ui: &mut Ui) -> Response {
        let size = self.size.unwrap_or_else(|| ui.style().spacing.interact_size.y);
        let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
        response.widget_info(|| WidgetInfo::new(WidgetType::ProgressIndicator));
        self.paint_at(ui, rect);
        response
    }
}

/// Once the window is up: on Hyprland, follows whether it's on screen.
pub fn watch(ctx: &egui::Context) {
    #[cfg(unix)]
    hyprland::watch(ctx);
    #[cfg(not(unix))]
    let _ = ctx;
}

#[cfg(unix)]
mod hyprland {
    use super::OFF_SCREEN;
    use eframe::egui;
    use serde_json::Value;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    /// A burst of events (a workspace change sends several) is looked at once, when this long passes
    /// without another.
    const SETTLE: Duration = Duration::from_millis(100);
    /// Hyprland's events stopped (it restarted, say): tried again after this, so many times.
    const RETRY: Duration = Duration::from_secs(10);
    const RETRIES: u32 = 30;
    /// Events that never change what's on screen (titles change all the time).
    const IGNORED: [&str; 5] = ["windowtitle", "windowtitlev2", "activelayout", "submap", "screencast"];

    pub fn watch(ctx: &egui::Context) {
        let Some(dir) = socket_dir() else { return };
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new().name("window-shown".into()).spawn(move || follow(&dir, &ctx));
    }

    /// Hyprland's folder for this session's sockets (in the runtime folder; /tmp before 0.40).
    fn socket_dir() -> Option<PathBuf> {
        let sig = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(|r| PathBuf::from(r).join("hypr").join(&sig));
        runtime.into_iter().chain([PathBuf::from("/tmp/hypr").join(&sig)]).find(|d| d.join(".socket2.sock").exists())
    }

    fn follow(dir: &Path, ctx: &egui::Context) {
        for _ in 0..RETRIES {
            if let Ok(events) = UnixStream::connect(dir.join(".socket2.sock")) {
                look(dir, ctx);
                let mut r = BufReader::new(events);
                let mut line = String::new();
                loop {
                    line.clear();
                    match r.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    if IGNORED.contains(&line.split(">>").next().unwrap_or_default()) {
                        continue;
                    }
                    let _ = r.get_ref().set_read_timeout(Some(SETTLE));
                    loop {
                        line.clear();
                        if !matches!(r.read_line(&mut line), Ok(n) if n > 0) {
                            break;
                        }
                    }
                    let _ = r.get_ref().set_read_timeout(None);
                    look(dir, ctx);
                }
            }
            // (meanwhile it's taken as shown, as without Hyprland)
            set(false, ctx);
            std::thread::sleep(RETRY);
        }
    }

    /// Looks where the window is now (when Hyprland can't say, it's taken as shown).
    fn look(dir: &Path, ctx: &egui::Context) {
        let clients = ask(dir, "j/clients");
        let monitors = ask(dir, "j/monitors");
        let shown = match (clients, monitors) {
            (Some(c), Some(m)) => on_screen(&c, &m, std::process::id() as u64).unwrap_or(true),
            _ => true,
        };
        set(!shown, ctx);
    }

    fn set(off: bool, ctx: &egui::Context) {
        if OFF_SCREEN.swap(off, Ordering::Relaxed) != off {
            ctx.request_repaint(); // what was put off is done now, or the next frame knows to wait
        }
    }

    /// One of Hyprland's answers, as JSON.
    fn ask(dir: &Path, what: &str) -> Option<Value> {
        let mut s = UnixStream::connect(dir.join(".socket.sock")).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        s.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
        s.write_all(what.as_bytes()).ok()?;
        let mut text = String::new();
        s.read_to_string(&mut text).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Whether a window of the process `pid` is on screen, from Hyprland's clients and monitors
    /// (None when it has no window yet). One is on screen when its workspace is shown on a monitor
    /// that's lit (or it's the special workspace open over it, or the window is pinned), it isn't a
    /// group's hidden tab, and no other window covers its workspace: in full screen, or maximized
    /// over a tiled one.
    pub(super) fn on_screen(clients: &Value, monitors: &Value, pid: u64) -> Option<bool> {
        let clients = clients.as_array()?;
        let mine: Vec<&Value> = clients.iter().filter(|c| c["pid"].as_u64() == Some(pid) && c["mapped"].as_bool() != Some(false)).collect();
        if mine.is_empty() {
            return None;
        }
        let lit: Vec<&Value> = monitors.as_array()?.iter().filter(|m| m["disabled"].as_bool() != Some(true) && m["dpmsStatus"].as_bool() != Some(false)).collect();
        let shown_ws: Vec<i64> = lit.iter().flat_map(|m| [m["activeWorkspace"]["id"].as_i64(), m["specialWorkspace"]["id"].as_i64().filter(|&id| id != 0)]).flatten().collect();
        let mode = |c: &Value| c["fullscreen"].as_i64().unwrap_or(0);
        Some(mine.iter().any(|w| {
            if w["hidden"].as_bool() == Some(true) || lit.is_empty() {
                return false;
            }
            if w["pinned"].as_bool() == Some(true) {
                return true;
            }
            let ws = w["workspace"]["id"].as_i64();
            if !ws.map_or(false, |id| shown_ws.contains(&id)) {
                return false;
            }
            let floating = w["floating"].as_bool() == Some(true);
            let covered = mode(w) == 0
                && clients.iter().any(|c| {
                    c["pid"].as_u64() != Some(pid)
                        && c["workspace"]["id"].as_i64() == ws
                        && c["mapped"].as_bool() != Some(false)
                        && c["hidden"].as_bool() != Some(true)
                        && (mode(c) & 2 != 0 || (mode(c) & 1 != 0 && !floating))
                });
            !covered
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::hyprland::on_screen;
    use serde_json::json;

    fn monitors(active: i64, special: i64, lit: bool) -> serde_json::Value {
        json!([{ "name": "eDP-1", "disabled": false, "dpmsStatus": lit, "activeWorkspace": { "id": active }, "specialWorkspace": { "id": special } }])
    }

    fn window(pid: u64, ws: i64) -> serde_json::Value {
        json!({ "pid": pid, "mapped": true, "hidden": false, "pinned": false, "floating": false, "fullscreen": 0, "workspace": { "id": ws } })
    }

    #[test]
    fn on_screen_when_its_workspace_is_shown() {
        let clients = json!([window(7, 1), window(8, 2)]);
        assert_eq!(on_screen(&clients, &monitors(1, 0, true), 7), Some(true));
        assert_eq!(on_screen(&clients, &monitors(2, 0, true), 7), Some(false));
        // the special workspace open over another: the window on it is shown, and so is the one under it
        let clients = json!([window(7, -98), window(8, 2)]);
        assert_eq!(on_screen(&clients, &monitors(2, -98, true), 7), Some(true));
        assert_eq!(on_screen(&clients, &monitors(2, -98, true), 8), Some(true));
        assert_eq!(on_screen(&clients, &monitors(2, 0, true), 7), Some(false));
    }

    #[test]
    fn off_screen_with_the_screen_off_or_covered() {
        let mut other = window(8, 1);
        assert_eq!(on_screen(&json!([window(7, 1)]), &monitors(1, 0, false), 7), Some(false));
        other["fullscreen"] = json!(2);
        assert_eq!(on_screen(&json!([window(7, 1), other.clone()]), &monitors(1, 0, true), 7), Some(false));
        // maximized covers a tiled window, not a floating one
        other["fullscreen"] = json!(1);
        assert_eq!(on_screen(&json!([window(7, 1), other.clone()]), &monitors(1, 0, true), 7), Some(false));
        let mut floating = window(7, 1);
        floating["floating"] = json!(true);
        assert_eq!(on_screen(&json!([floating, other]), &monitors(1, 0, true), 7), Some(true));
        // a group's tab that isn't the one shown
        let mut tab = window(7, 1);
        tab["hidden"] = json!(true);
        assert_eq!(on_screen(&json!([tab]), &monitors(1, 0, true), 7), Some(false));
        // no window yet: Hyprland can't say
        assert_eq!(on_screen(&json!([window(8, 1)]), &monitors(1, 0, true), 7), None);
    }
}
