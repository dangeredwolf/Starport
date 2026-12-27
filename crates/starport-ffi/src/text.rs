//! What is said to the user, in their language.

/// Decides on the first of these languages that the core knows, or English, for everything that it says
/// from now on. They are written like `de` or `pt-BR`. Returns which one it is.
///
/// Apps say what their own texts are in, so that everything is in one language.
#[uniffi::export]
pub fn set_languages(wanted: Vec<String>) -> String {
    starport_text::set_languages(&wanted).to_owned()
}

/// Finds the translation of a text of the Windows app, with its placeholders still in it.
#[cfg(windows)]
#[uniffi::export]
pub fn localize(text: String) -> String {
    starport_text::localize(&text).to_owned()
}

/// The same for one that depends on a number.
#[cfg(windows)]
#[uniffi::export]
pub fn localize_plural(one: String, other: String, count: u64) -> String {
    starport_text::localize_plural(&one, &other, count).to_owned()
}
