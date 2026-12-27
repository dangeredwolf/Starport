//! What servers can look like in the sidebar. These do not depend on the icon theme, as few themes have them all.

use adw::prelude::*;
use gtk::gsk;
use starport_app::SavedServer;
use starport_text::{localize, text_later};

pub struct ServerIcon {
    /// What it is saved as, in all apps.
    pub id: &'static str,
    title: &'static str,
    svg: &'static str,
}

/// All that there are to choose from.
pub const ICONS: [ServerIcon; 22] = [
    ServerIcon {
        id: "server",
        title: text_later!("Server"),
        svg: include_str!("../icons/server.svg"),
    },
    ServerIcon {
        id: "desktop",
        title: text_later!("Desktop Computer"),
        svg: include_str!("../icons/desktop.svg"),
    },
    ServerIcon {
        id: "laptop",
        title: text_later!("Laptop"),
        svg: include_str!("../icons/laptop.svg"),
    },
    ServerIcon {
        id: "drive",
        title: text_later!("Hard Drive"),
        svg: include_str!("../icons/drive.svg"),
    },
    ServerIcon {
        id: "database",
        title: text_later!("Database"),
        svg: include_str!("../icons/database.svg"),
    },
    ServerIcon {
        id: "bucket",
        title: text_later!("Bucket"),
        svg: include_str!("../icons/bucket.svg"),
    },
    ServerIcon {
        id: "cloud",
        title: text_later!("Cloud"),
        svg: include_str!("../icons/cloud.svg"),
    },
    ServerIcon {
        id: "globe",
        title: text_later!("Globe"),
        svg: include_str!("../icons/globe.svg"),
    },
    ServerIcon {
        id: "network",
        title: text_later!("Network"),
        svg: include_str!("../icons/network.svg"),
    },
    ServerIcon { id: "home", title: text_later!("Home"), svg: include_str!("../icons/home.svg") },
    ServerIcon {
        id: "office",
        title: text_later!("Office"),
        svg: include_str!("../icons/office.svg"),
    },
    ServerIcon {
        id: "work",
        title: text_later!("Briefcase"),
        svg: include_str!("../icons/work.svg"),
    },
    ServerIcon {
        id: "terminal",
        title: text_later!("Terminal"),
        svg: include_str!("../icons/terminal.svg"),
    },
    ServerIcon { id: "code", title: text_later!("Code"), svg: include_str!("../icons/code.svg") },
    ServerIcon {
        id: "package",
        title: text_later!("Package"),
        svg: include_str!("../icons/package.svg"),
    },
    ServerIcon { id: "lock", title: text_later!("Lock"), svg: include_str!("../icons/lock.svg") },
    ServerIcon {
        id: "photos",
        title: text_later!("Photos"),
        svg: include_str!("../icons/photos.svg"),
    },
    ServerIcon {
        id: "movies",
        title: text_later!("Movies"),
        svg: include_str!("../icons/movies.svg"),
    },
    ServerIcon {
        id: "music",
        title: text_later!("Music"),
        svg: include_str!("../icons/music.svg"),
    },
    ServerIcon {
        id: "books",
        title: text_later!("Books"),
        svg: include_str!("../icons/books.svg"),
    },
    ServerIcon {
        id: "games",
        title: text_later!("Games"),
        svg: include_str!("../icons/games.svg"),
    },
    ServerIcon { id: "star", title: text_later!("Star"), svg: include_str!("../icons/star.svg") },
];

impl ServerIcon {
    /// `None` for the usual one, or one that only a newer version knows.
    pub fn of(server: &SavedServer) -> Option<&'static Self> {
        ICONS.iter().find(|icon| Some(icon.id) == server.icon.as_deref())
    }

    pub fn title(&self) -> &'static str {
        localize(self.title)
    }

    /// All of them consist of a single path, on a square of 960.
    fn path(&self) -> Option<gsk::Path> {
        let (_, path) = self.svg.split_once(" d=\"")?;
        gsk::Path::parse(path.split_once('"')?.0).ok()
    }

    /// In the color of the text around it, like any other symbolic icon.
    pub fn widget(&self) -> gtk::Widget {
        let area = gtk::DrawingArea::builder()
            .content_width(16)
            .content_height(16)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        let path = self.path();
        area.set_draw_func(move |area, context, width, height| {
            let Some(path) = &path else { return };
            let color = area.color();
            let [red, green, blue, alpha] =
                [color.red(), color.green(), color.blue(), color.alpha()].map(f64::from);
            context.set_source_rgba(red, green, blue, alpha);
            context.scale(f64::from(width) / 960.0, f64::from(height) / 960.0);
            path.to_cairo(context);
            // It has nobody to tell.
            let _ = context.fill();
        });
        area.upcast()
    }
}

/// The one of a server.
pub fn icon_of(server: &SavedServer) -> gtk::Widget {
    match ServerIcon::of(server) {
        Some(icon) => icon.widget(),
        None => gtk::Image::from_icon_name("network-server-symbolic").upcast(),
    }
}

/// A row to choose one. The first is the usual one, and then come all of [`ICONS`].
pub fn chooser(title: &str) -> adw::ComboRow {
    let usual = localize(text_later!("Automatic"));
    let titles: Vec<_> =
        std::iter::once(usual).chain(ICONS.iter().map(ServerIcon::title)).collect();
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let title = item.item().and_downcast::<gtk::StringObject>();
        let title = title.map(|title| title.string()).unwrap_or_default();
        // Not by position, which is always the first for the one that is shown when the list is closed.
        if let Some(icon) = ICONS.iter().find(|icon| icon.title() == title) {
            content.append(&icon.widget());
        }
        content.append(&gtk::Label::new(Some(&title)));
        item.set_child(Some(&content));
    });
    adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(&titles))
        .factory(&factory)
        .build()
}

#[cfg(test)]
pub(crate) fn test_icons() {
    for icon in &ICONS {
        let bounds = icon.path().and_then(|path| path.bounds()).expect(icon.id);
        assert!(bounds.x() >= 0.0 && bounds.x() + bounds.width() <= 960.0, "{}", icon.id);
        assert!(bounds.y() >= 0.0 && bounds.y() + bounds.height() <= 960.0, "{}", icon.id);
    }
}
