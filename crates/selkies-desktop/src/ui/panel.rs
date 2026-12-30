//! The bar: start button, quick launch buttons, taskbar, system tray slot,
//! pager, notifications bell, volume, clock and the show desktop button.  The
//! tray slot holds the D-Bus tray items' buttons, which the shell draws, and
//! to their right the strip the XEmbed icons dock into.  The
//! start button, quick launch and taskbar sit at the left, or in the middle of
//! the bar when the layout is centered; the tray, a separator, the pager, the
//! bell, volume, clock and show desktop button stay at the right.  The bell is
//! there while the shell serves notifications.
//!
//! The pager is one square per virtual desktop, shown when the window manager
//! reports more than one; the taskbar lists the windows of the current
//! desktop, every window when `tasks_all_desktops` is set.  A taskbar button
//! always carries its window's index into the desktop's window list, so
//! filtering changes which buttons exist, never what an index means.

use crate::config::BatteryDisplay;
use crate::describe::{self, Element};
use crate::desktop::{Desktop, Hover, PanelTarget, Popup};
use crate::event::{Button, WindowAction};
use crate::geom::Rect;
use crate::i18n::{tr, trf};
use crate::render::{Align, Canvas};
use crate::ui;

/// Space between bar items.
const GAP: i32 = 4;
/// Widest a taskbar button grows.
const TASK_MAX_WIDTH: i32 = 200;
/// Narrowest a taskbar button shrinks.
const TASK_MIN_WIDTH: i32 = 40;
/// Width of the volume button.
const VOLUME_WIDTH: i32 = 32;
/// Width of the battery button.
const BATTERY_WIDTH: i32 = 36;
/// Width of the notifications bell.
const BELL_WIDTH: i32 = 32;
/// Space between pager squares.
const PAGER_PILL_GAP: i32 = 4;

/// Side of a pager square for a bar height: well inside the bar, so the squares read as
/// marks beside the taskbar's buttons rather than as buttons of their own.
fn pager_side(bar_h: i32) -> i32 {
    (bar_h - 16).clamp(14, 28)
}
/// Width of the window outline on the show desktop button for a button
/// height: two fifths of it, within the range that reads well.
fn show_desktop_glyph_width(height: i32) -> i32 {
    (height * 2 / 5).clamp(14, 20)
}

/// Side of the start button's icon for a button height.
fn start_icon_size(height: i32) -> i32 {
    (height * 22 / 26).clamp(16, 48)
}

/// Space between the start button's icon and its label.
const LABEL_GAP: i32 = 6;

/// Width of the start button: room for its icon, and for its label when it
/// has one.
fn start_width(d: &mut Desktop, height: i32) -> i32 {
    let base = ui::START_WIDTH.max(start_icon_size(height) + 10);
    match d.config.start_label.clone() {
        Some(label) => {
            base + LABEL_GAP + ui::text_width(&mut d.fonts, &label, ui::FONT_SIZE, true, d.panel.scale)
        }
        None => base,
    }
}

/// Where everything on the bar is.
pub struct Layout {
    /// The bar.
    pub bar: Rect,
    /// The start button.
    pub start: Rect,
    /// Each quick launch button with its application index.
    pub launchers: Vec<(usize, Rect)>,
    /// The pager's pills, one per virtual desktop; empty when it is not shown.
    pub pager: Vec<Rect>,
    /// Each taskbar button with its window index.
    pub tasks: Vec<(usize, Rect)>,
    /// Each D-Bus tray item's button with its position among the items.
    pub status: Vec<(usize, Rect)>,
    /// The volume button, when shown.
    pub volume: Option<Rect>,
    /// The battery status button, when shown.
    pub battery: Option<Rect>,
    /// The notifications bell, when the shell serves notifications.
    pub notifications: Option<Rect>,
    /// The clock, when shown.
    pub clock: Option<Rect>,
    /// The show desktop button, when shown.
    pub show_desktop: Option<Rect>,
}

impl Layout {
    /// The rectangle of a hover target on the bar, for tooltips.
    ///
    /// # Arguments
    /// * `hover` - The hover target.
    pub fn rect_of(&self, hover: Hover) -> Option<Rect> {
        match hover {
            Hover::Start => Some(self.start),
            Hover::Launcher(i) => self.launchers.get(i).map(|(_, r)| *r),
            Hover::Pager(i) => self.pager.get(i).copied(),
            Hover::Task(i) => self.tasks.iter().find(|(t, _)| *t == i).map(|(_, r)| *r),
            Hover::StatusItem(i) => self.status.iter().find(|(s, _)| *s == i).map(|(_, r)| *r),
            Hover::Volume => self.volume,
            Hover::Battery => self.battery,
            Hover::Bell => self.notifications,
            Hover::Clock => self.clock,
            Hover::ShowDesktop => self.show_desktop,
            _ => None,
        }
    }
}

/// How many pills the pager shows: one per desktop, none when there is
/// only one or the setting hides it.
///
/// # Arguments
/// * `desktops` - The desktops the window manager reports.
/// * `show_pager` - The `show_pager` setting.
pub fn pager_count(desktops: u32, show_pager: bool) -> usize {
    if show_pager && desktops > 1 {
        desktops as usize
    } else {
        0
    }
}

/// Width the pager takes on the bar, its trailing gap included; zero
/// without squares.
fn pager_width(count: usize, bar_h: i32) -> i32 {
    if count == 0 {
        return 0;
    }
    count as i32 * (pager_side(bar_h) + PAGER_PILL_GAP) - PAGER_PILL_GAP + GAP
}

/// The pager's squares from a left edge, centered in the bar's height.
///
/// # Arguments
/// * `x` - Left edge of the first pill.
/// * `bar` - The bar.
/// * `count` - Number of pills.
pub fn pager_pills(x: i32, bar: Rect, count: usize) -> Vec<Rect> {
    let side = pager_side(bar.h);
    (0..count as i32)
        .map(|i| {
            Rect::new(
                x + i * (side + PAGER_PILL_GAP),
                bar.y + (bar.h - side) / 2,
                side,
                side,
            )
        })
        .collect()
}

/// The indices of the windows the taskbar lists, in window list order.
///
/// # Arguments
/// * `hidden` - For each window, whether it is on another desktop.
/// * `all_desktops` - The `tasks_all_desktops` setting.
pub fn listed_tasks(hidden: &[bool], all_desktops: bool) -> Vec<usize> {
    hidden
        .iter()
        .enumerate()
        .filter(|(_, h)| all_desktops || !**h)
        .map(|(i, _)| i)
        .collect()
}

/// Computes the bar layout for the current state.
///
/// # Arguments
/// * `d` - The desktop.
pub fn layout(d: &mut Desktop) -> Layout {
    let bar = d.bar_rect();
    let start_width = start_width(d, bar.h - 6);
    let launcher_ids: Vec<usize> = d
        .config
        .launchers
        .iter()
        .filter_map(|id| d.apps.find(id))
        .collect();
    let launchers_width = launcher_ids.len() as i32 * (bar.h - 6 + GAP);
    let pager_count = pager_count(d.desktops, d.config.show_pager);
    let pager_width = pager_width(pager_count, bar.h);
    let hidden: Vec<bool> = d.toplevels.iter().map(|t| t.state.hidden).collect();
    let listed: Vec<usize> = listed_tasks(&hidden, d.config.tasks_all_desktops)
        .into_iter()
        .filter(|&index| d.task_on_bar(index))
        .collect();
    let mut right = bar.right() - GAP;
    let show_desktop = if d.config.show_desktop_button {
        let width = show_desktop_glyph_width(bar.h - 6) + 8;
        right -= width;
        let r = Rect::new(right, bar.y + 3, width, bar.h - 6);
        right -= GAP;
        Some(r)
    } else {
        None
    };
    let clock = if d.config.show_clock && !d.clock.is_empty() {
        let width = ui::text_width(&mut d.fonts, &d.clock, ui::FONT_SIZE, false, d.panel.scale) + 18;
        right -= width;
        let r = Rect::new(right, bar.y + 3, width, bar.h - 6);
        right -= GAP;
        Some(r)
    } else {
        None
    };
    let battery = if d.config.show_battery
        && let Some(info) = d.battery
    {
        let width = match d.config.battery_display {
            BatteryDisplay::Icon => BATTERY_WIDTH,
            BatteryDisplay::Percent => {
                let pct = format!("{}%", info.percent);
                let text_w = ui::text_width(&mut d.fonts, &pct, ui::FONT_SIZE, false, d.panel.scale);
                let has_badge = matches!(
                    info.status,
                    crate::battery::BatteryStatus::Charging | crate::battery::BatteryStatus::PluggedIn
                );
                text_w + 16 + if has_badge { 10 } else { 0 }
            }
            BatteryDisplay::Both => {
                let pct = format!("{}%", info.percent);
                let text_w = ui::text_width(&mut d.fonts, &pct, ui::FONT_SIZE, false, d.panel.scale);
                BATTERY_WIDTH + text_w + 6
            }
        };
        right -= width;
        let r = Rect::new(right, bar.y + 3, width, bar.h - 6);
        right -= GAP;
        Some(r)
    } else {
        None
    };
    let volume = if d.config.show_volume && d.volume.is_some() {
        right -= VOLUME_WIDTH;
        let r = Rect::new(right, bar.y + 3, VOLUME_WIDTH, bar.h - 6);
        right -= GAP;
        Some(r)
    } else {
        None
    };
    let notifications = if d.notifications_served {
        right -= BELL_WIDTH;
        let r = Rect::new(right, bar.y + 3, BELL_WIDTH, bar.h - 6);
        right -= GAP;
        Some(r)
    } else {
        None
    };
    // The pager sits between the tray and the bell, a separator at its left, so the status
    // items read tray, desktops, notifications, volume, battery, and clock.
    let pager = if pager_count > 0 {
        right -= pager_width - GAP;
        let pills = pager_pills(right, bar, pager_count);
        right -= GAP;
        pills
    } else {
        Vec::new()
    };
    let tray_shown = d.config.show_tray && d.is_primary_bar();
    let tray = if tray_shown && d.tray_icons > 0 && !d.primary_bar_covered() {
        let size = d.panel_icon_size() + 4;
        let width = d.tray_icons as i32 * (size + GAP) + GAP;
        right -= width;
        let r = Rect::new(right, bar.y + 3, width, bar.h - 6);
        right -= GAP;
        Some(r)
    } else {
        None
    };
    let mut status = Vec::new();
    if tray_shown {
        let size = d.panel_icon_size() + 4;
        for index in (0..d.status_items.len()).rev() {
            right -= size;
            status.push((index, Rect::new(right, bar.y + 3, size, bar.h - 6)));
            right -= GAP;
        }
        status.reverse();
    }
    let left_edge = bar.x + GAP;
    let fixed_width = start_width + GAP + launchers_width + GAP;
    let available = (right - GAP - (left_edge + fixed_width)).max(0);
    let count = listed.len() as i32;
    let task_width = if count > 0 {
        ((available - (count - 1) * GAP) / count).clamp(TASK_MIN_WIDTH, TASK_MAX_WIDTH)
    } else {
        0
    };
    let shown = if count > 0 {
        (((available + GAP) / (task_width + GAP)).max(0) as usize).min(listed.len())
    } else {
        0
    };
    let group_width = fixed_width + shown as i32 * (task_width + GAP);
    let x0 = if d.config.panel_centered {
        (bar.x + (bar.w - group_width) / 2).clamp(left_edge, (right - GAP - group_width).max(left_edge))
    } else {
        left_edge
    };
    let start = Rect::new(x0, bar.y + 3, start_width, bar.h - 6);
    let mut launchers = Vec::new();
    let mut x = start.right() + GAP;
    for index in launcher_ids {
        launchers.push((index, Rect::new(x, bar.y + 3, bar.h - 6, bar.h - 6)));
        x += bar.h - 6 + GAP;
    }
    let mut tasks = Vec::new();
    x += GAP;
    for index in listed.into_iter().take(shown) {
        tasks.push((index, Rect::new(x, bar.y + 3, task_width, bar.h - 6)));
        x += task_width + GAP;
    }
    if d.tray_slot != tray {
        d.tray_slot = tray;
        d.tray_moved = true;
    }
    Layout {
        bar,
        start,
        launchers,
        pager,
        tasks,
        status,
        volume,
        battery,
        notifications,
        clock,
        show_desktop,
    }
}

/// What the pointer is over on the bar.
///
/// # Arguments
/// * `d` - The desktop.
/// * `x` - Pointer X.
/// * `y` - Pointer Y.
pub fn hit(d: &mut Desktop, x: f64, y: f64) -> Hover {
    let layout = layout(d);
    if !layout.bar.contains(x, y) {
        return Hover::None;
    }
    if layout.start.contains(x, y) {
        return Hover::Start;
    }
    for (position, (_, rect)) in layout.launchers.iter().enumerate() {
        if rect.contains(x, y) {
            return Hover::Launcher(position);
        }
    }
    for (index, rect) in layout.pager.iter().enumerate() {
        if rect.contains(x, y) {
            return Hover::Pager(index);
        }
    }
    for (index, rect) in &layout.tasks {
        if rect.contains(x, y) {
            return Hover::Task(*index);
        }
    }
    if let Some((index, _)) = layout.status.iter().find(|(_, r)| r.contains(x, y)) {
        return Hover::StatusItem(*index);
    }
    if layout.volume.is_some_and(|r| r.contains(x, y)) {
        return Hover::Volume;
    }
    if layout.battery.is_some_and(|r| r.contains(x, y)) {
        return Hover::Battery;
    }
    if layout.notifications.is_some_and(|r| r.contains(x, y)) {
        return Hover::Bell;
    }
    if layout.clock.is_some_and(|r| r.contains(x, y)) {
        return Hover::Clock;
    }
    if layout.show_desktop.is_some_and(|r| r.contains(x, y)) {
        return Hover::ShowDesktop;
    }
    Hover::None
}

/// The bar's controls, as [`crate::describe`] reports them: the start button, the quick
/// launch buttons, the pager, a button for each window, the tray items, the volume, the
/// notifications bell, the clock, and the show desktop button.
pub fn describe(d: &mut Desktop) -> Element {
    let layout = layout(d);
    let mut children = Vec::new();
    let mut start = describe::node("button", tr("Start menu"), layout.start);
    start.states.expandable = true;
    start.states.expanded = d.popup == Popup::Menu && d.popup_on_current_bar();
    children.push(start);
    for (index, rect) in &layout.launchers {
        if let Some(entry) = d.apps.entries.get(*index) {
            let mut launch = describe::node("button", entry.name.clone(), *rect);
            launch.text = Some(tr("Launch").to_string());
            children.push(launch);
        }
    }
    for (index, rect) in layout.pager.iter().enumerate() {
        let mut pill = describe::node(
            "page tab",
            trf("Desktop {n}", &[("n", &(index + 1).to_string())]),
            *rect,
        );
        pill.states.selected = index as u32 == d.current_desktop;
        children.push(pill);
    }
    for (index, rect) in &layout.tasks {
        if let Some(toplevel) = d.toplevels.get(*index) {
            let mut task = describe::node("toggle button", toplevel.label(), *rect);
            task.states.pressed = toplevel.state.active && !toplevel.state.minimized;
            children.push(task);
        }
    }
    for (index, rect) in &layout.status {
        if let Some(item) = d.status_items.get(*index) {
            let name = if item.title.is_empty() {
                &item.tooltip
            } else {
                &item.title
            };
            children.push(describe::node("button", name.clone(), *rect));
        }
    }
    if let Some(rect) = layout.volume {
        let mut volume = describe::node("button", tr("Volume"), rect);
        volume.text = d.volume.map(|v| {
            if v.muted {
                tr("Muted").to_string()
            } else {
                format!("{}%", v.percent)
            }
        });
        children.push(volume);
    }
    if let Some(rect) = layout.battery {
        let mut battery = describe::node("button", tr("Battery"), rect);
        battery.text = d.battery.map(crate::battery::BatteryInfo::summary);
        children.push(battery);
    }
    if let Some(rect) = layout.notifications {
        children.push(describe::node("button", tr("Notifications"), rect));
    }
    if let Some(rect) = layout.clock {
        let mut clock = describe::node("button", tr("Clock"), rect);
        clock.text = Some(d.clock.clone());
        children.push(clock);
    }
    if let Some(rect) = layout.show_desktop {
        children.push(describe::node("button", tr("Show desktop"), rect));
    }
    describe::holding("panel", "", layout.bar, children)
}

/// Handles a button press on the bar.
///
/// # Arguments
/// * `d` - The desktop.
/// * `x` - Pointer X.
/// * `y` - Pointer Y.
/// * `button` - The button.
/// * `time` - Event time in milliseconds.
pub fn click(d: &mut Desktop, x: f64, y: f64, button: Button, _time: u32) {
    match hit(d, x, y) {
        Hover::Start => match button {
            Button::Left => d.toggle_menu(),
            Button::Right => d.open_popup(Popup::PanelMenu(x as i32, PanelTarget::Start)),
            Button::Middle => {}
        },
        Hover::Launcher(position) => match button {
            Button::Left => {
                if let Some(index) = layout(d).launchers.get(position).map(|(i, _)| *i) {
                    d.launch_app(index);
                }
            }
            Button::Right => d.open_popup(Popup::PanelMenu(x as i32, PanelTarget::Launcher(position))),
            Button::Middle => {}
        },
        Hover::Pager(index) => match button {
            Button::Left => d.switch_desktop(index as u32),
            Button::Right => d.open_popup(Popup::PanelMenu(x as i32, PanelTarget::Pager)),
            Button::Middle => {}
        },
        Hover::Task(index) => match button {
            Button::Left => d.task_click(index),
            Button::Middle => d.window_action(index, WindowAction::Close),
            Button::Right => d.open_popup(Popup::TaskMenu(index)),
        },
        Hover::StatusItem(index) => ui::tray_menu::click_item(d, index, button),
        Hover::Volume => match button {
            Button::Left => d.open_popup(Popup::Volume),
            Button::Middle => d.toggle_mute(),
            Button::Right => d.open_popup(Popup::PanelMenu(x as i32, PanelTarget::Volume)),
        },
        Hover::Battery => {
            if button == Button::Right {
                d.open_popup(Popup::PanelMenu(x as i32, PanelTarget::Battery));
            }
        }
        Hover::Bell => match button {
            Button::Left => d.open_popup(Popup::Notifications),
            Button::Right => d.open_popup(Popup::PanelMenu(x as i32, PanelTarget::Notifications)),
            Button::Middle => {}
        },
        Hover::Clock => match button {
            Button::Left => d.open_popup(Popup::Calendar),
            Button::Right => d.open_popup(Popup::PanelMenu(x as i32, PanelTarget::Clock)),
            Button::Middle => {}
        },
        Hover::ShowDesktop => match button {
            Button::Left => d.show_desktop(),
            Button::Right => d.open_popup(Popup::PanelMenu(x as i32, PanelTarget::ShowDesktop)),
            Button::Middle => {}
        },
        _ => {
            if button == Button::Right && d.bar_rect().contains(x, y) {
                let target = if d.tray_slot.is_some_and(|slot| slot.contains(x, y)) {
                    PanelTarget::Tray
                } else {
                    PanelTarget::Bar
                };
                d.open_popup(Popup::PanelMenu(x as i32, target));
            }
        }
    }
    d.redraw_panel();
}

/// Handles wheel scrolling on the bar: the volume over its button, the
/// desktops over the pager, and cycling through the windows over the
/// taskbar.
///
/// # Arguments
/// * `d` - The desktop.
/// * `x` - Pointer X.
/// * `y` - Pointer Y.
/// * `delta` - Scroll amount, positive downwards.
pub fn scroll(d: &mut Desktop, x: f64, y: f64, delta: f64) {
    match hit(d, x, y) {
        Hover::Volume => d.adjust_volume(if delta < 0.0 { 5 } else { -5 }),
        Hover::StatusItem(index) => ui::tray_menu::scroll_item(d, index, delta),
        Hover::Pager(_) => cycle_desktops(d, delta > 0.0),
        Hover::Task(_) => cycle_windows(d, delta > 0.0),
        _ => {
            let layout = layout(d);
            let pager_area = match (layout.pager.first(), layout.pager.last()) {
                (Some(first), Some(last)) => Some(first.union(last)),
                _ => None,
            };
            if pager_area.is_some_and(|area| area.contains(x, y)) {
                cycle_desktops(d, delta > 0.0);
                return;
            }
            let tasks_area = match (layout.tasks.first(), layout.tasks.last()) {
                (Some((_, first)), Some((_, last))) => first.union(last),
                _ => return,
            };
            if tasks_area.contains(x, y) {
                cycle_windows(d, delta > 0.0);
            }
        }
    }
}

/// The desktop after or before an index, wrapping around.
///
/// # Arguments
/// * `current` - The current desktop.
/// * `count` - How many there are.
/// * `forward` - Whether to step to the next one.
pub fn next_desktop(current: u32, count: u32, forward: bool) -> u32 {
    let count = count.max(1);
    if forward {
        (current + 1) % count
    } else {
        (current + count - 1) % count
    }
}

/// Switches to the desktop after or before the current one.
fn cycle_desktops(d: &mut Desktop, forward: bool) {
    let next = next_desktop(d.current_desktop, d.desktops, forward);
    d.switch_desktop(next);
}

/// Activates the listed window after or before the active one.
fn cycle_windows(d: &mut Desktop, forward: bool) {
    let listed: Vec<usize> = (0..d.toplevels.len()).filter(|i| d.task_listed(*i)).collect();
    let count = listed.len();
    if count == 0 {
        return;
    }
    let current = listed.iter().position(|i| d.toplevels[*i].state.active);
    let next = listed[match current {
        Some(i) if forward => (i + 1) % count,
        Some(i) => (i + count - 1) % count,
        None => 0,
    }];
    if d.toplevels[next].state.minimized {
        d.window_action(next, WindowAction::Unminimize);
    }
    d.window_action(next, WindowAction::Activate);
}

/// Draws the bar.
///
/// # Arguments
/// * `d` - The desktop.
/// * `canvas` - The panel canvas.
pub fn draw(d: &mut Desktop, canvas: &mut Canvas<'_>) {
    let layout = layout(d);
    let bg = ui::panel_bg(d.panel_opacity());
    let (shape, radius) = d.bar_shape();
    ui::fill_surface(canvas, shape, radius, bg);
    let surface = Rect::new(0, 0, d.panel.width, d.panel.height);
    if (shape.y >= 0 && shape.bottom() <= surface.bottom()) || radius > 0.0 {
        canvas.stroke_rounded(shape, radius, 1.0, ui::separator());
    } else {
        let edge_y = if d.panel_top() {
            shape.bottom() - 1
        } else {
            shape.y
        };
        canvas.fill_rect(Rect::new(shape.x, edge_y, shape.w, 1), ui::separator());
    }

    let start_bg = if d.popup == Popup::Menu {
        Some(ui::active_bg())
    } else if d.hover == Hover::Start {
        Some(ui::hover_bg())
    } else {
        None
    };
    if let Some(bg) = start_bg {
        canvas.fill_rounded(layout.start, 5.0, bg);
    }
    let size = start_icon_size(layout.start.h);
    let icon_width = ui::START_WIDTH.max(size + 10);
    let icon_slot = Rect::new(layout.start.x, layout.start.y, icon_width, layout.start.h);
    if let Some(icon) = d.start_icon(size) {
        let icon_rect = Rect::new(
            icon_slot.x + (icon_slot.w - size) / 2,
            icon_slot.y + (icon_slot.h - size) / 2,
            size,
            size,
        );
        canvas.draw_image_fit(&icon, icon_rect);
    } else {
        ui::label(
            canvas,
            &mut d.fonts,
            "⋮⋮⋮",
            icon_slot,
            15.0,
            true,
            Align::Center,
            ui::text(),
        );
    }
    if let Some(label) = d.config.start_label.clone() {
        let text_rect = Rect::new(
            icon_slot.right() - 2,
            layout.start.y,
            layout.start.right() - icon_slot.right(),
            layout.start.h,
        );
        ui::label(
            canvas,
            &mut d.fonts,
            &label,
            text_rect,
            ui::FONT_SIZE,
            true,
            Align::Left,
            ui::text(),
        );
    }

    for (position, (index, rect)) in layout.launchers.iter().copied().enumerate() {
        if d.hover == Hover::Launcher(position) {
            canvas.fill_rounded(rect, 5.0, ui::hover_bg());
        }
        let size = d.panel_icon_size() + 2;
        let icon_rect = Rect::new(
            rect.x + (rect.w - size) / 2,
            rect.y + (rect.h - size) / 2,
            size,
            size,
        );
        if let Some(icon) = d.app_icon_sized(index, size) {
            canvas.draw_image_fit(&icon, icon_rect);
        } else {
            canvas.fill_rounded(icon_rect.inflate(-3), 3.0, ui::field_bg());
        }
    }
    for (index, rect) in layout.pager.iter().copied().enumerate() {
        let current = index as u32 == d.current_desktop;
        let bg = if current {
            ui::accent()
        } else if d.hover == Hover::Pager(index) {
            ui::hover_bg()
        } else {
            ui::field_bg()
        };
        canvas.fill_rounded(rect, 4.0, bg);
    }
    if let Some(first) = layout.pager.first() {
        canvas.fill_rect(
            Rect::new(first.x - GAP, first.y + 4, 1, first.h - 8),
            ui::separator(),
        );
    }

    for (index, rect) in layout.tasks.iter().copied() {
        let (active, minimized) = {
            let t = &d.toplevels[index];
            (t.state.active && !t.state.minimized, t.state.minimized)
        };
        let hovered = d.hover == Hover::Task(index) || d.popup == Popup::TaskMenu(index);
        let bg = if active {
            ui::active_bg()
        } else if hovered {
            ui::hover_bg()
        } else {
            ui::field_bg()
        };
        canvas.fill_rounded(rect, 5.0, bg);
        if active {
            canvas.fill_rounded(
                Rect::new(rect.x + 6, rect.bottom() - 4, rect.w - 12, 3),
                1.5,
                ui::accent(),
            );
        }
        let mut text_x = rect.x + 7;
        let icon_size = d.panel_icon_size();
        if rect.w >= icon_size + 14 {
            let icon_rect = Rect::new(text_x, rect.y + (rect.h - icon_size) / 2, icon_size, icon_size);
            if let Some(icon) = d.toplevel_icon(index) {
                canvas.draw_image_fit(&icon, icon_rect);
            } else {
                draw_window_glyph(canvas, icon_rect);
            }
            text_x += icon_size + 7;
        }
        let text_rect = Rect::new(text_x, rect.y, rect.right() - text_x - 7, rect.h);
        if text_rect.w > 12 {
            let color = if minimized { ui::text_dim() } else { ui::text() };
            let label = d.toplevels[index].label().to_string();
            ui::label(
                canvas,
                &mut d.fonts,
                &label,
                text_rect,
                ui::FONT_SIZE,
                false,
                Align::Left,
                color,
            );
        }
    }

    for (index, rect) in layout.status.iter().copied() {
        let open = d.popup == Popup::TrayMenu
            && d.tray_menu.as_ref().map(|m| &m.key) == d.status_items.get(index).map(|i| &i.key);
        if open {
            canvas.fill_rounded(rect, 5.0, ui::active_bg());
        } else if d.hover == Hover::StatusItem(index) {
            canvas.fill_rounded(rect, 5.0, ui::hover_bg());
        }
        let size = d.panel_icon_size();
        let icon_rect = Rect::new(
            rect.x + (rect.w - size) / 2,
            rect.y + (rect.h - size) / 2,
            size,
            size,
        );
        let item = d.status_items[index].clone();
        match ui::tray_menu::icon(d, &item, size) {
            Some(icon) => canvas.draw_image_fit(&icon, icon_rect),
            None => canvas.fill_rounded(icon_rect.inflate(-3), 3.0, ui::field_bg()),
        }
        if item.status == crate::sni::Status::NeedsAttention {
            canvas.fill_rounded(
                Rect::new(rect.x + 6, rect.bottom() - 4, rect.w - 12, 3),
                1.5,
                ui::accent(),
            );
        }
    }

    if let Some(rect) = layout.volume {
        if d.hover == Hover::Volume || d.popup == Popup::Volume {
            canvas.fill_rounded(
                rect,
                5.0,
                if d.popup == Popup::Volume {
                    ui::active_bg()
                } else {
                    ui::hover_bg()
                },
            );
        }
        if let Some(volume) = d.volume {
            let (body, waves) = ui::speaker_path(rect, volume.percent, volume.muted);
            let color = if volume.muted { ui::text_dim() } else { ui::text() };
            canvas.fill_path(&body, color);
            if let Some(waves) = waves {
                canvas.stroke_path(&waves, 1.6, color);
            }
        }
    }

    if let Some(rect) = layout.battery {
        if d.hover == Hover::Battery {
            canvas.fill_rounded(rect, 5.0, ui::hover_bg());
        }
        if let Some(battery) = d.battery {
            let color = if battery.is_low() {
                crate::render::rgb(0xda, 0x44, 0x53)
            } else if battery.status == crate::battery::BatteryStatus::Charging {
                ui::accent()
            } else {
                ui::text()
            };
            match d.config.battery_display {
                BatteryDisplay::Icon => ui::draw_battery(canvas, rect, battery),
                BatteryDisplay::Percent => {
                    let pct = format!("{}%", battery.percent);
                    let has_badge = matches!(
                        battery.status,
                        crate::battery::BatteryStatus::Charging | crate::battery::BatteryStatus::PluggedIn
                    );
                    let text_rect = if has_badge {
                        let text_w = ui::text_width(&mut d.fonts, &pct, ui::FONT_SIZE, false, d.panel.scale);
                        let content_w = 10 + text_w;
                        let start_x = rect.x + (rect.w - content_w) / 2;
                        ui::draw_battery_badge(canvas, start_x + 10, rect.y + rect.h / 2, battery.status);
                        Rect::new(start_x + 10, rect.y, text_w + 2, rect.h)
                    } else {
                        rect
                    };
                    ui::label(
                        canvas,
                        &mut d.fonts,
                        &pct,
                        text_rect,
                        ui::FONT_SIZE,
                        false,
                        Align::Center,
                        color,
                    );
                }
                BatteryDisplay::Both => {
                    let icon_rect = Rect::new(rect.x + 2, rect.y, BATTERY_WIDTH - 4, rect.h);
                    ui::draw_battery(canvas, icon_rect, battery);
                    let pct = format!("{}%", battery.percent);
                    let text_rect = Rect::new(
                        icon_rect.right() + 2,
                        rect.y,
                        rect.right() - icon_rect.right() - 6,
                        rect.h,
                    );
                    ui::label(
                        canvas,
                        &mut d.fonts,
                        &pct,
                        text_rect,
                        ui::FONT_SIZE,
                        false,
                        Align::Center,
                        color,
                    );
                }
            }
        }
    }

    if let Some(rect) = layout.notifications {
        ui::notifications::draw_bell_button(d, canvas, rect);
    }

    if let Some(rect) = layout.clock {
        if d.hover == Hover::Clock || d.popup == Popup::Calendar {
            canvas.fill_rounded(
                rect,
                5.0,
                if d.popup == Popup::Calendar {
                    ui::active_bg()
                } else {
                    ui::hover_bg()
                },
            );
        }
        let clock = d.clock.clone();
        ui::label(
            canvas,
            &mut d.fonts,
            &clock,
            rect,
            ui::FONT_SIZE,
            false,
            Align::Center,
            ui::text(),
        );
    }

    if let Some(rect) = layout.show_desktop {
        canvas.fill_rect(
            Rect::new(rect.x - GAP / 2 - 1, rect.y + 4, 1, rect.h - 8),
            ui::separator(),
        );
        let shown = !d.shown_desktop.is_empty();
        if d.hover == Hover::ShowDesktop || shown {
            canvas.fill_rounded(rect, 4.0, if shown { ui::active_bg() } else { ui::hover_bg() });
        }
        let glyph_w = show_desktop_glyph_width(rect.h);
        let glyph_h = glyph_w * 5 / 7;
        let glyph = Rect::new(
            rect.x + (rect.w - glyph_w) / 2,
            rect.y + (rect.h - glyph_h) / 2 - 1,
            glyph_w,
            glyph_h,
        );
        canvas.stroke_rounded(glyph, 2.0, 1.3, ui::text());
        canvas.fill_rect(
            Rect::new(glyph.x + 4, glyph.bottom() + 2, glyph.w - 8, 1),
            ui::text(),
        );
        canvas.fill_rect(Rect::new(glyph.x + glyph.w / 2, glyph.bottom(), 1, 2), ui::text());
    }
}

/// A generic window outline for windows without an icon.
fn draw_window_glyph(canvas: &mut Canvas<'_>, rect: Rect) {
    let inner = rect.inflate(-2);
    canvas.stroke_rounded(inner, 2.0, 1.2, ui::text_dim());
    canvas.fill_rect(Rect::new(inner.x, inner.y, inner.w, 4), ui::text_dim());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Event, Request, SurfaceId, ToplevelState};
    use std::time::{Duration, Instant};

    /// A desktop with a configured bar, three windows of which the second is
    /// on another desktop, and three desktops with the second current.
    fn desktop() -> Desktop {
        let mut d = Desktop::load(false);
        d.config.launchers.clear();
        d.config.panel_centered = false;
        d.config.show_pager = true;
        d.config.tasks_all_desktops = false;
        d.handle(Event::Configured {
            surface: SurfaceId::Panel,
            width: 1280,
            height: 40,
            scale: 1,
        });
        for id in 1..=3 {
            d.handle(Event::ToplevelAdded { id });
        }
        d.handle(Event::ToplevelState {
            id: 2,
            state: ToplevelState {
                hidden: true,
                ..ToplevelState::default()
            },
        });
        d.handle(Event::Desktops { count: 3, current: 1 });
        d.take_requests();
        d
    }

    /// The bar attaching draws a frame a frame period after the last however often the main
    /// loop wakes in between, and the next frame is when the loop is told to wake.
    #[test]
    fn the_attaching_bar_draws_a_frame_a_period_apart_whatever_wakes_the_loop() {
        let mut d = desktop();
        d.config.show_clock = false;
        let _ = d.render_panel();
        d.set_bar_attached(true);
        let start = Instant::now();
        d.tick(start);
        assert!(d.render_panel().is_some(), "the move starts at once");
        let early = start + Duration::from_millis(5);
        d.tick(early);
        assert!(
            d.render_panel().is_none(),
            "a wake inside the frame period draws nothing"
        );
        let due = d.next_deadline(early).expect("the move asks to be woken");
        assert!(due > early && due <= start + crate::ui::FRAME + Duration::from_millis(1));
        d.tick(due);
        assert!(
            d.render_panel().is_some(),
            "the next frame is drawn when it is due"
        );
    }

    #[test]
    fn the_bell_sits_left_of_the_volume_control_while_notifications_are_served() {
        let mut d = desktop();
        d.config.show_volume = true;
        d.volume = Some(crate::desktop::Volume {
            percent: 50,
            muted: false,
        });
        assert!(layout(&mut d).notifications.is_none());
        d.notifications_served = true;
        let layout = layout(&mut d);
        let (bell, volume) = (layout.notifications.unwrap(), layout.volume.unwrap());
        assert_eq!(bell.right() + GAP, volume.x);
        let center = (f64::from(bell.x) + 4.0, f64::from(bell.y) + 4.0);
        assert_eq!(hit(&mut d, center.0, center.1), Hover::Bell);
        click(&mut d, center.0, center.1, Button::Left, 0);
        assert_eq!(d.popup, Popup::Notifications);
    }

    #[test]
    fn a_scale_change_that_keeps_the_pixel_size_damages_the_whole_panel() {
        let mut d = desktop();
        for (width, height, scale) in [(1920, 1080, 2), (3840, 2160, 1)] {
            d.handle(Event::Configured {
                surface: SurfaceId::Panel,
                width,
                height,
                scale,
            });
            let frame = d.render_panel().unwrap();
            assert_eq!((frame.pixmap.width(), frame.pixmap.height()), (3840, 2160));
            assert_eq!(frame.damage, vec![Rect::new(0, 0, width, height)]);
        }
    }

    #[test]
    fn pager_squares_sit_side_by_side_centered_in_the_bar() {
        let bar = Rect::new(0, 0, 800, 44);
        let pills = pager_pills(100, bar, 3);
        assert_eq!(pills.len(), 3);
        assert_eq!(pills[0], Rect::new(100, 8, 28, 28));
        assert_eq!(pills[1].x, pills[0].right() + PAGER_PILL_GAP);
        assert_eq!(pills[2].right(), 100 + 3 * 28 + 2 * PAGER_PILL_GAP);
        assert!(pager_pills(100, bar, 0).is_empty());
    }

    #[test]
    fn the_pager_needs_more_than_one_desktop_and_the_setting() {
        assert_eq!(pager_count(1, true), 0);
        assert_eq!(pager_count(4, true), 4);
        assert_eq!(pager_count(4, false), 0);
    }

    #[test]
    fn hidden_windows_leave_the_task_list_but_keep_their_indices() {
        let hidden = [false, true, false, true];
        assert_eq!(listed_tasks(&hidden, false), vec![0, 2]);
        assert_eq!(listed_tasks(&hidden, true), vec![0, 1, 2, 3]);
    }

    #[test]
    fn cycling_desktops_wraps_both_ways() {
        assert_eq!(next_desktop(0, 3, true), 1);
        assert_eq!(next_desktop(2, 3, true), 0);
        assert_eq!(next_desktop(0, 3, false), 2);
        assert_eq!(next_desktop(0, 1, true), 0);
    }

    #[test]
    fn the_bar_places_the_pager_before_the_current_desktops_tasks() {
        let mut d = desktop();
        let layout = layout(&mut d);
        assert_eq!(layout.pager.len(), 3);
        assert!(layout.pager[0].x > layout.tasks.last().unwrap().1.right());
        let indices: Vec<usize> = layout.tasks.iter().map(|(i, _)| *i).collect();
        assert_eq!(indices, vec![0, 2], "the window on another desktop has no button");
        assert!(layout.clock.is_none_or(|c| c.x > layout.pager[2].right()));
        assert_eq!(layout.rect_of(Hover::Pager(1)), Some(layout.pager[1]));
        assert_eq!(layout.rect_of(Hover::Task(2)), Some(layout.tasks[1].1));

        d.config.tasks_all_desktops = true;
        let indices: Vec<usize> = super::layout(&mut d).tasks.iter().map(|(i, _)| *i).collect();
        assert_eq!(indices, vec![0, 1, 2]);

        d.config.show_pager = false;
        assert!(super::layout(&mut d).pager.is_empty());
        d.config.show_pager = true;
        d.handle(Event::Desktops { count: 1, current: 0 });
        assert!(
            super::layout(&mut d).pager.is_empty(),
            "one desktop needs no pager"
        );
    }

    #[test]
    fn clicking_and_scrolling_the_pager_switch_desktops() {
        let mut d = desktop();
        let pills = layout(&mut d).pager;
        let center = |r: Rect| {
            (
                f64::from(r.x) + f64::from(r.w) / 2.0,
                f64::from(r.y) + f64::from(r.h) / 2.0,
            )
        };
        let (x, y) = center(pills[2]);
        assert_eq!(hit(&mut d, x, y), Hover::Pager(2));
        click(&mut d, x, y, Button::Left, 0);
        assert!(matches!(
            d.take_requests().as_slice(),
            [Request::SwitchDesktop(2)]
        ));
        let (x, y) = center(pills[1]);
        click(&mut d, x, y, Button::Left, 0);
        assert!(
            d.take_requests().is_empty(),
            "the current desktop is not requested again"
        );
        scroll(&mut d, x, y, 1.0);
        assert!(matches!(
            d.take_requests().as_slice(),
            [Request::SwitchDesktop(2)]
        ));
        scroll(&mut d, x, y, -1.0);
        assert!(matches!(
            d.take_requests().as_slice(),
            [Request::SwitchDesktop(0)]
        ));
    }

    #[test]
    fn battery_widget_hides_without_battery_and_opens_menu() {
        let mut d = desktop();
        d.config.show_volume = true;
        d.volume = Some(crate::desktop::Volume {
            percent: 50,
            muted: false,
        });
        assert!(layout(&mut d).battery.is_none());

        let reading = crate::battery::BatteryInfo {
            percent: 60,
            status: crate::battery::BatteryStatus::PluggedIn,
            charge_inhibited: true,
            time_remaining_mins: None,
            count: 1,
        };
        d.set_battery(Some(reading));
        let l = layout(&mut d);
        let bat = l.battery.expect("battery rect shown");
        let vol = l.volume.expect("volume rect shown");
        assert_eq!(vol.right() + GAP, bat.x);

        let desc = describe(&mut d);
        assert!(
            desc.children.iter().any(|c| c.name == tr("Battery")
                && c.text.as_deref() == Some("60% · Plugged in (charge inhibited)"))
        );

        let center = (
            f64::from(bat.x) + f64::from(bat.w) / 2.0,
            f64::from(bat.y) + f64::from(bat.h) / 2.0,
        );
        assert_eq!(hit(&mut d, center.0, center.1), Hover::Battery);
        click(&mut d, center.0, center.1, Button::Left, 0);
        assert_eq!(d.popup, Popup::None);
        assert!(d.render_panel().is_some());

        // Changing only time_remaining_mins does not mark the bar dirty, while tooltip reads it.
        let updated = crate::battery::BatteryInfo {
            percent: 60,
            status: crate::battery::BatteryStatus::Discharging,
            charge_inhibited: false,
            time_remaining_mins: Some(120),
            count: 1,
        };
        d.set_battery(Some(updated));
        assert!(d.render_panel().is_some());
        d.set_battery(Some(crate::battery::BatteryInfo {
            time_remaining_mins: Some(90),
            ..updated
        }));
        assert!(d.render_panel().is_none());

        click(&mut d, center.0, center.1, Button::Right, 0);
        assert_eq!(d.popup, Popup::PanelMenu(center.0 as i32, PanelTarget::Battery));

        d.config.show_battery = false;
        assert!(layout(&mut d).battery.is_none());

        d.config.show_battery = true;
        d.config.battery_display = BatteryDisplay::Percent;
        let pct_w = layout(&mut d).battery.unwrap().w;
        d.config.battery_display = BatteryDisplay::Both;
        let both_w = layout(&mut d).battery.unwrap().w;
        assert!(both_w > pct_w);
    }
}
