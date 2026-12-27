//! OpenSSH `known_hosts`, including the parts that russh's own reader skips: wildcards,
//! negation, `@revoked` keys, and files that exist but cannot be read.

use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

use data_encoding::BASE64;
use hmac::{Hmac, Mac};
use russh::keys::{Algorithm, PublicKey, parse_public_key_base64};
use sha1::Sha1;
use starport_text::text;

use crate::{Error, ErrorKind, Result};

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Known,
    /// `known` lists the key types we do have for this host. They are all outdated ones that we
    /// cannot ask the server for.
    Unknown {
        known: Vec<Algorithm>,
    },
    /// We know this host by a different key, whatever its type.
    Changed {
        file: PathBuf,
        line: usize,
    },
    Revoked {
        file: PathBuf,
        line: usize,
    },
}

struct Record {
    file: PathBuf,
    line: usize,
    revoked: bool,
    key: PublicKey,
}

pub struct KnownHosts {
    name: String,
    records: Vec<Record>,
}

impl KnownHosts {
    /// Reads every record about `host`. A missing file is normal. An unreadable one is an error,
    /// because treating it as empty would present every familiar server as a stranger.
    pub fn load(files: &[PathBuf], host: &str, port: u16) -> Result<Self> {
        Self::load_name(files, host_name(host, port))
    }

    fn load_name(files: &[PathBuf], name: String) -> Result<Self> {
        let mut records = Vec::new();
        for file in files {
            let bytes = match fs::read(file) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(Error::local(
                        text!("cannot read {file}", file = file.display()),
                        error,
                    ));
                }
            };
            let text = String::from_utf8_lossy(&bytes);
            for (index, line) in text.lines().enumerate() {
                if let Some((revoked, key)) = parse_line(line, &name) {
                    records.push(Record { file: file.clone(), line: index + 1, revoked, key });
                }
            }
        }
        Ok(Self { name, records })
    }

    /// Key types this host is known by. Asking the server for one of these first avoids a
    /// pointless "unknown host" question when the server has several keys.
    pub fn algorithms(&self) -> Vec<Algorithm> {
        let mut algorithms = Vec::new();
        for record in self.records.iter().filter(|r| !r.revoked) {
            let algorithm = record.key.algorithm();
            if !algorithms.contains(&algorithm) {
                algorithms.push(algorithm);
            }
        }
        algorithms
    }

    pub fn check(&self, key: &PublicKey) -> Verdict {
        let same = |r: &&Record| r.key.key_data() == key.key_data();
        if let Some(r) = self.records.iter().filter(|r| r.revoked).find(same) {
            return Verdict::Revoked { file: r.file.clone(), line: r.line };
        }
        if self.records.iter().filter(|r| !r.revoked).any(|r| same(&r)) {
            return Verdict::Known;
        }
        // We ask for the types we know first, so a server that still had such a key would have used
        // it. An impostor must not get off more lightly by choosing another type. OpenSSH agrees.
        let usable = |r: &&Record| {
            !r.revoked && super::connection::PREFERRED_HOST_KEYS.contains(&r.key.algorithm())
        };
        let same_type = |r: &&Record| r.key.algorithm() == key.algorithm();
        let mut records = self.records.iter().filter(usable);
        match records.clone().find(same_type).or_else(|| records.next()) {
            Some(r) => Verdict::Changed { file: r.file.clone(), line: r.line },
            None => Verdict::Unknown { known: self.algorithms() },
        }
    }

    /// Whether one of `files` says that this is a key of the host.
    pub fn is_known_from(&self, files: &[PathBuf], key: &PublicKey) -> bool {
        let same = |r: &Record| !r.revoked && r.key.key_data() == key.key_data();
        self.records.iter().any(|r| same(r) && files.contains(&r.file))
    }

    /// Those of `keys` that could be asked for and that nothing is recorded about, not even that they
    /// are revoked.
    pub fn missing(&self, keys: Vec<PublicKey>) -> Vec<PublicKey> {
        let mut missing: Vec<PublicKey> = Vec::new();
        for key in keys {
            let same = |other: &PublicKey| other.key_data() == key.key_data();
            if super::connection::PREFERRED_HOST_KEYS.contains(&key.algorithm())
                && !self.records.iter().any(|r| same(&r.key))
                && !missing.iter().any(same)
            {
                missing.push(key);
            }
        }
        missing
    }

    /// Records more keys of a host that is known. The host must have proven that it has them.
    pub fn remember_more(
        &self,
        files: &[PathBuf],
        keys: Vec<PublicKey>,
        hashed: bool,
    ) -> Result<()> {
        // Connections to the same host are often made together, and each is told about the keys.
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(file) = files.first() else { return Ok(()) };
        for key in Self::load_name(files, self.name.clone())?.missing(keys) {
            self.remember(file, &key, hashed).map_err(|error| {
                Error::local(text!("cannot write {file}", file = file.display()), error)
            })?;
        }
        Ok(())
    }

    pub fn remember(&self, file: &Path, key: &PublicKey, hashed: bool) -> io::Result<()> {
        // Hashing also keeps a name that would mean something else in the file, such as the alias
        // `*`, from vouching for other hosts.
        let name = match hashed || !is_plain(&self.name) {
            true => hash_name(&self.name, &rand::random::<[u8; 20]>()),
            false => self.name.clone(),
        };
        let key = PublicKey::from(key.key_data().clone()).to_openssh().map_err(io::Error::other)?;
        if let Some(dir) = file.parent() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            // This may well be `~/.ssh`, which `ssh` also creates like this.
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(dir)?;
        }
        let unterminated = fs::read(file).is_ok_and(|b| !b.is_empty() && !b.ends_with(b"\n"));
        let newline = if unterminated { "\n" } else { "" };
        // One write, so that a concurrent `ssh` cannot interleave with it.
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(file)?
            .write_all(format!("{newline}{name} {key}\n").as_bytes())
    }
}

fn host_name(host: &str, port: u16) -> String {
    let host = host.to_lowercase();
    match port {
        22 => host,
        _ => format!("[{host}]:{port}"),
    }
}

/// Whether `name` stands for just itself when written to the file as it is.
fn is_plain(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['#', '@', '!', '|'])
        && !name.contains(|letter: char| {
            matches!(letter, '*' | '?' | ',') || letter.is_whitespace() || letter.is_control()
        })
}

/// Returns the record if the line is about `name`. `@cert-authority` lines are skipped, as we
/// never ask servers for certificates.
fn parse_line(line: &str, name: &str) -> Option<(bool, PublicKey)> {
    let mut fields = line.split_ascii_whitespace();
    let mut hosts = fields.next()?;
    if hosts.starts_with('#') {
        return None;
    }
    let mut revoked = false;
    if hosts.starts_with('@') {
        revoked = hosts == "@revoked";
        if !revoked {
            return None;
        }
        hosts = fields.next()?;
    }
    let (_algorithm, key) = (fields.next()?, fields.next()?);
    if !matches_host(hosts, name) {
        return None;
    }
    Some((revoked, parse_public_key_base64(key).ok()?))
}

fn matches_host(patterns: &str, name: &str) -> bool {
    let mut matched = false;
    for pattern in patterns.split(',') {
        if let Some(hash) = pattern.strip_prefix("|1|") {
            matched |= matches_hash(hash, name);
        } else if let Some(negated) = pattern.strip_prefix('!') {
            if wildcard(negated.to_lowercase().as_bytes(), name.as_bytes()) {
                return false;
            }
        } else {
            matched |= wildcard(pattern.to_lowercase().as_bytes(), name.as_bytes());
        }
    }
    matched
}

fn wildcard(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    // What follows the last `*`, and where in the text that was last tried. Earlier ones never need
    // another try, so many of them do not multiply the work.
    let mut retry = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(b'*') => {
                p += 1;
                retry = Some((p, t));
            }
            Some(byte) if *byte == b'?' || *byte == text[t] => {
                p += 1;
                t += 1;
            }
            _ => {
                let Some((after, tried)) = retry else { return false };
                (p, t) = (after, tried + 1);
                retry = Some((p, t));
            }
        }
    }
    pattern[p..].iter().all(|byte| *byte == b'*')
}

fn name_mac(name: &str, salt: &[u8]) -> Hmac<Sha1> {
    Hmac::<Sha1>::new_from_slice(salt).expect("HMAC accepts keys of any length").chain_update(name)
}

fn matches_hash(hash: &str, name: &str) -> bool {
    let Some((salt, digest)) = hash.split_once('|') else { return false };
    let (Ok(salt), Ok(digest)) = (BASE64.decode(salt.as_bytes()), BASE64.decode(digest.as_bytes()))
    else {
        return false;
    };
    name_mac(name, &salt).verify_slice(&digest).is_ok()
}

fn hash_name(name: &str, salt: &[u8]) -> String {
    let digest = name_mac(name, salt).finalize().into_bytes();
    format!("|1|{}|{}", BASE64.encode(salt), BASE64.encode(&digest))
}

pub fn changed_key_error(host: &str, file: &Path, line: usize) -> Error {
    Error::new(
        ErrorKind::Untrusted,
        text!(
            "the identity of {host} has changed. Someone may be intercepting the connection, or the \
             server was reinstalled. If you are sure the change is legitimate, remove line {line} of {file}",
            file = file.display()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X";
    const ECDSA: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBLhGudSROJHcOsofvufRi5NLIf/I\
        gt+MAZOrOhseMf47bnlJZJd7lic2E+8AxYqqDDSytnn42Jban2fo7h/BdGE=";
    const RSA: &str = "AAAAB3NzaC1yc2EAAAADAQABAAAAgQCheibWxnbgZuqndUcJuZtPZK47dOq6JUtad3M2W9xizOpFGBME\
        aJ1s5PgDteRvd0189bf9w8k1s7uxd9aQLW++FDEV12g2DhLJ0a8hZiGeGqQsbNteN/dYRFuZ5sTbnIv1\
        zvjuL3Bfe4oXNstod+Rw6vAbIFtrqBS5VV2lDbjZjw==";
    const DSA: &str = "AAAAB3NzaC1kc3MAAAABFwAAAAELAAAAAQQAAAABCA==";

    fn key(base64: &str) -> PublicKey {
        parse_public_key_base64(base64).unwrap()
    }

    fn check(contents: &str, host: &str, port: u16, offered: &str) -> Verdict {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known_hosts");
        fs::write(&file, contents).unwrap();
        KnownHosts::load(&[file], host, port).unwrap().check(&key(offered))
    }

    #[test]
    fn plain_records() {
        let file = format!("# comment\nexample.com,10.0.0.1 ssh-ed25519 {A} me@laptop\n");
        assert_eq!(check(&file, "example.com", 22, A), Verdict::Known);
        assert_eq!(check(&file, "EXAMPLE.com", 22, A), Verdict::Known);
        assert!(matches!(check(&file, "example.com", 22, B), Verdict::Changed { line: 2, .. }));
        assert_eq!(check(&file, "example.com", 2222, A), Verdict::Unknown { known: vec![] });
        assert_eq!(check(&file, "other.com", 22, A), Verdict::Unknown { known: vec![] });
    }

    #[test]
    fn only_new_keys_are_added() {
        let dir = tempfile::tempdir().unwrap();
        let files = [dir.path().join("known_hosts"), dir.path().join("global")];
        fs::write(&files[0], format!("h ssh-ed25519 {A}\n@revoked h ssh-rsa {RSA}\n")).unwrap();
        fs::write(&files[1], format!("h ssh-ed25519 {B}\n")).unwrap();
        let known = KnownHosts::load(&files, "h", 22).unwrap();
        assert!(known.is_known_from(&files[..1], &key(A)));
        assert!(!known.is_known_from(&files[..1], &key(B)));
        assert!(!known.is_known_from(&files, &key(RSA)));

        // Neither known ones, nor revoked ones, nor what is outdated.
        let announced = [A, B, RSA, DSA, ECDSA, ECDSA].map(key).to_vec();
        for _ in 0..2 {
            known.remember_more(&files, announced.clone(), false).unwrap();
            let text = fs::read_to_string(&files[0]).unwrap();
            assert_eq!(text.lines().count(), 3, "{text}");
            assert!(text.ends_with(&format!("h ecdsa-sha2-nistp256 {ECDSA}\n")), "{text}");
        }
    }

    #[test]
    fn another_type_of_key_is_a_changed_key() {
        let file = format!("h ssh-rsa {RSA}\nh ssh-ed25519 {A}\n");
        assert!(matches!(check(&file, "h", 22, ECDSA), Verdict::Changed { line: 1, .. }));
        assert!(matches!(check(&file, "h", 22, B), Verdict::Changed { line: 2, .. }));
        assert_eq!(check(&file, "h", 22, RSA), Verdict::Known);
        let revoked = format!("@revoked h ssh-ed25519 {A}\n");
        assert_eq!(check(&revoked, "h", 22, ECDSA), Verdict::Unknown { known: vec![] });
    }

    #[test]
    fn a_type_we_cannot_ask_for_does_not_count_as_changed() {
        let file = format!("h ssh-dss {DSA}\n");
        assert_eq!(check(&file, "h", 22, A), Verdict::Unknown { known: vec![Algorithm::Dsa] });
    }

    #[test]
    fn any_matching_record_is_enough() {
        let file = format!("h ssh-ed25519 {B}\nh ssh-ed25519 {A}\n");
        assert_eq!(check(&file, "h", 22, A), Verdict::Known);
    }

    #[test]
    fn revocation_wins() {
        let file = format!("h ssh-ed25519 {A}\n@revoked * ssh-ed25519 {A}\n");
        assert!(matches!(check(&file, "h", 22, A), Verdict::Revoked { line: 2, .. }));
    }

    #[test]
    fn wildcards_and_negation() {
        let file = format!("*.example.com,!bad.example.com,[10.0.?.1]:2222 ssh-ed25519 {A}\n");
        assert_eq!(check(&file, "good.example.com", 22, A), Verdict::Known);
        assert_eq!(check(&file, "bad.example.com", 22, A), Verdict::Unknown { known: vec![] });
        assert_eq!(check(&file, "10.0.7.1", 2222, A), Verdict::Known);
    }

    #[test]
    fn remembers_plain_and_hashed() {
        for hashed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("ssh/known_hosts");
            let load =
                || KnownHosts::load(std::slice::from_ref(&file), "example.com", 2222).unwrap();
            load().remember(&file, &key(A), hashed).unwrap();
            assert_eq!(load().check(&key(A)), Verdict::Known);
            assert_eq!(fs::read_to_string(&file).unwrap().contains("example"), !hashed);
        }
    }

    #[test]
    fn many_wildcards_do_not_take_forever() {
        let name = "a".repeat(200);
        assert!(!wildcard(format!("{}b", "*a".repeat(50)).as_bytes(), name.as_bytes()));
        assert!(wildcard("*a".repeat(50).as_bytes(), name.as_bytes()));
        for (pattern, text, expected) in [
            ("", "", true),
            ("", "a", false),
            ("*", "", true),
            ("?", "", false),
            ("a*", "a", true),
            ("a**c", "abcbc", true),
            ("*bc?", "abcbcd", true),
            ("*?b", "b", false),
            ("a*b", "abc", false),
        ] {
            assert_eq!(wildcard(pattern.as_bytes(), text.as_bytes()), expected, "{pattern} {text}");
        }
    }

    #[test]
    fn a_name_with_a_meaning_in_the_file_stands_only_for_itself() {
        let injected = format!("x\nother ssh-ed25519 {A}\n");
        for name in ["*", "h?st", "a,other", "!a", "#a", "@revoked", "|1|a", "a b", "", &injected] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("known_hosts");
            let load = |name| KnownHosts::load(std::slice::from_ref(&file), name, 22).unwrap();
            load(name).remember(&file, &key(A), false).unwrap();
            assert_eq!(load(name).check(&key(A)), Verdict::Known, "{name:?}");
            for other in ["other", "host", "a", "x"] {
                let verdict = load(other).check(&key(A));
                assert_eq!(verdict, Verdict::Unknown { known: vec![] }, "{name:?} {other}");
            }
            assert_eq!(fs::read_to_string(&file).unwrap().lines().count(), 1, "{name:?}");
        }
    }

    #[test]
    fn remembers_and_verifies_post_quantum_host_keys() {
        use russh::keys::ssh_key::{
            PrivateKey,
            private::{KeypairData, MlDsa44Ed25519Keypair, MlDsa87P384Keypair},
        };

        let mldsa44_a = PrivateKey::new(
            KeypairData::MlDsa44Ed25519(MlDsa44Ed25519Keypair::from_seed(&[1; 64]).unwrap()),
            "",
        )
        .unwrap();
        let mldsa44_b = PrivateKey::new(
            KeypairData::MlDsa44Ed25519(MlDsa44Ed25519Keypair::from_seed(&[2; 64]).unwrap()),
            "",
        )
        .unwrap();
        let mldsa87 = PrivateKey::new(
            KeypairData::MlDsa87P384(MlDsa87P384Keypair::from_seed(&[3; 80]).unwrap()),
            "",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known_hosts");
        let load = || KnownHosts::load(std::slice::from_ref(&file), "pq.example", 22).unwrap();

        load().remember(&file, mldsa44_a.public_key(), false).unwrap();
        assert_eq!(load().algorithms(), [Algorithm::MlDsa44Ed25519]);
        assert_eq!(load().check(mldsa44_a.public_key()), Verdict::Known);
        assert!(matches!(load().check(mldsa44_b.public_key()), Verdict::Changed { line: 1, .. }));
        assert!(matches!(load().check(mldsa87.public_key()), Verdict::Changed { line: 1, .. }));

        load().remember(&file, mldsa87.public_key(), false).unwrap();
        assert_eq!(load().check(mldsa87.public_key()), Verdict::Known);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_folder_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("ssh");
        let file = folder.join("known_hosts");
        let known = KnownHosts::load(&[], "h", 22).unwrap();
        let mode = || fs::metadata(&folder).unwrap().permissions().mode() & 0o777;
        known.remember(&file, &key(A), false).unwrap();
        assert_eq!(mode(), 0o700);
        // What is there already is not ours to change.
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        known.remember(&file, &key(B), false).unwrap();
        assert_eq!(mode(), 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_file_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known_hosts");
        fs::write(&file, "").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&file).is_err() {
            assert!(KnownHosts::load(&[file], "h", 22).is_err());
        }
    }
}
