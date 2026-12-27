//! Puts a volume into the file system, and takes it out again.
//!
//! What `mount` wants to know about NFS is written down in `nfs/nfs.h`. There is a tool for it as well,
//! but it needs to talk to more servers than the one we have, and cannot be told the name of the volume.
#![allow(unsafe_code)]

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
};

#[cfg(not(feature = "mac-app-store"))]
use starport_text::text;

use crate::{nfs::CHUNK, xdr::Writer};

pub struct Source<'a> {
    pub port: u16,
    pub root: &'a [u8],
    /// Shown as where the volume comes from.
    pub name: &'a str,
    /// Without this, Finder does not mention it.
    pub is_browsable: bool,
}

pub fn mount(source: &Source, at: &Path) -> io::Result<()> {
    let flags = libc::MNT_NOSUID
        | libc::MNT_NODEV
        | if source.is_browsable { 0 } else { libc::MNT_DONTBROWSE };
    let mut arguments = arguments(source, flags as u32);
    let mut attempt = || {
        // SAFETY: Both strings end with a zero, and the system finds the length of the arguments in them.
        let result = unsafe {
            libc::mount(
                c"nfs".as_ptr(),
                path(at)?.as_ptr(),
                flags,
                arguments.as_mut_ptr().cast::<c_void>(),
            )
        };
        if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    };
    match attempt() {
        // Nobody has used NFS on this Mac since it was started.
        #[cfg(not(feature = "mac-app-store"))]
        Err(error) if error.raw_os_error() == Some(libc::ENODEV) => {
            load_nfs()?;
            attempt()
        }
        result => result,
    }
}

/// Fails while something on it is still open, unless `force` is set.
pub fn unmount(at: &Path, force: bool) -> io::Result<()> {
    let flags = if force { libc::MNT_FORCE } else { 0 };
    let path = path(at)?;
    // SAFETY: The path ends with a zero.
    let result = unsafe { libc::unmount(path.as_ptr(), flags) };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Everything that is mounted, by where that is and what kind it is.
pub fn mounted() -> Vec<(Vec<u8>, String)> {
    // SAFETY: All zeros are fine for numbers and arrays of them. The system fills in as many as it says,
    // and no more than there is room for. The names end with a zero.
    unsafe {
        let count = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
        let mut all: Vec<libc::statfs> =
            vec![std::mem::zeroed(); usize::try_from(count).unwrap_or(0) + 8];
        let size = size_of::<libc::statfs>() * all.len();
        let count = libc::getfsstat(all.as_mut_ptr(), size as c_int, libc::MNT_NOWAIT);
        all.truncate(usize::try_from(count).unwrap_or(0));
        let text = |name: &[c_char]| CStr::from_ptr(name.as_ptr()).to_bytes().to_vec();
        let describe = |one: &libc::statfs| {
            let kind = String::from_utf8_lossy(&text(&one.f_fstypename)).into_owned();
            (text(&one.f_mntonname), kind)
        };
        all.iter().map(describe).collect()
    }
}

fn path(path: &Path) -> io::Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

#[cfg(not(feature = "mac-app-store"))]
fn load_nfs() -> io::Result<()> {
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            allocator: *const c_void,
            text: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFRelease(object: *const c_void);
    }
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn KextManagerLoadKextWithIdentifier(
            identifier: *const c_void,
            folders: *const c_void,
        ) -> c_int;
    }
    const UTF_8: u32 = 0x0800_0100;
    // SAFETY: The name ends with a zero, and what is created is released once.
    let result = unsafe {
        let name = c"com.apple.filesystems.nfs".as_ptr();
        let name = CFStringCreateWithCString(std::ptr::null(), name, UTF_8);
        if name.is_null() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        let result = KextManagerLoadKextWithIdentifier(name, std::ptr::null());
        CFRelease(name);
        result
    };
    match result {
        0 => Ok(()),
        code => Err(io::Error::other(text!(
            "the system couldn't load NFS ({code})",
            code = format!("{code:#x}")
        ))),
    }
}

/// The numbers are those of `NFS_MATTR_…`, `NFS_MFLAG_…`, and so on.
fn arguments(source: &Source, flags: u32) -> Vec<u8> {
    const SOFT: u32 = 1 << 0;
    const INTERRUPTIBLE: u32 = 1 << 1;
    const RESERVED_PORT: u32 = 1 << 2;
    const LIST_WITH_ATTRIBUTES: u32 = 1 << 6;
    /// Waiting for a while is normal here, and nothing to bother anybody with.
    const QUIET: u32 = 1 << 8;
    const COMPOSED_NAMES: u32 = 1 << 14;
    const NO_QUOTA: u32 = 1 << 15;

    let mut attributes = Writer::default();
    let mut present = [0_u32; 2];
    let mut set = |number: usize| {
        present[number / 32] |= 1 << (number % 32);
    };
    let on = SOFT | INTERRUPTIBLE | LIST_WITH_ATTRIBUTES | QUIET | COMPOSED_NAMES | NO_QUOTA;
    set(0);
    attributes.u32(1).u32(on | RESERVED_PORT).u32(1).u32(on);
    set(1);
    attributes.u32(3);
    for number in [3, 4] {
        set(number);
        attributes.u32(CHUNK);
    }
    // For how long it need not ask again: files, then folders, at least and at most.
    for (number, seconds) in [(7, 1), (8, 5), (9, 1), (10, 5)] {
        set(number);
        attributes.u32(seconds).u32(0);
    }
    // Locks only matter on this computer.
    set(11);
    attributes.u32(2);
    set(12);
    attributes.u32(1).u32(1);
    set(14);
    attributes.bytes(b"tcp4");
    for number in [15, 16] {
        set(number);
        attributes.u32(source.port.into());
    }
    // When to give up on us.
    set(19);
    attributes.u32(60).u32(0);
    set(20);
    attributes.bytes(source.root);
    set(21);
    let name = source.name.replace(['/', ':'], "-");
    attributes.u32(1).u32(1).bytes(name.as_bytes()).u32(1).bytes(b"127.0.0.1").u32(0);
    attributes.u32(1).bytes(name.as_bytes()).u32(0);
    set(22);
    attributes.u32(flags);
    set(23);
    attributes.bytes(source.name.as_bytes());

    const VERSION: u32 = 88;
    let mut all = Writer::default();
    let length = 4 * 7 + attributes.0.len();
    all.u32(VERSION).u32(length as u32).u32(0);
    all.u32(2).u32(present[0]).u32(present[1]).bytes(&attributes.0);
    all.0
}
