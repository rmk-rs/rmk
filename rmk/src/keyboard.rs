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
use rmk_types::morse::{HOLD, MorseMode, TAP};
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
use crate::keymap::combo::ComboState;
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

    /// Record the timestamp of last **simple key** press.
    /// It's used in tap-hold prior-idle-time check.
    last_press_time: Instant,

    /// When the input being processed happened. Queued input keeps its own time.
    input_time: Instant,

    /// Last press time of the unique `KeyState::Released` entry, so its delayed tap counts
    /// toward flow-tap from the press rather than the release.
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

    fn key_deadline(keymap: &KeyMap, k: &HeldKey) -> Option<Instant> {
        let dur = match k.state {
            KeyState::WaitingCombo { .. } => keymap.combo_timeout(),
            KeyState::Pressed(_) => Self::morse_timeout(keymap, &k.action, true),
            KeyState::Released(_) => Self::morse_timeout(keymap, &k.action, false),
            KeyState::QuickTap(_) => Self::quick_tap_window(keymap, &k.action).unwrap_or_default(),
            KeyState::EarlyFired(_) => Self::morse_timeout(keymap, &k.action, false)
                .max(Self::quick_tap_window(keymap, &k.action).unwrap_or_default()),
            _ => return None,
        };
        Some(k.time + dur)
    }

    /// Index and deadline of the buffered key that times out first: a combo key waiting for its
    /// partners, or a morse key waiting out its hold, its gap, or its post-tap window.
    pub(crate) fn next_buffered_key(&self) -> Option<(usize, Instant)> {
        let keys = &self.held_buffer.keys;
        keys.iter()
            .enumerate()
            .filter_map(|(i, k)| {
                let deadline = Self::key_deadline(self.keymap, k)?;
                // A re-press inside its window, queued or waiting for a combo, decides it instead
                let masked = k.state.is_after_tap()
                    && keys
                        .iter()
                        .any(|q| q.source == k.source && q.state.is_pending() && q.time < deadline);
                (!masked).then_some((i, deadline))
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
        if self.one_shot_deadline().is_some() {
            self.fire_oneshot_timeout(Instant::now()).await;
        }
        self.input_time = Instant::now();
        #[cfg(feature = "_ble")]
        self.fire_user_hold().await;
        self.update_mouse(None).await;
        self.fire_macro().await;
    }

    /// The one-shot expiry, unless a key not decided yet may still use the one-shot it was
    /// pressed under.
    fn one_shot_deadline(&self) -> Option<Instant> {
        let deadline = [self.osm_deadline, self.osl_deadline].into_iter().flatten().min()?;
        // A combo key pressed after the expiry can't use it
        let undecided = |k: &HeldKey| match k.state {
            KeyState::WaitingCombo { .. } => k.time < deadline,
            KeyState::Queued { .. } => self.macro_holds_queue && k.time < deadline,
            state => state.is_undecided(),
        };
        (!self.held_buffer.keys.iter().any(undecided)).then_some(deadline)
    }

    /// Resolve the buffered key at `index`, whose timeout has passed: dispatch the combo it waits
    /// on, or drop its post-tap window.
    fn fire_buffered_key_timeout(&mut self, index: usize) {
        let k = self.held_buffer.keys[index];
        match k.state {
            KeyState::WaitingCombo { .. } => {
                debug!("[Combo] Timeout, dispatch combo");
                // A timeout is not an interrupting key press: only a delayed
                // combo containing this key may fire.
                self.trigger_delayed_combo(KeyboardEvent {
                    source: k.source,
                    pressed: false,
                });

                if let Some(waiting) = self
                    .held_buffer
                    .keys
                    .iter_mut()
                    .find(|w| w.source == k.source && matches!(w.state, KeyState::WaitingCombo { .. }))
                    && let KeyState::WaitingCombo { reread_layer } = waiting.state
                {
                    waiting.state = KeyState::Queued {
                        pressed: true,
                        reread_layer,
                    };
                    self.keymap.with_combo_states(|combos, states| {
                        for i in 0..MAX_COMBOS {
                            if let Some(Combo(combo)) = &combos[i]
                                && !states[i].is_triggered
                                && combo.contains(&k.action)
                            {
                                states[i] = ComboState::default();
                            }
                        }
                    });
                }
            }
            // A post-tap window has passed
            state if state.is_after_tap() => {
                self.held_buffer.keys.remove(index);
            }
            // The undecided morse key times out in `decide_morse`
            _ => {}
        }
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

        // Capture the event time once per event and thread it through.
        let event_time = Instant::now();
        self.input_time = event_time;

        if let KeyboardEventSource::KeyCode(keycode) = event.source {
            self.process_key_action_normal(Action::Key(KeyCode::Hid(keycode)), event)
                .await;
            return false;
        }

        let key_action = self.keymap.get_action_with_layer_cache(event);
        if !self.combo_on || self.process_combo(&key_action, event, event_time) {
            if self.held_buffer.keys.is_full() {
                // A full buffer would drop the event, and a lost release leaves its key stuck.
                self.process_key_action_inner(&key_action, event, u8::MAX).await;
            } else {
                self.queue(event, event_time, key_action);
            }
        }
        true
    }

    fn queue(&mut self, event: KeyboardEvent, at: Instant, action: KeyAction) {
        self.held_buffer.push(HeldKey::new(
            event.source,
            action,
            KeyState::Queued {
                pressed: event.pressed,
                reread_layer: event.pressed && event.source.is_physical(),
            },
            at,
            u8::MAX,
        ));
    }

    /// Dispatch queued input in press order. The undecided morse key holds back every later
    /// input except its own and the releases that can't change how it is read.
    async fn process_queued(&mut self) {
        let mut playing = true;
        loop {
            // A combo release left on a full buffer goes on once there is room. Its release time
            // is the newest input, so queueing it late keeps the press order.
            if let Some((source, at)) = self.paused_combo_release
                && !self.held_buffer.keys.is_full()
            {
                self.paused_combo_release = self.release_triggered_combos(source, at).1.then_some((source, at));
                continue;
            }
            self.held_buffer.sort_by_press_time();
            // Later input waits for it, so at most one morse key is undecided.
            let head = self.held_buffer.keys.iter().position(|k| k.state.is_undecided());
            // A macro started by the previous step plays before the input queued after it, as it
            // would have live. The run loop paces it, so new input keeps its time. One already
            // playing keeps its own pace, and an undecided morse key holds input back itself.
            let was_playing = playing;
            playing = self.keymap.macros(|m| m.is_playing());
            self.macro_holds_queue = playing
                && head.is_none()
                && !self.held_buffer.keys.is_full()
                && (self.macro_holds_queue
                    || !was_playing && self.held_buffer.keys.iter().any(|k| k.state.is_pending()));
            if let Some(h) = head
                && self.decide_morse(h, false).await
            {
                continue;
            }
            let keys = &self.held_buffer.keys;
            // A released key re-pressed in its gap is decided at or after that press, so releases
            // queued before go first.
            let repressed = head.is_some_and(|h| {
                matches!(keys[h].state, KeyState::Released(_))
                    && keys[h + 1..].iter().any(|k| k.queued_from(keys[h].source))
            });
            let held = self.resolve_explicit_modifiers(true);
            // A plain key's release only updates the report. A one-shot layer armed or tapped
            // before it ends at that release, and a fork's release brings back the held modifiers
            // it hides, so those releases stay in order.
            let passes = |e: &HeldKey, pressed: bool| {
                let source = e.source;
                let has_queued_press = || {
                    keys.iter()
                        .any(|p| p.source == source && matches!(p.state, KeyState::Queued { pressed: true, .. }))
                };
                // A morse key decided while down releases the action it resolved to
                let action = match self.held_buffer.find_source(source).map(|k| k.state) {
                    Some(KeyState::Held { action, .. }) => KeyAction::Single(action),
                    _ => e.action,
                };
                head.is_none_or(|h| source == keys[h].source)
                    || !pressed && repressed && !has_queued_press()
                    || !pressed
                        && !matches!(self.osl_state, OneShotState::Single(_))
                        && !keys.iter().any(|p| {
                            matches!(p.state, KeyState::Queued { .. }) && p.seq() < e.seq() && self.taps_osl(p.action)
                        })
                        && !self
                            .fork_states
                            .iter()
                            .flatten()
                            .any(|f| f.source == source && (f.suppress & held).into_bits() != 0)
                        && (self
                            .registered
                            .iter()
                            .any(|k| k.source == source && k.keycode != HidKeyCode::No)
                            // Mouse motion, media and system keys only update their own report, once
                            // their press has gone out
                            || !has_queued_press()
                                && matches!(action, KeyAction::Single(Action::Key(key)) if match key {
                                    KeyCode::Hid(k) => !k.is_keyboard_key()
                                        && !(HidKeyCode::MouseBtn1..=HidKeyCode::MouseBtn8).contains(&k),
                                    KeyCode::Consumer(_) | KeyCode::SystemControl(_) => true,
                                    _ => false,
                                }))
            };
            let next = (!self.macro_holds_queue)
                .then(|| {
                    keys.iter()
                        .position(|k| matches!(k.state, KeyState::Queued { pressed, .. } if passes(k, pressed)))
                })
                .flatten();
            let at = next.map_or_else(Instant::now, |i| keys[i].time);
            if let Some((i, deadline)) = self.next_buffered_key().filter(|&(_, d)| d <= at) {
                self.input_time = deadline;
                self.fire_buffered_key_timeout(i);
                continue;
            }
            // A one-shot that expired before this input doesn't apply to it
            if self.one_shot_deadline().is_some_and(|d| d <= at) {
                self.fire_oneshot_timeout(at).await;
                continue;
            }
            let Some(index) = next else { return };
            let HeldKey {
                source,
                mut action,
                state: KeyState::Queued { pressed, reread_layer },
                order,
                ..
            } = keys[index]
            else {
                unreachable!()
            };
            let event = KeyboardEvent { source, pressed };
            self.input_time = at;
            if pressed && source.is_physical() {
                if reread_layer {
                    action = self.keymap.get_action_with_layer_cache(event);
                }
                // A different binding ends the previous dance before this press takes its layer.
                if let Some(i) = keys.iter().position(|k| {
                    k.source == source && (matches!(k.state, KeyState::Released(_)) || k.state.is_after_tap())
                }) && self.resolve_fork(&action, event, false).0 != self.held_buffer.keys[i].action
                {
                    if matches!(self.held_buffer.keys[i].state, KeyState::Released(_)) {
                        self.decide_morse(i, true).await;
                    } else {
                        self.held_buffer.keys.remove(i);
                    }
                    continue;
                }
                if let Some(next) = self.held_buffer.keys[index + 1..]
                    .iter_mut()
                    .find(|k| k.queued_from(source))
                    && matches!(next.state, KeyState::Queued { pressed: false, .. })
                {
                    next.action = action;
                }
            }
            self.held_buffer.keys.remove(index);
            // Another key's press ends a post-tap window, unless that window opened after this
            // press. A held tap's window opens at its release.
            if pressed {
                self.held_buffer
                    .keys
                    .retain(|k| !k.state.is_after_tap() || k.source == source || k.seq() > (at, order));
            }
            if pressed
                && action.is_morse()
                && Self::is_flow_tap_enabled(self.keymap, &action)
                // A re-press that continues its own pattern or quick tap goes to the morse code
                && !self.held_buffer.find_source(source).is_some_and(|k| {
                    !k.state.is_after_tap()
                        || Self::quick_tap_window(self.keymap, &action)
                            .is_some_and(|window| at.saturating_duration_since(k.time) < window)
                })
                && at
                    .checked_duration_since(self.last_press_time)
                    .is_some_and(|idle| idle < self.keymap.morse_prior_idle_time())
            {
                // In a typing streak a morse key taps at once and starts over, holding the tap
                // until its release. Like an early-fired tap, it can still continue into a quick
                // tap or a hold-after-tap.
                self.held_buffer.remove_source(source);
                let tap = Self::action_from_pattern(self.keymap, &action, TAP);
                self.held_buffer.push(HeldKey::new(
                    source,
                    action,
                    KeyState::Held {
                        action: tap,
                        is_tap: true,
                    },
                    at,
                    order,
                ));
                self.process_key_action_normal(tap, event).await;
                continue;
            }
            self.process_key_action_inner(&action, event, order).await;
        }
    }

    /// Decide the undecided morse key at `h` from the input queued after it, or from its
    /// timeout (or `self.input_time` when `force` is true). Returns false while it waits; its own
    /// next input then goes first.
    async fn decide_morse(&mut self, h: usize, force: bool) -> bool {
        let key = self.held_buffer.keys[h];
        let (KeyState::Pressed(pattern) | KeyState::Holding(pattern) | KeyState::Released(pattern)) = key.state else {
            return false;
        };
        let pressed = matches!(key.state, KeyState::Pressed(_));
        let deadline = if force {
            Some(self.input_time)
        } else {
            Self::key_deadline(self.keymap, &key)
        };
        let mode = Self::tap_hold_mode(self.keymap, &key.action);
        let keys = &self.held_buffer.keys;
        let mut interrupted = false;
        let mut own_release = None;
        let mut decided = None;
        let mut decided_at = key.time;
        for (i, k) in keys.iter().enumerate().skip(h + 1) {
            if deadline.is_some_and(|d| k.time >= d) {
                break;
            }
            let KeyState::Queued { pressed: k_pressed, .. } = k.state else {
                continue;
            };
            let source = k.source;
            if !source.is_physical() && !matches!(source, KeyboardEventSource::Combo(_)) {
                continue;
            }
            if source == key.source {
                // An interrupted press ends as a tap at its release, which then waits its turn. A
                // quick re-press ends a released pattern before the releases queued ahead of it.
                // Otherwise its own input goes first.
                if pressed && interrupted {
                    own_release = Some(k.seq());
                    decided = Some(pattern.followed_by_tap());
                } else if !pressed
                    && pattern.is_all_taps()
                    && Self::quick_tap_window(self.keymap, &key.action).is_some_and(|w| k.time < key.time + w)
                    && Self::action_from_pattern(self.keymap, &key.action, TAP) != Action::No
                {
                    decided = Some(pattern);
                } else {
                    return false;
                }
            } else if k_pressed {
                // Another press ends the pattern. While the key is still down, the profile picks
                // tap or hold, but a same-hand press waits for unilateral tap.
                interrupted = true;
                if !pressed {
                    decided = Some(pattern);
                } else if mode == MorseMode::HoldOnOtherPress && !self.is_unilateral_tap(&key, source) {
                    decided = Some(pattern.followed_by_hold());
                }
            } else if pressed && keys[h + 1..i].iter().any(|p| p.queued_from(source)) {
                // A key tapped inside the press
                if self.is_unilateral_tap(&key, source) {
                    decided = Some(pattern.followed_by_tap());
                } else if mode == MorseMode::PermissiveHold {
                    decided = Some(pattern.followed_by_hold());
                }
            }
            if decided.is_some() {
                decided_at = k.time;
                break;
            }
        }
        let at = if decided.is_some() {
            decided_at
        } else {
            let now = Instant::now();
            if keys.is_full() || deadline.is_some_and(|d| now >= d) {
                // A full buffer can't wait, so it decides as the timeout would
                deadline.map_or(now, |d| d.min(now))
            } else {
                return false;
            }
        };
        let pattern = match decided {
            Some(pattern) => pattern,
            None if pressed => {
                let hold = pattern.followed_by_hold();
                if !interrupted
                    && Self::try_predict_final_action(self.keymap, &key.action, hold).is_none()
                    && matches!(key.action, KeyAction::Morse(idx)
                        if self.keymap.get_morse(idx as usize).is_some_and(|m| m.has_pattern_or_continuation(hold)))
                {
                    // A longer pattern can still follow the hold
                    self.held_buffer.keys[h].state = KeyState::Holding(hold);
                    return true;
                }
                hold
            }
            None => pattern,
        };
        // A typing streak counts from the key's own press, not from its release or timeout
        let released = matches!(key.state, KeyState::Released(_));
        self.input_time = if released { self.released_prior_press } else { key.time };
        // An unbound pattern falls back to the plain tap or hold
        let action = match Self::action_from_pattern(self.keymap, &key.action, pattern) {
            Action::No => Self::action_from_pattern(
                self.keymap,
                &key.action,
                if pattern.last_is_hold() { HOLD } else { TAP },
            ),
            action => action,
        };
        let event = KeyboardEvent {
            source: key.source,
            pressed: true,
        };
        // A key decided at its own release after another key ended the pattern taps now, at the
        // press that completed it. A one-shot tap is held until that release, like a one-shot key.
        let released_at = if released {
            Some(key.seq())
        } else {
            own_release.filter(|_| !matches!(action, Action::OneShotLayer(_) | Action::OneShotModifier(_)))
        };
        if let Some((released_at, order)) = released_at {
            // An all-tap pattern stays open for a quick tap until its window ends
            match Self::quick_tap_window(self.keymap, &key.action).filter(|_| pattern.is_all_taps()) {
                Some(window) if released_at + window > at => {
                    let k = &mut self.held_buffer.keys[h];
                    k.state = KeyState::QuickTap(pattern);
                    (k.time, k.order) = (released_at, order);
                }
                _ => {
                    self.held_buffer.keys.remove(h);
                }
            }
            // A one-shot layer armed before ends at the key's own release, not at this tap's
            let osl = match self.osl_state {
                OneShotState::Single(_) if !released => core::mem::take(&mut self.osl_state),
                _ => OneShotState::None,
            };
            self.process_key_action_tap(action, event, at).await;
            if matches!(self.osl_state, OneShotState::None) {
                self.osl_state = osl;
            }
        } else {
            // Decided while the key is down, so its tap or hold is released with the key. Like a
            // flow tap, a tap can then continue into a quick tap or a hold-after-tap.
            self.held_buffer.keys[h].state = KeyState::Held {
                action,
                is_tap: pattern.is_all_taps(),
            };
            self.process_key_action_normal(action, event).await;
        }
        true
    }

    /// Whether a key bound to `action` can tap a one-shot layer, itself or through a fork.
    fn taps_osl(&self, action: KeyAction) -> bool {
        let osl = |a: &KeyAction| {
            matches!(a, KeyAction::Single(Action::OneShotLayer(_)))
                || matches!(Self::action_from_pattern(self.keymap, a, TAP), Action::OneShotLayer(_))
        };
        osl(&action)
            || self.keymap.with_forks(|forks| {
                forks
                    .iter()
                    .any(|f| f.trigger == action && (osl(&f.positive_output) || osl(&f.negative_output)))
            })
    }

    /// Whether `key` taps when a key at `source` interrupts it: unilateral tap is on and both are on the same hand.
    fn is_unilateral_tap(&self, key: &HeldKey, source: KeyboardEventSource) -> bool {
        let hand = |source| match source {
            KeyboardEventSource::Key(p) => self.keymap.hand_at(p.row as usize, p.col as usize),
            _ => rmk_types::key_position::Hand::Unknown,
        };
        Self::is_unilateral_tap_enabled(self.keymap, &key.action) && hand(key.source).is_same_side(hand(source))
    }

    async fn process_key_action_inner(&mut self, original_key_action: &KeyAction, event: KeyboardEvent, order: u8) {
        // Start forks
        let (key_action, dropped_modifiers) = self.resolve_fork(original_key_action, event, true);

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
                KeyAction::Tap(action) => self.process_key_action_tap(action, event, self.input_time).await,
                _ => unreachable!(),
            }
        } else {
            self.process_key_action_morse(&key_action, event, order).await;
        }
        // Restore the modifiers the fork suppressed
        if !event.pressed && self.try_finish_forks(event) {
            self.send_keyboard_report_with_resolved_modifiers(false).await;
        }
    }

    /// Replaces the incoming key_action if a fork is configured for that key.
    /// The replacement decision is made at key_press time, and the decision
    /// is kept until the key is released.
    /// A preview leaves the fork inactive until the previous dance has finished.
    fn resolve_fork(&mut self, key_action: &KeyAction, event: KeyboardEvent, activate: bool) -> (KeyAction, bool) {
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
        let layer = self.keymap.pressed_layer(event.source);
        let layer_bit = 1u32.checked_shl(layer.into()).unwrap_or(0);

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
                        && (fork.layers == u32::MAX || fork.layers & layer_bit != 0)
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

                        if activate {
                            *fork_keep_mask = (*fork_keep_mask & !fork.match_any.modifiers) | fork.kept_modifiers;
                        }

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

        if !activate {
            return (replacement, false);
        }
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
    /// - `event`: The keyboard event. When pressing (interrupting), trigger any delayed combo.
    ///   When releasing, only trigger combos that hold this key.
    fn trigger_delayed_combo(&mut self, event: KeyboardEvent) {
        let delayed = self.keymap.with_combo_states(|combos, states| {
            (0..MAX_COMBOS)
                .filter_map(|i| {
                    let Combo(c) = combos[i].as_ref()?;
                    let relevant = event.pressed || states[i].member(event.source).is_some();
                    (states[i].is_pending(c) && relevant).then_some((c.size(), i))
                })
                .max_by_key(|&(size, _)| size)
                .map(|(_, i)| i)
        });
        if let Some(idx) = delayed {
            self.fire_combo(idx, self.input_time);
        }
    }

    /// Fire the combo, consuming its captured presses and clearing shadowed combos.
    fn fire_combo(&mut self, idx: usize, mut at: Instant) {
        let Some(output) = self.keymap.with_combo_states(|combos, states| {
            let Combo(chord) = combos.get(idx)?.as_ref()?;
            let state = &mut states[idx];
            state.is_triggered = true;
            // The output replays at its last key's press
            self.held_buffer.keys.retain(|key| {
                let consumed = matches!(key.state, KeyState::WaitingCombo { .. }) && state.member(key.source).is_some();
                if consumed {
                    at = key.time;
                }
                !consumed
            });

            debug!("[Combo] {:?} triggered", chord.output);
            for (combo, state) in combos.iter().zip(states) {
                if let Some(Combo(c)) = combo
                    && state.is_pending(c)
                    && c.actions.iter().any(|action| chord.contains(action))
                {
                    info!("Resetting shadowed combo: {:?}", c);
                    *state = ComboState::default();
                }
            }
            Some(chord.output)
        }) else {
            return;
        };
        self.queue(KeyboardEvent::combo(idx as u8, true), at, output);
    }

    /// Handle combos before the key is processed, returns `true` if the key
    /// should still be processed as a normal key.
    fn process_combo(&mut self, key_action: &KeyAction, event: KeyboardEvent, event_time: Instant) -> bool {
        let current_layer = self.keymap.active_layer();
        let can_match = |state: &ComboState, layer: Option<u8>| {
            !state.is_triggered && (!event.pressed || layer.is_none_or(|layer| layer == current_layer))
        };

        // Fire any delayed combo that owns this release before releasing its member.
        if !event.pressed {
            self.trigger_delayed_combo(event);
        }

        // Combo idle cooldown: skip combo recording if within idle window
        // Equivalent to ZMK's require-prior-idle-ms. Key still dispatches normally.
        let skip_combo = !event.pressed
            || self.keymap.combo_prior_idle_time().is_some_and(|idle_time| {
                // A simple key still queued behind a tap-hold was typed too, and so was a queued
                // morse key whose release is queued, as it taps.
                let keys = &self.held_buffer.keys;
                let last_press = keys
                    .iter()
                    .filter(|k| {
                        let action = if k.action.is_morse()
                            && keys.iter().any(|r| {
                                r.source == k.source && matches!(r.state, KeyState::Queued { pressed: false, .. })
                            }) {
                            Self::action_from_pattern(self.keymap, &k.action, TAP)
                        } else {
                            k.action.to_action()
                        };
                        matches!(k.state, KeyState::Queued { pressed: true, .. })
                            && matches!(
                                action,
                                Action::Key(KeyCode::Hid(c)) | Action::KeyWithModifier(c, _) if c.is_simple_key()
                            )
                    })
                    .fold(self.last_press_time, |t, k| t.max(k.time));
                self.input_time.saturating_duration_since(last_press) < idle_time
            });

        let max_size_of_updated_combo = if skip_combo {
            0
        } else {
            self.keymap.with_combo_states(|combos, states| {
                let mut max_size = 0;
                for (combo, state) in combos.iter().zip(states) {
                    if let Some(Combo(c)) = combo
                        && can_match(state, c.layer)
                        && state.press(c, key_action, event.source)
                    {
                        info!("Updated combo: {:?}", c);
                        max_size = max_size.max(c.size());
                    }
                }
                max_size
            })
        };

        if max_size_of_updated_combo > 0 {
            // A combo key does not block later disjoint combos from changing layers, so keep its
            // press-time `action` unless an earlier macro or morse key may still change layers.
            let reread_layer = self.macro_holds_queue
                || self.held_buffer.keys.iter().any(|k| {
                    k.state.is_undecided() || matches!(k.state, KeyState::WaitingCombo { .. }) && k.action.is_morse()
                });
            self.held_buffer.push(HeldKey::new(
                event.source,
                *key_action,
                KeyState::WaitingCombo { reread_layer },
                event_time,
                u8::MAX,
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
                self.fire_combo(idx, event_time);
            }
            false
        } else {
            if !event.pressed {
                info!("Releasing keys in combo: {:?} {:?}", event, key_action);

                // A release of a triggered combo's key is consumed, even when the combo output
                // stays held for its other keys.
                let (owned, left) = self.release_triggered_combos(event.source, event_time);
                if left {
                    self.paused_combo_release = Some((event.source, event_time));
                }
                if owned || left {
                    return false;
                }
            }

            let releases_buffered_key = !event.pressed
                && self
                    .held_buffer
                    .keys
                    .iter()
                    .any(|key| key.source == event.source && matches!(key.state, KeyState::WaitingCombo { .. }));
            // A second source for the same action can pass through while the first waits.
            let duplicate = !releases_buffered_key
                && self.keymap.with_combo_states(|combos, states| {
                    combos.iter().zip(states).any(|(combo, state)| {
                        let Some(Combo(c)) = combo else { return false };
                        can_match(state, c.layer)
                            && matches!(state.source_for(c, key_action), Some(owner) if owner != event.source)
                    })
                });
            if !duplicate {
                self.dispatch_combos(event);
            }
            true
        }
    }

    /// Release `source` from every combo. Overlapping triggered combos can each fully unwind on
    /// the same key (e.g. `M+,` and `,+.` sharing Comma), so each one queues its output release.
    /// A triggered combo whose release doesn't fit in the full buffer keeps `source` for a later
    /// call. Returns whether a triggered combo owned `source` and whether one is left.
    fn release_triggered_combos(&mut self, source: KeyboardEventSource, at: Instant) -> (bool, bool) {
        let mut owned = false;
        let mut left = false;
        self.keymap.with_combo_states(|combos, states| {
            for i in 0..MAX_COMBOS {
                let Some(Combo(combo)) = &combos[i] else { continue };
                if states[i].is_triggered && states[i].member(source).is_some() && self.held_buffer.keys.is_full() {
                    left = true;
                    continue;
                }
                if let Some(release_output) = states[i].release(source) {
                    owned = true;
                    if release_output {
                        debug!("[Combo] {:?} is released", combo.output);
                        self.queue(KeyboardEvent::combo(i as u8, false), at, combo.output);
                    }
                }
            }
        });
        (owned, left)
    }

    // Dispatch combo keys buffered in the held buffer when the combo isn't being triggered.
    fn dispatch_combos(&mut self, event: KeyboardEvent) {
        if event.pressed {
            self.trigger_delayed_combo(event);
        }

        for key in &mut self.held_buffer.keys {
            if let KeyState::WaitingCombo { reread_layer } = key.state {
                key.state = KeyState::Queued {
                    pressed: true,
                    reread_layer,
                };
            }
        }

        // Keep triggered combos intact so their releases can still be matched.
        self.keymap.with_combo_states(|_, states| {
            for state in states {
                if !state.is_triggered {
                    *state = ComboState::default();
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
                self.process_action_layer_switch(layer_num, event.pressed);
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
            self.process_key_action_normal(action, event).await;
            // A one-shot it arms times out from when the tap was decided
            self.input_time = released_at;
            event.pressed = false;
            self.process_key_action_normal(action, event).await;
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
            MacroOp::Tap(action) => self.process_key_action_tap(action, press, Instant::now()).await,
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

#[cfg(test)]
mod test;
