//! See `starport-text`, which these are a part of.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{
    Error, Expr, Ident, LitStr, Result, Token,
    parse::{Parse, ParseStream},
    parse_macro_input,
};

/// `"{what} is in {place}", what = something()`
struct Text {
    text: LitStr,
    values: Values,
}

/// `count, "{count} file", "{count} files"`
struct Plural {
    count: Expr,
    one: LitStr,
    other: LitStr,
    values: Values,
}

struct Values(Vec<(Ident, Expr)>);

impl Parse for Text {
    fn parse(input: ParseStream) -> Result<Self> {
        Ok(Self { text: input.parse()?, values: input.parse()? })
    }
}

impl Parse for Plural {
    fn parse(input: ParseStream) -> Result<Self> {
        let count = input.parse()?;
        input.parse::<Token![,]>()?;
        let one = input.parse()?;
        input.parse::<Token![,]>()?;
        Ok(Self { count, one, other: input.parse()?, values: input.parse()? })
    }
}

impl Parse for Values {
    fn parse(input: ParseStream) -> Result<Self> {
        let mut values = Vec::new();
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let name = input.parse()?;
            input.parse::<Token![=]>()?;
            values.push((name, input.parse()?));
        }
        Ok(Self(values))
    }
}

impl Values {
    /// What the placeholders of the texts stand for. Those without a value are variables.
    fn fill(self, texts: &[&LitStr]) -> Result<TokenStream> {
        let mut names: Vec<String> = Vec::new();
        for text in texts {
            for name in placeholders(text)? {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        if let Some((unused, _)) =
            self.0.iter().find(|(name, _)| !names.contains(&name.to_string()))
        {
            return Err(Error::new(unused.span(), "the text does not mention this"));
        }
        let values =
            names.iter().map(|name| match self.0.iter().find(|(given, _)| given == name) {
                Some((_, value)) => quote!((#name, &(#value) as &dyn ::core::fmt::Display)),
                None => {
                    let variable = Ident::new(name, texts[0].span());
                    quote!((#name, &#variable as &dyn ::core::fmt::Display))
                }
            });
        Ok(quote!(&[#(#values),*]))
    }
}

/// The names in braces. Everything else about a value is decided before it gets here, as translators should
/// not have to know how Rust formats things.
fn placeholders(text: &LitStr) -> Result<Vec<String>> {
    let value = text.value();
    let mut names = Vec::new();
    let mut rest = value.as_str();
    while let Some(start) = rest.find(['{', '}']) {
        let name = rest[start..].strip_prefix('{').and_then(|rest| rest.split_once('}'));
        let Some((name, after)) = name else {
            return Err(Error::new(text.span(), "braces are only for names"));
        };
        if syn::parse_str::<Ident>(name).is_err() {
            return Err(Error::new(text.span(), format!("“{name}” is not a name")));
        }
        names.push(name.to_owned());
        rest = after;
    }
    Ok(names)
}

fn finish(result: Result<TokenStream>) -> proc_macro::TokenStream {
    result.unwrap_or_else(Error::into_compile_error).into()
}

/// `values` borrows what it is about. That must end here, and not with the statement that this is in,
/// which may be waiting for something.
fn filled(text: TokenStream, values: TokenStream) -> TokenStream {
    quote!({
        let filled = ::starport_text::fill(#text, #values);
        filled
    })
}

/// A text for the user, in their language: `text!("{path} already exists")`.
///
/// Names in braces are variables, or given afterwards: `text!("Open {name}", name = file.name())`.
#[proc_macro]
pub fn text(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let Text { text, values } = parse_macro_input!(input as Text);
    finish(
        values
            .fill(&[&text])
            .map(|values| filled(quote!(::starport_text::localize(#text)), values)),
    )
}

/// A text that depends on a number: `plural!(count, "{count} file", "{count} files")`.
///
/// Languages have up to six forms, and some use the first one for more than 1. So the number has to be
/// in both.
#[proc_macro]
pub fn plural(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let Plural { count, one, other, values } = parse_macro_input!(input as Plural);
    finish(values.fill(&[&one, &other]).map(|values| {
        let text = quote!(::starport_text::localize_plural(#one, #other, (#count) as u64));
        filled(text, values)
    }))
}

/// A text that somebody else passes to `starport_text::localize`, once it is needed.
#[proc_macro]
pub fn text_later(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let text = parse_macro_input!(input as LitStr);
    quote!(#text).into()
}
