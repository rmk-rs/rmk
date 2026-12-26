//! EventSubscriber generation for aggregated event handling.
//!
//! Used by the `#[processor]` macro.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::Path;

use super::naming::{event_type_to_handler_method_name, generate_unique_variant_names};

/// Generate EventSubscriber struct and its implementation.
///
/// This is a unified generator for the `#[processor]` macro.
/// It generates:
/// - A subscriber struct that holds individual event subscribers
/// - `EventSubscriber` impl with `select_biased!` for event aggregation
/// - The corresponding `SubscribableEvent` trait impl
pub fn generate_event_subscriber(
    subscriber_name: &syn::Ident,
    event_types: &[Path],
    variant_names: &[syn::Ident],
    enum_name: &syn::Ident,
    vis: &syn::Visibility,
) -> TokenStream {
    let sub_fields: Vec<_> = (0..event_types.len())
        .map(|i| format_ident!("sub{}", i))
        .collect();

    quote! {
        /// Event subscriber for aggregated events
        #vis struct #subscriber_name {
            #(#sub_fields: <#event_types as ::rmk::event::SubscribableEvent>::Subscriber),*
        }

        impl #subscriber_name {
            /// Create a new event subscriber
            pub fn new() -> Self {
                Self {
                    #(#sub_fields: <#event_types as ::rmk::event::SubscribableEvent>::subscriber()),*
                }
            }
        }

        impl ::rmk::event::EventSubscriber for #subscriber_name {
            type Event = #enum_name;

            async fn next_event(&mut self) -> Self::Event {
                use ::rmk::event::EventSubscriber;
                use ::rmk::futures::FutureExt;

                ::rmk::futures::select_biased! {
                    #(
                        event = self.#sub_fields.next_event().fuse() => #enum_name::#variant_names(event),
                    )*
                }
            }
        }

        impl ::rmk::event::SubscribableEvent for #enum_name {
            type Subscriber = #subscriber_name;

            fn subscriber() -> Self::Subscriber {
                #subscriber_name::new()
            }
        }
    }
}

/// Generate event enum, subscriber, and dispatch body for a subscriber-based macro.
///
/// This is the unified generator used by the `#[processor]` macro.
/// Without subscriptions, uses `Infallible` and emits no subscriber or event enum.
/// For single-event subscriptions, no enum is generated and the event type is used directly.
/// For multiple events, generates an aggregated enum, subscriber struct, and match-based dispatch.
///
/// # Returns
/// `(event_type_tokens, event_enum_def, event_subscriber_impl, dispatch_body)`
pub fn generate_event_enum_and_dispatch(
    struct_name: &syn::Ident,
    vis: &syn::Visibility,
    event_types: &[Path],
) -> (TokenStream, TokenStream, TokenStream, TokenStream) {
    if event_types.is_empty() {
        (
            quote! { ::core::convert::Infallible },
            quote! {},
            quote! {},
            quote! { match event {} },
        )
    } else if event_types.len() == 1 {
        // Single event: use the event type directly, no enum needed
        let event_type = &event_types[0];
        let method_name = event_type_to_handler_method_name(event_type);

        (
            quote! { #event_type },
            quote! {},
            quote! {},
            quote! { self.#method_name(event).await },
        )
    } else {
        // Multiple events: generate aggregated enum
        let enum_name = format_ident!("{}ProcessorEventEnum", struct_name);
        let subscriber_name = format_ident!("{}ProcessorEventSubscriber", struct_name);
        let variant_names = generate_unique_variant_names(event_types);

        let handler_names = event_types.iter().map(event_type_to_handler_method_name);

        let subscriber_impl = generate_event_subscriber(
            &subscriber_name,
            event_types,
            &variant_names,
            &enum_name,
            vis,
        );

        let enum_def = quote! {
            #[derive(Clone)]
            #vis enum #enum_name {
                #(#variant_names(#event_types)),*
            }
        };

        (
            quote! { #enum_name },
            enum_def,
            subscriber_impl,
            quote! {
                match event {
                    #(#enum_name::#variant_names(event) => self.#handler_names(event).await),*
                }
            },
        )
    }
}
