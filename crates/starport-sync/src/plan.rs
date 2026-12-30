//! What to do about the differences. Nothing in here talks to anybody.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    time::{Duration, SystemTime},
};

use starport_core::{Error, ErrorKind, Fingerprint, Metadata, Result, Site, local_name};
use starport_text::text;

use crate::{
    memory::Known,
    scan::{Item, Key, Note, Snapshot, Why, ancestors, parent},
};

/// One of the two folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum End {
    First,
    Second,
}

impl End {
    pub fn other(self) -> Self {
        match self {
            Self::First => Self::Second,
            Self::Second => Self::First,
        }
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Whatever was added, changed, or deleted on either side since the last time also is on the other.
    Both,
    /// Files that are new or newer go to one side. Nothing is deleted there.
    Update { to: End },
    /// One side becomes the same as the other. What only it has is deleted.
    Mirror { to: End },
}

/// What to do about a file that was changed on both sides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Conflicts {
    /// Neither is touched until somebody decides.
    #[default]
    Leave,
    /// If the dates tell.
    KeepNewer,
    Keep(End),
}

#[derive(Debug, Clone)]
pub struct Options {
    pub mode: Mode,
    pub conflicts: Conflicts,
    /// Patterns for what to leave alone on both sides, like `*.log`, `cache/`, or `build/*.o`.
    pub excludes: Vec<String>,
    /// Does not read files to find out whether they are the same if they are of the same size.
    pub trusts_size: bool,
}

impl Options {
    pub fn new(mode: Mode) -> Self {
        Self { mode, conflicts: Conflicts::Leave, excludes: Vec::new(), trusts_size: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    MakeFolder {
        on: End,
    },
    Copy {
        to: End,
    },
    Remove {
        from: End,
    },
    /// Somebody has to say which one to keep, see [`Plan::resolve`].
    Conflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The other side does not have it.
    New,
    /// It is different from what the other side has.
    Changed,
    /// It was changed on one side after it was deleted on the other.
    ChangedAndDeleted,
    /// The file that is replaced is newer, or was changed as well.
    ReplacesNewer,
    /// The other side does not have it any more, or never did.
    Gone,
    ChangedOnBoth,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub(crate) key: Key,
    pub(crate) items: [Option<Item>; 2],
    pub action: Action,
    pub reason: Reason,
    pub is_folder: bool,
    /// Whether to do it, see [`Plan::set`].
    pub is_on: bool,
    /// For something that is to be deleted, what the other side has by a name that only differs in case. Where
    /// that makes no difference, it answers to this one too.
    pub(crate) twin: Option<Metadata>,
}

/// The same for names that only differ in case.
pub(crate) fn folded(key: &[u8]) -> String {
    starport_core::folded_name(&String::from_utf8_lossy(key))
}

impl Step {
    /// Where it is, below the folders.
    pub fn name(&self) -> String {
        String::from_utf8_lossy(&self.key).into_owned()
    }

    /// What a side has now, if it has any.
    pub fn version(&self, end: End) -> Option<Fingerprint> {
        self.items[end.index()].as_ref().map(|item| item.metadata.fingerprint())
    }

    /// How much there is to send.
    pub fn size(&self) -> u64 {
        match self.action {
            Action::Copy { to } => self.version(to.other()).and_then(|v| v.size).unwrap_or(0),
            _ => 0,
        }
    }
}

/// Everything there is to do, see [`compare`](crate::compare).
#[derive(Clone)]
pub struct Plan {
    pub(crate) sites: [Site; 2],
    pub(crate) mode: Mode,
    pub(crate) steps: Vec<Step>,
    pub notes: Vec<Note>,
    /// Files and folders that are the same already.
    pub same: usize,
    /// To be written down along with what is done.
    pub(crate) learned: Vec<(Key, Known)>,
    pub(crate) forgotten: Vec<Key>,
    /// How many files each side has.
    files: [usize; 2],
    pub(crate) is_missing: [bool; 2],
    pub(crate) litter: [HashMap<Key, Vec<Vec<u8>>>; 2],
    /// The names of folders that have others than their key says.
    spelled: [HashMap<Key, Vec<u8>>; 2],
}

/// Whether two files are the same, as far as anybody can tell without reading them.
fn look_same(first: &Fingerprint, second: &Fingerprint) -> Option<bool> {
    let (one, other) = first.size.zip(second.size)?;
    if one != other {
        return Some(false);
    }
    // Downloads get the date of the original. That and the size are all that anybody goes by. Revisions mean
    // nothing elsewhere.
    let [first, second] = [first, second].map(|file| Fingerprint { revision: None, ..*file });
    let is_rounded = first.modified_rounded || second.modified_rounded;
    (!is_rounded && first.is_same_version(&second) == Some(true)).then_some(true)
}

/// The side with the newer file, if the dates tell.
fn newer(files: [&Fingerprint; 2]) -> Option<End> {
    let (first, second) = files[0].modified.zip(files[1].modified)?;
    let is_rounded = files.iter().any(|file| file.modified_rounded);
    // Rounded ones are in the time zone of the server, whichever that is.
    let margin = Duration::from_secs(if is_rounded { 24 * 3600 } else { 2 });
    match first.duration_since(second) {
        Ok(apart) => (apart >= margin).then_some(End::First),
        Err(error) => (error.duration() >= margin).then_some(End::Second),
    }
}

/// Which side has changed since the last time. `None` if that does not show.
fn changes(sites: &[Site; 2], files: [&Fingerprint; 2], known: &Known) -> [Option<bool>; 2] {
    [0, 1].map(|at| match sites[at].is_same_version(&known.versions[at], files[at]) {
        Some(true) if !known.is_settled[at] => None,
        is_same => is_same.map(|is_same| !is_same),
    })
}

/// Whether both have to be read to find out whether they are the same.
fn takes_reading(
    sites: &[Site; 2],
    files: [&Fingerprint; 2],
    known: Option<&Known>,
    options: &Options,
) -> bool {
    if options.trusts_size && files[0].size.is_some() && files[0].size == files[1].size {
        return false;
    }
    if let Some(known) = known {
        // The same date means little if the file was changed again right after it was sent.
        // Two changes at about the same time need not be the same one.
        let changes = changes(sites, files, known);
        let is_clear = !changes.contains(&None) && changes != [Some(true); 2];
        return !is_clear && look_same(files[0], files[1]) != Some(false);
    }
    look_same(files[0], files[1]).is_none()
}

/// Both sides, before anything is decided.
pub(crate) struct Comparison<'a> {
    pub sites: [Site; 2],
    pub snapshots: [Snapshot; 2],
    pub known: &'a HashMap<Key, Known>,
    pub options: &'a Options,
    /// From before the first look at either side.
    pub started: SystemTime,
}

impl Comparison<'_> {
    /// Fails if a folder is not there that should be.
    pub fn check(&self) -> Result<()> {
        let missing = [0, 1].map(|at| self.snapshots[at].is_missing);
        let source = match self.options.mode {
            Mode::Both => None,
            Mode::Update { to } | Mode::Mirror { to } => Some(to.other().index()),
        };
        for at in [0, 1] {
            // Perhaps a disk is not connected. That is not to be taken for everything having been deleted.
            if missing[at] && (missing[1 - at] || source == Some(at) || !self.known.is_empty()) {
                let site = &self.sites[at];
                return Err(Error::new(
                    ErrorKind::NotFound,
                    text!("{site}: this folder does not exist"),
                ));
            }
        }
        Ok(())
    }

    fn known_file(&self, key: &Key) -> Option<&Known> {
        self.known.get(key).filter(|known| !known.is_folder)
    }

    fn files(&self, key: &Key) -> Option<[&Item; 2]> {
        let [first, second] = [0, 1].map(|at| self.snapshots[at].items.get(key));
        let files = [first?, second?];
        (!files.iter().any(|item| item.is_folder())).then_some(files)
    }

    /// The files that nothing but their contents tells apart.
    pub fn unclear(&self) -> Vec<(Key, [Item; 2])> {
        let keys = self.snapshots[0].items.keys();
        let files = keys.filter_map(|key| Some((key, self.files(key)?)));
        files
            .filter(|(key, items)| {
                let versions = items.map(|item| item.metadata.fingerprint());
                self.is_open(key)
                    && takes_reading(
                        &self.sites,
                        versions.each_ref(),
                        self.known_file(key),
                        self.options,
                    )
            })
            .map(|(key, items)| (key.clone(), items.map(Clone::clone)))
            .collect()
    }

    fn is_open(&self, key: &[u8]) -> bool {
        self.snapshots.iter().all(|snapshot| {
            !snapshot.closed.contains_key(key)
                && !ancestors(key).any(|key| snapshot.closed.contains_key(key))
        })
    }

    /// `read` says whether those that were [`unclear`](Self::unclear) are the same, or why they could not be
    /// read.
    pub fn decide(mut self, mut read: HashMap<Key, Result<bool>>) -> Plan {
        let mut notes = BTreeMap::new();
        for snapshot in &self.snapshots {
            for (key, why) in &snapshot.closed {
                notes.entry(key.clone()).or_insert_with(|| why.clone());
            }
        }
        let keys: BTreeSet<Key> =
            self.snapshots.iter().flat_map(|snapshot| snapshot.items.keys().cloned()).collect();
        // Found on the way. As keys that lead there are not always next to each other, they come first.
        for key in &keys {
            let items = [0, 1].map(|at| self.snapshots[at].items.get(key));
            if let [Some(first), Some(second)] = items
                && first.is_folder() != second.is_folder()
            {
                notes.insert(key.clone(), Why::OtherKind);
                self.snapshots[0].closed.insert(key.clone(), Why::OtherKind);
            }
        }
        for key in &keys {
            let is_possible = |at: usize| match &self.sites[at] {
                Site::There(..) => true,
                Site::Here(_) => {
                    let name = key.rsplit(|b| *b == b'/').next().unwrap_or_default();
                    // Names are any bytes on Unix, except for Android.
                    let is_any = cfg!(unix) && !cfg!(target_os = "android");
                    is_any || local_name(name).as_bytes() == name
                }
            };
            let lacks = |at: usize| !self.snapshots[at].items.contains_key(key);
            if self.is_open(key) && [0, 1].into_iter().any(|at| lacks(at) && !is_possible(at)) {
                notes.insert(key.clone(), Why::ImpossibleName);
                self.snapshots[0].closed.insert(key.clone(), Why::ImpossibleName);
            }
        }

        let mut plan = Plan {
            sites: self.sites.clone(),
            mode: self.options.mode,
            steps: Vec::new(),
            notes: Vec::new(),
            same: 0,
            learned: Vec::new(),
            forgotten: Vec::new(),
            files: [0, 1].map(|at| {
                self.snapshots[at].items.values().filter(|item| !item.is_folder()).count()
            }),
            is_missing: [0, 1].map(|at| self.snapshots[at].is_missing),
            litter: Default::default(),
            spelled: [0, 1].map(|at| {
                let items = self.snapshots[at].items.iter();
                let others = items.filter(|(key, item)| item.is_folder() && item.names != **key);
                others.map(|(key, item)| (key.clone(), item.names.clone())).collect()
            }),
        };
        for key in &keys {
            if !self.is_open(key) {
                continue;
            }
            let items = [0, 1].map(|at| self.snapshots[at].items.get(key));
            let step = match items {
                [Some(first), Some(second)] if first.is_folder() => {
                    plan.same += 1;
                    if !self.known.get(key).is_some_and(|known| known.is_folder) {
                        plan.learned.push((key.clone(), Known::folder([first, second])));
                    }
                    None
                }
                [Some(first), Some(second)] => {
                    let read = match read.remove(key).transpose() {
                        Ok(read) => read,
                        Err(error) => {
                            notes.insert(key.clone(), Why::Unreadable(error));
                            continue;
                        }
                    };
                    let files = [first, second].map(|item| item.metadata.fingerprint());
                    let known = self.known_file(key);
                    match self.differ(files.each_ref(), known, read) {
                        Some(changed) => self.settle(files.each_ref(), changed, known.is_some()),
                        None => {
                            plan.same += 1;
                            let is_known = known.is_some_and(|known| {
                                changes(&self.sites, files.each_ref(), known) == [Some(false); 2]
                            });
                            // Size alone can skip a copy, but cannot establish that a later
                            // edit reached the other side. Keep the baseline for deletions.
                            let skipped =
                                self.options.trusts_size && known.is_some() && read.is_none();
                            if !is_known && !skipped {
                                let mut known = Known::file(&self.sites, files, self.started);
                                if read.is_none() && look_same(&files[0], &files[1]) != Some(true) {
                                    // Only the size says so, which not everybody may trust the next time.
                                    known.is_settled = [false; 2];
                                }
                                plan.learned.push((key.clone(), known));
                            }
                            None
                        }
                    }
                }
                [Some(only), None] => self.single(key, only, End::First),
                [None, Some(only)] => self.single(key, only, End::Second),
                [None, None] => None,
            };
            if let Some((action, reason)) = step {
                plan.steps.push(Step {
                    key: key.clone(),
                    items: items.map(|item| item.cloned()),
                    action,
                    reason,
                    is_folder: items.into_iter().flatten().any(Item::is_folder),
                    is_on: action != Action::Conflict,
                    twin: None,
                });
            }
        }
        self.arrange_folders(&mut plan);
        self.find_twins(&mut plan);
        plan.forgotten = self
            .known
            .keys()
            .filter(|key| !keys.contains(*key) && self.is_open(key))
            .cloned()
            .collect();
        // What is excluded does not count as gone, but nobody knows whether it is there.
        plan.notes = notes.into_iter().map(|(key, why)| Note { key, why }).collect();
        plan.litter = self.snapshots.map(|snapshot| snapshot.litter);
        plan
    }

    /// Which sides have changed, or `None` if both are the same.
    fn differ(
        &self,
        files: [&Fingerprint; 2],
        known: Option<&Known>,
        read: Option<bool>,
    ) -> Option<[bool; 2]> {
        let has_same_size = files[0].size.is_some() && files[0].size == files[1].size;
        if read == Some(true) || (self.options.trusts_size && has_same_size) {
            return None;
        }
        let Some(known) = known else {
            return match read.is_none() && look_same(files[0], files[1]) == Some(true) {
                true => None,
                false => Some([true; 2]),
            };
        };
        match changes(&self.sites, files, known) {
            [Some(false), Some(false)] => None,
            // Those that are in doubt did, as something is different.
            changes => Some(changes.map(|changed| changed != Some(false))),
        }
    }

    /// Both sides have a file, and they differ.
    fn settle(
        &self,
        files: [&Fingerprint; 2],
        changed: [bool; 2],
        is_known: bool,
    ) -> Option<(Action, Reason)> {
        let newer = newer(files);
        let copy = |to: End| {
            let is_other_changed = is_known && changed[to.index()];
            let reason = match is_other_changed || newer == Some(to) {
                true => Reason::ReplacesNewer,
                false => Reason::Changed,
            };
            Some((Action::Copy { to }, reason))
        };
        let conflict = match (self.options.conflicts, newer) {
            (Conflicts::Keep(end), _) | (Conflicts::KeepNewer, Some(end)) => {
                Action::Copy { to: end.other() }
            }
            _ => Action::Conflict,
        };
        match (self.options.mode, changed) {
            (Mode::Mirror { to }, _) => copy(to),
            (Mode::Both, [true, false]) => {
                Some((Action::Copy { to: End::Second }, Reason::Changed))
            }
            (Mode::Both, [false, true]) => Some((Action::Copy { to: End::First }, Reason::Changed)),
            (Mode::Both, _) => Some((conflict, Reason::ChangedOnBoth)),
            (Mode::Update { to }, _) if is_known && !changed[to.other().index()] => None,
            (Mode::Update { to }, _) if is_known && !changed[to.index()] => copy(to),
            (Mode::Update { to }, _) if !is_known && newer == Some(to.other()) => copy(to),
            (Mode::Update { to }, _) if !is_known && newer == Some(to) => None,
            // The other way is not up for discussion.
            (Mode::Update { to }, _) => match conflict {
                Action::Copy { to: other } if other != to => None,
                conflict => Some((conflict, Reason::ChangedOnBoth)),
            },
        }
    }

    /// Only one side has it.
    fn single(&self, key: &Key, item: &Item, end: End) -> Option<(Action, Reason)> {
        let to = end.other();
        let create = match item.is_folder() {
            true => Action::MakeFolder { on: to },
            false => Action::Copy { to },
        };
        let known = self.known.get(key).filter(|known| known.is_folder == item.is_folder());
        match self.options.mode {
            Mode::Mirror { to } if to == end => Some((Action::Remove { from: end }, Reason::Gone)),
            Mode::Update { to } if to == end => None,
            Mode::Mirror { .. } | Mode::Update { .. } => Some((create, Reason::New)),
            Mode::Both => Some(match known {
                None => (create, Reason::New),
                Some(known) => {
                    let version = item.metadata.fingerprint();
                    let at = end.index();
                    let is_same = self.sites[at].is_same_version(&known.versions[at], &version);
                    let is_settled = known.is_settled[at] || self.options.trusts_size;
                    if item.is_folder() || (is_settled && is_same == Some(true)) {
                        (Action::Remove { from: end }, Reason::Gone)
                    } else {
                        (create, Reason::ChangedAndDeleted)
                    }
                }
            }),
        }
    }

    fn find_twins(&self, plan: &mut Plan) {
        let is_removal = |step: &Step| matches!(step.action, Action::Remove { .. });
        if !plan.steps.iter().any(is_removal) {
            return;
        }
        let names = self.snapshots.each_ref().map(|snapshot| {
            let items = snapshot.items.iter();
            items.map(|(key, item)| (folded(key), item)).collect::<HashMap<_, _>>()
        });
        for step in &mut plan.steps {
            if let Action::Remove { from } = step.action {
                let twin = names[from.other().index()].get(&folded(&step.key));
                step.twin = twin.map(|item| item.metadata.clone());
            }
        }
    }

    /// Folders stay for as long as there is something in them, and are there before anything gets into them.
    fn arrange_folders(&self, plan: &mut Plan) {
        let steps: HashMap<Key, Action> =
            plan.steps.iter().map(|step| (step.key.clone(), step.action)).collect();
        let above = |key: &[u8]| ancestors(key).map(<[u8]>::to_vec).collect::<Vec<_>>();
        let mut stays: [HashSet<Key>; 2] = Default::default();
        let mut needed: [HashSet<Key>; 2] = Default::default();
        for end in [End::First, End::Second] {
            let (at, snapshot) = (end.index(), &self.snapshots[end.index()]);
            for (key, item) in &snapshot.items {
                let is_removed = steps.get(key) == Some(&Action::Remove { from: end });
                if !is_removed || !self.is_open(key) {
                    stays[at].extend(above(key));
                    if item.is_folder() {
                        stays[at].insert(key.clone());
                    }
                }
            }
            for key in &snapshot.kept {
                stays[at].insert(key.clone());
                stays[at].extend(above(key));
            }
            snapshot.closed.keys().for_each(|key| stays[at].extend(above(key)));
        }
        for (key, action) in &steps {
            if let Action::Copy { to } | Action::MakeFolder { on: to } = action {
                needed[to.index()].extend(above(key));
            }
        }
        plan.steps.retain_mut(|step| {
            let Action::Remove { from } = step.action else { return true };
            if !step.is_folder || !stays[from.index()].contains(&step.key) {
                return true;
            }
            let on = from.other();
            step.action = Action::MakeFolder { on };
            step.reason = Reason::ChangedAndDeleted;
            needed[on.index()].contains(&step.key)
        });
    }
}

impl Plan {
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// Decides about a conflict. With `None`, both files stay as they are. Also changes the direction of
    /// anything else that both sides have, but only one side ever changes with an update or a mirror: to keep
    /// what is there, the step is turned off.
    pub fn resolve(&mut self, index: usize, keep: Option<End>) {
        let step = &mut self.steps[index];
        if step.items.iter().any(Option::is_none) {
            return;
        }
        (step.action, step.is_on) = match (keep, self.mode) {
            (None, _) => (Action::Conflict, false),
            (Some(end), Mode::Update { to } | Mode::Mirror { to }) => {
                (Action::Copy { to }, end != to)
            }
            (Some(end), Mode::Both) => (Action::Copy { to: end.other() }, true),
        };
    }

    /// Whether to carry out a step. Others that are of no use without it, or that it needs, follow along:
    /// nothing gets into a folder that is not created, and only empty folders can be deleted.
    pub fn set(&mut self, index: usize, is_on: bool) {
        let (key, action) = (self.steps[index].key.clone(), self.steps[index].action);
        if action == Action::Conflict {
            return;
        }
        self.steps[index].is_on = is_on;
        let is_removal = matches!(action, Action::Remove { .. });
        // Down from folders that are created no more, or deleted after all, and up the other way around.
        let goes_down = is_removal == is_on;
        let above: HashSet<Key> = ancestors(&key).map(<[u8]>::to_vec).collect();
        for step in &mut self.steps {
            let is_related = match goes_down {
                true => ancestors(&step.key).any(|other| other == key),
                false => above.contains(&step.key),
            };
            let is_removed = matches!(step.action, Action::Remove { .. });
            if is_related && step.action != Action::Conflict && is_removed == is_removal {
                step.is_on = is_on;
            }
        }
    }

    fn going_on(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|step| step.is_on && step.action != Action::Conflict)
    }

    /// Whether there is anything to do.
    pub fn is_empty(&self) -> bool {
        self.going_on().next().is_none() && self.is_missing == [false; 2]
    }

    /// Whether the folder itself has to be created on a side.
    pub fn is_missing(&self, on: End) -> bool {
        self.is_missing[on.index()]
    }

    /// How many folders are created on a side.
    pub fn folders(&self, on: End) -> usize {
        let folders = self.going_on().filter(|step| step.action == Action::MakeFolder { on });
        folders.count() + usize::from(self.is_missing(on))
    }

    /// How many files go to a side, and how large they are.
    pub fn copies(&self, to: End) -> (usize, u64) {
        let copies = self.going_on().filter(|step| step.action == Action::Copy { to });
        copies.fold((0, 0), |(count, size), step| (count + 1, size + step.size()))
    }

    /// How many files and folders are deleted on a side.
    pub fn removals(&self, from: End) -> usize {
        self.going_on().filter(|step| step.action == Action::Remove { from }).count()
    }

    pub fn conflicts(&self) -> usize {
        self.steps.iter().filter(|step| step.action == Action::Conflict).count()
    }

    /// The side that loses all of its files, or most of them if there are more than a few. More often than not, that is
    /// because a disk is not connected, or because somebody has picked the wrong folder.
    pub fn is_drastic(&self) -> Option<End> {
        [End::First, End::Second].into_iter().find(|end| {
            let removed = self
                .going_on()
                .filter(|step| !step.is_folder && step.action == Action::Remove { from: *end });
            let (removed, all) = (removed.count(), self.files[end.index()]);
            removed > 0 && (removed == all || (removed >= 5 && removed * 2 > all))
        })
    }

    /// What something that a side does not have yet is to be called there. The folders that it is in may
    /// be spelled in another way there than on the other side.
    pub(crate) fn names(&self, key: &[u8], end: End) -> Vec<u8> {
        let known = ancestors(key)
            .find_map(|folder| Some((folder, self.spelled[end.index()].get(folder)?)));
        match known {
            Some((folder, names)) => [names, &key[folder.len()..]].concat(),
            None => key.to_vec(),
        }
    }

    /// The folders on a side in which something may be different once this was carried out.
    pub fn touched(&self, end: End) -> Vec<Site> {
        let is_there = |step: &&Step| match step.action {
            Action::MakeFolder { on: at }
            | Action::Copy { to: at }
            | Action::Remove { from: at } => at == end,
            Action::Conflict => false,
        };
        let names = |step: &Step| match &step.items[end.index()] {
            Some(item) => item.names.clone(),
            None => self.names(&step.key, end),
        };
        let folder = |step| parent(&names(step)).unwrap_or_default().to_vec();
        let folders: BTreeSet<_> = self.going_on().filter(is_there).map(folder).collect();
        let mut folders: Vec<_> =
            folders.into_iter().map(|names| self.site(end).join(&names)).collect();
        if self.is_missing(end) {
            // Where the folder itself is going to show up.
            folders.extend(match self.site(end) {
                Site::Here(path) => path.parent().map(|parent| Site::Here(parent.into())),
                Site::There(session, path) => Some(Site::There(session.clone(), path.parent())),
            });
        }
        folders
    }

    pub fn site(&self, end: End) -> &Site {
        &self.sites[end.index()]
    }
}

#[cfg(test)]
mod tests {
    use starport_core::EntryKind;

    use super::*;

    const TO_FIRST: Action = Action::Copy { to: End::First };
    const TO_SECOND: Action = Action::Copy { to: End::Second };
    const FROM_FIRST: Action = Action::Remove { from: End::First };
    const FROM_SECOND: Action = Action::Remove { from: End::Second };

    fn file(size: u64, at: u64) -> Metadata {
        let modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + at));
        Metadata { size: Some(size), modified, ..Metadata::new(EntryKind::File) }
    }

    fn folder() -> Metadata {
        Metadata::new(EntryKind::Directory)
    }

    fn snapshot(items: &[(&str, Metadata)]) -> Snapshot {
        let item = |(name, metadata): &(&str, Metadata)| {
            let names = name.as_bytes().to_vec();
            (names.clone(), Item { names, metadata: metadata.clone() })
        };
        Snapshot { items: items.iter().map(item).collect(), ..Snapshot::default() }
    }

    fn known(items: &[(&str, [Metadata; 2])]) -> HashMap<Key, Known> {
        let known = |(name, versions): &(&str, [Metadata; 2])| {
            let is_folder = versions[0].kind == EntryKind::Directory;
            let versions = versions.each_ref().map(Metadata::fingerprint);
            (name.as_bytes().to_vec(), Known { is_folder, versions, is_settled: [true; 2] })
        };
        items.iter().map(known).collect()
    }

    fn sites() -> [Site; 2] {
        ["one", "two"].map(|path| Site::Here(path.into()))
    }

    fn plan(
        options: &Options,
        snapshots: [Snapshot; 2],
        known: &HashMap<Key, Known>,
        read: &[(&str, bool)],
    ) -> Plan {
        let comparison =
            Comparison { sites: sites(), snapshots, known, options, started: SystemTime::now() };
        comparison.check().unwrap();
        let unclear: Vec<_> = comparison.unclear().into_iter().map(|(key, _)| key).collect();
        let read: HashMap<Key, _> =
            read.iter().map(|(name, same)| (name.as_bytes().to_vec(), Ok(*same))).collect();
        assert!(unclear.iter().all(|key| read.contains_key(key)), "{unclear:?}");
        assert_eq!(unclear.len(), read.len());
        comparison.decide(read)
    }

    fn said(plan: &Plan) -> Vec<(String, Action)> {
        plan.steps.iter().map(|step| (step.name(), step.action)).collect()
    }

    fn expect(plan: &Plan, expected: &[(&str, Action)]) {
        let expected: Vec<_> =
            expected.iter().map(|(name, action)| (name.to_string(), *action)).collect();
        assert_eq!(said(plan), expected);
    }

    const MAKE_SECOND: Action = Action::MakeFolder { on: End::Second };

    #[test]
    fn changes_go_both_ways() {
        let same = [file(1, 0), file(1, 500)];
        let known = known(&[
            ("same", same.clone()),
            ("mine", same.clone()),
            ("theirs", same.clone()),
            ("both", same.clone()),
            ("gone-here", same.clone()),
            ("gone-there", same.clone()),
            ("back", same.clone()),
            ("gone", same.clone()),
        ]);
        let first = snapshot(&[
            ("same", file(1, 0)),
            ("mine", file(2, 900)),
            ("theirs", file(1, 0)),
            ("both", file(2, 900)),
            ("gone-there", file(1, 0)),
            ("back", file(2, 900)),
            ("new", file(3, 0)),
        ]);
        let second = snapshot(&[
            ("same", file(1, 500)),
            ("mine", file(1, 500)),
            ("theirs", file(2, 100)),
            ("both", file(3, 901)),
            ("gone-here", file(1, 500)),
        ]);
        let plan = plan(&Options::new(Mode::Both), [first, second], &known, &[]);
        expect(
            &plan,
            &[
                ("back", TO_SECOND),
                ("both", Action::Conflict),
                ("gone-here", FROM_SECOND),
                ("gone-there", FROM_FIRST),
                ("mine", TO_SECOND),
                ("new", TO_SECOND),
                ("theirs", TO_FIRST),
            ],
        );
        assert_eq!(plan.steps[0].reason, Reason::ChangedAndDeleted);
        assert_eq!((plan.same, plan.conflicts()), (1, 1));
        assert_eq!(plan.forgotten, [b"gone".to_vec()]);
        assert!(plan.learned.is_empty());
    }

    #[test]
    fn nothing_is_deleted_the_first_time() {
        let first = snapshot(&[("a", file(1, 0)), ("x", folder()), ("x/b", file(1, 0))]);
        let second = snapshot(&[("c", file(1, 0))]);
        let plan = plan(&Options::new(Mode::Both), [first, second], &HashMap::new(), &[]);
        expect(&plan, &[("a", TO_SECOND), ("c", TO_FIRST), ("x", MAKE_SECOND), ("x/b", TO_SECOND)]);
    }

    #[test]
    fn files_are_read_if_nothing_else_tells() {
        let sides = || {
            [
                snapshot(&[("dates", file(1, 0)), ("same", file(1, 0)), ("other", file(1, 9))]),
                snapshot(&[("dates", file(1, 0)), ("same", file(1, 500)), ("other", file(1, 500))]),
            ]
        };
        let none = HashMap::new();
        let options = Options::new(Mode::Both);
        let read = [("same", true), ("other", false)];
        let result = plan(&options, sides(), &none, &read);
        expect(&result, &[("other", Action::Conflict)]);
        assert_eq!(result.learned.len(), 2);
        // Those who do not want that can say so.
        let options = Options { trusts_size: true, ..options };
        let result = plan(&options, sides(), &none, &[]);
        assert!(result.steps.is_empty());
        // But they may think otherwise the next time.
        let trusted: HashMap<_, _> = result.learned.into_iter().collect();
        assert_eq!(trusted[&b"dates"[..]].is_settled, [true; 2]);
        let gone = || [snapshot(&[]), snapshot(&[("other", file(1, 500))])];
        expect(&plan(&options, gone(), &trusted, &[]), &[("other", FROM_SECOND)]);
        let options = Options::new(Mode::Both);
        expect(&plan(&options, gone(), &trusted, &[]), &[("other", TO_FIRST)]);
        expect(&plan(&options, sides(), &trusted, &read), &[("other", Action::Conflict)]);

        // A date that is off by a second is another one, and two changes are not the same because of one.
        let near = || [snapshot(&[("a", file(1, 0))]), snapshot(&[("a", file(1, 1))])];
        expect(&plan(&options, near(), &none, &[("a", false)]), &[("a", Action::Conflict)]);
        let before = known(&[("a", [file(1, 700), file(1, 800)])]);
        expect(&plan(&options, near(), &before, &[("a", false)]), &[("a", Action::Conflict)]);

        // A file that was changed right after it was sent looks the same.
        let mut known = known(&[("a", [file(1, 0), file(1, 500)])]);
        known.get_mut(&b"a"[..]).unwrap().is_settled = [false; 2];
        let sides = || [snapshot(&[("a", file(1, 0))]), snapshot(&[("a", file(1, 500))])];
        let options = Options::new(Mode::Both);
        assert!(plan(&options, sides(), &known, &[("a", true)]).steps.is_empty());
        expect(&plan(&options, sides(), &known, &[("a", false)]), &[("a", Action::Conflict)]);
        // Nor is it deleted.
        let sides = [snapshot(&[("a", file(1, 0))]), snapshot(&[])];
        expect(&plan(&options, sides, &known, &[]), &[("a", TO_SECOND)]);
    }

    #[test]
    fn mirrors_make_one_side_like_the_other() {
        let sides = || {
            [
                snapshot(&[("a", file(1, 0)), ("b", file(1, 0)), ("x", folder())]),
                snapshot(&[
                    ("a", file(2, 900)),
                    ("c", file(1, 0)),
                    ("y", folder()),
                    ("y/z", file(1, 0)),
                ]),
            ]
        };
        let none = HashMap::new();
        let to_second = plan(&Options::new(Mode::Mirror { to: End::Second }), sides(), &none, &[]);
        expect(
            &to_second,
            &[
                ("a", TO_SECOND),
                ("b", TO_SECOND),
                ("c", FROM_SECOND),
                ("x", MAKE_SECOND),
                ("y", FROM_SECOND),
                ("y/z", FROM_SECOND),
            ],
        );
        assert_eq!(to_second.steps[0].reason, Reason::ReplacesNewer);
        assert_eq!(to_second.removals(End::Second), 3);
        assert_eq!(to_second.is_drastic(), None);
        let to_first = plan(&Options::new(Mode::Mirror { to: End::First }), sides(), &none, &[]);
        assert_eq!(to_first.steps[0].reason, Reason::Changed);
        assert_eq!(to_first.removals(End::First), 2);

        // Whatever happened to the first side, it hardly is what anybody wants.
        let sides = [snapshot(&[]), snapshot(&[("a", file(1, 0))])];
        let plan = plan(&Options::new(Mode::Mirror { to: End::Second }), sides, &none, &[]);
        assert_eq!(plan.is_drastic(), Some(End::Second));
    }

    #[test]
    fn updates_neither_delete_nor_replace_what_is_newer() {
        let sides = || {
            [
                snapshot(&[("a", file(1, 0)), ("b", file(1, 0)), ("n", file(1, 900))]),
                snapshot(&[("a", file(2, 900)), ("c", file(1, 0)), ("n", file(2, 0))]),
            ]
        };
        let options = Options::new(Mode::Update { to: End::Second });
        let result = plan(&options, sides(), &HashMap::new(), &[]);
        expect(&result, &[("b", TO_SECOND), ("n", TO_SECOND)]);
        // What was changed since counts for more than the dates.
        let known = known(&[("a", [file(3, 0), file(2, 900)]), ("n", [file(1, 900), file(3, 0)])]);
        expect(&plan(&options, sides(), &known, &[]), &[("a", TO_SECOND), ("b", TO_SECOND)]);
    }

    #[test]
    fn conflicts_can_be_decided_beforehand_or_later() {
        let sides = || [snapshot(&[("a", file(1, 0))]), snapshot(&[("a", file(2, 900))])];
        let none = HashMap::new();
        for (conflicts, expected) in [
            (Conflicts::Leave, Action::Conflict),
            (Conflicts::KeepNewer, TO_FIRST),
            (Conflicts::Keep(End::First), TO_SECOND),
        ] {
            let options = Options { conflicts, ..Options::new(Mode::Both) };
            expect(&plan(&options, sides(), &none, &[]), &[("a", expected)]);
        }
        let mut plan = plan(&Options::new(Mode::Both), sides(), &none, &[]);
        assert!(plan.is_empty());
        plan.set(0, true);
        assert!(plan.is_empty(), "nobody has decided");
        plan.resolve(0, Some(End::Second));
        assert_eq!(plan.copies(End::First), (1, 2));
        plan.resolve(0, None);
        assert!(plan.is_empty());
    }

    #[test]
    fn losing_most_files_is_drastic() {
        // As if the server had other files all of a sudden.
        for (all, left, is_drastic) in [(5, 1, false), (6, 1, true), (20, 1, true), (20, 10, false)]
        {
            let names: Vec<String> = (0..all).map(|name| name.to_string()).collect();
            let files: Vec<_> = names.iter().map(|name| (name.as_str(), file(1, 0))).collect();
            let known: Vec<_> =
                names.iter().map(|name| (name.as_str(), [file(1, 0), file(1, 0)])).collect();
            let sides = [snapshot(&files), snapshot(&files[..left])];
            let plan = plan(&Options::new(Mode::Both), sides, &self::known(&known), &[]);
            assert_eq!(plan.removals(End::First), all - left);
            assert_eq!(plan.is_drastic(), is_drastic.then_some(End::First), "{left} of {all}");
        }
    }

    #[test]
    fn a_new_folder_shows_up_in_the_one_around_it() {
        let sides = [snapshot(&[]), snapshot(&[])];
        let mut plan = plan(&Options::new(Mode::Both), sides, &HashMap::new(), &[]);
        assert!(plan.touched(End::Second).is_empty());
        plan.is_missing[1] = true;
        let around = match plan.site(End::Second) {
            Site::Here(path) => path.parent().unwrap().display().to_string(),
            Site::There(_, path) => path.parent().to_string(),
        };
        let touched = plan.touched(End::Second);
        assert_eq!(touched.iter().map(Site::to_string).collect::<Vec<_>>(), [around]);
        assert!(plan.touched(End::First).is_empty());
    }

    #[test]
    fn decisions_never_change_the_side_that_is_only_read() {
        let sides = [snapshot(&[("a", file(1, 0))]), snapshot(&[("a", file(2, 0))])];
        let options = Options::new(Mode::Update { to: End::Second });
        let mut plan = plan(&options, sides, &HashMap::new(), &[]);
        expect(&plan, &[("a", Action::Conflict)]);
        plan.resolve(0, Some(End::Second));
        assert!(plan.is_empty(), "both stay as they are");
        assert_eq!((plan.conflicts(), plan.copies(End::First)), (0, (0, 0)));
        plan.resolve(0, Some(End::First));
        assert_eq!(plan.copies(End::Second), (1, 1));
        plan.resolve(0, None);
        assert_eq!((plan.is_empty(), plan.conflicts()), (true, 1));
    }

    #[test]
    fn folders_stay_while_there_is_something_in_them() {
        let both = [folder(), folder()];
        let same = [file(1, 0), file(1, 500)];
        let known = known(&[
            ("x", both.clone()),
            ("x/y", both.clone()),
            ("x/y/old", same.clone()),
            ("x/y/changed", same.clone()),
            ("z", both.clone()),
            ("z/old", same.clone()),
            ("e", both.clone()),
        ]);
        let first = snapshot(&[
            ("x", folder()),
            ("x/y", folder()),
            ("x/y/old", file(1, 0)),
            ("x/y/changed", file(5, 900)),
            ("z", folder()),
            ("z/old", file(1, 0)),
            ("e", folder()),
        ]);
        // There is something excluded in that one.
        let first = Snapshot { kept: HashSet::from([b"e".to_vec()]), ..first };
        let plan = plan(&Options::new(Mode::Both), [first, snapshot(&[])], &known, &[]);
        expect(
            &plan,
            &[
                ("x", MAKE_SECOND),
                ("x/y", MAKE_SECOND),
                ("x/y/changed", TO_SECOND),
                ("x/y/old", FROM_FIRST),
                ("z", FROM_FIRST),
                ("z/old", FROM_FIRST),
            ],
        );
    }

    #[test]
    fn what_could_not_be_looked_into_is_not_missing() {
        let same = [file(1, 0), file(1, 500)];
        let known = known(&[("x", [folder(), folder()]), ("x/a", same.clone())]);
        let first = snapshot(&[("x", folder()), ("x/a", file(1, 0)), ("x/new", file(1, 0))]);
        let denied = || Why::Unreadable(Error::new(ErrorKind::PermissionDenied, "no"));
        for mode in [Mode::Both, Mode::Mirror { to: End::First }, Mode::Mirror { to: End::Second }]
        {
            let closed = BTreeMap::from([(b"x".to_vec(), denied())]);
            let first = Snapshot { items: first.items.clone(), ..Snapshot::default() };
            let sides = [first, Snapshot { closed, ..Snapshot::default() }];
            let plan = plan(&Options::new(mode), sides, &known, &[]);
            assert!(plan.steps.is_empty() && plan.forgotten.is_empty(), "{mode:?}");
            assert_eq!(plan.notes.len(), 1);
        }
    }

    #[test]
    fn a_file_does_not_take_the_place_of_a_folder() {
        let first = snapshot(&[("a", file(1, 0)), ("b", folder())]);
        let second = snapshot(&[("a", folder()), ("a/x", file(1, 0)), ("b", folder())]);
        let mode = Mode::Mirror { to: End::Second };
        let plan = plan(&Options::new(mode), [first, second], &HashMap::new(), &[]);
        assert!(plan.steps.is_empty());
        assert!(matches!(&plan.notes[..], [Note { why: Why::OtherKind, .. }]));
    }

    #[test]
    fn a_folder_that_was_there_before_has_to_be_there() {
        let missing = || Snapshot { is_missing: true, ..Snapshot::default() };
        let full = || snapshot(&[("a", file(1, 0))]);
        let check = |mode, snapshots, known: &HashMap<Key, Known>| {
            let options = Options::new(mode);
            Comparison {
                sites: sites(),
                snapshots,
                known,
                options: &options,
                started: SystemTime::now(),
            }
            .check()
            .is_ok()
        };
        let none = HashMap::new();
        assert!(check(Mode::Both, [full(), missing()], &none));
        assert!(check(Mode::Mirror { to: End::Second }, [full(), missing()], &none));
        assert!(!check(Mode::Mirror { to: End::First }, [full(), missing()], &none));
        assert!(!check(Mode::Both, [missing(), missing()], &none));
        let known = known(&[("a", [file(1, 0), file(1, 0)])]);
        assert!(!check(Mode::Both, [full(), missing()], &known));
    }

    #[test]
    fn steps_that_depend_on_each_other_are_chosen_together() {
        let first = snapshot(&[("x", folder()), ("x/y", folder()), ("x/y/a", file(1, 0))]);
        let second = snapshot(&[("z", folder()), ("z/b", file(1, 0)), ("z/c", file(1, 0))]);
        let mode = Mode::Mirror { to: End::Second };
        let mut plan = plan(&Options::new(mode), [first, second], &HashMap::new(), &[]);
        let on = |plan: &Plan| {
            let on = plan.steps.iter().filter(|step| step.is_on);
            on.map(Step::name).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(on(&plan), "x x/y x/y/a z z/b z/c");
        plan.set(1, false);
        assert_eq!(on(&plan), "x z z/b z/c");
        plan.set(2, true);
        assert_eq!(on(&plan), "x x/y x/y/a z z/b z/c");
        // A folder can only go once it is empty.
        plan.set(4, false);
        assert_eq!(on(&plan), "x x/y x/y/a z/c");
        plan.set(3, true);
        assert_eq!(on(&plan), "x x/y x/y/a z z/b z/c");
    }
}
