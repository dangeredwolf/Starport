//! Keeping two folders the same, see [`starport_sync`].

use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering::SeqCst},
};

use starport_core::{RemotePath, Result, Site};
use starport_sync::{End, Memory, Meter, Options, Pair, Plan, Reading, Report};

use crate::{App, Change, Connection, Running, WeakApp, run};

/// A folder.
#[derive(Clone)]
pub enum Side {
    Here(PathBuf),
    There(Arc<Connection>, RemotePath),
}

impl Side {
    fn site(&self) -> Site {
        match self {
            Self::Here(path) => Site::Here(path.clone()),
            Self::There(connection, path) => {
                Site::There(connection.client().session().clone(), path.clone())
            }
        }
    }

    /// Tells it apart from any other folder. Follows from where the server is, so it does not matter whether
    /// that is saved.
    fn name(&self, app: &App) -> Result<String> {
        match self {
            Self::Here(path) => Ok(format!("{HERE}{}", path.display())),
            Self::There(connection, path) => {
                let address = connection.server().address().routed(&app.known_servers())?;
                let scheme = format!("{:?}", address.scheme);
                let mut name = format!("{scheme} {}", address.text_for(path));
                for jump in &address.jumps {
                    // The same address may be another computer in there.
                    name += &format!(" through {jump}");
                }
                Ok(name)
            }
        }
    }
}

const HERE: &str = "file:";

/// Something that takes a while, and how far along it is.
pub struct Syncing<T> {
    pub result: Running<T>,
    meter: Arc<Meter>,
}

impl<T> Syncing<T> {
    /// Can be asked for as long as anybody likes, even if `result` is waited for elsewhere.
    pub fn progress(&self) -> impl Fn() -> Reading + 'static {
        let meter = self.meter.clone();
        move || meter.read()
    }
}

/// While something is going on. When it is dropped, that is over, one way or another.
struct Busy {
    app: WeakApp,
    touched: Vec<(Arc<Connection>, RemotePath)>,
}

impl Drop for Busy {
    fn drop(&mut self) {
        for (connection, folder) in self.touched.drain(..) {
            connection.changed(folder);
        }
        if let Some(app) = self.app.get() {
            app.0.syncs.fetch_sub(1, SeqCst);
            app.0.host.changed(Change::Transfers);
        }
    }
}

impl App {
    fn sync_memory(&self) -> Result<Memory> {
        Memory::open(&self.0.folder.join("Syncs.db"))
    }

    fn sync_pair(&self, sides: &[Side; 2]) -> Result<Pair> {
        Ok(self.sync_memory()?.pair(&sides[0].name(self)?, &sides[1].name(self)?))
    }

    /// The folder on this computer that a folder on a server was last synchronized with.
    pub fn synced_with(
        &self,
        connection: &Arc<Connection>,
        folder: &RemotePath,
    ) -> Option<PathBuf> {
        let name = Side::There(connection.clone(), folder.clone()).name(self).ok()?;
        let found = self.sync_memory().ok()?.partner(&name, HERE).ok()??;
        Some(found.strip_prefix(HERE)?.into())
    }

    /// Finds out what there is to do. Changes nothing.
    pub fn compare(&self, sides: [Side; 2], options: Options) -> Syncing<Plan> {
        let (app, meter) = (self.clone(), Arc::new(Meter::default()));
        let shown = meter.clone();
        let result = run(async move {
            let pair = app.sync_pair(&sides)?;
            starport_sync::compare(sides.each_ref().map(Side::site), &pair, &options, &meter).await
        });
        Syncing { result, meter: shown }
    }

    /// Carries out a plan. If this is dropped, what was done until then is remembered.
    pub fn synchronize(&self, sides: [Side; 2], plan: Plan) -> Syncing<Report> {
        let meter = Arc::new(Meter::default());
        let shown = meter.clone();
        let mut touched = Vec::new();
        for (side, end) in sides.iter().zip([End::First, End::Second]) {
            let Side::There(connection, _) = side else { continue };
            for site in plan.touched(end) {
                if let Site::There(_, folder) = site {
                    touched.push((connection.clone(), folder));
                }
            }
        }
        self.0.syncs.fetch_add(1, SeqCst);
        let busy = Busy { app: self.downgrade(), touched };
        self.0.host.changed(Change::Transfers);
        let app = self.clone();
        let result = run(async move {
            let _busy = busy;
            starport_sync::apply(&plan, &app.sync_pair(&sides)?, &meter).await
        });
        Syncing { result, meter: shown }
    }

    pub fn is_syncing(&self) -> bool {
        self.0.syncs.load(SeqCst) > 0
    }
}
