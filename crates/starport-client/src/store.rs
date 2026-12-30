//! Small files with settings in them.

use std::{
    fs,
    io::{self, Write},
    path::Path,
};

use serde::{Serialize, de::DeserializeOwned};

/// What is in `name`, or nothing if there is no such file. One that cannot be read is put out of the
/// way, so that the next save does not destroy what may be repairable.
pub fn load<T: DeserializeOwned + Default>(folder: &Path, name: &str) -> T {
    let file = folder.join(format!("{name}.json"));
    let content = match fs::read(&file) {
        Ok(content) => content,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(file = %file.display(), %error, "cannot read");
            }
            return T::default();
        }
    };
    serde_json::from_slice(&content).unwrap_or_else(|error| {
        tracing::warn!(file = %file.display(), %error, "cannot make sense of it");
        if let Err(error) = fs::rename(&file, folder.join(format!("{name} (damaged).json"))) {
            tracing::warn!(file = %file.display(), %error, "cannot move it out of the way");
        }
        T::default()
    })
}

/// In one step, so that there is always a complete file. Only for the user to read, as it tells which
/// servers they use and what they trust. A folder that is there already keeps its permissions.
pub fn save(folder: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    let content = serde_json::to_vec_pretty(value)?;
    let mut builder = fs::DirBuilder::new();
    let mut options = fs::OpenOptions::new();
    builder.recursive(true);
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    builder.create(folder)?;
    let new = folder.join(format!(".{name}.json.new"));
    // One left behind by a crash would keep the permissions it has.
    if let Err(error) = fs::remove_file(&new)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let mut file = options.open(&new)?;
    file.write_all(&content)?;
    file.sync_all()?;
    drop(file);
    fs::rename(new, folder.join(format!("{name}.json")))?;
    #[cfg(unix)]
    fs::File::open(folder)?.sync_all()?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_the_user_can_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("data/starport");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        save(&folder, "Servers", &["one"]).unwrap();
        let file = folder.join("Servers.json");
        assert_eq!((mode(&folder), mode(&file)), (0o700, 0o600));

        // Files of older versions, and what they left behind.
        let left = folder.join(".Servers.json.new");
        fs::write(&left, "a longer text than the new one").unwrap();
        for path in [&file, &left] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        save(&folder, "Servers", &["two"]).unwrap();
        assert_eq!((mode(&folder), mode(&file)), (0o755, 0o600));
        assert_eq!(load::<Vec<String>>(&folder, "Servers"), ["two"]);
        assert!(!left.exists());
    }
}
