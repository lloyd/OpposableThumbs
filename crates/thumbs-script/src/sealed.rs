//! The vault on macOS: one encrypted file, and one key to it.  Where the key
//! is depends on how the program was signed.
//!
//! The keychain hands an item to the app that made it without asking, and
//! knows that app by its signature.  A released app's is its Developer ID,
//! the same in every version, so its key is in the keychain and nobody is
//! asked.  A development build's is a hash of that one build, so every
//! rebuild would be asked about again: its key is in the source instead, and
//! it never touches the keychain.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};

use crate::auth::Vault;

type Key = [u8; 32];
type Entries = BTreeMap<String, BTreeMap<String, String>>;

/// Starts the file, and is authenticated with it.
const MAGIC: &[u8] = b"thumbs1\n";

/// How long the first reader waits on the keychain's dialog, and how long
/// later ones do once it has gone unanswered that long.
const WAIT: Duration = Duration::from_secs(120);
const WAIT_AGAIN: Duration = Duration::from_secs(2);

/// Gets the key; makes one when told it may.
type Source = Arc<dyn Fn(bool) -> Result<Key, String> + Send + Sync>;

#[derive(Default)]
struct Asked {
    asking: bool,
    late: bool,
    got: Option<Result<Key, String>>,
}

pub struct SealedVault {
    path: PathBuf,
    source: Source,
    asked: Arc<(Mutex<Asked>, Condvar)>,
    wait: Duration,
}

impl SealedVault {
    pub fn new(path: PathBuf, source: Source) -> SealedVault {
        SealedVault {
            path,
            source,
            asked: Arc::default(),
            wait: WAIT,
        }
    }

    #[cfg(target_os = "macos")]
    pub fn keychain(path: PathBuf) -> SealedVault {
        SealedVault::new(path, Arc::new(keychain_key))
    }

    /// For development builds.  This hides secrets from a search or a glance
    /// and no more: whoever can read the file and this source can open it.
    pub fn obfuscated(path: PathBuf) -> SealedVault {
        use sha2::Digest;
        let key: Key = sha2::Sha256::digest(b"thumbs development vault").into();
        SealedVault::new(path, Arc::new(move |_| Ok(key)))
    }

    /// The key, asked for once: everyone waits on the same dialog, and a no
    /// stands until thumbs starts again.
    fn key(&self, make: bool) -> Result<Key, String> {
        let (m, c) = &*self.asked;
        let mut a = m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(got) = &a.got {
            return got.clone();
        }
        if !a.asking {
            a.asking = true;
            let (asked, source) = (self.asked.clone(), self.source.clone());
            std::thread::spawn(move || {
                let got = source(make);
                let (m, c) = &*asked;
                let mut a = m.lock().unwrap_or_else(|e| e.into_inner());
                a.got = Some(got);
                a.asking = false;
                c.notify_all();
            });
        }
        let wait = if a.late { WAIT_AGAIN } else { self.wait };
        let (mut a, _) = c
            .wait_timeout_while(a, wait, |a| a.got.is_none())
            .unwrap_or_else(|e| e.into_inner());
        match &a.got {
            Some(got) => got.clone(),
            None => {
                a.late = true;
                Err("the Keychain is waiting for you to allow thumbs".into())
            }
        }
    }

    /// Everything in the file.  With no file there's nothing to unlock, so
    /// the keychain isn't asked.
    fn read(&self) -> Result<Entries, String> {
        let err = |e: &dyn std::fmt::Display| format!("{}: {e}", self.path.display());
        let sealed = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Entries::new()),
            Err(e) => return Err(err(&e)),
        };
        let key = cipher(&self.key(false)?);
        let body = sealed
            .strip_prefix(MAGIC)
            .filter(|b| b.len() > NONCE_LEN)
            .ok_or_else(|| err(&"not a thumbs vault"))?;
        let (nonce, body) = body.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|e| err(&e))?;
        let mut body = body.to_vec();
        let text = key
            .open_in_place(nonce, Aad::from(MAGIC), &mut body)
            .map_err(|_| err(&"its key doesn't open it"))?;
        serde_json::from_slice(text).map_err(|e| err(&e))
    }

    fn write(&self, all: &Entries) -> Result<(), String> {
        let err = |e: &dyn std::fmt::Display| format!("{}: {e}", self.path.display());
        let key = cipher(&self.key(!self.path.exists())?);
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| err(&e))?;
        let mut body = serde_json::to_vec(all).map_err(|e| err(&e))?;
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(MAGIC),
            &mut body,
        )
        .map_err(|e| err(&e))?;
        let tmp = self.path.with_extension("tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp).map_err(|e| err(&e))?;
        let sealed = [MAGIC, &nonce, &body].concat();
        std::io::Write::write_all(&mut f, &sealed).map_err(|e| err(&e))?;
        f.sync_all().map_err(|e| err(&e))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| err(&e))
    }

    /// Changes the file, with other processes kept out.  A file that can't
    /// be read is never replaced.
    fn change(&self, f: impl FnOnce(&mut Entries) -> bool) -> Result<(), String> {
        let err = |e: std::io::Error| format!("{}: {e}", self.path.display());
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(err)?;
        }
        let lock = std::fs::File::create(self.path.with_extension("lock")).map_err(err)?;
        lock.lock().map_err(err)?;
        let mut all = self.read()?;
        if f(&mut all) {
            self.write(&all)
        } else {
            Ok(())
        }
    }

    fn look(&self) -> Entries {
        self.read().unwrap_or_else(|e| {
            eprintln!("thumbs: vault: {e}");
            Entries::new()
        })
    }
}

impl Vault for SealedVault {
    fn get(&self, adapter: &str, name: &str) -> Option<String> {
        match self.read() {
            Ok(all) => all.get(adapter)?.get(name).cloned(),
            Err(e) => {
                eprintln!("thumbs: vault: {e}");
                None
            }
        }
    }
    fn set(&self, adapter: &str, name: &str, value: &str) -> Result<(), String> {
        self.change(|all| {
            let shelf = all.entry(adapter.into()).or_default();
            shelf.insert(name.into(), value.into()).as_deref() != Some(value)
        })
    }
    fn remove(&self, adapter: &str, name: &str) -> Result<(), String> {
        self.change(|all| {
            all.get_mut(adapter)
                .is_some_and(|m| m.remove(name).is_some())
        })
    }
    fn values(&self, adapter: &str) -> Vec<String> {
        let mut all = self.look();
        all.remove(adapter)
            .map(|m| m.into_values().collect())
            .unwrap_or_default()
    }
    fn locked(&self) -> Option<String> {
        self.read().err()
    }
}

fn cipher(key: &Key) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).expect("a 32 byte key"))
}

/// Whether this program was signed for release, with a Developer ID from
/// Apple, and is still as it was signed.
#[cfg(target_os = "macos")]
pub fn released() -> bool {
    use security_framework::os::macos::code_signing::{Flags, SecCode, SecRequirement};
    // Apple's own test for one: TN3127.
    const DEVELOPER_ID: &str = "anchor apple generic \
        and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
        and certificate leaf[field.1.2.840.113635.100.6.1.13] exists";
    let Ok(need) = DEVELOPER_ID.parse::<SecRequirement>() else {
        return false;
    };
    SecCode::for_self(Flags::NONE).is_ok_and(|me| me.check_validity(Flags::NONE, &need).is_ok())
}

#[cfg(target_os = "macos")]
fn keychain_key(make: bool) -> Result<Key, String> {
    use security_framework::passwords::{get_generic_password, set_generic_password};
    // Not a name a development build ever used: an item one of those made
    // would be asked about.
    const SERVICE: &str = "dev.opposablethumbs.vault";
    const ACCOUNT: &str = "vault key";
    const NOT_FOUND: i32 = -25300;
    match get_generic_password(SERVICE, ACCOUNT) {
        Ok(b) => b
            .try_into()
            .map_err(|_| "the Keychain's thumbs key is damaged".into()),
        Err(e) if e.code() == NOT_FOUND && make => {
            let mut key = Key::default();
            getrandom::fill(&mut key).map_err(|e| e.to_string())?;
            set_generic_password(SERVICE, ACCOUNT, &key).map_err(|e| format!("keychain: {e}"))?;
            Ok(key)
        }
        Err(e) => Err(format!(
            "the Keychain didn't give thumbs its key ({e}); quit and reopen thumbs to be asked again"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn many_secrets_take_one_key_and_never_lie_in_the_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v/vault.sealed");
        let asks = Arc::new(AtomicUsize::new(0));
        let n = asks.clone();
        let v = SealedVault::new(
            path.clone(),
            Arc::new(move |_| {
                n.fetch_add(1, Ordering::SeqCst);
                Ok([7; 32])
            }),
        );
        assert!(v.get("club", "token").is_none() && v.locked().is_none());
        assert_eq!(asks.load(Ordering::SeqCst), 0);
        for name in ["token", "cred:email", "cred:password"] {
            v.set("club", name, &format!("hush-{name}")).unwrap();
        }
        v.remove("club", "cred:email").unwrap();
        assert_eq!(v.get("club", "token").unwrap(), "hush-token");
        assert_eq!(v.values("club").len(), 2);
        assert_eq!(asks.load(Ordering::SeqCst), 1);
        let raw = std::fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("hush"));
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&path).unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_development_build_keeps_secrets_out_of_sight_and_out_of_the_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault-dev.sealed");
        SealedVault::obfuscated(path.clone())
            .set("club", "token", "hush")
            .unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("hush"));
        // The next build opens it.
        let again = SealedVault::obfuscated(path);
        assert_eq!(again.get("club", "token").unwrap(), "hush");
        #[cfg(target_os = "macos")]
        assert!(!released());
    }

    #[test]
    fn a_locked_vault_says_so_and_is_never_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.sealed");
        SealedVault::new(path.clone(), Arc::new(|_| Ok([7; 32])))
            .set("club", "token", "t")
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let denied: Source = Arc::new(|_| Err("denied".into()));
        let wrong: Source = Arc::new(|_| Ok([8; 32]));
        let slow: Source = Arc::new(|_| {
            std::thread::sleep(Duration::from_secs(1));
            Ok([7; 32])
        });
        for source in [denied, wrong, slow] {
            let mut v = SealedVault::new(path.clone(), source);
            v.wait = Duration::from_millis(20);
            assert!(v.set("club", "token", "new").is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        let v = SealedVault::new(path, Arc::new(|_| Err("denied".into())));
        assert!(v.get("club", "token").is_none() && v.locked().is_some());
    }
}
