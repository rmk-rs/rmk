//! Initialize behavior config boilerplate of RMK
//!
use std::collections::HashMap;

use quote::{format_ident, quote};
use rmk_config::resolved::Behavior;
use rmk_config::resolved::behavior::{
    AutoMouseLayer, Combos, Forks, KeyGroup, KeyGroupItem, MacroOperation, Macros, Morse,
    MorseActionPair, MorseKey, MorseProfile, StickyKey, StickyOnKeyReleaseMode, StickyProfile,
};

use super::action_parser::{
    ActionProfiles, SetterTable, expand_profile, expand_profile_name, parse_action, parse_key,
    parse_name_list, sorted_keys,
};

fn expand_tri_layer(tri_layer: &Option<[u8; 3]>) -> proc_macro2::TokenStream {
    match tri_layer {
        Some(tri_layer) => {
            let upper = tri_layer[0];
            let lower = tri_layer[1];
            let adjust = tri_layer[2];
            quote! {::core::option::Option::Some([#upper, #lower, #adjust])}
        }
        None => quote! {::core::option::Option::None::<[u8; 3]>},
    }
}

fn expand_one_shot(one_shot_timeout_ms: &Option<u64>) -> proc_macro2::TokenStream {
    let default = quote! {::rmk::config::OneShotConfig::default()};
    match one_shot_timeout_ms {
        Some(millis) => {
            let timeout = quote! {::embassy_time::Duration::from_millis(#millis)};

            quote! {
                ::rmk::config::OneShotConfig {
                    timeout: #timeout,
                }
            }
        }
        None => default,
    }
}

fn expand_sticky_profile(
    profile: &StickyProfile,
    ignore: proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
    let key = match profile.release_on.key {
        StickyOnKeyReleaseMode::None => {
            quote! { ::rmk::types::sticky::StickyOnKeyReleaseMode::None }
        }
        StickyOnKeyReleaseMode::BeforePress => {
            quote! { ::rmk::types::sticky::StickyOnKeyReleaseMode::BeforePress }
        }
        StickyOnKeyReleaseMode::AfterPress => {
            quote! { ::rmk::types::sticky::StickyOnKeyReleaseMode::AfterPress }
        }
        StickyOnKeyReleaseMode::AfterRelease => {
            quote! { ::rmk::types::sticky::StickyOnKeyReleaseMode::AfterRelease }
        }
    };
    let layer_enter = profile.release_on.layer_enter;
    let layer_exit = profile.release_on.layer_exit;
    let wait_timeout_ms = profile.wait_timeout_ms;
    let hold_timeout_ms = profile.hold_timeout_ms;

    quote! {
        ::rmk::config::StickyProfile {
            release_on: ::rmk::types::sticky::StickyReleaseConditions::new()
                .with_key(#key)
                .with_layer_enter(#layer_enter)
                .with_layer_exit(#layer_exit),
            ignore: #ignore,
            wait_timeout_ms: #wait_timeout_ms,
            hold_timeout_ms: #hold_timeout_ms,
        }
    }
}

/// Statements filling `behavior_config.sticky_key` in place.
fn expand_sticky_key(sticky: &StickyKey) -> proc_macro2::TokenStream {
    if *sticky == StickyKey::default() {
        return quote! {};
    }
    let default_stmt = (sticky.default_profile != StickyProfile::default()).then(|| {
        let default_profile = expand_sticky_profile(
            &sticky.default_profile,
            expand_key_group(&sticky.default_profile.ignore),
        );
        quote! { behavior_config.sticky_key.default_profile = #default_profile; }
    });
    let profile_tokens = sticky.profiles.values().map(|profile| {
        let ignore = if profile.ignore == sticky.default_profile.ignore {
            quote! { behavior_config.sticky_key.default_profile.ignore }
        } else {
            expand_key_group(&profile.ignore)
        };
        expand_sticky_profile(profile, ignore)
    });

    quote! {
        #default_stmt
        #( let _ = behavior_config.sticky_key.profiles.push(#profile_tokens); )*
    }
}

/// Parse a morse action slot, treating transparent placeholders (`_`, `Trns`) as `Action::No`.
fn parse_morse_action(action: &str) -> proc_macro2::TokenStream {
    let trimmed = action.trim();
    if !trimmed.is_empty()
        && (trimmed.bytes().all(|b| b == b'_') || trimmed.eq_ignore_ascii_case("trns"))
    {
        quote! { ::rmk::types::action::Action::No }
    } else {
        parse_action(trimmed)
    }
}

fn expand_morse_action_pair(action_pair: &MorseActionPair) -> proc_macro2::TokenStream {
    let mut pattern = 0b1u16;
    for ch in action_pair.pattern.chars() {
        match ch {
            '1' => pattern = pattern << 1 | 1,
            '-' => pattern = pattern << 1 | 1,
            '_' => pattern = pattern << 1 | 1,
            '0' => pattern <<= 1,
            '.' => pattern <<= 1,
            _ => {}
        }
    }
    let action = parse_morse_action(&action_pair.action);
    quote! { (rmk::types::morse::MorsePattern::from_u16(#pattern), #action) }
}

/// Statements filling `behavior_config.morse` in place.
fn expand_morse(morse: &Option<Morse>) -> proc_macro2::TokenStream {
    if let Some(config) = morse {
        let enable_flow_tap = config.enable_flow_tap;
        let prior_idle_time_ms = config.prior_idle_time_ms;
        let default_profile = expand_profile(&config.default_profile);

        let profiles_ref = if config.profiles.is_empty() {
            None
        } else {
            Some(config.profiles.clone())
        };
        let morses = expand_morses(&config.morses, &profiles_ref);

        // Interned morse profile table, in the same sorted-name order used by
        // `morse_profile` when it emits per-key indices. The pushes can't overflow:
        // the profile count is validated against the capacity in `behavior()`.
        let profile_tokens = sorted_keys(&config.profiles).into_iter().map(|name| {
            let profile = config.profiles.get(&name).expect("name from same map");
            expand_profile(profile)
        });

        quote! {
            behavior_config.morse.enable_flow_tap = #enable_flow_tap;
            behavior_config.morse.prior_idle_time = ::embassy_time::Duration::from_millis(#prior_idle_time_ms);
            behavior_config.morse.default_profile = #default_profile;
            #( let _ = behavior_config.morse.profiles.push(#profile_tokens); )*
            #morses
        }
    } else {
        quote! {}
    }
}

/// Statements filling `behavior_config.combo` in place.
fn expand_combos(combos: &Option<Combos>, profiles: &ActionProfiles) -> proc_macro2::TokenStream {
    let Some(combos) = combos else {
        return quote! {};
    };
    let timeout = combos.timeout_ms.map(|millis| {
        quote! { behavior_config.combo.timeout = ::embassy_time::Duration::from_millis(#millis); }
    });
    let prior_idle_time = combos.prior_idle_time_ms.map(|millis| {
        quote! {
            behavior_config.combo.prior_idle_time =
                ::core::option::Option::Some(::embassy_time::Duration::from_millis(#millis));
        }
    });
    let combos_def = combos.combos.iter().map(|combo| {
        let actions = combo
            .actions
            .iter()
            .map(|a| parse_key(a.to_owned(), profiles));
        let output = parse_key(combo.output.to_owned(), profiles);
        let layer = match combo.layer {
            Some(layer) => quote! { ::core::option::Option::Some(#layer) },
            None => quote! { ::core::option::Option::None },
        };
        quote! { ::rmk::keyboard::combo::Combo::new(::rmk::keyboard::combo::ComboConfig::new([#(#actions),*], #output, #layer)) }
    });

    quote! {
        #timeout
        #prior_idle_time
        for (slot, combo) in behavior_config.combo.combos.iter_mut().zip([#(#combos_def),*]) {
            *slot = ::core::option::Option::Some(combo);
        }
    }
}

/// The default macro table, a `&[&[MacroOp]]` in rodata, checked by the same
/// `validate_default_macros` const assert a Rust-defined table uses.
fn expand_macros(macros: &Option<Macros>) -> proc_macro2::TokenStream {
    let Some(macros) = macros else {
        return quote! { &[] };
    };
    let op = |variant: &str, key: &str| {
        let variant = format_ident!("{variant}");
        let action = parse_action(key.trim());
        quote! { ::rmk::types::keyboard_macros::MacroOp::#variant(#action) }
    };
    let macros_def = macros.macros.iter().map(|m| {
        let ops = m.operations.iter().flat_map(|operation| match operation {
            MacroOperation::Tap { keycode } => vec![op("Tap", keycode)],
            MacroOperation::Down { keycode } => vec![op("Press", keycode)],
            MacroOperation::Up { keycode } => vec![op("Release", keycode)],
            MacroOperation::Delay { duration_ms } => {
                let millis = u16::try_from(*duration_ms).unwrap_or_else(|_| {
                    panic!("\n\u{274c} keyboard.toml: macro delay {duration_ms}ms exceeds 65535ms")
                });
                vec![quote! { ::rmk::types::keyboard_macros::MacroOp::Delay(#millis) }]
            }
            MacroOperation::Text { text } => text
                .bytes()
                .map(|c| quote! { ::rmk::types::keyboard_macros::MacroOp::Char(#c) })
                .collect(),
            MacroOperation::PauseForRelease => {
                vec![quote! { ::rmk::types::keyboard_macros::MacroOp::PauseForRelease }]
            }
        });
        quote! { &[#(#ops),*] }
    });
    quote! {
        {
            const MACROS: &[&[::rmk::types::keyboard_macros::MacroOp]] = &[#(#macros_def),*];
            const _: () = ::core::assert!(
                ::rmk::types::keyboard_macros::validate_default_macros(MACROS),
                "keyboard.toml: invalid [behavior.macro]: use at most `max_macros` macros that together fit `macro_space_size` bytes, each with at most one `pause_for_release`; `text` must be ASCII"
            );
            MACROS
        }
    }
}

fn expand_morses(
    morses: &[MorseKey],
    profiles: &Option<HashMap<String, MorseProfile>>,
) -> proc_macro2::TokenStream {
    if morses.is_empty() {
        return quote! {};
    }
    let morses_def = morses.iter().map(|morse| {
        let profile = if let Some(profile_name) = &morse.profile {
            let morse_profile = expand_profile_name(profile_name, profiles);
            quote! { #morse_profile }
        } else {
            quote! { rmk::types::morse::MorseProfile::const_default() }
        };

        if let Some(morse_actions) = &morse.morse_actions {
            if morse.tap.is_some() || morse.hold.is_some() || morse.hold_after_tap.is_some() || morse.double_tap.is_some() || morse.tap_actions.is_some() || morse.hold_actions.is_some() {
                panic!("\n❌ keyboard.toml: `morse_actions` cannot be used together with `tap_actions`, `hold_actions`, `tap`, `hold`, `hold_after_tap`, or `double_tap`.");
            }

            let actions = morse_actions.iter().map(expand_morse_action_pair);

            quote! {
                ::rmk::types::morse::Morse {
                    profile: #profile,
                    actions: ::rmk::heapless::LinearMap::from_iter([#(#actions),*]),
                }
            }

        } else if morse.tap_actions.is_some() || morse.hold_actions.is_some() {
            // Check first
            if morse.tap.is_some() || morse.hold.is_some() || morse.hold_after_tap.is_some() || morse.double_tap.is_some() {
                panic!("\n❌ keyboard.toml: `tap_actions` and `hold_actions` cannot be used together with `tap`, `hold`, `hold_after_tap`, or `double_tap`.");
            }

            let tap_actions_def = match &morse.tap_actions {
                Some(tap_actions) => {
                    let actions = tap_actions.iter().map(|action| parse_morse_action(action));
                    quote! { ::rmk::heapless::Vec::from_iter([#(#actions),*]) }
                }
                None => quote! { ::rmk::heapless::Vec::new() },
            };

            let hold_actions_def = match &morse.hold_actions {
                Some(hold_actions) => {
                    let actions = hold_actions.iter().map(|action| parse_morse_action(action));
                    quote! { ::rmk::heapless::Vec::from_iter([#(#actions),*]) }
                }
                None => quote! { ::rmk::heapless::Vec::new() },
            };

            quote! {
                ::rmk::types::morse::Morse::new_with_actions(
                    #tap_actions_def,
                    #hold_actions_def,
                    #profile,
                )
            }
        } else {
            let tap = parse_morse_action(morse.tap.as_deref().unwrap_or("No"));
            let hold = parse_morse_action(morse.hold.as_deref().unwrap_or("No"));
            let hold_after_tap = parse_morse_action(morse.hold_after_tap.as_deref().unwrap_or("No"));
            let double_tap = parse_morse_action(morse.double_tap.as_deref().unwrap_or("No"));

            quote! {
                ::rmk::types::morse::Morse::new_from_vial(
                    #tap,
                    #hold,
                    #hold_after_tap,
                    #double_tap,
                    #profile,
                )
            }
        }
    });

    quote! { behavior_config.morse.morses.extend([#(#morses_def),*]); }
}

#[derive(PartialEq, Eq, Default)]
struct StateBitsMacro {
    modifiers_left_ctrl: bool,
    modifiers_left_shift: bool,
    modifiers_left_alt: bool,
    modifiers_left_gui: bool,
    modifiers_right_ctrl: bool,
    modifiers_right_shift: bool,
    modifiers_right_alt: bool,
    modifiers_right_gui: bool,

    leds_num_lock: bool,
    leds_caps_lock: bool,
    leds_scroll_lock: bool,
    leds_compose: bool,
    leds_kana: bool,

    mouse_button1: bool,
    mouse_button2: bool,
    mouse_button3: bool,
    mouse_button4: bool,
    mouse_button5: bool,
    mouse_button6: bool,
    mouse_button7: bool,
    mouse_button8: bool,
}

impl StateBitsMacro {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}
// Allows to use `#modifiers` in the quote
impl quote::ToTokens for StateBitsMacro {
    fn to_tokens(&self, tokens: &mut proc_macro2::TokenStream) {
        let left_ctrl = self.modifiers_left_ctrl;
        let left_shift = self.modifiers_left_shift;
        let left_alt = self.modifiers_left_alt;
        let left_gui = self.modifiers_left_gui;
        let right_ctrl = self.modifiers_right_ctrl;
        let right_shift = self.modifiers_right_shift;
        let right_alt = self.modifiers_right_alt;
        let right_gui = self.modifiers_right_gui;

        let num_lock = self.leds_num_lock;
        let caps_lock = self.leds_caps_lock;
        let scroll_lock = self.leds_scroll_lock;
        let compose = self.leds_compose;
        let kana = self.leds_kana;

        let button1 = self.mouse_button1;
        let button2 = self.mouse_button2;
        let button3 = self.mouse_button3;
        let button4 = self.mouse_button4;
        let button5 = self.mouse_button5;
        let button6 = self.mouse_button6;
        let button7 = self.mouse_button7;
        let button8 = self.mouse_button8;

        tokens.extend(quote! {
            ::rmk::types::fork::StateBits::new_from(
                ::rmk::types::modifier::ModifierCombination::new_from_vals(#left_ctrl, #left_shift, #left_alt, #left_gui, #right_ctrl, #right_shift, #right_alt, #right_gui),
                ::rmk::types::led_indicator::LedIndicator::new_from(#num_lock, #caps_lock, #scroll_lock, #compose, #kana),
                ::rmk::types::mouse_button::MouseButtons::new_from(#button1, #button2, #button3, #button4, #button5, #button6, #button7, #button8))
        });
    }
}

/// Get modifier combination, in types of mod1 | mod2 | ...
fn parse_state_combination(states_str: &str) -> StateBitsMacro {
    const STATES: &SetterTable<StateBitsMacro> = &[
        ("LCtrl", |c| c.modifiers_left_ctrl = true),
        ("LShift", |c| c.modifiers_left_shift = true),
        ("LAlt", |c| c.modifiers_left_alt = true),
        ("LGui", |c| c.modifiers_left_gui = true),
        ("RCtrl", |c| c.modifiers_right_ctrl = true),
        ("RShift", |c| c.modifiers_right_shift = true),
        ("RAlt", |c| c.modifiers_right_alt = true),
        ("RGui", |c| c.modifiers_right_gui = true),
        ("NumLock", |c| c.leds_num_lock = true),
        ("CapsLock", |c| c.leds_caps_lock = true),
        ("ScrollLock", |c| c.leds_scroll_lock = true),
        ("Compose", |c| c.leds_compose = true),
        ("Kana", |c| c.leds_kana = true),
        ("MouseBtn1", |c| c.mouse_button1 = true),
        ("MouseBtn2", |c| c.mouse_button2 = true),
        ("MouseBtn3", |c| c.mouse_button3 = true),
        ("MouseBtn4", |c| c.mouse_button4 = true),
        ("MouseBtn5", |c| c.mouse_button5 = true),
        ("MouseBtn6", |c| c.mouse_button6 = true),
        ("MouseBtn7", |c| c.mouse_button7 = true),
        ("MouseBtn8", |c| c.mouse_button8 = true),
    ];

    parse_name_list(states_str, "state", "fork state", STATES, |w| w)
}

/// Statements filling `behavior_config.fork` in place.
fn expand_forks(forks: &Option<Forks>, profiles: &ActionProfiles) -> proc_macro2::TokenStream {
    match forks {
        Some(forks) => {
            let forks_def = forks.forks.iter().map(|fork| {
                let trigger = parse_key(fork.trigger.to_owned(), profiles);
                let negative_output = fork.negative_output.as_ref().map_or(
                    quote! { ::rmk::types::action::KeyAction::Transparent },
                    |k| parse_key(k.to_owned(), profiles),
                );
                let positive_output = parse_key(fork.positive_output.to_owned(), profiles);
                let match_any  = fork.match_any.as_ref().map(|s| parse_state_combination(s)).unwrap_or_default();
                let match_none = fork.match_none.as_ref().map(|s| parse_state_combination(s)).unwrap_or_default();
                let kept = fork.kept_modifiers.as_ref().map(|s| parse_state_combination(s)).unwrap_or_default();
                let bindable = fork.bindable;
                let layers = fork.layers;

                if match_any.is_empty() && match_none.is_empty() {
                    panic!("\n❌ keyboard.toml: fork configuration missing match conditions!");
                }

                quote! {
                    ::rmk::types::fork::Fork {
                        layers: #layers,
                        ..::rmk::types::fork::Fork::new(#trigger, #negative_output, #positive_output, #match_any, #match_none, #kept.modifiers, #bindable)
                    }
                }
            });

            quote! { behavior_config.fork.forks.extend([#(#forks_def),*]); }
        }
        None => quote! {},
    }
}

pub(crate) fn expand_key_group(group: &KeyGroup) -> proc_macro2::TokenStream {
    if group.builtins.is_empty() && group.items.is_empty() {
        return quote! { ::rmk::types::key_group::KeyGroup::empty() };
    }
    if group.items.is_empty() && group.builtins.as_slice() == ["MOUSE"] {
        return quote! { ::rmk::types::key_group::KeyGroup::mouse() };
    }

    let mut builtins = group.builtins.iter().map(|const_name| {
        let ident = format_ident!("{const_name}");
        quote! { ::rmk::types::key_group::BuiltinKeyGroup::#ident }
    });
    let builtin_expr = match builtins.next() {
        Some(first) => builtins.fold(first, |acc, next| quote! { #acc.union(#next) }),
        None => quote! { ::rmk::types::key_group::BuiltinKeyGroup::EMPTY },
    };

    let custom_items = group.items.iter().map(|item| match item {
        KeyGroupItem::Pos { row, col } => quote! {
            ::rmk::types::key_group::KeyGroupItem::Pos(::rmk::types::key_position::KeyPos { row: #row, col: #col })
        },
        KeyGroupItem::Action(action) => {
            let action = parse_action(action);
            quote! {
                ::rmk::types::key_group::KeyGroupItem::Action(#action)
            }
        }
    });

    quote! {
        {
            static GROUP: ::rmk::types::key_group::KeyGroup =
                ::rmk::types::key_group::KeyGroup::from_array(#builtin_expr, [#(#custom_items),*]);
            &GROUP
        }
    }
}

fn expand_auto_mouse_layer(auto_mouse_layer: &[AutoMouseLayer]) -> proc_macro2::TokenStream {
    if auto_mouse_layer.is_empty() {
        return quote! { ::core::default::Default::default() };
    }
    let entries = auto_mouse_layer.iter().map(|cfg| {
        let target_layer = cfg.target_layer;
        let timeout_ms = cfg.timeout_ms;
        let threshold = cfg.threshold;
        let device_id = match cfg.device_id {
            Some(id) => quote! { ::core::option::Option::Some(#id) },
            None => quote! { ::core::option::Option::None },
        };
        let deactivate_on_key = cfg.deactivate_on_key;
        let deactivate_except = expand_key_group(&cfg.deactivate_except);
        let reset_timeout_on_key = cfg.reset_timeout_on_key;
        quote! {
            ::rmk::config::AutoMouseLayerConfig {
                device_id: #device_id,
                target_layer: #target_layer,
                timeout: ::embassy_time::Duration::from_millis(#timeout_ms),
                threshold: #threshold,
                deactivate_on_key: #deactivate_on_key,
                deactivate_except: #deactivate_except,
                reset_timeout_on_key: #reset_timeout_on_key,
            }
        }
    });
    quote! {
        ::rmk::heapless::Vec::from_iter([#(#entries),*])
    }
}

pub(crate) fn expand_behavior_config(behavior: &Behavior) -> proc_macro2::TokenStream {
    let profiles = ActionProfiles::from_behavior(behavior);

    let tri_layer = expand_tri_layer(&behavior.tri_layer);
    let one_shot = expand_one_shot(&behavior.one_shot_timeout_ms);
    let activate_on_keypress = behavior.one_shot_modifiers.activate_on_keypress;
    let quick_release = behavior.one_shot_modifiers.quick_release;
    let sticky_key = expand_sticky_key(&behavior.sticky_key);
    let combos = expand_combos(&behavior.combos, &profiles);
    let macros = expand_macros(&behavior.macros);
    let forks = expand_forks(&behavior.forks, &profiles);
    let morse = expand_morse(&behavior.morse);
    let auto_mouse_layer = expand_auto_mouse_layer(&behavior.auto_mouse_layer);
    let mouse_key = if let Some(cfg) = &behavior.mouse_key {
        let args = [
            ("initial_speed", cfg.initial_speed),
            ("max_speed", cfg.max_speed),
            ("acceleration_time_ms", cfg.acceleration_time_ms),
            ("scroll_speed", cfg.scroll_speed),
        ]
        .map(|(field, value)| match value {
            Some(n) => quote! { #n },
            None => {
                let field = format_ident!("{field}");
                quote! { MouseKeyConfig::DEFAULT.#field() }
            }
        });
        quote! { const {
            use ::rmk::config::MouseKeyConfig;
            MouseKeyConfig::new(#(#args),*)
        } }
    } else {
        quote! { ::rmk::config::MouseKeyConfig::DEFAULT }
    };

    // Filled in place: a struct literal with `..Default::default()` builds the whole
    // config, combo table included, as stack temporaries in the main task's poll frame.
    quote! {
        let mut behavior_config = ::rmk::config::BehaviorConfig::default();
        behavior_config.tri_layer = #tri_layer;
        behavior_config.one_shot = #one_shot;
        behavior_config.one_shot_modifiers = ::rmk::config::OneShotModifiersConfig {
            activate_on_keypress: #activate_on_keypress,
            quick_release: #quick_release,
        };
        #sticky_key
        behavior_config.keyboard_macros = #macros;
        behavior_config.mouse_key = #mouse_key;
        behavior_config.auto_mouse_layer = #auto_mouse_layer;
        #combos
        #forks
        #morse
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_state_combination_sets_bits_for_valid_states() {
        let s = parse_state_combination("LShift|MouseBtn1 |CapsLock");
        assert!(s.modifiers_left_shift);
        assert!(s.mouse_button1);
        assert!(s.leds_caps_lock);
        assert!(!s.modifiers_right_ctrl);
    }

    #[test]
    #[should_panic(expected = "unknown state(s) [NumLok (did you mean NumLock?)]")]
    fn parse_state_combination_rejects_unknown_state() {
        let _ = parse_state_combination("NumLok | LShift");
    }

    #[test]
    #[should_panic(expected = "unknown state(s) [capslock (did you mean CapsLock?)]")]
    fn parse_state_combination_suggests_canonical_casing() {
        let _ = parse_state_combination("capslock | LShift");
    }

    #[test]
    #[should_panic(expected = "empty segment")]
    fn parse_state_combination_rejects_trailing_separator() {
        let _ = parse_state_combination("LShift|");
    }

    #[test]
    #[should_panic(expected = "empty segment")]
    fn parse_state_combination_rejects_doubled_separator() {
        let _ = parse_state_combination("CapsLock || MouseBtn1");
    }

    #[test]
    fn expand_key_group_handles_builtin_action_and_pos() {
        let tokens = expand_key_group(&KeyGroup {
            builtins: vec!["MOUSE", "LEFT_HAND"],
            items: vec![
                KeyGroupItem::Action("MO(2)".into()),
                KeyGroupItem::Pos { row: 3, col: 2 },
            ],
        })
        .to_string();
        assert!(tokens.contains("from_array"), "{tokens}");
        assert!(tokens.contains("BuiltinKeyGroup :: MOUSE"), "{tokens}");
        assert!(tokens.contains("BuiltinKeyGroup :: LEFT_HAND"), "{tokens}");
        assert!(tokens.contains("Action :: LayerOn (2u8)"), "{tokens}");
        assert!(
            tokens.contains("KeyPos { row : 3u8 , col : 2u8 }"),
            "{tokens}"
        );

        let builtin_only = expand_key_group(&KeyGroup {
            builtins: vec!["ALPHA", "NUMBER"],
            items: vec![],
        })
        .to_string();
        assert!(builtin_only.contains("from_array"), "{builtin_only}");
        assert!(
            builtin_only.contains("BuiltinKeyGroup :: ALPHA"),
            "{builtin_only}"
        );
        assert!(
            builtin_only.contains("BuiltinKeyGroup :: NUMBER"),
            "{builtin_only}"
        );

        let empty = expand_key_group(&KeyGroup::default()).to_string();
        assert!(empty.contains("KeyGroup :: empty"), "{empty}");

        let mouse = expand_key_group(&KeyGroup {
            builtins: vec!["MOUSE"],
            items: vec![],
        })
        .to_string();
        assert!(mouse.contains("KeyGroup :: mouse"), "{mouse}");
    }

    #[test]
    fn expand_sticky_key_emits_defaults_reuses_inherited_ignore_and_sorts_profiles() {
        assert!(expand_sticky_key(&StickyKey::default()).is_empty());

        let default_ignore = KeyGroup {
            builtins: vec!["MODIFIER"],
            items: vec![],
        };
        let custom_ignore = KeyGroup {
            builtins: vec![],
            items: vec![KeyGroupItem::Action("Tab".into())],
        };
        let default_profile = StickyProfile {
            ignore: default_ignore.clone(),
            wait_timeout_ms: 1500,
            ..StickyProfile::default()
        };
        let mut profiles = std::collections::BTreeMap::new();
        profiles.insert(
            "z_custom".to_string(),
            StickyProfile {
                ignore: custom_ignore,
                wait_timeout_ms: 500,
                ..StickyProfile::default()
            },
        );
        profiles.insert(
            "a_inherit".to_string(),
            StickyProfile {
                ignore: default_ignore,
                wait_timeout_ms: 300,
                ..StickyProfile::default()
            },
        );

        let tokens = expand_sticky_key(&StickyKey {
            default_profile,
            profiles,
        })
        .to_string();
        assert!(tokens.contains("default_profile ="));
        assert!(tokens.contains("behavior_config . sticky_key . default_profile . ignore"));
        let pos_a = tokens
            .find("wait_timeout_ms : 300u16")
            .expect("a_inherit emitted");
        let pos_z = tokens
            .find("wait_timeout_ms : 500u16")
            .expect("z_custom emitted");
        assert!(
            pos_a < pos_z,
            "profiles must push in sorted key order: {tokens}"
        );
    }

    #[test]
    fn morse_tap_actions_maps_transparent_placeholders_to_no() {
        let morses = vec![MorseKey {
            profile: None,
            tap: None,
            hold: None,
            hold_after_tap: None,
            double_tap: None,
            tap_actions: Some(vec!["_".into(), "F2".into(), "Trns".into()]),
            hold_actions: None,
            morse_actions: None,
        }];
        let tokens = expand_morses(&morses, &None).to_string();
        assert!(tokens.contains("Action :: No"), "{tokens}");
        assert!(tokens.contains("HidKeyCode :: F2"), "{tokens}");
    }

    #[test]
    #[should_panic(expected = "unknown key ''")]
    fn morse_tap_actions_rejects_empty_string() {
        let _ = parse_morse_action("  ");
    }

    #[test]
    #[should_panic(expected = "cannot be used where a single Action is required")]
    fn morse_tap_actions_rejects_sticky_key() {
        let morses = vec![MorseKey {
            profile: None,
            tap: None,
            hold: None,
            hold_after_tap: None,
            double_tap: None,
            tap_actions: Some(vec!["SK(A)".into()]),
            hold_actions: None,
            morse_actions: None,
        }];
        let _ = expand_morses(&morses, &None);
    }
}
