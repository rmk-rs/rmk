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

    /// Timestamp of the action being executed by `process_action` (stored on `self`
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

    /// Macro playback timing, queue hold, held slots, and text-macro modifier override
    macros: MacroState,

    /// The pending User-key hold gesture, or the latest input time while idle.
    /// Any key event cancels a pending hold.
    #[cfg(feature = "_ble")]
    user_hold: UserHold,

    /// Caps Word state machine
    caps_word: CapsWordState,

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
            macros: MacroState {
                due: Instant::from_ticks(0),
                holds_queue: false,
                holds: [None; 8],
                text_mods: None,
            },
            #[cfg(feature = "_ble")]
            user_hold: UserHold::Idle(now),
            caps_word: CapsWordState::default(),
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
            self.keymap.macros(|m| m.is_playing()).then_some(self.macros.due),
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
            if self.macros.holds_queue && (head.is_some() || keys.is_full() || !self.keymap.macros(|m| m.is_playing()))
            {
                self.macros.holds_queue = false;
            }
            let front = keys.iter().position(|k| matches!(k.state, KeyState::Queued(_)));
            let next = if self.macros.holds_queue {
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
                    KeyState::QuickTap | KeyState::EarlyFired(_) => {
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

    /// Resolve a dequeued key press/release synchronously (layer reread, forks, morse state).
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
            }
        } else if let Some(fork) = self.active_fork(source) {
            key_action = fork.replacement;
        }

        let action = match key_action {
            KeyAction::No | KeyAction::Transparent => None,
            KeyAction::Single(action) => Some(ResolvedAction::Normal(action, event, key.time)),
            KeyAction::Tap(action) => pressed.then_some(ResolvedAction::Tap(action, event, key.time, key.time)),
            _ => self.process_key_action_morse(&key_action, event, key.time, key.order),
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

    /// Resolve dynamic keys (`Again`, `Repeat`, `GraveEscape`) and collapse empty actions.
    fn resolve_action(&self, action: Action) -> Action {
        let resolved = match action {
            Action::Key(KeyCode::Hid(HidKeyCode::Again)) | Action::Special(SpecialKey::Repeat) => {
                Action::Key(KeyCode::Hid(self.last_key_code))
            }
            Action::KeyWithModifier(HidKeyCode::Again, mods) => Action::KeyWithModifier(self.last_key_code, mods),
            Action::Special(SpecialKey::GraveEscape) => {
                Action::Key(KeyCode::Hid(if self.held_modifiers().into_bits() == 0 {
                    HidKeyCode::Escape
                } else {
                    HidKeyCode::Grave
                }))
            }
            other => other,
        };
        match resolved {
            Action::Key(KeyCode::Hid(HidKeyCode::No)) => Action::No,
            Action::KeyWithModifier(HidKeyCode::No, mods) => {
                if mods.into_bits() == 0 {
                    Action::No
                } else {
                    Action::Modifier(mods)
                }
            }
            Action::Modifier(mods) if mods.into_bits() == 0 => Action::No,
            other => other,
        }
    }

    async fn process_action(&mut self, action: Action, event: KeyboardEvent) -> Action {
        let action = self.resolve_action(action);
        publish_event_async(ActionEvent {
            action,
            keyboard_event: event,
        })
        .await;

        let mut report_mods = None;
        match action {
            Action::No => {}
            Action::Key(key) => self.execute_key(key, ModifierCombination::new(), event).await,
            Action::KeyWithModifier(hid, mods) => self.execute_key(KeyCode::Hid(hid), mods, event).await,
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
            Action::DefaultLayer(layer_num) | Action::PersistentDefaultLayer(layer_num) => {
                if event.pressed {
                    self.keymap.set_default_layer(layer_num);
                    // Persist only if the layer was valid (set_default_layer rejects out-of-range)
                    #[cfg(feature = "storage")]
                    if matches!(action, Action::PersistentDefaultLayer(_))
                        && self.keymap.get_default_layer() == layer_num
                    {
                        crate::storage::store_unchecked(crate::storage::schema::StorageItem::DefaultLayer(layer_num))
                            .await;
                    }
                }
            }
            Action::Modifier(modifiers) => {
                if event.pressed {
                    self.caps_word.deactivate();
                }
                self.update_output(event, Output::Modifier, modifiers);
                self.update_osl(event);
                report_mods = Some(event.pressed);
            }
            Action::LayerOnWithModifier(layer_num, modifiers) => {
                if modifiers.into_bits() != 0 {
                    if event.pressed {
                        self.caps_word.deactivate();
                    }
                    self.update_output(event, Output::Modifier, modifiers);
                    report_mods = Some(event.pressed);
                }
                self.keymap.hold_layer(layer_num, event);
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
                    self.macros.holds_queue = true;
                }
                report_mods = clear_osm.then_some(false);
            }
            Action::OneShotLayer(l) => self.process_action_osl(l, event),
            Action::OneShotModifier(m) => self.process_action_osm(m, event).await,
            Action::OneShotKey(_k) => warn!("One-shot key is not supported: {:?}", action),
            Action::Light(_light_action) => warn!("Light control is not supported"),
            Action::KeyboardControl(c) => self.process_action_keyboard_control(c, event).await,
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
        action
    }

    /// Execute a resolved normal or tap action, setting `self.input_time` once for the dispatch.
    /// Unpacks `resolved` synchronously before `async move` so `ResolvedAction` and `pressed_at`
    /// stay out of the task future.
    fn dispatch_action(&mut self, resolved: ResolvedAction) -> impl Future<Output = ()> {
        let (mut action, mut event, released_at, is_tap) = match resolved {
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
            let pressed_action = self.process_action(action, event).await;
            if is_tap {
                action = pressed_action;
                // Wait 10ms, then send release
                Timer::after_millis(10).await;

                // A one-shot it arms times out from when the tap was decided
                self.input_time = released_at;
                event.pressed = false;
                self.process_action(action, event).await;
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
    ///
    /// Returns the character's own shift during `MacroOp::Char`.
    pub fn resolve_modifiers(&self, pressed: bool) -> ModifierCombination {
        if let Some(mods) = self.macros.text_mods {
            return mods;
        }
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
            KeyboardAction::ComboOn => {
                if event.pressed {
                    self.combo_on = true;
                }
            }
            KeyboardAction::ComboOff => {
                if event.pressed {
                    self.combo_on = false;
                }
            }
            KeyboardAction::ComboToggle => {
                if event.pressed {
                    self.combo_on = !self.combo_on;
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

    /// Unified key execution pipeline for `Action::Key` and `Action::KeyWithModifier`.
    async fn execute_key(&mut self, key: KeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        if let KeyCode::Hid(hid) = key
            && hid.is_modifier()
        {
            if event.pressed {
                self.caps_word.deactivate();
            }
            self.update_output(event, Output::Modifier, mods | hid.to_hid_modifiers());
            self.update_osl(event);
            self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
            return;
        }

        let effective = match key {
            KeyCode::Hid(h) => h
                .process_as_consumer()
                .map(KeyCode::Consumer)
                .or_else(|| h.process_as_system_control().map(KeyCode::SystemControl))
                .unwrap_or(key),
            _ => key,
        };

        if event.pressed {
            if let KeyCode::Hid(hid) = effective
                && hid.is_simple_key()
                && !matches!(event.source, KeyboardEventSource::Macro(_))
            {
                self.last_press_time = self.last_press_time.max(self.input_time);
            }
            if self.macros.text_mods.is_none() {
                if let KeyCode::Hid(hid) = key {
                    self.last_key_code = hid;
                }
                match effective {
                    KeyCode::Hid(hid) => self.caps_word.check(hid),
                    _ => self.caps_word.deactivate(),
                }
            }
        }

        // `WM` modifiers on a consumer, system or mouse key can't ride in that key's
        // report, so they are a modifier action at this position, held around the key.
        let is_basic_keyboard_key = matches!(effective, KeyCode::Hid(h) if !h.is_mouse_key());
        let hold_mods = !is_basic_keyboard_key && mods.into_bits() != 0;
        if hold_mods && event.pressed {
            self.update_output(event, Output::Modifier, mods);
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }
        match effective {
            KeyCode::Consumer(c) => {
                self.send_other_report(
                    event,
                    Report::MediaKeyboardReport(MediaKeyboardReport {
                        usage_id: if event.pressed { c.into() } else { 0 },
                    }),
                )
                .await;
            }
            KeyCode::SystemControl(s) => {
                self.send_other_report(
                    event,
                    Report::SystemControlReport(SystemControlReport {
                        usage_id: if event.pressed { s as u8 } else { 0 },
                    }),
                )
                .await;
            }
            KeyCode::Hid(hid) if hid.is_mouse_key() => {
                // Skip `Output::Other` so a fork-observed mouse button's release stays ordered behind undecided morse keys.
                if !self.fork_reads_mouse_button(hid) {
                    self.update_output(event, Output::Other, ModifierCombination::new());
                }
                self.update_mouse(Some((hid, event))).await;
            }
            KeyCode::Hid(hid) => {
                if self.update_hid_keycode(hid, mods, event) {
                    self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
                }
            }
            _ => warn!("KeyCode variant not supported: {:?}", key),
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
        if self.macros.due > Instant::now() {
            return;
        }
        let Some(op) = self.keymap.macros(|m| m.next_op()) else {
            return;
        };
        let tap_press = KeyboardEvent {
            source: KeyboardEventSource::Macro(u8::MAX),
            pressed: true,
        };
        let now = Instant::now();
        match op {
            // Held for the same 10ms as a tap-hold's tap.
            MacroOp::Tap(action) => {
                self.dispatch_action(ResolvedAction::Tap(action, tap_press, now, now))
                    .await;
            }
            MacroOp::Press(action) | MacroOp::Release(action) => {
                let pressed = matches!(op, MacroOp::Press(_));
                let (slot, target) = if pressed {
                    let slot = self
                        .macros
                        .holds
                        .iter()
                        .position(|h| h.is_some_and(|(k, _)| k == action))
                        .or_else(|| self.macros.holds.iter().position(Option::is_none))
                        .map_or(u8::MAX, |s| s as u8);
                    (slot, action)
                } else {
                    self.macros.take_hold(action)
                };
                let event = KeyboardEvent {
                    source: KeyboardEventSource::Macro(slot),
                    pressed,
                };
                self.input_time = now;
                let resolved = self.process_action(target, event).await;
                if pressed
                    && resolved != Action::No
                    && let Some(entry) = self.macros.holds.get_mut(slot as usize)
                {
                    *entry = Some((target, resolved));
                }
            }
            // Two reports whose modifiers are the character's own shift and nothing
            // else, so held modifiers never change what a text macro types.
            MacroOp::Char(c) => {
                let (key, shift) = from_ascii(c);
                self.macros.text_mods = Some(ModifierCombination::new().with_left_shift(shift));
                self.dispatch_action(ResolvedAction::Tap(Action::Key(KeyCode::Hid(key)), tap_press, now, now))
                    .await;
                self.macros.text_mods = None;
                // The text ends here
                if !matches!(self.keymap.macros(|m| m.peek_op()), Some(MacroOp::Char(_))) {
                    Timer::after_millis(10).await;
                    self.send_keyboard_report_with_resolved_modifiers(false).await;
                }
                if shift {
                    self.macros.due = Instant::now() + Duration::from_millis(10);
                }
            }
            MacroOp::Delay(ms) => {
                self.macros.due = now + Duration::from_millis(ms as u64);
                self.macros.holds_queue = false;
            }
            // The halves split at the first one; a later one does nothing.
            MacroOp::PauseForRelease => {}
        }
    }

    /// Send the keyboard report with resolved modifiers to the host.
    pub(crate) fn send_keyboard_report_with_resolved_modifiers(&mut self, pressed: bool) -> impl Future<Output = ()> {
        let modifiers = self.resolve_modifiers(pressed);
        let keycodes = self.boot_keycodes();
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
        let synthetic = matches!(source, KeyboardEventSource::Macro(_));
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
        // A user key takes over an un-released macro press of the same HID key or modifier.
        let replace = (!synthetic)
            .then(|| self.macros.take_matching_slot(output, mods))
            .flatten();
        let prev_mods = self.held_modifiers();
        self.registered
            .retain(|k| k.source != source && Some(k.source) != replace);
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
                    for k in self.registered.iter_mut().filter(|k| k.is_key()) {
                        k.mods = ModifierCombination::new();
                    }
                }
                if output == Output::Modifier {
                    self.fork_keep_mask |= mods;
                }
                let _ = self.registered.push(RegisteredKey { source, output, mods });
            }
        }
        let cur_mods = self.held_modifiers();
        if cur_mods != prev_mods {
            publish_event(ModifierEvent { modifier: cur_mods });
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

    /// Boot-protocol 6KRO keycodes in press order, collapsing duplicate usages.
    fn boot_keycodes(&self) -> [u8; 6] {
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

    #[cfg(test)]
    fn held_keycodes(&self) -> [HidKeyCode; 6] {
        let mut keys = [HidKeyCode::No; 6];
        for (slot, k) in keys.iter_mut().zip(self.keycodes()) {
            *slot = k;
        }
        keys
    }
}

/// Runtime scheduling and active hold tracking for keyboard macros.
struct MacroState {
    due: Instant,
    holds_queue: bool,
    /// Active `(trigger_key, resolved_target)` pairs for `MacroOp::Press`/`Release`.
    holds: [Option<(Action, Action)>; 8],
    text_mods: Option<ModifierCombination>,
}

impl MacroState {
    fn hold_key(action: Action) -> Action {
        match action {
            Action::KeyWithModifier(hid, _) => Action::Key(KeyCode::Hid(hid)),
            Action::LayerOnWithModifier(layer, _) => Action::LayerOn(layer),
            other => other,
        }
    }

    fn take_hold(&mut self, action: Action) -> (u8, Action) {
        let stripped = Self::hold_key(action);
        let mut fallback = None;
        for (i, entry) in self.holds.iter().enumerate() {
            if let Some((k, target)) = *entry {
                if k == action {
                    fallback = Some(i);
                    break;
                }
                if fallback.is_none() && (Self::hold_key(k) == stripped || Self::hold_key(target) == stripped) {
                    fallback = Some(i);
                }
            }
        }
        match fallback {
            Some(slot) => (slot as u8, self.holds[slot].take().unwrap().1),
            None => (u8::MAX, action),
        }
    }

    /// Take a macro slot holding only the matching standalone HID key or modifier.
    fn take_matching_slot(&mut self, output: Output, held_mods: ModifierCombination) -> Option<KeyboardEventSource> {
        let slot = self.holds.iter().position(|h| {
            h.is_some_and(|(_, target)| match (output, target) {
                (Output::Key(key), Action::Key(KeyCode::Hid(k)) | Action::KeyWithModifier(k, _)) => k == key,
                (Output::Modifier, Action::Modifier(mods)) => mods == held_mods,
                (Output::Modifier, Action::Key(KeyCode::Hid(k))) if k.is_modifier() => {
                    k.to_hid_modifiers() == held_mods
                }
                (Output::Modifier, Action::KeyWithModifier(k, mods)) if k.is_modifier() || k == HidKeyCode::No => {
                    (mods | k.to_hid_modifiers()) == held_mods
                }
                _ => false,
            })
        })?;
        self.holds[slot] = None;
        Some(KeyboardEventSource::Macro(slot as u8))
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
