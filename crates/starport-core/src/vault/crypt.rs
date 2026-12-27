//! How Cryptomator encrypts names and contents. See
//! <https://docs.cryptomator.org/security/architecture/>.
//!
//! Nothing here knows about servers.

use aes_siv::siv::Aes256Siv;
use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    cipher::{AES_256, EncryptingKey, EncryptionContext, UnboundCipherKey},
    hmac,
    iv::FixedLength,
};
use data_encoding::{BASE32, BASE64URL};
use sha1::{Digest, Sha1};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

/// How much of a file is encrypted at once. Only the last chunk may be shorter.
pub const CHUNK: usize = 32 * 1024;
/// What a file starts with contains its key, after as many bytes that mean nothing.
const RESERVED: [u8; 8] = [0xff; 8];
const KEY: usize = 32;
/// Of what is in the header between the nonce and the tag.
const HEADER_PAYLOAD: usize = RESERVED.len() + KEY;

/// What was decrypted is not what somebody with the key has encrypted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tampered;

/// How contents are encrypted. Names always are the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cipher {
    /// AES in Galois/Counter Mode, which all new vaults use.
    Gcm,
    /// AES in Counter Mode with HMAC-SHA256, from before 2021.
    CtrMac,
}

impl Cipher {
    /// What `cipherCombo` in the configuration says.
    pub fn name(self) -> &'static str {
        match self {
            Self::Gcm => "SIV_GCM",
            Self::CtrMac => "SIV_CTRMAC",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        [Self::Gcm, Self::CtrMac].into_iter().find(|cipher| cipher.name() == name)
    }

    pub fn nonce_len(self) -> usize {
        match self {
            Self::Gcm => 12,
            Self::CtrMac => 16,
        }
    }

    pub fn tag_len(self) -> usize {
        match self {
            Self::Gcm => 16,
            Self::CtrMac => 32,
        }
    }

    pub fn header_len(self) -> usize {
        self.nonce_len() + HEADER_PAYLOAD + self.tag_len()
    }

    /// Of a whole chunk once it is encrypted.
    pub fn sealed_len(self) -> usize {
        self.nonce_len() + CHUNK + self.tag_len()
    }

    /// Where a chunk begins in the encrypted file.
    pub fn place(self, number: u64) -> u64 {
        self.header_len() as u64 + number * self.sealed_len() as u64
    }

    /// How large a file of `size` bytes is once it is encrypted.
    pub fn sealed_size(self, size: u64) -> u64 {
        let rest = size % CHUNK as u64;
        let overhead = (self.nonce_len() + self.tag_len()) as u64;
        self.place(size / CHUNK as u64) + if rest > 0 { rest + overhead } else { 0 }
    }

    /// How much is in an encrypted file of `size` bytes.
    pub fn open_size(self, size: u64) -> u64 {
        let body = size.saturating_sub(self.header_len() as u64);
        let sealed = self.sealed_len() as u64;
        let overhead = (self.nonce_len() + self.tag_len()) as u64;
        body / sealed * CHUNK as u64 + (body % sealed).saturating_sub(overhead)
    }
}

/// Everything that the password of a vault protects.
pub struct Keys {
    /// The one for encrypting, then the one for authenticating.
    raw: Zeroizing<[u8; 2 * KEY]>,
    cipher: Cipher,
    /// The first key, for the headers of files.
    header: ContentKey,
    /// The second one.
    mac: hmac::Key,
}

/// Of one file. Its header has the key for the rest.
pub struct Header {
    nonce: Vec<u8>,
    key: ContentKey,
}

enum ContentKey {
    Gcm(LessSafeKey),
    /// Encrypting and decrypting are the same thing.
    Ctr(EncryptingKey),
}

impl ContentKey {
    fn new(cipher: Cipher, key: &[u8]) -> Self {
        match cipher {
            Cipher::Gcm => {
                Self::Gcm(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).expect("32 bytes")))
            }
            Cipher::CtrMac => {
                let key = UnboundCipherKey::new(&AES_256, key).expect("32 bytes");
                Self::Ctr(EncryptingKey::ctr(key).expect("any key will do"))
            }
        }
    }
}

fn apply_ctr(key: &EncryptingKey, nonce: &[u8], data: &mut [u8]) {
    if data.is_empty() {
        return;
    }
    let nonce: &[u8; 16] = nonce.try_into().expect("16 bytes");
    let context = EncryptionContext::Iv128(FixedLength::from(nonce));
    key.less_safe_encrypt(data, context).expect("not that long");
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    aws_lc_rs::rand::fill(&mut bytes).expect("the system has random numbers");
    bytes
}

impl Keys {
    pub fn new(raw: Zeroizing<[u8; 2 * KEY]>, cipher: Cipher) -> Self {
        Self {
            header: ContentKey::new(cipher, &raw[..KEY]),
            mac: hmac::Key::new(hmac::HMAC_SHA256, &raw[KEY..]),
            raw,
            cipher,
        }
    }

    pub fn cipher(&self) -> Cipher {
        self.cipher
    }

    // Names

    fn siv(&self) -> Aes256Siv {
        use aes_siv::KeyInit;
        // The other way round here.
        let mut key = Zeroizing::new([0; 2 * KEY]);
        key[..KEY].copy_from_slice(&self.raw[KEY..]);
        key[KEY..].copy_from_slice(&self.raw[..KEY]);
        Aes256Siv::new((&*key).into())
    }

    /// Where a folder keeps what is in it: the two parts of a path below `d`.
    pub fn folder_place(&self, id: &str) -> (String, String) {
        let sealed = self.siv().encrypt(std::iter::empty::<&[u8]>(), id.as_bytes());
        let hash = BASE32.encode(&Sha1::digest(sealed.expect("not that long")));
        let (first, rest) = hash.split_at(2);
        (first.into(), rest.into())
    }

    /// Without what is appended to it. `folder` is the ID of the one that it is in.
    pub fn seal_name(&self, folder: &str, name: &str) -> String {
        // Systems disagree on how to write letters with accents.
        let name: String = name.nfc().collect();
        let sealed = self.siv().encrypt([folder.as_bytes()], name.as_bytes());
        BASE64URL.encode(&sealed.expect("not that long"))
    }

    pub fn open_name(&self, folder: &str, sealed: &str) -> Option<String> {
        let sealed = BASE64URL.decode(sealed.as_bytes()).ok()?;
        let name = self.siv().decrypt([folder.as_bytes()], &sealed).ok()?;
        String::from_utf8(name).ok()
    }

    // Contents

    fn header_tag(&self, nonce: &[u8], payload: &[u8]) -> hmac::Context {
        let mut context = hmac::Context::with_key(&self.mac);
        context.update(nonce);
        context.update(payload);
        context
    }

    /// For a new file, along with what it has to start with.
    pub fn new_header(&self) -> (Header, Vec<u8>) {
        let nonce = random::<16>()[..self.cipher.nonce_len()].to_vec();
        let key = Zeroizing::new(random::<KEY>());
        let mut bytes = nonce.clone();
        bytes.reserve_exact(self.cipher.header_len() - nonce.len());
        bytes.extend_from_slice(&RESERVED);
        bytes.extend_from_slice(&*key);
        let payload = &mut bytes[nonce.len()..];
        match &self.header {
            ContentKey::Gcm(header) => {
                let nonce = Nonce::try_assume_unique_for_key(&nonce).expect("12 bytes");
                let tag = header.seal_in_place_separate_tag(nonce, Aad::empty(), payload);
                bytes.extend_from_slice(tag.expect("not that long").as_ref());
            }
            ContentKey::Ctr(header) => {
                apply_ctr(header, &nonce, payload);
                let tag = self.header_tag(&nonce, payload).sign();
                bytes.extend_from_slice(tag.as_ref());
            }
        }
        (Header { nonce, key: ContentKey::new(self.cipher, &*key) }, bytes)
    }

    pub fn open_header(&self, bytes: &[u8]) -> Result<Header, Tampered> {
        if bytes.len() != self.cipher.header_len() {
            return Err(Tampered);
        }
        let (nonce, sealed) = bytes.split_at(self.cipher.nonce_len());
        let mut payload = Zeroizing::new(sealed.to_vec());
        match &self.header {
            ContentKey::Gcm(header) => {
                let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| Tampered)?;
                header.open_in_place(nonce, Aad::empty(), &mut payload).map_err(|_| Tampered)?;
            }
            ContentKey::Ctr(header) => {
                let (payload, tag) = payload.split_at_mut(HEADER_PAYLOAD);
                verify(self.header_tag(nonce, payload), tag)?;
                apply_ctr(header, nonce, payload);
            }
        }
        let key = &payload[RESERVED.len()..HEADER_PAYLOAD];
        Ok(Header { nonce: nonce.into(), key: ContentKey::new(self.cipher, key) })
    }

    fn chunk_tag(
        &self,
        header: &Header,
        number: u64,
        nonce: &[u8],
        sealed: &[u8],
    ) -> hmac::Context {
        let mut context = hmac::Context::with_key(&self.mac);
        context.update(&header.nonce);
        context.update(&number.to_be_bytes());
        context.update(nonce);
        context.update(sealed);
        context
    }

    /// Appends an encrypted chunk to `out`. No `nonce` may be used for two different ones.
    pub fn seal(
        &self,
        header: &Header,
        number: u64,
        nonce: &[u8],
        chunk: &[u8],
        out: &mut Vec<u8>,
    ) {
        out.reserve(self.cipher.sealed_len());
        out.extend_from_slice(nonce);
        let start = out.len();
        out.extend_from_slice(chunk);
        let data = &mut out[start..];
        match &header.key {
            ContentKey::Gcm(key) => {
                let nonce = Nonce::try_assume_unique_for_key(nonce).expect("12 bytes");
                let aad = Aad::from(bound_to(header, number));
                let tag = key.seal_in_place_separate_tag(nonce, aad, data);
                out.extend_from_slice(tag.expect("not that long").as_ref());
            }
            ContentKey::Ctr(key) => {
                apply_ctr(key, nonce, data);
                let tag = self.chunk_tag(header, number, nonce, data).sign();
                out.extend_from_slice(tag.as_ref());
            }
        }
    }

    /// Decrypts a chunk where it is, and says which part of `chunk` that is.
    pub fn open<'a>(
        &self,
        header: &Header,
        number: u64,
        chunk: &'a mut [u8],
    ) -> Result<&'a mut [u8], Tampered> {
        let (nonce_len, tag_len) = (self.cipher.nonce_len(), self.cipher.tag_len());
        if chunk.len() < nonce_len + tag_len {
            return Err(Tampered);
        }
        let (nonce, sealed) = chunk.split_at_mut(nonce_len);
        match &header.key {
            ContentKey::Gcm(key) => {
                let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| Tampered)?;
                let aad = Aad::from(bound_to(header, number));
                key.open_in_place(nonce, aad, sealed).map_err(|_| Tampered)
            }
            ContentKey::Ctr(key) => {
                let (data, tag) = sealed.split_at_mut(sealed.len() - tag_len);
                verify(self.chunk_tag(header, number, nonce, data), tag)?;
                apply_ctr(key, nonce, data);
                Ok(data)
            }
        }
    }

    // Small files, which are encrypted all at once.

    pub fn seal_all(&self, contents: &[u8]) -> Vec<u8> {
        let (header, mut out) = self.new_header();
        out.reserve(self.cipher.sealed_size(contents.len() as u64) as usize - out.len());
        for (number, chunk) in contents.chunks(CHUNK).enumerate() {
            let nonce = random::<16>();
            self.seal(&header, number as u64, &nonce[..self.cipher.nonce_len()], chunk, &mut out);
        }
        out
    }

    pub fn open_all(&self, mut sealed: Vec<u8>) -> Result<Vec<u8>, Tampered> {
        // Something else has created these, and never got to write to them.
        if sealed.is_empty() {
            return Ok(sealed);
        }
        let header_len = self.cipher.header_len();
        let header = self.open_header(sealed.get(..header_len).ok_or(Tampered)?)?;
        let size = self.cipher.open_size(sealed.len() as u64) as usize;
        let mut contents = Vec::with_capacity(size);
        for (number, chunk) in sealed[header_len..].chunks_mut(self.cipher.sealed_len()).enumerate()
        {
            contents.extend_from_slice(self.open(&header, number as u64, chunk)?);
        }
        Ok(contents)
    }
}

fn verify(context: hmac::Context, tag: &[u8]) -> Result<(), Tampered> {
    let expected = context.sign();
    aws_lc_rs::constant_time::verify_slices_are_equal(expected.as_ref(), tag).map_err(|_| Tampered)
}

/// Keeps chunks from being put elsewhere, or into another file.
fn bound_to(header: &Header, number: u64) -> [u8; 20] {
    let mut bytes = [0; 20];
    bytes[..8].copy_from_slice(&number.to_be_bytes());
    bytes[8..].copy_from_slice(&header.nonce);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(cipher: Cipher) -> Keys {
        Keys::new(Zeroizing::new(std::array::from_fn(|at| at as u8)), cipher)
    }

    #[test]
    fn contents_survive_a_round_trip_at_every_size() {
        for cipher in [Cipher::Gcm, Cipher::CtrMac] {
            let keys = keys(cipher);
            for size in [0, 1, 100, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK, 3 * CHUNK + 77] {
                let contents: Vec<u8> = (0..size).map(|at| (at % 251) as u8).collect();
                let sealed = keys.seal_all(&contents);
                assert_eq!(sealed.len() as u64, cipher.sealed_size(size as u64));
                assert_eq!(cipher.open_size(sealed.len() as u64), size as u64);
                assert!(keys.open_all(sealed).unwrap() == contents, "{cipher:?} {size}");
            }
            assert_eq!(cipher.open_size(0), 0);
            assert_eq!(cipher.open_size(cipher.header_len() as u64 + 5), 0);
        }
    }

    #[test]
    fn tampering_is_noticed() {
        for cipher in [Cipher::Gcm, Cipher::CtrMac] {
            let keys = keys(cipher);
            let sealed = keys.seal_all(&vec![7; 2 * CHUNK + 10]);
            let (header, chunk) = (cipher.header_len(), cipher.sealed_len());
            for at in [0, 20, header - 1, header, header + 20, header + chunk - 1, sealed.len() - 1]
            {
                let mut other = sealed.clone();
                other[at] ^= 1;
                assert_eq!(keys.open_all(other), Err(Tampered), "{cipher:?} {at}");
            }
            // Chunks that trade places, are left out, or come from another file.
            let mut swapped = sealed.clone();
            let (first, second) = swapped[header..].split_at_mut(chunk);
            first.swap_with_slice(&mut second[..chunk]);
            assert_eq!(keys.open_all(swapped), Err(Tampered));
            let shorter = [&sealed[..header], &sealed[header + chunk..]].concat();
            assert_eq!(keys.open_all(shorter), Err(Tampered));
            let mut mixed = keys.seal_all(&vec![7; 2 * CHUNK + 10]);
            mixed[header..][..chunk].copy_from_slice(&sealed[header..][..chunk]);
            assert_eq!(keys.open_all(mixed), Err(Tampered));
            assert_eq!(keys.open_all(sealed[..header - 1].into()), Err(Tampered));
        }
    }

    #[test]
    fn names_depend_on_the_folder() {
        let keys = keys(Cipher::Gcm);
        let sealed = keys.seal_name("a", "Gru\u{308}ße");
        assert_eq!(keys.open_name("a", &sealed).as_deref(), Some("Gr\u{fc}ße"));
        assert_eq!(keys.open_name("b", &sealed), None);
        assert_ne!(keys.seal_name("", "x"), keys.seal_name("a", "x"));
        for nonsense in ["", "dirid", "no base64!", "AAAA"] {
            assert_eq!(keys.open_name("a", nonsense), None);
        }
        let (first, rest) = keys.folder_place("");
        assert_eq!((first.len(), rest.len()), (2, 30));
    }
}
