//! Has the server calculate the hash of a file, which takes a shell there and a program that can do it.
//!
//! Many servers have neither, and some show other files over SFTP than in a shell. So anything unexpected
//! means that the file has to be downloaded instead.

use std::time::{Duration, SystemTime};

use russh::ChannelMsg;
use starport_text::{text, text_later};
use tokio::time::timeout;

use super::{Connection, Error, ErrorKind, Result, sudo::Opening};
use crate::{HashAlgorithm, Metadata, RemotePath, error::deadline};

/// Comes before what the script says about the file, as the shell may print something of its own.
const MARK: &str = "[starport-hash]";
/// Without any sign of our script, there is something else.
const START: Duration = Duration::from_secs(15);
/// The script says something every few seconds, however long it takes.
const SILENCE: Duration = Duration::from_secs(30);
/// Much more than the script ever says in a day.
const MOST_OUTPUT: usize = 256 * 1024;

/// `None` if the server cannot do it, or not for the file that `metadata` is about. Only fails if the
/// connection does.
pub(super) async fn hash(
    connection: &Connection,
    path: &RemotePath,
    algorithm: HashAlgorithm,
    metadata: &Metadata,
) -> Result<Option<String>> {
    let Some(script) = script(path, algorithm) else { return Ok(None) };
    let Some(version) = version(metadata) else { return Ok(None) };
    if connection.is_windows_openssh {
        return Ok(None);
    }
    let start = async {
        let mut opening = Opening(Some(connection.handle.channel_open_session().await?));
        let channel = opening.0.as_mut().expect("just opened");
        // The script goes to its input, as there is no telling how the shell of the user reads quotes.
        channel.exec(true, "sh").await?;
        channel.data(&script[..]).await?;
        channel.eof().await?;
        Ok::<_, russh::Error>(opening)
    };
    let mut opening = match timeout(START, start).await {
        Ok(Ok(opening)) => opening,
        _ if connection.is_closed() => return Err(lost()),
        _ => return Ok(None),
    };
    let channel = opening.0.as_mut().expect("just opened");
    let mut answer = Answer::new(algorithm, version);
    loop {
        let message = match answer.has_started {
            true => {
                let step = text_later!("calculating the hash");
                deadline(SILENCE, step, async { Ok(channel.wait().await) }).await?
            }
            false => match timeout(START, channel.wait()).await {
                Ok(message) => message,
                Err(_) => return Ok(None),
            },
        };
        match message {
            Some(ChannelMsg::Data { data }) => match answer.take(&data) {
                Reading::More => {}
                Reading::Done(hash) => return Ok(hash),
            },
            Some(ChannelMsg::Failure | ChannelMsg::Eof | ChannelMsg::Close) => return Ok(None),
            None if connection.is_closed() => return Err(lost()),
            None => return Ok(None),
            Some(_) => {}
        }
    }
}

fn lost() -> Error {
    Error::new(ErrorKind::ConnectionLost, text!("the connection was lost"))
}

/// Size and time of a file, like the script says them.
fn version(metadata: &Metadata) -> Option<String> {
    let modified = metadata.modified?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some(format!("{} {}", metadata.size?, modified.as_secs()))
}

#[derive(Debug, PartialEq)]
enum Reading {
    More,
    Done(Option<String>),
}

struct Answer {
    algorithm: HashAlgorithm,
    version: String,
    has_started: bool,
    hash: Option<String>,
    /// Not a whole line yet.
    rest: Vec<u8>,
    size: usize,
}

impl Answer {
    fn new(algorithm: HashAlgorithm, version: String) -> Self {
        Self { algorithm, version, has_started: false, hash: None, rest: Vec::new(), size: 0 }
    }

    fn take(&mut self, data: &[u8]) -> Reading {
        self.size += data.len();
        if self.size > MOST_OUTPUT {
            return Reading::Done(None);
        }
        self.rest.extend_from_slice(data);
        while let Some(end) = self.rest.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.rest.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            if let Some(version) = line.strip_prefix(MARK) {
                // Another file, or one that has changed in the meantime.
                if version.trim() != self.version {
                    return Reading::Done(None);
                }
                if self.has_started {
                    return Reading::Done(self.hash.take());
                }
                self.has_started = true;
            } else if self.has_started && self.hash.is_none() {
                // Most programs also say what the file is called.
                let first = line.split_whitespace().next().unwrap_or_default();
                self.hash = self.algorithm.parse(first);
            }
        }
        Reading::More
    }
}

/// For any POSIX shell. Says which file it is before and after, and a dot every now and then. Once nobody
/// listens any more, it stops reading the file.
fn script(path: &RemotePath, algorithm: HashAlgorithm) -> Option<Vec<u8>> {
    let path = path.as_bytes();
    if !path.starts_with(b"/") || path.contains(&0) {
        return None;
    }
    // From GNU and BusyBox, from Perl on a Mac, from BSD, and what nearly everybody has.
    let programs: &[&str] = match algorithm {
        HashAlgorithm::Md5 => &["md5sum", "md5", "openssl dgst -md5 -r"],
        HashAlgorithm::Sha1 => &["sha1sum", "shasum -a 1", "sha1", "openssl dgst -sha1 -r"],
        HashAlgorithm::Sha256 => {
            &["sha256sum", "shasum -a 256", "sha256", "openssl dgst -sha256 -r"]
        }
        HashAlgorithm::Sha512 => {
            &["sha512sum", "shasum -a 512", "sha512", "openssl dgst -sha512 -r"]
        }
        HashAlgorithm::Blake3 => &["b3sum"],
    };
    let mut script = b"f='".to_vec();
    for byte in path {
        match byte {
            b'\'' => script.extend_from_slice(b"'\\''"),
            byte => script.push(*byte),
        }
    }
    let find: String = programs
        .iter()
        .map(|program| {
            let name = program.split(' ').next().unwrap_or_default();
            format!("  command -v {name} >/dev/null 2>&1 && exec {program}\n")
        })
        .collect();
    script.extend_from_slice(
        format!(
            r#"'
PATH=$PATH:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
look() {{
  stat -L -c '%s %Y' "$f" 2>/dev/null || stat -L -f '%z %m' "$f" 2>/dev/null
}}
hash() {{
{find}  exit 127
}}
trap '' PIPE
v=$(look) || exit 1
echo "{MARK} $v"
hash <"$f" 2>/dev/null &
p=$!
while sleep 5 >/dev/null 2>&1; do
  echo . 2>/dev/null || {{ kill $p; exit; }}
done &
t=$!
wait $p
r=$?
kill $t 2>/dev/null
[ $r = 0 ] && echo "{MARK} $(look)"
exit
"#
        )
        .as_bytes(),
    );
    Some(script)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "5d41402abc4b2a76b9719d911017c592";

    fn read(output: &str) -> Reading {
        let mut answer = Answer::new(HashAlgorithm::Md5, "5 1700000000".into());
        // However it is cut into pieces.
        for byte in output.as_bytes() {
            match answer.take(&[*byte]) {
                Reading::More => {}
                done => return done,
            }
        }
        Reading::More
    }

    #[test]
    fn only_believes_what_is_about_the_same_file() {
        let mark = "[starport-hash] 5 1700000000\n";
        let found = Reading::Done(Some(HASH.into()));
        assert_eq!(read(&format!("Welcome!\n{mark}.\n.\n{HASH}  -\n{mark}")), found);
        assert_eq!(read(&format!("{mark}{HASH} *stdin\n{mark}")), found);
        assert_eq!(read(&format!("{mark}{HASH}\n{mark}")), found);
        // Before the end, it may still have changed.
        assert_eq!(read(&format!("{mark}{HASH}\n")), Reading::More);
        assert_eq!(read(&format!("{HASH}\n{mark}{mark}")), Reading::Done(None));
        assert_eq!(read(&format!("{mark}not found\n{mark}")), Reading::Done(None));
        for other in ["[starport-hash] 6 1700000000\n", "[starport-hash] 5 1700000001\n"] {
            assert_eq!(read(other), Reading::Done(None));
            assert_eq!(read(&format!("{mark}{HASH}\n{other}")), Reading::Done(None));
        }
    }

    #[test]
    fn no_name_gets_out_of_its_quotes() {
        let script = |path: &str| script(&path.into(), HashAlgorithm::Sha256);
        let text = String::from_utf8(script("/a'; rm -rf '$(b)").unwrap()).unwrap();
        assert!(text.starts_with("f='/a'\\''; rm -rf '\\''$(b)'\n"), "{text}");
        assert!(script("relative").is_none());
        assert!(script("/a\0b").is_none());
    }
}
