use core::fmt::Debug;

use embassy_futures::yield_now;
use embassy_time::{Duration, Instant, Timer, with_deadline};
use heapless::Vec;
use rmk_types::action::{Action, KeyAction, KeyboardAction};
use rmk_types::keyboard_macros::MacroOp;
use rmk_types::keycode::{ConsumerKey, HidKeyCode, KeyCode, SpecialKey, SystemControlKey, from_ascii};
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
            if let Some(input) = event
                && !self.receive_input(input).await
            {
                continue;
            }
            if event.is_none() {
                self.fire_expired().await;
            }
            self.process_queued().await;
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

    /// A key release whose triggered combos didn't all fit in the full held buffer, and when
    /// it happened
    paused_combo_release: Option<(KeyboardEventSource, Instant)>,

    /// Flow tap counts from the physical press. A combo can only be inhibited once the key resolves.
    last_press_time: Instant,
    last_press_decided: Instant,

    /// When the input being processed happened. Queued input keeps its own time.
    input_time: Instant,

    /// Last press time of the active `KeyState::Released` entry, used for flow-tap idle time.
    released_prior_press: Instant,

    /// stores the last KeyCode executed, to be repeated if the repeat key os pressed
    /// Used in repeat-key
    last_key_code: HidKeyCode,

    /// Oneshot Layer state
    osl_state: OneShotState<u8>,

    /// Expiry deadline while the oneshot layer is armed (`Single`)
    osl_deadline: Option<Instant>,

    /// Oneshot Modifier state
    osm_state: OneShotState<ModifierCombination>,

    /// Expiry deadline while the oneshot modifiers are armed (`Single`)
    osm_deadline: Option<Instant>,

    /// The pending User-key hold gesture: when it fires, and the id of the held key.
    /// Any key event cancels it.
    #[cfg(feature = "_ble")]
    user_hold: UserHold,
    /// When the latest key event arrived
    #[cfg(feature = "_ble")]
    last_input: Instant,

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

    /// Internal media report buf
    media_report: MediaKeyboardReport,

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
        Keyboard {
            keymap,
            keyboard_event_subscriber: KeyboardEvent::subscriber(),
            last_press_time: Instant::now(),
            last_press_decided: Instant::now(),
            input_time: Instant::now(),
            released_prior_press: Instant::now(),
            osl_state: OneShotState::default(),
            osl_deadline: None,
            osm_state: OneShotState::default(),
            osm_deadline: None,
            #[cfg(feature = "_ble")]
            user_hold: UserHold::None,
            #[cfg(feature = "_ble")]
            last_input: Instant::now(),
            caps_word: CapsWordState::default(),
            macro_due: Instant::from_ticks(0),
            macro_holds_queue: false,
            fork_states: [None; MAX_FORKS],
            fork_keep_mask: ModifierCombination::default(),
            held_buffer: HeldBuffer::new(),
            paused_combo_release: None,
            registered: Vec::new(),
            mouse: MouseState::new(),
            media_report: MediaKeyboardReport { usage_id: 0 },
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
    /// cleared or moved forward by `fire_expired`, otherwise `run()` busy-loops on it.
    fn next_deadline(&self) -> Option<Instant> {
        [
            self.one_shot_deadline(),
            #[cfg(feature = "_ble")]
            match self.user_hold {
                UserHold::Pending(at, _) => Some(at),
                UserHold::None => None,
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
        self.input_time = Instant::now();
        self.fire_oneshot_timeout(self.input_time).await;
        #[cfg(feature = "_ble")]
        self.fire_user_hold().await;
        self.update_mouse(None).await;
        self.fire_macro().await;
    }

    /// Process an input source's press or release.
    pub async fn process_inner(&mut self, event: KeyboardEvent) {
        if self.receive_input(event).await {
            self.process_queued().await;
        }
    }

    async fn receive_input(&mut self, event: KeyboardEvent) -> bool {
        // A User-key hold gesture needs 5s without any key event, so cancel it here.
        #[cfg(feature = "_ble")]
        {
            self.user_hold = UserHold::None;
            self.last_input = Instant::now();
        }

        // Check for mode transitions (e.g., entering/exiting passkey entry)
        #[cfg(feature = "passkey_entry")]
        self.passkey_entry_state.check_mode_transition();

        #[cfg(feature = "host_lock")]
        self.keymap.update_matrix_state(&event);

        // Report activity for sleep management
        report_activity();
        #[cfg(feature = "_ble")]
        LAST_KEY_TIMESTAMP.sender().send(Instant::now().as_secs() as u32);

        // Capture the event time once per event.
        let event_time = Instant::now();
        self.input_time = event_time;

        if let KeyboardEventSource::KeyCode(keycode) = event.source {
            self.process_key_action_normal(Action::Key(KeyCode::Hid(keycode)), event, event_time)
                .await;
            return false;
        }

        let action = self.keymap.get_action_with_layer_cache(event);
        let mut key = HeldKey::input(event, action, event_time);
        if self.combo_on && self.process_combo(key) {
            return true;
        }
        if self.held_buffer.keys.is_full() {
            // Never drop an input when the buffer is full, especially a release.
            self.process_key_action_inner(&key, event).await;
        } else {
            key.reread_layer = event.pressed;
            self.held_buffer.push(key);
        }
        true
    }

    /// Replay buffered inputs in order once the earlier key is decided.
    async fn process_queued(&mut self) {
        let mut playing = true;
        loop {
            self.resume_combo_release();
            self.held_buffer.sort_by_press_time();
            // Later input waits for it, so at most one morse key is undecided.
            let keys = &self.held_buffer.keys;
            let head = keys.iter().position(|k| k.state.is_undecided());
            // Hold queued input while a replay-started macro finishes, unless an undecided morse
            // key is active or the buffer is full.
            let was_playing = playing;
            playing = self.keymap.macros(|m| m.is_playing());
            self.macro_holds_queue = playing
                && head.is_none()
                && !keys.is_full()
                && (self.macro_holds_queue || !was_playing && keys.iter().any(|k| k.state.is_pending()));
            let front = keys.iter().position(|k| matches!(k.state, KeyState::Queued { .. }));
            // Finish combo matching before its input can interrupt a tap or be held up by its own output.
            let next = if self.macro_holds_queue {
                None
            } else if let Some(h) = head
                && !front.is_some_and(|i| matches!(keys[i].state, KeyState::Queued { combo: Some(_), .. }))
            {
                for key in &mut self.held_buffer.keys[h + 1..] {
                    key.reread_layer = true;
                }
                if self.decide_morse(h, false).await {
                    continue;
                }
                self.next_morse_input(h, front)
            } else {
                front
            };
            let keys = &self.held_buffer.keys;
            let at = next.map_or_else(Instant::now, |i| keys[i].time);
            if let Some((i, deadline)) = self.next_buffered_key().filter(|&(_, d)| d <= at) {
                self.input_time = deadline;
                let expired = keys[i];
                if expired.state == KeyState::WaitingCombo {
                    self.dispatch_combos(Some(expired));
                } else {
                    self.decide_morse(i, true).await;
                }
                continue;
            }
            self.fire_oneshot_timeout(at).await;
            let keys = &mut self.held_buffer.keys;
            let key = if let Some(index) = next {
                keys.remove(index)
            } else if head.is_some() {
                // A release can become visible during replay. Do not hold it past another decision.
                let Some(index) = keys.iter().position(|k| {
                    k.state == KeyState::queued(false)
                        && self.registered.iter().any(|r| r.source == k.source && r.report_only)
                }) else {
                    return;
                };
                keys.remove(index)
            } else {
                return;
            };
            self.input_time = key.time;
            let KeyState::Queued { pressed, combo } = key.state else {
                unreachable!()
            };
            if combo.is_some() {
                self.process_combo(key);
                continue;
            }
            let source = key.source;
            let event = KeyboardEvent { source, pressed };
            self.process_key_action_inner(&key, event).await;
        }
    }

    async fn process_key_action_inner(&mut self, key: &HeldKey, event: KeyboardEvent) {
        let source = event.source;
        let mut key_action = key.action;
        if event.pressed {
            if key.reread_layer && source.is_physical() {
                key_action = self.keymap.get_action_with_layer_cache(event);
            }
            let fork = self.resolve_fork(key_action, source);
            key_action = fork.map_or(key_action, |(_, active, _)| active.replacement);
            if let Some(i) = self.previous_morse(key, key_action) {
                // Finishing the old binding may change this press's layer.
                self.decide_morse(i, true).await;
                self.held_buffer.push(*key);
                return;
            }
            let keys = &mut self.held_buffer.keys;
            if source.is_physical()
                && let Some(next) = keys.iter_mut().find(|k| k.queued_from(source) && k.seq() > key.seq())
                && matches!(next.state, KeyState::Queued { pressed: false, .. })
            {
                next.action = key_action;
            }
            if let Some(binding) = fork {
                self.activate_fork(binding).await;
            }
        } else if let Some(fork) = self.active_fork(source) {
            key_action = fork.replacement;
        }

        match key_action {
            KeyAction::No | KeyAction::Transparent => (),
            KeyAction::Single(action) => self.process_key_action_normal(action, event, self.input_time).await,
            KeyAction::Tap(action) => self.process_key_action_tap(action, event, self.input_time).await,
            _ => self.process_key_action_morse(&key_action, event, key.order).await,
        }
        if !event.pressed {
            self.finish_fork(source).await;
        }
    }

    async fn process_key_action_normal(&mut self, action: Action, event: KeyboardEvent, decided_at: Instant) {
        publish_event_async(ActionEvent {
            action,
            keyboard_event: event,
        })
        .await;

        match action {
            Action::No => {}
            Action::Key(key) => match key {
                KeyCode::Hid(hid) => {
                    self.process_action_key(hid, ModifierCombination::new(), event, decided_at)
                        .await
                }
                // Consumer/system keys with no HID alias are dispatched directly here.
                KeyCode::Consumer(consumer) => {
                    self.process_action_consumer_control(consumer, event).await;
                    self.update_oneshot(event);
                }
                KeyCode::SystemControl(system_control) => {
                    self.process_action_system_control(system_control, event).await;
                    self.update_oneshot(event);
                }
                _ => warn!("KeyCode variant not supported: {:?}", key),
            },
            Action::LayerOn(layer_num) => self.process_action_layer_switch(layer_num, event.pressed),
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
                //report the modifier press/release in its own hid report
                self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
                self.update_osl(event);
            }
            Action::TriggerMacro(idx) => {
                let clear_osm = event.pressed
                    && matches!(self.osm_state, OneShotState::Single(_))
                    && self.keymap.one_shot_modifiers_config().activate_on_keypress;
                self.update_oneshot(event);
                if clear_osm {
                    self.send_keyboard_report_with_resolved_modifiers(false).await;
                }
                if !self.keymap.macros(|m| m.queue(idx, event.pressed)) {
                    warn!("Macro queue full, dropped macro {}", idx);
                }
            }
            Action::KeyWithModifier(key_code, modifiers) => {
                self.process_action_key(key_code, modifiers, event, decided_at).await
            }
            Action::LayerOnWithModifier(layer_num, modifiers) => {
                self.update_output(event, Output::Modifier, modifiers);
                self.process_action_layer_switch(layer_num, event.pressed);
                self.send_keyboard_report_with_resolved_modifiers(event.pressed).await
            }
            Action::OneShotLayer(l) => self.process_action_osl(l, event).await,
            Action::OneShotModifier(m) => self.process_action_osm(m, event).await,
            Action::OneShotKey(_k) => warn!("One-shot key is not supported: {:?}", action),
            Action::Light(_light_action) => warn!("Light control is not supported"),
            Action::KeyboardControl(c) => self.process_action_keyboard_control(c, event).await,
            Action::Special(special_key) => self.process_action_special(special_key, event, decided_at).await,
            Action::User(id) => self.process_user(id, event).await,
            Action::TriLayerLower => {
                // Tri-layer lower, turn layer 1 on and update layer state
                self.process_action_layer_switch(1, event.pressed);
                self.keymap.update_fn_layer_state();
            }
            Action::TriLayerUpper => {
                // Tri-layer upper, turn layer 2 on and update layer state
                self.process_action_layer_switch(2, event.pressed);
                self.keymap.update_fn_layer_state();
            }
            #[cfg(feature = "steno")]
            Action::Steno(key) => crate::state::try_send_hid_report(self.steno.on_event(key, event.pressed)),
            _ => warn!("Action variant not supported: {:?}", action),
        }
    }

    /// Tap action, send a key when the key is pressed, then release the key.
    async fn process_key_action_tap(&mut self, action: Action, mut event: KeyboardEvent, released_at: Instant) {
        debug!("TAP action: {:?}, {:?}", action, event);

        if event.pressed {
            self.process_key_action_normal(action, event, released_at).await;

            // Wait 10ms, then send release
            Timer::after_millis(10).await;

            // A one-shot it arms times out from when the tap was decided
            self.input_time = released_at;
            event.pressed = false;
            self.process_key_action_normal(action, event, released_at).await;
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

    // Process a basic keypress/release and also take care of applying one shot modifiers
    async fn process_hid_keycode(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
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
            return;
        }

        self.update_key(key, mods, event);

        self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
    }

    // Process action special keys
    async fn process_action_special(&mut self, key: SpecialKey, event: KeyboardEvent, decided_at: Instant) {
        match key {
            SpecialKey::GraveEscape => {
                let hid_keycode = if self.held_modifiers().into_bits() == 0 {
                    HidKeyCode::Escape
                } else {
                    HidKeyCode::Grave
                };
                self.process_hid_keycode(hid_keycode, ModifierCombination::new(), event)
                    .await;
            }
            SpecialKey::Repeat => {
                debug!("Repeat last key code: {:?} , {:?}", self.last_key_code, event);
                let key = self.last_key_code;
                self.process_action_key(key, ModifierCombination::new(), event, decided_at)
                    .await;
            }
            _ => warn!("SpecialKey variant not supported: {:?}", key),
        };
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

    // Process action key
    /// Universal HID keyboard-key pipeline: `Again` resolution, last-key/caps-word
    /// bookkeeping, dispatch (a `HidKeyCode` may alias to consumer/system/mouse), and one-shot post.
    async fn process_action_key(
        &mut self,
        mut key: HidKeyCode,
        mods: ModifierCombination,
        event: KeyboardEvent,
        decided_at: Instant,
    ) {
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
                self.last_press_decided = decided_at;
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
        if let Some(consumer) = key.process_as_consumer() {
            self.process_action_consumer_control(consumer, event).await;
        } else if let Some(system_control) = key.process_as_system_control() {
            self.process_action_system_control(system_control, event).await;
        } else if key.is_mouse_key() {
            if !self.fork_reads_mouse_button(key) {
                self.update_output(event, Output::Other, ModifierCombination::new());
            }
            self.update_mouse(Some((key, event))).await;
        } else {
            self.process_hid_keycode(key, mods, event).await;
        }
        if hold_mods && !event.pressed {
            self.update_output(event, Output::Modifier, mods);
            self.send_keyboard_report_with_resolved_modifiers(false).await;
        }

        if self.update_oneshot(event) && is_basic_keyboard_key {
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }
    }

    /// Process layer switch action.
    fn process_action_layer_switch(&mut self, layer_num: u8, pressed: bool) {
        // A release keeps the layer while a decided tap-hold still holds it
        let holds = |k: &HeldKey| match k.state {
            KeyState::Held { action, .. } => match action {
                Action::LayerOn(l) | Action::LayerOnWithModifier(l, _) => l == layer_num,
                Action::TriLayerLower => layer_num == 1,
                Action::TriLayerUpper => layer_num == 2,
                _ => false,
            },
            _ => false,
        };
        if pressed {
            self.keymap.activate_layer(layer_num);
        } else if !self.held_buffer.keys.iter().any(holds) {
            self.keymap.deactivate_layer(layer_num);
        }
    }

    /// Process consumer control action. Consumer control keys are keys in hid consumer page, such as media keys.
    async fn process_action_consumer_control(&mut self, key: ConsumerKey, event: KeyboardEvent) {
        self.update_output(event, Output::Other, ModifierCombination::new());
        self.media_report.usage_id = if event.pressed { key.into() } else { 0 };

        self.send_media_report().await;
    }

    /// Process system control action. System control keys are keys in system page, such as power key.
    async fn process_action_system_control(&mut self, key: SystemControlKey, event: KeyboardEvent) {
        self.update_output(event, Output::Other, ModifierCombination::new());
        self.send_report(Report::SystemControlReport(SystemControlReport {
            usage_id: if event.pressed { key as u8 } else { 0 },
        }))
        .await;
        yield_now().await;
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
            yield_now().await;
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
        match op {
            // Held for the same 10ms as a tap-hold's tap.
            MacroOp::Tap(action) => self.process_key_action_tap(action, press, Instant::now()).await,
            MacroOp::Press(action) => self.process_key_action_normal(action, press, self.input_time).await,
            MacroOp::Release(action) => self.process_key_action_normal(action, release, self.input_time).await,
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
            }
            MacroOp::Delay(ms) => {
                self.macro_due = Instant::now() + Duration::from_millis(ms as u64);
                self.macro_holds_queue = false;
            }
            // The halves split at the first one; a later one does nothing.
            MacroOp::PauseForRelease => {}
        }
    }

    /// Send the keyboard report with resolved modifiers to the host.
    pub(crate) async fn send_keyboard_report_with_resolved_modifiers(&mut self, pressed: bool) {
        let modifiers = self.resolve_modifiers(pressed);
        self.send_keyboard_report(modifiers).await;
    }

    /// Send the keyboard report for the held keycodes with exactly `modifiers`.
    ///
    /// Multiple slots can hold the same HID usage, but the host only tracks
    /// each usage as up or down, so duplicates are collapsed to the first slot
    /// that holds them. This keeps the shared usage down until the last holder
    /// releases it.
    async fn send_keyboard_report(&mut self, modifiers: ModifierCombination) {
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
        self.send_report(Report::KeyboardReport(report)).await;

        // Yield once after sending the report to channel
        yield_now().await;
    }

    /// Send media report if needed
    pub(crate) async fn send_media_report(&mut self) {
        self.send_report(Report::MediaKeyboardReport(self.media_report)).await;
        self.media_report.usage_id = 0;
        yield_now().await;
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
            let mut key = RegisteredKey {
                source,
                output,
                mods,
                report_only: output != Output::Modifier,
            };
            self.track_fork_output(&mut key);
            let _ = self.registered.push(key);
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
    /// This output can stop without changing how queued presses are interpreted.
    report_only: bool,
}

impl RegisteredKey {
    fn is_key(&self) -> bool {
        matches!(self.output, Output::Key(_))
    }
}

#[cfg(test)]
mod test;
