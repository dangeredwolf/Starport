//! Reads directory listings, and says `None` for whatever the server left out.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};

use crate::{Entry, EntryKind, Metadata};

/// What to ask for with `OPTS MLST` if a server offers permissions, but leaves them out otherwise. Takes
/// what it says about that itself: `type*;size*;modify*;unix.mode;`, with a star at all that it sends.
pub fn with_permissions(offered: &str) -> Option<String> {
    let is_mode = |fact: &&str| fact.eq_ignore_ascii_case("unix.mode");
    let mode = offered.split(';').map(str::trim).find(is_mode)?;
    let sent = offered.split(';').filter_map(|fact| fact.trim().strip_suffix('*'));
    Some(sent.chain([mode]).map(|fact| format!("{fact};")).collect())
}

/// One line of `MLSD` or `MLST` (RFC 3659): `type=file;size=12;modify=20260102030405; name`.
///
/// `None` for lines that are not about an entry of the folder.
pub fn parse_facts(line: &[u8]) -> Option<Entry> {
    let space = line.iter().position(|b| *b == b' ')?;
    let facts = std::str::from_utf8(&line[..space]).ok()?;
    // MLST may answer with the full path.
    let name = line[space + 1..].rsplit(|b| *b == b'/').next()?.to_vec();

    let mut metadata = Metadata::new(EntryKind::Other);
    let (mut uid, mut gid) = (None, None);
    for fact in facts.split(';') {
        let Some((key, value)) = fact.split_once('=') else { continue };
        match key.to_ascii_lowercase().as_str() {
            "type" => {
                let value = value.to_ascii_lowercase();
                metadata.kind = match value.as_str() {
                    "cdir" | "pdir" => return None,
                    "file" => EntryKind::File,
                    "dir" => EntryKind::Directory,
                    // `OS.unix=slink:/target` and its many variations.
                    _ if value.contains("link") => EntryKind::Symlink,
                    _ => EntryKind::Other,
                };
            }
            "size" => metadata.size = value.parse().ok(),
            "modify" => metadata.modified = parse_time(value),
            "unix.mode" => {
                // Servers made with pyftpdlib write numbers the way Python does.
                let digits = value.strip_prefix("0o").unwrap_or(value);
                metadata.mode = u32::from_str_radix(digits, 8).ok().map(|m| m & 0o7777);
            }
            "unix.uid" | "unix.owner" => uid = uid.or(value.parse().ok()),
            "unix.gid" | "unix.group" => gid = gid.or(value.parse().ok()),
            _ => {}
        }
    }
    metadata.owner = uid.zip(gid);
    (!matches!(name.as_slice(), b"" | b"." | b"..")).then_some(Entry { name, metadata })
}

/// `YYYYMMDDHHMMSS[.fraction]` in UTC. The fraction is dropped, as `MDTM` may not include it.
pub fn parse_time(value: &str) -> Option<SystemTime> {
    let digits = value.split('.').next()?;
    if digits.len() != 14 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let field = |range: std::ops::Range<usize>| digits[range].parse().ok();
    utc_time(
        digits[..4].parse().ok()?,
        field(4..6)?,
        field(6..8)?,
        field(8..10)?,
        field(10..12)?,
        field(12..14)?,
    )
}

/// `None` for dates that do not exist. A leap second counts as the one after it.
fn utc_time(year: i16, month: i8, day: i8, hour: i8, min: i8, sec: i8) -> Option<SystemTime> {
    if !(0..=60).contains(&sec) {
        return None;
    }
    let minute = DateTime::new(year, month, day, hour, min, 0, 0).ok()?;
    let seconds = TimeZone::UTC.to_timestamp(minute).ok()?.as_second() + i64::from(sec);
    Some(UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).ok()?))
}

/// Recognize only a complete Pure-FTPd long listing including hidden names.
/// For ambiguous lines (including symlinks with an arrow in the name), use
/// the usual MLSD path. A positive match also needs MLSD for full metadata.
pub fn confirms_absence(body: &[u8], name: &[u8]) -> bool {
    if name.is_empty() || name.iter().any(u8::is_ascii_control) || name.starts_with(b" ") {
        return false;
    }
    let Some(lines) =
        body.strip_prefix(b"213-STAT\r\n").and_then(|b| b.strip_suffix(b"213 End.\r\n"))
    else {
        return false;
    };
    let mut here = false;
    let mut parent = false;
    for line in lines.split_inclusive(|b| *b == b'\n') {
        let Some(line) = line.strip_suffix(b"\r\n") else { return false };
        let Some(entry) = parse_posix_entry(line) else { return false };
        if entry.metadata.kind == EntryKind::Symlink || entry.name == name {
            return false;
        }
        match entry.name.as_slice() {
            b"." if entry.metadata.kind == EntryKind::Directory => here = true,
            b".." if entry.metadata.kind == EntryKind::Directory => parent = true,
            _ => {}
        }
    }
    here && parent
}

/// One line of `LIST`, which has no defined format. Unix and DOS styles cover nearly everything.
pub fn parse_list(line: &[u8]) -> Option<Entry> {
    let trimmed = line.trim_ascii();
    if trimmed.is_empty() || trimmed.starts_with(b"total ") {
        return None;
    }
    if let Some(entry) = parse_posix_entry(line) {
        return (!matches!(entry.name.as_slice(), b"." | b"..")).then_some(entry);
    }
    if let Some(entry) = parse_dos(line) {
        return Some(entry);
    }
    tracing::warn!(line = %String::from_utf8_lossy(line), "cannot read a line of the listing");
    None
}

fn take_token(input: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut i = 0;
    while i < input.len() && input[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    while i < input.len() && !input[i].is_ascii_whitespace() {
        i += 1;
    }
    (i > start).then_some((&input[start..i], &input[i..]))
}

fn parse_u64_ascii(bytes: &[u8]) -> Option<u64> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn parse_month(token: &[u8]) -> Option<i8> {
    if token.len() != 3 {
        return None;
    }
    let lower = [
        token[0].to_ascii_lowercase(),
        token[1].to_ascii_lowercase(),
        token[2].to_ascii_lowercase(),
    ];
    Some(match &lower {
        b"jan" => 1,
        b"feb" => 2,
        b"mar" => 3,
        b"apr" => 4,
        b"may" => 5,
        b"jun" => 6,
        b"jul" => 7,
        b"aug" => 8,
        b"sep" => 9,
        b"oct" => 10,
        b"nov" => 11,
        b"dec" => 12,
        _ => return None,
    })
}

fn parse_posix_entry(line: &[u8]) -> Option<Entry> {
    let (perms, rest) = take_token(line)?;
    if perms.len() < 10 {
        return None;
    }
    let kind = match perms[0] {
        b'-' => EntryKind::File,
        b'd' => EntryKind::Directory,
        b'l' => EntryKind::Symlink,
        _ => return None,
    };
    let mode = parse_permissions(&perms[1..10])?;
    // Link count, owner, group, size.
    let (links, rest) = take_token(rest)?;
    parse_u64_ascii(links)?;
    let (_, rest) = take_token(rest)?;
    let (_, rest) = take_token(rest)?;
    let (size_tok, rest) = take_token(rest)?;
    let size = parse_u64_ascii(size_tok)?;
    // Date: `Mon DD YYYY` or `Mon DD HH:MM`.
    let (month_tok, rest) = take_token(rest)?;
    let month = parse_month(month_tok)?;
    let (day_tok, rest) = take_token(rest)?;
    let day = i8::try_from(parse_u64_ascii(day_tok)?).ok()?;
    let (year_or_time, rest) = take_token(rest)?;
    let modified = parse_posix_date(month, day, year_or_time)?;

    // Only the first separator belongs to LIST. The filename may start with spaces.
    let (separator, mut name) = rest.split_first()?;
    if !separator.is_ascii_whitespace() {
        return None;
    }
    if kind == EntryKind::Symlink
        && let Some(pos) = name.windows(4).position(|w| w == b" -> ")
    {
        name = &name[..pos];
    }
    if name.is_empty() {
        return None;
    }
    let metadata = Metadata {
        kind,
        size: (kind == EntryKind::File).then_some(size),
        modified: Some(modified),
        modified_rounded: true,
        listed: None,
        mode: Some(mode),
        // Usually names here, and numbers would be the server's idea of them.
        owner: None,
        revision: None,
    };
    Some(Entry { name: name.to_vec(), metadata })
}

fn parse_posix_date(month: i8, day: i8, year_or_time: &[u8]) -> Option<SystemTime> {
    if let Some(colon) = year_or_time.iter().position(|b| *b == b':') {
        let hour = i8::try_from(parse_u64_ascii(&year_or_time[..colon])?).ok()?;
        let min = i8::try_from(parse_u64_ascii(&year_or_time[colon + 1..])?).ok()?;
        recent_time(SystemTime::now(), month, day, hour, min)
    } else if year_or_time.len() == 4 {
        let year = i16::try_from(parse_u64_ascii(year_or_time)?).ok()?;
        utc_time(year, month, day, 0, 0, 0)
    } else {
        None
    }
}

/// The last time that it was this date. Servers leave out the year if that is not long ago.
fn recent_time(now: SystemTime, month: i8, day: i8, hour: i8, min: i8) -> Option<SystemTime> {
    let year = TimeZone::UTC.to_datetime(Timestamp::try_from(now).ok()?).year();
    // Their clock may be ahead, or in another time zone.
    let latest = now + Duration::from_secs(86_400);
    // February 29 may be missing from one of these years.
    [year, year - 1]
        .into_iter()
        .filter_map(|year| utc_time(year, month, day, hour, min, 0))
        .find(|time| *time <= latest)
}

/// Parses a Windows/DOS IIS `LIST` line: `MM-DD-YY  HH:MMAM  (<DIR> | size)  name`.
fn parse_dos(line: &[u8]) -> Option<Entry> {
    let (date_tok, rest) = take_token(line)?;
    let date_str = std::str::from_utf8(date_tok).ok()?;
    let mut parts = date_str.split('-');
    let month: i8 = parts.next()?.parse().ok()?;
    let day: i8 = parts.next()?.parse().ok()?;
    let raw_year = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let year: i16 = match raw_year.len() {
        2 => {
            let yy: i16 = raw_year.parse().ok()?;
            if yy < 70 { 2000 + yy } else { 1900 + yy }
        }
        4 => raw_year.parse().ok()?,
        _ => return None,
    };

    let (time_tok, mut rest) = take_token(rest)?;
    let time_str = std::str::from_utf8(time_tok).ok()?;
    let (hm, ampm) = if time_str.len() >= 2
        && (time_tok[time_tok.len() - 2..].eq_ignore_ascii_case(b"AM")
            || time_tok[time_tok.len() - 2..].eq_ignore_ascii_case(b"PM"))
    {
        (&time_str[..time_str.len() - 2], &time_str[time_str.len() - 2..])
    } else {
        let (meridiem, after) = take_token(rest)?;
        rest = after;
        (time_str, std::str::from_utf8(meridiem).ok()?)
    };
    let (h_str, m_str) = hm.split_once(':')?;
    let mut hour: i8 = h_str.parse().ok()?;
    let min: i8 = m_str.parse().ok()?;
    if !(1..=12).contains(&hour) {
        return None;
    }
    if ampm.eq_ignore_ascii_case("AM") {
        if hour == 12 {
            hour = 0;
        }
    } else if ampm.eq_ignore_ascii_case("PM") {
        if hour != 12 {
            hour += 12;
        }
    } else {
        return None;
    }
    let modified = utc_time(year, month, day, hour, min, 0)?;

    let (kind_or_size, rest) = take_token(rest)?;
    let (kind, size) = if kind_or_size.eq_ignore_ascii_case(b"<DIR>") {
        (EntryKind::Directory, None)
    } else {
        let mut size: u64 = 0;
        let mut saw_digit = false;
        for &b in kind_or_size {
            if b == b',' {
                continue;
            }
            if !b.is_ascii_digit() {
                return None;
            }
            saw_digit = true;
            size = size.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
        }
        if !saw_digit {
            return None;
        }
        (EntryKind::File, Some(size))
    };

    let mut name = rest;
    if !name.first().is_some_and(u8::is_ascii_whitespace) {
        return None;
    }
    while let Some((first, tail)) = name.split_first() {
        if first.is_ascii_whitespace() { name = tail } else { break }
    }
    if matches!(name, b"" | b"." | b"..") {
        return None;
    }
    let metadata = Metadata {
        kind,
        size,
        modified: Some(modified),
        modified_rounded: true,
        listed: None,
        mode: None,
        owner: None,
        revision: None,
    };
    Some(Entry { name: name.to_vec(), metadata })
}

fn parse_permissions(bytes: &[u8]) -> Option<u32> {
    let mut mode = 0;
    for (index, &b) in bytes.iter().enumerate() {
        let bit = 0o400 >> index;
        let special = 0o4000 >> (index / 3);
        match b {
            b'-' => {}
            b'r' | b'w' | b'x' => mode |= bit,
            b's' | b't' => mode |= bit | special,
            b'S' | b'T' => mode |= special,
            _ => return None,
        }
    }
    Some(mode)
}

#[cfg(test)]
mod tests {
    #[test]
    fn list_names_and_malformed_dates() {
        let entry =
            super::parse_posix_entry(b"-rw-r--r-- 1 me me 5 Jan 01 2024  report.txt").unwrap();
        assert_eq!(entry.name, b" report.txt");
        assert!(super::parse_dos("01-02-24  € x".as_bytes()).is_none());
    }
    use super::*;

    #[test]
    fn status_requires_a_complete_hidden_listing() {
        let status = |line: &str| {
            format!(
                "213-STAT\r\ndrwx------ 1 user group 42 Dec 25 10:00 .\r\n\
             drwx------ 1 user group 42 Dec 25 10:00 ..\r\n{line}213 End.\r\n"
            )
        };
        let listing = status("-rw-r--r-- 1 user group 3 Dec 25 10:00 .hidden\r\n");
        assert!(confirms_absence(listing.as_bytes(), b"missing"));
        assert!(!confirms_absence(listing.as_bytes(), b".hidden"));
        assert!(!confirms_absence(listing.as_bytes(), b" hidden"));
        assert!(!confirms_absence(listing.as_bytes(), b"tab\there"));
        let directory = status("drwx------ 1 user group 3 Dec 25 10:00 ends .\r\n");
        assert!(!confirms_absence(directory.as_bytes(), b"ends ."));
        assert!(!confirms_absence(listing.trim_end().as_bytes(), b"missing"));
        assert!(!confirms_absence(b"213-STAT\r\n213 End.\r\n", b"missing"));
        assert!(!confirms_absence(status("truncated\r\n").as_bytes(), b"missing"));
        let link = status("lrwxrwxrwx 1 user group 3 Dec 25 10:00 link -> target\r\n");
        assert!(!confirms_absence(link.as_bytes(), b"link"));
    }

    fn at(seconds: u64) -> Option<SystemTime> {
        Some(UNIX_EPOCH + Duration::from_secs(seconds))
    }

    #[test]
    fn reads_permissions_the_way_python_writes_them() {
        let line = b"modify=20261224012123;size=2;type=file;unique=2fg2f139;unix.mode=0o640; a.txt";
        assert_eq!(parse_facts(line).unwrap().metadata.mode, Some(0o640));
    }

    #[test]
    fn asks_for_permissions_only_if_they_are_offered_and_left_out() {
        let offered = "type*;perm*;size*;modify*;unique*;unix.mode;unix.uid;";
        assert_eq!(
            with_permissions(offered).as_deref(),
            Some("type;perm;size;modify;unique;unix.mode;")
        );
        for fine in ["type*;size*;UNIX.mode*;", "type*;size*;modify*;", ""] {
            assert_eq!(with_permissions(fine), None, "{fine}");
        }
    }

    #[test]
    fn facts() {
        let line = b"type=file;size=1234;modify=20201019151930.123;UNIX.mode=0640;UNIX.uid=1000;UNIX.gid=33; a b; c.txt";
        let entry = parse_facts(line).unwrap();
        assert_eq!(entry.name, b"a b; c.txt");
        assert_eq!(
            entry.metadata,
            Metadata {
                kind: EntryKind::File,
                size: Some(1234),
                modified: at(1_603_120_770),
                modified_rounded: false,
                listed: None,
                mode: Some(0o640),
                owner: Some((1000, 33)),
                revision: None,
            }
        );
    }

    #[test]
    fn missing_facts_are_unknown_rather_than_invented() {
        let metadata = parse_facts(b"type=file; x").unwrap().metadata;
        assert_eq!((metadata.size, metadata.modified, metadata.mode), (None, None, None));
    }

    #[test]
    fn skips_the_folder_itself_and_knows_links() {
        assert_eq!(parse_facts(b"type=cdir;modify=20201019151930; /srv"), None);
        assert_eq!(parse_facts(b"type=pdir; .."), None);
        let link = parse_facts(b"type=OS.unix=slink:/target; link").unwrap();
        assert_eq!(link.metadata.kind, EntryKind::Symlink);
    }

    #[test]
    fn times() {
        assert_eq!(parse_time("19700101000000"), at(0));
        assert_eq!(parse_time("20240229120000"), at(1_709_208_000));
        assert_eq!(parse_time("20000301000000"), at(951_868_800));
        assert_eq!(parse_time("20241399000000"), None);
        assert_eq!(parse_time("20230229120000"), None);
        assert_eq!(parse_time("20240231120000"), None);
        // Leap seconds do exist.
        assert_eq!(parse_time("20161231235960"), at(1_483_228_800));
        assert_eq!(parse_time("20161231235961"), None);
        assert_eq!(parse_time("yesterday"), None);
    }

    #[test]
    fn dates_without_a_year_are_the_last_of_their_kind() {
        let recent =
            |now: &str, month, day| recent_time(parse_time(now).unwrap(), month, day, 12, 0);
        assert_eq!(recent("20240601000000", 2, 29), at(1_709_208_000));
        assert_eq!(recent("20250110000000", 2, 29), at(1_709_208_000));
        assert_eq!(recent("20250110000000", 12, 31), at(1_735_646_400));
        // Tomorrow, where the server is.
        assert_eq!(recent("20241231000000", 12, 31), at(1_735_646_400));
        assert_eq!(recent("20260601000000", 2, 30), None);
    }

    #[test]
    fn unix_and_dos_lists() {
        let entry =
            parse_list(b"-rwsr-x--T 1 user group 1234 Nov 5 2020 example file.txt").unwrap();
        assert_eq!(entry.name, b"example file.txt");
        assert_eq!(entry.metadata.mode, Some(0o5750));
        assert_eq!(entry.metadata.size, Some(1234));
        let link = parse_list(b"lrwxrwxrwx 1 user group 4 Nov 5 2020 here -> /there").unwrap();
        assert_eq!((link.name.as_slice(), link.metadata.kind), (&b"here"[..], EntryKind::Symlink));
        let dos = parse_list(b"04-08-14  03:09PM  403   readme.txt").unwrap();
        assert_eq!(
            (dos.name.as_slice(), dos.metadata.mode, dos.metadata.size),
            (&b"readme.txt"[..], None, Some(403))
        );
        let dos_dir = parse_list(b"04-08-14  03:09PM  <DIR>   folder name").unwrap();
        assert_eq!(
            (dos_dir.name.as_slice(), dos_dir.metadata.kind),
            (&b"folder name"[..], EntryKind::Directory)
        );
        assert_eq!(parse_list(b"total 12"), None);
    }

    #[test]
    fn names_that_are_not_utf8_survive() {
        let entry = parse_list(b"-rw-r--r-- 1 u g 1 Nov 5 2020 caf\xe9 \xff ok \xc3\xa9").unwrap();
        assert_eq!(entry.name, b"caf\xe9 \xff ok \xc3\xa9");
    }
}
