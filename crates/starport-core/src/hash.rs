//! Hashes of files, as people compare them to see whether a file has arrived in one piece.

use data_encoding::HEXLOWER;
use sha2::{Digest, digest::DynDigest};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgorithm {
    Md5,
    Sha1,
    Sha256,
    Sha512,
    Blake3,
}

impl HashAlgorithm {
    pub const ALL: [Self; 5] = [Self::Md5, Self::Sha1, Self::Sha256, Self::Sha512, Self::Blake3];

    /// What people call it, which is the same in every language.
    pub fn name(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Sha1 => "SHA-1",
            Self::Sha256 => "SHA-256",
            Self::Sha512 => "SHA-512",
            Self::Blake3 => "BLAKE3",
        }
    }

    /// In bytes.
    fn len(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha256 | Self::Blake3 => 32,
            Self::Sha512 => 64,
        }
    }

    /// Reads what a program has printed, if it is a hash of this kind.
    pub(crate) fn parse(self, text: &str) -> Option<String> {
        let is_hash = text.len() == self.len() * 2 && text.bytes().all(|b| b.is_ascii_hexdigit());
        is_hash.then(|| text.to_ascii_lowercase())
    }
}

/// A hash that is being calculated here.
pub(crate) enum Hasher {
    Common(Box<dyn DynDigest + Send>),
    Blake3(Box<blake3::Hasher>),
}

impl Hasher {
    pub(crate) fn new(algorithm: HashAlgorithm) -> Self {
        match algorithm {
            HashAlgorithm::Md5 => Self::Common(Box::new(md5::Md5::new())),
            HashAlgorithm::Sha1 => Self::Common(Box::new(sha1::Sha1::new())),
            HashAlgorithm::Sha256 => Self::Common(Box::new(sha2::Sha256::new())),
            HashAlgorithm::Sha512 => Self::Common(Box::new(sha2::Sha512::new())),
            HashAlgorithm::Blake3 => Self::Blake3(Box::default()),
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        match self {
            Self::Common(hash) => hash.update(data),
            Self::Blake3(hash) => drop(hash.update(data)),
        }
    }

    /// In lower case.
    pub(crate) fn finish(self) -> String {
        match self {
            Self::Common(hash) => HEXLOWER.encode(&hash.finalize()),
            Self::Blake3(hash) => hash.finalize().to_hex().to_string(),
        }
    }
}

/// So that a file can be copied into it.
impl std::io::Write for Hasher {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agrees_with_everybody_else() {
        for (algorithm, expected) in HashAlgorithm::ALL.into_iter().zip([
            "900150983cd24fb0d6963f7d28e17f72",
            "a9993e364706816aba3e25717850c26c9cd0d89d",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
             2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85",
        ]) {
            let mut hash = Hasher::new(algorithm);
            hash.update(b"a");
            hash.update(b"bc");
            let hash = hash.finish();
            assert_eq!(hash, expected, "{algorithm:?}");
            assert_eq!(algorithm.parse(&hash.to_uppercase()).as_ref(), Some(&hash));
            assert_eq!(algorithm.parse(&hash[1..]), None);
            assert_eq!(algorithm.parse(&format!("x{}", &hash[1..])), None);
        }
    }
}
