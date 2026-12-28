//! Each protocol says something else about files, and not always the same in a listing as elsewhere. None of
//! that may be taken for a change. All but the first of these need containers: use tests/servers/run.sh
#![cfg(unix)]

#[path = "../../starport-core/tests/common/mod.rs"]
mod common;

use std::{fs, net::Ipv4Addr, num::NonZeroUsize, path::Path, sync::Arc, time::Duration};

use common::*;
use nfs3_server::{
    memfs::{MemFs, MemFsConfig},
    tcp::{Builder, NFSTcp},
};
use starport_core::{
    Expect, RemotePath, Session, TrustDecision,
    ftp::{FtpConnector, FtpTarget, Security},
    nfs::{NfsConnector, NfsTarget},
    s3::{S3Connector, S3Target},
    smb::{SmbConnector, SmbTarget},
    upload,
    webdav::{WebdavConnector, WebdavTarget},
};
use starport_sync::{Action, End, Memory, Meter, Mode, Options, Pair, Plan, Site, apply, compare};

const HOST: &str = "127.0.0.1";

async fn planned(sites: &[Site; 2], pair: &Pair) -> Plan {
    let options = Options::new(Mode::Both);
    compare(sites.clone(), pair, &options, &Arc::new(Meter::default())).await.unwrap()
}

async fn sync(sites: &[Site; 2], pair: &Pair) -> Vec<(String, Action)> {
    let plan = planned(sites, pair).await;
    let report = apply(&plan, pair, &Meter::default()).await.unwrap();
    assert!(report.problems.is_empty(), "{report:?}");
    plan.steps().iter().map(|step| (step.name(), step.action)).collect()
}

/// `top` is a folder that things can be put in.
async fn exercise(session: Session, top: &str) {
    exercise_with(session, top, true).await;
}

/// Without precise dates, what was only just sent there may have changed since, for all that anybody knows.
async fn exercise_with(session: Session, top: &str, is_precise: bool) {
    // The containers may have only just started.
    for _ in 0..50 {
        match session.connect().await {
            Err(error) if error.is_transient() => {
                tokio::time::sleep(Duration::from_millis(200)).await
            }
            result => {
                result.unwrap();
                break;
            }
        }
    }
    let top = match top {
        "" => session.home().await.unwrap(),
        top => top.into(),
    };
    let folder = top.join(format!("sync-{:08x}", std::process::id()));
    let local = tempfile::tempdir().unwrap();
    let here = local.path().join("here");
    let put = |root: &Path, name: &str, contents: &[u8]| {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    };
    let large = noise(6_000_000);
    put(&here, "large", &large);
    put(&here, "empty", b"");
    put(&here, "in/some/small", b"small");
    put(&here, "in/gone", b"gone");
    put(&here, "in/gone there", b"gone there");
    put(&here, "caf\u{e9}", b"accent");
    let sites = [Site::Here(here.clone()), Site::There(session.clone(), folder.clone())];
    let pair = Memory::volatile().unwrap().pair("here", "there");
    // There is no such folder yet.
    assert_eq!(sync(&sites, &pair).await.len(), 8);
    // What is only just there may change again without a trace, and is treated with care.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert_eq!(sync(&sites, &pair).await, []);

    let change = async |name: &str, contents: &[u8]| {
        let path: RemotePath = folder.join(name);
        let file = put(local.path(), "change", contents);
        upload(&session, &file, &path, Expect::Anything, |_| {}).await.unwrap();
    };
    change("large", b"not any more").await;
    change("in/new", b"new").await;
    session.remove_file(&folder.join("in/gone there")).await.unwrap();
    put(&here, "in/some/small", b"changed");
    fs::remove_file(here.join("in/gone")).unwrap();
    assert_eq!(
        sync(&sites, &pair).await,
        [
            (
                "in/gone".to_owned(),
                match is_precise {
                    true => Action::Remove { from: End::Second },
                    false => Action::Copy { to: End::First },
                }
            ),
            ("in/gone there".to_owned(), Action::Remove { from: End::First }),
            ("in/new".to_owned(), Action::Copy { to: End::First }),
            (
                "in/some/small".to_owned(),
                match is_precise {
                    true => Action::Copy { to: End::Second },
                    false => Action::Conflict,
                }
            ),
            ("large".to_owned(), Action::Copy { to: End::First }),
        ]
    );
    if !is_precise {
        let mut plan = planned(&sites, &pair).await;
        assert_eq!(plan.conflicts(), 1);
        plan.resolve(0, Some(End::First));
        let report = apply(&plan, &pair, &Meter::default()).await.unwrap();
        assert_eq!((report.copied, report.problems.len()), (1, 0), "{report:?}");
    }
    assert_eq!(fs::read(here.join("large")).unwrap(), b"not any more");
    assert_eq!(fs::read(here.join("in/new")).unwrap(), b"new");
    assert_eq!(sync(&sites, &pair).await, []);

    // Everything arrives as it was, and all of it goes away again.
    let back = local.path().join("back");
    let mirror = async |sites: [Site; 2], pair: &Pair| {
        let options = Options::new(Mode::Mirror { to: End::Second });
        let plan = compare(sites, pair, &options, &Arc::new(Meter::default())).await.unwrap();
        let report = apply(&plan, pair, &Meter::default()).await.unwrap();
        assert!(report.problems.is_empty(), "{report:?}");
    };
    let other = Memory::volatile().unwrap().pair("there", "back");
    mirror([sites[1].clone(), Site::Here(back.clone())], &other).await;
    assert_eq!(contents(&back), contents(&here));
    let nothing = local.path().join("nothing");
    fs::create_dir(&nothing).unwrap();
    let last = Memory::volatile().unwrap().pair("nothing", "there");
    mirror([Site::Here(nothing), sites[1].clone()], &last).await;
    if let Ok(left) = session.list(&folder).await {
        assert_eq!(left.len(), 0);
    }
    let _ = session.remove_dir(&folder).await;
}

fn willing() -> Arc<Script> {
    Script::new(&["wonderland"], Some(TrustDecision::Once))
}

#[tokio::test]
async fn nfs() {
    let mut config = MemFsConfig::default();
    config.add_dir("/files");
    let listener = Builder::new()
        .filesystem(MemFs::new(config).unwrap())
        .export_name("/")
        .max_rpc_record_size(NonZeroUsize::new(4 * 1024 * 1024).unwrap())
        .bind((Ipv4Addr::LOCALHOST, 0).into())
        .await
        .unwrap();
    let port = Some(listener.get_listen_port());
    tokio::spawn(async move { listener.handle_forever().await });
    let target = NfsTarget { host: HOST.into(), port, ..Default::default() };
    exercise(Session::new(NfsConnector::new(target), 4), "/files").await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_with_ganesha() {
    let (port, mount_port, user) = (Some(2142), Some(2143), Some("1000:1000".into()));
    let target = NfsTarget { host: HOST.into(), port, mount_port, user };
    exercise(Session::new(NfsConnector::new(target), 4), "/srv/data").await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn ftp() {
    // The last one has no encryption.
    for (port, security) in
        [(2121, Security::Explicit), (2122, Security::Explicit), (2124, Security::None)]
    {
        let target =
            FtpTarget { host: HOST.into(), port: Some(port), user: Some("alice".into()), security };
        let session = Session::batch(FtpConnector::new(target, willing()).unwrap(), 4);
        // vsftpd only says in which minute files were changed.
        exercise_with(session, "", port == 2122).await;
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3() {
    let garage = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    for (port, access_key, secret, encrypted) in
        [(2126, "alice", "wonderland", true), (2127, "GK0123456789abcdef01234567", garage, false)]
    {
        let script = Script::new(&[secret], Some(TrustDecision::Once));
        let access_key = Some(access_key.into());
        let target =
            S3Target { host: HOST.into(), port: Some(port), access_key, region: None, encrypted };
        exercise(Session::new(S3Connector::new(target, script).unwrap(), 8), "/files").await;
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb() {
    let user = Some("alice".into());
    let target = SmbTarget { host: HOST.into(), port: Some(2128), user, encrypted: true };
    exercise(Session::new(SmbConnector::new(target, willing()), 4), "/files").await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn webdav() {
    for (port, encrypted) in [(2130, true), (2131, false), (2132, false)] {
        let (user, folder) = (Some("alice".into()), "/files".into());
        let target = WebdavTarget { host: HOST.into(), port: Some(port), user, folder, encrypted };
        let session = Session::new(WebdavConnector::new(target, willing()).unwrap(), 6);
        exercise(session, "/files").await;
    }
}
