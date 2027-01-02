/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What no application describes on the accessibility bus: the window manager's open menu and
//! the desktop shell's own surfaces, both drawn by Selkies itself.
//!
//! Neither goes through the bus, since both already hold every control's rectangle. The window
//! manager's menu levels come with the desktop view ([`DesktopView::menus`]). The shell
//! (`selkies-desktop`) answers `describe` on its control socket with `pelorus::shell`'s
//! description, read per request ([`super::session::read_shell`]), and the socket's peer credentials name its process, so
//! a window of that process is told apart from an application's window of the same title.
//!
//! Whatever listens on that socket is a process of the session user, as the shell is, so its
//! answer is read as untrusted as the text on the screen: bounded in size and time, and only
//! ever turned into lines a model reads and points a click goes to.
//!
//! A shell window is described where the window manager put it. The menu and the surfaces the
//! window manager does not manage (the bar and the popups over it) have no window of their own,
//! so they are listed as windows numbered from [`MENU_WINDOW`] and [`SHELL_SURFACES`], far
//! above any number a window manager gives, and a look at one reads it without activating
//! anything, since there is no window to raise and raising another would close a popup.

use ::pelorus::shell::{self, Description};
use ::pelorus::{Element, Rect as PxRect};
use pixelflux::wm::{DesktopView, MenuEntryKind, MenuView, Rect, WindowView};

use super::{px_rect, scale_at};

/// The number the window manager's open menu is listed under.
pub const MENU_WINDOW: u32 = 0xFFFE_0000;

/// The first number the shell's surfaces are listed under, each its key past it.
pub const SHELL_SURFACES: u32 = 0xFFFF_0000;

/// Whether a number names something listed here rather than a window.
pub fn is_surface(id: u32) -> bool {
    // On Windows nothing is listed here, and a window's number may be any.
    cfg!(target_os = "linux") && id >= MENU_WINDOW
}

/// The desktop shell's description of itself and its process.
pub struct Shell {
    pub pid: u32,
    pub description: Description,
}

/// Something listed as a window that is not one, described and placed in pixels.
pub struct Surface {
    pub id: u32,
    pub title: String,
    pub tree: Element,
    /// Where its controls are; a point outside is off-screen.
    pub clip: PxRect,
}

/// The surfaces listed as windows, top first: the window manager's menu, which lies over
/// everything, then the shell's popups over its bars.
pub fn surfaces(view: &DesktopView, shell: Option<&Shell>) -> Vec<Surface> {
    let mut out = Vec::new();
    if let Some(menu) = menu_surface(view) {
        out.push(menu);
    }
    if let Some(shell) = shell {
        for surface in shell.description.surfaces.iter().rev() {
            let Some(origin) = surface.origin else {
                continue;
            };
            if surface.key >= shell::KEY_LIMIT {
                continue;
            }
            let scale = scale_at(&view.outputs, origin.0, origin.1);
            let tree = shell::placed(surface.tree.clone(), origin, scale);
            let clip = tree.bounds.unwrap_or_default();
            out.push(Surface {
                id: SHELL_SURFACES + surface.key,
                title: surface.name.clone(),
                tree,
                clip,
            });
        }
    }
    out
}

/// A shell window's controls, placed where the window manager put the window; `None` for a
/// window of any other process, or one the shell did not describe.
///
/// The shell names a window by its title, which two of its windows can share (two file
/// managers on one folder), so windows of one title are paired in the order they opened: the
/// shell's own numbers count up as it opens them, and so do the window manager's ids as it
/// maps them, both backends numbering windows from a counter.
pub fn shell_window(
    view: &DesktopView,
    window: &WindowView,
    scale: f64,
    shell: &Shell,
) -> Option<Element> {
    if window.info.pid != Some(shell.pid) {
        return None;
    }
    let mut namesakes: Vec<u32> = view
        .windows
        .iter()
        .filter(|w| w.info.pid == Some(shell.pid) && w.info.title == window.info.title)
        .map(|w| w.info.id)
        .collect();
    namesakes.sort_unstable();
    let rank = namesakes.iter().position(|id| *id == window.info.id)?;
    let mut described: Vec<&shell::Surface> = shell
        .description
        .surfaces
        .iter()
        .filter(|s| s.origin.is_none() && s.name == window.info.title)
        .collect();
    described.sort_unstable_by_key(|s| s.window);
    let surface = described.get(rank)?;
    Some(shell::placed(surface.tree.clone(), window.origin, scale))
}

/// The window manager's open menu, every level's rows under one surface.
fn menu_surface(view: &DesktopView) -> Option<Surface> {
    let first = view.menus.first()?;
    let title = match first.id.as_str() {
        "root-menu" => "Desktop menu",
        "client-menu" => "Window menu",
        _ => "Menu",
    };
    let levels: Vec<Element> = view
        .menus
        .iter()
        .map(|level| menu_level(level, scale_at(&view.outputs, level.rect.x, level.rect.y)))
        .collect();
    let clip = view
        .menus
        .iter()
        .map(|level| level.rect)
        .reduce(union)
        .unwrap_or(first.rect);
    let scale = scale_at(&view.outputs, clip.x, clip.y);
    let clip = px_rect(clip, scale);
    Some(Surface {
        id: MENU_WINDOW,
        title: title.to_string(),
        tree: shell::group("panel", "", clip, levels),
        clip,
    })
}

/// One level of the window manager's menu in pixels at `scale`.
fn menu_level(level: &MenuView, scale: f64) -> Element {
    let rows = level
        .entries
        .iter()
        .map(|entry| {
            let rect = px_rect(entry.rect, scale);
            match entry.kind {
                MenuEntryKind::Separator if entry.label.is_empty() => {
                    shell::control("separator", "", rect)
                }
                MenuEntryKind::Separator => shell::control("label", entry.label.clone(), rect),
                MenuEntryKind::Item | MenuEntryKind::Submenu => {
                    let mut item = shell::control("menu item", entry.label.clone(), rect);
                    item.states.enabled = entry.enabled;
                    item.states.checked = entry.checked;
                    if entry.kind == MenuEntryKind::Submenu {
                        item.states.expandable = true;
                        item.states.expanded = entry.open;
                    }
                    item
                }
            }
        })
        .collect();
    shell::group("panel", "", px_rect(level.rect, scale), rows)
}

/// The smallest rectangle holding both.
fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(
        x,
        y,
        (a.x + a.w).max(b.x + b.w) - x,
        (a.y + a.h).max(b.y + b.h) - y,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pixelflux::wm::{MenuEntryView, OutputInfo};

    fn view(menus: Vec<MenuView>) -> DesktopView {
        DesktopView {
            outputs: vec![OutputInfo {
                id: 0,
                rect: Rect::new(0, 0, 960, 540),
                workarea: Rect::new(0, 0, 960, 540),
                scale: 2.0,
                primary: true,
                agent: false,
            }],
            menus,
            ..DesktopView::default()
        }
    }

    #[test]
    fn the_window_managers_open_menu_is_listed_in_pixels_with_its_rows() {
        let level = MenuView {
            id: "root-menu".to_string(),
            rect: Rect::new(100, 100, 200, 60),
            entries: vec![
                MenuEntryView {
                    label: "Terminal".to_string(),
                    rect: Rect::new(100, 104, 200, 26),
                    enabled: true,
                    ..MenuEntryView::default()
                },
                MenuEntryView {
                    label: "Applications".to_string(),
                    kind: MenuEntryKind::Submenu,
                    rect: Rect::new(100, 130, 200, 26),
                    enabled: true,
                    open: true,
                    ..MenuEntryView::default()
                },
            ],
        };
        let listed = surfaces(&view(vec![level]), None);
        assert_eq!(listed.len(), 1);
        let menu = &listed[0];
        assert_eq!(is_surface(menu.id), cfg!(target_os = "linux"));
        assert_eq!(menu.title, "Desktop menu");
        let rows = &menu.tree.children[0].children;
        assert_eq!(
            rows[0].bounds.map(|r| (r.x, r.y, r.w, r.h)),
            Some((200, 208, 400, 52))
        );
        assert!(rows[1].states.expanded);
    }

    /// Two shell windows of one title, as two file managers on one folder are, each read the
    /// description of the window the shell opened in the same order.
    #[test]
    fn shell_windows_of_one_title_are_paired_in_the_order_they_opened() {
        let window = |id: u32| WindowView {
            info: pixelflux::wm::WindowInfo {
                id,
                pid: Some(40),
                title: "Documents".to_string(),
                ..pixelflux::wm::WindowInfo::default()
            },
            ..WindowView::default()
        };
        let described = |number: u32, item: &str| shell::Surface {
            window: number,
            name: "Documents".to_string(),
            tree: shell::group(
                "frame",
                "Documents",
                PxRect::default(),
                vec![shell::control("list item", item, PxRect::default())],
            ),
            ..shell::Surface::default()
        };
        let view = DesktopView {
            windows: vec![window(9), window(4)],
            ..view(Vec::new())
        };
        let shell = Shell {
            pid: 40,
            description: Description {
                surfaces: vec![described(7, "second"), described(3, "first")],
            },
        };
        let item = |id: u32| {
            let window = view.windows.iter().find(|w| w.info.id == id).unwrap();
            shell_window(&view, window, 1.0, &shell).unwrap().children[0]
                .name
                .clone()
        };
        assert_eq!(
            (item(4), item(9)),
            ("first".to_string(), "second".to_string())
        );
        let stranger = WindowView {
            info: pixelflux::wm::WindowInfo {
                pid: Some(41),
                ..window(4).info
            },
            ..window(4)
        };
        assert!(shell_window(&view, &stranger, 1.0, &shell).is_none());
    }

    #[test]
    fn nothing_is_listed_without_a_menu_or_a_shell() {
        assert!(surfaces(&view(Vec::new()), None).is_empty());
    }
}
