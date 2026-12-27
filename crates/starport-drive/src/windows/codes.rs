//! The words in which Windows talks about files.

use std::time::{Duration, SystemTime};

use crate::volume::Status;

/// What Windows calls an `NTSTATUS`. Those below zero are errors.
pub type Code = i32;

const fn error(code: u32) -> Code {
    code.cast_signed()
}

pub const MORE_ROOM_NEEDED: Code = error(0x8000_0005);
pub const END_OF_FILE: Code = error(0xc000_0011);
pub const REFUSED: Code = error(0xc000_0022);
pub const TOO_SMALL: Code = error(0xc000_0023);
pub const INVALID_NAME: Code = error(0xc000_0033);
pub const NOT_FOUND: Code = error(0xc000_0034);
pub const NAME_TAKEN: Code = error(0xc000_0035);
/// The same, in the words of those who use files.
pub const FILE_EXISTS: Code = error(0x8007_0050);
/// Something on the way there is missing.
pub const PATH_NOT_FOUND: Code = error(0xc000_003a);
/// The network is to blame, which is what users should get to read.
pub const UNREACHABLE: Code = error(0xc000_00c4);
pub const INTERNAL: Code = error(0xc000_00e5);
pub const DELETED: Code = error(0xc000_0123);
pub const NOT_A_LINK: Code = error(0xc000_0275);

pub const FOLDER: u32 = 0x10;
pub const NORMAL: u32 = 0x80;
pub const LINK: u32 = 0x400;
/// Says that a link is one that everybody knows how to follow.
pub const SYMLINK: u32 = 0xa000_000c;

pub fn of(status: Status) -> Code {
    match status {
        Status::NotFound | Status::Stale => NOT_FOUND,
        Status::Io | Status::Later => UNREACHABLE,
        Status::Refused => REFUSED,
        Status::Exists => NAME_TAKEN,
        Status::NotAFolder => error(0xc000_0103),
        Status::IsAFolder => error(0xc000_00ba),
        Status::Invalid => error(0xc000_000d),
        Status::TooLarge => error(0xc000_0904),
        Status::Full => error(0xc000_007f),
        Status::NotEmpty => error(0xc000_0101),
        Status::Elsewhere => error(0xc000_00d4),
        Status::Unsupported => error(0xc000_00bb),
        Status::TooSmall => TOO_SMALL,
    }
}

/// Windows counts from 1601, in steps of 100 nanoseconds.
const BEFORE_1970: Duration = Duration::from_secs(11_644_473_600);

pub fn file_time(time: SystemTime) -> u64 {
    let since = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => BEFORE_1970 + since,
        Err(error) => BEFORE_1970.saturating_sub(error.duration()),
    };
    (since.as_nanos() / 100) as u64
}

pub fn system_time(time: u64) -> SystemTime {
    let since = Duration::from_micros(time / 10);
    match since.checked_sub(BEFORE_1970) {
        Some(since) => SystemTime::UNIX_EPOCH + since,
        None => SystemTime::UNIX_EPOCH,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_the_same() {
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(file_time(time), 133_444_736_000_000_000);
        assert_eq!(system_time(file_time(time)), time);
        assert_eq!(system_time(0), SystemTime::UNIX_EPOCH);
    }
}
