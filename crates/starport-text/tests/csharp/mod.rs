//! Finds what the Windows app says, which is in `Say("…")`, `Say($"…")` or `Say(count, $"…", $"…")`.

use crate::Found;

pub fn find(source: &str) -> Result<Vec<Found>, String> {
    let mut found = Vec::new();
    Reader { source, at: 0, found: &mut found }.code(None)?;
    Ok(found)
}

struct Reader<'a> {
    source: &'a str,
    at: usize,
    found: &'a mut Vec<Found>,
}

impl Reader<'_> {
    fn rest(&self) -> &str {
        &self.source[self.at..]
    }

    fn line(&self) -> usize {
        self.source[..self.at].matches('\n').count() + 1
    }

    fn take(&mut self, start: &str) -> bool {
        let is_there = self.rest().starts_with(start);
        self.at += if is_there { start.len() } else { 0 };
        is_there
    }

    fn letter(&mut self) -> Result<char, String> {
        let letter = self.rest().chars().next().ok_or("ends too early")?;
        self.at += letter.len_utf8();
        Ok(letter)
    }

    fn blank(&mut self) -> Result<(), String> {
        loop {
            if self.take("//") {
                while !self.rest().is_empty() && !self.rest().starts_with('\n') {
                    self.letter()?;
                }
            } else if self.take("/*") {
                while !self.take("*/") {
                    self.letter()?;
                }
            } else if self.rest().starts_with(char::is_whitespace) {
                self.letter()?;
            } else {
                return Ok(());
            }
        }
    }

    /// Goes on until one of the letters in `ends` comes, or until all of it was read. Whatever is in
    /// brackets belongs together.
    fn code(&mut self, ends: Option<&str>) -> Result<(), String> {
        loop {
            self.blank()?;
            let Some(letter) = self.rest().chars().next() else {
                return if ends.is_none() { Ok(()) } else { Err("a bracket is still open".into()) };
            };
            if ends.is_some_and(|ends| ends.contains(letter)) {
                return Ok(());
            }
            if letter == '#' {
                // Directives of the compiler, with words that nobody has to understand.
                while !self.rest().is_empty() && !self.rest().starts_with('\n') {
                    self.letter()?;
                }
            } else if letter == '\'' {
                self.letter()?;
                while self.letter()? != '\'' {
                    if self.source[..self.at].ends_with('\\') {
                        self.letter()?;
                    }
                }
            } else if self.text()?.is_some() {
            } else if letter.is_alphanumeric() || letter == '_' {
                self.word()?;
            } else {
                self.letter()?;
                let end = match letter {
                    '(' => ")",
                    '[' => "]",
                    '{' => "}",
                    _ => continue,
                };
                self.code(Some(end))?;
                self.letter()?;
            }
        }
    }

    fn word(&mut self) -> Result<(), String> {
        let before = self.source[..self.at].chars().next_back();
        let rest = self.rest();
        let end = rest.find(|letter: char| !letter.is_alphanumeric() && letter != '_');
        let end = end.unwrap_or(rest.len());
        let is_call = &rest[..end] == "Say" && rest[end..].starts_with('(') && before != Some('.');
        // Where something else of that name is declared.
        let is_declared = self.source[..self.at].ends_with("void ");
        self.at += end;
        if is_call && !is_declared { self.said() } else { Ok(()) }
    }

    fn said(&mut self) -> Result<(), String> {
        let line = self.line();
        let problem = || format!("line {line} says something that is not a literal");
        self.letter()?;
        let mut arguments = Vec::new();
        // For what is said within the values of this, which comes after it.
        let first = self.found.len();
        loop {
            self.blank()?;
            let mut argument = self.text()?;
            self.blank()?;
            while argument.is_some() && self.take("+") {
                self.blank()?;
                let more = self.text()?.ok_or_else(problem)?;
                argument = argument.map(|text| text + &more);
                self.blank()?;
            }
            if !self.rest().starts_with([',', ')']) {
                argument = None;
                self.code(Some(",)"))?;
            }
            arguments.push(argument);
            if self.letter()? == ')' {
                break;
            }
        }
        let texts = match arguments.as_slice() {
            [Some(text)] => vec![text.clone()],
            [None, Some(one), Some(other)] => vec![one.clone(), other.clone()],
            _ => return Err(problem()),
        };
        for text in &texts {
            check_names(text).map_err(|problem| format!("line {line} {problem}"))?;
        }
        self.found.insert(first, Found { texts, line });
        Ok(())
    }

    /// A literal, if there is one here. Values in it are replaced by their names.
    fn text(&mut self) -> Result<Option<String>, String> {
        let is_raw = |rest: &str| rest.trim_start_matches(['$', '@']).starts_with("\"\"\"");
        if self.rest().starts_with(['$', '@', '"']) && is_raw(self.rest()) {
            while !self.take("\"\"\"") {
                self.letter()?;
            }
            while !self.take("\"\"\"") {
                self.letter()?;
            }
            return Ok(Some(String::new()));
        }
        let (is_filled, is_verbatim) = if self.take("$@\"") || self.take("@$\"") {
            (true, true)
        } else if self.take("$\"") {
            (true, false)
        } else if self.take("@\"") {
            (false, true)
        } else if self.take("\"") {
            (false, false)
        } else {
            return Ok(None);
        };
        let mut text = String::new();
        loop {
            match self.letter()? {
                '"' if is_verbatim && self.take("\"") => text.push('"'),
                '"' => return Ok(Some(text)),
                '\\' if !is_verbatim => match self.letter()? {
                    'n' => text.push('\n'),
                    't' => text.push('\t'),
                    'u' => {
                        let code = self
                            .rest()
                            .get(..4)
                            .and_then(|code| u32::from_str_radix(code, 16).ok());
                        text.push(code.and_then(char::from_u32).unwrap_or('\u{fffd}'));
                        self.at += 4;
                    }
                    other => text.push(other),
                },
                '{' if is_filled && !self.take("{") => {
                    let start = self.at;
                    self.code(Some("}:,"))?;
                    let name = name_in(&self.source[start..self.at]);
                    // What follows is about how it is written.
                    while self.letter()? != '}' {}
                    text += &format!("{{{name}}}");
                }
                '}' if is_filled => {
                    self.take("}");
                    text.push('}');
                }
                letter => text.push(letter),
            }
        }
    }
}

/// Like `Phrase.NameIn` in the app.
fn name_in(expression: &str) -> String {
    let is_part = |letter: char| letter.is_ascii_alphanumeric() || letter == '_';
    let expression = expression.trim_end_matches(|letter| !is_part(letter));
    let start = expression
        .rfind(|letter| !is_part(letter))
        .map_or(0, |at| at + expression[at..].chars().next().map_or(0, char::len_utf8));
    let mut name = String::new();
    for letter in expression[start..].chars() {
        if letter.is_ascii_uppercase() && !name.is_empty() {
            name.push('_');
        }
        name.push(letter.to_ascii_lowercase());
    }
    name
}

fn check_names(text: &str) -> Result<(), String> {
    let names: Vec<_> =
        text.split('{').skip(1).filter_map(|part| Some(part.split_once('}')?.0)).collect();
    for (at, name) in names.iter().enumerate() {
        // Methods have names that say nothing about what comes out of them.
        let is_method = ["to_string", "round", "to_upper", "to_upper_invariant"].contains(name);
        if is_method || !name.starts_with(|letter: char| letter.is_ascii_lowercase()) {
            return Err(format!("has a value without a good name: {{{name}}}"));
        }
        if names[..at].contains(name) {
            return Err(format!("has two values with the same name: {{{name}}}"));
        }
    }
    Ok(())
}

#[test]
fn finds_what_csharp_says() {
    let source = r#"
        using X;
        // Say("not this")
        tray?.Say(title, detail);
        public void Say(string title) { var c = '"'; }
        var a = Say("one \u201Cquote\u201D\n") + $"no {Say("in here")}";
        Ask(Say($"Move “{item.Name}” to {Format.Size(all.BytesDone)} {{x}}" +
            $" and {count:N0}"), @"C:\", new() { Text = Say("Cancel") });
        return Say(files.Count, $"{files.Count} file", $"{files.Count} files");
    "#;
    let found = find(source).unwrap();
    let texts: Vec<_> = found.iter().map(|found| found.texts.join("|")).collect();
    let expected = [
        "one “quote”\n",
        "in here",
        "Move “{name}” to {bytes_done} {x} and {count}",
        "Cancel",
        "{count} file|{count} files",
    ];
    assert_eq!(texts, expected);
    assert_eq!(found[1].line, 6);
    for wrong in [
        "Say(name)",
        r#"Say(is ? "a" : "b")"#,
        r#"Say($"{a.Name} {b.Name}")"#,
        r#"Say($"{files[0]}")"#,
        r#"Say(1, "a", b)"#,
    ] {
        assert!(find(wrong).is_err(), "{wrong}");
    }
}
