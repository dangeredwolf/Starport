//! Without arguments that say otherwise, this is UniFFI's generator for Swift.

use anyhow::{Result, bail};
use camino::Utf8PathBuf;
use uniffi_bindgen::bindings::{GenerateOptions, TargetLanguage};

mod csharp;

fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let language = arguments.next();
    let paths: Vec<Utf8PathBuf> = arguments.map(Into::into).collect();
    match language.as_deref() {
        Some("csharp") => csharp(&paths),
        Some("kotlin") => kotlin(&paths),
        _ => {
            uniffi::uniffi_bindgen_swift();
            Ok(())
        }
    }
}

fn csharp(paths: &[Utf8PathBuf]) -> Result<()> {
    let [library, target] = paths else {
        bail!("usage: starport-bindgen csharp LIBRARY TARGET.cs");
    };
    let source = csharp::generate(library)?;
    // Left alone if nothing changed, so that the app is not compiled again.
    if std::fs::read_to_string(target).ok().as_deref() != Some(&source) {
        std::fs::write(target, source)?;
    }
    Ok(())
}

/// This one comes with UniFFI. It is not left alone if nothing changed, but Gradle looks at what is
/// in a file and not at when it was written.
fn kotlin(paths: &[Utf8PathBuf]) -> Result<()> {
    let [library, folder] = paths else {
        bail!("usage: starport-bindgen kotlin LIBRARY FOLDER");
    };
    uniffi_bindgen::bindings::generate(GenerateOptions {
        languages: vec![TargetLanguage::Kotlin],
        source: library.clone(),
        out_dir: folder.clone(),
        format: false,
        ..Default::default()
    })
}
