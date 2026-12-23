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
    ActionEvent, KeyboardEvent, KeyboardEventSource, ModifierEvent, SubscribableEvent, publish_event,
    publish_event_async,
};
use crate::hid::{KeyboardReport, Report};
use crate::keyboard::caps_word::CapsWordState;
use crate::keyboard::fork::ActiveFork;
use crate::keyboard::held_buffer::{HeldBuffer, HeldKey, KeyState};
use crate::keyboard::morse::MorseDecision;
use crate::keyboard::mouse::MouseState;
use crate::keyboard::oneshot::OneShotState;
use crate::keymap::KeyMap;
use crate::sleep::report_activity;
use crate::{MAX_FORKS, boot};

pub(crate) mod auto_mouse_layer;
mod caps_word;
pub mod combo;
pub(crate) mod fork;
pub(crate) mod held_buffer;
pub(crate) mod morse;
pub(crate) mod mouse;
pub(crate) mod oneshot;
#[cfg(feature = "_ble")]
pub(crate) mod passkey;
#[cfg(feature = "steno")]
pub(crate) mod steno;
mod user_action;

#[cfg(feature = "_ble")]
use crate::keyboard::user_action::UserHold;
#[cfg(feature = "_ble")]
use crate::state::LAST_KEY_TIMESTAMP;
use crate::state::{LOCK_LED_STATES, send_hid_report};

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
            // `with_deadline` polls the subscriber first, so a queued event is handled first.
            let event = match self.next_deadline() {
                Some(deadline) => with_deadline(deadline, self.keyboard_event_subscriber.next_message_pure())
                    .await
                    .ok(),
                None => Some(self.keyboard_event_subscriber.next_message_pure().await),
            };
            if event.is_none() {
                self.fire_expired().await;
            }
            self.process_queued(event).await;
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

    /// Timestamp of the action being executed by `process_key_action_normal` (stored on `self`
    /// rather than threaded through the nested async dispatch chain to keep task futures small).
    input_time: Instant,

    /// Last press time of the active `KeyState::Released` entry, used for flow-tap idle time.
    released_prior_press: Instant,

    /// Last HID keycode executed, replayed by the Repeat and Again keys.
    last_key_code: HidKeyCode,

    /// Oneshot Layer state
    osl_state: OneShotState<u8>,

    /// Oneshot Modifier state
    osm_state: OneShotState<ModifierCombination>,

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
            osl_state: OneShotState::default(),
            osm_state: OneShotState::default(),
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
                    KeyState::WaitingCombo => key.time + self.keymap.combo_timeout(),
                    _ => self.morse_deadline(key)?,
                };
                Some((i, deadline))
            })
            .min_by_key(|&(_, d)| d)
    }

    /// The earliest time `run()` must wake up. Every deadline returned here has to be
    /// cleared or moved forward by `fire_expired` or `process_queued`, otherwise `run()` busy-loops on it.
    fn next_deadline(&self) -> Option<Instant> {
        [
            self.one_shot_deadline(),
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

    /// Handle every deadline that is due. Each step checks its own deadline, so
    /// calling this too early does nothing.
    async fn fire_expired(&mut self) {
        if self.expire_oneshot(Instant::now()) {
            self.send_keyboard_report_with_resolved_modifiers(false).await;
        }
        #[cfg(feature = "_ble")]
        self.fire_user_hold().await;
        self.update_mouse(None).await;
        self.fire_macro().await;
    }

    /// Process an input source's press or release.
    pub async fn process_inner(&mut self, event: KeyboardEvent) {
        self.process_queued(Some(event)).await;
    }

    fn receive_input(&mut self, event: KeyboardEvent) -> Option<QueueAction> {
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

        #[cfg(feature = "host_lock")]
        self.keymap.update_matrix_state(&event);

        // Report activity for sleep management
        report_activity();

        if let KeyboardEventSource::KeyCode(keycode) = event.source {
            return Some(QueueAction::dispatch(ResolvedAction::Normal(
                Action::Key(KeyCode::Hid(keycode)),
                event,
                event_time,
            )));
        }

        let action = self.keymap.get_action_with_layer_cache(event);
        let mut key = HeldKey::input(event, action, event_time);
        if self.combo_on && self.process_combo(key, event.pressed) {
            return None;
        }
        if self.held_buffer.keys.is_full() {
            // Resolve releases and plain keys directly when the buffer is full.
            self.resolve_key(key)
        } else {
            key.reread_layer = event.pressed;
            self.held_buffer.push(key);
            None
        }
    }

    /// Replay buffered inputs in order once the earlier key is decided.
    async fn process_queued(&mut self, event: Option<KeyboardEvent>) {
        let mut step = event
            .and_then(|e| self.receive_input(e))
            .or_else(|| self.next_queue_step());
        while let Some(action) = step {
            match action {
                QueueAction::SendModifiers(pressed) => self.send_keyboard_report_with_resolved_modifiers(pressed).await,
                QueueAction::Dispatch {
                    hide_fork_mods,
                    action,
                    finish_fork,
                } => {
                    if hide_fork_mods {
                        self.send_keyboard_report_with_resolved_modifiers(true).await;
                    }
                    self.dispatch_action(action).await;
                    if let Some(source) = finish_fork
                        && self.finish_fork(source)
                    {
                        self.send_keyboard_report_with_resolved_modifiers(false).await;
                    }
                }
            }
            step = self.next_queue_step();
        }
    }

    /// Advance the press-ordered queue synchronously until the next async I/O action or idle.
    fn next_queue_step(&mut self) -> Option<QueueAction> {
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
            let front = keys.iter().position(|k| matches!(k.state, KeyState::Queued(_)));
            let next = if self.macro_holds_queue {
                None
            } else if let Some(h) = head {
                for key in &mut self.held_buffer.keys[h + 1..] {
                    key.reread_layer = true;
                }
                match self.decide_morse(h, None) {
                    MorseDecision::Pending => self.next_morse_input(h, front),
                    MorseDecision::Updated => continue,
                    MorseDecision::Dispatch(action) => return Some(QueueAction::dispatch(action)),
                }
            } else {
                front
            };
            let keys = &self.held_buffer.keys;
            let at = next.map_or_else(Instant::now, |i| keys[i].time);
            if let Some((i, deadline)) = self.next_buffered_key().filter(|&(_, d)| d <= at) {
                let expired = keys[i];
                match expired.state {
                    KeyState::WaitingCombo => self.dispatch_combos(Some(expired), deadline),
                    s if s.is_after_tap() => {
                        self.held_buffer.keys.remove(i);
                    }
                    _ => {
                        if let MorseDecision::Dispatch(action) = self.decide_morse(i, Some(deadline)) {
                            return Some(QueueAction::dispatch(action));
                        }
                    }
                }
                continue;
            }
            if self.expire_oneshot(at) {
                return Some(QueueAction::SendModifiers(false));
            }
            let keys = &mut self.held_buffer.keys;
            let key = if let Some(index) = next {
                keys.remove(index)
            } else if head.is_some()
                && let Some(index) = keys.iter().position(|k| {
                    matches!(k.state, KeyState::Queued(false))
                        && self
                            .registered
                            .iter()
                            .any(|r| r.source == k.source && r.output != Output::Modifier)
                        && !self
                            .fork_states
                            .iter()
                            .flatten()
                            .any(|f| f.source == k.source && f.hidden.into_bits() != 0)
                })
            {
                // Stopping a report output can't change how a queued press resolves, unless the release
                // restores a modifier its fork hid. Do not hold it past another decision.
                keys.remove(index)
            } else {
                return None;
            };
            if let Some(action) = self.resolve_key(key) {
                return Some(action);
            }
        }
    }

    /// Return the plain matrix HID keycode if this press should enter Auto Shift.
    fn auto_shift_key(&self, action: KeyAction, source: KeyboardEventSource) -> Option<HidKeyCode> {
        let KeyboardEventSource::Key(pos) = source else {
            return None;
        };
        let KeyAction::Single(Action::Key(KeyCode::Hid(key))) = action else {
            return None;
        };
        // Non-modifier HID keyboard keys are the contiguous range `A..=Exsel` (0x04..=0xA4),
        // excluding `Again` which aliases `SpecialKey::Repeat`.
        if HidKeyCode::A > key
            || key > HidKeyCode::Exsel
            || key == HidKeyCode::Again
            || self.held_buffer.keys.is_full()
            || !self.keymap.matches_auto_shift_key(key, pos)
        {
            return None;
        }
        let mods = self.resolve_explicit_modifiers(true);
        let mods_ok = if self.keymap.auto_shift_config().modifiers {
            !mods.left_shift() && !mods.right_shift()
        } else {
            mods.into_bits() == 0
        };
        mods_ok.then_some(key)
    }

    /// Resolve a dequeued key press/release synchronously (layer reread, forks, auto shift, morse state).
    fn resolve_key(&mut self, mut key: HeldKey) -> Option<QueueAction> {
        let KeyState::Queued(pressed) = key.state else {
            unreachable!()
        };
        let source = key.source;
        let event = KeyboardEvent { source, pressed };
        let mut key_action = key.action;
        let mut hide_fork_mods = false;
        if pressed {
            if key.reread_layer && source.is_physical() {
                key_action = self.keymap.get_action_with_layer_cache(event);
            }
            let fork = self.resolve_fork(key_action, source);
            key_action = fork.map_or(key_action, |(_, active, _)| active.replacement);
            if let Some(i) = self.previous_morse(&key, key_action) {
                // Finishing the old binding may change this press's layer.
                let decision = self.decide_morse(i, Some(key.time));
                self.held_buffer.remove_source(source);
                key.reread_layer = true;
                self.held_buffer.push(key);
                return match decision {
                    MorseDecision::Dispatch(action) => Some(QueueAction::dispatch(action)),
                    _ => None,
                };
            }
            let keys = &mut self.held_buffer.keys;
            if source.is_physical()
                && let Some(next) = keys.iter_mut().find(|k| k.queued_from(source) && k.seq() > key.seq())
                && matches!(next.state, KeyState::Queued(false))
            {
                next.action = key_action;
            }
            if let Some(binding) = fork {
                hide_fork_mods = self.activate_fork(binding);
            } else if let Some(hid) = self.auto_shift_key(key_action, source) {
                let cfg = self.keymap.auto_shift_config();
                let repeat_action = cfg
                    .repeat
                    .then(|| {
                        self.held_buffer.find_source(source).and_then(|k| {
                            let KeyState::AutoShiftRepeat(shifted) = k.state else {
                                return None;
                            };
                            (key.time.saturating_duration_since(k.time) < Duration::from_millis(cfg.timeout_ms as u64))
                                .then_some(if shifted {
                                    Action::KeyWithModifier(hid, ModifierCombination::LSHIFT)
                                } else {
                                    Action::Key(KeyCode::Hid(hid))
                                })
                        })
                    })
                    .flatten();
                self.held_buffer.remove_source(source);
                if let Some(action) = repeat_action {
                    self.held_buffer.push(HeldKey::new(
                        source,
                        key_action,
                        KeyState::Held { action, is_tap: true },
                        key.time,
                        key.order,
                    ));
                    return Some(QueueAction::dispatch(ResolvedAction::Normal(action, event, key.time)));
                }
                self.held_buffer.push(HeldKey::new(
                    source,
                    key_action,
                    KeyState::AutoShift(hid),
                    key.time,
                    key.order,
                ));
                return None;
            }
        } else if let Some(fork) = self.active_fork(source) {
            key_action = fork.replacement;
        }

        let action = if !pressed
            && let Some(i) = self
                .held_buffer
                .source_index(source)
                .filter(|&i| !self.held_buffer.keys[i].state.is_after_tap())
        {
            self.release_held_key(i, event, key.time, key.order)
        } else {
            match key_action {
                KeyAction::No | KeyAction::Transparent => None,
                KeyAction::Single(action) => Some(ResolvedAction::Normal(action, event, key.time)),
                KeyAction::Tap(action) => pressed.then_some(ResolvedAction::Tap(action, event, key.time, key.time)),
                _ if pressed => self.press_morse(&key_action, event, key.time, key.order),
                _ => None,
            }
        };
        if let Some(action) = action {
            Some(QueueAction::Dispatch {
                hide_fork_mods,
                action,
                finish_fork: (!pressed).then_some(source),
            })
        } else if hide_fork_mods {
            Some(QueueAction::SendModifiers(true))
        } else if !pressed && self.finish_fork(source) {
            Some(QueueAction::SendModifiers(false))
        } else {
            None
        }
    }

    async fn process_key_action_normal(&mut self, action: Action, event: KeyboardEvent) {
        publish_event_async(ActionEvent {
            action,
            keyboard_event: event,
        })
        .await;

        let mut report_mods = None;
        match action {
            Action::No => {}
            Action::Key(KeyCode::Hid(_)) | Action::KeyWithModifier(_, _) | Action::Special(SpecialKey::Repeat) => {
                let (key, mods) = match action {
                    Action::Key(KeyCode::Hid(key)) => (key, ModifierCombination::new()),
                    Action::KeyWithModifier(key, mods) => (key, mods),
                    _ => {
                        debug!("Repeat last key code: {:?} , {:?}", self.last_key_code, event);
                        (self.last_key_code, ModifierCombination::new())
                    }
                };
                self.process_action_key(key, mods, event).await;
            }
            // Consumer/system keys with no HID alias are dispatched directly here.
            Action::Key(key) => {
                if let Some(report) = other_report(key, event.pressed) {
                    self.send_other_report(event, report).await;
                    self.update_oneshot(event);
                } else {
                    warn!("KeyCode variant not supported: {:?}", key);
                }
            }
            Action::LayerOn(layer_num) => self.keymap.hold_layer(layer_num, event),
            Action::LayerOff(layer_num) => {
                // Turn off a layer temporarily when the key is pressed
                // Reactivate the layer after the key is released
                if event.pressed {
                    self.keymap.deactivate_layer(layer_num);
                }
            }
            Action::LayerToggle(layer_num) => {
                // Toggle a layer when the key is release
                if !event.pressed {
                    self.keymap.toggle_layer(layer_num);
                }
            }
            Action::LayerToggleOnly(layer_num) => {
                // Activate a layer and deactivate all other layers(except default layer)
                if event.pressed {
                    // Disable all layers except the default layer
                    let default_layer = self.keymap.get_default_layer();
                    let (_, _, num_layer) = self.keymap.get_keymap_config();
                    for i in 0..num_layer as u8 {
                        if i != default_layer {
                            self.keymap.deactivate_layer(i);
                        }
                    }
                    // Activate the target layer
                    self.keymap.activate_layer(layer_num);
                }
            }
            Action::DefaultLayer(layer_num) => {
                // Set the default layer
                self.keymap.set_default_layer(layer_num);
            }
            Action::PersistentDefaultLayer(layer_num) => {
                // Set the default layer and persist it so it survives a reboot
                self.keymap.set_default_layer(layer_num);
                // Persist only if the layer was valid (set_default_layer rejects out-of-range)
                #[cfg(feature = "storage")]
                if event.pressed && self.keymap.get_default_layer() == layer_num {
                    crate::storage::store_unchecked(crate::storage::schema::StorageItem::DefaultLayer(layer_num)).await;
                }
            }
            Action::Modifier(modifiers) => {
                self.update_output(event, Output::Modifier, modifiers);
                self.update_osl(event);
                report_mods = Some(event.pressed);
            }
            Action::LayerOnWithModifier(layer_num, modifiers) => {
                self.update_output(event, Output::Modifier, modifiers);
                self.keymap.hold_layer(layer_num, event);
                report_mods = Some(event.pressed);
            }
            Action::TriggerMacro(idx) => {
                let clear_osm = event.pressed
                    && self.osm_state.is_armed()
                    && self.keymap.one_shot_modifiers_config().activate_on_keypress;
                self.update_oneshot(event);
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
                report_mods = clear_osm.then_some(false);
            }
            Action::OneShotLayer(l) => self.process_action_osl(l, event),
            Action::OneShotModifier(m) => self.process_action_osm(m, event).await,
            Action::OneShotKey(_k) => warn!("One-shot key is not supported: {:?}", action),
            Action::Light(_light_action) => warn!("Light control is not supported"),
            Action::KeyboardControl(c) => self.process_action_keyboard_control(c, event).await,
            Action::Special(SpecialKey::GraveEscape) => {
                let hid_keycode = if self.held_modifiers().into_bits() == 0 {
                    HidKeyCode::Escape
                } else {
                    HidKeyCode::Grave
                };
                report_mods = self
                    .update_hid_keycode(hid_keycode, ModifierCombination::new(), event)
                    .then_some(event.pressed);
            }
            Action::Special(special_key) => warn!("SpecialKey variant not supported: {:?}", special_key),
            Action::User(id) => self.process_user(id, event).await,
            Action::TriLayerLower | Action::TriLayerUpper => {
                self.keymap
                    .hold_layer(if matches!(action, Action::TriLayerLower) { 1 } else { 2 }, event);
                self.keymap.update_fn_layer_state();
            }
            #[cfg(feature = "steno")]
            Action::Steno(key) => crate::state::try_send_hid_report(self.steno.on_event(key, event.pressed)),
            _ => warn!("Action variant not supported: {:?}", action),
        }
        if let Some(pressed) = report_mods {
            self.send_keyboard_report_with_resolved_modifiers(pressed).await;
        }
    }

    /// Execute a resolved normal or tap action, setting `self.input_time` once for the dispatch.
    /// Unpacks `resolved` synchronously before `async move` so `ResolvedAction` and `pressed_at`
    /// stay out of the task future.
    fn dispatch_action(&mut self, resolved: ResolvedAction) -> impl Future<Output = ()> {
        let (action, mut event, released_at, is_tap) = match resolved {
            ResolvedAction::Normal(action, event, at) => {
                self.input_time = at;
                (action, event, at, false)
            }
            ResolvedAction::Tap(action, event, pressed_at, released_at) => {
                self.input_time = pressed_at;
                (action, event, released_at, true)
            }
        };
        async move {
            if is_tap {
                debug!("TAP action: {:?}, {:?}", action, event);
            }
            self.process_key_action_normal(action, event).await;
            if is_tap {
                // Wait 10ms, then send release
                Timer::after_millis(10).await;

                // A one-shot it arms times out from when the tap was decided
                self.input_time = released_at;
                event.pressed = false;
                self.process_key_action_normal(action, event).await;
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

    /// Calculates the combined effect of "explicit modifiers":
    /// - registered modifiers
    /// - one-shot modifiers
    pub fn resolve_explicit_modifiers(&self, pressed: bool) -> ModifierCombination {
        self.held_modifiers() | self.one_shot_modifiers(pressed)
    }

    /// Calculates the combined effect of all modifiers:
    /// - registered (held) modifiers keys
    /// - one-shot modifiers
    /// - `KeyWithModifier` modifiers, until the next press
    /// - possible fork related modifier suppressions
    pub fn resolve_modifiers(&mut self, pressed: bool) -> ModifierCombination {
        let mut result = self.resolve_explicit_modifiers(pressed) & !self.suppressed_modifiers();

        // Apply the modifiers from registered [`Action::KeyWithModifiers`],
        // the suppression effect of forks should not apply on these
        for k in self.registered.iter().filter(|k| k.is_key()) {
            result |= k.mods;
        }

        // Apply Caps Word shift
        if self.caps_word.is_active() && pressed && self.caps_word.is_shift_current() {
            result |= ModifierCombination::new().with_left_shift(true);
        }

        result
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
                self.update_key(key, mods, event);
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

        self.update_key(key, mods, event);
        true
    }

    async fn process_action_keyboard_control(&mut self, keyboard_control: KeyboardAction, event: KeyboardEvent) {
        match keyboard_control {
            KeyboardAction::CapsWordToggle => {
                // Handle Caps Word
                if event.pressed {
                    self.caps_word.toggle();
                };
            }
            KeyboardAction::ComboOn => self.combo_on = true,
            KeyboardAction::ComboOff => self.combo_on = false,
            KeyboardAction::ComboToggle => {
                if event.pressed {
                    self.combo_on = !self.combo_on;
                }
            }
            KeyboardAction::AutoShiftOn | KeyboardAction::AutoShiftOff | KeyboardAction::AutoShiftToggle => {
                if event.pressed {
                    let was_enabled = self.keymap.auto_shift_config().enabled;
                    let enabled = match keyboard_control {
                        KeyboardAction::AutoShiftOn => true,
                        KeyboardAction::AutoShiftOff => false,
                        _ => !was_enabled,
                    };
                    if enabled != was_enabled {
                        self.keymap.set_auto_shift_enabled(enabled);
                        #[cfg(all(feature = "storage", feature = "host"))]
                        crate::storage::store_unchecked(crate::storage::schema::StorageItem::BehaviorConfig(
                            self.keymap.behavior_snapshot(),
                        ))
                        .await;
                    }
                }
            }
            KeyboardAction::Bootloader => {
                // When releasing the key, process the boot action
                if !event.pressed {
                    boot::jump_to_bootloader();
                }
            }
            KeyboardAction::Reboot => {
                // When releasing the key, process the boot action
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

    /// Universal HID keyboard-key pipeline: `Again` resolution, last-key/caps-word
    /// bookkeeping, dispatch (a `HidKeyCode` may alias to consumer/system/mouse), and one-shot post.
    async fn process_action_key(&mut self, mut key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        // Process `Again` key first.
        // Not all platform support `Again` key, so we manually repeat it for users.
        if key == HidKeyCode::Again {
            debug!("Repeat(Again) last key code: {:?} , {:?}", self.last_key_code, event);
            key = self.last_key_code;
        }

        // Pre-check
        if event.pressed {
            // Record last press time, only for the simple key. A macro plays on its own schedule,
            // so its output isn't a key press.
            if key.is_simple_key() && event.source != KeyboardEventSource::Macro {
                self.last_press_time = self.last_press_time.max(self.input_time);
            }

            // Update last key code
            if key != HidKeyCode::Again && self.last_key_code != key {
                debug!(
                    "Last key code changed from {:?} to {:?}(pressed: {:?})",
                    self.last_key_code, key, event.pressed
                );
                self.last_key_code = key;
            }

            // Check Caps Word
            self.caps_word.check(key);
        }

        // `WM` modifiers on a consumer, system or mouse key can't ride in that key's
        // report, so they are a modifier action at this position, held around the key.
        let is_basic_keyboard_key = key.is_keyboard_key();
        let hold_mods = !is_basic_keyboard_key && mods.into_bits() != 0;
        if hold_mods && event.pressed {
            self.update_output(event, Output::Modifier, mods);
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }
        if let Some(report) = key
            .process_as_consumer()
            .map(KeyCode::Consumer)
            .or_else(|| key.process_as_system_control().map(KeyCode::SystemControl))
            .and_then(|k| other_report(k, event.pressed))
        {
            self.send_other_report(event, report).await;
        } else if key.is_mouse_key() {
            // Skip `Output::Other` so a fork-observed mouse button's release stays ordered behind undecided morse keys.
            if !self.fork_reads_mouse_button(key) {
                self.update_output(event, Output::Other, ModifierCombination::new());
            }
            self.update_mouse(Some((key, event))).await;
        } else if self.update_hid_keycode(key, mods, event) {
            self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
        }
        let quick_release = self.update_oneshot(event);
        let post_report = if hold_mods && !event.pressed {
            self.update_output(event, Output::Modifier, mods);
            Some(false)
        } else {
            (quick_release && is_basic_keyboard_key).then_some(true)
        };
        if let Some(pressed) = post_report {
            self.send_keyboard_report_with_resolved_modifiers(pressed).await;
        }
    }

    /// Send a consumer or system control report, marking its source as `Output::Other`.
    fn send_other_report(&mut self, event: KeyboardEvent, report: Report) -> impl Future<Output = ()> {
        self.update_output(event, Output::Other, ModifierCombination::new());
        self.send_report(report)
    }

    /// Process a mouse key event, or fire any repeats due at the timer wakeup.
    async fn update_mouse(&mut self, event: Option<(HidKeyCode, KeyboardEvent)>) {
        let now = Instant::now();
        let config = self.keymap.mouse_key_config();
        if let Some(report) = self.mouse.update(event, now, config) {
            if event.is_some() {
                self.keymap.set_mouse_buttons(report.buttons);
            }
            self.send_report(Report::MouseReport(report)).await;
        }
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
                let modifiers = ModifierCombination::new().with_left_shift(shift);
                self.update_key(key, ModifierCombination::new(), press);
                self.send_keyboard_report(modifiers).await;
                Timer::after_millis(10).await;
                self.update_key(key, ModifierCombination::new(), release);
                self.send_keyboard_report(modifiers).await;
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
        let mut keycodes = [0u8; 6];
        let mut n = 0;
        for code in self.keycodes() {
            let code = code as u8;
            if !keycodes[..n].contains(&code) {
                keycodes[n] = code;
                n += 1;
            }
        }
        info!(
            "Sending keyboard report, modifiers: {:?}, keycodes: {:?}",
            modifiers, keycodes
        );
        let report = KeyboardReport {
            modifier: modifiers.into_bits(),
            reserved: 0,
            leds: LOCK_LED_STATES.load(core::sync::atomic::Ordering::Relaxed),
            keycodes,
        };
        self.send_report(Report::KeyboardReport(report))
    }

    fn update_key(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        if key == HidKeyCode::No && mods.into_bits() == 0 {
            return;
        }
        let output = if key.is_modifier() || key == HidKeyCode::No {
            Output::Modifier
        } else {
            Output::Key(key)
        };
        self.update_output(event, output, mods | key.to_hid_modifiers());
    }

    fn update_output(&mut self, event: KeyboardEvent, output: Output, mods: ModifierCombination) {
        let source = event.source;
        // WM already holds the source's modifiers around its non-keyboard report.
        if output == Output::Other
            && (source == KeyboardEventSource::Macro
                || self
                    .registered
                    .iter()
                    .any(|k| k.source == source && k.output == Output::Modifier))
        {
            return;
        }
        // A macro's keys have no physical owner. Any event on the same key can release them.
        self.registered.retain(|k| match k.source {
            KeyboardEventSource::Macro => k.output != output || output == Output::Modifier && k.mods != mods,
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
                return;
            }
            if output != Output::Other {
                for k in self.registered.iter_mut().filter(|k| k.is_key()) {
                    k.mods = ModifierCombination::new();
                }
            }
            if output == Output::Modifier {
                self.fork_keep_mask |= mods;
            }
            let _ = self.registered.push(RegisteredKey { source, output, mods });
        }
        if output == Output::Modifier {
            publish_event(ModifierEvent {
                modifier: self.held_modifiers(),
            });
        }
    }

    /// Modifiers held by modifier actions.
    fn held_modifiers(&self) -> ModifierCombination {
        self.registered
            .iter()
            .filter(|k| k.output == Output::Modifier)
            .fold(ModifierCombination::new(), |acc, k| acc | k.mods)
    }

    fn keycodes(&self) -> impl Iterator<Item = HidKeyCode> + '_ {
        self.registered.iter().filter_map(|k| match k.output {
            Output::Key(key) => Some(key),
            _ => None,
        })
    }

    #[cfg(test)]
    fn held_keycodes(&self) -> [HidKeyCode; 6] {
        let mut keys = [HidKeyCode::No; 6];
        for (slot, k) in keys.iter_mut().zip(self.keycodes()) {
            *slot = k;
        }
        keys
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

enum QueueAction {
    SendModifiers(bool),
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
    fn is_key(&self) -> bool {
        matches!(self.output, Output::Key(_))
    }
}

#[cfg(test)]
mod test;
