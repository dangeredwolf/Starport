//! The dialog that keeps two folders the same: what to do, what that comes down to, and how it went.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use adw::prelude::*;
use gtk::{gio, glib};
use starport_app::{
    App, Conflicts, Connection, End, Plan, Reason, Side, SyncAction, SyncMode, SyncOptions,
    SyncReport, SyncStep, Why, bytes, display_name, number,
};
use starport_core::{Error, ErrorKind, RemotePath, Result};
use starport_text::{plural, text};

use crate::{
    questions,
    window::{Window, line},
};

/// What the user can choose between. The first side is the folder that was open.
const MODES: [SyncMode; 5] = [
    SyncMode::Both,
    SyncMode::Update { to: End::Second },
    SyncMode::Update { to: End::First },
    SyncMode::Mirror { to: End::Second },
    SyncMode::Mirror { to: End::First },
];
const CONFLICTS: [Conflicts; 2] = [Conflicts::Leave, Conflicts::KeepNewer];
const MOST_PROBLEMS: usize = 100;

type Place = (Arc<Connection>, RemotePath);

struct SyncDialog {
    app: App,
    dialog: adw::Dialog,
    pages: gtk::Stack,
    back: gtk::Button,
    next: gtk::Button,
    /// The folder that was open.
    place: Place,
    others: Vec<Place>,

    other: adw::ComboRow,
    local: adw::ActionRow,
    folder: RefCell<Option<PathBuf>>,
    mode: adw::ComboRow,
    /// Says what the mode means.
    rules: adw::PreferencesGroup,
    conflicts: adw::ComboRow,
    excludes: adw::EntryRow,
    trusts_size: adw::SwitchRow,

    busy: adw::StatusPage,
    bar: gtk::ProgressBar,
    review: Rc<Review>,
    result: adw::StatusPage,
    problems: gtk::ListBox,

    stage: Cell<Stage>,
    /// What `review` is about.
    sides: RefCell<Option<[Side; 2]>>,
    work: RefCell<Option<glib::JoinHandle<()>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Setup,
    Comparing,
    Review,
    Working,
    Done,
}

/// For the folder in front.
pub fn present(window: &Rc<Window>) {
    let Some((place, others)) = window.syncables() else { return };
    let sync = SyncDialog::new(&window.ui().app, place, others);
    sync.next.connect_clicked(glib::clone!(
        #[weak]
        sync,
        #[weak]
        window,
        move |_| sync.go_on(&window)
    ));
    if let Some(choose) = sync.local.activatable_widget().and_downcast::<gtk::Button>() {
        choose.connect_clicked(glib::clone!(
            #[weak]
            sync,
            #[weak]
            window,
            move |_| sync.choose_folder(&window)
        ));
    }
    // It is needed for as long as the dialog is open.
    let open = Cell::new(Some(sync.clone()));
    sync.dialog.connect_closed(move |_| {
        if let Some(sync) = open.take() {
            sync.stop();
        }
    });
    sync.dialog.present(Some(window.widget()));
}

fn strings(texts: &[String]) -> gtk::StringList {
    gtk::StringList::new(&texts.iter().map(String::as_str).collect::<Vec<_>>())
}

/// With the whole path, as others may go by the same name.
fn described((connection, folder): &Place) -> String {
    text!("“{folder}” on {server}", folder = folder, server = connection.server().title())
}

impl SyncDialog {
    fn new(app: &App, place: Place, others: Vec<Place>) -> Rc<Self> {
        let button = |label: String, classes: &[&str]| {
            gtk::Button::builder().label(label).use_underline(true).css_classes(classes).build()
        };
        let mut choices = vec![text!("This computer")];
        choices.extend(others.iter().map(described));
        let choose = button(text!("C_hoose…"), &[]);
        choose.set_valign(gtk::Align::Center);
        let local = adw::ActionRow::builder()
            .title(text!("Folder"))
            .activatable_widget(&choose)
            .use_markup(false)
            .subtitle_lines(2)
            .build();
        local.add_suffix(&choose);
        let conflicts = [text!("Ask me"), text!("Keep the newer one")];
        let next = button(String::new(), &["suggested-action"]);
        let sync = Rc::new(Self {
            app: app.clone(),
            dialog: adw::Dialog::builder()
                .title(text!("Synchronize"))
                .content_width(560)
                .content_height(600)
                .default_widget(&next)
                .build(),
            pages: gtk::Stack::builder()
                .transition_type(gtk::StackTransitionType::Crossfade)
                .build(),
            back: button(String::new(), &[]),
            next,
            other: adw::ComboRow::builder()
                .title(text!("With"))
                .model(&strings(&choices))
                .build(),
            local,
            folder: RefCell::new(app.synced_with(&place.0, &place.1)),
            mode: adw::ComboRow::builder().title(text!("What to Do")).build(),
            rules: adw::PreferencesGroup::new(),
            conflicts: adw::ComboRow::builder()
                .title(text!("If Both Were Changed"))
                .model(&strings(&conflicts))
                .build(),
            excludes: adw::EntryRow::builder()
                .title(text!("Leave out, like *.log, cache/"))
                .build(),
            trusts_size: adw::SwitchRow::builder()
                .title(text!("Compare by Size Only"))
                .subtitle(text!(
                    "Faster the first time, but does not notice files that differ and are of the same size."
                ))
                .build(),
            busy: adw::StatusPage::builder().icon_name("view-refresh-symbolic").build(),
            bar: gtk::ProgressBar::builder().margin_start(48).margin_end(48).build(),
            review: Review::new(),
            result: adw::StatusPage::new(),
            problems: gtk::ListBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .css_classes(["boxed-list"])
                .margin_start(12)
                .margin_end(12)
                .margin_bottom(24)
                .build(),
            stage: Cell::new(Stage::Setup),
            sides: RefCell::default(),
            work: RefCell::default(),
            place,
            others,
        });
        sync.arrange();
        sync.other_changed();
        sync.show(Stage::Setup);
        sync
    }

    fn arrange(self: &Rc<Self>) {
        let folders = adw::PreferencesGroup::builder()
            .title(described(&self.place))
            .description(text!("You will see what is going to happen before anything does."))
            .build();
        folders.add(&self.other);
        folders.add(&self.local);
        self.rules.add(&self.mode);
        self.rules.add(&self.conflicts);
        let more = adw::PreferencesGroup::new();
        more.add(&self.excludes);
        more.add(&self.trusts_size);
        let setup = adw::PreferencesPage::new();
        for group in [&folders, &self.rules, &more] {
            setup.add(group);
        }
        self.busy.set_child(Some(&self.bar));
        self.result.set_child(Some(&self.problems));
        self.pages.add_named(&setup, Some("setup"));
        self.pages.add_named(&self.busy, Some("busy"));
        self.pages.add_named(&self.review.widget, Some("review"));
        self.pages.add_named(&self.result, Some("done"));

        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        header.pack_start(&self.back);
        header.pack_end(&self.next);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&self.pages));
        self.dialog.set_child(Some(&view));

        self.other.connect_selected_notify(glib::clone!(
            #[weak(rename_to = sync)]
            self,
            move |_| sync.other_changed()
        ));
        self.mode.connect_selected_notify(glib::clone!(
            #[weak(rename_to = sync)]
            self,
            move |_| sync.mode_changed()
        ));
        self.back.connect_clicked(glib::clone!(
            #[weak(rename_to = sync)]
            self,
            move |_| sync.go_back()
        ));
    }

    /// `None` as long as no folder was chosen.
    fn other_side(&self) -> Option<Side> {
        match (self.other.selected() as usize).checked_sub(1).and_then(|at| self.others.get(at)) {
            Some((connection, folder)) => Some(Side::There(connection.clone(), folder.clone())),
            None => self.folder.borrow().clone().map(Side::Here),
        }
    }

    /// What the sides are called, which is as much as it takes to tell them apart.
    fn names(&self) -> [String; 2] {
        let title = |place: &Place| place.0.server().title().to_owned();
        let Some(Side::There(connection, folder)) = self.other_side() else {
            let (server, here) = (title(&self.place), text!("this computer"));
            // Somebody may have called it that.
            let address = |place: &Place| place.0.server().address().text_for(&place.1);
            return [if server == here { address(&self.place) } else { server }, here];
        };
        let other = (connection, folder);
        let ways: [&dyn Fn(&Place) -> String; 4] = [
            &title,
            &|place| text!("“{name}”", name = display_name(&place.1)),
            &|place| text!("“{name}”", name = place.1),
            &|place| place.0.server().address().text_for(&place.1),
        ];
        let mut names = ways.iter().map(|name| [name(&self.place), name(&other)]);
        names
            .find(|names| names[0] != names[1])
            .unwrap_or_else(|| [&self.place, &other].map(described))
    }

    fn mode(&self) -> SyncMode {
        MODES.get(self.mode.selected() as usize).copied().unwrap_or(SyncMode::Both)
    }

    fn other_changed(&self) {
        self.local.set_visible(self.other.selected() == 0);
        let folder = self.folder.borrow();
        self.local.set_subtitle(&match &*folder {
            Some(folder) => folder.display().to_string(),
            None => text!("Not chosen yet"),
        });
        drop(folder);
        let selected = self.mode.selected();
        let names = self.names();
        let labels = MODES.map(|mode| match mode {
            SyncMode::Both => text!("Keep both the same"),
            SyncMode::Update { to } => text!("Update {place}", place = names[to as usize]),
            SyncMode::Mirror { to } => text!("Mirror to {place}", place = names[to as usize]),
        });
        self.mode.set_model(Some(&strings(&labels)));
        self.mode.set_selected(if (selected as usize) < MODES.len() { selected } else { 0 });
        self.mode_changed();
    }

    fn mode_changed(&self) {
        let names = self.names();
        let explained = match self.mode() {
            SyncMode::Both => {
                text!(
                    "What you add, change, or delete on either side is done on the other as well. Nothing is \
                     deleted the first time."
                )
            }
            SyncMode::Update { to } => text!(
                "Sends new and newer files to {place}. Nothing is deleted.",
                place = names[to as usize]
            ),
            SyncMode::Mirror { to } => text!(
                "Makes {place} the same as the other side. Files that only exist there are deleted.",
                place = names[to as usize]
            ),
        };
        self.rules.set_description(Some(&glib::markup_escape_text(&explained)));
        // With a mirror, there is no question which one to keep.
        self.conflicts.set_visible(!matches!(self.mode(), SyncMode::Mirror { .. }));
        self.show(self.stage.get());
    }

    fn options(&self) -> SyncOptions {
        let conflicts = CONFLICTS.get(self.conflicts.selected() as usize).copied();
        SyncOptions {
            conflicts: conflicts.unwrap_or_default(),
            excludes: self.excludes.text().split(',').map(|text| text.trim().to_owned()).collect(),
            trusts_size: self.trusts_size.is_active(),
            ..SyncOptions::new(self.mode())
        }
    }

    fn show(&self, stage: Stage) {
        self.stage.set(stage);
        let (page, back, next) = match stage {
            Stage::Setup => ("setup", text!("_Cancel"), text!("Co_mpare")),
            Stage::Comparing => ("busy", text!("_Cancel"), String::new()),
            Stage::Review => ("review", text!("_Back"), text!("_Synchronize")),
            Stage::Working => ("busy", text!("_Stop"), String::new()),
            Stage::Done => ("done", String::new(), text!("_Done")),
        };
        self.pages.set_visible_child_name(page);
        self.back.set_label(&back);
        self.back.set_visible(!back.is_empty());
        self.next.set_label(&next);
        self.next.set_visible(!next.is_empty());
        self.next.set_sensitive(stage != Stage::Setup || self.other_side().is_some());
        // Or else Escape would stop it without a question.
        self.dialog.set_can_close(stage != Stage::Working);
    }

    fn go_back(&self) {
        match self.stage.get() {
            Stage::Setup | Stage::Done => {
                self.dialog.close();
            }
            Stage::Comparing | Stage::Review => {
                self.stop();
                self.show(Stage::Setup);
            }
            Stage::Working => {
                self.stop();
                self.show_result(Err(Error::new(ErrorKind::Cancelled, "")));
            }
        }
    }

    fn go_on(self: &Rc<Self>, window: &Rc<Window>) {
        match self.stage.get() {
            Stage::Setup => self.compare(),
            Stage::Review => {
                self.work.replace(Some(glib::spawn_future_local(glib::clone!(
                    #[strong(rename_to = sync)]
                    self,
                    #[strong]
                    window,
                    async move { sync.synchronize(&window).await }
                ))));
            }
            Stage::Done => {
                self.dialog.close();
            }
            Stage::Comparing | Stage::Working => {}
        }
    }

    /// What was done until then is remembered, and comparing again finds the rest.
    fn stop(&self) {
        if let Some(work) = self.work.take() {
            work.abort();
        }
    }

    fn choose_folder(self: &Rc<Self>, window: &Rc<Window>) {
        let dialog = gtk::FileDialog::builder().accept_label(text!("_Choose")).modal(true).build();
        if let Some(folder) = &*self.folder.borrow() {
            dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
        }
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = sync)]
            self,
            #[strong]
            window,
            async move {
                let root = window.widget().root().and_downcast::<gtk::Window>();
                let chosen = dialog.select_folder_future(root.as_ref()).await;
                if let Some(folder) = chosen.ok().and_then(|folder| folder.path()) {
                    sync.folder.replace(Some(folder));
                    sync.other_changed();
                }
            }
        ));
    }

    /// Says how far it is until `result` is there.
    async fn wait_for<T>(
        self: &Rc<Self>,
        title: &str,
        say: impl Fn(&Self) + 'static,
        result: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.busy.set_title(title);
        say(self);
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local(Duration::from_millis(150), move || {
            let Some(sync) = weak.upgrade() else { return glib::ControlFlow::Break };
            say(&sync);
            glib::ControlFlow::Continue
        });
        // Whether it ends or is stopped.
        let _timer = Timer(Some(timer));
        result.await
    }

    fn say(&self, text: &str, progress: Option<(u64, u64)>) {
        self.busy.set_description(Some(&glib::markup_escape_text(text)));
        match progress.filter(|(_, all)| *all > 0) {
            Some((done, all)) => self.bar.set_fraction(done as f64 / all as f64),
            None => self.bar.pulse(),
        }
    }

    fn compare(self: &Rc<Self>) {
        let Some(other) = self.other_side() else { return };
        let sides = [Side::There(self.place.0.clone(), self.place.1.clone()), other];
        self.show(Stage::Comparing);
        let work = self.app.compare(sides.clone(), self.options());
        let progress = work.progress();
        let say = move |sync: &Self| {
            let now = progress();
            let (done, all) = (number(now.files_done), number(now.files));
            match now.is_reading {
                true => sync.say(
                    &text!("Reading files that look alike: {done} of {all}"),
                    Some((now.bytes_done, now.bytes)),
                ),
                false => {
                    let found = plural!(
                        now.found,
                        "{count} item",
                        "{count} items",
                        count = number(now.found)
                    );
                    sync.say(&found, None);
                }
            }
        };
        self.work.replace(Some(glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = sync)]
            self,
            async move {
                match sync.wait_for(&text!("Comparing"), say, work.result).await {
                    Ok(plan) => sync.compared(sides, plan).await,
                    Err(error) => sync.show_result(Err(error)),
                }
            }
        ))));
    }

    async fn compared(self: &Rc<Self>, sides: [Side; 2], plan: Plan) {
        self.review.set(plan.clone(), self.names());
        if plan.steps().is_empty() && plan.is_empty() {
            // There may still be something to remember for the next time.
            self.carry_out(sides, plan).await;
            return;
        }
        self.sides.replace(Some(sides));
        self.show(Stage::Review);
    }

    async fn synchronize(self: &Rc<Self>, window: &Rc<Window>) {
        let plan = self.review.plan.borrow().clone();
        let (Some(sides), Some(plan)) = (self.sides.borrow().clone(), plan) else { return };
        if let Some(end) = plan.is_drastic() {
            let place = &self.names()[end as usize];
            let title = text!("Delete most files on {place}?");
            let detail = text!(
                "This deletes all files in this folder, or most of them. Is the folder on the other side the \
                 right one, and is everything there that should be?"
            );
            if !questions::confirm(window, &title, &detail, &text!("_Delete")).await {
                return;
            }
        }
        self.carry_out(sides, plan).await;
    }

    async fn carry_out(self: &Rc<Self>, sides: [Side; 2], plan: Plan) {
        self.show(Stage::Working);
        let work = self.app.synchronize(sides, plan);
        let progress = work.progress();
        let say = move |sync: &Self| {
            let now = progress();
            let (done, all) = (number(now.files_done), number(now.files));
            let mut said = text!("{done} of {all} files");
            if now.bytes > 0 {
                let (done, all) = (bytes(now.bytes_done), bytes(now.bytes));
                said += &format!("\n{}", text!("{done} of {all}"));
            }
            let part = match now.bytes {
                0 => (now.files_done, now.files),
                _ => (now.bytes_done, now.bytes),
            };
            sync.say(&said, Some(part));
        };
        let result = self.wait_for(&text!("Synchronizing"), say, work.result).await;
        self.show_result(result);
    }

    fn show_result(&self, result: Result<SyncReport>) {
        self.problems.remove_all();
        let add = |name: &str, why: &str| {
            let row = adw::ActionRow::builder().use_markup(false).title(name).subtitle(why).build();
            self.problems.append(&row);
        };
        if let Ok(report) = &result {
            for problem in report.problems.iter().take(MOST_PROBLEMS) {
                add(&problem.path, &problem.error.message);
            }
            if let Some(plan) = &*self.review.plan.borrow() {
                for note in plan.notes.iter().take(MOST_PROBLEMS) {
                    add(&note.name(), &left_alone(&note.why));
                }
            }
        }
        let (icon, title, detail) = match &result {
            Ok(report) if report.problems.is_empty() => {
                let title = match self.review.has_conflicts() {
                    true => text!("Synchronized, Except for Conflicts"),
                    false if report.copied + report.created + report.removed > 0 => {
                        text!("Synchronized")
                    }
                    false => text!("Nothing Had to Be Done"),
                };
                ("object-select-symbolic", title, summary(report))
            }
            Ok(report) => {
                let title = plural!(
                    report.problems.len(),
                    "{count} Item Was Left Out",
                    "{count} Items Were Left Out",
                    count = number(report.problems.len() as u64)
                );
                ("dialog-warning-symbolic", title, summary(report))
            }
            Err(error) if error.kind == ErrorKind::Cancelled => {
                let detail = text!(
                    "What was done until now stays. Synchronize again to go on with the rest."
                );
                ("media-playback-stop-symbolic", text!("Stopped"), detail)
            }
            Err(error) => {
                ("dialog-error-symbolic", text!("Couldn't Synchronize"), error.message.clone())
            }
        };
        self.problems.set_visible(self.problems.first_child().is_some());
        self.result.set_icon_name(Some(icon));
        self.result.set_title(&title);
        self.result.set_description(Some(&glib::markup_escape_text(&detail)));
        self.show(Stage::Done);
    }
}

struct Timer(Option<glib::SourceId>);

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(source) = self.0.take() {
            source.remove();
        }
    }
}

fn summary(report: &SyncReport) -> String {
    let mut said = Vec::new();
    if report.copied > 0 {
        let count = number(report.copied as u64);
        said.push(plural!(
            report.copied,
            "{count} file copied",
            "{count} files copied",
            count = count
        ));
    }
    if report.created > 0 {
        let count = number(report.created as u64);
        said.push(plural!(
            report.created,
            "{count} folder created",
            "{count} folders created",
            count = count
        ));
    }
    if report.removed > 0 {
        let count = number(report.removed as u64);
        said.push(plural!(
            report.removed,
            "{count} item deleted",
            "{count} items deleted",
            count = count
        ));
    }
    said.join(" – ")
}

/// Every step, to be left out or decided about, and below that what is left alone anyway.
struct Review {
    widget: gtk::Box,
    summary: gtk::Label,
    /// As many as there are lines. What they say is up to the plan.
    lines: gio::ListStore,
    list: gtk::ListView,
    plan: RefCell<Option<Plan>>,
    /// The step for each line. What needs a decision comes first, and further lines are notes.
    order: RefCell<Vec<usize>>,
    names: RefCell<[String; 2]>,
    /// Those that are on the screen.
    rows: RefCell<HashMap<u32, Rc<Row>>>,
    /// While we change what is shown, and not the user.
    is_filling: Cell<bool>,
}

struct Row {
    widget: gtk::Box,
    check: gtk::CheckButton,
    name: gtk::Label,
    detail: gtk::Label,
    keep: gtk::DropDown,
}

impl Row {
    fn new() -> Self {
        let text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .build();
        let row = Self {
            widget: gtk::Box::builder()
                .spacing(12)
                .margin_top(6)
                .margin_bottom(6)
                .margin_start(6)
                .margin_end(6)
                .build(),
            check: gtk::CheckButton::new(),
            name: line("", &[]),
            detail: line("", &["caption", "dim-label"]),
            keep: gtk::DropDown::builder().valign(gtk::Align::Center).build(),
        };
        // The end of a path says more than what it begins with.
        row.name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        text.append(&row.name);
        text.append(&row.detail);
        row.widget.append(&row.check);
        row.widget.append(&text);
        row.widget.append(&row.keep);
        row
    }
}

/// What a step does, in words. `names` are those of the two sides.
fn explained(step: &SyncStep, names: &[String; 2]) -> String {
    if step.reason == Reason::ChangedOnBoth && !step.is_on {
        return text!("Changed on both sides");
    }
    let place = |end: End| &names[end as usize];
    let what = match step.action {
        SyncAction::MakeFolder { on } => text!("New folder on {place}", place = place(on)),
        SyncAction::Copy { to } if step.version(to).is_some() => {
            text!("Replace on {place}", place = place(to))
        }
        SyncAction::Copy { to } => text!("Copy to {place}", place = place(to)),
        SyncAction::Remove { from } => text!("Delete from {place}", place = place(from)),
        SyncAction::Conflict => return text!("Changed on both sides"),
    };
    match step.reason {
        Reason::ReplacesNewer => {
            format!("{what} – {}", text!("the one there is newer or was changed"))
        }
        Reason::ChangedAndDeleted => {
            format!("{what} – {}", text!("was deleted there, but has changed since"))
        }
        _ => what,
    }
}

fn left_alone(why: &Why) -> String {
    let why = match why {
        Why::Unreadable(error) => error.message.clone(),
        Why::Link => text!("it is a link"),
        Why::NotAFile => text!("it is neither a file nor a folder"),
        Why::SameName => text!("there are several by that name"),
        Why::Unseen => text!("it seems to lead back to a folder that it is in"),
        Why::OtherKind => text!("it is a file on one side and a folder on the other"),
        Why::ImpossibleName => text!("such a name is not possible on this computer"),
        Why::Own => text!("Starport keeps track of both sides in it"),
    };
    text!("Left alone: {why}")
}

impl Review {
    fn new() -> Rc<Self> {
        let lines = gio::ListStore::new::<glib::BoxedAnyObject>();
        let list =
            gtk::ListView::builder().model(&gtk::NoSelection::new(Some(lines.clone()))).build();
        list.update_property(&[gtk::accessible::Property::Label(&text!("Changes"))]);
        let summary = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .margin_top(6)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&summary);
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        widget.append(&gtk::ScrolledWindow::builder().vexpand(true).child(&list).build());
        let review = Rc::new(Self {
            widget,
            summary,
            lines,
            list,
            plan: RefCell::default(),
            order: RefCell::default(),
            names: RefCell::default(),
            rows: RefCell::default(),
            is_filling: Cell::default(),
        });
        review.listen();
        review
    }

    fn listen(self: &Rc<Self>) {
        let factory = gtk::SignalListItemFactory::new();
        // The rows are used again for others, so each has to look up which one it is for.
        let known: Rc<RefCell<HashMap<gtk::ListItem, Rc<Row>>>> = Rc::default();
        factory.connect_setup(glib::clone!(
            #[weak(rename_to = review)]
            self,
            #[strong]
            known,
            move |_, item| {
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
                let row = Rc::new(Row::new());
                item.set_child(Some(&row.widget));
                item.set_activatable(false);
                let weak = item.downgrade();
                row.check.connect_toggled(glib::clone!(
                    #[weak]
                    review,
                    move |check| {
                        if let Some(item) = weak.upgrade().filter(|_| !review.is_filling.get()) {
                            review.set_on(item.position(), check.is_active());
                        }
                    }
                ));
                let weak = item.downgrade();
                row.keep.connect_selected_notify(glib::clone!(
                    #[weak]
                    review,
                    move |keep| {
                        if let Some(item) = weak.upgrade().filter(|_| !review.is_filling.get()) {
                            review.keep(item.position(), keep.selected());
                        }
                    }
                ));
                known.borrow_mut().insert(item.clone(), row);
            }
        ));
        factory.connect_bind(glib::clone!(
            #[weak(rename_to = review)]
            self,
            #[strong]
            known,
            move |_, item| {
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
                if let Some(row) = known.borrow().get(item).cloned() {
                    // The one that was shown before may have had something else to choose from.
                    review.is_filling.set(true);
                    row.keep.set_model(None::<&gio::ListModel>);
                    review.is_filling.set(false);
                    review.fill(item.position(), &row);
                    review.rows.borrow_mut().insert(item.position(), row);
                }
            }
        ));
        factory.connect_unbind(glib::clone!(
            #[weak(rename_to = review)]
            self,
            #[strong]
            known,
            move |_, item| {
                // By now, it may not have a position any more.
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
                if let Some(row) = known.borrow().get(item) {
                    review.rows.borrow_mut().retain(|_, other| !Rc::ptr_eq(other, row));
                }
            }
        ));
        factory.connect_teardown(move |_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                known.borrow_mut().remove(item);
            }
        });
        self.list.set_factory(Some(&factory));
    }

    fn set(&self, plan: Plan, names: [String; 2]) {
        let count = plan.steps().len() + plan.notes.len();
        self.lines.remove_all();
        let mut order: Vec<_> = (0..plan.steps().len()).collect();
        order.sort_by_key(|at| plan.steps()[*at].reason != Reason::ChangedOnBoth);
        self.order.replace(order);
        self.names.replace(names);
        self.plan.replace(Some(plan));
        let lines: Vec<_> = (0..count).map(|_| glib::BoxedAnyObject::new(())).collect();
        self.lines.extend_from_slice(&lines);
        self.refresh();
    }

    fn has_conflicts(&self) -> bool {
        self.plan.borrow().as_ref().is_some_and(|plan| plan.conflicts() > 0)
    }

    fn set_on(&self, line: u32, is_on: bool) {
        if let Some(plan) = &mut *self.plan.borrow_mut()
            && let Some(step) = self.order.borrow().get(line as usize)
        {
            plan.set(*step, is_on);
        }
        // Others may have followed.
        self.refresh();
    }

    fn keep(&self, line: u32, choice: u32) {
        let keep = [None, Some(End::First), Some(End::Second)].get(choice as usize).copied();
        if let Some(plan) = &mut *self.plan.borrow_mut()
            && let Some(step) = self.order.borrow().get(line as usize)
        {
            plan.resolve(*step, keep.flatten());
        }
        self.refresh();
    }

    fn refresh(&self) {
        // Not while it is borrowed, as rows may come and go.
        let rows: Vec<_> =
            self.rows.borrow().iter().map(|(line, row)| (*line, row.clone())).collect();
        for (line, row) in rows {
            self.fill(line, &row);
        }
        if let Some(plan) = &*self.plan.borrow() {
            self.summary.set_label(&self.summed_up(plan));
        }
    }

    fn fill(&self, line: u32, row: &Row) {
        let plan = self.plan.borrow();
        let Some(plan) = &*plan else { return };
        self.is_filling.set(true);
        let names = self.names.borrow();
        let line = line as usize;
        if let Some(step) = self.order.borrow().get(line).map(|at| &plan.steps()[*at]) {
            let slash = if step.is_folder { "/" } else { "" };
            row.name.set_label(&format!("{}{slash}", step.name()));
            let mut detail = explained(step, &names);
            if step.size() > 0 {
                detail += &format!(" – {}", bytes(step.size()));
            }
            row.detail.set_label(&detail);
            let is_conflict = step.reason == Reason::ChangedOnBoth;
            row.check.set_visible(!is_conflict);
            row.check.set_active(step.is_on);
            row.keep.set_visible(is_conflict);
            if is_conflict {
                let choices = [
                    text!("Decide later"),
                    text!("Keep the one on {place}", place = names[0]),
                    text!("Keep the one on {place}", place = names[1]),
                ];
                if row.keep.model().is_none() {
                    row.keep.set_model(Some(&strings(&choices)));
                }
                row.keep.set_selected(match (step.action, step.is_on) {
                    // What is not replaced is kept.
                    (SyncAction::Copy { to: End::Second }, true)
                    | (SyncAction::Copy { to: End::First }, false) => 1,
                    (SyncAction::Copy { .. }, _) => 2,
                    _ => 0,
                });
            }
            let is_deleted = matches!(step.action, SyncAction::Remove { .. });
            match is_deleted {
                true => row.detail.add_css_class("error"),
                false => row.detail.remove_css_class("error"),
            }
        } else if let Some(note) = plan.notes.get(line - plan.steps().len()) {
            row.name.set_label(&note.name());
            row.detail.set_label(&left_alone(&note.why));
            row.detail.remove_css_class("error");
            row.check.set_visible(false);
            row.keep.set_visible(false);
        }
        row.widget.set_tooltip_text(Some(&format!("{}\n{}", row.name.label(), row.detail.label())));
        let check = row.name.label();
        row.check.update_property(&[gtk::accessible::Property::Label(&check)]);
        row.keep.update_property(&[gtk::accessible::Property::Label(&check)]);
        self.is_filling.set(false);
    }

    fn summed_up(&self, plan: &Plan) -> String {
        let names = self.names.borrow();
        let mut said = Vec::new();
        for end in [End::First, End::Second] {
            let place = &names[end as usize];
            let ((files, size), removed) = (plan.copies(end), plan.removals(end));
            if files > 0 {
                said.push(plural!(
                    files,
                    "{count} file to {place} ({size})",
                    "{count} files to {place} ({size})",
                    count = number(files as u64),
                    size = bytes(size)
                ));
            }
            let folders = plan.folders(end);
            if folders > 0 {
                said.push(plural!(
                    folders,
                    "{count} new folder on {place}",
                    "{count} new folders on {place}",
                    count = number(folders as u64)
                ));
            }
            if removed > 0 {
                said.push(plural!(
                    removed,
                    "{count} item will be deleted from {place}",
                    "{count} items will be deleted from {place}",
                    count = number(removed as u64)
                ));
            }
        }
        let conflicts = plan.conflicts();
        if conflicts > 0 {
            said.push(plural!(
                conflicts,
                "{count} file was changed on both sides and needs a decision",
                "{count} files were changed on both sides and need a decision",
                count = number(conflicts as u64)
            ));
        }
        if said.is_empty() {
            said.push(text!("There is nothing to do."));
        }
        said.join("\n")
    }
}

#[cfg(test)]
pub(crate) fn test_dialog(ui: &Rc<crate::Ui>, dir: &std::path::Path) {
    let server =
        starport_app::SavedServer { host: "sync.example.org".into(), ..Default::default() };
    let connection = ui.app.open(&server).unwrap();
    let place = |folder: &str| (connection.clone(), RemotePath::from(folder));
    let others = vec![place("/srv/backup"), place("/srv/backup/www")];
    let sync = SyncDialog::new(&ui.app, place("/srv/www"), others);
    assert!(!sync.next.is_sensitive(), "there is no folder yet");
    sync.folder.replace(Some(dir.into()));
    sync.other_changed();
    assert!(sync.next.is_sensitive() && sync.local.is_visible());
    assert_eq!(sync.names()[1], "this computer");

    // Folders on the same server go by their own names.
    sync.other.set_selected(1);
    assert!(!sync.local.is_visible());
    assert_eq!(sync.names(), ["“www”", "“backup”"]);
    sync.other.set_selected(2);
    assert_eq!(sync.names(), ["“/srv/www”", "“/srv/backup/www”"]);
    sync.other.set_selected(1);
    sync.mode.set_selected(3);
    assert!(sync.mode() == SyncMode::Mirror { to: End::Second });
    assert!(!sync.conflicts.is_visible());
    sync.other.set_selected(0);
    assert!(sync.mode() == SyncMode::Mirror { to: End::Second }, "that stays as it is");
    sync.excludes.set_text("*.log, cache/");
    assert_eq!(sync.options().excludes, ["*.log", "cache/"]);

    sync.show_result(Err(Error::new(ErrorKind::PermissionDenied, "no <b>way</b>")));
    assert_eq!(sync.result.description().unwrap(), "no &lt;b&gt;way&lt;/b&gt;");
    sync.show(Stage::Working);
    assert!(!sync.dialog.can_close());
    sync.go_back();
    assert!(sync.stage.get() == Stage::Done && sync.dialog.can_close());
    ui.app.close(&connection);
}
