use std::{
    collections::{BTreeMap, HashSet},
    sync::Mutex,
    time::{Duration, Instant},
};

use futures_util::{TryStreamExt, stream};
use starport_core::{Error, ErrorKind, Exchange, Problem, Progress, Result, Site, check_apart};
use starport_text::text;

use crate::{
    Action, End, Meter, Mode, Pair, Plan, Step,
    compare::stops_everything,
    memory::Known,
    plan::folded,
    scan::{Key, ancestors},
};

/// Folders that are created or deleted at the same time.
const FOLDERS: usize = 8;
/// What is not written down yet is compared again the next time, if this is interrupted.
const MOST_UNSAVED: usize = 256;
const SAVE_AFTER: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub copied: usize,
    /// Folders that were created.
    pub created: usize,
    pub removed: usize,
    /// What was left out, and why. The next time, it is tried again.
    pub problems: Vec<Problem>,
}

/// `None` if neither side has it any more.
type Change = (Key, Option<Known>);

/// Writes down what is the same now, every now and then and at the end, whichever way that comes.
struct Notes<'a> {
    pair: &'a Pair,
    unsaved: Mutex<(Vec<Change>, Instant)>,
}

impl<'a> Notes<'a> {
    fn new(pair: &'a Pair) -> Self {
        Self { pair, unsaved: Mutex::new((Vec::new(), Instant::now())) }
    }

    fn add(&self, key: &Key, known: Option<Known>) -> Result<()> {
        let mut unsaved = self.unsaved.lock().unwrap();
        unsaved.0.push((key.clone(), known));
        if unsaved.0.len() < MOST_UNSAVED && unsaved.1.elapsed() < SAVE_AFTER {
            return Ok(());
        }
        unsaved.1 = Instant::now();
        self.pair.note(&std::mem::take(&mut unsaved.0))
    }

    fn save(&self) -> Result<()> {
        self.pair.note(&std::mem::take(&mut self.unsaved.lock().unwrap().0))
    }
}

impl Drop for Notes<'_> {
    fn drop(&mut self) {
        // It was cancelled, or went wrong.
        let unsaved = std::mem::take(&mut self.unsaved.lock().unwrap().0);
        if !unsaved.is_empty() {
            let _ = self.pair.note(&unsaved);
        }
    }
}

struct Work<'a> {
    plan: &'a Plan,
    exchange: Exchange,
    notes: Notes<'a>,
    meter: &'a Meter,
    report: Mutex<Report>,
    /// Folders that could not be created. What belongs in there is not even tried.
    failed: Mutex<HashSet<Key>>,
    /// What could not be put on a side, see [`Work::is_blocked`].
    blocked: Mutex<HashSet<(End, String)>>,
}

/// Carries out those steps of a plan that are on. If it fails or is dropped half way through, what was done
/// is remembered, and comparing again finds the rest.
pub async fn apply(plan: &Plan, pair: &Pair, meter: &Meter) -> Result<Report> {
    let steps = || plan.steps.iter().filter(|step| step.is_on);
    let copies: Vec<_> =
        steps().filter(|step| matches!(step.action, Action::Copy { .. })).collect();
    let removals: Vec<_> =
        steps().filter(|step| matches!(step.action, Action::Remove { .. })).collect();
    let size = copies.iter().map(|step| step.size()).sum();
    meter.expect((copies.len() + removals.len()) as u64, size);

    let work = Work {
        plan,
        exchange: Exchange::open(plan.sites.each_ref()).await?,
        notes: Notes::new(pair),
        meter,
        report: Mutex::default(),
        failed: Mutex::default(),
        blocked: Mutex::default(),
    };
    for end in [End::First, End::Second] {
        if plan.is_missing[end.index()] {
            work.exchange.make_folder(end.index(), plan.site(end)).await?;
            work.report.lock().unwrap().created += 1;
        }
    }
    // Each time, as links on a server may lead elsewhere by now.
    if !plan.is_empty() {
        // Nothing is written to the side that is only read, so it is fine if that is not possible.
        let source = match plan.mode {
            Mode::Both => None,
            Mode::Update { to } | Mode::Mirror { to } => Some(to.other().index()),
        };
        if let Err(error) = check_apart(plan.sites.each_ref(), source).await {
            for end in [End::First, End::Second] {
                if plan.is_missing[end.index()] {
                    // It is only there since a moment ago, and would only be in the way.
                    let _ = work.exchange.remove_folder(plan.site(end)).await;
                }
            }
            return Err(error);
        }
    }
    for key in &plan.forgotten {
        work.notes.add(key, None)?;
    }
    for (key, known) in &plan.learned {
        work.notes.add(key, Some(known.clone()))?;
    }

    let folders = steps().filter(|step| matches!(step.action, Action::MakeFolder { .. }));
    for (_, level) in by_depth(folders) {
        stream::iter(level.into_iter().map(Ok))
            .try_for_each_concurrent(FOLDERS, |step| work.make_folder(step))
            .await?;
    }
    stream::iter(copies.into_iter().map(Ok))
        .try_for_each_concurrent(work.exchange.concurrency(), |step| work.copy(step))
        .await?;
    // Only now, so that whatever was moved is in its new place already.
    let (folders, files): (Vec<_>, Vec<_>) = removals.into_iter().partition(|step| step.is_folder);
    stream::iter(files.into_iter().map(Ok))
        .try_for_each_concurrent(work.exchange.concurrency(), |step| work.remove(step))
        .await?;
    for (_, level) in by_depth(folders.into_iter()).into_iter().rev() {
        stream::iter(level.into_iter().map(Ok))
            .try_for_each_concurrent(FOLDERS, |step| work.remove(step))
            .await?;
    }
    work.notes.save()?;
    Ok(std::mem::take(&mut *work.report.lock().unwrap()))
}

fn by_depth<'a>(steps: impl Iterator<Item = &'a Step>) -> BTreeMap<usize, Vec<&'a Step>> {
    let mut levels = BTreeMap::<_, Vec<_>>::new();
    for step in steps {
        levels.entry(ancestors(&step.key).count()).or_default().push(step);
    }
    levels
}

impl Work<'_> {
    /// Notes the error and carries on, unless it affects everything else too.
    fn tolerate<T>(&self, step: &Step, result: Result<T>) -> Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if stops_everything(&error) => Err(error),
            Err(error) => {
                let problem = Problem { path: step.name(), error };
                self.report.lock().unwrap().problems.push(problem);
                Ok(None)
            }
        }
    }

    /// Whether the folder that it is in could not be created, which was reported already.
    fn is_lost(&self, key: &[u8]) -> bool {
        let failed = self.failed.lock().unwrap();
        !failed.is_empty() && ancestors(key).any(|key| failed.contains(key))
    }

    /// Where something is on a side, or belongs. The folders that it is in may be spelled in another way there,
    /// as far as accents are concerned.
    fn place(&self, step: &Step, end: End) -> Site {
        let site = self.plan.site(end);
        match &step.items[end.index()] {
            Some(item) => site.join(&item.names),
            None => site.join(&self.plan.names(&step.key, end)),
        }
    }

    async fn make_folder(&self, step: &Step) -> Result<()> {
        let Action::MakeFolder { on } = step.action else { return Ok(()) };
        if self.is_lost(&step.key) {
            return Ok(());
        }
        // If there is one by now, or one whose name differs only in case where that makes no difference,
        // then nobody has compared what is in it.
        let made = self.exchange.make_folder(on.index(), &self.place(step, on)).await;
        if self.tolerate(step, made)?.is_none() {
            self.failed.lock().unwrap().insert(step.key.clone());
            self.block(step, on);
            return Ok(());
        }
        self.report.lock().unwrap().created += 1;
        let item = step.items[on.other().index()].as_ref().expect("one side has it");
        self.notes.add(&step.key, Some(Known::folder([item, item])))
    }

    async fn copy(&self, step: &Step) -> Result<()> {
        let Action::Copy { to } = step.action else { return Ok(()) };
        if self.is_lost(&step.key) {
            return Ok(());
        }
        self.meter.begin(step.name());
        let item = step.items[to.other().index()].as_ref().expect("one side has it");
        let share = self.meter.share(step.size());
        let progress = |now: Progress| share.update(now.transferred);
        let sent = self
            .exchange
            .send(
                to.index(),
                &self.place(step, to.other()),
                &self.place(step, to),
                &item.metadata,
                step.version(to).as_ref(),
                progress,
            )
            .await;
        let sent = self.tolerate(step, sent)?;
        share.finish();
        let Some(sent) = sent else {
            self.block(step, to);
            return Ok(());
        };
        self.report.lock().unwrap().copied += 1;
        let mut known = Known {
            is_folder: false,
            versions: [sent.source, sent.stored],
            is_settled: [
                sent.is_settled,
                !sent.stored.modified_rounded
                    || sent.stored.is_settled(std::time::SystemTime::now()),
            ],
        };
        if to == End::First {
            known.versions.reverse();
            known.is_settled.reverse();
        }
        self.notes.add(&step.key, Some(known))
    }

    /// Something could not be put on a side.
    fn block(&self, step: &Step, on: End) {
        self.blocked.lock().unwrap().insert((on, folded(&step.key)));
    }

    /// Whether this may be what is in the way of something that could not be put there, as its name only
    /// differs in case. Without it, there would be neither. That was reported already.
    fn is_blocked(&self, key: &[u8], on: End) -> bool {
        let blocked = self.blocked.lock().unwrap();
        !blocked.is_empty()
            && std::iter::once(key)
                .chain(ancestors(key))
                .any(|key| blocked.contains(&(on, folded(key))))
    }

    /// Fails if a side has something by now that is to be deleted on the other because it was gone.
    async fn check_gone(&self, step: &Step, end: End) -> Result<()> {
        let place = self.place(step, end);
        let Some(found) = self.exchange.find(end.index(), &place).await? else { return Ok(()) };
        // Or it is something else that answers to that name as well.
        let is_twin = step.twin.as_ref().is_some_and(|twin| {
            let versions = [found.fingerprint(), twin.fingerprint()];
            found.kind == twin.kind
                && (step.is_folder
                    || self.plan.site(end).is_same_version(&versions[0], &versions[1])
                        == Some(true))
        });
        if is_twin {
            return Ok(());
        }
        Err(Error::new(ErrorKind::RemoteChanged, text!("{place} is there again")))
    }

    async fn remove(&self, step: &Step) -> Result<()> {
        let Action::Remove { from } = step.action else { return Ok(()) };
        if self.is_blocked(&step.key, from) {
            self.meter.share(0).finish();
            return Ok(());
        }
        self.meter.begin(step.name());
        let place = self.place(step, from);
        let remove = async {
            self.check_gone(step, from.other()).await?;
            match step.version(from) {
                Some(version) if !step.is_folder => {
                    self.exchange.remove_file(from.index(), &place, &version).await
                }
                _ => {
                    self.remove_litter(step, from).await;
                    self.exchange.remove_folder(&place).await
                }
            }
        };
        let removed = self.tolerate(step, remove.await)?;
        self.meter.share(0).finish();
        if removed.is_some() {
            self.report.lock().unwrap().removed += 1;
            self.notes.add(&step.key, None)?;
        }
        Ok(())
    }

    /// Nobody would understand why a folder that looks empty cannot be deleted.
    async fn remove_litter(&self, step: &Step, from: End) {
        let litter = self.plan.litter[from.index()].get(&step.key);
        for names in litter.into_iter().flatten() {
            let _ = match self.plan.site(from).join(names) {
                Site::Here(path) => std::fs::remove_file(path).map_err(drop),
                Site::There(session, path) => session.remove_file(&path).await.map_err(drop),
            };
        }
    }
}
