//! Collects the translations, so that a new file in `po` is all that a new language takes.

use std::{env, fmt::Write, fs, path::Path};

fn main() {
    let folder = Path::new(&env::var_os("CARGO_MANIFEST_DIR").expect("set by Cargo")).join("po");
    println!("cargo::rerun-if-changed={}", folder.display());
    let mut files: Vec<_> = fs::read_dir(folder)
        .expect("the folder is a part of this")
        .map(|file| file.expect("it can be read").path())
        .filter(|file| file.extension().is_some_and(|extension| extension == "po"))
        .collect();
    files.sort();
    let mut list = String::from("&[");
    for file in files {
        let language = file.file_stem().expect("it has an extension").to_string_lossy();
        write!(list, "({language:?}, include_str!({file:?})),").expect("memory is enough");
    }
    list.push(']');
    let target = env::var_os("OUT_DIR").expect("set by Cargo");
    fs::write(Path::new(&target).join("languages.rs"), list).expect("it can be written");
}
