use core::fmt::Debug;

use embassy_futures::yield_now;
use embassy_time::{Duration, Instant, Timer, with_deadline};
use heapless::Vec;
use rmk_types::action::{Action, KeyAction, KeyboardAction};
use rmk_types::fork::StateBits;
use rmk_types::keyboard_macros::MacroOp;
use rmk_types::keycode::{ConsumerKey, HidKeyCode, KeyCode, SpecialKey, SystemControlKey, from_ascii};
use rmk_types::led_indicator::LedIndicator;
use rmk_types::modifier::ModifierCombination;
use rmk_types::morse::{MorseMode, MorsePattern, TAP};
use rmk_types::mouse_button::MouseButtons;
use usbd_hid::descriptor::{MediaKeyboardReport, SystemControlReport};

use crate::config::behavior::Combo;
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
use crate::{MAX_COMBOS, MAX_FORKS, boot};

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

use crate::keymap::HOLD_BUFFER_SIZE;
#[cfg(feature = "_ble")]
use crate::state::LAST_KEY_TIMESTAMP;
use crate::state::{LOCK_LED_STATES, send_hid_report};

impl Runnable for Keyboard<'_> {
    /// Main keyboard processing task, it receives input devices result, processes keys.
    /// The report is sent using `send_report`.
    async fn run(&mut self) -> ! {
        embassy_futures::join::join(self.run_keyboard(), crate::sleep::run_sleep_manager())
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
            match event {
                Some(event) => self.process_inner(event).await,
                None => self.fire_expired().await,
            }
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

    /// Record the timestamp of last **simple key** press.
    /// It's used in tap-hold prior-idle-time check.
    last_press_time: Instant,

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
    user_hold: Option<(Instant, u8)>,

    /// Caps Word state machine
    caps_word: CapsWordState,

    /// When the next macro op may run.
    macro_due: Instant,

    /// The real state before fork activations is stored here
    fork_states: [Option<ActiveFork>; MAX_FORKS], // chosen replacement key of the currently triggered forks and the related modifier suppression
    fork_keep_mask: ModifierCombination, // aggregate here the explicit modifiers pressed since the last fork activations

    /// Current registered keys, ordered by the press time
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
            osl_state: OneShotState::default(),
            osl_deadline: None,
            osm_state: OneShotState::default(),
            osm_deadline: None,
            #[cfg(feature = "_ble")]
            user_hold: None,
            caps_word: CapsWordState::default(),
            macro_due: Instant::from_ticks(0),
            fork_states: [None; MAX_FORKS],
            fork_keep_mask: ModifierCombination::default(),
            held_buffer: HeldBuffer::new(),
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

    /// A copy of the buffered key that times out first: a combo key waiting for
    /// its partners, or a morse key waiting out its timeout.
    pub fn next_buffered_key(&self) -> Option<HeldKey> {
        // An Auto Shift key may have a shorter timeout than the layer-tap that buffered it.
        let has_pending_auto_shift = self
            .held_buffer
            .keys
            .iter()
            .any(|key| key.auto_shift && matches!(key.state, KeyState::Pressed(_)));
        let pending_layer = if has_pending_auto_shift {
            self.held_buffer
                .keys
                .iter()
                .filter(|key| self.is_pending_permissive_layer(key))
                .map(|key| key.press_time)
                .min()
        } else {
            None
        };
        self.held_buffer.next_timeout(|k| {
            matches!(k.state, KeyState::WaitingCombo)
                || (k.action.is_morse()
                    && matches!(
                        k.state,
                        KeyState::Pressed(_) | KeyState::Released(_) | KeyState::EarlyFired(_)
                    )
                    && !(k.auto_shift
                        && matches!(k.state, KeyState::Pressed(_))
                        && pending_layer.is_some_and(|press_time| press_time <= k.press_time)))
        })
    }

    /// The earliest time `run()` must wake up. Every deadline returned here has to be
    /// cleared or moved forward by `fire_expired`, otherwise `run()` busy-loops on it.
    fn next_deadline(&self) -> Option<Instant> {
        let buffered = self.next_buffered_key().map(|k| k.timeout_time);
        // A buffered key may still use the one-shot it was pressed under, so the
        // one-shot can only expire when the buffer is empty.
        let one_shot = if buffered.is_some() {
            None
        } else {
            [self.osm_deadline, self.osl_deadline].into_iter().flatten().min()
        };
        [
            one_shot,
            #[cfg(feature = "_ble")]
            self.user_hold.map(|(at, _)| at),
            buffered,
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
        match self.next_buffered_key() {
            // `next_deadline` hides the one-shot while a key is buffered, so at most
            // one of these two can be due.
            Some(key) => self.fire_buffered_key_timeout(key).await,
            None => self.fire_oneshot_timeout().await,
        }
        #[cfg(feature = "_ble")]
        self.fire_user_hold().await;
        self.update_mouse(None).await;
        self.fire_macro().await;
    }

    /// Resolve `key` if its timeout has passed: dispatch the combo it waits on, or
    /// hand it to the morse timeout. Only one key per call, so `run()` can handle a
    /// queued event before the next timeout.
    async fn fire_buffered_key_timeout(&mut self, key: HeldKey) {
        if key.timeout_time > Instant::now() {
            return;
        }
        match key.state {
            KeyState::WaitingCombo => {
                debug!("[Combo] Timeout, dispatch combo");
                // A timeout is not an interrupting key press: only a delayed
                // combo containing this key may fire.
                let mut timeout_event = key.event;
                timeout_event.pressed = false;
                self.trigger_delayed_combo(&key.action, timeout_event).await;

                if let Some(key) = self
                    .held_buffer
                    .remove_if(|k| k.event.source == key.event.source && k.state == KeyState::WaitingCombo)
                {
                    self.keymap.with_combo_states(|combos, states| {
                        for i in 0..MAX_COMBOS {
                            if let Some(Combo(combo)) = &combos[i]
                                && !states[i].is_triggered()
                                && combo.contains(&key.action)
                            {
                                states[i].reset();
                            }
                        }
                    });
                    self.process_key_action(&key.action, key.event, key.press_time).await;
                }
            }
            _ => {
                debug!("Buffered morse key timeout");
                self.handle_morse_timeout(&key).await;
            }
        }
    }

    /// Process an input source's press or release.
    pub async fn process_inner(&mut self, event: KeyboardEvent) {
        // A User-key hold gesture needs 5s without any key event, so cancel it here.
        #[cfg(feature = "_ble")]
        {
            self.user_hold = None;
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

        if let KeyboardEventSource::KeyCode(keycode) = event.source {
            self.process_key_action_normal(Action::Key(KeyCode::Hid(keycode)), event)
                .await;
            return;
        }

        // Capture the event time once per event and thread it through.
        let event_time = Instant::now();

        // Process key
        let key_action = &self.keymap.get_action_with_layer_cache(event);

        if !self.combo_on || self.process_combo(key_action, event, event_time).await {
            self.process_key_action(key_action, event, event_time).await
        }
    }

    /// Rewrite a plain key into its auto-shift tap-hold. Decided at press; a release
    /// keeps the press-time action so the pair matches even if the switch or modifiers changed.
    fn auto_shift(&self, action: KeyAction, event: KeyboardEvent) -> (KeyAction, bool) {
        if !event.pressed {
            return match self.held_buffer.find_source(event.source) {
                Some(k) if k.auto_shift => (k.action, true),
                _ => (action, false),
            };
        }
        if let KeyAction::Single(inner_action @ Action::Key(KeyCode::Hid(key))) = action
            && key >= HidKeyCode::A
            && !key.is_modifier()
            && key.is_keyboard_key()
            && let Some(config) = self.keymap.auto_shift_for(inner_action, event.source)
            && (config.options.with_modifiers || self.resolve_explicit_modifiers(true).into_bits() == 0)
        {
            return (
                KeyAction::TapHold(
                    inner_action,
                    Action::KeyWithModifier(key, ModifierCombination::LSHIFT),
                    config.profile,
                ),
                true,
            );
        }
        (action, false)
    }

    fn select_held_action(&self, held: &mut HeldKey, action: KeyAction) {
        let original = match held.action {
            KeyAction::TapHold(tap, _, _) if held.auto_shift => KeyAction::Single(tap),
            action => action,
        };
        // An unchanged mapping keeps the press-time modifier and Auto Shift decision.
        if action != original {
            (held.action, held.auto_shift) = self.auto_shift(action, held.event);
            if held.action.is_morse() && matches!(held.state, KeyState::Pressed(_)) {
                held.timeout_time = held.press_time + Self::morse_timeout(self.keymap, &held.action, true);
            }
        }
    }

    fn resolve_held(&self, held: &mut HeldKey) -> KeyAction {
        if held.event.source.is_physical() && !held.auto_shift && !held.layer_selected {
            self.select_held_action(held, self.keymap.get_action_with_layer_cache(held.event));
        }
        held.action
    }

    fn is_pending_permissive_layer(&self, key: &HeldKey) -> bool {
        if !matches!(
            key.state,
            KeyState::Pressed(_) | KeyState::Holding(_) | KeyState::Released(_)
        ) || !key.action.is_morse()
            || Self::tap_hold_mode(self.keymap, &key.action) != MorseMode::PermissiveHold
        {
            return false;
        }
        match key.action {
            KeyAction::TapHold(tap, hold, _) => Self::is_layer_action(tap) || Self::is_layer_action(hold),
            KeyAction::Morse(idx) => self
                .keymap
                .get_morse(idx as usize)
                .is_some_and(|morse| morse.actions.values().any(|action| Self::is_layer_action(*action))),
            _ => false,
        }
    }

    fn is_layer_action(action: Action) -> bool {
        matches!(
            action,
            Action::LayerOn(_)
                | Action::LayerOnWithModifier(..)
                | Action::LayerOff(_)
                | Action::LayerToggle(_)
                | Action::LayerToggleOnly(_)
                | Action::DefaultLayer(_)
                | Action::PersistentDefaultLayer(_)
                | Action::OneShotLayer(_)
                | Action::TriLayerLower
                | Action::TriLayerUpper
        )
    }

    fn retarget_later_keys(&mut self, resolved: &HeldKey) {
        let auto_shift_enabled = self.keymap.auto_shift_enabled();
        for index in 0..self.held_buffer.keys.len() {
            let mut key = self.held_buffer.keys[index];
            let was_auto_shift = key.auto_shift || key.layer_selected;
            if key.event.source.is_physical()
                && key.event.source != resolved.event.source
                && key.press_time >= resolved.press_time
                && matches!(key.state, KeyState::Pressed(_))
                && (was_auto_shift || auto_shift_enabled)
            {
                let (action, layer) = self.keymap.action_for_press(key.event.source);
                self.select_held_action(&mut key, action);
                if was_auto_shift || key.auto_shift {
                    self.keymap.cache_pressed_layer(key.event.source, layer);
                    key.layer_selected = true;
                    self.held_buffer.keys[index] = key;
                }
            }
        }
    }

    /// Fire the action and return what the physical release still needs to send.
    async fn fire_held_action(&mut self, key: &HeldKey, action: Action, tap: bool) -> Action {
        let tap = tap
            || (key.auto_shift && matches!(action, Action::KeyWithModifier(..)) && {
                let options = self.keymap.auto_shift_config().options;
                !options.repeat || options.no_repeat_on_hold
            });
        if tap {
            self.process_key_action_tap(action, key.event).await;
        } else {
            self.process_key_action_normal(action, key.event).await;
        }
        if Self::is_layer_action(action) {
            self.retarget_later_keys(key);
        }
        if tap { Action::No } else { action }
    }

    async fn process_key_action(&mut self, key_action: &KeyAction, event: KeyboardEvent, event_time: Instant) {
        // Combos see keymap actions as written; auto shift applies after combo matching.
        let (key_action, auto_shift) = if matches!(event.source, KeyboardEventSource::Combo(_)) {
            (*key_action, false)
        } else {
            self.auto_shift(*key_action, event)
        };
        let key_action = &key_action;

        // First, make the decision for current key and held keys
        let (decision_for_current_key, decisions) = self.make_decisions_for_keys(key_action, event);

        // Clean up early-fired keys that belong to a different position — their tap was already sent,
        // so they should not linger in the buffer when new events arrive.
        // Keys at the same position are kept to allow hold_after_tap on re-press.
        self.held_buffer
            .keys
            .retain(|k| !matches!(k.state, KeyState::EarlyFired(_)) || k.event.source == event.source);

        // Fire held keys if needed
        let (keyboard_state_updated, updated_decision_for_cur_key, release_action) = self
            .fire_held_keys(decision_for_current_key, decisions, event_time)
            .await;

        // Process current key action after all held keys are resolved
        let (key_action, auto_shift) = if let Some(action) = release_action {
            action
        } else if keyboard_state_updated && event.source.is_physical() {
            self.auto_shift(self.keymap.get_action_with_layer_cache(event), event)
        } else {
            (*key_action, auto_shift)
        };
        let key_action = &key_action;
        match updated_decision_for_cur_key {
            KeyBehaviorDecision::CleanBuffer | KeyBehaviorDecision::Release => {
                debug!("Clean buffer, then process current key normally");
                self.process_key_action_inner(key_action, event, event_time, auto_shift)
                    .await
            }
            KeyBehaviorDecision::Buffer => {
                debug!("Current key is buffered");
                if key_action.is_morse() {
                    // A morse key may already have an entry here, and the morse press path
                    // continues that pattern. Pushing would leave two entries for one key.
                    self.process_key_action_morse(key_action, event, event_time, auto_shift)
                        .await;
                } else {
                    self.held_buffer.push(HeldKey::new(
                        event,
                        *key_action,
                        false,
                        KeyState::Pressed(MorsePattern::default()),
                        event_time,
                        event_time,
                    ));
                }
            }
            KeyBehaviorDecision::Ignore => {
                debug!("Current key is ignored or not buffered, process normally: {:?}", event);
                // Process current key normally
                self.process_key_action_inner(key_action, event, event_time, auto_shift)
                    .await
            }
            KeyBehaviorDecision::FlowTap => {
                if !key_action.is_morse() || !Self::is_flow_tap_enabled(self.keymap, key_action) {
                    self.process_key_action_inner(key_action, event, event_time, auto_shift)
                        .await;
                    return;
                }

                let action = Self::action_from_pattern(self.keymap, key_action, TAP); //tap action
                self.process_key_action_normal(action, event).await;
                // Drop any existing held entry at this position (e.g. an EarlyFired entry left by
                // a previous quick tap) before inserting the new one. The held buffer assumes one
                // entry per position; without this the release handler would find the stale entry
                // first via find_source_mut, skip the release report, and leave the key stuck down.
                self.held_buffer.remove_if(|k| k.event.source == event.source);
                let now = Instant::now();
                let time_out = now + Self::morse_timeout(self.keymap, key_action, true);
                self.held_buffer.push(HeldKey::new(
                    event,
                    *key_action,
                    auto_shift,
                    KeyState::FlowTapped(action),
                    now,
                    time_out,
                ));
            }
        }
    }

    /// Fire buffered actions in press order and return the current key's updated decision.
    async fn fire_held_keys(
        &mut self,
        mut decision_for_current_key: KeyBehaviorDecision,
        decisions: Vec<(KeyboardEventSource, HeldKeyDecision), 16>,
        event_time: Instant,
    ) -> (bool, KeyBehaviorDecision, Option<(KeyAction, bool)>) {
        let mut keyboard_state_updated = false;
        let mut release_action = None;
        // Fire buffered keys
        for (source, decision) in decisions {
            // Some decisions of held keys have been made, fire those keys
            // debug!("✅ Decision for held key: {:?}: {:?}", source, decision)
            match decision {
                HeldKeyDecision::UnilateralTap | HeldKeyDecision::FlowTap => {
                    if let Some(mut held_key) = self.held_buffer.remove_if(|k| k.event.source == source) {
                        if !held_key.action.is_morse() {
                            let action = held_key.action.to_action();
                            keyboard_state_updated |= Self::is_layer_action(action);
                            self.fire_held_action(&held_key, action, matches!(held_key.action, KeyAction::Tap(_)))
                                .await;
                            continue;
                        }
                        // Unilateral tap of the held key is triggered
                        debug!("Cleaning buffered morse key due to unilateral tap or flow tap");
                        match held_key.state {
                            KeyState::Pressed(_) | KeyState::Holding(_) => {
                                // In this state pattern is not surely finished,
                                // however an other key is pressed so terminate the sequence
                                // with a tap due to UnilateralTap decision; try to resolve as is
                                let pattern = match held_key.state {
                                    KeyState::Pressed(pattern) => pattern.followed_by_tap(), // The HeldKeyDecision turned this into tap!
                                    KeyState::Holding(pattern) => pattern,
                                    _ => unreachable!(),
                                };
                                debug!("Pattern after unilateral tap or flow tap: {:?}", pattern);
                                let action = Self::action_from_pattern(self.keymap, &held_key.action, pattern);
                                keyboard_state_updated |= Self::is_layer_action(action);
                                let action = self.fire_held_action(&held_key, action, false).await;
                                held_key.state = KeyState::ProcessedButReleaseNotReportedYet(action);
                                // Push back after triggered tap
                                self.held_buffer.push(held_key);
                            }
                            KeyState::Released(pattern) => {
                                // In this state pattern is not surely finished,
                                // however an other key is pressed so terminate the sequence, try to resolve as is
                                debug!("Pattern after released, unilateral tap or flow tap: {:?}", pattern);
                                let action = Self::action_from_pattern(self.keymap, &held_key.action, pattern);
                                held_key.event.pressed = true;
                                keyboard_state_updated |= Self::is_layer_action(action);
                                self.fire_held_action(&held_key, action, true).await;
                                // The tap is fully fired, don't push it back to buffer again
                                // Removing from the held buffer is like setting to an idle state
                            }
                            _ => (),
                        }
                    }
                }
                HeldKeyDecision::PermissiveHold | HeldKeyDecision::HoldOnOtherKeyPress => {
                    if let Some(mut held_key) = self.held_buffer.remove_if(|k| k.event.source == source) {
                        let action = self.resolve_held(&mut held_key);

                        if action.is_morse() {
                            // Permissive hold of held key is triggered
                            debug!("Cleaning buffered morse key due to permissive hold or hold on other key press");
                            match held_key.state {
                                KeyState::Pressed(_) | KeyState::Holding(_) => {
                                    // In this state pattern is not surely finished,
                                    // however an other key is pressed so terminate the sequence
                                    // with a hold due to PermissiveHold/HoldOnOtherKeyPress decision; try to resolve as is
                                    let pattern = match held_key.state {
                                        KeyState::Pressed(pattern) => pattern.followed_by_hold(), // The HeldKeyDecision turned this into hold!
                                        KeyState::Holding(pattern) => pattern,
                                        _ => unreachable!(),
                                    };
                                    keyboard_state_updated = true;
                                    debug!("pattern after permissive hold: {:?}", pattern);
                                    let action = Self::action_from_pattern(self.keymap, &action, pattern);
                                    let action = self.fire_held_action(&held_key, action, false).await;
                                    held_key.state = KeyState::ProcessedButReleaseNotReportedYet(action);
                                    // Push back after triggered hold
                                    self.held_buffer.push(held_key);
                                }
                                KeyState::Released(pattern) => {
                                    debug!("pattern after released, permissive hold: {:?}", pattern);
                                    let action = Self::action_from_pattern(self.keymap, &action, pattern);
                                    held_key.event.pressed = true;
                                    keyboard_state_updated |= Self::is_layer_action(action);
                                    self.fire_held_action(&held_key, action, true).await;
                                    // The tap is fully fired, don't push it back to buffer again
                                    // Removing from the held buffer is like setting to an idle state
                                }
                                _ => (),
                            }
                        } else {
                            keyboard_state_updated = true;
                            match held_key.state {
                                KeyState::Pressed(_) | KeyState::Holding(_) => {
                                    self.process_key_action_inner(&action, held_key.event, held_key.press_time, false)
                                        .await;
                                    if Self::is_layer_action(action.to_action()) {
                                        self.retarget_later_keys(&held_key);
                                    }
                                }
                                KeyState::Released(_) => {
                                    held_key.event.pressed = true;
                                    self.fire_held_action(&held_key, action.to_action(), true).await;
                                }
                                _ => (),
                            }
                        }
                    }
                }
                HeldKeyDecision::Release => {
                    let mut resolved = false;
                    if let Some(mut held_key) = self.held_buffer.remove_if(|k| k.event.source == source) {
                        let previous_action = (held_key.action, held_key.auto_shift);
                        let key_action = self.resolve_held(&mut held_key);
                        keyboard_state_updated |= (key_action, held_key.auto_shift) != previous_action;
                        release_action = Some((key_action, held_key.auto_shift));
                        debug!("Processing current key before releasing: {:?}", held_key.event);
                        if !key_action.is_morse() {
                            match key_action {
                                KeyAction::Single(action) => {
                                    self.fire_held_action(&held_key, action, false).await;
                                }
                                KeyAction::Tap(action) => {
                                    self.fire_held_action(&held_key, action, true).await;
                                }
                                KeyAction::No => {
                                    self.process_key_action_tap(key_action.to_action(), held_key.event)
                                        .await;
                                }
                                _ => unreachable!(),
                            }
                            resolved = true;
                        } else {
                            match held_key.state {
                                KeyState::Pressed(_) | KeyState::Holding(_) => {
                                    debug!("Cleaning buffered Release key");

                                    let pattern = match held_key.state {
                                        KeyState::Pressed(pattern)
                                            if (held_key.auto_shift || held_key.layer_selected)
                                                && event_time >= held_key.timeout_time =>
                                        {
                                            pattern.followed_by_hold()
                                        }
                                        KeyState::Pressed(pattern) => pattern.followed_by_tap(),
                                        KeyState::Holding(pattern) => pattern,
                                        _ => unreachable!(),
                                    };

                                    debug!("pattern by decided tap release: {:?}", pattern);

                                    let final_action =
                                        Self::try_predict_final_action(self.keymap, &key_action, pattern);
                                    let defer_for_quick_tap = matches!(held_key.state, KeyState::Pressed(_))
                                        && !pattern.is_empty()
                                        && pattern.is_all_taps()
                                        && Self::quick_tap_window(self.keymap, &key_action, held_key.auto_shift)
                                            .is_some();
                                    if let Some(action) = final_action
                                        && !defer_for_quick_tap
                                    {
                                        debug!("tap prediction {:?} -> {:?}", pattern, action);
                                        let action = self.fire_held_action(&held_key, action, false).await;
                                        held_key.state = KeyState::ProcessedButReleaseNotReportedYet(action);
                                        resolved = true;
                                    }
                                }
                                _ => {} // For morse, the releasing will not be processed immediately, so just ignore it
                            }
                            // Push back after triggered hold
                            self.held_buffer.push(held_key);
                        }
                    }

                    // Only clean the buffer (fire buffered normal keys) when the releasing key
                    // was actually resolved. If prediction failed for a morse key, it still needs
                    // time to resolve (via gap timeout), so normal keys must stay buffered to
                    // preserve correct key ordering.
                    if resolved {
                        decision_for_current_key = KeyBehaviorDecision::CleanBuffer;
                    }
                }
                HeldKeyDecision::Normal => {
                    // Check if the normal keys in the buffer should be triggered.
                    let trigger_normal = matches!(decision_for_current_key, KeyBehaviorDecision::CleanBuffer);

                    if trigger_normal
                        && let Some(mut held_key) = self
                            .held_buffer
                            .remove_if(|k| k.event.source == source && !k.action.is_morse())
                    {
                        debug!("Cleaning buffered normal key");
                        let action = if keyboard_state_updated && held_key.event.source.is_physical() {
                            self.resolve_held(&mut held_key)
                        } else {
                            held_key.action
                        };

                        debug!("Tap Key {:?} now press down, action: {:?}", held_key.event, action);
                        self.process_key_action_inner(
                            &action,
                            held_key.event,
                            held_key.press_time,
                            held_key.auto_shift,
                        )
                        .await;
                    }
                }
                _ => (),
            }
        }
        (keyboard_state_updated, decision_for_current_key, release_action)
    }

    /// Make decisions for current key and each held key.
    ///
    /// This function iterates all held keys and makes decision for them if a special mode is triggered, such as permissive hold, etc.
    fn make_decisions_for_keys(
        &mut self,
        key_action: &KeyAction,
        event: KeyboardEvent,
    ) -> (
        KeyBehaviorDecision,
        Vec<(KeyboardEventSource, HeldKeyDecision), HOLD_BUFFER_SIZE>,
    ) {
        // Decision of current key and held keys
        let mut decision_for_current_key = KeyBehaviorDecision::Ignore;
        let mut decisions: Vec<(_, HeldKeyDecision), HOLD_BUFFER_SIZE> = Vec::new();

        // When pressing a morse key, check flow tap first.
        if event.pressed
            && key_action.is_morse()
            && Self::is_flow_tap_enabled(self.keymap, key_action)
            && self.last_press_time.elapsed() < self.keymap.morse_prior_idle_time()
        {
            // It's in key streak, trigger the first tap action
            debug!("Flow tap detected, trigger tap action for current morse key");

            decision_for_current_key = KeyBehaviorDecision::FlowTap;
        }

        // Whether the held buffer needs to be checked.
        let check_held_buffer = event.pressed
            || self
                .held_buffer
                .find_source(event.source)
                .is_some_and(|k| matches!(k.state, KeyState::Pressed(_) | KeyState::Released(_)));

        if check_held_buffer {
            // First, sort by press time
            self.held_buffer.sort_by_press_time();

            // Check all unresolved held keys, calculate their decision one-by-one
            for held_key in self
                .held_buffer
                .keys
                .iter()
                .filter(|k| matches!(k.state, KeyState::Pressed(_) | KeyState::Released(_)))
            {
                // Releasing a key is already buffered
                if !event.pressed && held_key.event.source == event.source {
                    debug!("Releasing a held key: {:?}", event);
                    let _ = decisions.push((held_key.event.source, HeldKeyDecision::Release));
                    decision_for_current_key = KeyBehaviorDecision::Release;
                    continue;
                }

                // Buffered normal keys should be added to the decision list,
                // they will be processed later according to the decision of current key
                if !held_key.action.is_morse() && matches!(held_key.state, KeyState::Pressed(_)) {
                    let _ = decisions.push((held_key.event.source, HeldKeyDecision::Normal));
                    continue;
                }

                // The remaining keys are not same as the current key, check only morse keys
                if held_key.event.source != event.source && held_key.action.is_morse() {
                    let mode = Self::tap_hold_mode(self.keymap, &held_key.action);

                    if event.pressed {
                        // The current key is being pressed

                        if decision_for_current_key == KeyBehaviorDecision::FlowTap
                            && matches!(held_key.state, KeyState::Pressed(_))
                            && Self::is_flow_tap_enabled(self.keymap, &held_key.action)
                        {
                            debug!("Flow tap triggered, resolve buffered morse key as tapping");
                            // If flow tap of current key is triggered, tapping all held keys
                            let _ = decisions.push((held_key.event.source, HeldKeyDecision::FlowTap));
                            continue;
                        }

                        // Check morse key mode
                        match mode {
                            MorseMode::PermissiveHold => {
                                // Permissive hold mode checks key releases, so push current key press into buffer.
                                decision_for_current_key = KeyBehaviorDecision::Buffer;
                            }
                            MorseMode::HoldOnOtherPress => {
                                debug!(
                                    "Trigger morse key due to hold on other key press: {:?}",
                                    held_key.action
                                );
                                let _ = decisions.push((held_key.event.source, HeldKeyDecision::HoldOnOtherKeyPress));
                                decision_for_current_key = KeyBehaviorDecision::CleanBuffer;
                            }
                            MorseMode::Normal => {
                                // Normal mode: resolve a same-hand HRM as tap on press when
                                // unilateral_tap is enabled, so the roll fires in the correct
                                // order (HRM tap first, then the new key).
                                let unilateral_tap = Self::is_unilateral_tap_enabled(self.keymap, &held_key.action);
                                if unilateral_tap
                                    && matches!(held_key.state, KeyState::Pressed(_))
                                    && let KeyboardEventSource::Key(pos1) = held_key.event.source
                                    && let KeyboardEventSource::Key(pos2) = event.source
                                {
                                    let hand1 = self.keymap.hand_at(pos1.row as usize, pos1.col as usize);
                                    let hand2 = self.keymap.hand_at(pos2.row as usize, pos2.col as usize);
                                    if hand1.is_same_side(hand2) {
                                        debug!(
                                            "Unilateral tap on press (Normal mode): resolving HRM as tap for correct roll order"
                                        );
                                        let _ = decisions.push((held_key.event.source, HeldKeyDecision::UnilateralTap));
                                        decision_for_current_key = KeyBehaviorDecision::CleanBuffer;
                                        continue;
                                    }
                                }
                            }
                        }
                    } else {
                        let unilateral_tap = Self::is_unilateral_tap_enabled(self.keymap, &held_key.action);

                        // 1. Check unilateral tap of held key
                        // Note: `decision for current key == Release` means that current held key is pressed AFTER the current releasing key,
                        // releasing a key should not trigger unilateral tap of keys which are pressed AFTER the released key
                        if unilateral_tap
                            && event.source != held_key.event.source
                            && decision_for_current_key != KeyBehaviorDecision::Release
                            && let KeyboardEventSource::Key(pos1) = held_key.event.source
                            && let KeyboardEventSource::Key(pos2) = event.source
                        {
                            let hand1 = self.keymap.hand_at(pos1.row as usize, pos1.col as usize);
                            let hand2 = self.keymap.hand_at(pos2.row as usize, pos2.col as usize);

                            if hand1.is_same_side(hand2) {
                                debug!("Unilateral tap triggered, resolve morse key as tapping");
                                let _ = decisions.push((held_key.event.source, HeldKeyDecision::UnilateralTap));
                                continue;
                            }
                        }

                        // The current key is being released, check only the held key in permissive hold mode
                        if decision_for_current_key != KeyBehaviorDecision::Release && mode == MorseMode::PermissiveHold
                        {
                            debug!("Permissive hold!");
                            // Check first current releasing key is in the buffer, AND after the current key
                            let _ = decisions.push((held_key.event.source, HeldKeyDecision::PermissiveHold));
                            decision_for_current_key = KeyBehaviorDecision::CleanBuffer;
                        }
                    }
                }
            }
        }
        (decision_for_current_key, decisions)
    }

    async fn process_key_action_inner(
        &mut self,
        original_key_action: &KeyAction,
        event: KeyboardEvent,
        event_time: Instant,
        auto_shift: bool,
    ) {
        // Start forks
        let (key_action, dropped_modifiers) = self.try_start_forks(original_key_action, event);

        // Send the modifier release in its own report. macOS may apply the key first if both share a report.
        if dropped_modifiers {
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }

        if !key_action.is_morse() {
            match key_action {
                KeyAction::No | KeyAction::Transparent => (),
                KeyAction::Single(action) => {
                    debug!("Process Single key action: {:?}, {:?}", action, event);
                    self.process_key_action_normal(action, event).await;
                }
                KeyAction::Tap(action) => self.process_key_action_tap(action, event).await,
                _ => unreachable!(),
            }
        } else {
            self.process_key_action_morse(
                &key_action,
                event,
                event_time,
                auto_shift && key_action == *original_key_action,
            )
            .await;
        }
        // Restore the modifiers the fork suppressed
        if self.try_finish_forks(event) {
            self.send_keyboard_report_with_resolved_modifiers(false).await;
        }
    }

    /// Replaces the incoming key_action if a fork is configured for that key.
    /// The replacement decision is made at key_press time, and the decision
    /// is kept until the key is released.
    /// Also returns whether the fork suppresses held modifiers.
    fn try_start_forks(&mut self, key_action: &KeyAction, event: KeyboardEvent) -> (KeyAction, bool) {
        if self.keymap.forks_is_empty() {
            return (*key_action, false);
        }

        if !event.pressed {
            // Release the replacement; the fork is deactivated after the release report is sent
            if let Some(active) = self
                .fork_states
                .iter()
                .flatten()
                .find(|active| active.source == event.source)
            {
                debug!("replace input with fork action {:?}", active);
                return (active.replacement, false);
            }
            return (*key_action, false);
        }

        let mut decision_state = StateBits {
            // "explicit modifiers" includes the effect of one-shot modifiers, held modifiers keys only
            modifiers: self.resolve_explicit_modifiers(event.pressed),
            leds: LedIndicator::from_bits(LOCK_LED_STATES.load(core::sync::atomic::Ordering::Relaxed)),
            mouse: MouseButtons::from_bits(self.mouse.buttons),
        };
        let layer_bit = 1u32.checked_shl(self.keymap.pressed_layer(event.source).into());

        let fork_states = &self.fork_states;
        let fork_keep_mask = &mut self.fork_keep_mask;
        let (replacement, chain_starter, combined_suppress) = self.keymap.with_forks(|forks| {
            let mut triggered_forks = [false; MAX_FORKS]; // used to avoid loops
            let mut chain_starter: Option<usize> = None;
            let mut combined_suppress = ModifierCombination::default();
            let mut replacement = *key_action;

            'bind: loop {
                for (i, fork) in forks.iter().enumerate() {
                    if !triggered_forks[i]
                        && fork_states[i].is_none()
                        && fork.trigger == replacement
                        && (fork.layers == u32::MAX || layer_bit.is_some_and(|bit| fork.layers & bit != 0))
                    {
                        let decision = (fork.match_any & decision_state) != StateBits::default()
                            && (fork.match_none & decision_state) == StateBits::default();

                        if !decision && fork.negative_output == KeyAction::Transparent {
                            continue;
                        }

                        replacement = if decision {
                            fork.positive_output
                        } else {
                            fork.negative_output
                        };

                        let suppress = fork.match_any.modifiers & !fork.kept_modifiers;

                        combined_suppress |= suppress;

                        // Reduce the previously aggregated keeps with the match_any mask
                        // (since this is the expected behavior in most cases)
                        *fork_keep_mask &= !fork.match_any.modifiers;

                        // Then add the user defined keeps (if any)
                        *fork_keep_mask |= fork.kept_modifiers;

                        if chain_starter.is_none() {
                            chain_starter = Some(i);
                        }

                        if fork.bindable {
                            // If this fork is bindable look for other not yet activated forks,
                            // which can be triggered by that the current replacement key
                            triggered_forks[i] = true; // Avoid triggering the same fork again -> no infinite loops either

                            // For the next fork evaluations, update the decision state
                            // with the suppressed modifiers
                            decision_state.modifiers &= !suppress;
                            continue 'bind;
                        }

                        //return final decision is ready
                        break 'bind;
                    }
                }

                // No (more) forks were triggered, so we are done
                break 'bind;
            }

            (replacement, chain_starter, combined_suppress)
        });

        if let Some(initial) = chain_starter {
            // After the initial fork triggered, we have switched to "bind mode".
            // The later triggered forks will not really activate, only update
            // the replacement decision and modifier suppressions of the initially
            // triggered fork, which is here marked as active:
            self.fork_states[initial] = Some(ActiveFork {
                replacement,
                suppress: combined_suppress,
                source: event.source,
            });
        }

        // Modifiers the replacement adds back are not dropped
        let readded = match replacement {
            KeyAction::Single(Action::KeyWithModifier(_, modifiers)) => modifiers,
            _ => ModifierCombination::default(),
        };
        let held = self.resolve_explicit_modifiers(event.pressed);
        let dropped = held & combined_suppress & !self.fork_keep_mask & !readded;

        // No (or no more) forks were triggered, so we are done
        (replacement, dropped.into_bits() != 0)
    }

    // Release of forked key must deactivate the fork
    // (explicit modifier suppressing effect will be stopped only AFTER the release hid report is sent)
    // Returns whether the resolved modifiers changed
    fn try_finish_forks(&mut self, event: KeyboardEvent) -> bool {
        let modifiers_before = self.resolve_modifiers(false);
        if !event.pressed {
            for fork_state in self.fork_states.iter_mut() {
                if fork_state.is_some_and(|active| active.source == event.source) {
                    *fork_state = None;
                }
            }
        }
        self.resolve_modifiers(false) != modifiers_before
    }

    /// Trigger a combo that is delayed(if exists).
    ///
    /// A combo is delayed when it's **triggered** but it's a "subset" of another combo, like combo "asd" and combo "asdf".
    /// When "asd" is pressed, combo "asd" is delayed due to there's "asdf" combo. The delayed combo will be triggered when:
    /// - Timeout
    /// - Any of the key in the delayed combo is released
    /// - Current delayed combos are interrupted
    ///
    /// When multiple combos are delayed, this function will only trigger the longest one, for example,
    /// combo "as", "sd" and "asd" are delayed, this function will only trigger "asd", and clear the combo state of "as"/"sd"
    ///
    /// If the full combo("asdf") is triggered, the delayed combo will be cleared without triggering it.
    ///
    /// Parameters:
    /// - `key_action`: The action of the key that triggered this function
    /// - `event`: The keyboard event. When pressing (interrupting), trigger any delayed combo.
    ///   When releasing, only trigger combos that contain the key_action.
    async fn trigger_delayed_combo(&mut self, key_action: &KeyAction, event: KeyboardEvent) {
        let delayed = self.keymap.with_combo_states(|combos, states| {
            (0..MAX_COMBOS)
                .filter_map(|i| {
                    let Combo(c) = combos[i].as_ref()?;
                    (states[i].is_pending(c) && (event.pressed || c.contains(key_action))).then_some((c.size(), i))
                })
                .max_by_key(|&(size, _)| size)
                .map(|(_, i)| i)
        });
        if let Some(idx) = delayed {
            self.fire_combo(idx, Instant::now()).await;
        }
    }

    /// Fire the combo `idx`:
    /// - drop the chord keys from the held buffer
    /// - reset the combos it shadows
    /// - dispatch its output
    async fn fire_combo(&mut self, idx: usize, at: Instant) {
        let Some((output, chord)) = self.keymap.with_combo_states(|combos, states| {
            let Combo(c) = combos.get(idx)?.as_ref()?;
            Some((states.get_mut(idx)?.trigger(c), c.actions.clone()))
        }) else {
            return;
        };
        debug!("[Combo] {:?} triggered", output);
        self.held_buffer
            .keys
            .retain(|item| item.state != KeyState::WaitingCombo || !chord.contains(&item.action));
        self.reset_shadowed_combos(&chord);
        self.process_key_action(&output, KeyboardEvent::combo(idx as u8, true), at)
            .await;
    }

    // Reset combos shadowed by a just-triggered combo: any *other* combo that is
    // fully pressed but not yet triggered and shares at least one key with the
    // triggered combo.
    fn reset_shadowed_combos(&mut self, triggered_actions: &[KeyAction]) {
        self.keymap.with_combo_states(|combos, states| {
            for i in 0..MAX_COMBOS {
                if let Some(Combo(c)) = &combos[i]
                    && states[i].is_pending(c)
                    && c.actions.iter().any(|a| triggered_actions.contains(a))
                {
                    info!("Resetting shadowed combo: {:?}", c);
                    states[i].reset();
                }
            }
        });
    }

    /// Handle combos before the key is processed, returns `true` if the key
    /// should still be processed as a normal key.
    async fn process_combo(&mut self, key_action: &KeyAction, event: KeyboardEvent, event_time: Instant) -> bool {
        let current_layer = self.keymap.active_layer();

        // First, when releasing a key, check whether there's untriggered combo, if so, triggerer it first
        if !event.pressed {
            self.trigger_delayed_combo(key_action, event).await;
        }

        // If this is a re-press of a key belonging to an already-triggered combo
        // (the user released one chord key and pressed it again while the other
        // is still down), reassert its bit in the combo state and swallow the
        // press: its release is consumed by the combo below, so dispatching the
        // press would leave the key stuck on the host.
        if event.pressed {
            let reasserted = self.keymap.with_combo_states(|combos, states| {
                let mut any = false;
                for i in 0..MAX_COMBOS {
                    if let Some(Combo(c)) = &combos[i] {
                        any |= states[i].reassert_if_triggered(c, key_action);
                    }
                }
                any
            });
            if reasserted {
                debug!("[Combo] re-press of triggered-combo key swallowed: {:?}", key_action);
                return false;
            }
        }
        // Combo idle cooldown: skip combo recording if within idle window
        // Equivalent to ZMK's require-prior-idle-ms. Key still dispatches normally.
        let skip_combo = event.pressed
            && self
                .keymap
                .combo_prior_idle_time()
                .is_some_and(|idle_time| self.last_press_time.elapsed() < idle_time);

        let max_size_of_updated_combo = if skip_combo {
            0
        } else {
            self.keymap.with_combo_states(|combos, states| {
                let mut max_size = 0;
                for i in 0..MAX_COMBOS {
                    if let Some(Combo(c)) = &combos[i]
                        && states[i].update(c, key_action, event, current_layer)
                    {
                        info!("Updated combo: {:?}", c);
                        max_size = max_size.max(c.size());
                    }
                }
                max_size
            })
        };

        if event.pressed && max_size_of_updated_combo > 0 {
            // If the max_size > 0, there's at least one combo is updated
            self.held_buffer.push(HeldKey::new(
                event,
                *key_action,
                false,
                KeyState::WaitingCombo,
                event_time,
                event_time + self.keymap.combo_timeout(),
            ));

            // Only one combo is updated, and triggered
            let triggered = self.keymap.with_combo_states(|combos, states| {
                (0..MAX_COMBOS).find(|&i| {
                    combos[i]
                        .as_ref()
                        .is_some_and(|Combo(c)| states[i].is_pending(c) && c.size() == max_size_of_updated_combo)
                })
            });
            if let Some(idx) = triggered {
                self.fire_combo(idx, event_time).await;
            }
            false
        } else {
            // No combo is updated, dispatch combos
            if !event.pressed {
                info!("Releasing keys in combo: {:?} {:?}", event, key_action);

                // Overlapping triggered combos can each fully release on the same key
                // (e.g. `M+,` and `,+.` both sharing Comma), so collect every combo
                // output that unwinds — not just the first — otherwise the others
                // stay stuck on the host.
                let mut combo_outputs: Vec<(u8, KeyAction), MAX_COMBOS> = Vec::new();
                let mut releasing_triggered_combo = false;

                self.keymap.with_combo_states(|combos, states| {
                    for i in 0..MAX_COMBOS {
                        let Some(Combo(combo)) = &combos[i] else { continue };
                        if combo.contains(key_action) {
                            // Releasing a combo key in triggered combo
                            releasing_triggered_combo |= states[i].is_triggered();
                            info!("[Combo] releasing: {:?}", combo);

                            // Release the combo key, check whether the combo is fully released
                            if states[i].update_released(combo, key_action) {
                                debug!("[Combo] {:?} is released", combo.output);
                                let _ = combo_outputs.push((i as u8, combo.output));
                            }
                        }
                    }
                });

                // Releasing a triggered combo: release every combo output whose combo
                // fully unwound, in iteration order. A partial release (combo output
                // still held) consumes the event without sending anything.
                if releasing_triggered_combo {
                    for (idx, output) in &combo_outputs {
                        self.process_key_action(output, KeyboardEvent::combo(*idx, false), event_time)
                            .await;
                    }
                    return false;
                }
            }

            // When no key is updated(the combo is interruptted), or a key is released,
            self.dispatch_combos(key_action, event).await;
            true
        }
    }

    // Dispatch combo keys buffered in the held buffer when the combo isn't being triggered.
    async fn dispatch_combos(&mut self, key_action: &KeyAction, event: KeyboardEvent) {
        self.trigger_delayed_combo(key_action, event).await;

        // Dispatch every waiting key, earliest press first. Dispatching one key can
        // remove and re-push others, so look the next one up again instead of
        // reusing an index.
        while let Some(i) = self
            .held_buffer
            .keys
            .iter()
            .enumerate()
            .filter(|(_, k)| k.state == KeyState::WaitingCombo)
            .min_by_key(|(_, k)| k.press_time)
            .map(|(i, _)| i)
        {
            let key = self.held_buffer.keys.remove(i);
            debug!("[Combo] Dispatching combo: {:?}", key);
            self.process_key_action(&key.action, key.event, key.press_time).await;
        }

        // Keep triggered combos intact so their releases can still be matched.
        self.keymap.with_combo_states(|_, states| {
            for state in states {
                if !state.is_triggered() {
                    state.reset();
                }
            }
        });
    }

    async fn process_key_action_normal(&mut self, action: Action, event: KeyboardEvent) {
        publish_event_async(ActionEvent {
            action,
            keyboard_event: event,
        })
        .await;

        match action {
            Action::No => {}
            Action::Key(key) => match key {
                KeyCode::Hid(hid) => self.process_action_key(hid, ModifierCombination::new(), event).await,
                // Consumer/system keys with no HID alias are dispatched directly here.
                KeyCode::Consumer(consumer) => {
                    self.process_action_consumer_control(consumer, event).await;
                    self.update_osm(event);
                    self.update_osl(event);
                }
                KeyCode::SystemControl(system_control) => {
                    self.process_action_system_control(system_control, event).await;
                    self.update_osm(event);
                    self.update_osl(event);
                }
                _ => warn!("KeyCode variant not supported: {:?}", key),
            },
            Action::LayerOn(layer_num) => self.process_action_layer_switch(layer_num, event),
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
                if event.pressed {
                    self.register_key(HidKeyCode::No, modifiers, event);
                } else {
                    self.unregister_key(HidKeyCode::No, modifiers, event);
                }
                //report the modifier press/release in its own hid report
                self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
                self.update_osl(event);
            }
            Action::TriggerMacro(idx) => {
                if !self.keymap.macros(|m| m.queue(idx, event.pressed)) {
                    warn!("Macro queue full, dropped macro {}", idx);
                }
            }
            Action::KeyWithModifier(key_code, modifiers) => self.process_action_key(key_code, modifiers, event).await,
            Action::LayerOnWithModifier(layer_num, modifiers) => {
                if event.pressed {
                    self.register_key(HidKeyCode::No, modifiers, event);
                } else {
                    self.unregister_key(HidKeyCode::No, modifiers, event);
                }
                self.process_action_layer_switch(layer_num, event);
                self.send_keyboard_report_with_resolved_modifiers(event.pressed).await
            }
            Action::OneShotLayer(l) => {
                self.process_action_osl(l, event).await;
                // Process OSM to avoid the OSL state stuck when an OSL is followed by an OSM
                self.update_osm(event);
            }
            Action::OneShotModifier(m) => {
                self.process_action_osm(m, event).await;
                // Process OSL to avoid the OSM state stuck when an OSM is followed by an OSL
                self.update_osl(event);
            }
            Action::OneShotKey(_k) => warn!("One-shot key is not supported: {:?}", action),
            Action::Light(_light_action) => warn!("Light control is not supported"),
            Action::KeyboardControl(c) => self.process_action_keyboard_control(c, event).await,
            Action::Special(special_key) => self.process_action_special(special_key, event).await,
            Action::User(id) => self.process_user(id, event).await,
            Action::TriLayerLower => {
                // Tri-layer lower, turn layer 1 on and update layer state
                self.process_action_layer_switch(1, event);
                self.keymap.update_fn_layer_state();
            }
            Action::TriLayerUpper => {
                // Tri-layer upper, turn layer 2 on and update layer state
                self.process_action_layer_switch(2, event);
                self.keymap.update_fn_layer_state();
            }
            #[cfg(feature = "steno")]
            Action::Steno(key) => crate::state::try_send_hid_report(self.steno.on_event(key, event.pressed)),
            _ => warn!("Action variant not supported: {:?}", action),
        }
    }

    /// Tap action, send a key when the key is pressed, then release the key.
    async fn process_key_action_tap(&mut self, action: Action, mut event: KeyboardEvent) {
        debug!("TAP action: {:?}, {:?}", action, event);

        if event.pressed {
            self.process_key_action_normal(action, event).await;

            // Wait 10ms, then send release
            Timer::after_millis(10).await;

            event.pressed = false;
            self.process_key_action_normal(action, event).await;
        }
    }

    pub fn print_buffer(&self) {
        self.held_buffer
            .keys
            .iter()
            .enumerate()
            .for_each(|(i, k)| info!("\n✅Held buffer {}: {:?}, state: {:?}", i, k.event, k.state));
    }

    /// Calculates the combined effect of "explicit modifiers":
    /// - registered modifiers
    /// - one-shot modifiers
    pub fn resolve_explicit_modifiers(&self, pressed: bool) -> ModifierCombination {
        // if a one-shot modifier is active, decorate the hid report of keypress with those modifiers
        let mut result = self.held_modifiers();

        // OneShotState::Held keeps the temporary modifiers active until the key is released
        if pressed {
            if let Some(osm) = self.osm_state.value() {
                result |= *osm;
            }
        } else if let OneShotState::Held(osm) = self.osm_state {
            // One shot modifiers usually "released" together with the key release,
            // except when oneshot is in "held mode" (to allow Alt+Tab like use cases)
            // In this later case Held -> None state change will report
            // the "modifier released" change in a separate hid report
            result |= osm;
        };

        result
    }

    /// Calculates the combined effect of all modifiers:
    /// - registered (held) modifiers keys
    /// - one-shot modifiers
    /// - `KeyWithModifier` modifiers, until the next press
    /// - possible fork related modifier suppressions
    pub fn resolve_modifiers(&mut self, pressed: bool) -> ModifierCombination {
        // "explicit" modifiers: one-shot modifier, registered held modifiers:
        let mut result = self.resolve_explicit_modifiers(pressed);

        // The triggered forks suppress the 'match_any' modifiers automatically
        // unless they are configured as the 'kept_modifiers'
        let mut fork_suppress = ModifierCombination::default();
        for fork_state in self.fork_states.iter().flatten() {
            fork_suppress |= fork_state.suppress;
        }

        // Some of these suppressions could have been canceled after the fork activation
        // by "explicit" modifier key presses - fork_keep_mask collects these:
        fork_suppress &= !self.fork_keep_mask;

        // Execute the remaining suppressions
        result &= !fork_suppress;

        // Apply the modifiers from registered [`Action::KeyWithModifiers`],
        // the suppression effect of forks should not apply on these
        for k in self.registered.iter().filter(|k| k.keycode != HidKeyCode::No) {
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
                self.unregister_key(key, mods, event);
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

        if event.pressed {
            self.register_key(key, mods, event);
        } else {
            self.unregister_key(key, mods, event);
        }

        self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
    }

    // Process action special keys
    async fn process_action_special(&mut self, key: SpecialKey, event: KeyboardEvent) {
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
                self.process_action_key(key, ModifierCombination::new(), event).await;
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
            // Press only; acting on release too would undo it.
            KeyboardAction::ComboOn if event.pressed => self.combo_on = true,
            KeyboardAction::ComboOff if event.pressed => self.combo_on = false,
            KeyboardAction::ComboToggle if event.pressed => self.combo_on = !self.combo_on,
            KeyboardAction::AutoShiftOn | KeyboardAction::AutoShiftOff | KeyboardAction::AutoShiftToggle
                if event.pressed =>
            {
                let enabled = match keyboard_control {
                    KeyboardAction::AutoShiftOn => true,
                    KeyboardAction::AutoShiftOff => false,
                    _ => !self.keymap.auto_shift_enabled(),
                };
                self.keymap.set_auto_shift_enabled(enabled);
                #[cfg(feature = "storage")]
                crate::storage::store_unchecked(crate::storage::schema::StorageItem::BehaviorConfig(
                    self.keymap.behavior_snapshot(),
                ))
                .await;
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
    async fn process_action_key(&mut self, mut key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        // Process `Again` key first.
        // Not all platform support `Again` key, so we manually repeat it for users.
        if key == HidKeyCode::Again {
            debug!("Repeat(Again) last key code: {:?} , {:?}", self.last_key_code, event);
            key = self.last_key_code;
        }

        // Pre-check
        if event.pressed {
            // Record last press time, only for the simple key
            if key.is_simple_key() {
                self.last_press_time = Instant::now();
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
            self.register_key(HidKeyCode::No, mods, event);
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }
        if let Some(consumer) = key.process_as_consumer() {
            self.process_action_consumer_control(consumer, event).await;
        } else if let Some(system_control) = key.process_as_system_control() {
            self.process_action_system_control(system_control, event).await;
        } else if key.is_mouse_key() {
            self.update_mouse(Some((key, event))).await;
        } else {
            self.process_hid_keycode(key, mods, event).await;
        }
        if hold_mods && !event.pressed {
            self.unregister_key(HidKeyCode::No, mods, event);
            self.send_keyboard_report_with_resolved_modifiers(false).await;
        }

        // Consume any pending one-shot; on quick-release of a basic key, re-send the report.
        let quick_release = self.keymap.one_shot_modifiers_config().quick_release;
        let osm_consumed = self.update_osm(event);
        if quick_release && osm_consumed && is_basic_keyboard_key && event.pressed {
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }
        self.update_osl(event);
    }

    /// Process layer switch action.
    fn process_action_layer_switch(&mut self, layer_num: u8, event: KeyboardEvent) {
        // Change layer state only when the key's state is changed
        if event.pressed {
            self.keymap.activate_layer(layer_num);
        } else {
            self.keymap.deactivate_layer(layer_num);
        }
    }

    /// Process consumer control action. Consumer control keys are keys in hid consumer page, such as media keys.
    async fn process_action_consumer_control(&mut self, key: ConsumerKey, event: KeyboardEvent) {
        self.media_report.usage_id = if event.pressed { key.into() } else { 0 };

        self.send_media_report().await;
    }

    /// Process system control action. System control keys are keys in system page, such as power key.
    async fn process_action_system_control(&mut self, key: SystemControlKey, event: KeyboardEvent) {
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
            MacroOp::Tap(action) => self.process_key_action_tap(action, press).await,
            MacroOp::Press(action) => self.process_key_action_normal(action, press).await,
            MacroOp::Release(action) => self.process_key_action_normal(action, release).await,
            // Two reports whose modifiers are the character's own shift and nothing
            // else, so held modifiers never change what a text macro types.
            MacroOp::Char(c) => {
                let (key, shift) = from_ascii(c);
                let modifiers = ModifierCombination::new().with_left_shift(shift);
                self.register_key(key, ModifierCombination::new(), press);
                self.send_keyboard_report(modifiers).await;
                Timer::after_millis(10).await;
                self.unregister_key(key, ModifierCombination::new(), release);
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
            MacroOp::Delay(ms) => self.macro_due = Instant::now() + Duration::from_millis(ms as u64),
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
        for k in self.registered.iter().filter(|k| k.keycode != HidKeyCode::No) {
            let code = k.keycode as u8;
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

    /// Register a pressed key.
    fn register_key(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        if key == HidKeyCode::No && mods.into_bits() == 0 {
            return;
        }
        let key = RegisteredKey::new(event.source, key, mods);
        // A press repeated without a release (a lost release, or a macro pressing a
        // key twice) replaces the old entry.
        self.registered.retain(|k| !k.matches(&key));
        // The boot report has six keycode slots.
        let keys = self.registered.iter().filter(|k| k.keycode != HidKeyCode::No).count();
        if (key.keycode != HidKeyCode::No && keys >= 6) || self.registered.is_full() {
            warn!("Keyboard report full, dropped {:?}", key.keycode);
        } else {
            // `KeyWithModifier` modifiers apply only until the next press.
            for k in self.registered.iter_mut().filter(|k| k.keycode != HidKeyCode::No) {
                k.mods = ModifierCombination::new();
            }
            let _ = self.registered.push(key);
            if key.keycode == HidKeyCode::No {
                // A modifier pressed after a fork fired is not suppressed by it.
                self.fork_keep_mask |= key.mods;
                publish_event(ModifierEvent {
                    modifier: self.held_modifiers(),
                });
            }
        }
    }

    /// Unregister a released key.
    fn unregister_key(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        let key = RegisteredKey::new(event.source, key, mods);
        self.registered.retain(|k| !k.matches(&key));
        if key.keycode == HidKeyCode::No {
            publish_event(ModifierEvent {
                modifier: self.held_modifiers(),
            });
        }
    }

    /// Modifiers held by modifier actions.
    fn held_modifiers(&self) -> ModifierCombination {
        self.registered
            .iter()
            .filter(|k| k.keycode == HidKeyCode::No)
            .fold(ModifierCombination::new(), |acc, k| acc | k.mods)
    }

    /// The keycode slots of the keyboard report, in press order.
    #[cfg(test)]
    fn held_keycodes(&self) -> [HidKeyCode; 6] {
        let mut keys = [HidKeyCode::No; 6];
        let held = self.registered.iter().filter(|k| k.keycode != HidKeyCode::No);
        for (slot, k) in keys.iter_mut().zip(held) {
            *slot = k.keycode;
        }
        keys
    }
}

#[derive(Clone, Copy, Debug)]
struct RegisteredKey {
    /// The source of the registered key.
    source: KeyboardEventSource,
    /// Pressed keycode, `No` for a modifier action.
    keycode: HidKeyCode,
    /// A modifier action's modifiers, or a `KeyWithModifier` key's.
    mods: ModifierCombination,
}

impl RegisteredKey {
    /// A modifier keycode counts as a modifier action.
    fn new(source: KeyboardEventSource, key: HidKeyCode, mods: ModifierCombination) -> Self {
        Self {
            source,
            keycode: if key.is_modifier() { HidKeyCode::No } else { key },
            mods: mods | key.to_hid_modifiers(),
        }
    }

    /// Whether `event` refers to this entry. A macro's keys belong to nobody, so
    /// any event on the same key refers to them.
    fn matches(&self, event: &RegisteredKey) -> bool {
        // `KeyWithModifier` modifiers don't identify a key; a modifier action's modifiers do.
        let same_key = self.keycode == event.keycode && (self.keycode != HidKeyCode::No || self.mods == event.mods);
        match self.source {
            KeyboardEventSource::Macro => same_key,
            _ => self.source == event.source,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum KeyBehaviorDecision {
    // Clean holding buffer due to permissive hold is triggered
    CleanBuffer,
    // Skip key action processing and buffer key event
    Buffer,
    // Continue processing as normal key event
    Ignore,
    // Release current key
    Release,
    // Flow tap of current key is triggered
    FlowTap,
}

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum HeldKeyDecision {
    // Ignore it
    Ignore,
    // Unilateral tap triggered
    UnilateralTap,
    // Flow tap triggered, all held morse keys should be triggered as tapping
    FlowTap,
    // Permissive hold triggered
    PermissiveHold,
    // Hold on other key press triggered
    HoldOnOtherKeyPress,
    // Used for the buffered key which is releasing now
    Release,
    // Releasing a key that is pressed before any keys in the buffer
    NotInBuffer,
    // The held key is a normal key,
    // It will always be added to the decision list, and the decision will be made later
    Normal,
}

#[cfg(test)]
mod test;
