/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Multi-resolution, all-inputs agentic verification suite modeled on the EmuForge `--agent`
//! harness.
//!
//! Drives [`SelkiesUi`] exclusively through its public [`AgentHost`] / NDJSON protocol across all
//! four shells (`TACTILE`, `AURA`, `VECTOR-01`, `PULSE`), Dark and Light themes, real mobile
//! portrait/landscape phone resolutions with safe-area insets and HiDPI densities, and all four
//! input modalities (touch tap/drag/kinetic fling/bounce, mouse, keyboard, and gamepad).

use selkies_ui::agent::{AgentHost, AgentReply, dispatch_line};
use selkies_ui::batch::UiTextureUpload;
use selkies_ui::contract::UiShellId;
use selkies_ui::input::{DisplayMetrics, KeyCode, Modifiers, PadButton, UiInput};
use selkies_ui::runtime::SelkiesUi;
use selkies_ui::state::{AppEntry, FileEntry, ModalKind};

/// Representative mobile, tablet, and desktop viewport matrix with realistic DPRs and insets.
const VIEWPORTS: &[(&str, DisplayMetrics)] = &[
    (
        "compact_android_portrait",
        DisplayMetrics {
            width: 360,
            height: 740,
            scale: 3.0,
            insets: [32.0, 0.0, 24.0, 0.0],
            touch: true,
            dark_mode: true,
        },
    ),
    (
        "iphone_portrait",
        DisplayMetrics {
            width: 390,
            height: 844,
            scale: 3.0,
            insets: [48.0, 0.0, 34.0, 0.0],
            touch: true,
            dark_mode: true,
        },
    ),
    (
        "pixel_android_portrait_browser",
        DisplayMetrics {
            width: 412,
            height: 830,
            scale: 2.625,
            insets: [0.0, 0.0, 0.0, 0.0],
            touch: true,
            dark_mode: true,
        },
    ),
    (
        "pixel_android_portrait_pwa",
        DisplayMetrics {
            width: 412,
            height: 915,
            scale: 2.625,
            insets: [36.0, 0.0, 28.0, 0.0],
            touch: true,
            dark_mode: true,
        },
    ),
    (
        "iphone_landscape",
        DisplayMetrics {
            width: 844,
            height: 390,
            scale: 3.0,
            insets: [0.0, 44.0, 21.0, 44.0],
            touch: true,
            dark_mode: true,
        },
    ),
    (
        "pixel_android_landscape",
        DisplayMetrics {
            width: 915,
            height: 412,
            scale: 2.625,
            insets: [0.0, 36.0, 24.0, 36.0],
            touch: true,
            dark_mode: true,
        },
    ),
    (
        "tablet_1024",
        DisplayMetrics {
            width: 1024,
            height: 768,
            scale: 2.0,
            insets: [0.0, 0.0, 0.0, 0.0],
            touch: true,
            dark_mode: true,
        },
    ),
    (
        "desktop_720p",
        DisplayMetrics {
            width: 1280,
            height: 720,
            scale: 1.0,
            insets: [0.0, 0.0, 0.0, 0.0],
            touch: false,
            dark_mode: true,
        },
    ),
    (
        "desktop_1080p",
        DisplayMetrics {
            width: 1920,
            height: 1080,
            scale: 1.0,
            insets: [0.0, 0.0, 0.0, 0.0],
            touch: false,
            dark_mode: true,
        },
    ),
];

fn make_seeded_mobile_ui() -> SelkiesUi {
    let mut ui = SelkiesUi::demo_web();
    ui.state.apps.command_enabled = true;
    ui.state.apps.entries = (0..48)
        .map(|i| AppEntry {
            name: format!("app-{i}"),
            full_name: format!("App {i}"),
            description: format!("Sample application number {i} for scrolling and touch audit"),
            category: match i % 4 {
                0 => "Development",
                1 => "Creative",
                2 => "Network",
                _ => "Utility",
            }
            .to_owned(),
            icon: String::new(),
            icon_tex_id: None,
            installed: i % 5 == 0,
            running_job: None,
        })
        .collect();
    "/home/kasm-user".clone_into(&mut ui.state.files.cwd);
    ui.state.files.entries = (0..32)
        .map(|i| FileEntry {
            name: if i < 6 {
                format!("folder-{i}")
            } else {
                format!("document-{i}.txt")
            },
            path: format!("/home/kasm-user/item-{i}"),
            is_dir: i < 6,
            size: if i < 6 {
                None
            } else {
                Some(4096 * (i as u64 + 1))
            },
            mtime: "2026-12-25 19:00".to_owned(),
        })
        .collect();
    ui
}

#[test]
fn minimized_activator_is_onscreen_inside_safe_area_and_opens_dashboard_on_tap() {
    for &shell in &UiShellId::ALL {
        for &(vp_name, base_metrics) in VIEWPORTS {
            for dark in [true, false] {
                let mut ui = make_seeded_mobile_ui();
                let mut metrics = base_metrics;
                metrics.dark_mode = dark;
                ui.state.theme_dark = dark;
                ui.state.dashboard_open = false;
                ui.state.motion.open_spring.snap(0.0);
                let _ = ui.switch_shell(shell);
                let _ = ui.resize(metrics);

                let tree = ui.inspect();
                let lints = tree.lints();
                assert!(
                    lints.is_empty(),
                    "{shell:?} {vp_name} dark={dark} minimized lints: {lints:?}"
                );

                let act = tree
                    .find_id("activator")
                    .unwrap_or_else(|| panic!("{shell:?} {vp_name}: missing minimized activator"));
                let safe = metrics.safe_rect();
                assert!(
                    act.rect[0] >= safe[0] - 0.5
                        && act.rect[1] >= safe[1] - 0.5
                        && act.rect[0] + act.rect[2] <= safe[0] + safe[2] + 0.5
                        && act.rect[1] + act.rect[3] <= safe[1] + safe[3] + 0.5,
                    "{shell:?} {vp_name}: activator {:?} outside safe_rect {:?}",
                    act.rect,
                    safe
                );
                if metrics.touch {
                    assert!(
                        act.rect[2] >= 44.0 && act.rect[3] >= 44.0,
                        "{shell:?} {vp_name}: touch activator {:?} too small",
                        act.rect
                    );
                }

                // Tapping the activator opens the dashboard cleanly.
                let cx = act.rect[0] + act.rect[2] * 0.5;
                let cy = act.rect[1] + act.rect[3] * 0.5;
                let _ = ui.send_input(UiInput::TouchTap { x: cx, y: cy });
                let _ = ui.settle();
                assert!(
                    ui.state.dashboard_open,
                    "{shell:?} {vp_name}: tapping activator at ({cx:.1}, {cy:.1}) did not open dashboard"
                );
            }
        }
    }
}

#[test]
fn all_shells_all_tabs_have_zero_lints_and_kinetic_scroll_with_bounce_across_resolutions() {
    for &shell in &UiShellId::ALL {
        for &(vp_name, base_metrics) in VIEWPORTS {
            for dark in [true, false] {
                let mut ui = make_seeded_mobile_ui();
                let mut metrics = base_metrics;
                metrics.dark_mode = dark;
                ui.state.theme_dark = dark;
                ui.state.dashboard_open = true;
                ui.state.motion.open_spring.snap(1.0);
                let _ = ui.switch_shell(shell);
                let _ = ui.resize(metrics);

                let tab_count = if shell == UiShellId::Aura { 1 } else { 5 };
                for tab in 0..tab_count {
                    ui.state.active_tab = tab;
                    ui.state.shell_scroll.reset();
                    let tree = ui.inspect();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "{shell:?} tab={tab} {vp_name} dark={dark} lints: {lints:?}"
                    );
                }

                // Verify touch drag-scroll + kinetic fling + rubber-band bounce on mobile viewports.
                if metrics.is_mobile() {
                    ui.state.active_tab = 0;
                    ui.state.shell_scroll.reset();
                    let tree = ui.inspect();
                    let area = tree.scroll_area("shell").unwrap_or_else(|| {
                        panic!("{shell:?} {vp_name}: expected registered 'shell' scroll area")
                    });
                    let sx = area.viewport[0] + area.viewport[2] * 0.5;
                    let sy = area.viewport[1] + area.viewport[3] * 0.5;

                    // 1. Pull past top edge -> negative rubber-band overscroll -> release springs back.
                    let _ = ui.send_input(UiInput::TouchDown { x: sx, y: sy });
                    let _ = ui.send_input(UiInput::Scroll {
                        x: sx,
                        y: sy,
                        dx: 0.0,
                        dy: -60.0,
                    });
                    assert!(
                        ui.state.shell_scroll.overscroll.offset < 0.0,
                        "{shell:?} {vp_name}: pulling past top must produce rubber-band bounce"
                    );
                    let _ = ui.send_input(UiInput::ScrollEnd { x: sx, y: sy });
                    let _ = ui.settle();
                    assert_eq!(
                        ui.state.shell_scroll.overscroll.offset, 0.0,
                        "{shell:?} {vp_name}: bounce must settle cleanly to 0"
                    );
                    assert!(!ui.state.shell_scroll.is_animating());

                    // 2. When content overflows viewport, a quick flick coasts kinetically and settles.
                    if area.max_scroll() > 40.0 {
                        let _ = ui.send_input(UiInput::TouchDown { x: sx, y: sy });
                        for _ in 0..3 {
                            let _ = ui.tick_agent(16, true);
                            let _ = ui.send_input(UiInput::Scroll {
                                x: sx,
                                y: sy,
                                dx: 0.0,
                                dy: 30.0,
                            });
                        }
                        let pos_on_release = ui.state.shell_scroll.pos;
                        let _ = ui.send_input(UiInput::ScrollEnd { x: sx, y: sy });
                        assert!(
                            ui.state.shell_scroll.is_animating(),
                            "{shell:?} {vp_name}: fast flick should launch kinetic coast"
                        );
                        let _ = ui.settle();
                        assert!(
                            ui.state.shell_scroll.pos >= pos_on_release,
                            "{shell:?} {vp_name}: coast should advance or clamp at end"
                        );
                        assert!(!ui.state.shell_scroll.is_animating());
                        let scrolled_tree = ui.inspect();
                        let scrolled_lints = scrolled_tree.lints();
                        assert!(
                            scrolled_lints.is_empty(),
                            "{shell:?} {vp_name} scrolled lints: {scrolled_lints:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn all_input_modalities_and_pure_rust_apps_files_modals_work_end_to_end_via_agent_protocol() {
    let mut ui = make_seeded_mobile_ui();
    ui.state.dashboard_open = false;
    ui.state.motion.open_spring.snap(0.0);

    // 1. Mobile portrait resize + hello via NDJSON protocol.
    let hello = dispatch_line(&mut ui, r#"{"cmd":"hello"}"#);
    assert!(matches!(hello, AgentReply::Hello { .. }));
    let resize = dispatch_line(
        &mut ui,
        r#"{"cmd":"resize","width":412,"height":915,"scale":2.625,"insets":[36.0,0.0,28.0,0.0],"touch":true,"dark_mode":true}"#,
    );
    assert!(matches!(resize, AgentReply::Action { ok: true, .. }));

    // 2. Touch tap activator to open dashboard.
    let act_ref = ui
        .inspect()
        .find_id("activator")
        .expect("activator present")
        .ref_id
        .clone();
    let tap_reply = dispatch_line(
        &mut ui,
        &format!(r#"{{"cmd":"tap_ref","ref":"{act_ref}"}}"#),
    );
    assert!(matches!(tap_reply, AgentReply::Action { ok: true, .. }));
    let _ = dispatch_line(&mut ui, r#"{"cmd":"settle"}"#);
    assert!(ui.state.dashboard_open);

    // 3. Open pure-Rust Apps modal via touch tap, scroll/fling through 48 apps, search text, close.
    let apps_ref = ui
        .inspect()
        .find_id("apps:open")
        .expect("apps button visible")
        .ref_id
        .clone();
    let _ = dispatch_line(
        &mut ui,
        &format!(r#"{{"cmd":"tap_ref","ref":"{apps_ref}"}}"#),
    );
    let _ = dispatch_line(&mut ui, r#"{"cmd":"settle"}"#);
    assert_eq!(ui.state.modal, ModalKind::Apps);

    let apps_tree = ui.inspect();
    assert!(
        apps_tree.lints().is_empty(),
        "Apps modal mobile portrait lints: {:?}",
        apps_tree.lints()
    );
    let apps_area = apps_tree
        .scroll_area("apps")
        .expect("apps scroll area registered");
    assert!(apps_area.max_scroll() > 0.0);

    let ax = apps_area.viewport[0] + apps_area.viewport[2] * 0.5;
    let ay = apps_area.viewport[1] + apps_area.viewport[3] * 0.5;
    let _ = dispatch_line(
        &mut ui,
        &format!(r#"{{"cmd":"touch_down","x":{ax},"y":{ay}}}"#),
    );
    for _ in 0..3 {
        let _ = dispatch_line(&mut ui, r#"{"cmd":"tick","dt_ms":16,"gpu":true}"#);
        let _ = dispatch_line(
            &mut ui,
            &format!(r#"{{"cmd":"scroll","x":{ax},"y":{ay},"dx":0.0,"dy":32.0}}"#),
        );
    }
    let _ = dispatch_line(
        &mut ui,
        &format!(r#"{{"cmd":"scroll_end","x":{ax},"y":{ay}}}"#),
    );
    let _ = dispatch_line(&mut ui, r#"{"cmd":"settle"}"#);
    assert!(ui.state.apps_scroll.pos > 0.0);

    // Tap search bar -> triggers mobile text input flag -> TypeText filters catalog.
    let search_ref = ui
        .inspect()
        .find_id("apps:search")
        .expect("apps search bar")
        .ref_id
        .clone();
    let _ = dispatch_line(
        &mut ui,
        &format!(r#"{{"cmd":"tap_ref","ref":"{search_ref}"}}"#),
    );
    assert!(ui.wants_text_input());
    let _ = dispatch_line(&mut ui, r#"{"cmd":"type_text","text":"App 1"}"#);
    assert_eq!(ui.state.apps.search_query, "App 1");

    // Keyboard Escape closes modal cleanly.
    let _ = ui.send_input(UiInput::KeyPress {
        key: KeyCode::Escape,
        mods: Modifiers::NONE,
    });
    assert_eq!(ui.state.modal, ModalKind::None);

    // 4. Open pure-Rust Files modal on mobile landscape, verify 0 lints and kinetic scroll.
    let _ = dispatch_line(
        &mut ui,
        r#"{"cmd":"resize","width":915,"height":412,"scale":2.625,"insets":[0.0,36.0,24.0,36.0],"touch":true,"dark_mode":true}"#,
    );
    let files_ref = ui
        .inspect()
        .find_id("files:open")
        .expect("files button visible on landscape")
        .ref_id
        .clone();
    let _ = dispatch_line(
        &mut ui,
        &format!(r#"{{"cmd":"tap_ref","ref":"{files_ref}"}}"#),
    );
    // Simulate host delivering the browse response for the seeded 32 entries.
    ui.state.files.loading = false;
    let _ = dispatch_line(&mut ui, r#"{"cmd":"settle"}"#);
    assert_eq!(ui.state.modal, ModalKind::Files);
    let files_tree = ui.inspect();
    assert!(
        files_tree.lints().is_empty(),
        "Files modal mobile landscape lints: {:?}",
        files_tree.lints()
    );
    let files_area = files_tree
        .scroll_area("files")
        .expect("files scroll area registered");
    assert!(files_area.max_scroll() > 0.0);

    // Touch drag-scroll + kinetic fling inside Files modal.
    let fx = files_area.viewport[0] + files_area.viewport[2] * 0.5;
    let fy = files_area.viewport[1] + files_area.viewport[3] * 0.5;
    let _ = dispatch_line(
        &mut ui,
        &format!(r#"{{"cmd":"touch_down","x":{fx},"y":{fy}}}"#),
    );
    for _ in 0..3 {
        let _ = dispatch_line(&mut ui, r#"{"cmd":"tick","dt_ms":16,"gpu":true}"#);
        let _ = dispatch_line(
            &mut ui,
            &format!(r#"{{"cmd":"scroll","x":{fx},"y":{fy},"dx":0.0,"dy":28.0}}"#),
        );
    }
    let _ = dispatch_line(
        &mut ui,
        &format!(r#"{{"cmd":"scroll_end","x":{fx},"y":{fy}}}"#),
    );
    let _ = dispatch_line(&mut ui, r#"{"cmd":"settle"}"#);
    assert!(ui.state.files_scroll.pos > 0.0);

    // 5. Gamepad navigation closes modal and switches tabs cleanly.
    let _ = ui.send_input(UiInput::PadPress(PadButton::East));
    assert_eq!(ui.state.modal, ModalKind::None);
    let tab_before = ui.state.active_tab;
    let _ = ui.send_input(UiInput::PadPress(PadButton::R1));
    assert_ne!(ui.state.active_tab, tab_before);
}

#[test]
fn hidpi_gpu_glyphs_rasterize_at_physical_device_pixel_density() {
    let mut ui_1x = SelkiesUi::demo_web();
    ui_1x.state.dashboard_open = true;
    ui_1x.state.motion.open_spring.snap(1.0);
    selkies_ui::font::invalidate_gpu_atlas();
    let _ = ui_1x.resize(DisplayMetrics {
        width: 390,
        height: 844,
        scale: 1.0,
        insets: [48.0, 0.0, 34.0, 0.0],
        touch: true,
        dark_mode: true,
    });
    let frame_1x = ui_1x.draw_gpu();
    let max_glyph_h_1x = frame_1x
        .uploads
        .iter()
        .filter_map(|u| match u {
            UiTextureUpload::SubRect { height, .. } => Some(*height),
            UiTextureUpload::Full { .. } => None,
        })
        .max()
        .unwrap_or(0);

    let mut ui_3x = SelkiesUi::demo_web();
    ui_3x.state.dashboard_open = true;
    ui_3x.state.motion.open_spring.snap(1.0);
    selkies_ui::font::invalidate_gpu_atlas();
    let _ = ui_3x.resize(DisplayMetrics {
        width: 390,
        height: 844,
        scale: 3.0,
        insets: [48.0, 0.0, 34.0, 0.0],
        touch: true,
        dark_mode: true,
    });
    let frame_3x = ui_3x.draw_gpu();
    let max_glyph_h_3x = frame_3x
        .uploads
        .iter()
        .filter_map(|u| match u {
            UiTextureUpload::SubRect { height, .. } => Some(*height),
            UiTextureUpload::Full { .. } => None,
        })
        .max()
        .unwrap_or(0);

    assert!(
        max_glyph_h_1x > 0 && max_glyph_h_3x >= max_glyph_h_1x * 2,
        "3x DPR GPU glyphs must rasterize at physical density (1x max_h={max_glyph_h_1x}, 3x max_h={max_glyph_h_3x})"
    );
}

#[test]
fn interactive_scrollbar_scrubs_without_dismissing_or_clicking_controls() {
    use selkies_ui::input::MouseButton;
    use selkies_ui::runtime::{CursorKind, HitResult};

    let mut ui = make_seeded_mobile_ui();
    ui.state.dashboard_open = true;
    ui.state.motion.open_spring.snap(1.0);
    let _ = ui.switch_shell(UiShellId::Tactile);
    let _ = ui.resize(DisplayMetrics {
        width: 844,
        height: 390,
        scale: 3.0,
        insets: [0.0, 0.0, 0.0, 0.0],
        touch: true,
        dark_mode: true,
    });
    let tree = ui.inspect();
    let area = tree.scroll_area("shell").expect("shell scroll area");
    assert!(area.max_scroll() > 50.0);

    // Touching or dragging near the right-edge scrollbar must return UiControl + NsResize,
    // never dismiss the dashboard, and scrub scroll position smoothly.
    let sb_x = area.viewport[0] + area.viewport[2] - 4.0;
    let sb_mid_y = area.viewport[1] + area.viewport[3] * 0.55;
    let sb_bot_y = area.viewport[1] + area.viewport[3] * 0.90;
    assert_eq!(ui.hit_test(sb_x, sb_mid_y), HitResult::UiControl);
    let _ = ui.handle_input(&UiInput::PointerMove {
        x: sb_x,
        y: sb_mid_y,
    });
    assert_eq!(ui.cursor_kind(), CursorKind::NsResize);

    let _ = ui.handle_input(&UiInput::PointerDown {
        x: sb_x,
        y: sb_mid_y,
        button: MouseButton::Left,
    });
    assert!(
        ui.state.dashboard_open,
        "scrollbar press must not dismiss dashboard"
    );
    let mid_pos = ui.state.shell_scroll.pos;
    assert!(
        mid_pos > area.max_scroll() * 0.35,
        "mid scrub pos={mid_pos}"
    );

    let _ = ui.handle_input(&UiInput::PointerMove {
        x: sb_x,
        y: sb_bot_y,
    });
    let bot_pos = ui.state.shell_scroll.pos;
    assert!(
        bot_pos > mid_pos,
        "dragging scrollbar down must advance scroll ({bot_pos} > {mid_pos})"
    );

    let _ = ui.handle_input(&UiInput::PointerUp {
        x: sb_x,
        y: sb_bot_y,
        button: MouseButton::Left,
    });
    assert!(ui.state.dashboard_open);
}

#[test]
fn activator_auto_hide_fades_to_zero_poll_idle_and_wakes_on_tap_at_last_location() {
    for &shell in &UiShellId::ALL {
        let mut ui = make_seeded_mobile_ui();
        ui.state.dashboard_open = false;
        ui.state.motion.open_spring.snap(0.0);
        ui.state.activator.auto_hide = true;
        ui.state.activator.wake();
        let _ = ui.switch_shell(shell);
        let _ = ui.resize(DisplayMetrics {
            width: 412,
            height: 830,
            scale: 2.625,
            insets: [0.0, 0.0, 0.0, 0.0],
            touch: true,
            dark_mode: true,
        });

        let initial_tree = ui.inspect();
        let act_rect = initial_tree
            .find_id("activator")
            .expect("activator present")
            .rect;

        // While counting down idle delay, next_wake_ms returns the remaining delay (no RAF spin).
        let wake = ui.next_wake_ms().expect("auto-hide timer scheduled");
        assert!(wake >= 2500, "{shell:?} expected ~3000ms timer, got {wake}");

        // Advance past 3000ms idle + 400ms fade -> reaches visibility 0.0 and zero-poll idle.
        let _ = ui.tick(3000, true);
        for _ in 0..30 {
            let _ = ui.tick(16, true);
        }
        assert_eq!(
            ui.state.activator.visibility, 0.0,
            "{shell:?} should be hidden"
        );
        assert_eq!(
            ui.next_wake_ms(),
            None,
            "{shell:?} hidden auto-hide activator must be zero-poll idle"
        );

        // Even while invisible, tapping the last anchored location wakes and opens the dashboard.
        let hidden_frame = ui.draw_gpu();
        assert!(
            hidden_frame.commands.is_empty(),
            "{shell:?} hidden auto-hide activator should emit zero draw commands"
        );
        let cx = act_rect[0] + act_rect[2] * 0.5;
        let cy = act_rect[1] + act_rect[3] * 0.5;
        let _ = ui.send_input(UiInput::TouchTap { x: cx, y: cy });
        assert!(
            ui.state.dashboard_open,
            "{shell:?} tapping hidden activator at last location must open dashboard"
        );
        assert_eq!(ui.state.activator.visibility, 1.0);
    }
}

#[test]
fn activator_drag_drop_collapses_immediately_and_pins_flush_to_side_edges() {
    use selkies_ui::input::MouseButton;
    use selkies_ui::state::ActivatorEdge;

    for &shell in &UiShellId::ALL {
        for touch in [false, true] {
            let metrics = if touch {
                DisplayMetrics {
                    width: 412,
                    height: 830,
                    scale: 2.625,
                    insets: [0.0, 0.0, 0.0, 0.0],
                    touch: true,
                    dark_mode: true,
                }
            } else {
                DisplayMetrics {
                    width: 1280,
                    height: 720,
                    scale: 1.0,
                    insets: [0.0, 0.0, 0.0, 0.0],
                    touch: false,
                    dark_mode: true,
                }
            };
            let mut ui = make_seeded_mobile_ui();
            ui.state.dashboard_open = false;
            ui.state.motion.open_spring.snap(0.0);
            let _ = ui.switch_shell(shell);
            let _ = ui.resize(metrics);

            let rest_before = ui.inspect().find_id("activator").expect("rest").rect;
            let start_x = rest_before[0] + rest_before[2] * 0.5;
            let start_y = rest_before[1] + rest_before[3] * 0.5;

            // Hover over activator (expands on desktop; stays compact on touch), then drag to the
            // RIGHT screen edge and drop.
            let _ = ui.handle_input(&UiInput::PointerMove {
                x: start_x,
                y: start_y,
            });
            let _ = ui.settle();
            if touch {
                assert_eq!(
                    ui.state.motion.activator_hover.target, 0.0,
                    "{shell:?} touch must not hover-expand activator"
                );
            } else {
                assert_eq!(
                    ui.state.motion.activator_hover.target, 1.0,
                    "{shell:?} desktop hover should expand activator"
                );
            }

            let pre_drag = ui.inspect().find_id("activator").expect("pre-drag").rect;
            let press_x = pre_drag[0] + pre_drag[2] * 0.5;
            let press_y = pre_drag[1] + pre_drag[3] * 0.5;
            let _ = ui.handle_input(&UiInput::PointerDown {
                x: press_x,
                y: press_y,
                button: MouseButton::Left,
            });
            let target_x = (metrics.width as f32) - 4.0;
            let target_y = (metrics.height as f32) * 0.5;
            let _ = ui.handle_input(&UiInput::PointerMove {
                x: target_x,
                y: target_y,
            });
            let _ = ui.handle_input(&UiInput::PointerUp {
                x: target_x,
                y: target_y,
                button: MouseButton::Left,
            });
            let _ = ui.settle();

            // 1. After drop, hover expansion must collapse immediately back to 0.0 without needing
            //    to open and close the dashboard.
            assert_eq!(
                ui.state.motion.activator_hover.target, 0.0,
                "{shell:?} touch={touch} activator must collapse immediately on drop"
            );
            assert_eq!(
                ui.state.motion.activator_hover.current, 0.0,
                "{shell:?} touch={touch} activator hover spring must settle to 0.0"
            );
            assert!(
                ui.hovered_id.is_none() && ui.state.hovered_id.is_none(),
                "{shell:?} touch={touch} hovered_id must clear on drop"
            );

            // 2. Pinning to the Right side snaps cleanly to Right and sits flush at the right edge
            //    with resting width (never offset by expanded width).
            assert_eq!(
                ui.state.activator.edge,
                ActivatorEdge::Right,
                "{shell:?} touch={touch} should snap to Right edge"
            );
            let after_right = ui.inspect().find_id("activator").expect("after right").rect;
            let right_gap = (metrics.width as f32) - (after_right[0] + after_right[2]);
            let max_gap = if touch { 8.5 } else { 3.0 };
            assert!(
                right_gap <= max_gap,
                "{shell:?} touch={touch} right-pinned activator gap {right_gap:.1}px > {max_gap}px (rect={after_right:?})"
            );
            assert!(
                after_right[2] <= 64.0,
                "{shell:?} touch={touch} dropped activator stayed expanded: {after_right:?}"
            );

            // 3. Also verify pinning to the Left side snaps flush to Left.
            let lx = after_right[0] + after_right[2] * 0.5;
            let ly = after_right[1] + after_right[3] * 0.5;
            let _ = ui.handle_input(&UiInput::PointerDown {
                x: lx,
                y: ly,
                button: MouseButton::Left,
            });
            let _ = ui.handle_input(&UiInput::PointerMove {
                x: 4.0,
                y: target_y,
            });
            let _ = ui.handle_input(&UiInput::PointerUp {
                x: 4.0,
                y: target_y,
                button: MouseButton::Left,
            });
            let _ = ui.settle();
            assert_eq!(
                ui.state.activator.edge,
                ActivatorEdge::Left,
                "{shell:?} touch={touch} should snap to Left edge"
            );
            let after_left = ui.inspect().find_id("activator").expect("after left").rect;
            assert!(
                after_left[0] <= max_gap,
                "{shell:?} touch={touch} left-pinned activator offset {:.1}px > {max_gap}px (rect={after_left:?})",
                after_left[0]
            );
        }
    }
}
