use core::fmt::Debug;

use embassy_futures::yield_now;
use embassy_time::{Duration, Instant, Timer, with_deadline};
use heapless::Vec;
use rmk_types::action::{Action, KeyAction, KeyboardAction};
use rmk_types::keyboard_macros::MacroOp;
use rmk_types::keycode::{HidKeyCode, KeyCode, SpecialKey, from_ascii};
use rmk_types::modifier::ModifierCombination;
use usbd_hid::descriptor::{MediaKeyboardReport, SystemControlReport};

use crate::core_traits::Runnable;
use crate::event::{
    ActionEvent, KeyboardEvent, KeyboardEventSource, LedIndicatorEvent, ModifierEvent, StateEvent, SubscribableEvent,
    publish_event, publish_event_async,
};
use crate::hid::{KeyboardReport, Report};
use crate::keyboard::caps_word::CapsWordState;
use crate::keyboard::fork::ActiveFork;
use crate::keyboard::held_buffer::{HeldBuffer, HeldKey, KeyState};
use crate::keyboard::mouse::MouseState;
use crate::keyboard::sticky::{StickyState, repeated_key};
use crate::keymap::KeyMap;
use crate::sleep::report_activity;
use crate::{MAX_FORKS, boot};

mod caps_word;
pub mod combo;
pub(crate) mod fork;
pub(crate) mod held_buffer;
pub(crate) mod morse;
pub(crate) mod mouse;
#[cfg(feature = "_ble")]
pub(crate) mod passkey;
#[cfg(feature = "steno")]
pub(crate) mod steno;
mod sticky;
mod user_action;

#[cfg(feature = "_ble")]
use crate::keyboard::user_action::UserHold;
#[cfg(feature = "_ble")]
use crate::state::LAST_KEY_TIMESTAMP;
use crate::state::send_hid_report;

impl Runnable for Keyboard<'_> {
    /// Main keyboard processing task, it receives input devices result, processes keys.
    /// The report is sent using `send_report`.
    async fn run(&mut self) -> ! {
        embassy_futures::join::join(
            crate::poll_separately(core::pin::pin!(self.run_keyboard())),
            crate::sleep::run_sleep_manager(),
        )
        .await
        .0
    }
}

impl Keyboard<'_> {
    async fn run_keyboard(&mut self) -> ! {
        loop {
            // Wait for the next event, but wake up at the earliest pending deadline.
            let deadline = self.next_deadline();
            let next = self.keyboard_event_subscriber.next_message_pure();
            // Key events are polled first, so a disconnect is handled after the keys queued before it.
            #[cfg(feature = "split")]
            let next = embassy_futures::select::select(next, crate::state::wait_pending_peripheral_release());
            // `with_deadline` polls `next` first, so a queued event is handled first.
            let event = match deadline {
                Some(deadline) => with_deadline(deadline, next).await.ok(),
                None => Some(next.await),
            };
            #[cfg(feature = "split")]
            let event = match event {
                Some(embassy_futures::select::Either::First(event)) => Some(event),
                Some(embassy_futures::select::Either::Second((id, matrix))) => {
                    // Publish the release so every subscriber sees it; the next pass processes it.
                    if let Some((row, col)) = self.keymap.next_pressed_in_peripheral(matrix) {
                        publish_event(KeyboardEvent::key(row, col, false));
                    } else {
                        crate::state::clear_peripheral_pending_release(id);
                    }
                    continue;
                }
                None => None,
            };
            self.expire_stickies(Instant::now(), event).await;
            if event.is_none() {
                #[cfg(feature = "_ble")]
                self.fire_user_hold().await;
                if let Some(report) = self.update_mouse(None) {
                    self.send_report(report).await;
                }
                self.fire_macro().await;
            }
            crate::poll_separately(core::pin::pin!(self.process_queued(event))).await;
        }
    }
}

pub struct Keyboard<'a> {
    /// Keymap
    pub(crate) keymap: &'a KeyMap<'a>,

    /// Keyboard event subscriber - single instance to receive all keyboard events
    keyboard_event_subscriber: embassy_sync::pubsub::Subscriber<
        'static,
        crate::RawMutex,
        KeyboardEvent,
        { crate::KEYBOARD_EVENT_CHANNEL_SIZE },
        { crate::KEYBOARD_EVENT_SUB_SIZE },
        { crate::KEYBOARD_EVENT_PUB_SIZE },
    >,

    /// Buffered held keys
    pub held_buffer: HeldBuffer,

    /// A key release whose triggered combo outputs didn't fit in the full held buffer, and when
    /// it happened.
    paused_combo_release: Option<(KeyboardEventSource, Instant)>,

    /// Last simple key press time, used for flow-tap and combo prior-idle windows.
    last_press_time: Instant,

    /// Timestamp of the action being executed by `process_action` (stored on `self`
    /// rather than threaded through the nested async dispatch chain to keep task futures small).
    input_time: Instant,

    /// Last press time of the active `KeyState::Released` entry, used for flow-tap idle time.
    released_prior_press: Instant,

    /// Last HID keycode executed, replayed by the Repeat and Again keys.
    last_key_code: HidKeyCode,

    /// Active sticky keys
    stickies: StickyState,

    /// The pending User-key hold gesture, or the latest input time while idle.
    /// Any key event cancels a pending hold.
    #[cfg(feature = "_ble")]
    user_hold: UserHold,

    /// Caps Word state machine
    caps_word: CapsWordState,

    /// When the next macro op may run.
    macro_due: Instant,

    /// A macro started while replaying queued input holds that input back until it ends or
    /// waits out a delay.
    macro_holds_queue: bool,

    /// The real state before fork activations is stored here
    fork_states: [Option<ActiveFork>; MAX_FORKS], // chosen replacement key of the currently triggered forks and the related modifier suppression
    fork_keep_mask: ModifierCombination, // aggregate here the explicit modifiers pressed since the last fork activations

    /// Active HID outputs in press order.
    registered: Vec<RegisteredKey, 16>,

    /// Held mouse keys and their pending relative motion
    mouse: MouseState,

    /// Used for temporarily disabling combos
    combo_on: bool,

    /// Plover HID stenography chord accumulator
    #[cfg(feature = "steno")]
    steno: crate::keyboard::steno::StenoChord,

    /// Passkey entry state for BLE pairing
    #[cfg(feature = "passkey_entry")]
    passkey_entry_state: crate::keyboard::passkey::PasskeyEntryState,
}

impl<'a> Keyboard<'a> {
    pub fn new(keymap: &'a KeyMap<'a>) -> Self {
        let now = Instant::now();
        Keyboard {
            keymap,
            keyboard_event_subscriber: KeyboardEvent::subscriber(),
            last_press_time: now,
            input_time: now,
            released_prior_press: now,
            stickies: StickyState::default(),
            #[cfg(feature = "_ble")]
            user_hold: UserHold::Idle(now),
            caps_word: CapsWordState::default(),
            macro_due: Instant::from_ticks(0),
            macro_holds_queue: false,
            fork_states: [None; MAX_FORKS],
            fork_keep_mask: ModifierCombination::default(),
            held_buffer: HeldBuffer::new(),
            paused_combo_release: None,
            registered: Vec::new(),
            mouse: MouseState::new(),
            last_key_code: HidKeyCode::No,
            combo_on: true,
            #[cfg(feature = "steno")]
            steno: crate::keyboard::steno::StenoChord::new(),
            #[cfg(feature = "passkey_entry")]
            passkey_entry_state: crate::keyboard::passkey::PasskeyEntryState::new(),
        }
    }

    /// Send a keyboard report to the host.
    async fn send_report(&self, report: Report) {
        // Do not report keypresses to Host in passkey mode
        #[cfg(feature = "passkey_entry")]
        if self.passkey_entry_state.is_active() {
            return;
        }

        send_hid_report(report).await;
        // Yield once after sending the report to channel
        yield_now().await;
    }

    /// Index into `self.held_buffer.keys` and deadline of the entry that times out first: a combo
    /// key waiting for its partners, or a morse key waiting out its hold, gap, or post-tap window.
    pub(crate) fn next_buffered_key(&self) -> Option<(usize, Instant)> {
        self.held_buffer
            .keys
            .iter()
            .enumerate()
            .filter_map(|(i, key)| {
                let deadline = match key.state {
                    KeyState::WaitingCombo { .. } => key.time + self.keymap.combo_timeout(),
                    _ => self.morse_deadline(key)?,
                };
                Some((i, deadline))
            })
            .min_by_key(|&(_, d)| d)
    }

    /// The earliest time `run()` must wake up. Every deadline returned here has to be
    /// cleared or moved forward in `run_keyboard` or `process_queued`, otherwise `run()` busy-loops on it.
    fn next_deadline(&self) -> Option<Instant> {
        [
            self.next_sticky_deadline(),
            #[cfg(feature = "_ble")]
            match self.user_hold {
                UserHold::Pending(at, _) => Some(at),
                UserHold::Idle(_) => None,
            },
            self.next_buffered_key().map(|(_, d)| d),
            self.mouse.next_deadline(),
            self.keymap.macros(|m| m.is_playing()).then_some(self.macro_due),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Process an input source's press or release.
    pub async fn process_inner(&mut self, event: KeyboardEvent) {
        self.expire_stickies(Instant::now(), Some(event)).await;
        self.process_queued(Some(event)).await;
    }

    /// Replay buffered inputs in order once the earlier key is decided.
    async fn process_queued(&mut self, event: Option<KeyboardEvent>) {
        let mut step = self.next_queue_step(event);
        while let Some(action) = step {
            match action {
                QueueAction::SendModifiers => self.send_keyboard_report_with_resolved_modifiers(false).await,
                QueueAction::ReleaseStickies {
                    hide_fork_mods,
                    finish_fork,
                } => {
                    if hide_fork_mods {
                        self.send_keyboard_report_with_resolved_modifiers(false).await;
                    }
                    self.release_stickies(false, None).await;
                    if let Some(source) = finish_fork
                        && self.finish_fork(source)
                    {
                        self.send_keyboard_report_with_resolved_modifiers(false).await;
                    }
                }
                QueueAction::Dispatch {
                    hide_fork_mods,
                    action,
                    finish_fork,
                } => {
                    if hide_fork_mods {
                        self.send_keyboard_report_with_resolved_modifiers(false).await;
                    }
                    self.dispatch_action(action).await;
                    if let Some(source) = finish_fork
                        && self.finish_fork(source)
                    {
                        self.send_keyboard_report_with_resolved_modifiers(false).await;
                    }
                }
            }
            step = self.next_queue_step(None);
        }
    }

    /// Advance the press-ordered queue synchronously until the next async I/O action or idle.
    // Not inlined: keeps synchronous queue, combo, fork, and morse locals out of `run_keyboard`'s poll frame.
    #[inline(never)]
    fn next_queue_step(&mut self, event: Option<KeyboardEvent>) -> Option<QueueAction> {
        if let Some(event) = event {
            // Capture the event time once so all downstream checks share one timestamp.
            let event_time = Instant::now();

            // A User-key hold gesture needs 5s without any key event, so cancel it here.
            #[cfg(feature = "_ble")]
            {
                self.user_hold = UserHold::Idle(event_time);
                LAST_KEY_TIMESTAMP.sender().send(event_time.as_secs() as u32);
            }

            // Check for mode transitions (e.g., entering/exiting passkey entry)
            #[cfg(feature = "passkey_entry")]
            self.passkey_entry_state.check_mode_transition();

            #[cfg(any(feature = "host_lock", feature = "split"))]
            self.keymap.update_matrix_state(&event);

            // Report activity for sleep management
            report_activity();

            match event.source {
                KeyboardEventSource::KeyCode(keycode) => {
                    return Some(QueueAction::dispatch(ResolvedAction::Normal(
                        Action::Key(KeyCode::Hid(keycode)),
                        event,
                        event_time,
                    )));
                }
                KeyboardEventSource::TempLayer(layer) => {
                    self.keymap.hold_layer(layer, event);
                }
                _ => {
                    let action = self.keymap.get_action_with_layer_cache(event);
                    let mut key = HeldKey::input(event, action, event_time);
                    if !self.combo_on || !self.process_combo(key, event.pressed) {
                        if self.held_buffer.keys.is_full() {
                            // Resolve releases and plain keys directly when the buffer is full.
                            if let Some(action) = self.resolve_key(key) {
                                return Some(action);
                            }
                        } else {
                            key.state = KeyState::Queued {
                                pressed: event.pressed,
                                reread_layer: event.pressed,
                            };
                            self.held_buffer.push(key);
                        }
                    }
                }
            }
        }

        loop {
            if !self.held_buffer.keys.is_full()
                && let Some((source, at)) = self.paused_combo_release.take()
            {
                self.release_triggered_combos(source, at);
            }
            self.held_buffer.sort_by_press_time();
            // Later input waits for it, so at most one morse key is undecided.
            let keys = &self.held_buffer.keys;
            let head = keys.iter().position(|k| k.state.is_undecided());
            // Hold queued input while a replay-started macro finishes, unless an undecided morse
            // key is active or the buffer is full.
            if self.macro_holds_queue && (head.is_some() || keys.is_full() || !self.keymap.macros(|m| m.is_playing())) {
                self.macro_holds_queue = false;
            }
            let front = keys.iter().position(|k| matches!(k.state, KeyState::Queued { .. }));
            let next = if self.macro_holds_queue {
                None
            } else if let Some(h) = head {
                for key in &mut self.held_buffer.keys[h + 1..] {
                    if let KeyState::Queued {
                        pressed: true,
                        reread_layer,
                    }
                    | KeyState::WaitingCombo { reread_layer } = &mut key.state
                    {
                        *reread_layer = true;
                    }
                }
                if let Some(action) = self.decide_morse(h, None) {
                    return Some(QueueAction::dispatch(action));
                }
                self.next_morse_input(h, front)
            } else {
                front
            };
            let keys = &self.held_buffer.keys;
            let at = next.map_or_else(Instant::now, |i| keys[i].time);
            if let Some((i, deadline)) = self.next_buffered_key().filter(|&(_, d)| d <= at) {
                match keys[i].state {
                    KeyState::WaitingCombo { .. } => {
                        let expired = keys[i];
                        self.dispatch_combos(Some(expired), deadline);
                    }
                    KeyState::QuickTap | KeyState::EarlyFired(_) => {
                        self.held_buffer.keys.remove(i);
                    }
                    _ => {
                        if let Some(action) = self.decide_morse(i, Some(deadline)) {
                            return Some(QueueAction::dispatch(action));
                        }
                    }
                }
                continue;
            }
            if self.mark_expired_stickies(at) {
                self.input_time = at;
                return Some(QueueAction::ReleaseStickies {
                    hide_fork_mods: false,
                    finish_fork: None,
                });
            }
            let keys = &mut self.held_buffer.keys;
            let key = if let Some(index) = next {
                keys.remove(index)
            } else if head.is_some()
                && let Some(index) = keys.iter().position(|k| {
                    matches!(k.state, KeyState::Queued { pressed: false, .. })
                        && self
                            .registered
                            .iter()
                            .any(|r| r.source == k.source && !r.is_held_modifier())
                        && !self
                            .fork_states
                            .iter()
                            .flatten()
                            .any(|f| f.source == k.source && f.hidden.into_bits() != 0)
                        && !self.stickies.is_consuming(k.source)
                })
            {
                // Stopping a report output can't change how a queued press resolves, unless the release
                // restores a modifier its fork hid or releases a sticky key consuming it.
                keys.remove(index)
            } else {
                return None;
            };
            if let Some(action) = self.resolve_key(key) {
                return Some(action);
            }
        }
    }

    /// Resolve a dequeued key press/release synchronously (layer reread, sticky pre-press, forks, morse state).
    fn resolve_key(&mut self, mut key: HeldKey) -> Option<QueueAction> {
        let KeyState::Queued { pressed, reread_layer } = key.state else {
            unreachable!()
        };
        let source = key.source;
        let event = KeyboardEvent { source, pressed };
        let mut key_action = key.action;
        let mut hide_fork_mods = false;
        let mut finish_fork = None;

        if pressed {
            if reread_layer && source.is_physical() {
                key_action = self.keymap.get_action_with_layer_cache(event);
            }
            if !self.stickies.is_empty()
                && !self.held_buffer.keys.is_full()
                && !self
                    .held_buffer
                    .keys
                    .iter()
                    .any(|k| k.source == source && matches!(k.state, KeyState::Released(_)))
                && (self.stickies.release_consumers(None)
                    || match key_action {
                        KeyAction::Single(a) | KeyAction::Tap(a) => Some(a),
                        KeyAction::Sticky(a, p) if !self.stickies.matches_sticky_press(source, a, p) => Some(a),
                        _ => None,
                    }
                    .is_some_and(|a| self.on_sticky_press(self.resolve_action(a, event), source, None)))
            {
                self.input_time = key.time;
                key.state = KeyState::Queued {
                    pressed: true,
                    reread_layer: true,
                };
                self.held_buffer.push(key);
                return Some(QueueAction::ReleaseStickies {
                    hide_fork_mods: false,
                    finish_fork: None,
                });
            }
            let fork = self.resolve_fork(key_action, source);
            key_action = fork.map_or(key_action, |(_, active, _)| active.replacement);
            if let Some(i) = self.previous_morse(&key, key_action) {
                // Finishing the old binding may change this press's layer.
                let action = self.decide_morse(i, Some(key.time));
                self.held_buffer.remove_source(source);
                key.state = KeyState::Queued {
                    pressed: true,
                    reread_layer: true,
                };
                self.held_buffer.push(key);
                return action.map(QueueAction::dispatch);
            }
            let keys = &mut self.held_buffer.keys;
            if source.is_physical()
                && let Some(next) = keys.iter_mut().find(|k| k.queued_from(source) && k.seq() > key.seq())
                && matches!(next.state, KeyState::Queued { pressed: false, .. })
            {
                next.action = key_action;
            }
            if let Some(binding) = fork {
                hide_fork_mods = self.activate_fork(binding);
            }
        } else if let Some(fork) = self.active_fork(source) {
            key_action = fork.replacement;
            finish_fork = Some(source);
        }

        let action = match key_action {
            KeyAction::No | KeyAction::Transparent => None,
            KeyAction::Single(action) => Some(ResolvedAction::Normal(action, event, key.time)),
            KeyAction::Tap(action) => pressed.then_some(ResolvedAction::Tap(action, event, key.time, key.time)),
            KeyAction::Sticky(action, profile) if let Some(hid) = self.repeated_tap(action, profile, event) => {
                Some(ResolvedAction::Normal(Action::Key(KeyCode::Hid(hid)), event, key.time))
            }
            KeyAction::Sticky(action, profile) => {
                if self.sticky_edge(action, profile, event, key.time) {
                    Some(ResolvedAction::Sticky(action, profile, event, key.time))
                } else {
                    self.input_time = key.time;
                    return Some(QueueAction::ReleaseStickies {
                        hide_fork_mods,
                        finish_fork,
                    });
                }
            }
            KeyAction::TapHold(..) | KeyAction::Morse(..) => {
                self.process_key_action_morse(&key_action, event, key.time, key.order)
            }
            _ => {
                warn!("KeyAction variant not supported: {:?}", key_action);
                None
            }
        };
        if let Some(action) = action {
            Some(QueueAction::Dispatch {
                hide_fork_mods,
                action,
                finish_fork,
            })
        } else if hide_fork_mods || (finish_fork.is_some() && self.finish_fork(source)) {
            Some(QueueAction::SendModifiers)
        } else {
            None
        }
    }

    /// Resolve state-dependent keys and simplify empty or modifier-only actions.
    pub(super) fn resolve_action(&self, action: Action, event: KeyboardEvent) -> Action {
        let action = match action {
            Action::Key(KeyCode::Hid(HidKeyCode::Again)) | Action::Special(SpecialKey::Repeat) => {
                Action::Key(KeyCode::Hid(self.last_key_code))
            }
            Action::KeyWithModifier(HidKeyCode::Again, mods) => Action::KeyWithModifier(self.last_key_code, mods),
            Action::Special(SpecialKey::GraveEscape) => {
                let active_mods = (self.held_modifiers() & !self.suppressed_modifiers()).into_bits() != 0;
                let grave = if event.pressed {
                    active_mods
                } else {
                    let registered_grave = self
                        .registered
                        .iter()
                        .any(|k| k.source == event.source && k.output == Output::Key(HidKeyCode::Grave));
                    #[cfg(feature = "passkey_entry")]
                    let passkey_grave = self.passkey_entry_state.is_active() && active_mods;
                    #[cfg(not(feature = "passkey_entry"))]
                    let passkey_grave = false;
                    registered_grave || passkey_grave
                };
                Action::Key(KeyCode::Hid(if grave { HidKeyCode::Grave } else { HidKeyCode::Escape }))
            }
            other => other,
        };
        let mods = match action {
            Action::Key(KeyCode::Hid(hid)) if hid == HidKeyCode::No || hid.is_modifier() => hid.to_hid_modifiers(),
            Action::KeyWithModifier(hid, mods) if hid == HidKeyCode::No || hid.is_modifier() => {
                mods | hid.to_hid_modifiers()
            }
            Action::Modifier(mods) => mods,
            Action::LayerOnWithModifier(layer, mods) if mods.into_bits() == 0 => return Action::LayerOn(layer),
            other => return other,
        };
        if mods.into_bits() == 0 {
            Action::No
        } else {
            Action::Modifier(mods)
        }
    }

    /// Execute `action` pressed or released by `input_source`, with its outputs held by `event.source`.
    /// Returns the action as resolved.
    async fn process_action(
        &mut self,
        action: Action,
        event: KeyboardEvent,
        input_source: KeyboardEventSource,
    ) -> Action {
        let mut resolved = self.resolve_action(action, event);
        while event.pressed
            && (self.stickies.release_consumers(None) || self.on_sticky_press(resolved, input_source, None))
        {
            self.release_stickies(false, None).await;
            resolved = self.resolve_action(action, event);
        }
        let sent_keyboard_report = self.execute_action(resolved, event, input_source).await;
        if sent_keyboard_report {
            self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
        }
        if event.pressed {
            self.on_sticky_press(resolved, input_source, Some(event.source));
        } else {
            self.on_sticky_release(event.source);
        }
        self.release_stickies(sent_keyboard_report && event.pressed, None).await;
        resolved
    }

    /// Execute a resolved action, returning whether the keyboard HID report should be sent.
    pub(super) async fn execute_action(
        &mut self,
        action: Action,
        event: KeyboardEvent,
        input_source: KeyboardEventSource,
    ) -> bool {
        publish_event_async(ActionEvent {
            action,
            keyboard_event: KeyboardEvent {
                source: input_source,
                pressed: event.pressed,
            },
        })
        .await;

        match action {
            Action::No => false,
            Action::Modifier(mods) | Action::LayerOnWithModifier(_, mods) => {
                if event.pressed {
                    self.caps_word.deactivate();
                }
                self.update_output(event, Output::Modifier, mods);
                if let Action::LayerOnWithModifier(layer_num, _) = action {
                    self.keymap.hold_layer(layer_num, event);
                }
                true
            }
            Action::Key(key) => self.execute_key(key, ModifierCombination::new(), event).await,
            Action::KeyWithModifier(hid, mods) => self.execute_key(KeyCode::Hid(hid), mods, event).await,
            Action::LayerOn(layer_num) => {
                self.keymap.hold_layer(layer_num, event);
                false
            }
            Action::LayerOff(layer_num) => {
                if event.pressed {
                    self.keymap.deactivate_layer(layer_num);
                }
                false
            }
            Action::LayerToggle(layer_num) => {
                if !event.pressed {
                    self.keymap.toggle_layer(layer_num);
                }
                false
            }
            Action::LayerToggleOnly(layer_num) => {
                if event.pressed {
                    let default_layer = self.keymap.get_default_layer();
                    let (_, _, num_layer) = self.keymap.get_keymap_config();
                    for i in 0..num_layer as u8 {
                        if i != default_layer {
                            self.keymap.deactivate_layer(i);
                        }
                    }
                    self.keymap.activate_layer(layer_num);
                }
                false
            }
            Action::DefaultLayer(layer_num) | Action::PersistentDefaultLayer(layer_num) => {
                if event.pressed {
                    self.keymap.set_default_layer(layer_num);
                    #[cfg(feature = "storage")]
                    if matches!(action, Action::PersistentDefaultLayer(_))
                        && self.keymap.get_default_layer() == layer_num
                    {
                        crate::storage::store_unchecked(crate::storage::schema::StorageKey::default_layer(), layer_num)
                            .await;
                    }
                }
                false
            }
            Action::TriggerMacro(idx) => {
                let (queued, started) = self.keymap.macros(|m| {
                    let was_playing = m.is_playing();
                    let queued = m.queue(idx, event.pressed);
                    (queued, !was_playing && m.is_playing())
                });
                if !queued {
                    warn!("Macro queue full, dropped macro {}", idx);
                } else if started && self.held_buffer.keys.iter().any(|k| k.state.is_pending()) {
                    self.macro_holds_queue = true;
                }
                false
            }
            Action::Light(_light_action) => {
                warn!("Light control is not supported");
                false
            }
            Action::KeyboardControl(c) => {
                self.process_action_keyboard_control(c, event).await;
                false
            }
            Action::Special(special_key) => {
                warn!("SpecialKey variant not supported: {:?}", special_key);
                false
            }
            Action::User(id) => {
                self.process_user(id, event).await;
                false
            }
            Action::TriLayerLower | Action::TriLayerUpper => {
                self.keymap
                    .hold_layer(if matches!(action, Action::TriLayerLower) { 1 } else { 2 }, event);
                self.keymap.update_fn_layer_state();
                false
            }
            #[cfg(feature = "steno")]
            Action::Steno(key) => {
                crate::state::try_send_hid_report(self.steno.on_event(key, event.pressed));
                false
            }
            _ => {
                warn!("Action variant not supported: {:?}", action);
                false
            }
        }
    }

    /// Execute a resolved action, setting `self.input_time` once for the dispatch.
    /// Unpacks `resolved` synchronously before `async move` so `ResolvedAction` and `pressed_at`
    /// stay out of the task future.
    fn dispatch_action(&mut self, resolved: ResolvedAction) -> impl Future<Output = ()> {
        let (action, mut event, released_at, is_tap, sticky_profile) = match resolved {
            ResolvedAction::Normal(action, event, at) => {
                self.input_time = at;
                (action, event, at, false, None)
            }
            ResolvedAction::Tap(action, event, pressed_at, released_at) => {
                self.input_time = pressed_at;
                (action, event, released_at, true, None)
            }
            ResolvedAction::Sticky(action, profile, event, at) => {
                self.input_time = at;
                (action, event, at, false, Some(profile))
            }
        };
        async move {
            let input_source = event.source;
            // A sticky press holds its outputs under a free `Sticky(slot)` until the entry releases them.
            let sticky = if let Some(profile) = sticky_profile {
                let Some(slot) = self.stickies.free_slot() else {
                    warn!("Sticky key table full, ignoring {:?}", action);
                    return;
                };
                event.source = KeyboardEventSource::Sticky(slot);
                Some((slot, profile))
            } else {
                None
            };
            if is_tap {
                debug!("TAP action: {:?}, {:?}", action, event);
            }
            if let Some((slot, profile)) = sticky
                && let Some((hid, mods)) = repeated_key(self.keymap, action, profile)
            {
                // Hold the modifiers without a report, so the key's report carries both.
                let held = Action::Modifier(mods);
                self.execute_action(held, event, input_source).await;
                self.arm_sticky(slot, action, held, input_source, profile);
                // Mouse, media and system keys don't send a keyboard report.
                if hid.is_mouse_key()
                    || hid.process_as_consumer().is_some()
                    || hid.process_as_system_control().is_some()
                {
                    self.send_keyboard_report_with_resolved_modifiers(true).await;
                }
                event.source = input_source;
                self.process_action(Action::Key(KeyCode::Hid(hid)), event, input_source)
                    .await;
                return;
            }
            let resolved = self.process_action(action, event, input_source).await;
            if let Some((slot, profile)) = sticky
                && resolved != Action::No
            {
                self.arm_sticky(slot, action, resolved, input_source, profile);
            }
            if is_tap {
                Timer::after_millis(10).await;
                self.input_time = released_at;
                event.pressed = false;
                self.process_action(resolved, event, input_source).await;
            }
        }
    }

    pub fn print_buffer(&self) {
        self.held_buffer
            .keys
            .iter()
            .enumerate()
            .for_each(|(i, k)| info!("\n✅Held buffer {}: {:?}, state: {:?}", i, k.source, k.state));
    }

    /// Effective modifier byte: `(held & !suppressed) | implicit`.
    pub fn resolve_modifiers(&self, pressed: bool) -> ModifierCombination {
        let mut implicit = self
            .registered
            .iter()
            .filter(|k| !k.is_held_modifier())
            .fold(ModifierCombination::new(), |acc, k| acc | k.mods);
        if self.caps_word.is_active() && pressed && self.caps_word.is_shift_current() {
            implicit |= ModifierCombination::LSHIFT;
        }
        (self.held_modifiers() & !self.suppressed_modifiers()) | implicit
    }

    /// Update a basic HID keycode (or capture it in passkey mode). Returns true when a keyboard
    /// report should be sent to the host.
    fn update_hid_keycode(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) -> bool {
        #[cfg(feature = "passkey_entry")]
        if self.passkey_entry_state.is_active() {
            use crate::channel::PASSKEY_RESPONSE;
            use crate::keyboard::passkey::PasskeyAction;

            // In passkey mode: capture on release only (prevents Enter release leaking)
            if !event.pressed {
                self.update_output(event, Output::Key(key), mods);
                match self.passkey_entry_state.handle_key(key) {
                    PasskeyAction::Submitted(passkey) => {
                        info!("[passkey] Submitting passkey");
                        PASSKEY_RESPONSE.signal(Some(passkey));
                    }
                    PasskeyAction::Cancelled => {
                        info!("[passkey] Cancelled");
                        PASSKEY_RESPONSE.signal(None);
                    }
                    _ => {
                        // Ignore other states
                    }
                }
            }
            return false;
        }

        self.update_output(event, Output::Key(key), mods);
        true
    }

    async fn process_action_keyboard_control(&mut self, keyboard_control: KeyboardAction, event: KeyboardEvent) {
        match keyboard_control {
            KeyboardAction::CapsWordToggle => {
                if event.pressed {
                    self.caps_word.toggle();
                }
            }
            KeyboardAction::ComboOn => self.combo_on = true,
            KeyboardAction::ComboOff => self.combo_on = false,
            KeyboardAction::ComboToggle => {
                if event.pressed {
                    self.combo_on = !self.combo_on;
                }
            }
            KeyboardAction::Bootloader => {
                if !event.pressed {
                    boot::jump_to_bootloader();
                }
            }
            KeyboardAction::Reboot => {
                if !event.pressed {
                    boot::reboot_keyboard();
                }
            }
            #[cfg(feature = "storage")]
            KeyboardAction::ClearEeprom => {
                // When releasing the key, reset the storage — the same operation
                // `ViaCommand::EepromReset` performs from the host side
                if !event.pressed {
                    crate::storage::reset().await;
                }
            }

            _ => warn!("KeyboardAction: {:?} is not supported yet", keyboard_control),
        }
    }

    /// Unified key execution pipeline for non-modifier `Action::Key` and `Action::KeyWithModifier`.
    /// Returns whether the caller should send a keyboard HID report.
    async fn execute_key(&mut self, key: KeyCode, mods: ModifierCombination, event: KeyboardEvent) -> bool {
        if event.pressed {
            match key {
                KeyCode::Hid(hid) => {
                    self.last_key_code = hid;
                    // Macros play on their own schedule, so their keys don't update physical press timing.
                    if hid.is_simple_key() && event.source != KeyboardEventSource::Macro {
                        self.last_press_time = self.last_press_time.max(self.input_time);
                    }
                    self.caps_word.check(hid);
                }
                _ => self.caps_word.deactivate(),
            }
        }
        let key = match key {
            KeyCode::Hid(hid) => hid
                .process_as_consumer()
                .map(KeyCode::Consumer)
                .or_else(|| hid.process_as_system_control().map(KeyCode::SystemControl))
                .unwrap_or(key),
            _ => key,
        };

        // `WM` modifiers on a consumer, system or mouse key can't ride in that key's
        // report, so they are a modifier action at this position, held around the key.
        let is_basic_keyboard_key = matches!(key, KeyCode::Hid(hid) if !hid.is_mouse_key());
        let hold_mods = !is_basic_keyboard_key && mods.into_bits() != 0;
        if hold_mods && event.pressed {
            self.update_output(event, Output::Modifier, mods);
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }
        let mut keyboard_report = false;
        let report = if let Some(report) = other_report(key, event.pressed) {
            self.update_output(event, Output::Other, ModifierCombination::new());
            Some(report)
        } else if let KeyCode::Hid(hid) = key {
            if hid.is_mouse_key() {
                // Skip `Output::Other` so a fork-observed mouse button's release stays ordered behind undecided morse keys.
                if !self.fork_reads_mouse_button(hid) {
                    self.update_output(event, Output::Other, ModifierCombination::new());
                }
                self.update_mouse(Some((hid, event)))
            } else {
                keyboard_report = self.update_hid_keycode(hid, mods, event);
                None
            }
        } else {
            warn!("KeyCode variant not supported: {:?}", key);
            None
        };
        if let Some(report) = report {
            self.send_report(report).await;
        }
        if hold_mods && !event.pressed {
            self.update_output(event, Output::Modifier, mods);
            keyboard_report = true;
        }
        keyboard_report
    }

    /// Process a mouse key event, or compute any repeat report due at the timer wakeup.
    fn update_mouse(&mut self, event: Option<(HidKeyCode, KeyboardEvent)>) -> Option<Report> {
        let now = Instant::now();
        let config = self.keymap.mouse_key_config();
        let report = self.mouse.update(event, now, config)?;
        if event.is_some() {
            self.keymap.set_mouse_buttons(report.buttons);
        }
        Some(Report::MouseReport(report))
    }

    /// Run the macro op that is due. One op per call, so `run()` handles a queued
    /// key event before the next op: the macro and the user's keys interleave.
    async fn fire_macro(&mut self) {
        if self.macro_due > Instant::now() {
            return;
        }
        let Some(op) = self.keymap.macros(|m| m.next_op()) else {
            return;
        };
        // Every op registers under the macro identity, never the trigger key's.
        let press = KeyboardEvent {
            source: KeyboardEventSource::Macro,
            pressed: true,
        };
        let release = KeyboardEvent {
            pressed: false,
            ..press
        };
        let now = Instant::now();
        let resolved = match op {
            // Held for the same 10ms as a tap-hold's tap.
            MacroOp::Tap(action) => ResolvedAction::Tap(action, press, now, now),
            MacroOp::Press(action) => ResolvedAction::Normal(action, press, now),
            MacroOp::Release(action) => ResolvedAction::Normal(action, release, now),
            // Two reports whose modifiers are the character's own shift and nothing
            // else, so held modifiers never change what a text macro types.
            MacroOp::Char(c) => {
                let (key, shift) = from_ascii(c);
                // `from_ascii` maps a byte it can't type to `No`: type nothing, but still end the text below.
                if key != HidKeyCode::No {
                    let modifiers = ModifierCombination::new().with_left_shift(shift);
                    let action = Action::Key(KeyCode::Hid(key));
                    self.input_time = now;
                    while self.stickies.release_consumers(None)
                        || self.on_sticky_press(action, KeyboardEventSource::Macro, None)
                    {
                        self.release_stickies(false, Some(modifiers)).await;
                    }
                    for pressed in [true, false] {
                        if !pressed {
                            Timer::after_millis(10).await;
                        }
                        self.update_output(
                            KeyboardEvent {
                                source: KeyboardEventSource::Macro,
                                pressed,
                            },
                            Output::Key(key),
                            ModifierCombination::new(),
                        );
                        self.send_keyboard_report(modifiers).await;
                        let release = if pressed {
                            self.on_sticky_press(action, KeyboardEventSource::Macro, Some(KeyboardEventSource::Macro))
                        } else {
                            self.stickies.release_consumers(Some(KeyboardEventSource::Macro))
                        };
                        if release {
                            self.release_stickies(false, Some(modifiers)).await;
                        }
                    }
                }
                // The text ends here
                if !matches!(self.keymap.macros(|m| m.peek_op()), Some(MacroOp::Char(_))) {
                    Timer::after_millis(10).await;
                    self.send_keyboard_report_with_resolved_modifiers(false).await;
                }
                if shift {
                    self.macro_due = Instant::now() + Duration::from_millis(10);
                }
                return;
            }
            MacroOp::Delay(ms) => {
                self.macro_due = now + Duration::from_millis(ms as u64);
                self.macro_holds_queue = false;
                return;
            }
            // The halves split at the first one; a later one does nothing.
            MacroOp::PauseForRelease => return,
        };
        self.dispatch_action(resolved).await;
    }

    /// Send the keyboard report with resolved modifiers to the host.
    pub(crate) fn send_keyboard_report_with_resolved_modifiers(&mut self, pressed: bool) -> impl Future<Output = ()> {
        let modifiers = self.resolve_modifiers(pressed);
        self.send_keyboard_report(modifiers)
    }

    /// Send the keyboard report for the held keycodes with exactly `modifiers`.
    ///
    /// Multiple slots can hold the same HID usage, but the host only tracks
    /// each usage as up or down, so duplicates are collapsed to the first slot
    /// that holds them. This keeps the shared usage down until the last holder
    /// releases it.
    fn send_keyboard_report(&mut self, modifiers: ModifierCombination) -> impl Future<Output = ()> {
        let keycodes = self.report_keycodes();
        info!(
            "Sending keyboard report, modifiers: {:?}, keycodes: {:?}",
            modifiers, keycodes
        );
        let report = KeyboardReport {
            modifier: modifiers.into_bits(),
            reserved: 0,
            leds: LedIndicatorEvent::current().0.into_bits(),
            keycodes,
        };
        self.send_report(Report::KeyboardReport(report))
    }

    fn update_output(&mut self, event: KeyboardEvent, output: Output, mods: ModifierCombination) {
        let source = event.source;
        let synthetic = matches!(source, KeyboardEventSource::Macro | KeyboardEventSource::Sticky(_));
        // `Output::Other` tracks early release in `held_buffer`; WM already holds modifiers for its source.
        if output == Output::Other
            && (synthetic
                || self
                    .registered
                    .iter()
                    .any(|k| k.source == source && k.output == Output::Modifier))
        {
            return;
        }
        let prev_mods = self.held_modifiers();
        // A macro's keys have no physical owner: a matching macro release or physical press takes them over.
        self.registered.retain(|k| match k.source {
            KeyboardEventSource::Macro => {
                !((source == KeyboardEventSource::Macro || (!synthetic && event.pressed))
                    && k.output == output
                    && (output != Output::Modifier || k.mods == mods))
            }
            _ => k.source != source,
        });
        if event.pressed {
            let full = matches!(output, Output::Key(_)) && self.keycodes().count() >= 6;
            // Other reports can release in queue order. Never drop a keyboard key for one.
            if !full
                && self.registered.is_full()
                && output != Output::Other
                && let Some(i) = self.registered.iter().position(|k| k.output == Output::Other)
            {
                self.registered.remove(i);
            }
            if full || self.registered.is_full() {
                warn!("Report full, dropped {:?}", output);
            } else {
                if output != Output::Other {
                    for k in self.registered.iter_mut().filter(|k| !k.is_held_modifier()) {
                        k.mods = ModifierCombination::new();
                    }
                }
                let key = RegisteredKey { source, output, mods };
                if key.is_held_modifier() {
                    self.fork_keep_mask |= mods;
                }
                let _ = self.registered.push(key);
            }
        }
        let cur_mods = self.held_modifiers();
        if cur_mods != prev_mods {
            publish_event(ModifierEvent { modifier: cur_mods });
        }
    }

    /// Explicit modifiers held by registered outputs.
    pub(super) fn held_modifiers(&self) -> ModifierCombination {
        self.registered
            .iter()
            .filter(|k| k.is_held_modifier())
            .fold(ModifierCombination::new(), |acc, k| acc | k.mods)
    }

    fn keycodes(&self) -> impl Iterator<Item = HidKeyCode> + '_ {
        self.registered.iter().filter_map(|k| match k.output {
            Output::Key(key) => Some(key),
            _ => None,
        })
    }

    /// Active 6KRO keycodes in press order, collapsing duplicate usages.
    pub(super) fn report_keycodes(&self) -> [u8; 6] {
        let mut keycodes = [0u8; 6];
        let mut n = 0;
        for code in self.keycodes() {
            let code = code as u8;
            if n < 6 && !keycodes[..n].contains(&code) {
                keycodes[n] = code;
                n += 1;
            }
        }
        keycodes
    }
}

fn other_report(key: KeyCode, pressed: bool) -> Option<Report> {
    match key {
        KeyCode::Consumer(c) => Some(Report::MediaKeyboardReport(MediaKeyboardReport {
            usage_id: if pressed { c.into() } else { 0 },
        })),
        KeyCode::SystemControl(s) => Some(Report::SystemControlReport(SystemControlReport {
            usage_id: if pressed { s as u8 } else { 0 },
        })),
        _ => None,
    }
}

/// Next async I/O step emitted by `next_queue_step`.
enum QueueAction {
    SendModifiers,
    ReleaseStickies {
        hide_fork_mods: bool,
        finish_fork: Option<KeyboardEventSource>,
    },
    Dispatch {
        hide_fork_mods: bool,
        action: ResolvedAction,
        finish_fork: Option<KeyboardEventSource>,
    },
}

impl QueueAction {
    fn dispatch(action: ResolvedAction) -> Self {
        Self::Dispatch {
            hide_fork_mods: false,
            action,
            finish_fork: None,
        }
    }
}
/// An action resolved by keymap/morse logic, ready to dispatch with its anchor timestamp(s).
enum ResolvedAction {
    Normal(Action, KeyboardEvent, Instant),
    Tap(Action, KeyboardEvent, Instant, Instant),
    /// A `KeyAction::Sticky` press that arms a new sticky entry with this profile.
    Sticky(Action, u8, KeyboardEvent, Instant),
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
enum Output {
    Key(HidKeyCode),
    Modifier,
    /// A consumer, system or pointer report without a keyboard slot.
    Other,
}

#[derive(Clone, Copy, Debug)]
struct RegisteredKey {
    source: KeyboardEventSource,
    output: Output,
    mods: ModifierCombination,
}

impl RegisteredKey {
    /// Whether `mods` are explicit held modifiers rather than ephemeral `KeyWithModifier` modifiers.
    fn is_held_modifier(&self) -> bool {
        self.output == Output::Modifier || matches!(self.source, KeyboardEventSource::Sticky(_))
    }
}

#[cfg(test)]
mod test;
