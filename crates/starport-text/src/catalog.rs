//! Reads what GNU gettext calls PO files.

use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct Catalog {
    /// By the English text, or by its form for 1 thing.
    texts: HashMap<String, Vec<String>>,
    /// Which of the forms it is for `n` things, written as in C.
    rule: Option<String>,
}

#[derive(Default)]
struct Entry {
    is_fuzzy: bool,
    id: String,
    forms: Vec<String>,
}

enum Field {
    Id,
    Form,
    Other,
}

impl Catalog {
    /// Ignores what it does not understand. The tests make sure that this is never the case.
    pub fn parse(source: &str) -> Self {
        let mut catalog = Self::default();
        let mut entry = Entry::default();
        let mut field = Field::Other;
        for line in source.lines().map(str::trim) {
            if let Some(comment) = line.strip_prefix('#') {
                if !entry.forms.is_empty() {
                    catalog.add(std::mem::take(&mut entry));
                }
                field = Field::Other;
                entry.is_fuzzy |= comment.starts_with(',') && comment.contains("fuzzy");
                continue;
            }
            let (keyword, text) = match line.find('"') {
                Some(at) => (line[..at].trim(), unquote(&line[at..])),
                None => continue,
            };
            match keyword {
                "" => {}
                "msgid" => {
                    if !entry.forms.is_empty() {
                        catalog.add(std::mem::take(&mut entry));
                    }
                    field = Field::Id;
                }
                keyword if keyword.starts_with("msgstr") => {
                    entry.forms.push(String::new());
                    field = Field::Form;
                }
                _ => field = Field::Other,
            }
            match field {
                Field::Id => entry.id += &text,
                Field::Form => entry.forms.last_mut().expect("just added").push_str(&text),
                Field::Other => {}
            }
        }
        catalog.add(entry);
        catalog
    }

    fn add(&mut self, entry: Entry) {
        if entry.id.is_empty() {
            let header = entry.forms.first().map(String::as_str).unwrap_or_default();
            if let Some((_, rule)) = header.split_once("plural=") {
                self.rule = rule.split([';', '\n']).next().map(ToOwned::to_owned);
            }
        } else if !entry.is_fuzzy && entry.forms.iter().all(|form| !form.is_empty()) {
            self.texts.insert(entry.id, entry.forms);
        }
    }

    /// What would look wrong to the user.
    #[cfg(test)]
    pub fn problems(&self) -> Vec<String> {
        let names = |text: &str| -> std::collections::BTreeSet<String> {
            let parts = text.split('{').skip(1);
            parts.filter_map(|part| Some(part.split_once('}')?.0.to_owned())).collect()
        };
        let mut problems = Vec::new();
        for (text, forms) in &self.texts {
            for form in forms {
                if names(form) != names(text) {
                    problems.push(format!("“{form}” does not have the names in “{text}”"));
                }
                if text.starts_with('\n') != form.starts_with('\n')
                    || text.ends_with('\n') != form.ends_with('\n')
                {
                    problems.push(format!("“{form}” does not have the lines of “{text}”"));
                }
            }
        }
        if self.texts.values().any(|forms| forms.len() > 1) {
            let count = self.texts.values().map(Vec::len).max().unwrap_or_default();
            let is_form = |n| matches!(self.rule.as_deref().map(|rule| evaluate(rule, n)), Some(Some(form)) if form < count as u64);
            if !(0..1000).all(is_form) {
                problems.push("the header does not say which plural form is for what".into());
            }
        }
        problems.sort();
        problems
    }

    pub fn find(&self, text: &str) -> Option<&str> {
        self.texts.get(text)?.first().map(String::as_str)
    }

    pub fn find_plural(&self, one: &str, count: u64) -> Option<&str> {
        let forms = self.texts.get(one)?;
        let form = match &self.rule {
            Some(rule) => evaluate(rule, count)?,
            None => u64::from(count != 1),
        };
        forms.get(usize::try_from(form).ok()?).map(String::as_str)
    }
}

fn unquote(text: &str) -> String {
    let text = text.strip_prefix('"').unwrap_or(text);
    let text = text.strip_suffix('"').unwrap_or(text);
    let mut plain = String::with_capacity(text.len());
    let mut letters = text.chars();
    while let Some(letter) = letters.next() {
        match (letter, letter == '\\') {
            (_, true) => match letters.next() {
                Some('n') => plain.push('\n'),
                Some('t') => plain.push('\t'),
                Some(other) => plain.push(other),
                None => {}
            },
            (letter, false) => plain.push(letter),
        }
    }
    plain
}

/// The value of an expression such as `n%10==1 && n%100!=11 ? 0 : 1`.
fn evaluate(rule: &str, n: u64) -> Option<u64> {
    let mut rest = Rule { rest: rule, n };
    let value = rest.choice()?;
    rest.rest.trim().is_empty().then_some(value)
}

struct Rule<'a> {
    rest: &'a str,
    n: u64,
}

/// From what binds least to what binds most.
const OPERATORS: [&[&str]; 6] =
    [&["||"], &["&&"], &["==", "!="], &["<=", ">=", "<", ">"], &["+", "-"], &["*", "/", "%"]];

impl Rule<'_> {
    fn take(&mut self, symbol: &str) -> bool {
        let rest = self.rest.trim_start().strip_prefix(symbol);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn choice(&mut self) -> Option<u64> {
        let condition = self.operation(0)?;
        if !self.take("?") {
            return Some(condition);
        }
        let yes = self.choice()?;
        if !self.take(":") {
            return None;
        }
        let no = self.choice()?;
        Some(if condition != 0 { yes } else { no })
    }

    fn operation(&mut self, level: usize) -> Option<u64> {
        let Some(operators) = OPERATORS.get(level) else { return self.value() };
        let mut left = self.operation(level + 1)?;
        while let Some(operator) = operators.iter().find(|operator| self.take(operator)) {
            let right = self.operation(level + 1)?;
            left = match *operator {
                "||" => u64::from(left != 0 || right != 0),
                "&&" => u64::from(left != 0 && right != 0),
                "==" => u64::from(left == right),
                "!=" => u64::from(left != right),
                "<=" => u64::from(left <= right),
                ">=" => u64::from(left >= right),
                "<" => u64::from(left < right),
                ">" => u64::from(left > right),
                "+" => left.checked_add(right)?,
                "-" => left.checked_sub(right)?,
                "*" => left.checked_mul(right)?,
                "/" => left.checked_div(right)?,
                _ => left.checked_rem(right)?,
            };
        }
        Some(left)
    }

    fn value(&mut self) -> Option<u64> {
        if self.take("(") {
            let value = self.choice()?;
            return self.take(")").then_some(value);
        }
        if self.take("!") {
            return self.value().map(|value| u64::from(value == 0));
        }
        if self.take("n") {
            return Some(self.n);
        }
        let rest = self.rest.trim_start();
        let end = rest.find(|letter: char| !letter.is_ascii_digit()).unwrap_or(rest.len());
        self.rest = &rest[end..];
        rest[..end].parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUSSIAN: &str =
        "(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2)";

    #[test]
    fn knows_the_forms_of_numbers() {
        let form = |rule, n| evaluate(rule, n).unwrap();
        assert_eq!(
            [0, 1, 2, 11, 21, 22, 25, 112].map(|n| form(RUSSIAN, n)),
            [2, 0, 1, 2, 0, 1, 2, 2]
        );
        assert_eq!([0, 1, 2].map(|n| form("n > 1", n)), [0, 0, 1]);
        assert_eq!([0, 1, 2].map(|n| form("(n != 1)", n)), [1, 0, 1]);
        assert_eq!([0, 7].map(|n| form("0", n)), [0, 0]);
        assert_eq!(evaluate("n % 0", 1), None);
        assert_eq!(evaluate("n ? 1", 1), None);
        assert_eq!(evaluate("n == 1 garbage", 1), None);
        assert_eq!(evaluate("", 1), None);
    }

    #[test]
    fn reads_translations() {
        let catalog = Catalog::parse(&format!(
            r##"
# Somebody
msgid ""
msgstr ""
"Language: ru\n"
"Plural-Forms: nplurals=3; plural={RUSSIAN};\n"

#: somewhere.rs
msgid "Say “{{what}}”\n"
"and \"go\""
msgstr "Скажи “{{what}}”\n"
"и \"иди\""

#, fuzzy
msgid "Unsure"
msgstr "Наверное"

msgid "Not yet"
msgstr ""
msgid "{{count}} file"
msgid_plural "{{count}} files"
msgstr[0] "{{count}} файл"
msgstr[1] "{{count}} файла"
msgstr[2] "{{count}} файлов"

#~ msgid "Old"
#~ msgstr "Старый"
"##
        ));
        let said = catalog.find("Say “{what}”\nand \"go\"");
        assert_eq!(said, Some("Скажи “{what}”\nи \"иди\""));
        for missing in ["Unsure", "Not yet", "Old", ""] {
            assert_eq!(catalog.find(missing), None, "{missing}");
        }
        let count = |n| catalog.find_plural("{count} file", n).unwrap();
        assert_eq!([1, 3, 5].map(count), ["{count} файл", "{count} файла", "{count} файлов"]);
        assert_eq!(catalog.problems(), [""; 0]);
        let wrong = "msgid \"{a}\"\nmsgstr[0] \"{b}\"\nmsgstr[1] \"{a}\"";
        assert_eq!(Catalog::parse(wrong).problems().len(), 2);
    }
}
