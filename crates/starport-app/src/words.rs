//! What is said to the user, where it does not depend on the desktop.

use starport_client::{Need, Progress, State, Status as Phase, summary, without_path};
use starport_core::{Error, ErrorKind, Totals};
use starport_text::{plural, separators, text};

use crate::{Direction, Transfer};

/// Like file managers count them: a kilobyte is a thousand bytes.
pub fn bytes(count: u64) -> String {
    if count < 1000 {
        return plural!(count, "{count} byte", "{count} bytes");
    }
    let mut value = count as f64;
    for unit in ["kB", "MB", "GB", "TB", "PB"] {
        value /= 1000.0;
        // Rounding must not lead to "1000.0 kB".
        if value < 999.95 || unit == "PB" {
            let size = format!("{value:.1}").replace('.', &separators().1);
            return match unit {
                "kB" => text!("{size} kB"),
                "MB" => text!("{size} MB"),
                "GB" => text!("{size} GB"),
                "TB" => text!("{size} TB"),
                _ => text!("{size} PB"),
            };
        }
    }
    unreachable!("the last unit takes everything")
}

/// Whom permissions are for, each with what they allow. The first bit is that of the first of both.
pub fn permission_classes() -> [String; 3] {
    [text!("Owner"), text!("Group"), text!("Others")]
}

pub fn permission_rights() -> [String; 3] {
    [text!("Read"), text!("Write"), text!("Execute")]
}

/// What else there is, starting with the bit before those.
pub fn special_permissions() -> [String; 3] {
    [text!("Set User ID"), text!("Set Group ID"), text!("Sticky")]
}

/// With something between the thousands.
pub fn number(count: u64) -> String {
    let digits = count.to_string();
    let (between, _) = separators();
    let mut text = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            text.push_str(&between);
        }
        text.push(digit);
    }
    text
}

pub fn items(count: usize) -> String {
    plural!(count, "{count} item", "{count} items", count = number(count as u64))
}

pub fn quoted(name: impl std::fmt::Display) -> String {
    text!("“{name}”")
}

/// The name if it is only one, or how many there are.
pub fn name_or_count<T>(all: &[T], name: impl FnOnce(&T) -> String) -> String {
    match all {
        [only] => quoted(name(only)),
        all => items(all.len()),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn capitalized(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map(|first| first.to_uppercase().chain(letters).collect()).unwrap_or_default()
}

fn time_left(seconds: u64) -> String {
    match seconds {
        0..60 => text!("{seconds} sec left"),
        60..3600 => text!("{minutes} min left", minutes = seconds.div_ceil(60)),
        _ => text!("{hours} hr left", hours = seconds.div_ceil(3600)),
    }
}

fn amount(totals: &Totals) -> String {
    let done = totals.files_done;
    let files = plural!(done, "{count} file", "{count} files", count = number(done));
    if totals.bytes == 0 {
        files
    } else {
        text!("{files}, {size}", size = bytes(totals.bytes_done))
    }
}

/// How much of it is done, in bytes.
pub(crate) fn part(done: u64, all: u64) -> String {
    text!("{done} of {all}", done = bytes(done), all = bytes(all))
}

fn progress(progress: &Progress) -> String {
    let Progress { totals, speed, seconds_left, .. } = progress;
    if totals.files == 0 {
        return text!("Preparing…");
    }
    let (done, all) = (number(totals.files_done), number(totals.files));
    let mut parts = Vec::new();
    if !totals.counted {
        if totals.files_done == 0 {
            return plural!(
                totals.files,
                "{count} file so far…",
                "{count} files so far…",
                count = all
            );
        }
        parts.push(plural!(totals.files, "{done} of {all}+ file", "{done} of {all}+ files"));
        if totals.bytes_done > 0 {
            parts.push(bytes(totals.bytes_done));
        }
    } else {
        if totals.files > 1 {
            parts.push(plural!(totals.files, "{done} of {all} file", "{done} of {all} files"));
        }
        if totals.bytes > 0 {
            parts.push(part(totals.bytes_done, totals.bytes));
        }
    }
    if let Some(speed) = speed
        && (!totals.counted || totals.bytes > totals.bytes_done)
    {
        parts.push(text!("{size}/s", size = bytes(*speed)));
    }
    if let Some(seconds) = seconds_left {
        parts.push(time_left(*seconds));
    }
    if parts.is_empty() { text!("Waiting…") } else { parts.join(" – ") }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub title: String,
    pub detail: String,
    /// From 0 to 1, while it is going on.
    pub progress: Option<f64>,
    pub is_problem: bool,
}

/// What a transfer does while it is going on.
pub fn doing(direction: Direction, what: &str, place: &str) -> String {
    match direction {
        Direction::Download => text!("Downloading {what}"),
        Direction::Upload => text!("Uploading {what} to “{place}”"),
        Direction::Copy => text!("Copying {what} to “{place}”"),
        Direction::Move => text!("Moving {what} to “{place}”"),
        Direction::Delete => text!("Deleting {what}"),
    }
}

fn done(direction: Direction, what: &str, place: &str) -> String {
    match direction {
        Direction::Download => text!("Downloaded {what}"),
        Direction::Upload => text!("Uploaded {what} to “{place}”"),
        Direction::Copy => text!("Copied {what} to “{place}”"),
        Direction::Move => text!("Moved {what} to “{place}”"),
        Direction::Delete => text!("Deleted {what}"),
    }
}

fn done_with_problems(direction: Direction, what: &str) -> String {
    match direction {
        Direction::Download => text!("Downloaded {what}, with problems"),
        Direction::Upload => text!("Uploaded {what}, with problems"),
        Direction::Copy => text!("Copied {what}, with problems"),
        Direction::Move => text!("Moved {what}, with problems"),
        Direction::Delete => text!("Deleted {what}, with problems"),
    }
}

fn not_done(direction: Direction, what: &str, place: &str) -> String {
    match direction {
        Direction::Download => text!("Couldn't download {what}"),
        Direction::Upload => text!("Couldn't upload {what} to “{place}”"),
        Direction::Copy => text!("Couldn't copy {what} to “{place}”"),
        Direction::Move => text!("Couldn't move {what} to “{place}”"),
        Direction::Delete => text!("Couldn't delete {what}"),
    }
}

/// Why a transfer does not go on right now. `None` if it does, or if it is over.
fn waiting(transfer: &Transfer) -> Option<String> {
    let server = transfer.server();
    let name = server.title();
    let now = transfer.progress();
    let has_begun = now.totals.bytes_done > 0 || now.totals.files_done > 0;
    let done = has_begun.then(|| progress(&Progress { speed: None, seconds_left: None, ..now }));
    let with_amount = |text: String| match &done {
        Some(done) => format!("{text} – {done}"),
        None => text,
    };
    Some(match transfer.phase() {
        Phase::Queued => with_amount(text!("Waiting for other transfers")),
        Phase::Pausing => text!("Pausing…"),
        Phase::Paused => with_amount(text!("Paused")),
        Phase::WaitingForConnection => match (transfer.trouble(), transfer.retries_in()) {
            (Some(reason), Some(time)) => {
                text!("{reason}. Trying again in {seconds} sec", seconds = time.as_secs().max(1))
            }
            (Some(reason), None) => reason,
            (None, _) => with_amount(text!("Waiting for “{name}”")),
        },
        Phase::WaitingForUser => match transfer.need()? {
            Need::SignIn => text!("Resume to sign in to “{name}”"),
            Need::Conflict => text!("Something with this name already exists"),
            Need::Consent if transfer.direction == Direction::Move => {
                text!("Interrupted. Resume to go on moving, which deletes the originals")
            }
            Need::Consent => {
                text!("Interrupted. Resume to go on replacing files, which may have changed since")
            }
            Need::Server if transfer.app_knows_server() => {
                text!("“{name}” has another address now. Resume if it is still the same server")
            }
            Need::Server => text!("“{name}” is not saved any more"),
        },
        _ => return None,
    })
}

/// What there is to say about something in a transfer.
pub(crate) fn part_status(name: &str, state: &State, totals: &Totals) -> Status {
    let (detail, is_problem) = match state {
        State::Running if totals.files_done == 0 && totals.bytes_done == 0 => {
            (text!("Preparing…"), false)
        }
        State::Running => (part(totals.bytes_done, totals.bytes), false),
        State::Waiting => (text!("Waiting…"), false),
        State::Interrupted => (text!("Interrupted"), false),
        State::Skipped => (text!("Skipped"), false),
        State::Cancelled => (text!("Stopped"), false),
        State::Failed(error) => (without_path(&error.message, name).to_owned(), true),
        State::Done { problems, .. } => match &problems[..] {
            [] => (text!("Done"), false),
            [first, ..] => (summary(first), true),
        },
    };
    let is_counted = matches!(state, State::Running) && totals.counted && totals.bytes > 0;
    let progress = is_counted.then(|| totals.bytes_done as f64 / totals.bytes as f64);
    Status { title: name.into(), detail, progress, is_problem }
}

pub(crate) fn file_status(path: &str, done: u64, size: u64) -> Status {
    let progress = (size > 0).then(|| done.min(size) as f64 / size as f64);
    Status { title: path.into(), detail: part(done, size), progress, is_problem: false }
}

pub(crate) fn file_done(path: &str) -> Status {
    Status { title: path.into(), detail: text!("Done"), progress: None, is_problem: false }
}

/// Where things come from and where they are going to.
pub fn route(transfer: &Transfer) -> String {
    let (server, place) = (transfer.server(), &transfer.place);
    let name = server.title();
    match (transfer.direction, transfer.source()) {
        (Direction::Download, _) => text!("From “{name}” to “{place}”"),
        (Direction::Delete, _) => text!("On “{name}”"),
        (_, Some(source)) => {
            text!("From “{source}” to “{place}” on “{name}”", source = source.title())
        }
        (_, None) => text!("To “{place}” on “{name}”"),
    }
}

pub fn status(transfer: &Transfer) -> Status {
    if let Some(detail) = waiting(transfer) {
        let what = name_or_count(&transfer.items(), |item| item.name.clone());
        return Status {
            title: doing(transfer.direction, &what, &transfer.place),
            detail,
            progress: transfer.progress().permille.map(|part| f64::from(part) / 1000.0),
            is_problem: false,
        };
    }
    let active = transfer.is_active();
    let mut items = transfer.items();
    let total = items.len();
    let skipped = if active { 0 } else { items.iter().filter(|item| item.was_skipped()).count() };
    let partial = skipped > 0 && skipped < total;
    if partial {
        items.retain(|item| !item.was_skipped());
    }
    let what = name_or_count(&items, |item| item.name.clone());
    let (direction, place) = (transfer.direction, transfer.place.as_str());
    if active {
        let now = transfer.progress();
        return Status {
            title: doing(direction, &what, place),
            detail: progress(&now),
            progress: Some(f64::from(now.permille.unwrap_or(0)) / 1000.0),
            is_problem: false,
        };
    }
    let totals = transfer.totals();
    let problems = transfer.problems();
    let is_problem = !problems.is_empty();
    let (title, mut detail) = if is_problem {
        let title = match transfer.has_failed() {
            true => not_done(direction, &what, place),
            false => done_with_problems(direction, &what),
        };
        let detail = match problems.as_slice() {
            [problem] => problem.clone(),
            problems => plural!(
                problems.len(),
                "{count} problem. {first}",
                "{count} problems. {first}",
                count = number(problems.len() as u64),
                first = problems[0]
            ),
        };
        (title, detail)
    } else if transfer.was_cancelled() {
        (text!("Stopped: {what}"), amount(&totals))
    } else if skipped > 0 && skipped == total {
        (text!("Skipped {what}"), text!("Nothing was replaced."))
    } else {
        (done(direction, &what, place), amount(&totals))
    };
    if partial {
        detail += " – ";
        detail +=
            &plural!(skipped, "{count} skipped", "{count} skipped", count = number(skipped as u64));
    }
    Status { title, detail, progress: None, is_problem }
}

/// Why there are no files to see: a title and the details.
pub fn failure(error: &Error, server: &str) -> (String, String) {
    let title = match error.kind {
        ErrorKind::Cancelled => return (text!("Stopped"), String::new()),
        ErrorKind::Unreachable => text!("Couldn't Connect to “{server}”"),
        ErrorKind::AuthenticationFailed => text!("Couldn't Log In to “{server}”"),
        ErrorKind::Untrusted => text!("The Identity of “{server}” Was Not Accepted"),
        ErrorKind::ConnectionLost | ErrorKind::TimedOut => {
            text!("Lost Contact with “{server}”")
        }
        ErrorKind::NotFound => text!("This Folder Does Not Exist"),
        ErrorKind::PermissionDenied => text!("You May Not Open This Folder"),
        _ => text!("Something Went Wrong"),
    };
    (title, error.message.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_bytes() {
        let said = [0, 1, 999, 1000, 999_949, 999_950, 1_500_000, u64::MAX].map(bytes);
        let expected = [
            "0 bytes",
            "1 byte",
            "999 bytes",
            "1.0 kB",
            "999.9 kB",
            "1.0 MB",
            "1.5 MB",
            "18446.7 PB",
        ];
        assert_eq!(said, expected);
        assert_eq!([7, 1000, 1_234_567].map(number), ["7", "1,000", "1,234,567"]);
    }

    #[test]
    fn describes_progress() {
        let say = |files, files_done, bytes, bytes_done, counted, speed| {
            let totals = Totals { files, files_done, bytes, bytes_done, counted };
            progress(&starport_client::progress(totals, speed))
        };
        assert_eq!(say(0, 0, 0, 0, false, None), "Preparing…");
        assert_eq!(say(1200, 0, 9, 0, false, None), "1,200 files so far…");
        assert_eq!(
            say(1200, 350, 900_000, 250_000, false, Some(500_000.0)),
            "350 of 1,200+ files – 250.0 kB – 500.0 kB/s"
        );
        assert_eq!(
            say(3, 1, 10_000_000, 4_000_000, true, Some(100_000.0)),
            "1 of 3 files – 4.0 MB of 10.0 MB – 100.0 kB/s – 1 min left"
        );
        assert_eq!(say(1, 0, 0, 0, true, None), "Waiting…");
    }
}
