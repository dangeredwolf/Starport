use std::{
    fmt,
    str::FromStr,
    time::{Duration, SystemTime},
};

use starport_text::text;

use crate::{Error, ErrorKind, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

/// Drops dates that no calendar has. Some servers send them, and the apps have no way to represent them.
pub(crate) fn plausible(date: Option<SystemTime>) -> Option<SystemTime> {
    /// From the first of January of the year 1, and until the end of the year 9999.
    const RANGE: std::ops::Range<i64> = -62_135_596_800..253_402_300_800;
    date.filter(|date| {
        let seconds = match date.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_secs()),
            Err(error) => i64::try_from(error.duration().as_secs()).map(|before| -before - 1),
        };
        seconds.is_ok_and(|seconds| RANGE.contains(&seconds))
    })
}

/// How many bytes fit where a folder is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    /// What this user may still fill, which can be less than what is free.
    pub available: u64,
}

/// What a server told us about a file. `None` means it did not say, never "zero".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metadata {
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    /// Whether `modified` came from a listing that rounds times down to the minute (such as FTP
    /// `LIST`), rather than an exact timestamp.
    pub modified_rounded: bool,
    /// What a listing says about `modified`, if that was asked for separately and is more precise. Listings
    /// can be in another time zone, so they can only be compared with each other.
    pub listed: Option<SystemTime>,
    /// Unix permission bits, without the file type.
    pub mode: Option<u32>,
    pub owner: Option<(u32, u32)>,
    /// Differs between versions of a file, on servers that keep track of that.
    pub revision: Option<u64>,
}

impl Metadata {
    /// Something of which nothing else is known.
    pub fn new(kind: EntryKind) -> Self {
        Self {
            kind,
            size: None,
            modified: None,
            modified_rounded: false,
            listed: None,
            mode: None,
            owner: None,
            revision: None,
        }
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint {
            size: self.size,
            modified: self.modified,
            modified_rounded: self.modified.is_some() && self.modified_rounded,
            revision: self.revision,
        }
    }

    /// Whether this is about the `expected` version, which may be from a listing. Without dates only the size
    /// tells, and if the dates cannot be compared it is not.
    pub fn is_version(&self, expected: &Fingerprint) -> bool {
        let mut found = self.fingerprint();
        if expected.modified_rounded && self.listed.is_some() {
            (found.modified, found.modified_rounded) = (self.listed, true);
        }
        let has_dates = found.modified.is_some() && expected.modified.is_some();
        found.is_same_version(expected).unwrap_or(!has_dates)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Raw bytes, see [`RemotePath`](crate::RemotePath).
    pub name: Vec<u8>,
    pub metadata: Metadata,
}

/// Identifies a version of a file well enough to notice that somebody else changed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    /// True only when `modified` came from an imprecise listing (rounded down to the minute).
    pub modified_rounded: bool,
    pub revision: Option<u64>,
}

impl Fingerprint {
    /// Whether this and `other`, which may have come from different requests, are of the same version of
    /// a file. `None` if they do not say.
    pub fn is_same_version(&self, other: &Self) -> Option<bool> {
        if self.size.zip(other.size).is_some_and(|(a, b)| a != b) {
            return Some(false);
        }
        if let Some((a, b)) = self.revision.zip(other.revision) {
            return Some(a == b);
        }
        let (a, b) = self.modified.zip(other.modified)?;
        if self.modified_rounded != other.modified_rounded {
            return None;
        }
        // Some requests are answered in whole seconds, and others more precisely.
        let seconds = |time: SystemTime| match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => (i128::from(after.as_secs()), after.subsec_nanos()),
            Err(before) => (-(before.duration().as_nanos().div_ceil(1_000_000_000) as i128), 1),
        };
        let ((a_seconds, a_rest), (b_seconds, b_rest)) = (seconds(a), seconds(b));
        Some(a == b || (a_seconds == b_seconds && (a_rest == 0 || b_rest == 0)))
    }

    /// Whether any change after `now` would show. Times are often in whole seconds, so a file that was
    /// only just changed can change again without a trace.
    pub fn is_settled(&self, now: SystemTime) -> bool {
        let margin = match self.modified_rounded {
            // Minutes, and in the time zone of the server.
            true => Duration::from_secs(48 * 3600),
            false => Duration::from_secs(2),
        };
        let is_old = |time| now.duration_since(time).is_ok_and(|age| age > margin);
        self.revision.is_some() || self.modified.is_some_and(is_old)
    }
}

/// For keeping it somewhere, to be read back with `parse`.
impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.size {
            Some(size) => write!(f, "{size}")?,
            None => f.write_str("?")?,
        }
        match self.modified {
            Some(time) => {
                let mark = if self.modified_rounded { "~" } else { "" };
                match time.duration_since(SystemTime::UNIX_EPOCH) {
                    Ok(after) => write!(f, "@{mark}{}", after.as_nanos())?,
                    Err(before) => write!(f, "@{mark}-{}", before.duration().as_nanos())?,
                }
            }
            None => f.write_str("@?")?,
        }
        match self.revision {
            Some(revision) => write!(f, "#{revision:x}"),
            None => Ok(()),
        }
    }
}

impl FromStr for Fingerprint {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let parse = || {
            let (text, revision) = match text.split_once('#') {
                Some((text, revision)) => (text, Some(u64::from_str_radix(revision, 16).ok()?)),
                None => (text, None),
            };
            let (size, modified) = text.split_once('@')?;
            let size = if size == "?" { None } else { Some(size.parse().ok()?) };
            let (modified, modified_rounded) = if modified == "?" {
                (None, false)
            } else {
                let (rounded, modified) = match modified.strip_prefix('~') {
                    Some(rest) => (true, rest),
                    None => (false, modified),
                };
                let nanos = |digits: &str| {
                    let nanos: u128 = digits.parse().ok()?;
                    let seconds = u64::try_from(nanos / 1_000_000_000).ok()?;
                    Some(Duration::new(seconds, (nanos % 1_000_000_000) as u32))
                };
                let time = match modified.strip_prefix('-') {
                    Some(before) => SystemTime::UNIX_EPOCH.checked_sub(nanos(before)?)?,
                    None => SystemTime::UNIX_EPOCH.checked_add(nanos(modified)?)?,
                };
                (Some(time), rounded)
            };
            Some(Self { size, modified, modified_rounded, revision })
        };
        parse().ok_or_else(|| {
            Error::new(ErrorKind::InvalidInput, text!("{text} does not describe a version"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_that_no_calendar_has_are_left_out() {
        let at = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        for date in [at(0), at(1_700_000_000), at(0) - Duration::from_secs(60_000_000_000)] {
            assert_eq!(plausible(Some(date)), Some(date));
        }
        for date in [at(253_402_300_800), at(1 << 60), at(0) - Duration::from_secs(1 << 60)] {
            assert_eq!(plausible(Some(date)), None);
        }
    }

    #[test]
    fn rounded_dates_are_compared_with_each_other() {
        let at = |minutes: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(minutes * 60);
        // The listing is in a time zone that nobody knows.
        let listed = Metadata {
            size: Some(1),
            modified: Some(at(180)),
            modified_rounded: true,
            ..Metadata::new(EntryKind::File)
        };
        let exact = Metadata {
            modified: Some(at(60) + Duration::from_secs(42)),
            modified_rounded: false,
            listed: listed.modified,
            ..listed.clone()
        };
        let known = listed.fingerprint();
        assert!(listed.is_version(&known) && exact.is_version(&known));
        assert!(exact.is_version(&exact.fingerprint()));
        // Even if it looks like another time zone.
        let later = Metadata { modified: Some(at(180)), listed: Some(at(300)), ..exact.clone() };
        assert!(!later.is_version(&known) && !later.is_version(&exact.fingerprint()));
        assert!(!Metadata { size: Some(2), ..exact.clone() }.is_version(&known));
        // Nobody can tell.
        assert!(!Metadata { listed: None, ..exact.clone() }.is_version(&known));
        assert!(!listed.is_version(&exact.fingerprint()));
        // Some servers have no dates at all, so there is only the size.
        let undated = Metadata { modified: None, listed: None, ..exact };
        assert!(undated.is_version(&undated.fingerprint()));
    }

    #[test]
    fn fingerprints_survive_being_written_down() {
        let epoch = SystemTime::UNIX_EPOCH;
        for size in [None, Some(0), Some(u64::MAX)] {
            for modified in [
                None,
                Some(epoch),
                Some(epoch + Duration::new(1_734_800_000, 123_456_789)),
                Some(epoch - Duration::new(5, 1)),
            ] {
                for modified_rounded in [false, true] {
                    if modified.is_none() && modified_rounded {
                        continue;
                    }
                    for revision in [None, Some(0), Some(u64::MAX)] {
                        let fingerprint =
                            Fingerprint { size, modified, modified_rounded, revision };
                        let written = fingerprint.to_string();
                        assert_eq!(written.parse::<Fingerprint>().unwrap(), fingerprint);
                    }
                }
            }
        }
        for nonsense in [
            "",
            "1",
            "@",
            "1@",
            "1@~",
            "1@~?",
            "x@1",
            "1@x",
            "-1@1",
            "1@--1",
            "1@99999999999999999999999999999999999999",
            "1@1#",
            "1@1#x",
        ] {
            assert!(nonsense.parse::<Fingerprint>().is_err(), "{nonsense}");
        }
    }
}
