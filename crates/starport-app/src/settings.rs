//! What follows from the settings.

#[cfg(target_os = "linux")]
use starport_client::DriveMode;
use starport_client::{AppSettings, Rules, SettingChange};

use crate::{App, Change};

impl App {
    pub fn settings(&self) -> AppSettings {
        self.0.settings.get()
    }

    pub fn change_setting(&self, change: SettingChange) {
        let old = self.settings();
        if !self.0.settings.change(change) {
            return;
        }
        let new = self.settings();
        #[cfg(target_os = "linux")]
        {
            let are_wanted = |settings: &AppSettings| settings.drives != DriveMode::OnRequest;
            if are_wanted(&old) != are_wanted(&new) {
                self.drives_wanted(are_wanted(&new));
            }
            if old.launch != new.launch {
                self.update_autostart();
            }
        }
        if Rules::from(&old) != Rules::from(&new) {
            self.0.transfers.queue().set_rules(Rules::from(&new));
        }
        if old.clear_transfers != new.clear_transfers {
            self.tidy_transfers();
        }
        self.0.host.changed(Change::Settings);
    }
}
