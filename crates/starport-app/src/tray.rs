//! The icon that is left when there are no windows. Most desktops have a place for those. GNOME only does with
//! an extension, which Ubuntu comes with. Without one, starting Starport again brings the windows back.

use ksni::{
    Category, Handle, ToolTip, TrayMethods,
    menu::{MenuItem, StandardItem},
};
use starport_text::text;
use uuid::Uuid;

use crate::{App, Change, WeakApp, lock};

/// What the user wants, going by where they clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    Server(Uuid),
    Settings,
    Quit,
}

/// More than that are easier to find in a window.
const MOST: usize = 12;

struct Icon {
    app: WeakApp,
    id: String,
}

impl Icon {
    fn item(label: &str, action: TrayAction) -> MenuItem<Self> {
        let run = move |icon: &mut Self| icon.app.changed(Change::Tray(action));
        // An underscore marks the letter for the keyboard otherwise.
        StandardItem {
            label: label.replace('_', "__"),
            activate: Box::new(run),
            ..Default::default()
        }
        .into()
    }
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn title(&self) -> String {
        "Starport".into()
    }

    fn category(&self) -> Category {
        Category::ApplicationStatus
    }

    fn icon_name(&self) -> String {
        "folder-remote-symbolic".into()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip { title: "Starport".into(), ..Default::default() }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.app.changed(Change::Tray(TrayAction::Open));
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut menu =
            vec![Self::item(&text!("Open Starport"), TrayAction::Open), MenuItem::Separator];
        let servers = self.app.get().map(|app| app.servers()).unwrap_or_default();
        for server in servers.iter().take(MOST) {
            menu.push(Self::item(server.title(), TrayAction::Server(server.id)));
        }
        if !servers.is_empty() {
            menu.push(MenuItem::Separator);
        }
        menu.push(Self::item(&text!("Settings"), TrayAction::Settings));
        menu.push(Self::item(&text!("Quit"), TrayAction::Quit));
        menu
    }
}

#[derive(Default)]
pub struct Tray {
    is_wanted: bool,
    /// One is on its way.
    is_starting: bool,
    handle: Option<Handle<Icon>>,
}

impl App {
    /// Shows the icon or takes it away. `id` is what the desktop knows the app by.
    pub fn show_tray(&self, is_wanted: bool, id: &str) {
        let mut tray = lock(&self.0.tray);
        tray.is_wanted = is_wanted;
        if !is_wanted {
            if let Some(handle) = tray.handle.take() {
                handle.shutdown();
            }
            return;
        }
        if tray.is_starting || tray.handle.is_some() {
            return;
        }
        tray.is_starting = true;
        let (icon, app) = (Icon { app: self.downgrade(), id: id.into() }, self.downgrade());
        starport_client::detach(async move {
            // Panels can also be started later than we are.
            let started = icon.assume_sni_available(true).spawn().await;
            let Some(app) = app.get() else { return };
            let mut tray = lock(&app.0.tray);
            tray.is_starting = false;
            match started {
                Ok(handle) if tray.is_wanted => tray.handle = Some(handle),
                Ok(handle) => {
                    handle.shutdown();
                }
                Err(error) => tracing::warn!(%error, "cannot show an icon"),
            }
        });
    }

    /// The list of servers is in there.
    pub(crate) fn update_tray(&self) {
        if let Some(handle) = lock(&self.0.tray).handle.clone() {
            starport_client::detach(async move {
                handle.update(|_| {}).await;
            });
        }
    }
}
