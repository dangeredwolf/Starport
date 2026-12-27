//! Keeps `po/starport.pot`, which translators start from, in line with the code.
//!
//! After a change to what is said, update it with
//! `STARPORT_UPDATE_TEMPLATE=1 cargo test -p starport-text`.

#[path = "../src/catalog.rs"]
mod catalog;
mod csharp;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use proc_macro2::{TokenStream, TokenTree};

#[derive(Debug, PartialEq)]
pub struct Found {
    /// The one text, or both forms of it.
    texts: Vec<String>,
    /// From 1.
    line: usize,
}

#[derive(Default)]
struct Entry {
    plural: Option<String>,
    places: BTreeSet<String>,
    notes: BTreeSet<String>,
}

#[test]
fn template_is_up_to_date() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
    let mut entries = BTreeMap::new();
    let mut problems = Vec::new();
    for (folder, extension) in [("crates", "rs"), ("apps/linux", "rs"), ("apps/windows", "cs")] {
        let mut files = Vec::new();
        collect(&root.join(folder), extension, &mut files);
        assert!(!files.is_empty(), "nothing in {folder}");
        for file in files {
            let place = file.strip_prefix(&root).unwrap().to_str().unwrap().replace('\\', "/");
            // These are where all of this comes from. Tests say what they like.
            if place.starts_with("crates/starport-text-macros/")
                || place.contains("/tests/")
                || place.contains("/Starport.Tests/")
                || place.contains("/Generated/")
                || place.ends_with("/Localization.cs")
            {
                continue;
            }
            let source = fs::read_to_string(&file).unwrap();
            let found = if extension == "rs" { in_rust(&source) } else { csharp::find(&source) };
            match found {
                Ok(found) => add(&mut entries, &place, &source, found, &mut problems),
                Err(problem) => problems.push(format!("{place}: {problem}")),
            }
        }
    }
    for (name, find) in
        [("desktop", in_desktop_file as fn(&str) -> _), ("metainfo.xml", in_metainfo)]
    {
        let place = format!("apps/linux/Packaging/com.dangeredwolf.starport.{name}");
        let source = fs::read_to_string(root.join(&place)).unwrap();
        add(&mut entries, &place, &source, find(&source), &mut problems);
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    let template = write(&entries);
    let file = root.join("crates/starport-text/po/starport.pot");
    if std::env::var_os("STARPORT_UPDATE_TEMPLATE").is_some() {
        fs::write(&file, &template).unwrap();
    }
    let known = fs::read_to_string(&file).unwrap_or_default().replace("\r\n", "\n");
    assert!(
        known == template,
        "What is said has changed. Update the template with \
         `STARPORT_UPDATE_TEMPLATE=1 cargo test -p starport-text`."
    );
}

#[test]
fn translations_fit() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("po");
    let mut files = Vec::new();
    collect(&folder, "po", &mut files);
    for file in files {
        let catalog = catalog::Catalog::parse(&fs::read_to_string(&file).unwrap());
        let problems = catalog.problems();
        assert!(problems.is_empty(), "{}:\n{}", file.display(), problems.join("\n"));
    }
}

#[test]
fn finds_what_rust_says() {
    let found = in_rust(
        r#"
        fn a() {
            let b = vec![text!("one {name}", name = c())];
            plural!(files.len(), "{count} file", "{count} files", count = plural!(1, "a", "b"));
            cannot(text_later!("two \
                lines"), || text!("inner"))
        }
        "#,
    )
    .unwrap();
    let texts: Vec<_> = found.iter().map(|found| found.texts.join("|")).collect();
    assert_eq!(texts, ["one {name}", "{count} file|{count} files", "a|b", "two lines", "inner"]);
    assert_eq!(found[0].line, 3);
    assert!(in_rust("fn a() { text!(name) }").is_err());
}

#[test]
fn finds_what_package_managers_show() {
    let texts =
        |found: Vec<Found>| found.into_iter().flat_map(|found| found.texts).collect::<Vec<_>>();
    assert_eq!(texts(in_desktop_file("Name=A\nComment=B c\nIcon=d\n")), ["B c"]);
    let metainfo = "<name>A</name>\n<summary>B</summary>\n<p>\n  C\n  d.\n</p>";
    assert_eq!(texts(in_metainfo(metainfo)), ["B", "C d."]);
}

/// Translated when packages are made, like the next one. See `inside.sh`.
fn in_desktop_file(source: &str) -> Vec<Found> {
    let lines = source.lines().zip(1..).filter_map(|(text, line)| {
        let (key, text) = text.split_once('=')?;
        matches!(key, "GenericName" | "Comment" | "Keywords")
            .then(|| Found { texts: vec![text.to_owned()], line })
    });
    lines.collect()
}

fn in_metainfo(source: &str) -> Vec<Found> {
    let mut found = Vec::new();
    for (start, end) in [("<summary>", "</summary>"), ("<p>", "</p>")] {
        for (at, _) in source.match_indices(start) {
            let text = source[at + start.len()..].split_once(end).unwrap().0;
            // Lines end where there is no more space for them, which says nothing.
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            found.push(Found { texts: vec![text], line: source[..at].lines().count().max(1) });
        }
    }
    found
}

fn collect(folder: &Path, extension: &str, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        if path.is_dir() {
            if !matches!(&*name, "target" | "bin" | "obj" | "Generated") {
                collect(&path, extension, files);
            }
        } else if path.extension().is_some_and(|its| its == extension) {
            files.push(path);
        }
    }
}

fn in_rust(source: &str) -> Result<Vec<Found>, String> {
    let mut found = Vec::new();
    let tokens = source.parse::<TokenStream>().map_err(|error| error.to_string())?;
    walk(tokens, &mut found)?;
    Ok(found)
}

fn walk(tokens: TokenStream, found: &mut Vec<Found>) -> Result<(), String> {
    let tokens: Vec<_> = tokens.into_iter().collect();
    for (at, token) in tokens.iter().enumerate() {
        let TokenTree::Group(group) = token else { continue };
        if let [.., TokenTree::Ident(name), TokenTree::Punct(mark)] = &tokens[..at]
            && mark.as_char() == '!'
            && let Some(skipped) = match name.to_string().as_str() {
                "text" | "text_later" => Some(0..1),
                "plural" => Some(1..3),
                _ => None,
            }
        {
            let line = name.span().start().line;
            let arguments: Vec<_> = group.stream().into_iter().collect();
            let arguments: Vec<_> = arguments
                .split(|token| matches!(token, TokenTree::Punct(mark) if mark.as_char() == ','))
                .collect();
            let texts = arguments.get(skipped).unwrap_or_default().iter();
            let texts: Option<Vec<_>> = texts
                .map(|argument| match argument {
                    [TokenTree::Literal(text)] => syn::parse_str::<syn::LitStr>(&text.to_string())
                        .ok()
                        .map(|text| text.value()),
                    _ => None,
                })
                .collect();
            match texts {
                Some(texts) if !texts.is_empty() => found.push(Found { texts, line }),
                _ => return Err(format!("line {line} says something that is not a literal")),
            }
        }
        walk(group.stream(), found)?;
    }
    Ok(())
}

fn add(
    entries: &mut BTreeMap<String, Entry>,
    place: &str,
    source: &str,
    found: Vec<Found>,
    problems: &mut Vec<String>,
) {
    let lines: Vec<_> = source.lines().collect();
    // Whoever is inside of a longer statement has the comment in front of that.
    for Found { texts, line } in found {
        let entry = entries.entry(texts[0].clone()).or_default();
        entry.places.insert(place.to_owned());
        let comment: Vec<_> = lines[..line - 1]
            .iter()
            .rev()
            .map_while(|line| line.trim().strip_prefix("//"))
            .map(str::trim)
            .collect();
        let comment = comment.into_iter().rev().collect::<Vec<_>>().join(" ");
        if let Some((_, note)) = comment.split_once("Translators:") {
            entry.notes.insert(note.trim().to_owned());
        }
        if let Some(plural) = texts.get(1) {
            if entry.plural.get_or_insert_with(|| plural.clone()) != plural {
                problems
                    .push(format!("{place}:{line}: “{}” has another plural elsewhere", texts[0]));
            }
        }
    }
}

fn write(entries: &BTreeMap<String, Entry>) -> String {
    let mut template = String::from(
        "# What Starport says in its core, and in its apps for Linux and Windows.\n\
         # This is made from the code. Copy it to add a language, such as to de.po for German.\n\
         msgid \"\"\n\
         msgstr \"\"\n\
         \"Project-Id-Version: Starport\\n\"\n\
         \"Language: \\n\"\n\
         \"MIME-Version: 1.0\\n\"\n\
         \"Content-Type: text/plain; charset=UTF-8\\n\"\n\
         \"Content-Transfer-Encoding: 8bit\\n\"\n\
         \"Plural-Forms: nplurals=INTEGER; plural=EXPRESSION;\\n\"\n",
    );
    // By file, so that translators get to see what belongs together.
    let mut sorted: Vec<_> = entries.iter().collect();
    sorted.sort_by_key(|(text, entry)| (entry.places.first(), *text));
    for (text, Entry { plural, places, notes }) in sorted {
        template.push('\n');
        for note in notes {
            template += &format!("#. {note}\n");
        }
        for place in places {
            template += &format!("#: {place}\n");
        }
        if text.contains('{') {
            // Tools know this one, and that these must not be changed.
            template += "#, python-brace-format\n";
        }
        template += &format!("msgid {}\n", quote(text));
        match plural {
            Some(plural) => {
                template += &format!("msgid_plural {}\n", quote(plural));
                template += "msgstr[0] \"\"\nmsgstr[1] \"\"\n";
            }
            None => template += "msgstr \"\"\n",
        }
    }
    template
}

fn quote(text: &str) -> String {
    let text = text.replace('\\', "\\\\").replace('"', "\\\"").replace('\t', "\\t");
    let lines: Vec<_> = text.split_inclusive('\n').map(|line| line.replace('\n', "\\n")).collect();
    match lines.as_slice() {
        [] => "\"\"".into(),
        [line] => format!("\"{line}\""),
        lines => {
            let lines: Vec<_> = lines.iter().map(|line| format!("\n\"{line}\"")).collect();
            format!("\"\"{}", lines.concat())
        }
    }
}
