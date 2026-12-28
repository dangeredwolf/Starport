//! Keeping two folders the same, see [`starport_sync`].

use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering::SeqCst},
};

use starport_core::{RemotePath, Result, Site};
use starport_sync::{End, Memory, Meter, Options, Pair, Plan, Reading, Report, local_identity};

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

    /// Follows from where the connection leads. What is saved about the server may have changed since.
    async fn name(&self) -> Result<String> {
        match self {
            Self::Here(path) => Ok(local_identity(path)),
            Self::There(connection, path) => connection.client().identify(path).await,
        }
    }
}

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
            connection.client().changed(&folder);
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

    async fn sync_pair(&self, sides: &[Side; 2]) -> Result<Pair> {
        let names = [sides[0].name().await?, sides[1].name().await?];
        Ok(self.sync_memory()?.pair(&names[0], &names[1]))
    }

    /// The folder on this computer that a folder on a server was last synchronized with.
    pub fn synced_with(
        &self,
        connection: &Arc<Connection>,
        folder: &RemotePath,
    ) -> Option<PathBuf> {
        let name = connection.client().folder_identity(folder)?;
        self.sync_memory().ok()?.local_partner(&name).ok()?
    }

    /// Finds out what there is to do. Changes nothing.
    pub fn compare(&self, sides: [Side; 2], options: Options) -> Syncing<Plan> {
        let (app, meter) = (self.clone(), Arc::new(Meter::default()));
        let shown = meter.clone();
        let result = run(async move {
            let pair = app.sync_pair(&sides).await?;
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
            starport_sync::apply(&plan, &app.sync_pair(&sides).await?, &meter).await
        });
        Syncing { result, meter: shown }
    }

    pub fn is_syncing(&self) -> bool {
        self.0.syncs.load(SeqCst) > 0
    }
}
