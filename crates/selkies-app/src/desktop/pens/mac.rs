/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pens on macOS, from the program's events before its windows have them.
//!
//! There a pen is a mouse whose events tell of a tablet's point as well, and what kind of end it
//! has is told once, as it comes near. The system joins the moves of a mouse until the program asks
//! for the next, which cuts the corners of a stroke, so it is asked not to while a pen is near.

use std::cell::RefCell;
use std::ptr::NonNull;
use std::rc::Rc;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventButtonMask, NSEventMask, NSEventSubtype, NSEventType,
    NSPointingDeviceType,
};
use selkies_client_core::input::Nib;
use winit::event::MouseButton;
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

use super::{Made, Report};

/// The pens of the system.
#[derive(Debug, Default)]
pub struct System {
    heard: Rc<RefCell<Heard>>,
    monitor: Option<Retained<AnyObject>>,
    /// Whether the program was in front when it was last looked.
    active: bool,
}

/// What was heard since it was last asked for, and which end of the pen is near.
#[derive(Debug, Default)]
struct Heard {
    reports: Vec<Report>,
    eraser: bool,
}

impl System {
    /// Hear of the pens over the program's windows from now on, if the session `takes` them.
    pub fn watch(&mut self, _windows: &[&Window], takes: bool, _wake: &EventLoopProxy<()>) {
        let Some(main) = MainThreadMarker::new() else {
            return;
        };
        let active = NSApplication::sharedApplication(main).isActive();
        if self.monitor.is_some() && active && !std::mem::replace(&mut self.active, active) {
            // What the pen did over another program was not heard, that it left least of all.
            NSEvent::setMouseCoalescingEnabled(true);
            let mut heard = self.heard.borrow_mut();
            heard.eraser = false;
            heard.reports.push(Report::GONE);
        }
        self.active = active;
        if !takes || self.monitor.is_some() {
            return;
        }
        let heard = Rc::clone(&self.heard);
        let hear = RcBlock::new(move |event: NonNull<NSEvent>| {
            // SAFETY: the system calls with an event that lasts for the call.
            heard.borrow_mut().hear(unsafe { event.as_ref() }, main);
            event.as_ptr()
        });
        let kinds = NSEventMask::LeftMouseDown
            | NSEventMask::LeftMouseUp
            | NSEventMask::RightMouseDown
            | NSEventMask::RightMouseUp
            | NSEventMask::OtherMouseDown
            | NSEventMask::OtherMouseUp
            | NSEventMask::MouseMoved
            | NSEventMask::LeftMouseDragged
            | NSEventMask::RightMouseDragged
            | NSEventMask::OtherMouseDragged
            | NSEventMask::TabletPoint
            | NSEventMask::TabletProximity;
        // SAFETY: the block gives back the event it was called with.
        self.monitor =
            unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(kinds, &hear) };
    }

    /// What was heard of the pens.
    pub fn heard(&mut self, _sure: bool) -> Vec<Report> {
        std::mem::take(&mut self.heard.borrow_mut().reports)
    }
}

impl Drop for System {
    fn drop(&mut self) {
        if let Some(monitor) = self.monitor.take() {
            // SAFETY: it is a monitor this added, and is removed once.
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
    }
}

impl Heard {
    fn hear(&mut self, event: &NSEvent, main: MainThreadMarker) {
        let kind = event.r#type();
        if kind == NSEventType::TabletProximity {
            return self.comes_or_goes(event);
        }
        // Only a mouse's event has a kind within the kind.
        let point = kind == NSEventType::TabletPoint;
        if !point && event.subtype() == NSEventSubtype::TabletProximity {
            return self.comes_or_goes(event);
        }
        if !point && event.subtype() != NSEventSubtype::TabletPoint {
            return;
        }
        let Some(window) = event.window(main) else {
            return;
        };
        let Some(view) = window.contentView() else {
            return;
        };
        let at = view.convertPoint_fromView(event.locationInWindow(), None);
        let scale = window.backingScaleFactor();
        let button = |button, down| Some(Made::Button(button, down));
        let made = match kind {
            NSEventType::LeftMouseDown => button(MouseButton::Left, true),
            NSEventType::LeftMouseUp => button(MouseButton::Left, false),
            NSEventType::RightMouseDown => button(MouseButton::Right, true),
            NSEventType::RightMouseUp => button(MouseButton::Right, false),
            NSEventType::OtherMouseDown => button(MouseButton::Middle, true),
            NSEventType::OtherMouseUp => button(MouseButton::Middle, false),
            _ => None,
        };
        let held = event.buttonMask();
        // The tip that goes down or up is told of by the event's kind first.
        let contact = match made {
            Some(Made::Button(MouseButton::Left, down)) => down,
            _ => held.contains(NSEventButtonMask::PenTip),
        };
        let tilt = event.tilt();
        let nib = Nib {
            pressure: if contact { event.pressure() } else { 0.0 },
            // From -1 to 1, up being positive.
            tilt: ((tilt.x * 90.0) as f32, (tilt.y * -90.0) as f32),
            twist: event.rotation(),
            contact,
            eraser: self.eraser,
            barrel: u8::from(held.contains(NSEventButtonMask::PenLowerSide))
                | u8::from(held.contains(NSEventButtonMask::PenUpperSide)) << 1,
        };
        let report = |made| Report {
            // `winit` numbers its windows by where they are.
            window: Retained::as_ptr(&window) as u64,
            tool: 0,
            at: (at.x * scale, at.y * scale),
            nib: Some(nib),
            ms: (event.timestamp() * 1000.0) as u64 as u32,
            made,
        };
        self.reports.push(report(Made::Move));
        self.reports.extend(made.map(report));
    }

    /// A pen came near, or left.
    fn comes_or_goes(&mut self, event: &NSEvent) {
        let near = event.isEnteringProximity();
        NSEvent::setMouseCoalescingEnabled(!near);
        if near {
            self.eraser = event.pointingDeviceType() == NSPointingDeviceType::Eraser;
        } else {
            // No window is told of a pen that leaves.
            self.reports.push(Report::GONE);
        }
    }
}
