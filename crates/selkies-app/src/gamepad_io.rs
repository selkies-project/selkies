/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cross-platform `gilrs` gamepad reader and force-feedback rumble driver.
//!
//! The controllers have a thread of their own ([`Gamepads`]), which sleeps until one of them says
//! something, tells the window's thread what the session is to hear of it, and rests altogether
//! while no session is on.
//!
//! Reads up to [`MAX_GAMEPAD_SLOTS`] physical controllers via `gilrs`, normalizes button and
//! analog axis readings into W3C / Selkies standard layout (negating `gilrs`'s upward-positive Y
//! stick axes to Selkies' downward-positive convention), feeds [`GamepadStateTracker`] for deadzone
//! filtering and diffed `js,*` wire verb generation, mirrors snapshots for `selkies-ui`'s gamepad
//! visualizer, and triggers dual-motor force-feedback effects on inbound [`RumbleCommand`]s.
//! Degrades gracefully to a silent no-op if `gilrs` initialization fails in headless environments.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use selkies_client_core::input::{
    GamepadSnapshot as WireGamepadSnapshot, GamepadStateTracker, MAX_GAMEPAD_SLOTS, RumbleCommand,
    STANDARD_AXIS_COUNT, STANDARD_BUTTON_COUNT,
};
use selkies_ui::state::GamepadSnapshot as UiGamepadSnapshot;

#[cfg(not(target_family = "wasm"))]
use gilrs::ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder, Replay, Ticks};
#[cfg(not(target_family = "wasm"))]
use gilrs::{Axis, Button, Event, EventType, Gamepad, GamepadId, Gilrs};

/// How often a controller that holds a button is said to be there.
const HEARTBEAT: Duration = Duration::from_millis(250);
/// How long the thread sleeps at the longest: with a controller, for the heartbeats, and without
/// one, for a change of the settings.
const PLUGGED: Duration = Duration::from_millis(100);
const UNPLUGGED: Duration = Duration::from_millis(500);
/// How long while somebody plays on a controller that shakes, as a game may have it do so any time,
/// and how long after the last touch that is.
const PLAYED: Duration = Duration::from_millis(8);
const PLAYS_ON: Duration = Duration::from_secs(10);

/// Output produced by one [`GamepadEngine::poll`] cycle.
#[derive(Clone, Debug, Default)]
pub struct GamepadPollOutput {
    /// Diffed Selkies `js,c` / `js,d` / `js,b` / `js,a` / `js,h` control-plane verbs.
    pub wire_verbs: Vec<String>,
    /// Live snapshots formatted for `selkies-ui`'s gamepad visualizer.
    pub ui_snapshots: Vec<UiGamepadSnapshot>,
}

/// The longest a controller shakes without another word of the server's, as a browser has it.
#[cfg(not(target_family = "wasm"))]
const LONGEST_RUMBLE_MS: u32 = 5_000;

/// How each controller shakes, by its slot, and until when. What the server says of one is the sum of
/// all that plays there, so it takes the place of what was said before. An effect ends as it is
/// dropped.
#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
struct Shaking<E>([Option<(Instant, E)>; MAX_GAMEPAD_SLOTS]);

#[cfg(not(target_family = "wasm"))]
impl<E> Default for Shaking<E> {
    fn default() -> Self {
        Self([const { None }; MAX_GAMEPAD_SLOTS])
    }
}

#[cfg(not(target_family = "wasm"))]
impl<E> Shaking<E> {
    fn play(&mut self, slot: usize, effect: Option<(Instant, E)>) {
        if let Some(held) = self.0.get_mut(slot) {
            *held = effect;
        }
    }

    /// Lets go of what is over by `now`.
    fn end(&mut self, now: Instant) {
        for held in &mut self.0 {
            held.take_if(|(until, _)| *until <= now);
        }
    }

    fn still(&mut self) {
        *self = Self::default();
    }
}

/// Cross-platform gamepad polling and haptic rumble engine.
pub struct GamepadEngine {
    #[cfg(not(target_family = "wasm"))]
    gilrs: Option<Gilrs>,
    #[cfg(not(target_family = "wasm"))]
    slot_ids: [Option<GamepadId>; MAX_GAMEPAD_SLOTS],
    #[cfg(not(target_family = "wasm"))]
    effects: Shaking<Effect>,
    tracker: GamepadStateTracker,
    enabled: bool,
    rumble_enabled: bool,
    last_heartbeat: Instant,
    /// When a controller said something last.
    touched: Option<Instant>,
}

impl std::fmt::Debug for GamepadEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GamepadEngine")
            .field("available", &self.is_available())
            .field("enabled", &self.enabled)
            .field("rumble_enabled", &self.rumble_enabled)
            .finish()
    }
}

impl Default for GamepadEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl GamepadEngine {
    /// Initializes the `gilrs` backend, degrading gracefully to a no-op if controller enumeration
    /// is unavailable (headless CI, container, or sandbox).
    #[must_use]
    pub fn new() -> Self {
        #[cfg(not(target_family = "wasm"))]
        let gilrs = match Gilrs::new() {
            Ok(g) => Some(g),
            Err(err) => {
                log::debug!(
                    target: "gamepad",
                    "gilrs unavailable (continuing without physical gamepads): {err}"
                );
                None
            }
        };

        Self {
            #[cfg(not(target_family = "wasm"))]
            gilrs,
            #[cfg(not(target_family = "wasm"))]
            slot_ids: [None; MAX_GAMEPAD_SLOTS],
            #[cfg(not(target_family = "wasm"))]
            effects: Shaking::default(),
            tracker: GamepadStateTracker::default(),
            enabled: true,
            rumble_enabled: true,
            last_heartbeat: Instant::now(),
            touched: None,
        }
    }

    /// Creates a headless no-op [`GamepadEngine`] without opening OS gamepad devices (for tests).
    #[must_use]
    pub fn new_headless() -> Self {
        Self {
            #[cfg(not(target_family = "wasm"))]
            gilrs: None,
            #[cfg(not(target_family = "wasm"))]
            slot_ids: [None; MAX_GAMEPAD_SLOTS],
            #[cfg(not(target_family = "wasm"))]
            effects: Shaking::default(),
            tracker: GamepadStateTracker::default(),
            enabled: true,
            rumble_enabled: true,
            last_heartbeat: Instant::now(),
            touched: None,
        }
    }

    /// Returns `true` when the underlying OS gamepad subsystem initialized cleanly.
    #[must_use]
    pub const fn is_available(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            self.gilrs.is_some()
        }
        #[cfg(target_family = "wasm")]
        {
            false
        }
    }

    /// Enables or disables gamepad forwarding, emitting `js,d` disconnect verbs when turned off.
    pub fn set_enabled(&mut self, enabled: bool) -> Vec<String> {
        self.enabled = enabled;
        if !enabled {
            #[cfg(not(target_family = "wasm"))]
            {
                self.slot_ids = [None; MAX_GAMEPAD_SLOTS];
                self.effects.still();
            }
            return self.tracker.disconnect_all();
        }
        Vec::new()
    }

    /// Enables or disables haptic rumble playback.
    pub fn set_rumble_enabled(&mut self, enabled: bool) {
        self.rumble_enabled = enabled;
        #[cfg(not(target_family = "wasm"))]
        if !enabled {
            self.effects.still();
        }
    }

    /// The session is over, and the last controller it shook is to be still.
    #[cfg(not(target_family = "wasm"))]
    fn still(&mut self) {
        self.effects.still();
    }

    /// How long to sleep for a controller to say something.
    #[cfg(not(target_family = "wasm"))]
    fn patience(&self, now: Instant) -> Duration {
        let mut pads = self.slot_ids.iter().flatten().peekable();
        if pads.peek().is_none() {
            return UNPLUGGED;
        }
        let shakes = |id: &GamepadId| {
            let gilrs = self.gilrs.as_ref();
            gilrs.is_some_and(|gilrs| gilrs.gamepad(*id).is_ff_supported())
        };
        let is_played = self.touched.is_some_and(|at| now - at < PLAYS_ON);
        if is_played && self.rumble_enabled && pads.any(shakes) {
            PLAYED
        } else {
            PLUGGED
        }
    }

    /// Sleeps until a controller says something, or as long as `patience`.
    #[cfg(not(target_family = "wasm"))]
    fn wait(&mut self, patience: Duration, out: &mut GamepadPollOutput) {
        let begun = Instant::now();
        let event = self
            .gilrs
            .as_mut()
            .and_then(|gilrs| gilrs.next_event_blocking(Some(patience)));
        if let Some(event) = event {
            self.take_event(&event, out);
        } else if begun.elapsed() < patience / 2 {
            // The library's own thread is gone, or it does not wait here.
            std::thread::sleep(patience.saturating_sub(begun.elapsed()));
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn take_event(&mut self, event: &Event, out: &mut GamepadPollOutput) {
        self.touched = Some(Instant::now());
        if event.event != EventType::Disconnected {
            return;
        }
        for (slot, held) in (0..).zip(&mut self.slot_ids) {
            if *held == Some(event.id) {
                *held = None;
                if let Ok(Some(verb)) = self.tracker.disconnect_slot(slot) {
                    out.wire_verbs.push(verb);
                }
            }
        }
    }

    /// Polls all connected physical gamepads and returns diffed wire verbs plus UI snapshots.
    pub fn poll(&mut self) -> GamepadPollOutput {
        let mut out = GamepadPollOutput::default();
        if !self.enabled {
            return out;
        }

        #[cfg(not(target_family = "wasm"))]
        {
            let now = Instant::now();
            self.effects.end(now);

            // Drain pending gilrs events so internal gamepad state is current.
            while let Some(event) = self.gilrs.as_mut().and_then(Gilrs::next_event) {
                self.take_event(&event, &mut out);
            }
            let Some(gilrs) = self.gilrs.as_mut() else {
                return out;
            };

            // Assign any newly connected physical gamepads to free slots 0..MAX_GAMEPAD_SLOTS.
            let connected_ids: Vec<GamepadId> = gilrs
                .gamepads()
                .filter(|(_, gp)| gp.is_connected())
                .map(|(id, _)| id)
                .collect();
            for id in connected_ids {
                if !self.slot_ids.contains(&Some(id))
                    && let Some(free) = self.slot_ids.iter_mut().find(|s| s.is_none())
                {
                    *free = Some(id);
                }
            }

            // Snapshot and diff each occupied slot.
            for slot in 0..MAX_GAMEPAD_SLOTS {
                let Some(id) = self.slot_ids[slot] else {
                    continue;
                };
                let gp = gilrs.gamepad(id);
                if !gp.is_connected() {
                    self.slot_ids[slot] = None;
                    if let Ok(Some(verb)) = self
                        .tracker
                        .disconnect_slot(u8::try_from(slot).unwrap_or(0))
                    {
                        out.wire_verbs.push(verb);
                    }
                    continue;
                }

                let wire_snap = snapshot_from_gilrs(gp);
                let ui_snap = ui_snapshot_from_wire(u32::try_from(slot).unwrap_or(0), &wire_snap);
                out.ui_snapshots.push(ui_snap);

                if let Ok(verbs) = self
                    .tracker
                    .update_slot(u8::try_from(slot).unwrap_or(0), &wire_snap)
                {
                    out.wire_verbs.extend(verbs);
                }
            }

            if now.saturating_duration_since(self.last_heartbeat) >= HEARTBEAT {
                self.last_heartbeat = now;
                out.wire_verbs.extend(self.tracker.heartbeat_verbs());
            }
        }

        out
    }

    /// Triggers force-feedback rumble on the physical gamepad mapped to `cmd.slot`.
    pub fn apply_rumble(&mut self, cmd: RumbleCommand) {
        if !self.enabled || !self.rumble_enabled {
            return;
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let slot = usize::from(cmd.slot);
            let shakes = cmd.duration_ms > 0 && (cmd.strong > 0.0 || cmd.weak > 0.0);
            if !shakes {
                self.effects.play(slot, None);
                return;
            }
            let Some(gilrs) = self.gilrs.as_mut() else {
                return;
            };
            let Some(Some(id)) = self.slot_ids.get(slot).copied() else {
                return;
            };
            if !gilrs.gamepad(id).is_ff_supported() {
                return;
            }
            let duration_ms = cmd.duration_ms.min(LONGEST_RUMBLE_MS);
            let duration = Ticks::from_ms(duration_ms);
            let strong_mag = (cmd.strong.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
            let weak_mag = (cmd.weak.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;

            let mut builder = EffectBuilder::new();
            if strong_mag > 0 {
                builder.add_effect(BaseEffect {
                    kind: BaseEffectType::Strong {
                        magnitude: strong_mag,
                    },
                    scheduling: Replay {
                        play_for: duration,
                        ..Replay::default()
                    },
                    envelope: Default::default(),
                });
            }
            if weak_mag > 0 {
                builder.add_effect(BaseEffect {
                    kind: BaseEffectType::Weak {
                        magnitude: weak_mag,
                    },
                    scheduling: Replay {
                        play_for: duration,
                        ..Replay::default()
                    },
                    envelope: Default::default(),
                });
            }

            if let Ok(effect) = builder.gamepads(&[id]).finish(gilrs)
                && effect.play().is_ok()
            {
                let expires = Instant::now() + Duration::from_millis(u64::from(duration_ms));
                self.effects.play(slot, Some((expires, effect)));
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = cmd;
        }
    }

    /// Disconnects all active virtual gamepad slots and returns `js,d` cleanup verbs.
    pub fn disconnect_all(&mut self) -> Vec<String> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.slot_ids = [None; MAX_GAMEPAD_SLOTS];
            self.effects.still();
        }
        self.tracker.disconnect_all()
    }
}

/// What the thread of the controllers is told.
#[derive(Clone, Debug)]
enum Order {
    /// Whether a session is on.
    Session(bool),
    Enabled(bool),
    RumbleEnabled(bool),
    Rumble(RumbleCommand),
}

/// The controllers, on a thread of their own. It ends as this is dropped.
#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
pub struct Gamepads {
    orders: Sender<Order>,
    in_session: bool,
    said: Arc<Mutex<Said>>,
}

/// What the controllers said since the window's thread looked.
#[derive(Debug, Default)]
struct Said {
    verbs: Vec<String>,
    /// The controllers as they are now, where that changed.
    pads: Option<Vec<UiGamepadSnapshot>>,
}

#[cfg(not(target_family = "wasm"))]
impl Gamepads {
    /// Starts the thread, which calls `wake` where there is something to [`take`](Self::take).
    #[must_use]
    pub fn begin(wake: impl Fn() + Send + 'static) -> Self {
        let (orders, ordered) = channel();
        let said = Arc::<Mutex<Said>>::default();
        let says = Arc::clone(&said);
        let started = std::thread::Builder::new()
            .name("selkies-gamepads".to_owned())
            .spawn(move || work(&mut GamepadEngine::new(), &ordered, &says, wake));
        if let Err(err) = started {
            log::warn!(target: "gamepad", "no thread reads the controllers: {err}");
        }
        Self {
            orders,
            in_session: false,
            said,
        }
    }

    // A thread that is not there, as on a system without controllers, needs no order.
    fn order(&self, order: Order) {
        let _ = self.orders.send(order);
    }

    /// Says whether a session is on that hears the controllers.
    pub fn follow(&mut self, in_session: bool) {
        if self.in_session != in_session {
            self.in_session = in_session;
            self.order(Order::Session(in_session));
        }
    }

    /// Enables or disables forwarding; the session is told that they are gone.
    pub fn set_enabled(&self, enabled: bool) {
        self.order(Order::Enabled(enabled));
    }

    /// Enables or disables haptic rumble playback.
    pub fn set_rumble_enabled(&self, enabled: bool) {
        self.order(Order::RumbleEnabled(enabled));
    }

    /// Shakes a controller.
    pub fn rumble(&self, command: RumbleCommand) {
        self.order(Order::Rumble(command));
    }

    /// What the session is to be told, and the controllers as they are now, where that changed.
    #[must_use]
    pub fn take(&self) -> (Vec<String>, Option<Vec<UiGamepadSnapshot>>) {
        let said = std::mem::take(&mut *self.said.lock());
        (said.verbs, said.pads)
    }
}

/// Reads the controllers until nobody gives an order any more.
#[cfg(not(target_family = "wasm"))]
fn work(engine: &mut GamepadEngine, orders: &Receiver<Order>, said: &Mutex<Said>, wake: impl Fn()) {
    if !engine.is_available() {
        return;
    }
    let mut in_session = false;
    let mut pads = Vec::new();
    loop {
        let order = if in_session && engine.enabled {
            match orders.try_recv() {
                Ok(order) => Some(order),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return,
            }
        } else {
            match orders.recv() {
                Ok(order) => Some(order),
                Err(_) => return,
            }
        };
        let mut verbs = Vec::new();
        let now = match order {
            Some(Order::Session(on)) => {
                in_session = on;
                if !on {
                    engine.still();
                }
                None
            }
            Some(Order::Enabled(on)) => {
                verbs = engine.set_enabled(on);
                (!on).then(Vec::new)
            }
            Some(Order::RumbleEnabled(on)) => {
                engine.set_rumble_enabled(on);
                None
            }
            Some(Order::Rumble(command)) => {
                engine.apply_rumble(command);
                None
            }
            None => {
                let mut out = GamepadPollOutput::default();
                engine.wait(engine.patience(Instant::now()), &mut out);
                let read = engine.poll();
                verbs = out.wire_verbs;
                verbs.extend(read.wire_verbs);
                Some(read.ui_snapshots)
            }
        };
        let changed = now.filter(|now| *now != pads);
        if verbs.is_empty() && changed.is_none() {
            continue;
        }
        let mut said = said.lock();
        said.verbs.append(&mut verbs);
        if let Some(now) = changed {
            pads.clone_from(&now);
            said.pads = Some(now);
        }
        drop(said);
        wake();
    }
}

#[cfg(not(target_family = "wasm"))]
fn snapshot_from_gilrs(gp: Gamepad<'_>) -> WireGamepadSnapshot {
    let mut buttons = vec![0.0f32; STANDARD_BUTTON_COUNT];
    let mapping = [
        (0, Button::South),
        (1, Button::East),
        (2, Button::West),
        (3, Button::North),
        (4, Button::LeftTrigger),
        (5, Button::RightTrigger),
        (6, Button::LeftTrigger2),
        (7, Button::RightTrigger2),
        (8, Button::Select),
        (9, Button::Start),
        (10, Button::LeftThumb),
        (11, Button::RightThumb),
        (12, Button::DPadUp),
        (13, Button::DPadDown),
        (14, Button::DPadLeft),
        (15, Button::DPadRight),
        (16, Button::Mode),
    ];
    for (idx, btn) in mapping {
        let val = gp
            .button_data(btn)
            .map_or(if gp.is_pressed(btn) { 1.0 } else { 0.0 }, |d| d.value());
        buttons[idx] = val.clamp(0.0, 1.0);
    }

    // W3C / Selkies Y axes are +1 down, whereas gilrs reports +1 up.
    let mut axes = vec![0.0f32; STANDARD_AXIS_COUNT];
    axes[0] = gp.value(Axis::LeftStickX).clamp(-1.0, 1.0);
    axes[1] = (-gp.value(Axis::LeftStickY)).clamp(-1.0, 1.0);
    axes[2] = gp.value(Axis::RightStickX).clamp(-1.0, 1.0);
    axes[3] = (-gp.value(Axis::RightStickY)).clamp(-1.0, 1.0);

    WireGamepadSnapshot {
        name: gp.name().to_owned(),
        buttons,
        axes,
        has_motion: false,
    }
}

#[cfg(not(target_family = "wasm"))]
fn ui_snapshot_from_wire(index: u32, wire: &WireGamepadSnapshot) -> UiGamepadSnapshot {
    let mut buttons = [0.0f32; 16];
    for (dst, &src) in buttons.iter_mut().zip(wire.buttons.iter()) {
        *dst = src;
    }
    let mut axes = [0.0f32; 4];
    for (dst, &src) in axes.iter_mut().zip(wire.axes.iter()) {
        *dst = src;
    }
    UiGamepadSnapshot {
        index,
        name: wire.name.clone(),
        buttons,
        axes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_without_controllers_has_no_thread_that_goes_on() {
        let (orders, ordered) = channel();
        let said = Mutex::default();
        assert!(orders.send(Order::Session(true)).is_ok());
        work(&mut GamepadEngine::new_headless(), &ordered, &said, || {
            panic!("there is nothing to hear");
        });
        drop(ordered);
        let mut pads = Gamepads {
            orders,
            in_session: false,
            said: Arc::default(),
        };
        pads.follow(true);
        pads.set_enabled(false);
        assert_eq!(pads.take(), (Vec::new(), None));
    }

    #[test]
    fn a_controller_shakes_as_was_said_last_and_no_longer() {
        let effect = Arc::new(());
        let playing = || Arc::strong_count(&effect) - 1;
        let now = Instant::now();
        let until = |ms| Some((now + Duration::from_millis(ms), Arc::clone(&effect)));
        let mut shaking = Shaking::default();
        shaking.play(0, until(2_000));
        shaking.play(1, until(100));
        shaking.play(0, until(2_000));
        assert_eq!(playing(), 2, "one each, and none on top of another");
        shaking.end(now + Duration::from_millis(100));
        assert_eq!(playing(), 1);
        shaking.play(0, None);
        assert_eq!(playing(), 0, "the server ended it");
        shaking.play(3, until(2_000));
        shaking.play(MAX_GAMEPAD_SLOTS, until(2_000));
        shaking.still();
        assert_eq!(playing(), 0);
    }

    #[test]
    fn headless_gamepad_engine_polls_and_handles_rumble_without_panicking() {
        let mut engine = GamepadEngine::new_headless();
        assert!(!engine.is_available());
        let out = engine.poll();
        assert!(out.wire_verbs.is_empty());
        assert!(out.ui_snapshots.is_empty());

        engine.apply_rumble(RumbleCommand {
            slot: 0,
            strong: 0.7,
            weak: 0.4,
            duration_ms: 200,
        });
        assert!(engine.disconnect_all().is_empty());
    }
}
