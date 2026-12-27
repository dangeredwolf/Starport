//! What Starport says, in the language of the user.
//!
//! The English text is in the code, and is also what translations are found by:
//!
//! ```
//! use starport_text::{plural, text};
//!
//! let (host, count) = ("example.com", 3);
//! assert_eq!(text!("cannot connect to {host}"), "cannot connect to example.com");
//! assert_eq!(plural!(count, "{count} file", "{count} files"), "3 files");
//! ```
//!
//! Translations are in `po`, in the format of GNU gettext, which most tools for translators know. This
//! is for everything in Rust, and for the Windows app, which gets here through `starport-ffi`. The
//! apps for Apple's systems and Android have theirs where these systems want them.
//!
//! Until [`set_languages`] is called, everything is in English.

// So that the macros also work in here.
extern crate self as starport_text;

mod catalog;

use std::{
    fmt::{Display, Write},
    sync::{OnceLock, PoisonError, RwLock},
};

pub use starport_text_macros::{plural, text, text_later};

use catalog::Catalog;

/// The names of the files in `po`, and what is in them.
static LANGUAGES: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/languages.rs"));

/// Of what is not in English.
static CURRENT: RwLock<Option<&'static Language>> = RwLock::new(None);

enum Language {
    Translated(&'static str, Catalog),
    Pseudo,
}

/// Decides on the first of these that there is a translation for, such as `de`, `pt-BR` or
/// `zh_TW.UTF-8`. Returns which one it is, or `en`.
///
/// `en-XA` is English with accents, like on Android. It shows what cannot be translated yet.
pub fn set_languages(wanted: &[impl AsRef<str>]) -> &'static str {
    let names: Vec<_> = LANGUAGES.iter().map(|(name, _)| *name).collect();
    let picked = wanted.iter().find_map(|wanted| pick(wanted.as_ref(), &names));
    let language = picked.and_then(language);
    *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = language;
    match language {
        Some(Language::Translated(name, _)) => name,
        Some(Language::Pseudo) => PSEUDO,
        None => "en",
    }
}

/// Decides on what the environment asks for, like other programs on Linux do.
pub fn set_languages_from_environment() -> &'static str {
    let get = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(get).unwrap_or_default();
    if matches!(locale.split('.').next(), Some("" | "C" | "POSIX")) {
        return set_languages(&[""; 0]);
    }
    let list = get("LANGUAGE").unwrap_or_default();
    let mut wanted: Vec<_> = list.split(':').filter(|language| !language.is_empty()).collect();
    wanted.push(&locale);
    set_languages(&wanted)
}

const PSEUDO: &str = "en-XA";

/// Which of the available languages is meant, if any.
fn pick<'a>(wanted: &str, available: &[&'a str]) -> Option<&'a str> {
    let parts = |name: &str| -> Vec<String> {
        let name = name.split(['.', '@']).next().unwrap_or_default().to_lowercase();
        name.split(['-', '_']).map(ToOwned::to_owned).collect()
    };
    let mut wanted = parts(wanted);
    if wanted[0] == "en" {
        return Some(if wanted.last().is_some_and(|last| last == "xa") { PSEUDO } else { "en" });
    }
    // What is written differently in these places has names of its own in some systems.
    if wanted[0] == "zh" {
        let is_traditional =
            ["hant", "tw", "hk", "mo"].iter().any(|t| wanted.iter().any(|w| w == t));
        let is_simplified = wanted.iter().any(|w| w == "hans");
        wanted = parts(if is_traditional && !is_simplified { "zh_TW" } else { "zh_CN" });
    }
    let find = |wanted: &[String]| available.iter().copied().find(|name| parts(name) == wanted);
    let shorter = (1..=wanted.len()).rev().find_map(|length| find(&wanted[..length]));
    if wanted[0] == "zh" {
        return shorter;
    }
    // Brazilian Portuguese is better than English for somebody from Portugal.
    shorter.or_else(|| available.iter().copied().find(|name| parts(name)[0] == wanted[0]))
}

fn language(name: &'static str) -> Option<&'static Language> {
    static LOADED: RwLock<Vec<&'static Language>> = RwLock::new(Vec::new());
    static PSEUDO_LANGUAGE: Language = Language::Pseudo;
    if name == PSEUDO {
        return Some(&PSEUDO_LANGUAGE);
    }
    let &(name, source) = LANGUAGES.iter().find(|(known, _)| *known == name)?;
    let mut loaded = LOADED.write().unwrap_or_else(PoisonError::into_inner);
    let is_it = |language: &&&'static Language| matches!(language, Language::Translated(known, _) if *known == name);
    if let Some(language) = loaded.iter().find(is_it) {
        return Some(language);
    }
    // There are only so many, and texts from them may be in use anywhere.
    let language = &*Box::leak(Box::new(Language::Translated(name, Catalog::parse(source))));
    loaded.push(language);
    Some(language)
}

/// Finds the translation of a text that was in [`text!`] or [`text_later!`], with the placeholders
/// still in it. What is not known stays the way it is.
pub fn localize(text: &str) -> &str {
    let current = *CURRENT.read().unwrap_or_else(PoisonError::into_inner);
    match current {
        Some(Language::Translated(_, catalog)) => catalog.find(text).unwrap_or(text),
        Some(Language::Pseudo) => with_accents(text),
        None => text,
    }
}

/// The same for [`plural!`].
pub fn localize_plural<'a>(one: &'a str, other: &'a str, count: u64) -> &'a str {
    let english = if count == 1 { one } else { other };
    let current = *CURRENT.read().unwrap_or_else(PoisonError::into_inner);
    match current {
        Some(Language::Translated(_, catalog)) => {
            catalog.find_plural(one, count).unwrap_or(english)
        }
        Some(Language::Pseudo) => with_accents(english),
        None => english,
    }
}

/// Puts values where their names are, in braces.
pub fn fill(text: &str, values: &[(&str, &dyn Display)]) -> String {
    let mut filled = String::with_capacity(text.len() + 16 * values.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('{') {
        filled.push_str(before);
        let value = after.split_once('}').and_then(|(name, rest)| {
            values.iter().find(|(known, _)| *known == name).map(|(_, value)| (value, rest))
        });
        match value {
            Some((value, after)) => {
                write!(filled, "{value}").expect("memory is enough");
                rest = after;
            }
            None => {
                filled.push('{');
                rest = after;
            }
        }
    }
    filled + rest
}

/// How numbers are written: what is between thousands, and what is before fractions.
pub fn separators() -> (String, String) {
    // Translators: This is about how numbers are written. Please translate it as 1.234,5 for example,
    // if that is how it is done in your language.
    let example = text!("1,234.5");
    let between = |start, end| {
        let (_, rest) = example.split_once(start)?;
        Some(rest.split_once(end)?.0.to_owned())
    };
    (between('1', '2').unwrap_or_default(), between('4', '5').unwrap_or_else(|| ".".into()))
}

/// Leaks, but each text only once, and only for those who test Starport.
fn with_accents(text: &str) -> &'static str {
    static KNOWN: OnceLock<RwLock<std::collections::HashMap<String, &'static str>>> =
        OnceLock::new();
    let known = KNOWN.get_or_init(RwLock::default);
    let mut known = known.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(done) = known.get(text) {
        return done;
    }
    let mut is_name = false;
    let accented: String = text
        .chars()
        .map(|letter| {
            is_name = letter == '{' || is_name && letter != '}';
            let position = "aceinouyACEINOUY".find(letter).filter(|_| !is_name);
            position.map_or(letter, |at| "áçéíñóúýÁÇÉÍÑÓÚÝ".chars().nth(at).unwrap_or(letter))
        })
        .collect();
    let accented = &*Box::leak(accented.into_boxed_str());
    known.insert(text.to_owned(), accented);
    accented
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_closest_language() {
        let available = ["de", "pt_BR", "zh_CN", "zh_TW"];
        let find = |wanted| pick(wanted, &available);
        assert_eq!(find("de"), Some("de"));
        assert_eq!(find("de_AT.UTF-8"), Some("de"));
        assert_eq!(find("de-CH"), Some("de"));
        assert_eq!(find("pt-br"), Some("pt_BR"));
        assert_eq!(find("pt-PT"), Some("pt_BR"));
        assert_eq!(find("zh-Hans-SG"), Some("zh_CN"));
        assert_eq!(find("zh-Hans-HK"), Some("zh_CN"));
        assert_eq!(find("zh-Hant-HK"), Some("zh_TW"));
        assert_eq!(find("zh"), Some("zh_CN"));
        assert_eq!(pick("zh-Hant", &["zh_CN"]), None);
        assert_eq!(find("en-GB"), Some("en"));
        assert_eq!(find("en-XA"), Some("en-XA"));
        assert_eq!(find("fr"), None);
        assert_eq!(find(""), None);
    }

    #[test]
    fn fills_in_values() {
        let (what, place) = ("{place}", 7);
        assert_eq!(text!("{what} is in {place}"), "{place} is in 7");
        assert_eq!(text!("{what} is in {place}", place = "a".repeat(2)), "{place} is in aa");
        assert_eq!(fill("{b} {a} {c} {", &[("a", &1), ("b", &2)]), "2 1 {c} {");
        assert_eq!(plural!(1, "{place} file", "{place} files"), "7 file");
        assert_eq!(plural!(0, "{place} file", "{place} files"), "7 files");
    }

    #[test]
    fn shows_what_can_be_translated() {
        assert_eq!(with_accents("Copy {name} once"), "Çópý {name} óñçé");
        assert_eq!(separators(), (",".into(), ".".into()));
    }
}
