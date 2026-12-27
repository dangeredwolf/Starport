//! Starting when the user logs in, as all desktops on Linux agree on it.

use std::{fs, io, path::PathBuf};

use starport_client::{LaunchMode, SettingChange};

use crate::App;

/// What a front end has to understand on its command line, to start without a window.
pub const BACKGROUND: &str = "--background";

pub struct Autostart {
    file: PathBuf,
    program: PathBuf,
    id: String,
}

impl Autostart {
    fn entry(&self, mode: LaunchMode) -> String {
        let argument =
            if mode == LaunchMode::Background { format!(" {BACKGROUND}") } else { "".into() };
        format!(
            "[Desktop Entry]\nType=Application\nName=Starport\nExec={}{argument}\nIcon={}\n\
             X-GNOME-Autostart-enabled=true\n",
            quoted(&self.program.to_string_lossy()),
            self.id
        )
    }

    fn write(&self, mode: LaunchMode) -> io::Result<()> {
        if mode == LaunchMode::Never {
            return match fs::remove_file(&self.file) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        if let Some(folder) = self.file.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(&self.file, self.entry(mode))
    }

    /// Whether it is there, and not turned off in the settings of the desktop.
    fn is_on(&self) -> bool {
        fs::read_to_string(&self.file).is_ok_and(|entry| {
            let is_off = |line: &str| {
                let line: String = line.split_whitespace().collect();
                line == "Hidden=true" || line == "X-GNOME-Autostart-enabled=false"
            };
            !entry.lines().any(is_off)
        })
    }
}

/// An argument in a desktop file, which has rules of its own for that on top of those for its text.
fn quoted(argument: &str) -> String {
    let mut text = String::from("\"");
    for letter in argument.chars() {
        match letter {
            '"' | '`' | '$' => text.extend(["\\\\", &letter.to_string()]),
            '\\' => text.push_str("\\\\\\\\"),
            '%' => text.push_str("%%"),
            // As they are, they would end the entry, and what follows would be one of its own.
            '\n' => text.push_str("\\n"),
            '\r' => text.push_str("\\r"),
            _ => text.push(letter),
        }
    }
    text + "\""
}

impl App {
    /// From now on, `program` is started when the user logs in if they want that. `folder` is where the
    /// desktop looks for such things, and `id` what it knows the app by.
    pub fn manage_autostart(&self, folder: PathBuf, program: PathBuf, id: &str) {
        let file = folder.join(format!("{id}.desktop"));
        let autostart = Autostart { file, program, id: id.into() };
        let is_on = autostart.is_on();
        if self.0.autostart.set(autostart).is_err() {
            return;
        }
        if self.settings().launch != LaunchMode::Never && !is_on {
            // The user has turned it off elsewhere.
            self.change_setting(SettingChange::Launch { value: LaunchMode::Never });
        } else {
            // The program may not be where it was.
            self.update_autostart();
        }
    }

    pub(crate) fn update_autostart(&self) {
        if let Some(autostart) = self.0.autostart.get()
            && let Err(error) = autostart.write(self.settings().launch)
        {
            tracing::warn!(file = %autostart.file.display(), %error, "cannot change what starts at login");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_what_is_special() {
        assert_eq!(quoted("/opt/My App/starport"), r#""/opt/My App/starport""#);
        assert_eq!(quoted(r#"/a"b$c`d\e%f"#), r#""/a\\"b\\$c\\`d\\\\e%%f""#);
        assert_eq!(quoted("/a\nHidden=true\r/b"), r#""/a\nHidden=true\r/b""#);
    }
}
