//! What opens from a button or a right click: menus, and lists and popovers under their anchor.
//! All of them are egui's popups, of which one at a time is open; here they open where, and close
//! when, this app has them do it: with no room there, moved just enough to fit in the window (not
//! to another side of what they open from, as egui does on its own).

use eframe::egui::{self, Button, Id, Popup, PopupCloseBehavior, RectAlign, Response, SetOpenCommand, Ui, UiKind};

/// A menu that drops from `button`, a little under it with its frame's edge in line with the
/// button's text, and stays open till something in it closes it (`close`) or a click elsewhere
/// does. The button, and what `add` gave back while it's open. `id`: what it's known by, to open
/// or close it from elsewhere (`Popup::open_id`).
pub fn menu<R>(ui: &mut Ui, id: Option<Id>, button: Button, add: impl FnOnce(&mut Ui) -> R) -> (Response, Option<R>) {
    let resp = ui.add(button);
    let style = ui.ctx().style();
    let mut at = resp.rect;
    at.min.x -= egui::Frame::menu(&style).total_margin().left;
    let shown = Popup::menu(&resp)
        .id(id.unwrap_or_else(|| Popup::default_response_id(&resp)))
        .anchor(at)
        .gap(style.spacing.menu_spacing)
        .width(style.spacing.menu_width)
        .align_alternatives(&[])
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(add);
    (resp, shown.map(|r| r.inner))
}

/// A right click's menu on `resp`, open till something in it closes it (`close`) or a click
/// elsewhere does.
pub fn context(resp: &Response, add: impl FnOnce(&mut Ui)) {
    let width = resp.ctx.style().spacing.menu_width;
    Popup::context_menu(resp).width(width).close_behavior(PopupCloseBehavior::CloseOnClickOutside).show(add);
}

/// Closes the menu `ui` is in (from a submenu: all of it).
pub fn close(ui: &Ui) {
    ui.close_kind(UiKind::Menu);
}

/// A list under `anchor`, as wide as it at least: `clicked` opens it (or closes it), and so does
/// any click while it's open.
pub fn list(id: Id, clicked: bool, anchor: &Response, add: impl FnOnce(&mut Ui)) {
    drop_from(id, clicked, anchor, RectAlign::BOTTOM_START, PopupCloseBehavior::CloseOnClick, add);
}

/// A popover on `anchor`'s side, as wide as it at least: `clicked` opens it (or closes it), a
/// click elsewhere closes it.
pub fn popover(id: Id, clicked: bool, anchor: &Response, side: RectAlign, add: impl FnOnce(&mut Ui)) {
    drop_from(id, clicked, anchor, side, PopupCloseBehavior::CloseOnClickOutside, add);
}

fn drop_from(id: Id, clicked: bool, anchor: &Response, side: RectAlign, close: PopupCloseBehavior, add: impl FnOnce(&mut Ui)) {
    Popup::from_response(anchor)
        .id(id)
        .anchor(anchor.rect) // (some are changed after the fact: see `overview::popover`)
        .open_memory(clicked.then_some(SetOpenCommand::Toggle))
        .align(side)
        .align_alternatives(&[])
        .layout(egui::Layout::top_down_justified(egui::Align::LEFT))
        .width(anchor.rect.width())
        .close_behavior(close)
        .show(|ui| {
            ui.set_min_width(ui.available_width());
            add(ui);
        });
}
