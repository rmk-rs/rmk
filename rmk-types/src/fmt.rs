//! Formatting helpers shared across the RMK crates.

/// Implements `core::fmt::Debug` and (under `feature = "defmt"`) `defmt::Format`
/// for `$ty`, rendering as a list whose entries come from iterating `$iter`.
///
/// `$iter` is evaluated in a scope where `$self` is bound to `&self`. Items
/// must implement `Debug` and, when `defmt` is enabled, `defmt::Format`.
///
/// One invocation keeps the log and defmt renderings from drifting apart.
#[macro_export]
macro_rules! impl_debug_list {
    ($ty:ty, |$self:ident| $iter:expr $(,)?) => {
        impl ::core::fmt::Debug for $ty {
            fn fmt(&$self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                f.debug_list().entries($iter).finish()
            }
        }
        #[cfg(feature = "defmt")]
        impl ::defmt::Format for $ty {
            fn format(&$self, f: ::defmt::Formatter) {
                ::defmt::write!(f, "[");
                let mut first = true;
                for v in $iter {
                    if first {
                        first = false;
                    } else {
                        ::defmt::write!(f, ", ");
                    }
                    ::defmt::write!(f, "{}", v);
                }
                ::defmt::write!(f, "]");
            }
        }
    };
}

/// Bridges a `#[bitfield(u8)]` or `#[bitfield(u16)]` type to a non-bitfield TypeScript object:
/// Serialize / Deserialize (a named-bool object for human-readable formats, the packed integer on
/// the wire), the `.d.ts` decl, and the self-describing wasm ABI — all from one field table.
#[macro_export]
macro_rules! bitfield_named_serde {
    ($bitfield:ident, $typescript_type:literal, { $( $field:ident = $setter:ident ),+ $(,)? }) => {
        $crate::bitfield_named_serde!($bitfield, u8, serialize_u8, $typescript_type, { $( $field = $setter ),+ });
    };
    ($bitfield:ident, $repr:ty, $ser_fn:ident, $typescript_type:literal, { $( $field:ident = $setter:ident ),+ $(,)? }) => {
        impl serde::Serialize for $bitfield {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> ::core::result::Result<S::Ok, S::Error> {
                if serializer.is_human_readable() {
                    #[derive(serde::Serialize)]
                    struct Repr { $($field: bool,)+ }
                    serde::Serialize::serialize(&Repr { $($field: self.$field(),)+ }, serializer)
                } else {
                    serializer.$ser_fn(self.into_bits())
                }
            }
        }

        impl<'de> serde::Deserialize<'de> for $bitfield {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> ::core::result::Result<Self, D::Error> {
                if deserializer.is_human_readable() {
                    // A flag left out is a flag that is off: the only reading a
                    // bitfield has for an absent bool. Lets a caller name the
                    // flags it sets instead of all of them.
                    #[derive(serde::Deserialize)]
                    #[serde(default)]
                    struct Repr { $($field: bool,)+ }

                    impl ::core::default::Default for Repr {
                        fn default() -> Self { Self { $($field: false,)+ } }
                    }
                    let r = <Repr as serde::Deserialize>::deserialize(deserializer)?;
                    ::core::result::Result::Ok(Self::new() $(.$setter(r.$field))+)
                } else {
                    ::core::result::Result::Ok(Self::from_bits(<$repr as serde::Deserialize>::deserialize(deserializer)?))
                }
            }
        }

        // Static `.d.ts` shape, built from the same field table.
        #[cfg(feature = "wasm")]
        const _: () = {
            #[::wasm_bindgen::prelude::wasm_bindgen(typescript_custom_section)]
            const TS_APPEND_CONTENT: &'static str = concat!(
                "export type ", stringify!($bitfield), " = {",
                $( " ", stringify!($field), ": boolean;", )+
                " };"
            );
        };

        // Self-describing wasm ABI, marshaled via the human-readable `Serialize` object.
        $crate::wasm_object_abi!($bitfield, $typescript_type);
    };
}

/// Gives a type the wasm ABI to be returned to JS as an object, keeping its own name
/// in the generated `.d.ts` — so a `#[wasm_bindgen]` fn returning it needs no
/// `unchecked_return_type`.
///
/// The value is converted with `serde_wasm_bindgen`, so the type must impl
/// `Serialize`/`Deserialize` (whose human-readable form is that object) and declare
/// its TS shape with a `typescript_custom_section` (`export type <Type> = …`).
#[macro_export]
macro_rules! wasm_object_abi {
    ($ty:ident, $typescript_type:literal) => {
        #[cfg(feature = "wasm")]
        const _: () = {
            use ::wasm_bindgen::convert::{IntoWasmAbi, OptionIntoWasmAbi};
            use ::wasm_bindgen::describe::WasmDescribe;
            use ::wasm_bindgen::prelude::*;

            #[wasm_bindgen]
            extern "C" {
                #[wasm_bindgen(typescript_type = $typescript_type)]
                type WasmObject;
            }

            impl From<$ty> for JsValue {
                #[inline]
                fn from(value: $ty) -> Self {
                    ::serde_wasm_bindgen::to_value(&value).unwrap_throw()
                }
            }

            impl WasmDescribe for $ty {
                #[inline]
                fn describe() {
                    WasmObject::describe();
                }
            }

            impl IntoWasmAbi for $ty {
                type Abi = <JsValue as IntoWasmAbi>::Abi;
                #[inline]
                fn into_abi(self) -> Self::Abi {
                    JsValue::from(self).into_abi()
                }
            }

            impl OptionIntoWasmAbi for $ty {
                #[inline]
                fn none() -> Self::Abi {
                    <JsValue as OptionIntoWasmAbi>::none()
                }
            }
        };
    };
}
