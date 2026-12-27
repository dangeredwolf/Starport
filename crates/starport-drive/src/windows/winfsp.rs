//! WinFsp, a driver that lets a program be a file system. And what else has to be asked of Windows.
//!
//! WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos
//! <https://github.com/winfsp/winfsp>
//!
//! All that is unsafe about drives on Windows is in here. The library belongs to the driver and is only
//! loaded when it is needed, so that Starport also runs where it is not installed. What follows is written
//! down in its headers `winfsp.h` and `fsctl.h`, which promise that it stays the same.
#![allow(unsafe_code)]

use std::{
    ffi::{OsStr, OsString, c_void},
    io,
    mem::{offset_of, transmute},
    os::windows::ffi::{OsStrExt, OsStringExt},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    slice,
    sync::{Arc, Mutex},
};

use starport_core::Space;
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::GetLogicalDrives,
    System::{
        LibraryLoader::{GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW},
        Registry::{
            HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ,
            RRF_SUBKEY_WOW6432KEY, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
        },
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

use super::codes::{self, Code};
use crate::lock;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileInfo {
    pub attributes: u32,
    pub reparse_tag: u32,
    pub allocated: u64,
    pub size: u64,
    pub created: u64,
    pub accessed: u64,
    pub modified: u64,
    pub changed: u64,
    pub index: u64,
    pub links: u32,
    pub extended_size: u32,
}

pub struct Opened {
    /// How the system refers to it from now on.
    pub file: u64,
    pub info: FileInfo,
    /// The path as it is really spelled.
    pub path: Vec<u16>,
}

#[derive(Debug, Clone, Copy)]
pub enum Place {
    At(u64),
    End,
    /// The system writes what it has kept for itself, which may not make the file longer.
    Within(u64),
}

/// What is done to a file system. Paths begin with a backslash. Called from many threads at once, all of
/// which may take their time.
pub trait Files: Send + Sync + 'static {
    fn space(&self) -> Space;
    /// What kind of thing is there. Also asked before something is opened or created.
    fn find(&self, path: &[u16]) -> Result<u32, Code>;
    fn create(&self, path: &[u16], is_folder: bool) -> Result<Opened, Code>;
    /// `itself` is set if a link should not be followed.
    fn open(&self, path: &[u16], itself: bool) -> Result<Opened, Code>;
    fn info(&self, file: u64) -> Result<FileInfo, Code>;
    /// Nobody uses it any more, but the system may still write what it has kept. Only called if something
    /// was changed, or if it `is_deleted`.
    fn finish(&self, file: u64, is_deleted: bool);
    fn close(&self, file: u64);
    /// Fills the `buffer`, unless the file ends before.
    fn read(&self, file: u64, offset: u64, buffer: &mut [u8]) -> Result<usize, Code>;
    fn write(&self, file: u64, place: Place, data: &[u8]) -> Result<(usize, FileInfo), Code>;
    fn flush(&self, file: u64) -> Result<(), Code>;
    fn set_modified(&self, file: u64, modified: u64) -> Result<(), Code>;
    /// With `only_shorter`, it is about the place that is reserved for it.
    fn resize(&self, file: u64, size: u64, only_shorter: bool) -> Result<(), Code>;
    fn delete(&self, file: u64, is_wanted: bool) -> Result<(), Code>;
    fn rename(&self, file: u64, to: &[u16], replaces: bool) -> Result<(), Code>;
    /// Adds what comes `after` a name to the listing.
    fn list(&self, file: u64, after: Option<&[u16]>, listing: &mut Listing) -> Result<(), Code>;
    fn target(&self, file: u64) -> Result<Vec<u16>, Code>;
    /// The driver does not want anything any more, without having been told to stop.
    fn ended(&self);
}

/// Room for a part of a listing.
pub struct Listing<'a> {
    buffer: &'a mut [u8],
    used: usize,
}

impl Listing<'_> {
    const INFO: usize = 8;
    const NAME: usize = 104;

    /// Returns whether it still fit in.
    pub fn add(&mut self, name: &[u16], info: &FileInfo) -> bool {
        let size = Self::NAME + size_of_val(name);
        let Some(entry) = self.buffer.get_mut(self.used..self.used + size.next_multiple_of(8))
        else {
            return false;
        };
        entry.fill(0);
        entry[..2].copy_from_slice(&(size as u16).to_ne_bytes());
        // SAFETY: It consists of numbers only, with nothing between them.
        let info =
            unsafe { slice::from_raw_parts((&raw const *info).cast(), size_of::<FileInfo>()) };
        entry[Self::INFO..][..info.len()].copy_from_slice(info);
        for (place, letter) in entry[Self::NAME..].as_chunks_mut().0.iter_mut().zip(name) {
            *place = letter.to_ne_bytes();
        }
        self.used += entry.len();
        true
    }

    pub fn end(&mut self) {
        if let Some(entry) = self.buffer.get_mut(self.used..self.used + 2) {
            entry.fill(0);
            self.used += 2;
        }
    }
}

#[repr(C)]
struct VolumeParams {
    version: u16,
    sector_size: u16,
    sectors_per_unit: u16,
    longest_name: u16,
    created: u64,
    serial_number: u32,
    transact_timeout: u32,
    request_timeout: u32,
    request_capacity: u32,
    info_timeout: u32,
    flags: u32,
    prefix: [u16; 192],
    file_system: [u16; 16],
    more_flags: u32,
    timeouts: [u32; 5],
    control_code: u32,
    reserved: [u32; 1],
    more_reserved: [u64; 2],
}
const _: () = assert!(size_of::<VolumeParams>() == 504 && size_of::<FileInfo>() == 72);

const CASE_PRESERVED: u32 = 1 << 1;
const UNICODE: u32 = 1 << 2;
const REPARSE_POINTS: u32 = 1 << 4;
const FINISH_WHEN_MODIFIED_ONLY: u32 = 1 << 10;
const FORGET_WHEN_FINISHED: u32 = 1 << 14;
/// Everybody who opens a file has their own number for it.
const NUMBER_PER_OPEN: u32 = 1 << 16;

/// The longest that is possible. Before a file can be changed, all of it has to be here.
const REQUEST_TIMEOUT: u32 = 600_000;
/// How long the system may go by what it was told. As it is not forever, it does not keep any content.
const INFO_TIMEOUT: u32 = 1000;
/// Most of them only wait for the server.
const THREADS: u32 = 32;

const DIRECTORY_FILE: u32 = 0x1;
const OPEN_REPARSE_POINT: u32 = 0x20_0000;
const FINISH_DELETES: u32 = 0x1;

#[repr(C)]
struct VolumeInfo {
    total: u64,
    free: u64,
    label_length: u16,
    label: [u16; 32],
}

#[repr(C)]
struct OpenInfo {
    info: FileInfo,
    path: *mut u16,
    path_size: u16,
}

/// Only the beginning of it.
#[repr(C)]
struct FileSystem {
    version: u16,
    context: *mut c_void,
}

type Raw = *mut FileSystem;
type Unused = usize;

#[repr(C)]
struct Interface {
    volume_info: unsafe extern "C" fn(Raw, *mut VolumeInfo) -> Code,
    set_label: Unused,
    security_by_name:
        unsafe extern "C" fn(Raw, *const u16, *mut u32, *mut c_void, *mut usize) -> Code,
    create: unsafe extern "C" fn(
        Raw,
        *const u16,
        u32,
        u32,
        u32,
        *const c_void,
        u64,
        *mut u64,
        *mut OpenInfo,
    ) -> Code,
    open: unsafe extern "C" fn(Raw, *const u16, u32, u32, *mut u64, *mut OpenInfo) -> Code,
    overwrite: unsafe extern "C" fn(Raw, u64, u32, u8, u64, *mut FileInfo) -> Code,
    cleanup: unsafe extern "C" fn(Raw, u64, *const u16, u32),
    close: unsafe extern "C" fn(Raw, u64),
    read: unsafe extern "C" fn(Raw, u64, *mut u8, u64, u32, *mut u32) -> Code,
    write: unsafe extern "C" fn(
        Raw,
        u64,
        *const u8,
        u64,
        u32,
        u8,
        u8,
        *mut u32,
        *mut FileInfo,
    ) -> Code,
    flush: unsafe extern "C" fn(Raw, u64, *mut FileInfo) -> Code,
    file_info: unsafe extern "C" fn(Raw, u64, *mut FileInfo) -> Code,
    set_basic_info: unsafe extern "C" fn(Raw, u64, u32, u64, u64, u64, u64, *mut FileInfo) -> Code,
    set_file_size: unsafe extern "C" fn(Raw, u64, u64, u8, *mut FileInfo) -> Code,
    can_delete: Unused,
    rename: unsafe extern "C" fn(Raw, u64, *const u16, *const u16, u8) -> Code,
    security: unsafe extern "C" fn(Raw, u64, *mut c_void, *mut usize) -> Code,
    set_security: unsafe extern "C" fn(Raw, u64, u32, *const c_void) -> Code,
    read_directory:
        unsafe extern "C" fn(Raw, u64, *const u16, *const u16, *mut u8, u32, *mut u32) -> Code,
    resolve_reparse_points: Unused,
    reparse_point: unsafe extern "C" fn(Raw, u64, *const u16, *mut u8, *mut usize) -> Code,
    set_reparse_point: Unused,
    delete_reparse_point: Unused,
    stream_info: Unused,
    directory_info_by_name: Unused,
    control: Unused,
    set_delete: unsafe extern "C" fn(Raw, u64, *const u16, u8) -> Code,
    others: [Unused; 5],
    dispatcher_stopped: unsafe extern "C" fn(Raw, u8),
    reserved: [Unused; 31],
}
const _: () = assert!(size_of::<Interface>() == 64 * size_of::<usize>());
const _: () = assert!(offset_of!(Interface, dispatcher_stopped) == 32 * size_of::<usize>());

#[derive(Clone, Copy)]
struct Library {
    create:
        unsafe extern "C" fn(*const u16, *const VolumeParams, *const Interface, *mut Raw) -> Code,
    delete: unsafe extern "C" fn(Raw),
    set_mount_point: unsafe extern "C" fn(Raw, *const u16) -> Code,
    start: unsafe extern "C" fn(Raw, u32) -> Code,
    stop: unsafe extern "C" fn(Raw),
    set_guard: unsafe extern "C" fn(Raw, *const c_void, *const c_void),
    notify_begin: unsafe extern "C" fn(Raw, u32) -> Code,
    notify: unsafe extern "C" fn(Raw, *const u8, usize) -> Code,
    notify_end: unsafe extern "C" fn(Raw) -> Code,
}

fn library_path() -> Option<PathBuf> {
    let folder = registry_text(HKEY_LOCAL_MACHINE, "SOFTWARE\\WinFsp", "InstallDir")?;
    let name = if cfg!(target_arch = "aarch64") { "winfsp-a64.dll" } else { "winfsp-x64.dll" };
    let path = Path::new(&folder).join("bin").join(name);
    path.is_file().then_some(path)
}

/// Whether there is a driver that makes drives possible.
pub fn is_installed() -> bool {
    library_path().is_some()
}

impl Library {
    /// It may have been installed since the last time.
    fn get() -> io::Result<Self> {
        static LOADED: Mutex<Option<Library>> = Mutex::new(None);
        let mut loaded = lock(&LOADED);
        if let Some(library) = *loaded {
            return Ok(library);
        }
        let path = library_path().ok_or(io::ErrorKind::NotFound)?;
        let path = zero_terminated(path.as_os_str());
        #[expect(clippy::missing_transmute_annotations)]
        // SAFETY: The path ends with a zero, and nothing is unloaded again. The functions are what the
        // header says.
        let library = unsafe {
            let module = LoadLibraryExW(path.as_ptr(), null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH);
            if module.is_null() {
                return Err(io::Error::last_os_error());
            }
            macro_rules! function {
                ($name:literal) => {
                    transmute(
                        GetProcAddress(module, $name.as_ptr().cast())
                            .ok_or_else(io::Error::last_os_error)?,
                    )
                };
            }
            Self {
                create: function!(c"FspFileSystemCreate"),
                delete: function!(c"FspFileSystemDelete"),
                set_mount_point: function!(c"FspFileSystemSetMountPoint"),
                start: function!(c"FspFileSystemStartDispatcher"),
                stop: function!(c"FspFileSystemStopDispatcher"),
                set_guard: function!(c"FspFileSystemSetOperationGuardF"),
                notify_begin: function!(c"FspFileSystemNotifyBegin"),
                notify: function!(c"FspFileSystemNotify"),
                notify_end: function!(c"FspFileSystemNotifyEnd"),
            }
        };
        *loaded = Some(library);
        Ok(library)
    }
}

/// What the callbacks need.
struct Shared {
    files: Arc<dyn Files>,
    label: Vec<u16>,
    /// Everything is allowed to the user, and nothing to anybody else.
    security: Vec<u8>,
}

/// A file system that exists for as long as this does.
pub struct Host {
    library: Library,
    raw: Raw,
    shared: *mut Shared,
}

// SAFETY: The library may be used from any thread, and `Shared` as well.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

/// No computer can have a name like this. Otherwise Windows would look for it in the network every now
/// and then, which takes several seconds each time, and trust whoever answers.
///
/// The dot matters: Windows takes servers without one for part of the local intranet, and would run
/// programs and macros from there without the warnings that files from the internet get.
const HOST_NAME: &str = "Starport.~";

impl Host {
    /// `share` is what follows the name of the server in `\\Starport.~\...`. Fails with
    /// [`FILE_EXISTS`](codes::FILE_EXISTS) if there is one already.
    pub fn new(share: &str, files: Arc<dyn Files>) -> io::Result<Result<Self, Code>> {
        let library = Library::get()?;
        let mut params = VolumeParams {
            version: size_of::<VolumeParams>() as u16,
            sector_size: 512,
            sectors_per_unit: 8,
            longest_name: 255,
            created: codes::file_time(std::time::SystemTime::now()),
            serial_number: rand::random(),
            transact_timeout: 0,
            request_timeout: REQUEST_TIMEOUT,
            request_capacity: 0,
            info_timeout: INFO_TIMEOUT,
            flags: CASE_PRESERVED
                | UNICODE
                | REPARSE_POINTS
                | FINISH_WHEN_MODIFIED_ONLY
                | FORGET_WHEN_FINISHED
                | NUMBER_PER_OPEN,
            prefix: [0; 192],
            file_system: [0; 16],
            more_flags: 0,
            timeouts: [0; 5],
            control_code: 0,
            reserved: [0; 1],
            more_reserved: [0; 2],
        };
        let write = |place: &mut [u16], text: &str| {
            let room = place.len() - 1;
            for (place, letter) in place[..room].iter_mut().zip(text.encode_utf16()) {
                *place = letter;
            }
        };
        write(&mut params.prefix, &format!("\\{HOST_NAME}\\{share}"));
        write(&mut params.file_system, "Starport");
        let shared =
            Shared { files, label: share.encode_utf16().take(32).collect(), security: security()? };
        let device = zero_terminated(OsStr::new("WinFsp.Net"));
        let mut raw: Raw = null_mut();
        // SAFETY: Everything lives for as long as it is needed: `INTERFACE` forever, and `shared` until
        // the driver has stopped using it, see `drop`.
        unsafe {
            let result = (library.create)(device.as_ptr(), &params, &INTERFACE, &mut raw);
            if result < 0 {
                return Ok(Err(result));
            }
            let shared = Box::into_raw(Box::new(shared));
            let host = Self { library, raw, shared };
            (*raw).context = shared.cast();
            // We know ourselves what can be done at the same time. Otherwise, everybody would have to wait
            // for whoever creates a folder.
            (library.set_guard)(raw, null(), null());
            let result = (library.start)(raw, THREADS);
            if result < 0 { Ok(Err(result)) } else { Ok(Ok(host)) }
        }
    }

    pub fn set_letter(&self, letter: char) -> Result<(), Code> {
        let place = zero_terminated(OsStr::new(&format!("{letter}:")));
        // SAFETY: It ends with a zero.
        let result = unsafe { (self.library.set_mount_point)(self.raw, place.as_ptr()) };
        if result < 0 { Err(result) } else { Ok(()) }
    }

    /// Lets everybody know who is watching a folder. Paths as in [`Opened::path`]. Not to be called from
    /// any of the [`Files`], as something may be renamed at the same time, which this waits for.
    pub fn tell(&self, news: &[(Vec<u16>, News)]) {
        const HEADER: usize = 12;
        let mut all = Vec::new();
        for (path, news) in news {
            let (filter, action): (u32, u32) = match news {
                News::Added { is_folder } => (if *is_folder { 0x2 } else { 0x1 }, 1),
                News::Removed { is_folder } => (if *is_folder { 0x2 } else { 0x1 }, 2),
                // The size, and when it was last written to.
                News::Changed => (0x8 | 0x10, 3),
            };
            // There is no way to say it about longer paths. The driver would misread all that follows.
            let Ok(size) = u16::try_from(HEADER + size_of_val(&path[..])) else { continue };
            all.extend(size.to_ne_bytes());
            all.extend([0; 2]);
            all.extend(filter.to_ne_bytes());
            all.extend(action.to_ne_bytes());
            all.extend(path.iter().flat_map(|letter| letter.to_ne_bytes()));
            all.resize(all.len().next_multiple_of(8), 0);
        }
        if all.is_empty() {
            return;
        }
        // SAFETY: The buffer has the size that is given.
        unsafe {
            if (self.library.notify_begin)(self.raw, 1000) >= 0 {
                (self.library.notify)(self.raw, all.as_ptr(), all.len());
                (self.library.notify_end)(self.raw);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum News {
    Added { is_folder: bool },
    Removed { is_folder: bool },
    Changed,
}

impl Drop for Host {
    fn drop(&mut self) {
        // SAFETY: Once it is stopped, all of its threads have ended, so nobody uses `shared` any more.
        unsafe {
            (self.library.stop)(self.raw);
            (self.library.delete)(self.raw);
            drop(Box::from_raw(self.shared));
        }
    }
}

static INTERFACE: Interface = Interface {
    volume_info,
    set_label: 0,
    security_by_name,
    create,
    open,
    overwrite,
    cleanup,
    close,
    read,
    write,
    flush,
    file_info,
    set_basic_info,
    set_file_size,
    can_delete: 0,
    rename,
    security: file_security,
    set_security,
    read_directory,
    resolve_reparse_points: 0,
    reparse_point,
    set_reparse_point: 0,
    delete_reparse_point: 0,
    stream_info: 0,
    directory_info_by_name: 0,
    control: 0,
    set_delete,
    others: [0; 5],
    dispatcher_stopped,
    reserved: [0; 31],
};

/// A bug should not take everything else with it.
fn guarded(work: impl FnOnce() -> Result<(), Code>) -> Code {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(())) => 0,
        Ok(Err(code)) => code,
        Err(_) => codes::INTERNAL,
    }
}

/// SAFETY: Only for what the driver passes to the functions below, which is a file system from
/// [`Host::new`] that has not been stopped.
unsafe fn shared<'a>(raw: Raw) -> &'a Shared {
    unsafe { &*(*raw).context.cast::<Shared>() }
}

/// SAFETY: It has to end with a zero.
unsafe fn text<'a>(start: *const u16) -> &'a [u16] {
    unsafe {
        let mut length = 0;
        while *start.add(length) != 0 {
            length += 1;
        }
        slice::from_raw_parts(start, length)
    }
}

/// SAFETY: There has to be room for `length` bytes, unless it is 0.
unsafe fn bytes<'a>(start: *mut u8, length: usize) -> &'a mut [u8] {
    if length == 0 { &mut [] } else { unsafe { slice::from_raw_parts_mut(start, length) } }
}

/// SAFETY: `info` is what the driver wants to have filled in, with room for the path.
unsafe fn put_opened(opened: Opened, file: *mut u64, info: *mut OpenInfo) {
    unsafe {
        *file = opened.file;
        (*info).info = opened.info;
        let size = size_of_val(&opened.path[..]);
        if size <= usize::from((*info).path_size) {
            opened.path.as_ptr().copy_to_nonoverlapping((*info).path, opened.path.len());
            (*info).path_size = size as u16;
        }
    }
}

/// SAFETY: `size` says how much room there is, if there is any.
unsafe fn put_security(shared: &Shared, room: *mut c_void, size: *mut usize) -> Result<(), Code> {
    unsafe {
        if size.is_null() {
            return Ok(());
        }
        let needed = shared.security.len();
        let available = size.replace(needed);
        if available < needed {
            return Err(codes::MORE_ROOM_NEEDED);
        }
        if !room.is_null() {
            shared.security.as_ptr().copy_to_nonoverlapping(room.cast(), needed);
        }
        Ok(())
    }
}

// SAFETY: For all of the following, the driver passes pointers that are valid during the call.

unsafe extern "C" fn volume_info(raw: Raw, info: *mut VolumeInfo) -> Code {
    guarded(|| unsafe {
        let shared = shared(raw);
        let Space { total, available: free } = shared.files.space();
        let mut label = [0; 32];
        label[..shared.label.len()].copy_from_slice(&shared.label);
        let label_length = size_of_val(&shared.label[..]) as u16;
        *info = VolumeInfo { total, free, label_length, label };
        Ok(())
    })
}

unsafe extern "C" fn security_by_name(
    raw: Raw,
    path: *const u16,
    attributes: *mut u32,
    room: *mut c_void,
    size: *mut usize,
) -> Code {
    guarded(|| unsafe {
        let shared = shared(raw);
        let found = shared.files.find(text(path))?;
        if !attributes.is_null() {
            *attributes = found;
        }
        put_security(shared, room, size)
    })
}

unsafe extern "C" fn create(
    raw: Raw,
    path: *const u16,
    options: u32,
    _access: u32,
    _attributes: u32,
    _security: *const c_void,
    _allocated: u64,
    file: *mut u64,
    info: *mut OpenInfo,
) -> Code {
    guarded(|| unsafe {
        let opened = shared(raw).files.create(text(path), options & DIRECTORY_FILE != 0)?;
        put_opened(opened, file, info);
        Ok(())
    })
}

unsafe extern "C" fn open(
    raw: Raw,
    path: *const u16,
    options: u32,
    _access: u32,
    file: *mut u64,
    info: *mut OpenInfo,
) -> Code {
    guarded(|| unsafe {
        let opened = shared(raw).files.open(text(path), options & OPEN_REPARSE_POINT != 0)?;
        put_opened(opened, file, info);
        Ok(())
    })
}

unsafe extern "C" fn overwrite(
    raw: Raw,
    file: u64,
    _attributes: u32,
    _replaces_attributes: u8,
    _allocated: u64,
    info: *mut FileInfo,
) -> Code {
    guarded(|| unsafe {
        let files = &shared(raw).files;
        files.resize(file, 0, false)?;
        *info = files.info(file)?;
        Ok(())
    })
}

unsafe extern "C" fn cleanup(raw: Raw, file: u64, _path: *const u16, flags: u32) {
    guarded(|| {
        unsafe { shared(raw) }.files.finish(file, flags & FINISH_DELETES != 0);
        Ok(())
    });
}

unsafe extern "C" fn close(raw: Raw, file: u64) {
    guarded(|| {
        unsafe { shared(raw) }.files.close(file);
        Ok(())
    });
}

unsafe extern "C" fn read(
    raw: Raw,
    file: u64,
    buffer: *mut u8,
    offset: u64,
    length: u32,
    done: *mut u32,
) -> Code {
    guarded(|| unsafe {
        *done = shared(raw).files.read(file, offset, bytes(buffer, length as usize))? as u32;
        Ok(())
    })
}

unsafe extern "C" fn write(
    raw: Raw,
    file: u64,
    data: *const u8,
    offset: u64,
    length: u32,
    at_end: u8,
    is_constrained: u8,
    done: *mut u32,
    info: *mut FileInfo,
) -> Code {
    guarded(|| unsafe {
        let place = match (is_constrained != 0, at_end != 0) {
            (true, _) => Place::Within(offset),
            (_, true) => Place::End,
            _ => Place::At(offset),
        };
        let data = bytes(data.cast_mut(), length as usize);
        let (written, now) = shared(raw).files.write(file, place, data)?;
        (*done, *info) = (written as u32, now);
        Ok(())
    })
}

unsafe extern "C" fn flush(raw: Raw, file: u64, info: *mut FileInfo) -> Code {
    guarded(|| unsafe {
        // Otherwise, it is about everything at once.
        if file != 0 {
            let files = &shared(raw).files;
            files.flush(file)?;
            *info = files.info(file)?;
        }
        Ok(())
    })
}

unsafe extern "C" fn file_info(raw: Raw, file: u64, info: *mut FileInfo) -> Code {
    guarded(|| unsafe {
        *info = shared(raw).files.info(file)?;
        Ok(())
    })
}

unsafe extern "C" fn set_basic_info(
    raw: Raw,
    file: u64,
    _attributes: u32,
    _created: u64,
    _accessed: u64,
    modified: u64,
    _changed: u64,
    info: *mut FileInfo,
) -> Code {
    guarded(|| unsafe {
        let files = &shared(raw).files;
        if modified != 0 {
            files.set_modified(file, modified)?;
        }
        *info = files.info(file)?;
        Ok(())
    })
}

unsafe extern "C" fn set_file_size(
    raw: Raw,
    file: u64,
    size: u64,
    is_allocation: u8,
    info: *mut FileInfo,
) -> Code {
    guarded(|| unsafe {
        let files = &shared(raw).files;
        files.resize(file, size, is_allocation != 0)?;
        *info = files.info(file)?;
        Ok(())
    })
}

unsafe extern "C" fn rename(
    raw: Raw,
    file: u64,
    _path: *const u16,
    to: *const u16,
    replaces: u8,
) -> Code {
    guarded(|| unsafe { shared(raw).files.rename(file, text(to), replaces != 0) })
}

unsafe extern "C" fn file_security(
    raw: Raw,
    _file: u64,
    room: *mut c_void,
    size: *mut usize,
) -> Code {
    guarded(|| unsafe { put_security(shared(raw), room, size) })
}

/// Servers have other ideas of who may do what. But whoever copies something here should not fail because
/// of that.
unsafe extern "C" fn set_security(_: Raw, _: u64, _: u32, _: *const c_void) -> Code {
    0
}

unsafe extern "C" fn read_directory(
    raw: Raw,
    file: u64,
    _pattern: *const u16,
    after: *const u16,
    buffer: *mut u8,
    length: u32,
    done: *mut u32,
) -> Code {
    guarded(|| unsafe {
        let after = (!after.is_null()).then(|| text(after));
        let mut listing = Listing { buffer: bytes(buffer, length as usize), used: 0 };
        shared(raw).files.list(file, after, &mut listing)?;
        *done = listing.used as u32;
        Ok(())
    })
}

unsafe extern "C" fn reparse_point(
    raw: Raw,
    file: u64,
    _path: *const u16,
    buffer: *mut u8,
    size: *mut usize,
) -> Code {
    guarded(|| unsafe {
        let target = shared(raw).files.target(file)?;
        let length = u16::try_from(size_of_val(&target[..])).map_err(|_| codes::TOO_SMALL)?;
        let with_header = length.checked_add(12).ok_or(codes::TOO_SMALL)?;
        let mut data = Vec::new();
        data.extend(codes::SYMLINK.to_ne_bytes());
        data.extend(with_header.to_ne_bytes());
        // Nothing, then where the target is, and where the same is for people.
        for number in [0, 0, length, 0, length] {
            data.extend(number.to_ne_bytes());
        }
        /// As seen from the folder in which the link is.
        const RELATIVE: u32 = 1;
        data.extend(RELATIVE.to_ne_bytes());
        data.extend(target.iter().flat_map(|letter| letter.to_ne_bytes()));
        if size.is_null() || buffer.is_null() {
            return Ok(());
        }
        if size.replace(data.len()) < data.len() {
            return Err(codes::TOO_SMALL);
        }
        data.as_ptr().copy_to_nonoverlapping(buffer, data.len());
        Ok(())
    })
}

unsafe extern "C" fn set_delete(raw: Raw, file: u64, _path: *const u16, is_wanted: u8) -> Code {
    guarded(|| unsafe { shared(raw).files.delete(file, is_wanted != 0) })
}

unsafe extern "C" fn dispatcher_stopped(raw: Raw, normally: u8) {
    guarded(|| {
        if normally == 0 {
            unsafe { shared(raw) }.files.ended();
        }
        Ok(())
    });
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn RtlUpcaseUnicodeChar(letter: u16) -> u16;
}

/// The same that Windows does to compare names.
pub fn upper(letter: u16) -> u16 {
    // SAFETY: It only looks it up in a table.
    unsafe { RtlUpcaseUnicodeChar(letter) }
}

fn zero_terminated(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

/// Letters that belong to somebody, even if they are not here right now.
pub fn taken_letters() -> Vec<char> {
    // SAFETY: There is nothing to get wrong.
    let drives = unsafe { GetLogicalDrives() };
    let taken = ('A'..='Z').enumerate().filter(|(bit, _)| drives >> bit & 1 != 0);
    let mut taken: Vec<_> = taken.map(|(_, letter)| letter).collect();
    // Network drives that come back once the network does.
    let remembered = registry_keys(HKEY_CURRENT_USER, "Network");
    let letters = remembered.iter().filter(|name| name.len() == 1).flat_map(|name| name.chars());
    taken.extend(letters.map(|letter| letter.to_ascii_uppercase()));
    taken
}

fn registry_text(root: HKEY, key: &str, name: &str) -> Option<OsString> {
    let (key, name) = (zero_terminated(OsStr::new(key)), zero_terminated(OsStr::new(name)));
    let mut text = vec![0u16; 1024];
    let mut size = size_of_val(&text[..]) as u32;
    // SAFETY: Everything ends with a zero, and `size` is how much room there is.
    let result = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6432KEY,
            null_mut(),
            text.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let length = text.iter().position(|letter| *letter == 0)?;
    (result == ERROR_SUCCESS).then(|| OsString::from_wide(&text[..length]))
}

fn registry_keys(root: HKEY, key: &str) -> Vec<String> {
    let key = zero_terminated(OsStr::new(key));
    let mut names = Vec::new();
    // SAFETY: The path ends with a zero, `length` is how much room there is, and the key is closed once.
    unsafe {
        let mut opened: HKEY = null_mut();
        if RegOpenKeyExW(root, key.as_ptr(), 0, KEY_READ, &mut opened) != ERROR_SUCCESS {
            return names;
        }
        loop {
            let mut name = [0u16; 256];
            let mut length = name.len() as u32;
            let index = names.len() as u32;
            let result = RegEnumKeyExW(
                opened,
                index,
                name.as_mut_ptr(),
                &mut length,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            );
            if result != ERROR_SUCCESS {
                break;
            }
            names.push(String::from_utf16_lossy(&name[..length as usize]));
        }
        RegCloseKey(opened);
    }
    names
}

/// Everything is allowed to whoever runs this and to the system, and nothing to others.
fn security() -> io::Result<Vec<u8>> {
    let user = user()?;
    let rules = format!("O:{user}G:{user}D:P(A;;FA;;;{user})(A;;FA;;;SY)");
    let rules = zero_terminated(OsStr::new(&rules));
    let (mut found, mut size) = (null_mut(), 0);
    // SAFETY: The text ends with a zero. The result has the size that comes with it, and is freed once.
    unsafe {
        let is_done = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            rules.as_ptr(),
            SDDL_REVISION_1,
            &mut found,
            &mut size,
        );
        if is_done == 0 {
            return Err(io::Error::last_os_error());
        }
        let copy = slice::from_raw_parts(found.cast::<u8>(), size as usize).to_vec();
        LocalFree(found);
        Ok(copy)
    }
}

/// The number by which Windows knows the user.
fn user() -> io::Result<String> {
    // SAFETY: The buffer is as large as is said, and aligned for what comes to be in it. Everything that
    // is opened or allocated is let go of once.
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = [0u64; 32];
        let mut size = size_of_val(&buffer) as u32;
        let room = buffer.as_mut_ptr().cast();
        let is_known = GetTokenInformation(token, TokenUser, room, size, &mut size);
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if is_known == 0 {
            return Err(error);
        }
        let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut found = null_mut();
        if ConvertSidToStringSidW(sid, &mut found) == 0 {
            return Err(io::Error::last_os_error());
        }
        let name = String::from_utf16_lossy(text(found));
        LocalFree(found.cast());
        Ok(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_who_we_are() {
        assert!(user().unwrap().starts_with("S-1-"));
        // Where the version is.
        assert_eq!(security().unwrap()[0], 1);
    }

    #[test]
    fn knows_which_letters_are_taken() {
        assert!(taken_letters().contains(&'C'));
    }

    #[test]
    fn listings_look_as_the_driver_expects() {
        let mut room = [0xffu8; 260];
        let mut listing = Listing { buffer: &mut room, used: 0 };
        let info = FileInfo { attributes: 0x10, extended_size: 7, ..FileInfo::default() };
        assert!(listing.add(&[0x61, 0x62, 0x63], &info));
        assert!(listing.add(&[0x64], &info));
        assert!(!listing.add(&[0x65], &info));
        listing.end();
        assert_eq!(listing.used, 112 + 112 + 2);
        assert_eq!(room[..2], [110, 0]);
        assert_eq!((room[8], room[76]), (0x10, 7));
        assert_eq!(room[104..112], [0x61, 0, 0x62, 0, 0x63, 0, 0, 0]);
        assert_eq!((room[112], room[224], room[225]), (106, 0, 0));
    }
}
