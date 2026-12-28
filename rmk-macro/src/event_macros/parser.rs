//! Attribute parsers for event system macros.

use proc_macro2::TokenStream;

use super::utils::AttributeParser;

/// Parse the event type published by an `#[input_device]`.
pub fn parse_publish_type(tokens: impl Into<TokenStream>) -> Result<syn::Path, TokenStream> {
    let parser = AttributeParser::new_validated(tokens, &["publish"])?;

    parser.get_path("publish").ok_or_else(|| {
        syn::Error::new(
            proc_macro2::Span::call_site(),
            "#[input_device] requires `publish` attribute. Use `#[input_device(publish = EventType)]`",
        )
        .to_compile_error()
    })
}
