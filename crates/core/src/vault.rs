//! Encrypted storage for secrets: account tokens, the Spotify client secret and
//! browser cookies.
//!
//! One random 256-bit key sits in the operating system's credential store (Keychain,
//! Windows Credential Manager, Secret Service). Every secret is a separate file sealed
//! with that key using XChaCha20-Poly1305, with its own name as associated data so
//! files cannot be swapped for one another. A copied data folder or a backup is
//! useless without the key.
//!
//! The credential store is only touched once something secret is really needed, so
//! people without linked accounts never see a permission prompt.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use zeroize::Zeroizing;

use crate::error::{Error, Result};
use crate::fsx::write_private;
use crate::util::random_bytes;

const MAGIC: &[u8; 4] = b"CRV1";
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;
type Key = Zeroizing<[u8; KEY_LEN]>;

pub trait KeyStore: Send + Sync {
    /// `Ok(None)` means there is no key yet. A locked or unreachable store must be an
    /// error, otherwise a fresh key would silently orphan everything already sealed.
    fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>>;
    fn store(&self, key: &[u8]) -> Result<()>;
    fn describe(&self) -> &'static str;
}

struct Keychain;

impl Keychain {
    fn entry() -> Result<keyring::Entry> {
        keyring::Entry::new("Crate", "vault-key").map_err(Self::error)
    }

    fn error(err: keyring::Error) -> Error {
        let what = match err {
            keyring::Error::NoStorageAccess(_) => "is locked or access was denied".to_owned(),
            other => format!("reported a problem ({other})"),
        };
        Error::Vault(format!("Crate cannot open its saved accounts: {} {what}.", Self.describe()))
    }
}

impl KeyStore for Keychain {
    fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        match Self::entry()?.get_secret() {
            Ok(key) => Ok(Some(Zeroizing::new(key))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(Self::error(err)),
        }
    }

    fn store(&self, key: &[u8]) -> Result<()> {
        Self::entry()?.set_secret(key).map_err(Self::error)
    }

    fn describe(&self) -> &'static str {
        if cfg!(target_os = "macos") {
            "the macOS keychain"
        } else if cfg!(windows) {
            "Windows Credential Manager"
        } else {
            "the desktop keyring"
        }
    }
}

/// For systems without a credential store, such as a Linux box without a desktop
/// keyring. Protects against other users, not against someone copying the folder.
struct KeyFile(PathBuf);

impl KeyStore for KeyFile {
    fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        match std::fs::read(&self.0) {
            Ok(key) => Ok(Some(Zeroizing::new(key))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("could not read the vault key")(e)),
        }
    }

    fn store(&self, key: &[u8]) -> Result<()> {
        write_private(&self.0, key)
    }

    fn describe(&self) -> &'static str {
        "a private key file"
    }
}

#[derive(Clone)]
pub struct Vault(Arc<Inner>);

struct Inner {
    dir: PathBuf,
    keys: Box<dyn KeyStore>,
    key: Mutex<Option<Key>>,
}

impl Vault {
    /// Pick the platform's credential store, or a key file where there is none.
    pub fn open(dir: PathBuf) -> Self {
        let key_file = dir.join("key");
        let forced = std::env::var_os("CRATE_KEYSTORE").is_some_and(|v| v == "file");
        // An existing key file wins: switching stores would lock the user out.
        let keys: Box<dyn KeyStore> = if forced || key_file.exists() {
            Box::new(KeyFile(key_file))
        } else if keyring::Entry::store_status().is_ok() {
            Box::new(Keychain)
        } else {
            tracing::warn!("no system keyring found; the vault key is stored in a private file instead");
            Box::new(KeyFile(key_file))
        };
        Self::with(dir, keys)
    }

    pub fn with(dir: PathBuf, keys: Box<dyn KeyStore>) -> Self {
        Self(Arc::new(Inner { dir, keys, key: Mutex::new(None) }))
    }

    /// Where the key lives, for the settings page.
    pub fn keeper(&self) -> &'static str {
        self.0.keys.describe()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.path(name).is_ok_and(|p| p.exists())
    }

    pub async fn put(&self, name: &str, secret: impl AsRef<[u8]>) -> Result<()> {
        let secret = Zeroizing::new(secret.as_ref().to_vec());
        let name = name.to_owned();
        self.blocking(move |v| v.put(&name, &secret)).await
    }

    pub async fn get(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let name = name.to_owned();
        self.blocking(move |v| v.get(&name)).await
    }

    pub async fn get_string(&self, name: &str) -> Result<Option<Zeroizing<String>>> {
        let Some(raw) = self.get(name).await? else { return Ok(None) };
        let text = std::str::from_utf8(&raw).map_err(|_| Error::Vault("a saved account is damaged".into()))?;
        Ok(Some(Zeroizing::new(text.to_owned())))
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        match std::fs::remove_file(self.0.path(name)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io("could not remove a saved account")(e)),
        }
    }

    /// The credential store may put up a dialog and wait for the user, so it must never
    /// run on a thread that other work depends on.
    async fn blocking<T: Send + 'static>(&self, f: impl FnOnce(&Inner) -> Result<T> + Send + 'static) -> Result<T> {
        let inner = self.0.clone();
        tokio::task::spawn_blocking(move || f(&inner))
            .await
            .map_err(|_| Error::Vault("the secure storage stopped unexpectedly".into()))?
    }
}

impl Inner {
    fn path(&self, name: &str) -> Result<PathBuf> {
        let ok = !name.is_empty()
            && name.len() <= 64
            && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if ok { Ok(self.dir.join(format!("{name}.sealed"))) } else { Err(Error::Vault("invalid secret name".into())) }
    }

    fn cipher(&self) -> Result<XChaCha20Poly1305> {
        let mut slot = self.key.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(self.load_or_create_key()?);
        }
        let key = slot.as_ref().ok_or_else(|| Error::Vault("no vault key".into()))?;
        XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| Error::Vault("the vault key is damaged".into()))
    }

    fn load_or_create_key(&self) -> Result<Key> {
        if let Some(raw) = self.keys.load()? {
            let key = <[u8; KEY_LEN]>::try_from(raw.as_slice())
                .map_err(|_| Error::Vault(format!("the key in {} is damaged", self.keys.describe())))?;
            return Ok(Zeroizing::new(key));
        }
        let key = Zeroizing::new(random_bytes::<KEY_LEN>());
        self.keys.store(key.as_ref())?;
        Ok(key)
    }

    fn put(&self, name: &str, secret: &[u8]) -> Result<()> {
        let path = self.path(name)?;
        let nonce = random_bytes::<NONCE_LEN>();
        let sealed = self
            .cipher()?
            .encrypt(&XNonce::from(nonce), Payload { msg: secret, aad: name.as_bytes() })
            .map_err(|_| Error::Vault("could not encrypt a secret".into()))?;
        let mut file = Vec::with_capacity(MAGIC.len() + NONCE_LEN + sealed.len());
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&nonce);
        file.extend_from_slice(&sealed);
        write_private(&path, &file)
    }

    fn get(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let path = self.path(name)?;
        let file = match std::fs::read(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io("could not read a saved account")(e)),
        };
        open(&self.cipher()?, name, &file).map(|plain| Some(Zeroizing::new(plain))).ok_or_else(|| {
            Error::Vault(
                "A saved account cannot be decrypted, probably because the data folder came from another computer. \
                 Disconnect the account and link it again."
                    .into(),
            )
        })
    }
}

fn open(cipher: &XChaCha20Poly1305, name: &str, file: &[u8]) -> Option<Vec<u8>> {
    let (nonce, sealed) = file.strip_prefix(MAGIC)?.split_at_checked(NONCE_LEN)?;
    let nonce = XNonce::from(<[u8; NONCE_LEN]>::try_from(nonce).ok()?);
    cipher.decrypt(&nonce, Payload { msg: sealed, aad: name.as_bytes() }).ok()
}

/// Test double: keeps the key in memory.
#[cfg(test)]
#[derive(Default)]
pub struct MemoryKeys(Mutex<Option<Vec<u8>>>);

#[cfg(test)]
impl KeyStore for MemoryKeys {
    fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        Ok(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone().map(Zeroizing::new))
    }
    fn store(&self, key: &[u8]) -> Result<()> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(key.to_vec());
        Ok(())
    }
    fn describe(&self) -> &'static str {
        "memory"
    }
}

#[cfg(test)]
pub fn in_memory(dir: &std::path::Path) -> Vault {
    Vault::with(dir.to_owned(), Box::new(MemoryKeys::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn secrets_round_trip_and_are_not_readable_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let vault = in_memory(dir.path());
        assert!(vault.get("spotify").await.unwrap().is_none());
        vault.put("spotify", "very-secret-value").await.unwrap();
        assert_eq!(vault.get_string("spotify").await.unwrap().unwrap().as_str(), "very-secret-value");
        let raw = std::fs::read(dir.path().join("spotify.sealed")).unwrap();
        assert!(!raw.windows(6).any(|w| w == b"secret"));
        vault.remove("spotify").unwrap();
        vault.remove("spotify").unwrap();
        assert!(!vault.contains("spotify"));
    }

    #[tokio::test]
    async fn tampering_and_swapping_are_detected() {
        let dir = tempfile::tempdir().unwrap();
        let vault = in_memory(dir.path());
        vault.put("a", "alpha").await.unwrap();
        vault.put("b", "beta").await.unwrap();
        std::fs::copy(dir.path().join("a.sealed"), dir.path().join("b.sealed")).unwrap();
        assert!(vault.get("b").await.is_err(), "a file under another name must not open");

        let path = dir.path().join("a.sealed");
        let mut raw = std::fs::read(&path).unwrap();
        *raw.last_mut().unwrap() ^= 1;
        std::fs::write(&path, &raw).unwrap();
        assert!(vault.get("a").await.is_err());
        for short in [&b""[..], b"CRV1", b"CRV1tooshort"] {
            std::fs::write(&path, short).unwrap();
            assert!(vault.get("a").await.is_err());
        }
    }

    #[tokio::test]
    async fn names_cannot_escape_the_vault() {
        let dir = tempfile::tempdir().unwrap();
        let vault = in_memory(dir.path());
        for bad in ["", "../x", "a/b", "A", "a.b"] {
            assert!(vault.put(bad, "x").await.is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_locked_store_never_leads_to_a_new_key() {
        struct Locked;
        impl KeyStore for Locked {
            fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
                Err(Error::Vault("locked".into()))
            }
            fn store(&self, _: &[u8]) -> Result<()> {
                panic!("must not write a key while the store is locked");
            }
            fn describe(&self) -> &'static str {
                "locked"
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::with(dir.path().to_owned(), Box::new(Locked));
        assert!(vault.put("a", "x").await.is_err());
        assert!(!vault.contains("a"));
    }

    #[tokio::test]
    async fn key_file_fallback_is_private_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let make = || Vault::with(dir.path().to_owned(), Box::new(KeyFile(dir.path().join("key"))));
        make().put("a", "x").await.unwrap();
        assert_eq!(make().get("a").await.unwrap().unwrap().as_slice(), b"x");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("key")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
