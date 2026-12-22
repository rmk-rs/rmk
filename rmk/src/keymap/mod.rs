pub(crate) mod combo;
#[cfg(any(feature = "host", test))]
pub(crate) mod key_groups;
pub(crate) mod macros;
#[cfg(all(feature = "storage", feature = "host"))]
mod storage;

use core::cell::{Ref, RefCell};

use embassy_time::Duration;
use rmk_types::action::{Action, EncoderAction, KeyAction, TouchAction, TouchGesture};
use rmk_types::fork::Fork;
#[cfg(feature = "host")]
use rmk_types::key_group::KeyGroupItem;
use rmk_types::key_position::{Hand, KeyPos};
use rmk_types::morse::{Morse, MorseProfile};
#[cfg(feature = "host")]
use rmk_types::sticky::{STICKY_PROFILE_DEFAULT, StickyProfile};
#[cfg(all(feature = "storage", feature = "host"))]
use {
    crate::{boot::reboot_keyboard, storage::Storage},
    embedded_storage_async::nor_flash::NorFlash,
};

use self::combo::ComboState;
#[cfg(feature = "host")]
use self::key_groups::{KeyGroupHandle, KeyGroupPool};
use self::macros::Macros;
use crate::config::behavior::Combo;
use crate::config::{BehaviorConfig, MouseKeyConfig, PositionalConfig, StickyProfile};
use crate::event::{Direction, KeyboardEvent, KeyboardEventSource, LayerChangeEvent, publish_event};

/// Recording the matrix pressed state for host unlock and matrix queries.
#[cfg(feature = "host_lock")]
pub struct MatrixState {
    // 30 bytes is the limit by Vial and 240 keys is enough for most keyboards
    state: [u8; 30],
    row: usize,
    col: usize,
    row_len: usize,
}

#[cfg(feature = "host_lock")]
impl MatrixState {
    pub fn new(row: usize, col: usize) -> Self {
        let row_len = col.div_ceil(8);
        assert!(row * row_len <= 30, "Matrix too large for MatrixState");
        Self {
            state: [0; 30],
            row,
            col,
            row_len,
        }
    }

    pub fn update(&mut self, event: &KeyboardEvent) {
        use rmk_types::key_position::KeyPos;
        if let KeyboardEventSource::Key(KeyPos { row, col }) = event.source {
            if row as usize >= self.row || col as usize >= self.col {
                warn!("Matrix read out of bounds");
                return;
            }
            let pressed = event.pressed;
            let index = row as usize * self.row_len * 8 + col as usize;
            let byte_index = index / 8;
            let bit_index = index % 8;
            self.state[byte_index] = self.state[byte_index] & !(1 << bit_index) | ((pressed as u8) << bit_index);
        }
    }

    /// Copy the bitmap out in natural row-major order (bit 0 = col 0,
    /// low byte first within a row) — the Rynk `MatrixState` wire order.
    pub fn read_all(&self, target: &mut [u8]) {
        let n = (self.row * self.row_len).min(target.len());
        target[..n].copy_from_slice(&self.state[..n]);
    }

    pub fn read(&self, row: u8, col: u8) -> bool {
        if row as usize >= self.row || col as usize >= self.col {
            warn!("Matrix read out of bounds");
            return false;
        }
        let index = row as usize * self.row_len * 8 + col as usize;
        let byte_index = index / 8;
        let bit_index = index % 8;
        self.state[byte_index] & (1 << bit_index) != 0
    }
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
    /// Layer cache for key positions
    layer_cache: [[u8; COL]; ROW],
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
    /// Shared pool of custom key group items across all features.
    #[cfg(feature = "host")]
    pub(crate) key_group_pool: [Option<KeyGroupItem>; crate::KEY_GROUP_POOL_SIZE],
    /// Runtime `deactivate_except` handles for each auto-mouse layer entry.
    #[cfg(feature = "host")]
    pub(crate) auto_mouse_deactivate_except: [KeyGroupHandle; crate::MAX_AUTO_MOUSE_LAYERS],
    /// Whether each auto-mouse entry was restored from flash; otherwise seeded from defaults.
    #[cfg(feature = "host")]
    pub(crate) auto_mouse_stored: [bool; crate::MAX_AUTO_MOUSE_LAYERS],
    /// Runtime `ignore` handle for the default sticky key profile.
    #[cfg(feature = "host")]
    pub(crate) sticky_default_ignore: KeyGroupHandle,
    /// Whether the default sticky profile was restored from flash; otherwise seeded from defaults.
    #[cfg(feature = "host")]
    pub(crate) sticky_default_stored: bool,
    /// Runtime `ignore` handles for each named sticky key profile slot.
    #[cfg(feature = "host")]
    pub(crate) sticky_profile_ignores: [KeyGroupHandle; crate::MAX_STICKY_PROFILES],
    /// Whether each named sticky profile slot was restored from flash; otherwise seeded from defaults.
    #[cfg(feature = "host")]
    pub(crate) sticky_profiles_stored: [bool; crate::MAX_STICKY_PROFILES],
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
            layer_cache: [[0; COL]; ROW],
            encoder_layer_cache: [[0u8; 2]; NUM_ENCODER],
            touch_layer_cache: [],
            layout_option: 0,
            #[cfg(feature = "host")]
            macros: [0; crate::MACRO_SPACE_SIZE],
            #[cfg(feature = "host")]
            macros_stored: false,
            #[cfg(feature = "host")]
            key_group_pool: [None; crate::KEY_GROUP_POOL_SIZE],
            #[cfg(feature = "host")]
            auto_mouse_deactivate_except: [KeyGroupHandle::EMPTY; crate::MAX_AUTO_MOUSE_LAYERS],
            #[cfg(feature = "host")]
            auto_mouse_stored: [false; crate::MAX_AUTO_MOUSE_LAYERS],
            #[cfg(feature = "host")]
            sticky_default_ignore: KeyGroupHandle::EMPTY,
            #[cfg(feature = "host")]
            sticky_default_stored: false,
            #[cfg(feature = "host")]
            sticky_profile_ignores: [KeyGroupHandle::EMPTY; crate::MAX_STICKY_PROFILES],
            #[cfg(feature = "host")]
            sticky_profiles_stored: [false; crate::MAX_STICKY_PROFILES],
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
            layer_cache: self.layer_cache,
            encoder_layer_cache: self.encoder_layer_cache,
            touch_layer_cache: [[0u8; TouchGesture::COUNT]; NUM_TOUCHPAD],
            layout_option: self.layout_option,
            #[cfg(feature = "host")]
            macros: self.macros,
            #[cfg(feature = "host")]
            macros_stored: self.macros_stored,
            #[cfg(feature = "host")]
            key_group_pool: self.key_group_pool,
            #[cfg(feature = "host")]
            auto_mouse_deactivate_except: self.auto_mouse_deactivate_except,
            #[cfg(feature = "host")]
            auto_mouse_stored: self.auto_mouse_stored,
            #[cfg(feature = "host")]
            sticky_default_ignore: self.sticky_default_ignore,
            #[cfg(feature = "host")]
            sticky_default_stored: self.sticky_default_stored,
            #[cfg(feature = "host")]
            sticky_profile_ignores: self.sticky_profile_ignores,
            #[cfg(feature = "host")]
            sticky_profiles_stored: self.sticky_profiles_stored,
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
    /// Layer cache for keys: row * col
    layer_cache: &'a mut [u8],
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
    key_groups: KeyGroupPool<'a>,
    #[cfg(feature = "host")]
    auto_mouse_deactivate_except: &'a mut [KeyGroupHandle; crate::MAX_AUTO_MOUSE_LAYERS],
    #[cfg(feature = "host")]
    sticky_default_ignore: &'a mut KeyGroupHandle,
    #[cfg(all(feature = "storage", feature = "host"))]
    sticky_default_stored: &'a mut bool,
    #[cfg(feature = "host")]
    sticky_profile_ignores: &'a mut [KeyGroupHandle; crate::MAX_STICKY_PROFILES],
    /// Matrix state for vial lock
    #[cfg(feature = "host_lock")]
    matrix_state: MatrixState,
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
    fn cache_index(&self, row: usize, col: usize) -> usize {
        row * self.col + col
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
        let before = self.get_activated_layer();
        self.behavior.default_layer = layer_num;
        let after = self.get_activated_layer();
        // With no layer key held, the activated layer follows the default; a
        // held layer masks the change and observers see nothing.
        if before != after {
            publish_event(LayerChangeEvent::new(after));
        }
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
            | KeyboardEventSource::Sticky(_)
            | KeyboardEventSource::KeyCode(_) => KeyAction::No,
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
            | KeyboardEventSource::Sticky(_)
            | KeyboardEventSource::KeyCode(_) => {}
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
        let cache = match source {
            KeyboardEventSource::Key(key_pos) => {
                let ci = self.cache_index(key_pos.row as usize, key_pos.col as usize);
                self.layer_cache.get_mut(ci)
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) if encoder_pos.direction != Direction::None => {
                let ci = self.encoder_cache_index(encoder_pos.id as usize, encoder_pos.direction as usize);
                self.encoder_layer_cache.get_mut(ci)
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let ci = self.touch_cache_index(touch_pos.id as usize, touch_pos.gesture);
                self.touch_layer_cache.get_mut(ci)
            }
            KeyboardEventSource::RotaryEncoder(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::Sticky(_)
            | KeyboardEventSource::KeyCode(_) => None,
        };
        cache.map_or(default_layer, |cache| core::mem::replace(cache, layer))
    }

    fn is_layer_active(&self, layer: usize) -> bool {
        self.layer_state[layer] || self.held_layers.iter().any(|(_, held)| *held as usize == layer)
    }

    fn source_pos_and_hand(&self, source: KeyboardEventSource) -> (Option<rmk_types::key_position::KeyPos>, Hand) {
        match source {
            KeyboardEventSource::Key(p) => {
                let i = self.cache_index(p.row as usize, p.col as usize);
                (Some(p), self.hand.get(i).copied().unwrap_or(Hand::Unknown))
            }
            _ => (None, Hand::Unknown),
        }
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
            let layer = self.get_activated_layer();
            publish_event(LayerChangeEvent::new(layer));
        }
    }

    fn update_tri_layer(&mut self) {
        if let Some(ref tri_layer) = self.behavior.tri_layer {
            self.layer_state[tri_layer[2] as usize] =
                self.is_layer_active(tri_layer[0] as usize) && self.is_layer_active(tri_layer[1] as usize);
        }
        let layer = self.get_activated_layer();
        publish_event(LayerChangeEvent::new(layer));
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
        let layers = data.keymap.as_mut_slice().as_flattened_mut().as_flattened_mut();
        let encoders = data.encoder_map.as_mut_slice().as_flattened_mut();
        let layer_state = &mut data.layer_state;
        let layer_cache = data.layer_cache.as_mut_slice().as_flattened_mut();
        let encoder_layer_cache = data.encoder_layer_cache.as_mut_slice().as_flattened_mut();
        let touchpads = data.touch_map.as_mut_slice().as_flattened_mut();
        let touch_layer_cache = data.touch_layer_cache.as_mut_slice().as_flattened_mut();
        let hand = positional_config.hand.as_slice().as_flattened();
        #[cfg(feature = "host")]
        let macros = Macros::new(behavior.keyboard_macros, &mut data.macros, data.macros_stored);
        #[cfg(not(feature = "host"))]
        let macros = Macros::new(behavior.keyboard_macros, &mut [], false);
        #[cfg(feature = "host")]
        let (key_groups, auto_mouse_deactivate_except, sticky_default_ignore, sticky_profile_ignores) = {
            let mut pool = KeyGroupPool::new(&mut data.key_group_pool);
            for ((slot, &stored), cfg) in data
                .auto_mouse_deactivate_except
                .iter_mut()
                .zip(data.auto_mouse_stored.iter())
                .zip(behavior.auto_mouse_layer.iter())
            {
                if !stored {
                    *slot = pool.store(cfg.deactivate_except);
                }
            }
            if !data.sticky_default_stored {
                data.sticky_default_ignore = behavior
                    .sticky_key
                    .default_profile
                    .ignore
                    .map_or(KeyGroupHandle::EMPTY, |g| pool.store(g));
            }
            for ((slot, &stored), cfg) in data
                .sticky_profile_ignores
                .iter_mut()
                .zip(data.sticky_profiles_stored.iter())
                .zip(behavior.sticky_key.profiles.iter())
            {
                if !stored {
                    *slot = cfg.ignore.map_or(KeyGroupHandle::EMPTY, |g| pool.store(g));
                }
            }
            (
                pool,
                &mut data.auto_mouse_deactivate_except,
                &mut data.sticky_default_ignore,
                &mut data.sticky_profile_ignores,
            )
        };

        KeyMap {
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
                layer_cache,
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
                #[cfg(feature = "host")]
                auto_mouse_deactivate_except,
                #[cfg(feature = "host")]
                sticky_default_ignore,
                #[cfg(all(feature = "storage", feature = "host"))]
                sticky_default_stored: &mut data.sticky_default_stored,
                #[cfg(feature = "host")]
                sticky_profile_ignores,
                #[cfg(feature = "host_lock")]
                matrix_state: MatrixState::new(ROW, COL),
            }),
        }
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
        fill_vec(&mut behavior.sticky_key.profiles);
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
        fill_vec(&mut behavior.sticky_key.profiles);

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
            KeyboardEventSource::Key(key_pos) => {
                let ci = inner.cache_index(key_pos.row as usize, key_pos.col as usize);
                inner.layer_cache.get(ci)
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) if encoder_pos.direction != Direction::None => {
                let ci = inner.encoder_cache_index(encoder_pos.id as usize, encoder_pos.direction as usize);
                inner.encoder_layer_cache.get(ci)
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let ci = inner.touch_cache_index(touch_pos.id as usize, touch_pos.gesture);
                inner.touch_layer_cache.get(ci)
            }
            KeyboardEventSource::RotaryEncoder(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::Sticky(_)
            | KeyboardEventSource::KeyCode(_) => None,
        };
        cache.copied().unwrap_or_else(|| inner.get_activated_layer())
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

    /// Activate `layer_num` only if it is currently inactive (including momentary holders).
    pub(crate) fn activate_layer_if_inactive(&self, layer_num: u8) -> bool {
        let mut inner = self.inner.borrow_mut();
        let idx = layer_num as usize;
        if idx >= inner.num_layer || inner.is_layer_active(idx) {
            return false;
        }
        inner.layer_state[idx] = true;
        inner.update_tri_layer();
        true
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

    pub(crate) fn holds_layer(&self, source: KeyboardEventSource) -> bool {
        self.inner.borrow().held_layers.iter().any(|&(s, _)| s == source)
    }

    pub(crate) fn source_pos_and_hand(
        &self,
        source: KeyboardEventSource,
    ) -> (Option<rmk_types::key_position::KeyPos>, Hand) {
        self.inner.borrow().source_pos_and_hand(source)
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
        let (pos, hand) = inner.source_pos_and_hand(source);
        #[cfg(feature = "host")]
        {
            inner
                .key_groups
                .matches(inner.auto_mouse_deactivate_except[idx], Some(action), pos, hand)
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
        let inner = self.inner.borrow();
        let cfg = inner.behavior.auto_mouse_layer.get(idx)?;
        let deactivate_except = inner.key_groups.read(inner.auto_mouse_deactivate_except[idx]);
        Some(crate::config::behavior::AutoMouseLayer::from_config(
            cfg,
            deactivate_except,
        ))
    }

    #[cfg(feature = "host")]
    pub(crate) fn set_auto_mouse_layer(&self, idx: usize, entry: &crate::config::behavior::AutoMouseLayer) -> bool {
        let mut inner = self.inner.borrow_mut();
        let inner = &mut *inner;
        let Some(slot) = inner.behavior.auto_mouse_layer.get_mut(idx) else {
            return false;
        };
        if !inner
            .key_groups
            .update(&mut inner.auto_mouse_deactivate_except[idx], &entry.deactivate_except)
        {
            return false;
        }
        let old_layer = slot.target_layer;
        entry.update(slot);
        // The auto-mouse task releases the configured `target_layer`, so it would never release the old one.
        // Deactivating it publishes the `LayerChangeEvent` that clears the task's hold.
        if old_layer != entry.target_layer && inner.layer_state.get(old_layer as usize) == Some(&true) {
            inner.layer_state[old_layer as usize] = false;
            inner.update_tri_layer();
        }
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

    pub(crate) fn hand_at(&self, row: usize, col: usize) -> Hand {
        let inner = self.inner.borrow();
        let idx = inner.cache_index(row, col);
        if idx < inner.hand.len() {
            inner.hand[idx]
        } else {
            Hand::Unknown
        }
    }

    pub(crate) fn combo_timeout(&self) -> Duration {
        self.inner.borrow().behavior.combo.timeout
    }

    pub(crate) fn combo_prior_idle_time(&self) -> Option<Duration> {
        self.inner.borrow().behavior.combo.prior_idle_time
    }

    pub(crate) fn sticky_profile(&self, profile: u8) -> StickyProfile {
        let inner = self.inner.borrow();
        let sk = &inner.behavior.sticky_key;
        *sk.profiles.get(profile as usize).unwrap_or(&sk.default_profile)
    }

    pub(crate) fn matches_sticky_ignore(&self, profile: u8, action: Action, pos: Option<KeyPos>, hand: Hand) -> bool {
        let inner = self.inner.borrow();
        #[cfg(feature = "host")]
        {
            let handle = inner
                .sticky_profile_ignores
                .get(profile as usize)
                .copied()
                .unwrap_or(*inner.sticky_default_ignore);
            inner.key_groups.matches(handle, Some(action), pos, hand)
        }
        #[cfg(not(feature = "host"))]
        {
            let sk = &inner.behavior.sticky_key;
            let cfg = sk.profiles.get(profile as usize).unwrap_or(&sk.default_profile);
            cfg.ignore.is_some_and(|g| g.matches(Some(action), pos, hand))
        }
    }

    #[cfg(all(feature = "storage", feature = "host"))]
    pub(crate) fn sticky_default_stored(&self) -> bool {
        *self.inner.borrow().sticky_default_stored
    }

    #[cfg(feature = "host")]
    pub(crate) fn get_sticky_profile(&self, idx: u8) -> Option<StickyProfile> {
        let inner = self.inner.borrow();
        let (cfg, handle) = if idx == STICKY_PROFILE_DEFAULT {
            (&inner.behavior.sticky_key.default_profile, *inner.sticky_default_ignore)
        } else {
            let idx = idx as usize;
            (
                inner.behavior.sticky_key.profiles.get(idx)?,
                inner.sticky_profile_ignores[idx],
            )
        };
        Some(cfg.to_sticky_profile(inner.key_groups.read(handle)))
    }

    #[cfg(feature = "host")]
    pub(crate) fn set_sticky_profile(&self, idx: u8, profile: &StickyProfile) -> bool {
        if !profile.release_on.is_valid() {
            return false;
        }
        let mut inner = self.inner.borrow_mut();
        let inner = &mut *inner;
        let (slot, handle, is_default) = if idx == STICKY_PROFILE_DEFAULT {
            (
                &mut inner.behavior.sticky_key.default_profile,
                &mut *inner.sticky_default_ignore,
                true,
            )
        } else {
            let idx = idx as usize;
            let Some(slot) = inner.behavior.sticky_key.profiles.get_mut(idx) else {
                return false;
            };
            (slot, &mut inner.sticky_profile_ignores[idx], false)
        };
        if !inner.key_groups.update(handle, &profile.ignore) {
            return false;
        }
        slot.update_from(profile);
        #[cfg(feature = "storage")]
        if is_default {
            *inner.sticky_default_stored = true;
        }
        #[cfg(not(feature = "storage"))]
        let _ = is_default;
        true
    }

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
        Ref::filter_map(self.inner.borrow(), |inner| inner.behavior.morse.morses.get(idx)).ok()
    }

    pub(crate) fn with_morse_mut<R>(&self, idx: usize, f: impl FnOnce(&mut Morse) -> R) -> Option<R> {
        self.inner.borrow_mut().behavior.morse.morses.get_mut(idx).map(f)
    }

    pub(crate) fn with_forks<R>(&self, f: impl FnOnce(&[Fork]) -> R) -> R {
        let inner = self.inner.borrow();
        f(&inner.behavior.fork.forks)
    }

    pub(crate) fn with_forks_mut<R>(&self, f: impl FnOnce(&mut [Fork]) -> R) -> R {
        let mut inner = self.inner.borrow_mut();
        f(&mut inner.behavior.fork.forks)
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

    #[cfg(feature = "host_lock")]
    pub(crate) fn update_matrix_state(&self, event: &KeyboardEvent) {
        self.inner.borrow_mut().matrix_state.update(event);
    }

    #[cfg(feature = "host_lock")]
    pub(crate) fn read_matrix_state(&self, target: &mut [u8]) {
        self.inner.borrow().matrix_state.read_all(target);
    }

    #[cfg(feature = "host_lock")]
    pub(crate) fn read_matrix_key(&self, row: u8, col: u8) -> bool {
        self.inner.borrow().matrix_state.read(row, col)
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

        assert!(keymap.activate_layer_if_inactive(2));
        assert!(keymap.is_layer_active(2));
        assert!(!keymap.is_layer_active(1));
        assert!(!keymap.is_layer_active(3));
        assert!(!keymap.activate_layer_if_inactive(2));

        keymap.deactivate_layer_if_active(2);
        assert!(!keymap.is_layer_active(2));
        keymap.deactivate_layer_if_active(2);
        assert!(!keymap.is_layer_active(2));

        // Mirrors the auto-mouse Either3::Third guard.
        assert!(keymap.activate_layer_if_inactive(2));
        let self_activated = true;
        assert!(!(self_activated && !keymap.is_layer_active(2)));
        keymap.deactivate_layer_if_active(2);
        assert!(self_activated && !keymap.is_layer_active(2));
    }

    #[cfg(feature = "host")]
    #[test]
    fn set_auto_mouse_layer_updates_options_and_releases_old_layer() {
        use embassy_time::Duration;
        use rmk_types::key_group::KeyGroup;

        use crate::config::behavior::AutoMouseLayer;
        use crate::config::{AutoMouseLayerConfig, BehaviorConfig, PositionalConfig};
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

        // Moving the entry to another layer while its layer is on turns the old layer off.
        assert!(keymap.activate_layer_if_inactive(1));
        let moved = AutoMouseLayer {
            target_layer: 2,
            deactivate_except: KeyGroup::mouse().clone(),
            ..flagged
        };
        assert!(keymap.set_auto_mouse_layer(0, &moved));
        assert!(!keymap.is_layer_active(1));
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

    #[cfg(feature = "host")]
    #[test]
    fn set_sticky_profile_updates_ignore_and_rejects_invalid_inputs() {
        use rmk_types::action::Action;
        use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
        use rmk_types::key_position::{Hand, KeyPos};
        use rmk_types::keycode::{HidKeyCode, KeyCode};
        use rmk_types::sticky::{STICKY_PROFILE_DEFAULT, StickyNextKeyRelease, StickyProfile, StickyReleaseConditions};

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};

        let mut data = KeymapData::<2, 2, 1>::new([[[k!(A), k!(B)], [k!(C), k!(D)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<2, 2>::default();
        let keymap = crate::test_support::test_block_on(KeyMap::new(&mut data, &mut behavior, &positional));

        let updated = StickyProfile {
            release_on: StickyReleaseConditions::new()
                .with_next_key(StickyNextKeyRelease::BeforePress)
                .with_layer_exit(true),
            ignore: KeyGroup::from_array(
                BuiltinKeyGroup::MODIFIER,
                [
                    KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Tab))),
                    KeyGroupItem::Pos(KeyPos { row: 1, col: 1 }),
                ],
            ),
            wait_timeout_ms: 420,
            hold_timeout_ms: 120,
        };
        assert!(keymap.set_sticky_profile(STICKY_PROFILE_DEFAULT, &updated));
        assert_eq!(keymap.get_sticky_profile(STICKY_PROFILE_DEFAULT), Some(updated.clone()));
        assert!(keymap.matches_sticky_ignore(
            STICKY_PROFILE_DEFAULT,
            Action::Key(KeyCode::Hid(HidKeyCode::Tab)),
            None,
            Hand::Unknown,
        ));
        assert!(keymap.matches_sticky_ignore(
            STICKY_PROFILE_DEFAULT,
            Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)),
            None,
            Hand::Unknown,
        ));
        assert!(keymap.matches_sticky_ignore(
            STICKY_PROFILE_DEFAULT,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            Some(KeyPos { row: 1, col: 1 }),
            Hand::Unknown,
        ));
        assert!(!keymap.matches_sticky_ignore(
            STICKY_PROFILE_DEFAULT,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            Some(KeyPos { row: 0, col: 0 }),
            Hand::Unknown,
        ));

        // Named profile slot 0 is independent from default_profile.
        assert!(keymap.set_sticky_profile(0, &updated));
        assert_eq!(keymap.get_sticky_profile(0), Some(updated.clone()));
        assert!(keymap.set_sticky_profile(STICKY_PROFILE_DEFAULT, &StickyProfile::default()));
        assert!(!keymap.matches_sticky_ignore(
            STICKY_PROFILE_DEFAULT,
            Action::Key(KeyCode::Hid(HidKeyCode::Tab)),
            None,
            Hand::Unknown,
        ));
        assert!(keymap.matches_sticky_ignore(0, Action::Key(KeyCode::Hid(HidKeyCode::Tab)), None, Hand::Unknown,));

        // Reserved bits are rejected without modifying the slot.
        let mut reserved = updated.clone();
        reserved.release_on = StickyReleaseConditions::from_bits(0x40);
        assert!(!keymap.set_sticky_profile(0, &reserved));
        assert_eq!(keymap.get_sticky_profile(0), Some(updated));

        // Out-of-range named slot (below STICKY_PROFILE_DEFAULT) is rejected.
        let out_of_range = crate::MAX_STICKY_PROFILES as u8;
        assert_eq!(keymap.get_sticky_profile(out_of_range), None);
        assert!(!keymap.set_sticky_profile(out_of_range, &StickyProfile::default()));
    }
}
