//! The two files that make a folder a vault: `masterkey.cryptomator` has its keys, encrypted with the
//! password, and `vault.cryptomator` says how everything else is encrypted.

use aes_kw::{KeyInit, KwAes256};
use aws_lc_rs::hmac;
use data_encoding::{BASE64, BASE64URL_NOPAD};
use serde_json::{Value, json};
use starport_text::text;
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use super::crypt::{Cipher, Keys, random};
use crate::{Error, ErrorKind, Result, Secret};

pub const VAULT_FILE: &str = "vault.cryptomator";
pub const KEY_FILE: &str = "masterkey.cryptomator";
/// What the header of the configuration says about where the key is.
const KEY_ID: &str = "masterkeyfile:masterkey.cryptomator";
/// The one we create, which is what Cryptomator has used since 2021.
const FORMAT: u64 = 8;
/// From then on, the version is in the configuration, and the key file says this.
const SEE_CONFIGURATION: u32 = 999;
/// The one before that, which had no configuration.
const OLD_FORMAT: u32 = 7;
/// Longer names, once encrypted, are kept in a file of their own.
const LONGEST_NAME: usize = 220;
/// What Cryptomator asks for as well.
pub const SHORTEST_PASSWORD: usize = 8;

const SCRYPT_COST: u32 = 1 << 15;
const SCRYPT_BLOCK: u32 = 8;
/// More than anybody has reason to ask for. This much is in a file on somebody else's computer.
const SCRYPT_MEMORY: u64 = 1 << 30;

fn broken(file: &str) -> Error {
    Error::new(ErrorKind::Server, text!("{file} is damaged, or not from Cryptomator"))
}

fn unsupported(reason: String) -> Error {
    Error::new(ErrorKind::Unsupported, reason)
}

/// What both files say before there is a password.
pub struct Locked {
    key: KeyFile,
    /// Vaults of version 7 have none.
    config: Option<Config>,
}

struct KeyFile {
    version: u32,
    salt: Vec<u8>,
    cost: u32,
    block: u32,
    encryption: Vec<u8>,
    authentication: Vec<u8>,
    version_mac: Vec<u8>,
}

struct Config {
    /// What is signed.
    signed: String,
    signature: Vec<u8>,
    algorithm: hmac::Algorithm,
    id: Option<String>,
    cipher: Cipher,
    longest_name: usize,
}

/// What opening a vault gets you.
pub struct Opened {
    pub keys: Keys,
    pub longest_name: usize,
}

impl KeyFile {
    fn parse(file: &[u8]) -> Option<Self> {
        let json: Value = serde_json::from_slice(file).ok()?;
        let number = |name: &str| u32::try_from(json.get(name)?.as_u64()?).ok();
        let bytes = |name: &str| BASE64.decode(json.get(name)?.as_str()?.as_bytes()).ok();
        Some(Self {
            version: number("version")?,
            salt: bytes("scryptSalt")?,
            cost: number("scryptCostParam")?,
            block: number("scryptBlockSize")?,
            encryption: bytes("primaryMasterKey")?,
            authentication: bytes("hmacMasterKey")?,
            version_mac: bytes("versionMac")?,
        })
    }

    /// `None` if this is not the password. This is meant to take a while.
    fn unlock(&self, password: &Secret) -> Result<Option<Zeroizing<[u8; 64]>>> {
        let wrapping = wrapping_key(password, &self.salt, self.cost, self.block)?;
        let mut raw = Zeroizing::new([0; 64]);
        let (encryption, authentication) = raw.split_at_mut(32);
        if self.encryption.len() != 40 || self.authentication.len() != 40 {
            return Err(broken(KEY_FILE));
        }
        if wrapping.unwrap_key(&self.encryption, encryption).is_err()
            || wrapping.unwrap_key(&self.authentication, authentication).is_err()
        {
            return Ok(None);
        }
        // Otherwise, the server could have us take it for another version.
        let key = hmac::Key::new(hmac::HMAC_SHA256, authentication);
        hmac::verify(&key, &self.version.to_be_bytes(), &self.version_mac)
            .map_err(|_| broken(KEY_FILE))?;
        Ok(Some(raw))
    }
}

fn wrapping_key(password: &Secret, salt: &[u8], cost: u32, block: u32) -> Result<KwAes256> {
    let is_sane = cost.is_power_of_two()
        && cost > 1
        && block > 0
        && 128 * u64::from(cost) * u64::from(block) <= SCRYPT_MEMORY;
    let params = is_sane.then(|| scrypt::Params::new(cost.ilog2() as u8, block, 1));
    let params = params.and_then(|params| params.ok()).ok_or_else(|| broken(KEY_FILE))?;
    // The same letters could be written in several ways, depending on the keyboard.
    let password: Zeroizing<String> = Zeroizing::new(password.nfc().collect());
    let mut key = Zeroizing::new([0; 32]);
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut *key).expect("32 bytes is fine");
    Ok(KwAes256::new((&*key).into()))
}

impl Config {
    fn parse(file: &[u8]) -> Result<Self> {
        let broken = || broken(VAULT_FILE);
        let text = std::str::from_utf8(file).map_err(|_| broken())?.trim();
        let (signed, signature) = text.rsplit_once('.').ok_or_else(broken)?;
        let (header, payload) = signed.split_once('.').ok_or_else(broken)?;
        let json = |part: &str| -> Result<Value> {
            let bytes = BASE64URL_NOPAD.decode(part.as_bytes()).map_err(|_| broken())?;
            serde_json::from_slice(&bytes).map_err(|_| broken())
        };
        let (header, payload) = (json(header)?, json(payload)?);
        let algorithm = match header["alg"].as_str() {
            Some("HS256") => hmac::HMAC_SHA256,
            Some("HS384") => hmac::HMAC_SHA384,
            Some("HS512") => hmac::HMAC_SHA512,
            _ => return Err(broken()),
        };
        let key = header["kid"].as_str().unwrap_or_default();
        if key.starts_with("hub+") {
            return Err(unsupported(text!(
                "this vault is managed by Cryptomator Hub, which Starport does not support"
            )));
        }
        if key != KEY_ID {
            return Err(unsupported(text!(
                "this vault keeps its key where Starport cannot find it"
            )));
        }
        let format = payload["format"].as_u64().ok_or_else(broken)?;
        if format != FORMAT {
            return Err(unsupported(text!(
                "this vault is of a version that Starport does not know"
            )));
        }
        let cipher = payload["cipherCombo"].as_str().ok_or_else(broken)?;
        let cipher = Cipher::named(cipher).ok_or_else(|| {
            unsupported(text!("this vault is encrypted in a way that Starport does not know"))
        })?;
        let longest = payload["shorteningThreshold"].as_u64().ok_or_else(broken)?;
        Ok(Self {
            signed: signed.into(),
            signature: BASE64URL_NOPAD.decode(signature.as_bytes()).map_err(|_| broken())?,
            algorithm,
            id: payload["jti"].as_str().filter(|id| !id.is_empty()).map(Into::into),
            cipher,
            longest_name: usize::try_from(longest).map_err(|_| broken())?,
        })
    }
}

impl Locked {
    pub fn parse(key: &[u8], config: Option<&[u8]>) -> Result<Self> {
        let key = KeyFile::parse(key).ok_or_else(|| broken(KEY_FILE))?;
        let config = config.map(Config::parse).transpose()?;
        match (&config, key.version) {
            (Some(_), _) | (None, OLD_FORMAT) => Ok(Self { key, config }),
            // Somebody has removed the configuration.
            (None, SEE_CONFIGURATION) => {
                Err(Error::new(ErrorKind::NotFound, text!("{file} is missing", file = VAULT_FILE)))
            }
            (None, version) if version < OLD_FORMAT => Err(unsupported(text!(
                "this vault is from an old version of Cryptomator. Open it there once to upgrade it"
            ))),
            _ => Err(unsupported(text!("this vault is of a version that Starport does not know"))),
        }
    }

    /// Stays the same wherever the vault is moved to. Something to remember its password by.
    pub fn id(&self) -> String {
        match self.config.as_ref().and_then(|config| config.id.clone()) {
            Some(id) => id,
            None => BASE64URL_NOPAD.encode(&self.key.salt),
        }
    }

    /// `None` if this is not the password. Takes a while, and up to 1 GB of memory.
    pub fn unlock(&self, password: &Secret) -> Result<Option<Opened>> {
        let Some(raw) = self.key.unlock(password)? else { return Ok(None) };
        let Some(config) = &self.config else {
            let keys = Keys::new(raw, Cipher::CtrMac);
            return Ok(Some(Opened { keys, longest_name: LONGEST_NAME }));
        };
        let key = hmac::Key::new(config.algorithm, &*raw);
        hmac::verify(&key, config.signed.as_bytes(), &config.signature)
            .map_err(|_| broken(VAULT_FILE))?;
        Ok(Some(Opened { keys: Keys::new(raw, config.cipher), longest_name: config.longest_name }))
    }
}

/// A new vault.
pub struct Created {
    pub opened: Opened,
    pub id: String,
    pub key_file: Vec<u8>,
    pub vault_file: Vec<u8>,
}

pub fn check_password(password: &Secret) -> Result<()> {
    if password.nfc().count() >= SHORTEST_PASSWORD {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::InvalidInput,
        text!(
            "the password of a vault needs at least {count} characters",
            count = SHORTEST_PASSWORD
        ),
    ))
}

/// Takes a while, as unlocking does.
pub fn create(password: &Secret) -> Result<Created> {
    create_with(password, Cipher::Gcm)
}

fn create_with(password: &Secret, cipher: Cipher) -> Result<Created> {
    check_password(password)?;
    let raw = Zeroizing::new(random::<64>());
    let salt = random::<8>();
    let wrapping = wrapping_key(password, &salt, SCRYPT_COST, SCRYPT_BLOCK)?;
    let wrap = |key: &[u8]| {
        let mut wrapped = [0; 40];
        wrapping.wrap_key(key, &mut wrapped).expect("the right size");
        BASE64.encode(&wrapped)
    };
    let mac_key = hmac::Key::new(hmac::HMAC_SHA256, &raw[32..]);
    let version_mac = hmac::sign(&mac_key, &SEE_CONFIGURATION.to_be_bytes());
    let key_file = json!({
        "version": SEE_CONFIGURATION,
        "scryptSalt": BASE64.encode(&salt),
        "scryptCostParam": SCRYPT_COST,
        "scryptBlockSize": SCRYPT_BLOCK,
        "primaryMasterKey": wrap(&raw[..32]),
        "hmacMasterKey": wrap(&raw[32..]),
        "versionMac": BASE64.encode(version_mac.as_ref()),
    });
    let id = new_id();
    let header = json!({ "kid": KEY_ID, "typ": "JWT", "alg": "HS256" });
    let payload = json!({
        "jti": id,
        "format": FORMAT,
        "cipherCombo": cipher.name(),
        "shorteningThreshold": LONGEST_NAME,
    });
    let encode = |json: Value| BASE64URL_NOPAD.encode(json.to_string().as_bytes());
    let signed = format!("{}.{}", encode(header), encode(payload));
    let signature = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &*raw), signed.as_bytes());
    Ok(Created {
        key_file: serde_json::to_vec_pretty(&key_file).expect("plain JSON"),
        vault_file: format!("{signed}.{}", BASE64URL_NOPAD.encode(signature.as_ref())).into(),
        opened: Opened { keys: Keys::new(raw, cipher), longest_name: LONGEST_NAME },
        id,
    })
}

/// A random UUID, which is what Cryptomator uses for folders and vaults.
pub fn new_id() -> String {
    let mut bytes = random::<16>();
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex = data_encoding::HEXLOWER.encode(&bytes);
    let parts = [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]];
    parts.join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(text: &str) -> Secret {
        Secret::new(text.into())
    }

    #[test]
    fn new_vaults_open_with_their_password_only() {
        let created = create(&secret("pa\u{308}ssword")).unwrap();
        let locked = Locked::parse(&created.key_file, Some(&created.vault_file)).unwrap();
        assert_eq!(locked.id(), created.id);
        assert!(locked.unlock(&secret("password")).unwrap().is_none());
        // Typed on another keyboard.
        let opened = locked.unlock(&secret("p\u{e4}ssword")).unwrap().unwrap();
        assert_eq!(opened.keys.seal_name("", "a"), created.opened.keys.seal_name("", "a"));
        assert_eq!(opened.keys.cipher(), Cipher::Gcm);
        assert_eq!(create(&secret("short")).err().unwrap().kind, ErrorKind::InvalidInput);
    }

    #[test]
    fn a_changed_configuration_is_noticed() {
        let password = secret("password");
        let created = create(&password).unwrap();
        let config = String::from_utf8(created.vault_file.clone()).unwrap();
        let parts: Vec<_> = config.split('.').collect();
        let with = |from: &str, to: &str| {
            let payload = BASE64URL_NOPAD.decode(parts[1].as_bytes()).unwrap();
            let payload = String::from_utf8(payload).unwrap().replace(from, to);
            let payload = BASE64URL_NOPAD.encode(payload.as_bytes());
            Locked::parse(
                &created.key_file,
                Some(format!("{}.{payload}.{}", parts[0], parts[2]).as_bytes()),
            )
        };
        let weaker = with("SIV_GCM", "SIV_CTRMAC").unwrap();
        assert_eq!(weaker.unlock(&password).err().unwrap().kind, ErrorKind::Server);
        assert_eq!(with("SIV_GCM", "ROT13").err().unwrap().kind, ErrorKind::Unsupported);
        assert_eq!(with(":8", ":9").err().unwrap().kind, ErrorKind::Unsupported);
        // Without it, the vault must not pass for an older one.
        let older = String::from_utf8(created.key_file.clone()).unwrap().replace("999", "7");
        let older = Locked::parse(older.as_bytes(), None).unwrap();
        assert_eq!(older.unlock(&password).err().unwrap().kind, ErrorKind::Server);
        assert!(Locked::parse(&created.key_file, None).is_err());
        assert!(Locked::parse(b"{}", None).is_err());
        assert!(Locked::parse(&created.key_file, Some(b"a.b.c")).is_err());
    }

    #[test]
    fn a_file_cannot_ask_for_all_of_our_memory() {
        let password = secret("password");
        let file = create(&password).unwrap().key_file;
        for cost in ["0", "1", "3", "1073741824", "4294967296"] {
            let file = String::from_utf8(file.clone()).unwrap().replace("32768", cost);
            let locked = Locked::parse(file.replace("999", "7").as_bytes(), None);
            assert!(locked.and_then(|locked| locked.unlock(&password)).is_err(), "{cost}");
        }
    }

    #[test]
    fn ids_are_uuids() {
        let id = new_id();
        assert_eq!(id.len(), 36);
        assert_eq!((&id[14..15], id != new_id()), ("4", true));
    }
}
