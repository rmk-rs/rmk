pub(crate) mod combo;
#[cfg(any(feature = "host", test))]
pub(crate) mod key_groups;
pub(crate) mod macros;
#[cfg(all(feature = "storage", feature = "host"))]
mod storage;

use core::cell::RefCell;

use embassy_time::Duration;
use rmk_types::action::{Action, EncoderAction, KeyAction, TouchAction, TouchGesture};
use rmk_types::fork::Fork;
#[cfg(feature = "host")]
use rmk_types::key_group::KeyGroupItem;
use rmk_types::key_position::Hand;
use rmk_types::morse::{Morse, MorseProfile};
use rmk_types::sticky_key::StickyKeyReleaseMode;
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
use crate::config::{BehaviorConfig, MouseKeyConfig, PositionalConfig, StickyKeyHoldDuration};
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

pub(crate) const HOLD_BUFFER_SIZE: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StickyKeyShape {
    PureMod,
    TapKey,
    Layer,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StickyKeyPolicy {
    pub timeout: Duration,
    pub activate_on_keypress: bool,
    pub release_after_hold: StickyKeyHoldDuration,
    pub max_repeat: u16,
    pub release_mode: StickyKeyReleaseMode,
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
    /// Per-layer activation state
    layer_state: &'a mut [bool],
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

    fn set_default_layer(&mut self, layer_num: u8) -> bool {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid default layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return false;
        }
        if self.behavior.default_layer == layer_num {
            return false;
        }
        let before = self.get_activated_layer();
        self.behavior.default_layer = layer_num;
        let after = self.get_activated_layer();
        // With no layer key held, the activated layer follows the default; a
        // held layer masks the change and observers see nothing.
        if before != after {
            publish_event(LayerChangeEvent::new(after));
        }
        true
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
            | KeyboardEventSource::KeyCode(_) => {}
        }
    }

    fn get_action_with_layer_cache(&mut self, event: KeyboardEvent) -> KeyAction {
        if !event.pressed {
            let layer = self.replace_layer_cache(event.source, self.behavior.default_layer);
            return self.get_action_at(event.source, layer as usize);
        }

        for layer_idx in (0..self.num_layer).rev() {
            if self.layer_state[layer_idx] || layer_idx as u8 == self.behavior.default_layer {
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
            if self.layer_state[layer_idx] || layer_idx as u8 == self.behavior.default_layer {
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
            | KeyboardEventSource::KeyCode(_) => None,
        };
        cache.map_or(default_layer, |cache| core::mem::replace(cache, layer))
    }

    fn update_fn_layer_state(&mut self) {
        if self.num_layer > 3 {
            self.layer_state[3] = self.layer_state[1] && self.layer_state[2];
            let layer = self.get_activated_layer();
            publish_event(LayerChangeEvent::new(layer));
        }
    }

    fn update_tri_layer(&mut self) {
        if let Some(ref tri_layer) = self.behavior.tri_layer {
            self.layer_state[tri_layer[2] as usize] =
                self.layer_state[tri_layer[0] as usize] && self.layer_state[tri_layer[1] as usize];
        }
        let layer = self.get_activated_layer();
        publish_event(LayerChangeEvent::new(layer));
    }

    fn activate_layer(&mut self, layer_num: u8) -> bool {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return false;
        }
        let changed = !self.layer_state[layer_num as usize];
        self.layer_state[layer_num as usize] = true;
        self.update_tri_layer();
        changed
    }

    fn deactivate_layer(&mut self, layer_num: u8) -> bool {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return false;
        }
        let changed = self.layer_state[layer_num as usize];
        self.layer_state[layer_num as usize] = false;
        self.update_tri_layer();
        changed
    }

    fn toggle_layer(&mut self, layer_num: u8) -> Option<bool> {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return None;
        }
        self.layer_state[layer_num as usize] = !self.layer_state[layer_num as usize];
        let active = self.layer_state[layer_num as usize];
        self.update_tri_layer();
        Some(active)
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
        let (key_groups, auto_mouse_deactivate_except) = {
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
            (pool, &mut data.auto_mouse_deactivate_except)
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
        self.inner.borrow_mut().get_action_with_layer_cache(event).canonical()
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

    pub(crate) fn activate_layer(&self, layer_num: u8) -> bool {
        self.inner.borrow_mut().activate_layer(layer_num)
    }

    pub(crate) fn deactivate_layer(&self, layer_num: u8) -> bool {
        self.inner.borrow_mut().deactivate_layer(layer_num)
    }

    pub(crate) fn toggle_layer(&self, layer_num: u8) -> Option<bool> {
        self.inner.borrow_mut().toggle_layer(layer_num)
    }

    /// Activate `layer_num` only if it is currently inactive.
    ///
    /// Returns `true` if this call performed the activation, `false` if the
    /// layer was already active (or the index is out of range). Folds the
    /// "check then activate" sequence into a single borrow so callers can't
    /// accidentally race against other layer mutations.
    pub(crate) fn activate_layer_if_inactive(&self, layer_num: u8) -> bool {
        let mut inner = self.inner.borrow_mut();
        let idx = layer_num as usize;
        if idx >= inner.num_layer || inner.layer_state[idx] {
            return false;
        }
        inner.layer_state[idx] = true;
        inner.update_tri_layer();
        true
    }

    /// Symmetric counterpart to [`Self::activate_layer_if_inactive`]: only
    /// deactivates when the layer is currently active. Skips the
    /// `update_tri_layer` call (which would publish a `LayerChangeEvent`) when
    /// the layer is already inactive, avoiding a redundant event publish.
    pub(crate) fn deactivate_layer_if_active(&self, layer_num: u8) -> bool {
        let mut inner = self.inner.borrow_mut();
        let idx = layer_num as usize;
        if idx >= inner.num_layer || !inner.layer_state[idx] {
            return false;
        }
        inner.layer_state[idx] = false;
        inner.update_tri_layer();
        true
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
        let (pos, hand) = match source {
            KeyboardEventSource::Key(p) => {
                let i = inner.cache_index(p.row as usize, p.col as usize);
                let hand = inner.hand.get(i).copied().unwrap_or(Hand::Unknown);
                (Some(p), hand)
            }
            _ => (None, Hand::Unknown),
        };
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
            inner.deactivate_layer(old_layer);
        }
        true
    }

    /// Whether `layer_num` is set in the layer mask.
    ///
    /// Unlike [`Self::active_layer`] (which returns only the topmost), this
    /// reports each layer individually.
    pub(crate) fn is_layer_active(&self, layer_num: u8) -> bool {
        let inner = self.inner.borrow();
        let idx = layer_num as usize;
        idx < inner.num_layer && inner.layer_state[idx]
    }

    pub(crate) fn num_layer(&self) -> usize {
        self.inner.borrow().num_layer
    }

    pub(crate) fn get_default_layer(&self) -> u8 {
        self.inner.borrow().get_default_layer()
    }

    pub(crate) fn set_default_layer(&self, layer_num: u8) -> bool {
        self.inner.borrow_mut().set_default_layer(layer_num)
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

    pub(crate) fn one_shot_timeout(&self) -> Duration {
        self.inner.borrow().behavior.sticky_key.default_profile.timeout
    }

    pub(crate) fn sticky_key_profile(&self, index: u8, shape: StickyKeyShape) -> StickyKeyPolicy {
        let inner = self.inner.borrow();
        let config = &inner.behavior.sticky_key;
        let uses_default = index as usize >= config.profiles.len();
        let profile = config
            .profiles
            .get(index as usize)
            .copied()
            .unwrap_or(config.default_profile);
        let release_mode = profile.release_mode.unwrap_or_else(|| match shape {
            StickyKeyShape::TapKey => StickyKeyReleaseMode::OTHER_KEY_PRESS,
            StickyKeyShape::PureMod if uses_default && inner.behavior.one_shot_modifiers.quick_release => {
                StickyKeyReleaseMode::OTHER_KEY_PRESS
            }
            StickyKeyShape::PureMod | StickyKeyShape::Layer => StickyKeyReleaseMode::OTHER_KEY_RELEASE,
        });
        StickyKeyPolicy {
            timeout: profile.timeout,
            activate_on_keypress: profile.activate_on_keypress,
            release_after_hold: if shape == StickyKeyShape::TapKey {
                StickyKeyHoldDuration::DISABLED
            } else {
                profile.release_after_hold
            },
            max_repeat: profile.max_repeat,
            release_mode,
        }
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

    pub(crate) fn forks_is_empty(&self) -> bool {
        self.inner.borrow().behavior.fork.forks.is_empty()
    }

    pub(crate) fn morses_len(&self) -> usize {
        self.inner.borrow().behavior.morse.morses.len()
    }

    pub(crate) fn set_combo_timeout(&self, timeout: Duration) {
        self.inner.borrow_mut().behavior.combo.timeout = timeout;
    }

    pub(crate) fn set_one_shot_timeout(&self, timeout: Duration) {
        let mut inner = self.inner.borrow_mut();
        inner.behavior.sticky_key.default_profile.timeout = timeout;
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

    pub(crate) fn get_morse(&self, idx: usize) -> Option<Morse> {
        self.inner.borrow().behavior.morse.morses.get(idx).cloned()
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
    fn rust_sticky_default_profile_overrides_are_used_by_runtime_policy() {
        use embassy_time::Duration;

        use crate::config::{BehaviorConfig, PositionalConfig, StickyKeyProfile};
        use crate::keymap::{KeyMap, KeymapData, StickyKeyShape};

        let mut data = KeymapData::<1, 1, 1>::new([[[k!(A)]]]);
        let mut behavior = BehaviorConfig::default();
        behavior.sticky_key.default_profile = StickyKeyProfile {
            timeout: Duration::from_secs(7),
            activate_on_keypress: true,
            ..Default::default()
        };
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        let policy = keymap.sticky_key_profile(u8::MAX, StickyKeyShape::PureMod);
        assert_eq!(policy.timeout, Duration::from_secs(7));
        assert!(policy.activate_on_keypress);
    }

    #[test]
    fn keyup_hold_release_applies_to_modifiers_and_layers_only() {
        use embassy_time::Duration;

        use crate::config::{BehaviorConfig, PositionalConfig, StickyKeyHoldDuration};
        use crate::keymap::{KeyMap, KeymapData, StickyKeyShape};

        let mut data = KeymapData::<1, 1, 1>::new([[[k!(A)]]]);
        let mut behavior = BehaviorConfig::default();
        behavior.sticky_key.default_profile.release_after_hold =
            StickyKeyHoldDuration::from_duration(Duration::from_millis(300));
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        assert_eq!(
            keymap
                .sticky_key_profile(u8::MAX, StickyKeyShape::PureMod)
                .release_after_hold,
            StickyKeyHoldDuration::from_duration(Duration::from_millis(300))
        );
        assert_eq!(
            keymap
                .sticky_key_profile(u8::MAX, StickyKeyShape::Layer)
                .release_after_hold,
            StickyKeyHoldDuration::from_duration(Duration::from_millis(300))
        );
        assert_eq!(
            keymap
                .sticky_key_profile(u8::MAX, StickyKeyShape::TapKey)
                .release_after_hold,
            StickyKeyHoldDuration::DISABLED
        );
    }

    #[test]
    fn keyup_hold_release_runtime_storage_is_compact() {
        use core::mem::size_of;

        use embassy_time::Duration;
        use rmk_types::sticky_key::StickyKeyReleaseMode;

        use crate::config::StickyKeyHoldDuration;
        use crate::keymap::StickyKeyPolicy;

        type OptionBasedPolicy = (Duration, bool, Option<Duration>, u16, StickyKeyReleaseMode);

        assert_eq!(size_of::<StickyKeyHoldDuration>(), size_of::<Duration>());
        assert!(size_of::<StickyKeyPolicy>() < size_of::<OptionBasedPolicy>());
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
}
