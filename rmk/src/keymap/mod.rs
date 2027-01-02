pub(crate) mod combo;
#[cfg(any(feature = "host", test))]
pub(crate) mod key_groups;
pub(crate) mod macros;
#[cfg(all(feature = "storage", feature = "host"))]
mod storage;

use core::cell::{Ref, RefCell};

use bitfield_struct::bitfield;
use embassy_time::Duration;
use rmk_types::action::{Action, EncoderAction, KeyAction, TouchAction, TouchGesture};
use rmk_types::fork::Fork;
#[cfg(feature = "rynk")]
use rmk_types::key_group::KeyGroup;
use rmk_types::key_position::Hand;
#[cfg(any(feature = "host_lock", feature = "split"))]
use rmk_types::key_position::KeyPos;
use rmk_types::morse::{Morse, MorseProfile};
#[cfg(feature = "rynk")]
use rmk_types::sticky::STICKY_PROFILE_DEFAULT;
#[cfg(all(feature = "storage", feature = "host"))]
use {
    crate::{boot::reboot_keyboard, storage::Storage},
    embedded_storage_async::nor_flash::NorFlash,
};

use self::combo::ComboState;
#[cfg(feature = "host")]
use self::key_groups::{KeyGroupId, KeymapKeyGroups, NUM_KEY_GROUPS};
use self::macros::Macros;
use crate::config::behavior::Combo;
use crate::config::{BehaviorConfig, MouseKeyConfig, PositionalConfig, StickyProfile};
use crate::event::{ActiveLayerEvent, Direction, KeyboardEvent, KeyboardEventSource, publish_event};

/// Per-key runtime state in [`KeyMap`]: cached layer on press (bits 0..7) and pressed flag (bit 7).
#[bitfield(u8, order = Lsb)]
struct MatrixKeyState {
    #[bits(7)]
    layer: u8,
    pressed: bool,
}

/// All allocated data needed to build a [`KeyMap`].
pub struct KeymapData<
    const ROW: usize,
    const COL: usize,
    const NUM_LAYER: usize,
    const NUM_ENCODER: usize = 0,
    const NUM_TOUCHPAD: usize = 0,
> {
    /// Per-layer key actions
    pub(crate) keymap: [[[KeyAction; COL]; ROW]; NUM_LAYER],
    /// Per-layer encoder actions
    pub(crate) encoder_map: [[EncoderAction; NUM_ENCODER]; NUM_LAYER],
    /// Per-layer touchpad gesture actions
    pub(crate) touch_map: [[TouchAction; NUM_TOUCHPAD]; NUM_LAYER],
    /// Per-layer activation flags
    layer_state: [bool; NUM_LAYER],
    /// Per-key runtime state (cached layer on press and pressed flag)
    key_state: [[MatrixKeyState; COL]; ROW],
    /// Layer cache for encoder directions
    encoder_layer_cache: [[u8; 2]; NUM_ENCODER],
    /// Layer cache for touchpad gestures
    touch_layer_cache: [[u8; TouchGesture::COUNT]; NUM_TOUCHPAD],
    /// VIA/Vial layout options; persisted via `LayoutOption`
    pub(crate) layout_option: u32,
    /// The macro buffer, see [`crate::keymap::macros`].
    #[cfg(feature = "host")]
    pub(crate) macros: [u8; crate::MACRO_SPACE_SIZE],
    /// Whether flash holds the buffer; otherwise it is seeded from the defaults.
    #[cfg(feature = "host")]
    pub(crate) macros_stored: bool,
    /// Shared pool and owner table for all runtime key groups.
    #[cfg(feature = "host")]
    pub(crate) key_groups: KeymapKeyGroups,
    /// Whether each owner's key group was restored from flash; otherwise seeded from defaults.
    #[cfg(feature = "host")]
    pub(crate) key_groups_stored: [bool; NUM_KEY_GROUPS],
}

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize> KeymapData<ROW, COL, NUM_LAYER, 0> {
    /// Create keymap data for a keyboard without encoders.
    pub const fn new(keymap: [[[KeyAction; COL]; ROW]; NUM_LAYER]) -> Self {
        Self::new_with_encoder(keymap, [const { [] }; NUM_LAYER])
    }
}

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize, const NUM_ENCODER: usize>
    KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER>
{
    /// Create keymap data for a keyboard with encoders.
    pub const fn new_with_encoder(
        keymap: [[[KeyAction; COL]; ROW]; NUM_LAYER],
        encoder_map: [[EncoderAction; NUM_ENCODER]; NUM_LAYER],
    ) -> Self {
        Self {
            keymap,
            encoder_map,
            touch_map: [const { [] }; NUM_LAYER],
            layer_state: [false; NUM_LAYER],
            key_state: [[MatrixKeyState::new(); COL]; ROW],
            encoder_layer_cache: [[0u8; 2]; NUM_ENCODER],
            touch_layer_cache: [],
            layout_option: 0,
            #[cfg(feature = "host")]
            macros: [0; crate::MACRO_SPACE_SIZE],
            #[cfg(feature = "host")]
            macros_stored: false,
            #[cfg(feature = "host")]
            key_groups: KeymapKeyGroups::new(),
            #[cfg(feature = "host")]
            key_groups_stored: [false; NUM_KEY_GROUPS],
        }
    }
}

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize, const NUM_ENCODER: usize>
    KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER>
{
    /// Add the touch map of a keyboard with touchpads.
    pub const fn with_touch<const NUM_TOUCHPAD: usize>(
        self,
        touch_map: [[TouchAction; NUM_TOUCHPAD]; NUM_LAYER],
    ) -> KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD> {
        KeymapData {
            keymap: self.keymap,
            encoder_map: self.encoder_map,
            touch_map,
            layer_state: self.layer_state,
            key_state: self.key_state,
            encoder_layer_cache: self.encoder_layer_cache,
            touch_layer_cache: [[0u8; TouchGesture::COUNT]; NUM_TOUCHPAD],
            layout_option: self.layout_option,
            #[cfg(feature = "host")]
            macros: self.macros,
            #[cfg(feature = "host")]
            macros_stored: self.macros_stored,
            #[cfg(feature = "host")]
            key_groups: self.key_groups,
            #[cfg(feature = "host")]
            key_groups_stored: self.key_groups_stored,
        }
    }
}

/// fills up the vector to its capacity
pub(crate) fn fill_vec<T: Default + Clone, const N: usize>(vector: &mut heapless::Vec<T, N>) {
    vector
        .resize(vector.capacity(), T::default())
        .expect("impossible error, as we resize to the capacity of the vector!");
}

/// KeyMap with hidden interior mutability.
///
/// Consumers use `&KeyMap` with plain method calls — no generics needed.
/// All const generic parameters are erased at construction time.
pub struct KeyMap<'a> {
    inner: RefCell<KeyMapInner<'a>>,
}

struct KeyMapInner<'a> {
    row: usize,
    col: usize,
    num_layer: usize,
    num_encoder: usize,
    num_touchpad: usize,
    /// Flat layer data: num_layer * row * col
    layers: &'a mut [KeyAction],
    /// Flat encoder data: num_layer * num_encoder
    encoders: &'a mut [EncoderAction],
    /// Flat touchpad data: num_layer * num_touchpad
    touchpads: &'a mut [TouchAction],
    /// Explicit layer state (toggles and direct activation).
    layer_state: &'a mut [bool],
    /// Momentary layer holders, identified by the same sources as keyboard keys.
    held_layers: heapless::Vec<(KeyboardEventSource, u8), 8>,
    /// Per-key runtime state (cached layer and pressed flag): row * col
    key_state: &'a mut [MatrixKeyState],
    /// Layer cache for encoders: num_encoder * 2
    encoder_layer_cache: &'a mut [u8],
    /// Layer cache for touchpad gestures: num_touchpad * TouchGesture::COUNT
    touch_layer_cache: &'a mut [u8],
    /// Behavior configuration
    behavior: &'a mut BehaviorConfig,
    /// Press state of each combo slot in `behavior.combo.combos`, by index
    combo_states: [ComboState; crate::MAX_COMBOS],
    /// Hand info: row * col (read-only)
    hand: &'a [Hand],
    /// Mouse button state
    mouse_buttons: u8,
    /// VIA/Vial layout options; persisted via `LayoutOption`
    layout_option: u32,
    macros: Macros<'a>,
    #[cfg(feature = "host")]
    key_groups: &'a mut KeymapKeyGroups,
}

impl KeyMapInner<'_> {
    #[inline]
    fn layer_index(&self, layer: usize, row: usize, col: usize) -> usize {
        layer * self.row * self.col + row * self.col + col
    }

    #[inline]
    fn encoder_index(&self, layer: usize, id: usize) -> usize {
        layer * self.num_encoder + id
    }

    #[inline]
    fn key_index(&self, row: u8, col: u8) -> Option<usize> {
        let (row, col) = (row as usize, col as usize);
        (row < self.row && col < self.col).then(|| row * self.col + col)
    }

    #[inline]
    fn encoder_cache_index(&self, id: usize, direction: usize) -> usize {
        id * 2 + direction
    }

    #[inline]
    fn touch_index(&self, layer: usize, id: usize) -> usize {
        layer * self.num_touchpad + id
    }

    #[inline]
    fn touch_cache_index(&self, id: usize, gesture: TouchGesture) -> usize {
        id * TouchGesture::COUNT + gesture as usize
    }
}

impl KeyMapInner<'_> {
    fn get_keymap_config(&self) -> (usize, usize, usize) {
        (self.row, self.col, self.num_layer)
    }

    fn get_default_layer(&self) -> u8 {
        self.behavior.default_layer
    }

    fn set_default_layer(&mut self, layer_num: u8) {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid default layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return;
        }
        self.behavior.default_layer = layer_num;
        publish_event(ActiveLayerEvent::new(self.get_activated_layer()));
    }

    fn get_action_at(&self, source: KeyboardEventSource, layer_num: usize) -> KeyAction {
        match source {
            KeyboardEventSource::Key(key_pos) => {
                let row = key_pos.row as usize;
                let col = key_pos.col as usize;
                if row >= self.row || col >= self.col || layer_num >= self.num_layer {
                    // Positions may come from remote split peers; never panic on them.
                    warn!("Key position ({}, {}) out of range on layer {}", row, col, layer_num);
                    return KeyAction::No;
                }
                self.layers[self.layer_index(layer_num, row, col)]
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) => {
                if encoder_pos.direction != Direction::None {
                    let idx = self.encoder_index(layer_num, encoder_pos.id as usize);
                    if let Some(encoder_action) = self.encoders.get(idx) {
                        return match encoder_pos.direction {
                            Direction::Clockwise => encoder_action.clockwise,
                            Direction::CounterClockwise => encoder_action.counter_clockwise,
                            Direction::None => KeyAction::No,
                        };
                    }
                }
                KeyAction::No
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let id = touch_pos.id as usize;
                if id >= self.num_touchpad || layer_num >= self.num_layer {
                    return KeyAction::No;
                }
                self.touchpads[self.touch_index(layer_num, id)].get(touch_pos.gesture)
            }
            KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_)
            | KeyboardEventSource::TempLayer(_)
            | KeyboardEventSource::Sticky(_) => KeyAction::No,
        }
    }

    fn set_action_at(&mut self, source: KeyboardEventSource, layer_num: usize, action: KeyAction) {
        match source {
            KeyboardEventSource::Key(key_pos) => {
                let row = key_pos.row as usize;
                let col = key_pos.col as usize;
                if row >= self.row || col >= self.col || layer_num >= self.num_layer {
                    warn!("Key position ({}, {}) out of range on layer {}", row, col, layer_num);
                    return;
                }
                let idx = self.layer_index(layer_num, row, col);
                self.layers[idx] = action;
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) => {
                let idx = self.encoder_index(layer_num, encoder_pos.id as usize);
                if let Some(encoder_action) = self.encoders.get_mut(idx) {
                    match encoder_pos.direction {
                        Direction::Clockwise => encoder_action.clockwise = action,
                        Direction::CounterClockwise => encoder_action.counter_clockwise = action,
                        Direction::None => {}
                    }
                }
            }
            KeyboardEventSource::Touch(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_)
            | KeyboardEventSource::TempLayer(_)
            | KeyboardEventSource::Sticky(_) => {}
        }
    }

    fn get_action_with_layer_cache(&mut self, event: KeyboardEvent) -> KeyAction {
        if !event.pressed {
            let layer = self.replace_layer_cache(event.source, self.behavior.default_layer);
            return self.get_action_at(event.source, layer as usize);
        }

        for layer_idx in (0..self.num_layer).rev() {
            if self.is_layer_active(layer_idx) || layer_idx as u8 == self.behavior.default_layer {
                let action = self.get_action_at(event.source, layer_idx);
                if action == KeyAction::Transparent {
                    continue;
                }
                self.replace_layer_cache(event.source, layer_idx as u8);
                return action;
            }
        }

        // Keep release on the same transparent default-layer action as press.
        self.replace_layer_cache(event.source, self.behavior.default_layer);
        KeyAction::No
    }

    fn get_activated_layer(&self) -> u8 {
        for layer_idx in (0..self.num_layer).rev() {
            if self.is_layer_active(layer_idx) || layer_idx as u8 == self.behavior.default_layer {
                return layer_idx as u8;
            }
        }
        self.behavior.default_layer
    }

    fn replace_layer_cache(&mut self, source: KeyboardEventSource, layer: u8) -> u8 {
        let default_layer = self.behavior.default_layer;
        match source {
            KeyboardEventSource::Key(key_pos) => {
                let Some(state) = self
                    .key_index(key_pos.row, key_pos.col)
                    .and_then(|idx| self.key_state.get_mut(idx))
                else {
                    return default_layer;
                };
                let prev = state.layer();
                state.set_layer(layer & 0x7F);
                prev
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) if encoder_pos.direction != Direction::None => {
                let ci = self.encoder_cache_index(encoder_pos.id as usize, encoder_pos.direction as usize);
                self.encoder_layer_cache
                    .get_mut(ci)
                    .map_or(default_layer, |cache| core::mem::replace(cache, layer))
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let ci = self.touch_cache_index(touch_pos.id as usize, touch_pos.gesture);
                self.touch_layer_cache
                    .get_mut(ci)
                    .map_or(default_layer, |cache| core::mem::replace(cache, layer))
            }
            KeyboardEventSource::RotaryEncoder(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_)
            | KeyboardEventSource::TempLayer(_)
            | KeyboardEventSource::Sticky(_) => default_layer,
        }
    }

    fn is_layer_active(&self, layer: usize) -> bool {
        self.layer_state[layer] || self.held_layers.iter().any(|(_, held)| *held as usize == layer)
    }

    fn hand(&self, source: KeyboardEventSource) -> Hand {
        source
            .as_key_pos()
            .and_then(|p| self.key_index(p.row, p.col))
            .and_then(|i| self.hand.get(i))
            .copied()
            .unwrap_or(Hand::Unknown)
    }

    fn check_layer(&self, layer_num: u8) -> Option<usize> {
        let idx = layer_num as usize;
        if idx < self.num_layer {
            Some(idx)
        } else {
            warn!(
                "Not a valid layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            None
        }
    }

    fn update_fn_layer_state(&mut self) {
        if self.num_layer > 3 {
            self.layer_state[3] = self.is_layer_active(1) && self.is_layer_active(2);
            publish_event(ActiveLayerEvent::new(self.get_activated_layer()));
        }
    }

    fn update_tri_layer(&mut self) {
        if let Some(ref tri_layer) = self.behavior.tri_layer {
            self.layer_state[tri_layer[2] as usize] =
                self.is_layer_active(tri_layer[0] as usize) && self.is_layer_active(tri_layer[1] as usize);
        }
        publish_event(ActiveLayerEvent::new(self.get_activated_layer()));
    }

    fn hold_layer(&mut self, layer_num: u8, event: KeyboardEvent) {
        if self.check_layer(layer_num).is_none() {
            return;
        }
        let evict_macro = event.pressed && !matches!(event.source, KeyboardEventSource::Sticky(_));
        self.held_layers.retain(|&(source, layer)| {
            layer != layer_num || (source != event.source && (!evict_macro || source != KeyboardEventSource::Macro))
        });
        if event.pressed && self.held_layers.push((event.source, layer_num)).is_err() {
            warn!("Layer holder table full, dropped layer {}", layer_num);
        }
        self.update_tri_layer();
    }

    fn activate_layer(&mut self, layer_num: u8) {
        if let Some(idx) = self.check_layer(layer_num) {
            self.layer_state[idx] = true;
            self.update_tri_layer();
        }
    }

    fn deactivate_layer(&mut self, layer_num: u8) {
        if let Some(idx) = self.check_layer(layer_num) {
            self.held_layers.retain(|&(_, l)| l != layer_num);
            self.layer_state[idx] = false;
            self.update_tri_layer();
        }
    }

    fn toggle_layer(&mut self, layer_num: u8) {
        if let Some(idx) = self.check_layer(layer_num) {
            let enabled = !self.is_layer_active(idx);
            self.held_layers.retain(|&(_, l)| l != layer_num);
            self.layer_state[idx] = enabled;
            self.update_tri_layer();
        }
    }
}

// Keep `inner` borrows inside sync methods so no borrow crosses an await.

impl<'a> KeyMap<'a> {
    /// Flatten [`KeymapData`] and build the `KeyMap`.
    ///
    /// This is the shared construction logic used by both `new` and `new_from_storage`.
    /// Uses `as_flattened_mut()` / `as_flattened()` (Rust 1.85+, no unsafe).
    fn build<
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        behavior: &'a mut BehaviorConfig,
        positional_config: &'a PositionalConfig<ROW, COL>,
    ) -> Self {
        const {
            core::assert!(NUM_LAYER <= 128, "KeyMap supports at most 128 layers");
        };
        #[cfg(all(feature = "vial", feature = "host_lock"))]
        const {
            core::assert!(
                // 32-byte report minus its 2-byte header
                ROW * COL.div_ceil(8) <= 30,
                "matrix too large for the Vial matrix tester"
            )
        };
        #[cfg(feature = "rynk")]
        const {
            core::assert!(
                ROW * COL.div_ceil(8) <= rmk_types::protocol::rynk::MATRIX_BITMAP_SIZE,
                "matrix too large for the Rynk matrix state"
            )
        };
        let layers = data.keymap.as_mut_slice().as_flattened_mut().as_flattened_mut();
        let encoders = data.encoder_map.as_mut_slice().as_flattened_mut();
        let layer_state = &mut data.layer_state;
        let key_state = data.key_state.as_mut_slice().as_flattened_mut();
        let encoder_layer_cache = data.encoder_layer_cache.as_mut_slice().as_flattened_mut();
        let touchpads = data.touch_map.as_mut_slice().as_flattened_mut();
        let touch_layer_cache = data.touch_layer_cache.as_mut_slice().as_flattened_mut();
        let hand = positional_config.hand.as_slice().as_flattened();
        #[cfg(feature = "host")]
        let macros = Macros::new(behavior.keyboard_macros, &mut data.macros, data.macros_stored);
        #[cfg(not(feature = "host"))]
        let macros = Macros::new(behavior.keyboard_macros, &mut [], false);
        #[cfg(feature = "host")]
        let key_groups = {
            let key_groups = &mut data.key_groups;
            for (i, cfg) in behavior.auto_mouse_layer.iter().enumerate() {
                let slot = KeyGroupId::AutoMouse(i).index();
                if !data.key_groups_stored[slot] && !key_groups.store(slot, cfg.deactivate_except) {
                    warn!("Key group pool exhausted; custom key group items dropped");
                }
            }
            // Seed the default profile before named slots so a constrained pool keeps it first.
            #[cfg(feature = "rynk")]
            for idx in core::iter::once(STICKY_PROFILE_DEFAULT).chain(0..crate::MAX_STICKY_PROFILES as u8) {
                let slot = KeyGroupId::Sticky(idx).index();
                if !data.key_groups_stored[slot] {
                    let group = behavior
                        .sticky_key
                        .get(idx)
                        .and_then(|p| p.ignore)
                        .unwrap_or(KeyGroup::empty());
                    if !key_groups.store(slot, group) {
                        warn!("Key group pool exhausted; custom key group items dropped");
                    }
                }
            }
            key_groups
        };

        let keymap = KeyMap {
            inner: RefCell::new(KeyMapInner {
                row: ROW,
                col: COL,
                num_layer: NUM_LAYER,
                num_encoder: NUM_ENCODER,
                num_touchpad: NUM_TOUCHPAD,
                layers,
                encoders,
                touchpads,
                layer_state,
                held_layers: heapless::Vec::new(),
                key_state,
                encoder_layer_cache,
                touch_layer_cache,
                behavior,
                combo_states: [ComboState::default(); crate::MAX_COMBOS],
                hand,
                mouse_buttons: 0,
                layout_option: data.layout_option,
                macros,
                #[cfg(feature = "host")]
                key_groups,
            }),
        };
        publish_event(ActiveLayerEvent::new(keymap.active_layer()));
        keymap
    }

    /// Generic constructor — const generics stop here.
    pub async fn new<
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        behavior: &'a mut BehaviorConfig,
        positional_config: &'a PositionalConfig<ROW, COL>,
    ) -> Self {
        fill_vec(&mut behavior.fork.forks);
        fill_vec(&mut behavior.morse.morses);
        #[cfg(feature = "rynk")]
        behavior.sticky_key.fill_profiles();
        Self::build(data, behavior, positional_config)
    }

    #[cfg(all(feature = "storage", feature = "host"))]
    pub async fn new_from_storage<
        F: NorFlash,
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        storage: Option<&mut Storage<F>>,
        behavior: &'a mut BehaviorConfig,
        positional_config: &'a PositionalConfig<ROW, COL>,
    ) -> Self {
        fill_vec(&mut behavior.fork.forks);
        fill_vec(&mut behavior.morse.morses);
        #[cfg(feature = "rynk")]
        behavior.sticky_key.fill_profiles();

        // Read from storage BEFORE flattening (storage expects typed arrays).
        if let Some(storage) = storage {
            if storage.clear_layout {
                debug!("`clear_layout` is set, rewriting the items the compiled-in layout owns.");
                crate::poll_separately(core::pin::pin!(data.write_to_storage(storage, behavior))).await;
            } else if crate::poll_separately(core::pin::pin!(data.read_from_storage(storage, behavior)))
                .await
                .is_err()
            {
                error!("Failed to read from storage, clearing...");
                storage.erase_all().await;
                reboot_keyboard();
            }
        }

        Self::build(data, behavior, positional_config)
    }

    pub(crate) fn get_action_with_layer_cache(&self, event: KeyboardEvent) -> KeyAction {
        self.inner.borrow_mut().get_action_with_layer_cache(event)
    }

    pub(crate) fn get_action_at(&self, source: KeyboardEventSource, layer: usize) -> KeyAction {
        self.inner.borrow().get_action_at(source, layer)
    }

    /// The layer a held key came from. Combos and macros use the top active layer.
    pub(crate) fn pressed_layer(&self, source: KeyboardEventSource) -> u8 {
        let inner = self.inner.borrow();
        let cache = match source {
            KeyboardEventSource::Key(key_pos) => inner
                .key_index(key_pos.row, key_pos.col)
                .and_then(|idx| inner.key_state.get(idx))
                .map(MatrixKeyState::layer),
            KeyboardEventSource::RotaryEncoder(encoder_pos) if encoder_pos.direction != Direction::None => {
                let ci = inner.encoder_cache_index(encoder_pos.id as usize, encoder_pos.direction as usize);
                inner.encoder_layer_cache.get(ci).copied()
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let ci = inner.touch_cache_index(touch_pos.id as usize, touch_pos.gesture);
                inner.touch_layer_cache.get(ci).copied()
            }
            KeyboardEventSource::RotaryEncoder(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_)
            | KeyboardEventSource::TempLayer(_)
            | KeyboardEventSource::Sticky(_) => None,
        };
        cache.unwrap_or_else(|| inner.get_activated_layer())
    }

    /// Read the action currently bound to a `(layer, row, col)` position.
    ///
    /// This is the post-storage, post-Vial state — i.e. what the keyboard will
    /// actually emit when that key fires, not the compile-time default. Useful
    /// for accessory displays / status surfaces that want to mirror the live
    /// keymap.
    pub fn action_at_pos(&self, layer: usize, row: u8, col: u8) -> KeyAction {
        self.inner
            .borrow()
            .get_action_at(KeyboardEventSource::key_pos(col, row), layer)
    }

    /// Active layer index (after layer-toggle/momentary updates).
    pub fn active_layer(&self) -> u8 {
        self.inner.borrow().get_activated_layer()
    }

    pub(crate) fn set_action_at(&self, source: KeyboardEventSource, layer: usize, action: KeyAction) {
        self.inner.borrow_mut().set_action_at(source, layer, action);
    }

    pub(crate) fn hold_layer(&self, layer: u8, event: KeyboardEvent) {
        self.inner.borrow_mut().hold_layer(layer, event);
    }

    pub(crate) fn activate_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().activate_layer(layer_num);
    }

    pub(crate) fn deactivate_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().deactivate_layer(layer_num);
    }

    pub(crate) fn toggle_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().toggle_layer(layer_num);
    }

    /// Clear explicit activation without discarding momentary holders.
    pub(crate) fn deactivate_layer_if_active(&self, layer_num: u8) {
        let mut inner = self.inner.borrow_mut();
        let idx = layer_num as usize;
        if idx >= inner.num_layer || !inner.layer_state[idx] {
            return;
        }
        inner.layer_state[idx] = false;
        inner.update_tri_layer();
    }

    pub(crate) fn hand(&self, source: KeyboardEventSource) -> Hand {
        self.inner.borrow().hand(source)
    }

    pub(crate) fn holds_layer(&self, source: KeyboardEventSource) -> bool {
        self.inner.borrow().held_layers.iter().any(|&(s, _)| s == source)
    }

    pub(crate) fn with_auto_mouse_layers<R>(&self, f: impl FnOnce(&[crate::config::AutoMouseLayerConfig]) -> R) -> R {
        f(&self.inner.borrow().behavior.auto_mouse_layer)
    }

    pub(crate) fn matches_auto_mouse_deactivate_except(
        &self,
        idx: usize,
        action: Action,
        source: KeyboardEventSource,
    ) -> bool {
        let inner = self.inner.borrow();
        let (pos, hand) = (source.as_key_pos(), inner.hand(source));
        #[cfg(feature = "host")]
        {
            inner
                .key_groups
                .matches(KeyGroupId::AutoMouse(idx).index(), Some(action), pos, hand)
        }
        #[cfg(not(feature = "host"))]
        {
            inner.behavior.auto_mouse_layer[idx]
                .deactivate_except
                .matches(Some(action), pos, hand)
        }
    }

    #[cfg(feature = "host")]
    pub(crate) fn get_auto_mouse_layer(&self, idx: usize) -> Option<crate::config::behavior::AutoMouseLayer> {
        if idx >= crate::MAX_AUTO_MOUSE_LAYERS {
            return None;
        }
        let inner = self.inner.borrow();
        let cfg = inner.behavior.auto_mouse_layer.get(idx)?;
        let deactivate_except = inner.key_groups.read(KeyGroupId::AutoMouse(idx).index());
        Some(crate::config::behavior::AutoMouseLayer::from_config(
            cfg,
            deactivate_except,
        ))
    }

    #[cfg(feature = "host")]
    pub(crate) fn set_auto_mouse_layer(&self, idx: usize, entry: &crate::config::behavior::AutoMouseLayer) -> bool {
        if idx >= crate::MAX_AUTO_MOUSE_LAYERS {
            return false;
        }
        let mut inner = self.inner.borrow_mut();
        let inner = &mut *inner;
        let Some(slot) = inner.behavior.auto_mouse_layer.get_mut(idx) else {
            return false;
        };
        if !inner
            .key_groups
            .update(KeyGroupId::AutoMouse(idx).index(), &entry.deactivate_except)
        {
            return false;
        }
        entry.update(slot);
        true
    }

    /// Whether `layer_num` is active (explicitly or via a momentary holder).
    ///
    /// Unlike [`Self::active_layer`] (which returns only the topmost), this
    /// reports each layer individually.
    pub(crate) fn is_layer_active(&self, layer_num: u8) -> bool {
        let inner = self.inner.borrow();
        let idx = layer_num as usize;
        idx < inner.num_layer && inner.is_layer_active(idx)
    }

    pub(crate) fn num_layer(&self) -> usize {
        self.inner.borrow().num_layer
    }

    pub(crate) fn get_default_layer(&self) -> u8 {
        self.inner.borrow().get_default_layer()
    }

    pub(crate) fn set_default_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().set_default_layer(layer_num);
    }

    pub(crate) fn layout_option(&self) -> u32 {
        self.inner.borrow().layout_option
    }

    pub(crate) fn set_layout_option(&self, layout_option: u32) {
        self.inner.borrow_mut().layout_option = layout_option;
    }

    /// The behavior config as one storage item; taken after a RAM change so the
    /// next writer's snapshot includes it.
    #[cfg(feature = "storage")]
    pub(crate) fn behavior_snapshot(&self) -> crate::storage::schema::BehaviorConfig {
        (&*self.inner.borrow().behavior).into()
    }

    pub(crate) fn update_fn_layer_state(&self) {
        self.inner.borrow_mut().update_fn_layer_state();
    }

    pub(crate) fn get_keymap_config(&self) -> (usize, usize, usize) {
        self.inner.borrow().get_keymap_config()
    }

    pub(crate) fn combo_timeout(&self) -> Duration {
        self.inner.borrow().behavior.combo.timeout
    }

    pub(crate) fn combo_prior_idle_time(&self) -> Option<Duration> {
        self.inner.borrow().behavior.combo.prior_idle_time
    }

    pub(crate) fn sticky_profile(&self, profile: u8) -> StickyProfile {
        *self.inner.borrow().behavior.sticky_key.profile(profile)
    }

    pub(crate) fn matches_sticky_ignore(&self, profile: u8, action: Action, source: KeyboardEventSource) -> bool {
        let inner = self.inner.borrow();
        let (pos, hand) = (source.as_key_pos(), inner.hand(source));
        #[cfg(feature = "rynk")]
        return inner
            .key_groups
            .matches(KeyGroupId::Sticky(profile).index(), Some(action), pos, hand);
        #[cfg(not(feature = "rynk"))]
        inner
            .behavior
            .sticky_key
            .profile(profile)
            .ignore
            .is_some_and(|ignore| ignore.matches(Some(action), pos, hand))
    }

    #[cfg(feature = "rynk")]
    pub(crate) fn with_sticky_profile<R>(
        &self,
        idx: u8,
        f: impl FnOnce(
            crate::config::behavior::StickyProfile,
            rmk_types::key_group::BuiltinKeyGroup,
            &[rmk_types::key_group::KeyGroupItem],
        ) -> R,
    ) -> Option<R> {
        let inner = self.inner.borrow();
        let profile = *inner.behavior.sticky_key.get(idx)?;
        let (builtin, keys) = inner.key_groups.read_parts(KeyGroupId::Sticky(idx).index());
        Some(f(profile, builtin, keys))
    }

    #[cfg(all(test, feature = "rynk"))]
    pub(crate) fn get_sticky_profile(&self, idx: u8) -> Option<rmk_types::sticky::StickyProfile> {
        let inner = self.inner.borrow();
        let profile = *inner.behavior.sticky_key.get(idx)?;
        Some(profile.to_sticky_profile(inner.key_groups.read(KeyGroupId::Sticky(idx).index())))
    }

    /// `false` when `idx` is out of range or the key group pool is full.
    #[cfg(feature = "rynk")]
    pub(crate) fn set_sticky_profile(&self, idx: u8, profile: &rmk_types::sticky::StickyProfile) -> bool {
        let mut inner = self.inner.borrow_mut();
        let inner = &mut *inner;
        let Some(slot) = inner.behavior.sticky_key.get_mut(idx) else {
            return false;
        };
        if !inner
            .key_groups
            .update(KeyGroupId::Sticky(idx).index(), &profile.ignore)
        {
            return false;
        }
        slot.update_from(profile);
        true
    }

    #[cfg(feature = "rynk")]
    pub(crate) fn key_group_pool_usage(&self) -> u16 {
        self.inner.borrow().key_groups.used()
    }

    #[cfg(feature = "vial")]
    pub(crate) fn one_shot_timeout(&self) -> u16 {
        self.inner.borrow().behavior.sticky_key.default_profile.wait_timeout_ms
    }

    pub(crate) fn tap_interval(&self) -> u16 {
        self.inner.borrow().behavior.tap.tap_interval
    }

    pub(crate) fn tap_capslock_interval(&self) -> u16 {
        self.inner.borrow().behavior.tap.tap_capslock_interval
    }

    pub(crate) fn morse_enable_flow_tap(&self) -> bool {
        self.inner.borrow().behavior.morse.enable_flow_tap
    }

    pub(crate) fn morse_prior_idle_time(&self) -> Duration {
        self.inner.borrow().behavior.morse.prior_idle_time
    }

    pub(crate) fn morse_default_profile(&self) -> MorseProfile {
        self.inner.borrow().behavior.morse.default_profile
    }

    /// The profile set on a tap-hold or morse key itself, if it has one.
    /// Fields it leaves unset come from the default profile.
    pub(crate) fn key_morse_profile(&self, key_action: &KeyAction) -> Option<MorseProfile> {
        let inner = self.inner.borrow();
        let morse = &inner.behavior.morse;
        match key_action {
            KeyAction::TapHold(_, _, idx) => morse.profiles.get(*idx as usize).copied(),
            KeyAction::Morse(idx) => morse.morses.get(*idx as usize).map(|morse| morse.profile),
            _ => None,
        }
    }

    pub(crate) fn mouse_key_config(&self) -> MouseKeyConfig {
        self.inner.borrow().behavior.mouse_key
    }

    pub(crate) fn morses_len(&self) -> usize {
        self.inner.borrow().behavior.morse.morses.len()
    }

    pub(crate) fn set_combo_timeout(&self, timeout: Duration) {
        self.inner.borrow_mut().behavior.combo.timeout = timeout;
    }

    #[cfg(feature = "vial")]
    pub(crate) fn set_one_shot_timeout(&self, ms: u16) {
        self.inner
            .borrow_mut()
            .behavior
            .sticky_key
            .default_profile
            .wait_timeout_ms = ms;
    }

    pub(crate) fn set_tap_interval(&self, interval: u16) {
        self.inner.borrow_mut().behavior.tap.tap_interval = interval;
    }

    pub(crate) fn set_tap_capslock_interval(&self, interval: u16) {
        self.inner.borrow_mut().behavior.tap.tap_capslock_interval = interval;
    }

    pub(crate) fn set_morse_default_profile(&self, profile: MorseProfile) {
        self.inner.borrow_mut().behavior.morse.default_profile = profile;
    }

    pub(crate) fn set_morse_prior_idle_time(&self, time: Duration) {
        self.inner.borrow_mut().behavior.morse.prior_idle_time = time;
    }

    pub(crate) fn get_morse(&self, idx: usize) -> Option<Ref<'_, Morse>> {
        if idx >= crate::MAX_MORSES {
            return None;
        }
        Ref::filter_map(self.inner.borrow(), |inner| inner.behavior.morse.morses.get(idx)).ok()
    }

    pub(crate) fn with_morse_mut<R>(&self, idx: usize, f: impl FnOnce(&mut Morse) -> R) -> Option<R> {
        if idx >= crate::MAX_MORSES {
            return None;
        }
        self.inner.borrow_mut().behavior.morse.morses.get_mut(idx).map(f)
    }

    pub(crate) fn with_forks<R>(&self, f: impl FnOnce(&[Fork]) -> R) -> R {
        if crate::MAX_FORKS == 0 {
            return f(&[]);
        }
        let inner = self.inner.borrow();
        f(&inner.behavior.fork.forks)
    }

    pub(crate) fn set_fork(&self, idx: usize, fork: Fork) -> bool {
        if crate::MAX_FORKS == 0 {
            return false;
        }
        let mut inner = self.inner.borrow_mut();
        let Some(slot) = inner.behavior.fork.forks.get_mut(idx) else {
            return false;
        };
        *slot = fork;
        true
    }

    pub(crate) fn with_combos<R>(&self, f: impl FnOnce(&[Option<Combo>; crate::MAX_COMBOS]) -> R) -> R {
        let inner = self.inner.borrow();
        f(&inner.behavior.combo.combos)
    }

    /// Combo slots paired by index with their press state.
    pub(crate) fn with_combo_states<R>(
        &self,
        f: impl FnOnce(&[Option<Combo>; crate::MAX_COMBOS], &mut [ComboState; crate::MAX_COMBOS]) -> R,
    ) -> R {
        let mut inner = self.inner.borrow_mut();
        let inner = &mut *inner;
        f(&inner.behavior.combo.combos, &mut inner.combo_states)
    }

    /// Replace combo slot `idx` and clear its press state, so the new combo doesn't
    /// inherit keys held for the old one. Returns `false` if `idx` is out of range.
    pub(crate) fn set_combo(&self, idx: usize, combo: Option<Combo>) -> bool {
        if idx >= crate::MAX_COMBOS {
            return false;
        }
        let mut inner = self.inner.borrow_mut();
        inner.behavior.combo.combos[idx] = combo;
        inner.combo_states[idx] = ComboState::default();
        true
    }

    pub(crate) fn macros<R>(&self, f: impl FnOnce(&mut Macros<'a>) -> R) -> R {
        f(&mut self.inner.borrow_mut().macros)
    }

    pub(crate) fn mouse_buttons(&self) -> u8 {
        self.inner.borrow().mouse_buttons
    }

    pub(crate) fn set_mouse_buttons(&self, buttons: u8) {
        self.inner.borrow_mut().mouse_buttons = buttons;
    }

    pub(crate) fn get_action_by_flat_index(&self, index: usize) -> KeyAction {
        let inner = self.inner.borrow();
        if index < inner.layers.len() {
            inner.layers[index]
        } else {
            KeyAction::No
        }
    }

    pub(crate) fn num_encoders(&self) -> usize {
        self.inner.borrow().num_encoder
    }

    pub(crate) fn get_encoder_action(&self, layer: usize, id: usize) -> Option<EncoderAction> {
        let inner = self.inner.borrow();
        let idx = inner.encoder_index(layer, id);
        inner.encoders.get(idx).copied()
    }

    pub(crate) fn set_encoder_direction(
        &self,
        layer: usize,
        id: usize,
        clockwise: bool,
        action: KeyAction,
    ) -> Option<EncoderAction> {
        let mut inner = self.inner.borrow_mut();
        let idx = inner.encoder_index(layer, id);
        if let Some(encoder_action) = inner.encoders.get_mut(idx) {
            if clockwise {
                encoder_action.clockwise = action;
            } else {
                encoder_action.counter_clockwise = action;
            }
            return Some(*encoder_action);
        }
        None
    }

    /// Write both directions of an encoder under one borrow. Returns `false`
    /// if the slot is out of range.
    pub(crate) fn set_encoder(&self, layer: usize, id: usize, action: EncoderAction) -> bool {
        let mut inner = self.inner.borrow_mut();
        let idx = inner.encoder_index(layer, id);
        if let Some(slot) = inner.encoders.get_mut(idx) {
            *slot = action;
            return true;
        }
        false
    }

    #[cfg(any(feature = "host_lock", feature = "split"))]
    pub(crate) fn update_matrix_state(&self, event: &KeyboardEvent) {
        if let KeyboardEventSource::Key(KeyPos { row, col }) = event.source {
            let mut inner = self.inner.borrow_mut();
            let Some(state) = inner.key_index(row, col).and_then(|idx| inner.key_state.get_mut(idx)) else {
                warn!("Matrix update out of bounds");
                return;
            };
            state.set_pressed(event.pressed);
        }
    }

    /// Copy the bitmap out in natural row-major order, each row padded to whole
    /// bytes (bit 0 = col 0, low byte first within a row) — the Rynk
    /// `MatrixState` wire order. Bytes past the end of `target` are dropped.
    #[cfg(feature = "host_lock")]
    pub(crate) fn read_matrix_state(&self, target: &mut [u8]) {
        let inner = self.inner.borrow();
        let row_len = inner.col.div_ceil(8);
        let n = (inner.row * row_len).min(target.len());
        target[..n].fill(0);
        for row in 0..inner.row {
            for col in 0..inner.col {
                let byte = row * row_len + col / 8;
                if byte < n
                    && inner
                        .key_state
                        .get(row * inner.col + col)
                        .is_some_and(MatrixKeyState::pressed)
                {
                    target[byte] |= 1 << (col % 8);
                }
            }
        }
    }

    #[cfg(feature = "host_lock")]
    pub(crate) fn read_matrix_key(&self, row: u8, col: u8) -> bool {
        let inner = self.inner.borrow();
        let Some(state) = inner.key_index(row, col).and_then(|idx| inner.key_state.get(idx)) else {
            warn!("Matrix read out of bounds");
            return false;
        };
        state.pressed()
    }

    /// Next pressed key position belonging to `matrix`, in row-major order.
    #[cfg(feature = "split")]
    pub(crate) fn next_pressed_in_peripheral(&self, matrix: crate::split::PeripheralMatrixConfig) -> Option<(u8, u8)> {
        let inner = self.inner.borrow();
        let row_end = (matrix.row_offset as usize)
            .saturating_add(matrix.rows as usize)
            .min(inner.row)
            .min(u8::MAX as usize + 1);
        let col_end = (matrix.col_offset as usize)
            .saturating_add(matrix.cols as usize)
            .min(inner.col)
            .min(u8::MAX as usize + 1);
        for row in matrix.row_offset as usize..row_end {
            for col in matrix.col_offset as usize..col_end {
                if inner
                    .key_state
                    .get(row * inner.col + col)
                    .is_some_and(MatrixKeyState::pressed)
                {
                    return Some((row as u8, col as u8));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod test {
    use crate::k;

    #[test]
    fn is_layer_active_reports_individual_layer_state() {
        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};

        let mut data = KeymapData::<1, 1, 4>::new([[[k!(A)]], [[k!(B)]], [[k!(C)]], [[k!(D)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Layer 0 is the default but not explicitly set in the mask.
        assert!(!keymap.is_layer_active(0));
        assert!(!keymap.is_layer_active(3));
        // Out-of-range returns false (no panic).
        assert!(!keymap.is_layer_active(99));

        keymap.activate_layer(2);
        assert!(keymap.is_layer_active(2));
        assert!(!keymap.is_layer_active(1));
        assert!(!keymap.is_layer_active(3));

        keymap.deactivate_layer_if_active(2);
        assert!(!keymap.is_layer_active(2));
        keymap.deactivate_layer_if_active(2);
        assert!(!keymap.is_layer_active(2));
    }

    #[cfg(feature = "host")]
    #[test]
    fn set_auto_mouse_layer_updates_config_without_changing_layer_state() {
        use embassy_time::Duration;
        use rmk_types::key_group::KeyGroup;

        use crate::config::behavior::AutoMouseLayer;
        use crate::config::{AutoMouseLayerConfig, BehaviorConfig, PositionalConfig};
        use crate::event::KeyboardEvent;
        use crate::keymap::{KeyMap, KeymapData};

        let mut data = KeymapData::<1, 1, 4>::new([[[k!(A)]], [[k!(B)]], [[k!(C)]], [[k!(D)]]]);
        let mut behavior = BehaviorConfig::default();
        behavior
            .auto_mouse_layer
            .push(AutoMouseLayerConfig::new(None, 1, Duration::from_millis(500), 1))
            .unwrap();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        let mut flagged = keymap.get_auto_mouse_layer(0).unwrap();
        flagged.reset_timeout_on_key = true;
        assert!(keymap.set_auto_mouse_layer(0, &flagged));
        assert!(keymap.get_auto_mouse_layer(0).unwrap().reset_timeout_on_key);

        // Moving target_layer is a pure config write and leaves active layer state untouched.
        keymap.hold_layer(1, KeyboardEvent::temp_layer(1, true));
        let moved = AutoMouseLayer {
            target_layer: 2,
            deactivate_except: KeyGroup::mouse().clone(),
            ..flagged
        };
        assert!(keymap.set_auto_mouse_layer(0, &moved));
        assert_eq!(keymap.get_auto_mouse_layer(0).unwrap().target_layer, 2);
        assert!(keymap.is_layer_active(1));
    }

    #[cfg(feature = "rynk")]
    #[test]
    fn sticky_ignore_write_succeeds_exactly_when_pool_usage_says_it_fits() {
        use embassy_time::Duration;
        use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem, key_group_fits};
        use rmk_types::key_position::KeyPos;
        use rmk_types::sticky::{STICKY_PROFILE_DEFAULT, StickyProfile};

        use crate::config::behavior::AutoMouseLayer;
        use crate::config::{AutoMouseLayerConfig, BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};

        let group = |row: u8, n: usize| {
            let mut g = KeyGroup::from_builtin(BuiltinKeyGroup::MODIFIER);
            for col in 0..n {
                g.keys.push(KeyGroupItem::Pos(KeyPos { row, col: col as u8 })).unwrap();
            }
            g
        };
        let mut data = KeymapData::<1, 1, 1>::new([[[k!(A)]]]);
        let mut behavior = BehaviorConfig::default();
        for i in 0..2 {
            behavior
                .auto_mouse_layer
                .push(AutoMouseLayerConfig::new(None, i, Duration::from_millis(500), 1))
                .unwrap();
        }
        behavior.sticky_key.fill_profiles();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        let capacity = crate::KEY_GROUP_POOL_SIZE as u16;
        let max_items = crate::KEY_GROUP_ITEMS as u8;
        // Fill auto-mouse entries first (2 * 16 = 32 entries) so sticky shares the remaining space.
        for i in 0..2 {
            let mut entry = keymap.get_auto_mouse_layer(i).unwrap();
            entry.deactivate_except = group(10 + i as u8, 16);
            assert!(keymap.set_auto_mouse_layer(i, &entry));
        }
        assert_eq!(keymap.key_group_pool_usage(), 32);

        // Append, hit capacity, clear an interior group (compacting later ones), and grow/shrink.
        for (idx, n, fits) in [
            (0, 16, true),
            (1, 10, true),
            (2, 7, false),
            (2, 6, true),
            (0, 0, true),
            (3, 16, true),
            (STICKY_PROFILE_DEFAULT, 1, false),
            (1, 11, false),
            (1, 5, true),
        ] {
            let old = keymap.get_sticky_profile(idx).unwrap();
            let new = StickyProfile {
                ignore: group(idx, n),
                ..old.clone()
            };
            let used = keymap.key_group_pool_usage();
            assert_eq!(
                key_group_fits(capacity, max_items, used, &old.ignore, &new.ignore),
                fits,
                "{idx} -> {n} with used={used}"
            );
            assert_eq!(
                keymap.set_sticky_profile(idx, &new),
                fits,
                "{idx} -> {n} with used={used}"
            );
            assert_eq!(keymap.get_sticky_profile(idx), Some(if fits { new } else { old }));
        }

        // Clearing an auto-mouse group compacts sticky groups behind it without corrupting them.
        let before_sticky_1 = keymap.get_sticky_profile(1).unwrap();
        let before_sticky_2 = keymap.get_sticky_profile(2).unwrap();
        let before_sticky_3 = keymap.get_sticky_profile(3).unwrap();
        let cleared = AutoMouseLayer {
            deactivate_except: KeyGroup::from_builtin(BuiltinKeyGroup::MOUSE),
            ..keymap.get_auto_mouse_layer(0).unwrap()
        };
        assert!(keymap.set_auto_mouse_layer(0, &cleared));
        assert_eq!(keymap.key_group_pool_usage(), 43);
        assert_eq!(keymap.get_sticky_profile(1), Some(before_sticky_1));
        assert_eq!(keymap.get_sticky_profile(2), Some(before_sticky_2));
        assert_eq!(keymap.get_sticky_profile(3), Some(before_sticky_3));
        assert_eq!(keymap.get_auto_mouse_layer(1).unwrap().deactivate_except, group(11, 16));
    }

    #[test]
    fn build_seeds_layer_state_for_nonzero_default_layer() {
        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::event::{ActiveLayerEvent, StateEvent, SubscribableEvent};
        use crate::keymap::{KeyMap, KeymapData};

        let mut data = KeymapData::<1, 1, 3>::new([[[k!(A)]], [[k!(B)]], [[k!(C)]]]);
        let mut behavior = BehaviorConfig {
            default_layer: 2,
            ..BehaviorConfig::default()
        };
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        assert_eq!(ActiveLayerEvent::current(), ActiveLayerEvent(2));

        let mut sub = ActiveLayerEvent::subscriber();
        keymap.set_default_layer(0);
        assert_eq!(ActiveLayerEvent::current(), ActiveLayerEvent(0));
        assert_eq!(sub.try_changed(), Some(ActiveLayerEvent(0)));
    }

    #[test]
    fn out_of_range_positions_do_not_panic_or_wrap() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::event::KeyboardEventSource;
        use crate::keymap::{KeyMap, KeymapData};

        // One key per layer: layer 0 holds A, layer 1 holds B.
        let mut data = KeymapData::<1, 1, 2>::new([[[k!(A)]], [[k!(B)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Positive control: a valid position resolves normally.
        assert_eq!(keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 0), k!(A));

        // Out-of-range col and layer read as No instead of panicking.
        assert_eq!(
            keymap.get_action_at(KeyboardEventSource::key_pos(1, 0), 0),
            KeyAction::No
        );
        assert_eq!(
            keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 2),
            KeyAction::No
        );

        // Out-of-range row: the flat index would wrap into layer 1's [0][0],
        // which holds B. The bounds check must return No, not the wrapped action.
        assert_eq!(
            keymap.get_action_at(KeyboardEventSource::key_pos(0, 1), 0),
            KeyAction::No
        );

        // Out-of-range writes are dropped without panicking or corrupting
        // the wrapped slot.
        keymap.set_action_at(KeyboardEventSource::key_pos(0, 1), 0, k!(C));
        assert_eq!(keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 1), k!(B));
    }

    #[test]
    fn out_of_range_events_do_not_panic_in_layer_cache() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::event::KeyboardEvent;
        use crate::keymap::{KeyMap, KeymapData};

        // One key per layer: layer 0 holds A, layer 1 holds B.
        let mut data = KeymapData::<1, 1, 2>::new([[[k!(A)]], [[k!(B)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Press and release at an out-of-range col: the flat cache index would
        // be out of bounds. Both directions must resolve to No without panicking.
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 1, true)),
            KeyAction::No
        );
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 1, false)),
            KeyAction::No
        );

        // The cache entry for the valid position is untouched by the
        // out-of-range events.
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 0, true)),
            k!(A)
        );
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 0, false)),
            k!(A)
        );
    }

    #[cfg(any(feature = "host_lock", feature = "split"))]
    #[test]
    fn matrix_key_state_preserves_layer_cache_and_pressed_flag() {
        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::event::{KeyboardEvent, KeyboardEventSource};
        use crate::keymap::{KeyMap, KeymapData};

        // 2x3 matrix, 2 layers.
        let mut data = KeymapData::<2, 3, 2>::new([
            [[k!(A), k!(B), k!(C)], [k!(D), k!(E), k!(F)]],
            [[k!(Kc1), k!(Kc2), k!(Kc3)], [k!(Kc4), k!(Kc5), k!(Kc6)]],
        ]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<2, 3>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Press (0, 0) on layer 0.
        let press_00 = KeyboardEvent::key(0, 0, true);
        keymap.update_matrix_state(&press_00);
        assert_eq!(keymap.get_action_with_layer_cache(press_00), k!(A));
        assert_eq!(keymap.pressed_layer(press_00.source), 0);

        // Activate layer 1, press (1, 2) on layer 1, then deactivate layer 1.
        keymap.activate_layer(1);
        let press_12 = KeyboardEvent::key(1, 2, true);
        keymap.update_matrix_state(&press_12);
        assert_eq!(keymap.get_action_with_layer_cache(press_12), k!(Kc6));
        keymap.deactivate_layer(1);

        // Both layer cache and pressed flag remain intact and independent.
        assert_eq!(keymap.pressed_layer(KeyboardEventSource::key_pos(0, 0)), 0);
        assert_eq!(keymap.pressed_layer(KeyboardEventSource::key_pos(2, 1)), 1);

        #[cfg(feature = "host_lock")]
        {
            assert!(keymap.read_matrix_key(0, 0));
            assert!(!keymap.read_matrix_key(0, 1));
            assert!(keymap.read_matrix_key(1, 2));
            let mut bitmap = [0u8; 2];
            keymap.read_matrix_state(&mut bitmap);
            assert_eq!(bitmap, [0b001, 0b100]);
        }

        #[cfg(feature = "split")]
        {
            let right_half = crate::split::PeripheralMatrixConfig {
                rows: 2,
                cols: 2,
                row_offset: 0,
                col_offset: 1,
            };
            assert_eq!(keymap.next_pressed_in_peripheral(right_half), Some((1, 2)));
        }

        // Release (1, 2): clears its pressed flag while still resolving layer 1's action,
        // and leaves (0, 0) pressed on layer 0.
        let release_12 = KeyboardEvent::key(1, 2, false);
        keymap.update_matrix_state(&release_12);
        assert_eq!(keymap.get_action_with_layer_cache(release_12), k!(Kc6));
        assert_eq!(keymap.pressed_layer(KeyboardEventSource::key_pos(0, 0)), 0);

        #[cfg(feature = "host_lock")]
        {
            assert!(keymap.read_matrix_key(0, 0));
            assert!(!keymap.read_matrix_key(1, 2));
        }

        #[cfg(feature = "split")]
        {
            let right_half = crate::split::PeripheralMatrixConfig {
                rows: 2,
                cols: 2,
                row_offset: 0,
                col_offset: 1,
            };
            assert_eq!(keymap.next_pressed_in_peripheral(right_half), None);
        }
    }
}
