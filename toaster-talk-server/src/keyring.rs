//! The keyring: the keys whose muffins this server accepts.
//!
//! Owns key derivation, the keyring file and rotation. The newest key signs, and
//! every key listed verifies. Each private key is derived from the master secret, the
//! key's identifier and its creation time, and is never written to disk; the file
//! holds only identifiers, creation times and public keys.
//!
//! [`Keyring::sign`] and [`Keyring::verify`] take no lock. [`Keyring::add`] and
//! [`Keyring::remove`] are called while holding the room store exclusively, so a join
//! or a bake under way (which holds it shared) sees one keyring from start to finish.

use crate::{atomic_file, config::MasterSecret, error::Error, rooms::now_ms};
use arc_swap::ArcSwap;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use toaster_talk_common::muffin::{Muffin, Payload, SIGNATURE_LEN};
use tracing::{error, info, warn};

/// Keeps seeds derived here apart from anything else the master secret may derive.
const SEED_CONTEXT: &[u8] = b"ToasterTalk muffin key v1\0";

/// How far ahead of the clock [`Keyring::next_bake_time`] waits for a muffin to start.
const MAX_BAKE_WAIT_MS: u64 = 1000;

/// One key as the keyring file records it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyRecord {
    id: u8,
    /// Unix milliseconds. Part of the private key's derivation: never edit it.
    created_at_ms: u64,
    #[serde(with = "public_key_text")]
    public_key: [u8; 32],
}

mod public_key_text {
    use super::*;
    use serde::{de::Error, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(key: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&URL_SAFE_NO_PAD.encode(key))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        URL_SAFE_NO_PAD
            .decode(String::deserialize(d)?)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| D::Error::custom("public_key is not a 32-byte base64url key"))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyringFile {
    keys: Vec<KeyRecord>,
}

/// A consistent view of the keyring, replaced whole on every change.
struct Ring {
    /// Oldest first, never empty. The last one signs.
    keys: Vec<KeyRecord>,
    signer: Arc<Ed25519KeyPair>,
}

/// One key as shown to the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyInfo {
    pub id: u8,
    pub created_at_ms: u64,
    /// Whether this is the key that signs new muffins.
    pub signs: bool,
}

/// A muffin whose signature verified. Obtainable only from [`Keyring::verify`], so
/// code that takes one cannot be handed an unauthenticated muffin.
#[derive(Debug, Clone)]
pub struct VerifiedMuffin {
    muffin: Muffin,
    /// The key that verified it. An identifier alone could since have been reused.
    public_key: [u8; 32],
}

impl std::ops::Deref for VerifiedMuffin {
    type Target = Muffin;
    fn deref(&self) -> &Muffin {
        &self.muffin
    }
}

pub struct Keyring {
    path: PathBuf,
    master_secret: MasterSecret,
    ring: ArcSwap<Ring>,
    /// The latest start time given to a muffin that starts immediately.
    last_baked_ms: AtomicU64,
}

impl std::fmt::Debug for Keyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keyring")
            .field("path", &self.path)
            .field("keys", &self.list())
            .finish_non_exhaustive()
    }
}

/// The keyring file that belongs to the room store at `store_path`.
pub fn path_beside(store_path: &Path) -> PathBuf {
    store_path.with_file_name("keyring.yaml")
}

impl Keyring {
    /// Load the keyring, adding a key when none of the listed ones can sign.
    ///
    /// That happens on the first run, and after the master secret changed: the newest
    /// key then no longer derives from it. The old key stays, still accepted, until
    /// the operator removes it.
    ///
    /// A file that exists but cannot be read or parsed is an error and is left
    /// untouched: replacing it would silently invalidate every muffin.
    pub async fn load(path: PathBuf, master_secret: MasterSecret) -> Result<Self, Error> {
        let mut keys = read_keys(&path).inspect_err(|e| {
            error!(
                path = %path.display(),
                error = %e,
                "keyring file exists but is corrupt or unreadable; REFUSING to start rather \
                 than invalidating every muffin. The file has not been modified."
            );
        })?;
        keys.sort_by_key(|k| k.created_at_ms);

        let signer = match keys.last() {
            Some(newest) => Some(derive(&master_secret, newest.id, newest.created_at_ms)?)
                .filter(|pair| pair.public_key().as_ref() == newest.public_key),
            None => None,
        };
        let signer = match signer {
            Some(signer) => signer,
            None => {
                let (record, signer) = new_key(&master_secret, &keys)?;
                match keys.last() {
                    Some(old) => warn!(
                        new_key = record.id,
                        old_key = old.id,
                        "the master secret has changed: added a new signing key. The old key is \
                         STILL ACCEPTED — if the old secret leaked, remove it with `delkey`"
                    ),
                    None => warn!(
                        path = %path.display(),
                        key = record.id,
                        "no keyring found: created the first signing key. Any muffin baked \
                         before now is no longer accepted"
                    ),
                }
                keys.push(record);
                save(&path, &keys).await?;
                signer
            }
        };

        info!(path = %path.display(), keys = keys.len(), "keyring loaded");
        Ok(Self {
            path,
            master_secret,
            ring: ArcSwap::from_pointee(Ring {
                keys,
                signer: Arc::new(signer),
            }),
            last_baked_ms: AtomicU64::new(0),
        })
    }

    /// Every key, oldest first.
    pub fn list(&self) -> Vec<KeyInfo> {
        let ring = self.ring.load();
        let last = ring.keys.len() - 1;
        ring.keys
            .iter()
            .enumerate()
            .map(|(i, k)| KeyInfo {
                id: k.id,
                created_at_ms: k.created_at_ms,
                signs: i == last,
            })
            .collect()
    }

    /// Whether a key with this identifier is on the keyring.
    pub fn holds(&self, key_id: u8) -> bool {
        self.ring.load().keys.iter().any(|k| k.id == key_id)
    }

    /// Whether the key that verified `muffin` is still on the keyring.
    pub fn still_accepts(&self, muffin: &VerifiedMuffin) -> bool {
        self.ring
            .load()
            .keys
            .iter()
            .any(|k| k.public_key == muffin.public_key)
    }

    /// Sign `payload` with the newest key, whose identifier replaces the one given.
    pub fn sign(&self, payload: Payload) -> Result<Muffin, Error> {
        let ring = self.ring.load();
        let key_id = ring.keys[ring.keys.len() - 1].id;
        Ok(Muffin::bake(Payload { key_id, ..payload }, |message| {
            let mut signature = [0; SIGNATURE_LEN];
            signature.copy_from_slice(ring.signer.sign(message).as_ref());
            signature
        })?)
    }

    /// Check a muffin's signature against the key it names.
    pub fn verify(&self, muffin: Muffin) -> Result<VerifiedMuffin, Error> {
        let key_id = muffin.payload().key_id;
        let ring = self.ring.load();
        let Some(key) = ring.keys.iter().find(|k| k.id == key_id) else {
            warn!(key_id, "muffin refused — its key is not on the keyring");
            return Err(Error::MuffinNotAuthentic);
        };
        UnparsedPublicKey::new(&ED25519, key.public_key)
            .verify(&muffin.signed_message(), muffin.signature())
            .map_err(|_| {
                warn!(key_id, "muffin refused — its signature is invalid");
                Error::MuffinNotAuthentic
            })?;
        Ok(VerifiedMuffin {
            muffin,
            public_key: key.public_key,
        })
    }

    /// Parse and verify a muffin's text.
    pub fn verify_text(&self, text: &str) -> Result<VerifiedMuffin, Error> {
        let muffin = Muffin::parse(text).map_err(|e| {
            warn!(reason = %e, "muffin refused — it is not well formed");
            Error::MuffinNotAuthentic
        })?;
        self.verify(muffin)
    }

    /// The start time for a muffin that starts immediately: now, but never a time
    /// already given out. Returns once that time has arrived, so that a muffin from a
    /// large batch is not refused as not yet valid (unless the clock was set back).
    pub async fn next_bake_time(&self) -> Result<u64, Error> {
        let now = now_ms()?;
        let next = |last: u64| now.max(last + 1);
        let last = self
            .last_baked_ms
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |last| Some(next(last)))
            .unwrap_or_else(|last| last);
        let start = next(last);
        let ahead = start - now;
        if (1..=MAX_BAKE_WAIT_MS).contains(&ahead) {
            tokio::time::sleep(std::time::Duration::from_millis(ahead)).await;
        }
        Ok(start)
    }

    /// Start a rotation: add a key, which signs from now on. Refused while an earlier
    /// rotation is unfinished. Returns the new key's identifier and the old one's.
    ///
    /// The caller holds the room store exclusively.
    pub async fn add(&self) -> Result<(u8, u8), Error> {
        let ring = self.ring.load_full();
        if ring.keys.len() > 1 {
            return Err(Error::RotationUnfinished(ring.keys[0].id));
        }
        let old_id = ring.keys[0].id;
        let (record, signer) = new_key(&self.master_secret, &ring.keys)?;
        let new_id = record.id;
        let mut keys = ring.keys.clone();
        keys.push(record);
        save(&self.path, &keys).await?;
        self.ring.store(Arc::new(Ring {
            keys,
            signer: Arc::new(signer),
        }));
        info!(new_key = new_id, old_key = old_id, "key rotation started");
        Ok((new_id, old_id))
    }

    /// Remove a key, so that no muffin it signed is accepted. Refused for the key that
    /// signs. The file is written first: on an error the key is still accepted.
    ///
    /// The caller holds the room store exclusively, and evicts the key's members
    /// before releasing it.
    pub async fn remove(&self, key_id: u8) -> Result<(), Error> {
        let ring = self.ring.load_full();
        let at = ring
            .keys
            .iter()
            .position(|k| k.id == key_id)
            .ok_or(Error::KeyNotFound(key_id))?;
        if at == ring.keys.len() - 1 {
            return Err(Error::KeySigns(key_id));
        }
        let mut keys = ring.keys.clone();
        keys.remove(at);
        save(&self.path, &keys).await?;
        self.ring.store(Arc::new(Ring {
            keys,
            signer: ring.signer.clone(),
        }));
        info!(key = key_id, "key removed from the keyring");
        Ok(())
    }
}

fn read_keys(path: &Path) -> Result<Vec<KeyRecord>, Error> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file: KeyringFile = serde_yml::from_str(&std::fs::read_to_string(path)?)?;
    let mut ids: Vec<u8> = file.keys.iter().map(|k| k.id).collect();
    ids.sort_unstable();
    if ids.windows(2).any(|w| w[0] == w[1]) {
        return Err(Error::Serialization(
            "two keys on the keyring share an identifier".into(),
        ));
    }
    Ok(file.keys)
}

async fn save(path: &Path, keys: &[KeyRecord]) -> Result<(), Error> {
    let yaml = serde_yml::to_string(&KeyringFile {
        keys: keys.to_vec(),
    })?;
    atomic_file::replace(path.to_path_buf(), yaml)
        .await
        .map_err(|e| {
            error!(path = %path.display(), error = %e, "FAILED to persist the keyring; it is unchanged");
            Error::Io(e)
        })
}

/// A key newer than all of `existing`, with an identifier none of them uses.
///
/// Identifiers count up and wrap, so one is not reused until 255 others have been.
fn new_key(
    master_secret: &MasterSecret,
    existing: &[KeyRecord],
) -> Result<(KeyRecord, Ed25519KeyPair), Error> {
    let newest = existing.last();
    let first = newest.map_or(1, |k| k.id.wrapping_add(1));
    let id = (0..=u8::MAX)
        .map(|n| first.wrapping_add(n))
        .find(|id| *id != 0 && existing.iter().all(|k| k.id != *id))
        .ok_or_else(|| Error::Config("the keyring is full".into()))?;
    let created_at_ms = now_ms()?.max(newest.map_or(0, |k| k.created_at_ms + 1));
    let pair = derive(master_secret, id, created_at_ms)?;
    let mut public_key = [0; 32];
    public_key.copy_from_slice(pair.public_key().as_ref());
    let record = KeyRecord {
        id,
        created_at_ms,
        public_key,
    };
    Ok((record, pair))
}

fn derive(
    master_secret: &MasterSecret,
    id: u8,
    created_at_ms: u64,
) -> Result<Ed25519KeyPair, Error> {
    let internal = |_| Error::Internal("could not derive a signing key".into());
    let mut mac = Hmac::<Sha256>::new_from_slice(master_secret.as_bytes())
        .map_err(|_| Error::Internal("could not derive a signing key".into()))?;
    mac.update(SEED_CONTEXT);
    mac.update(&[id]);
    mac.update(&created_at_ms.to_be_bytes());
    Ed25519KeyPair::from_seed_unchecked(&mac.finalize().into_bytes()).map_err(internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TEST_MASTER_SECRET;
    use tempfile::TempDir;

    async fn load(dir: &TempDir) -> Keyring {
        load_with(dir, TEST_MASTER_SECRET).await
    }

    async fn load_with(dir: &TempDir, secret: &[u8]) -> Keyring {
        Keyring::load(dir.path().join("keyring.yaml"), MasterSecret::new(secret))
            .await
            .unwrap()
    }

    fn bake(keyring: &Keyring) -> Muffin {
        keyring
            .sign(Payload {
                key_id: 0,
                baked_at_ms: 1,
                expires_at_ms: None,
                room: "room".into(),
                seat: Some("alice".into()),
                description: None,
            })
            .unwrap()
    }

    fn ids(keyring: &Keyring) -> Vec<(u8, bool)> {
        keyring.list().iter().map(|k| (k.id, k.signs)).collect()
    }

    #[tokio::test]
    async fn first_load_creates_a_signing_key_that_survives_a_restart() {
        let dir = TempDir::new().unwrap();
        let muffin = bake(&load(&dir).await);
        let restarted = load(&dir).await;
        assert_eq!(ids(&restarted), [(1, true)]);
        assert!(restarted.verify(muffin).is_ok());
    }

    #[tokio::test]
    async fn file_holds_no_private_key() {
        let dir = TempDir::new().unwrap();
        let keyring = load(&dir).await;
        let raw = std::fs::read_to_string(dir.path().join("keyring.yaml")).unwrap();
        let fields: Vec<&str> = raw
            .lines()
            .filter_map(|l| l.trim_start_matches(['-', ' ']).split_once(':'))
            .map(|(name, _)| name)
            .collect();
        assert_eq!(fields, ["keys", "id", "created_at_ms", "public_key"]);
        let public = URL_SAFE_NO_PAD.encode(keyring.ring.load().signer.public_key());
        assert!(raw.contains(&public));
    }

    // Rubrics M.4 and M.5.
    #[tokio::test]
    async fn altered_or_foreign_muffins_are_not_authentic() {
        let dir = TempDir::new().unwrap();
        let keyring = load(&dir).await;
        let muffin = bake(&keyring);
        let bytes = URL_SAFE_NO_PAD.decode(muffin.to_text()).unwrap();
        for i in 0..bytes.len() {
            let mut altered = bytes.clone();
            altered[i] ^= 1;
            let result = keyring.verify_text(&URL_SAFE_NO_PAD.encode(altered));
            assert!(
                matches!(result, Err(Error::MuffinNotAuthentic)),
                "flipping a bit of byte {i} must be detected"
            );
        }

        let other_dir = TempDir::new().unwrap();
        let foreign = bake(&load_with(&other_dir, b"another secret of enough length").await);
        assert!(matches!(
            keyring.verify(foreign),
            Err(Error::MuffinNotAuthentic)
        ));
    }

    // Rubrics M.12, M.13 and M.14.
    #[tokio::test]
    async fn rotation_keeps_old_muffins_until_the_key_is_removed() {
        let dir = TempDir::new().unwrap();
        let keyring = load(&dir).await;
        let old = bake(&keyring);

        assert_eq!(keyring.add().await.unwrap(), (2, 1));
        assert_eq!(ids(&keyring), [(1, false), (2, true)]);
        let new = bake(&keyring);
        assert_eq!(new.payload().key_id, 2);
        assert!(keyring.verify(old.clone()).is_ok());
        assert!(matches!(
            keyring.add().await,
            Err(Error::RotationUnfinished(1))
        ));

        let verified = keyring.verify(old.clone()).unwrap();
        assert!(keyring.still_accepts(&verified));
        keyring.remove(1).await.unwrap();
        assert!(!keyring.still_accepts(&verified));
        assert!(matches!(
            keyring.verify(old.clone()),
            Err(Error::MuffinNotAuthentic)
        ));

        let restarted = load(&dir).await;
        assert_eq!(ids(&restarted), [(2, true)]);
        assert!(restarted.verify(old).is_err());
        assert!(restarted.verify(new).is_ok());
    }

    #[tokio::test]
    async fn signing_and_unknown_keys_cannot_be_removed() {
        let dir = TempDir::new().unwrap();
        let keyring = load(&dir).await;
        assert!(matches!(keyring.remove(1).await, Err(Error::KeySigns(1))));
        assert!(matches!(
            keyring.remove(9).await,
            Err(Error::KeyNotFound(9))
        ));
    }

    #[tokio::test]
    async fn changed_master_secret_adds_a_key_and_keeps_the_old_one() {
        let dir = TempDir::new().unwrap();
        let old = bake(&load(&dir).await);
        let secret = b"a completely different master secret";
        let keyring = load_with(&dir, secret).await;
        assert_eq!(ids(&keyring), [(1, false), (2, true)]);
        assert!(keyring.verify(old).is_ok());
        assert!(keyring.verify(bake(&keyring)).is_ok());
        assert_eq!(ids(&load_with(&dir, secret).await).len(), 2);
    }

    #[tokio::test]
    async fn failed_save_leaves_the_keyring_unchanged() {
        let dir = TempDir::new().unwrap();
        let keyring = load(&dir).await;
        // A directory where the temp file goes makes every save fail.
        let blocker = dir.path().join("keyring.yaml.tmp");
        std::fs::create_dir(&blocker).unwrap();
        assert!(keyring.add().await.is_err());
        assert_eq!(ids(&keyring), [(1, true)]);

        std::fs::remove_dir(&blocker).unwrap();
        keyring.add().await.unwrap();
        std::fs::create_dir(&blocker).unwrap();
        assert!(keyring.remove(1).await.is_err());
        assert_eq!(ids(&keyring), [(1, false), (2, true)]);
    }

    #[tokio::test]
    async fn corrupt_file_is_an_error_and_is_left_untouched() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("keyring.yaml");
        for raw in ["keys: {{{", "keys: []\nextra: 1\n", "keyz: []\n"] {
            std::fs::write(&path, raw).unwrap();
            let result = Keyring::load(path.clone(), MasterSecret::new(TEST_MASTER_SECRET)).await;
            assert!(result.is_err(), "{raw}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
    }

    #[test]
    fn identifiers_wrap_past_zero_and_skip_those_in_use() {
        let secret = MasterSecret::new(TEST_MASTER_SECRET);
        let record = |id| KeyRecord {
            id,
            created_at_ms: 5,
            public_key: [0; 32],
        };
        let next = |keys: &[KeyRecord]| new_key(&secret, keys).unwrap().0.id;
        assert_eq!(next(&[]), 1);
        assert_eq!(next(&[record(1), record(255)]), 2);
    }

    #[test]
    fn a_new_key_is_always_the_newest() {
        let secret = MasterSecret::new(TEST_MASTER_SECRET);
        let far = KeyRecord {
            id: 1,
            created_at_ms: u64::MAX / 2,
            public_key: [0; 32],
        };
        let (record, _) = new_key(&secret, &[far]).unwrap();
        assert_eq!(record.created_at_ms, u64::MAX / 2 + 1);
    }

    #[tokio::test]
    async fn bake_times_never_repeat_and_have_arrived() {
        let dir = TempDir::new().unwrap();
        let keyring = load(&dir).await;
        let mut last = 0;
        for _ in 0..20 {
            let start = keyring.next_bake_time().await.unwrap();
            assert!(start > last);
            assert!(start <= now_ms().unwrap());
            last = start;
        }
    }
}
