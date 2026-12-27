//! Names of files on servers, in a way that Windows can live with.
//!
//! Servers allow names that Windows does not, and names that only differ in upper and lower case, which are
//! the same to Windows. Whatever is not possible is replaced by a character from a range that nobody uses.
//! Others who had the same problem do so in the same way, such as Windows itself for Linux.

use std::collections::{BTreeSet, HashMap};

/// Stands for a byte, which is added to this.
const REPLACED: u16 = 0xf000;
/// Longer ones are not possible.
const LONGEST: usize = 255;

#[derive(Default)]
pub struct Names {
    /// What the server calls it, by what it is called here, without regard to case.
    by_shown: HashMap<Vec<u16>, Vec<u8>>,
    shown: HashMap<Vec<u8>, Vec<u16>>,
}

impl Names {
    pub fn new(names: &BTreeSet<Vec<u8>>) -> Self {
        let mut result = Self::default();
        for name in names {
            // The first one is shown as it is. The others need a name that nobody else has.
            let mut replaced = 0;
            let free = loop {
                let Some(shown) = shown(name, replaced) else { break None };
                let folded = fold(&shown);
                if !result.by_shown.contains_key(&folded) {
                    break Some((shown, folded));
                }
                if replaced >= name.len() {
                    break None;
                }
                replaced += 1;
            };
            if let Some((shown, folded)) = free {
                result.by_shown.insert(folded, name.clone());
                result.shown.insert(name.clone(), shown);
            }
        }
        result
    }

    /// What the server calls it.
    pub fn find(&self, shown: &[u16]) -> Option<&Vec<u8>> {
        self.by_shown.get(&fold(shown))
    }

    /// What it is called here. `None` if there is no way to show it.
    pub fn shown(&self, name: &[u8]) -> Option<&Vec<u16>> {
        self.shown.get(name)
    }
}

/// What to call something here. `replaced` is how many characters at the beginning are replaced in any case.
pub fn shown(name: &[u8], replaced: usize) -> Option<Vec<u16>> {
    let mut shown = Vec::with_capacity(name.len());
    let replace = |shown: &mut Vec<u16>, bytes: &[u8]| {
        shown.extend(bytes.iter().map(|byte| REPLACED | u16::from(*byte)));
    };
    let is_reserved = is_reserved(name);
    let mut count = 0;
    for chunk in name.utf8_chunks() {
        for letter in chunk.valid().chars() {
            let is_first = count == 0;
            count += 1;
            let mut buffer = [0; 4];
            let bytes = letter.encode_utf8(&mut buffer).as_bytes();
            match letter {
                _ if count <= replaced || is_first && is_reserved => replace(&mut shown, bytes),
                '\0'..='\x1f' | '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|' => {
                    replace(&mut shown, bytes)
                }
                // It would be taken for something else.
                '\u{f000}'..='\u{f0ff}' => replace(&mut shown, bytes),
                _ => shown.extend_from_slice(letter.encode_utf16(&mut [0; 2])),
            }
        }
        replace(&mut shown, chunk.invalid());
    }
    // Windows leaves these out.
    if let Some(last) = shown.last_mut()
        && (*last == u16::from(b'.') || *last == u16::from(b' '))
    {
        *last |= REPLACED;
    }
    (!shown.is_empty() && shown.len() <= LONGEST).then_some(shown)
}

/// What the server should call something that is created here. `None` if that is not possible.
pub fn on_server(shown: &[u16]) -> Option<Vec<u8>> {
    let mut name = Vec::with_capacity(shown.len());
    for letter in char::decode_utf16(shown.iter().copied()) {
        match letter.ok()? {
            letter @ '\u{f000}'..='\u{f0ff}' => name.push((u32::from(letter) & 0xff) as u8),
            letter => name.extend_from_slice(letter.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    let is_possible = !name.is_empty() && !name.contains(&0) && !name.contains(&b'/');
    is_possible.then_some(name)
}

/// Devices, which can be reached from every folder.
fn is_reserved(name: &[u8]) -> bool {
    let stem = name.split(|byte| *byte == b'.').next().unwrap_or_default();
    let Ok(stem) = std::str::from_utf8(stem) else { return false };
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    let is_numbered = |rest: &str| {
        let mut letters = rest.chars();
        letters.next().is_some_and(|letter| matches!(letter, '0'..='9' | '¹' | '²' | '³'))
            && letters.next().is_none()
    };
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => ["COM", "LPT"].iter().any(|port| stem.strip_prefix(port).is_some_and(is_numbered)),
    }
}

/// The same for all names that are the same to Windows.
pub fn fold(name: &[u16]) -> Vec<u16> {
    name.iter().map(|letter| super::winfsp::upper(*letter)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&[u8]]) -> Names {
        Names::new(&names.iter().map(|name| name.to_vec()).collect())
    }

    fn utf16(name: &str) -> Vec<u16> {
        name.encode_utf16().collect()
    }

    #[test]
    fn every_name_can_be_shown_and_is_found_again() {
        for (name, expected) in [
            (&b"a.txt"[..], "a.txt"),
            ("Übung 😀".as_bytes(), "Übung 😀"),
            (b"12:30?", "12\u{f03a}30\u{f03f}"),
            (b"a\\b", "a\u{f05c}b"),
            (b"etc.", "etc\u{f02e}"),
            (b"a. ", "a.\u{f020}"),
            (b"caf\xe9", "caf\u{f0e9}"),
            (b"nul", "\u{f06e}ul"),
            (b"Com1.txt", "\u{f043}om1.txt"),
            ("lpt²".as_bytes(), "\u{f06c}pt²"),
            (b"com10", "com10"),
            (b"console", "console"),
            // Somebody was here before.
            ("\u{f03a}".as_bytes(), "\u{f0ef}\u{f080}\u{f0ba}"),
        ] {
            let names = names(&[name]);
            let shown = names.shown(name).unwrap();
            assert_eq!(String::from_utf16(shown).unwrap(), expected);
            assert_eq!(on_server(shown).unwrap(), name);
            assert_eq!(names.find(shown).unwrap(), name);
        }
    }

    #[test]
    fn case_only_matters_if_there_is_more_than_one() {
        let names = names(&[b"README", b"ReadMe", b"Readme", "Ä".as_bytes(), "ä".as_bytes()]);
        let shown = |name: &str| String::from_utf16(names.shown(name.as_bytes()).unwrap()).unwrap();
        assert_eq!(shown("README"), "README");
        assert_eq!(shown("ReadMe"), "\u{f052}eadMe");
        assert_eq!(shown("Readme"), "\u{f052}\u{f065}adme");
        assert_eq!(names.find(&utf16("readme")).unwrap(), b"README");
        assert_eq!(names.find(&utf16("\u{f052}EADME")).unwrap(), b"ReadMe");
        assert_eq!(names.find(&utf16("ä")).unwrap(), "Ä".as_bytes());
        assert_eq!(on_server(&utf16(&shown("ä"))).unwrap(), "ä".as_bytes());
        assert!(names.find(&utf16("read")).is_none());
    }

    #[test]
    fn some_things_are_not_possible() {
        assert_eq!(on_server(&[0xd800]), None);
        assert_eq!(on_server(&utf16("a\u{f02f}b")), None);
        assert_eq!(on_server(&[]), None);
        assert!(names(&[&[b'a'; 300]]).shown(&[b'a'; 300]).is_none());
    }
}
