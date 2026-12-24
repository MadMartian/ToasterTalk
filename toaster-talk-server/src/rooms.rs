use crate::{atomic_file, error::Error, keyring::VerifiedMuffin, state::MemberName};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
};
pub use toaster_talk_common::sanitize_filename;
use toaster_talk_common::{
    format_duration_secs, format_unix_utc, is_valid_room_name, muffin::Fingerprint,
};
use tracing::{debug, error, info, warn};

/// A room's name, which is also its identity: the room store, every membership and
/// every queued message are keyed by it. Newtype over `String` so the compiler
/// rejects transposing it with a member name or a session token.
///
/// `#[serde(transparent)]` keeps the on-disk YAML representation identical to a
/// bare string. `Borrow<str>` lets `HashMap<RoomName, _>` be queried with `&str`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomName(String);

/// Read-only `str` views shared by every `String` newtype in the crate (room and
/// member names, session tokens). Deliberately omits `Display`, `Deref`
/// and any `String` constructor: each newtype decides those for itself, because
/// `SessionToken` must redact its `Display` and expose no implicit `&str`, and
/// `MemberName` may only be built through its validating constructor.
/// `Borrow<str>` lets `HashMap<T, _>` / `HashSet<T>` be queried with a `&str`.
macro_rules! impl_str_newtype {
    ($t:ty) => {
        impl $t {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl AsRef<str> for $t {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
        impl std::borrow::Borrow<str> for $t {
            fn borrow(&self) -> &str {
                &self.0
            }
        }
        impl PartialEq<str> for $t {
            fn eq(&self, other: &str) -> bool {
                self.0 == other
            }
        }
        impl PartialEq<&str> for $t {
            fn eq(&self, other: &&str) -> bool {
                self.0.as_str() == *other
            }
        }
    };
}
pub(crate) use impl_str_newtype;

impl_str_newtype!(RoomName);

impl std::ops::Deref for RoomName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RoomName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl From<String> for RoomName {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for RoomName {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

// ── Room ─────────────────────────────────────────────────────────────────────

/// A persistent room definition. Serialized to the room store YAML file.
/// In-flight message queues are NOT stored here — those live in AppState.
///
/// Holds no credentials: a muffin states for itself which room it opens.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Room {
    pub name: RoomName,
    /// Unix timestamp (seconds since epoch) when the room was created.
    pub created_at_secs: u64,
    /// Unix timestamp (seconds since epoch) when the room expires.
    pub expires_at_secs: u64,
}

impl Room {
    pub fn is_expired(&self) -> bool {
        is_expired_at(self.expires_at_secs)
    }

    /// Human-readable expiry duration for CLI display.
    pub fn expires_in(&self) -> String {
        expires_in_str(self.expires_at_secs)
    }
}

/// Outcome of refreshing a room: its expiry before and after. The two are equal when
/// the room already lasted at least as long as a new one would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refreshed {
    pub old_expires_at_secs: u64,
    pub expires_at_secs: u64,
}

// ── Burn ─────────────────────────────────────────────────────────────────────

/// The ban on one muffin, filed under its fingerprint. Says what the muffin was, so
/// that an operator can recognise it, but holds no part of its signature.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Burn {
    pub room: RoomName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<MemberName>,
    /// Unix seconds.
    pub burnt_at_secs: u64,
    /// The muffin's own expiration (Unix ms), past which the burn is pointless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// The key that signed it, without which the burn is pointless.
    pub key_id: u8,
}

// ── RoomStore ─────────────────────────────────────────────────────────────────

/// Unknown fields are refused, so that a version 1 file (which held tokens) stops the
/// server instead of loading with its tokens taken for room names.
#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RoomStore {
    pub rooms: HashMap<RoomName, Room>,
    /// Kept apart from the rooms, so that recreating a room does not lift its burns.
    #[serde(default)]
    burns: BTreeMap<Fingerprint, Burn>,
    #[serde(skip)]
    store_path: PathBuf,
}

impl RoomStore {
    /// Load the room store from disk.
    ///
    /// A **missing** file is a safe default: this is a first run, so an empty store is
    /// correct and the file is created on the first mutation.
    ///
    /// A file that **exists but cannot be read or parsed is a fatal startup error**, not
    /// an empty store. Falling back to empty here silently destroys every room:
    /// the empty store is written back over `rooms.yaml` on the next mutation, and
    /// because no room was ever *deleted* or *expired*, nothing is logged by those paths
    /// — the rooms simply vanish and operators are left with muffins whose
    /// rooms no longer exist. A transient `EIO`/`EACCES`, a truncated file from a crash
    /// mid-write, or a hand-edit typo all reach this branch, so the blast radius of the
    /// old fallback was total and silent.
    ///
    /// Refusing to start is strictly safer: the data on disk is still intact, and the
    /// operator can fix permissions or restore a backup. This mirrors `reload` below,
    /// which has always erred rather than falling back for the same reason.
    pub fn load(store_path: PathBuf) -> Result<Self, Error> {
        let mut store = match Self::parse(&store_path) {
            Ok(Some(s)) => s,
            Ok(None) => {
                debug!(path = %store_path.display(), "room store file not found; starting fresh");
                RoomStore::default()
            }
            Err(e) => {
                error!(
                    path = %store_path.display(),
                    error = %e,
                    "room store file exists but is corrupt or unreadable; REFUSING to start \
                     rather than silently discarding every persisted room. The file on \
                     disk has not been modified — fix its permissions or contents, or restore a \
                     backup, then start the server again."
                );
                return Err(e);
            }
        };

        store.store_path = store_path;
        Ok(store)
    }

    /// Re-read the room store from disk for a live reload — this is what lets an
    /// operator hand-edit `rooms.yaml` (for example to extend a room's
    /// `expires_at_secs`) and have it take effect without a restart.
    ///
    /// Takes `&mut self` so that the caller holds the store exclusively **before** the
    /// file is read: a change saved between a read and a later lock would be lost.
    ///
    /// Unlike `load`, a missing or corrupt file is an `Err` that leaves the running
    /// store unchanged, never a silent empty-store fallback: `load`'s forgiving default
    /// is safe at startup (no agent has connected yet) but would be catastrophic on a
    /// live reload, wiping every room out from under connected agents because of a
    /// transient read or a typo.
    ///
    /// No reconciliation with `AppState` is needed: post-connect operations (send,
    /// receive) authorize purely against `AppState`, never against `RoomStore` — only
    /// `join` and the TTL sweeper consult it. A room removed by this reload therefore
    /// decays the same way an expired one already does (via the next sweep), not by an
    /// immediate disconnect.
    pub fn reload(&mut self) -> Result<(), Error> {
        let mut store = Self::parse(&self.store_path)?.ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("room store file not found: {}", self.store_path.display()),
            ))
        })?;
        store.store_path = std::mem::take(&mut self.store_path);
        *self = store;
        Ok(())
    }

    /// Parse the room store file, if present. `Ok(None)` means the file does not
    /// exist; `Err` means it exists but failed to read or parse.
    fn parse(store_path: &std::path::Path) -> Result<Option<Self>, Error> {
        if !store_path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(store_path)?;
        let store: RoomStore = serde_yml::from_str(&raw).map_err(|e| parse_error(&raw, &e))?;
        for (key, room) in &store.rooms {
            if !is_valid_room_name(&room.name) {
                return Err(Error::InvalidRoomName(room.name.to_string()));
            }
            // The key is not quoted: in a file half upgraded by hand it may be a token.
            if *key != room.name {
                return Err(Error::Serialization(format!(
                    "room '{}' is listed under a key that is not its name",
                    room.name
                )));
            }
        }
        info!(
            path = %store_path.display(),
            room_count = store.rooms.len(),
            "room store loaded"
        );
        Ok(Some(store))
    }

    /// Persist the store to disk atomically (see [`atomic_file::replace`]).
    async fn save(&self) -> Result<(), Error> {
        let yaml = serde_yml::to_string(self)?;
        atomic_file::replace(self.store_path.clone(), yaml)
            .await
            .map_err(|e| {
                error!(
                    path = %self.store_path.display(),
                    error = %e,
                    "FAILED to persist room store; the previous file is untouched"
                );
                Error::Io(e)
            })?;
        debug!(path = %self.store_path.display(), "room store saved atomically");
        Ok(())
    }

    // ── Muffins ───────────────────────────────────────────────────────────────

    /// Decide whether an authentic muffin opens its room at `now_ms`: it has started,
    /// it has not expired, a live room has the name it carries, and it is not burnt.
    pub fn admit(&self, muffin: &VerifiedMuffin, now_ms: u64) -> Result<&Room, Error> {
        let payload = muffin.payload();
        if payload.baked_at_ms > now_ms {
            // Round up: the muffin must be valid at the time shown.
            let start = payload.baked_at_ms.div_ceil(1000);
            return Err(Error::MuffinNotStarted(format_unix_utc(start)));
        }
        if let Some(expiry) = payload.expires_at_ms.filter(|t| *t <= now_ms) {
            return Err(Error::MuffinExpired(format_unix_utc(expiry / 1000)));
        }
        let room = self.require_live(&payload.room)?;
        if self.is_burnt(&muffin.fingerprint()) {
            return Err(Error::MuffinBurnt);
        }
        Ok(room)
    }

    pub fn is_burnt(&self, fingerprint: &Fingerprint) -> bool {
        self.burns.contains_key(fingerprint)
    }

    pub fn burns(&self) -> impl Iterator<Item = (&Fingerprint, &Burn)> {
        self.burns.iter()
    }

    /// Ban muffins, keeping the record of any that is burnt already. Returns once the
    /// burns are on disk; on an error none of them holds.
    pub async fn burn(
        &mut self,
        burns: impl IntoIterator<Item = (Fingerprint, Burn)>,
    ) -> Result<(), Error> {
        let before = self.burns.clone();
        for (fingerprint, burn) in burns {
            self.burns.entry(fingerprint).or_insert(burn);
        }
        self.save_burns(before).await
    }

    /// Lift the ban on a muffin. On an error it still holds.
    pub async fn unburn(&mut self, fingerprint: &Fingerprint) -> Result<Burn, Error> {
        let before = self.burns.clone();
        let burn = self
            .burns
            .remove(fingerprint)
            .ok_or(Error::NotBurnt(*fingerprint))?;
        self.save_burns(before).await?;
        Ok(burn)
    }

    /// Drop every burn whose muffin could not be used anyway, because it has expired or
    /// its key is gone. Returns how many were dropped.
    pub async fn drop_spent_burns(
        &mut self,
        now_ms: u64,
        holds_key: impl Fn(u8) -> bool,
    ) -> Result<usize, Error> {
        let before = self.burns.clone();
        self.burns.retain(|_, burn| {
            burn.expires_at_ms.is_none_or(|t| t > now_ms) && holds_key(burn.key_id)
        });
        let dropped = before.len() - self.burns.len();
        self.save_burns(before).await?;
        Ok(dropped)
    }

    /// Save if the burns differ in number from `before`, restoring `before` on failure.
    async fn save_burns(&mut self, before: BTreeMap<Fingerprint, Burn>) -> Result<(), Error> {
        if self.burns.len() == before.len() {
            return Ok(());
        }
        self.save().await.inspect_err(|_| self.burns = before)
    }

    pub fn get_by_name(&self, name: &str) -> Option<&Room> {
        self.rooms.get(name)
    }

    /// The canonical name of an existing room, or [`Error::RoomNotFound`].
    pub fn require(&self, name: &str) -> Result<RoomName, Error> {
        self.get_by_name(name)
            .map(|r| r.name.clone())
            .ok_or_else(|| Error::RoomNotFound(name.to_string()))
    }

    /// A room that exists and has not expired, swept or not.
    pub fn require_live(&self, name: &str) -> Result<&Room, Error> {
        let room = self
            .get_by_name(name)
            .ok_or_else(|| Error::RoomNotFound(name.to_string()))?;
        if room.is_expired() {
            return Err(Error::RoomExpired(name.to_string()));
        }
        Ok(room)
    }

    pub fn list(&self) -> Vec<&Room> {
        let mut rooms: Vec<&Room> = self.rooms.values().collect();
        rooms.sort_by_key(|r| r.created_at_secs);
        rooms
    }

    // ── Create ────────────────────────────────────────────────────────────────

    /// Create a new room.
    ///
    /// Refuses with [`Error::RoomExists`] if a room of that name already exists,
    /// rather than resetting its timestamps. Use [`RoomStore::create_or_replace`] to
    /// do that deliberately.
    pub async fn create(
        &mut self,
        name: String,
        ttl_days: u64,
        max_rooms: usize,
    ) -> Result<Room, Error> {
        self.create_inner(name, ttl_days, max_rooms, false)
            .await
            .map(|(room, _)| room)
    }

    /// Create a room, replacing any existing room of the same name, which gets fresh
    /// created/expiry timestamps. Returns the new room and whether an existing room was
    /// replaced. Evicting the replaced room's live members is the caller's job (the
    /// store holds no sessions). Muffins for the room keep working.
    pub async fn create_or_replace(
        &mut self,
        name: String,
        ttl_days: u64,
        max_rooms: usize,
    ) -> Result<(Room, bool), Error> {
        self.create_inner(name, ttl_days, max_rooms, true).await
    }

    async fn create_inner(
        &mut self,
        name: String,
        ttl_days: u64,
        max_rooms: usize,
        overwrite: bool,
    ) -> Result<(Room, bool), Error> {
        if !is_valid_room_name(&name) {
            return Err(Error::InvalidRoomName(name));
        }

        let exists = self.get_by_name(&name).is_some();
        if exists && !overwrite {
            return Err(Error::RoomExists(name));
        }

        // A replacement does not grow the store, so it is exempt from the cap.
        if !exists && self.rooms.len() >= max_rooms {
            return Err(Error::RoomLimitReached { max: max_rooms });
        }

        let now = now_secs()?;
        let expires_at_secs = room_expiry(now, ttl_days)?;

        let room = Room {
            name: RoomName::from(name.as_str()),
            created_at_secs: now,
            expires_at_secs,
        };

        let replaced = self.rooms.insert(room.name.clone(), room.clone());
        self.save().await?;

        match &replaced {
            Some(old) => warn!(
                room = %name,
                old_expires_at_secs = old.expires_at_secs,
                expires_in = room.expires_in(),
                "room replaced by explicit overwrite: timestamps reset"
            ),
            None => info!(room = %name, expires_in = room.expires_in(), "room created"),
        }

        Ok((room, replaced.is_some()))
    }

    // ── Delete ────────────────────────────────────────────────────────────────

    pub async fn delete(&mut self, name: &str) -> Result<Room, Error> {
        let room = self
            .rooms
            .remove(name)
            .ok_or_else(|| Error::RoomNotFound(name.to_string()))?;
        self.save().await?;

        info!(room = %name, "room deleted");
        Ok(room)
    }

    // ── Refresh ───────────────────────────────────────────────────────────────

    /// Extend a room to the expiry it would get if created now with `ttl_days`. Its
    /// creation timestamp, muffins and connected members are untouched; each muffin
    /// then works until the room's new expiry or its own, whichever comes first.
    ///
    /// Never shortens: a room that already expires later keeps its expiry. An expired
    /// room is refused even when the sweeper has yet to remove it.
    pub async fn refresh_room(&mut self, name: &str, ttl_days: u64) -> Result<Refreshed, Error> {
        let room = self
            .rooms
            .get_mut(name)
            .ok_or_else(|| Error::RoomNotFound(name.to_string()))?;
        if room.is_expired() {
            return Err(Error::RoomExpired(name.to_string()));
        }

        let old_expires_at_secs = room.expires_at_secs;
        let expires_at_secs = room_expiry(now_secs()?, ttl_days)?.max(old_expires_at_secs);
        room.expires_at_secs = expires_at_secs;

        self.save().await?;
        info!(
            room = %name,
            old_expires_at_secs,
            expires_at_secs,
            "room refreshed"
        );
        Ok(Refreshed {
            old_expires_at_secs,
            expires_at_secs,
        })
    }

    // ── TTL sweep ─────────────────────────────────────────────────────────────

    /// Remove all expired rooms. Returns the list of expired rooms for eviction.
    pub async fn remove_expired(&mut self) -> Result<Vec<Room>, Error> {
        let now = now_secs()?;
        let expired: Vec<RoomName> = self
            .rooms
            .iter()
            .filter(|(_, r)| r.expires_at_secs <= now)
            .map(|(name, _)| name.clone())
            .collect();

        if expired.is_empty() {
            return Ok(vec![]);
        }

        let mut removed = Vec::with_capacity(expired.len());
        for name in &expired {
            if let Some(room) = self.rooms.remove(name) {
                info!(room = %room.name, "room expired; removing");
                removed.push(room);
            }
        }

        self.save().await?;
        Ok(removed)
    }
}

// ── Utilities ─────────────────────────────────────────────────────────────────

/// Current time as Unix seconds, or an error if the system clock is before epoch.
pub fn now_secs() -> Result<u64, Error> {
    now_ms().map(|ms| ms / 1000)
}

/// Current time as Unix milliseconds, or an error if the system clock is before epoch.
pub fn now_ms() -> Result<u64, Error> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .map_err(|_| Error::Config("system clock is set before the Unix epoch".into()))
}

/// Describe a store file that would not parse, without quoting a room's key: in a
/// version 1 file every key is a room token.
fn parse_error(raw: &str, e: &serde_yml::Error) -> Error {
    #[derive(Deserialize)]
    struct AnyStore {
        rooms: HashMap<String, serde_yml::Mapping>,
    }
    let is_version_1 = serde_yml::from_str::<AnyStore>(raw).is_ok_and(|store| {
        store
            .rooms
            .values()
            .any(|room| room.contains_key("token") || room.contains_key("seats"))
    });
    if is_version_1 {
        return Error::OldRoomStore;
    }
    let message = e.to_string();
    // The parser leads with the path to the fault: "rooms.<key>.<field>: ...".
    let detail = match message.split_once(": ") {
        Some((path, rest)) if path.starts_with("rooms.") => rest,
        _ => &message,
    };
    Error::Serialization(detail.to_string())
}

/// Expiry (Unix seconds) of a room whose TTL of `ttl_days` starts at `now`.
fn room_expiry(now: u64, ttl_days: u64) -> Result<u64, Error> {
    ttl_days
        .checked_mul(86400)
        .and_then(|d| now.checked_add(d))
        .ok_or_else(|| Error::Config("room TTL causes integer overflow".into()))
}

fn is_expired_at(expires_at_secs: u64) -> bool {
    now_secs().map(|n| n >= expires_at_secs).unwrap_or(false)
}

fn expires_in_str(expires_at_secs: u64) -> String {
    match now_secs() {
        Err(_) => "unknown".into(),
        Ok(now) => {
            if now >= expires_at_secs {
                "expired".into()
            } else {
                format_duration_secs(expires_at_secs - now)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::keyring;
    use tempfile::TempDir;
    use toaster_talk_common::muffin::Payload;

    fn make_store(dir: &TempDir) -> RoomStore {
        RoomStore::load(dir.path().join("rooms.yaml")).unwrap()
    }

    #[test]
    fn test_load_missing_file_gives_empty_store() {
        let dir = TempDir::new().unwrap();
        let store = make_store(&dir);
        assert!(store.rooms.is_empty());
    }

    #[test]
    fn test_load_corrupted_file_is_err_and_preserves_file() {
        // A corrupt store must NOT degrade to an empty store: that fallback silently
        // destroyed every room (the empty store was saved back over rooms.yaml on the
        // next mutation, with no delete/expiry log line to explain it). Startup must
        // fail instead, leaving the on-disk file byte-for-byte intact for recovery.
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        let raw = b"not: valid: yaml: {{{";
        std::fs::write(&store_path, raw).unwrap();

        assert!(
            RoomStore::load(store_path.clone()).is_err(),
            "a corrupt store file must be a fatal startup error, not an empty store"
        );
        assert_eq!(
            std::fs::read(&store_path).unwrap(),
            raw,
            "load must never modify the store file it failed to parse"
        );
    }

    #[tokio::test]
    async fn test_load_rejects_truncated_store_rather_than_losing_rooms() {
        // Simulates the crash-mid-write case that the non-atomic save could produce.
        // The truncated file must not be silently reinterpreted as "no rooms".
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        {
            let mut store = RoomStore::load(store_path.clone()).unwrap();
            store.create("important".into(), 30, 50).await.unwrap();
        }

        let raw = std::fs::read_to_string(&store_path).unwrap();
        let truncated = &raw[..raw.len() / 2];
        std::fs::write(&store_path, truncated).unwrap();

        assert!(
            RoomStore::load(store_path).is_err(),
            "a truncated store must fail loudly, not present as an empty store"
        );
    }

    #[tokio::test]
    async fn test_save_is_atomic_and_leaves_no_temp_file() {
        // The temp file used for the atomic rename must not survive a successful save.
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        let mut store = RoomStore::load(store_path.clone()).unwrap();
        store.create("myroom".into(), 30, 50).await.unwrap();

        assert!(store_path.exists(), "store file must exist after save");
        assert!(
            !dir.path().join("rooms.yaml.tmp").exists(),
            "temp file must be renamed away, not left behind"
        );

        // The renamed-into-place file must be complete and parseable.
        let reloaded = RoomStore::load(store_path).unwrap();
        assert!(reloaded.get_by_name("myroom").is_some());
    }

    #[tokio::test]
    async fn test_save_creates_parent_directory() {
        // create_dir_all behaviour must survive the switch to temp-file + rename.
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("nested").join("deeper").join("rooms.yaml");
        let mut store = RoomStore::load(store_path.clone()).unwrap();
        store.create("myroom".into(), 30, 50).await.unwrap();

        assert!(store_path.exists(), "save must create missing parent dirs");
        let reloaded = RoomStore::load(store_path).unwrap();
        assert!(reloaded.get_by_name("myroom").is_some());
    }

    #[tokio::test]
    async fn test_round_trip_create_and_reload() {
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");

        {
            let mut store = RoomStore::load(store_path.clone()).unwrap();
            store.create("testroom".into(), 30, 50).await.unwrap();
        }

        let store2 = RoomStore::load(store_path).unwrap();
        let room = store2
            .get_by_name("testroom")
            .expect("room should persist after reload");
        assert_eq!(room.name, "testroom");
    }

    #[tokio::test]
    async fn test_room_limit_reached() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store.create("room1".into(), 30, 1).await.unwrap();
        let err = store.create("room2".into(), 30, 1).await.unwrap_err();
        assert!(matches!(err, crate::error::Error::RoomLimitReached { .. }));
    }

    #[tokio::test]
    async fn test_create_refuses_existing_room() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let first = store.create("myroom".into(), 30, 50).await.unwrap();

        let err = store.create("myroom".into(), 1, 50).await.unwrap_err();
        assert!(
            matches!(&err, crate::error::Error::RoomExists(n) if n == "myroom"),
            "expected RoomExists, got {err:?}"
        );
        for store in [&store, &make_store(&dir)] {
            let room = store.get_by_name("myroom").unwrap();
            assert_eq!(room.created_at_secs, first.created_at_secs);
            assert_eq!(room.expires_at_secs, first.expires_at_secs);
        }
    }

    #[tokio::test]
    async fn test_create_or_replace_resets_expiry() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let first = store.create("myroom".into(), 30, 50).await.unwrap();

        let (room, replaced) = store
            .create_or_replace("myroom".into(), 1, 50)
            .await
            .unwrap();
        assert!(replaced);
        assert!(room.expires_at_secs < first.expires_at_secs);
        assert_eq!(store.list().len(), 1);
        assert_eq!(
            make_store(&dir)
                .get_by_name("myroom")
                .unwrap()
                .expires_at_secs,
            room.expires_at_secs
        );
    }

    #[tokio::test]
    async fn test_create_or_replace_new_room_reports_not_replaced() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let (_, replaced) = store
            .create_or_replace("fresh".into(), 30, 50)
            .await
            .unwrap();
        assert!(!replaced);
        assert!(store.get_by_name("fresh").is_some());
    }

    #[tokio::test]
    async fn test_replace_at_room_limit_is_allowed() {
        // Replacing does not grow the store, so it must not trip the cap.
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store.create("room1".into(), 30, 1).await.unwrap();
        let (_, replaced) = store
            .create_or_replace("room1".into(), 30, 1)
            .await
            .unwrap();
        assert!(replaced);
        let err = store
            .create_or_replace("room2".into(), 30, 1)
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::RoomLimitReached { .. }));
    }

    #[tokio::test]
    async fn test_delete_removes_room() {
        // Rubric F-016: deletion must be persisted — verify via disk reload.
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        let mut store = RoomStore::load(store_path.clone()).unwrap();
        store.create("deleteme".into(), 30, 50).await.unwrap();
        store.delete("deleteme").await.unwrap();

        assert!(store.get_by_name("deleteme").is_none());

        let reloaded = RoomStore::load(store_path).unwrap();
        assert!(
            reloaded.get_by_name("deleteme").is_none(),
            "deletion must be persisted to disk"
        );
    }

    #[tokio::test]
    async fn test_room_name_rejects_space() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let result = store.create("my room".into(), 30, 50).await;
        assert!(matches!(result, Err(Error::InvalidRoomName(_))));
    }

    #[tokio::test]
    async fn test_room_name_rejects_quote() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let result = store.create("my\"room".into(), 30, 50).await;
        assert!(matches!(result, Err(Error::InvalidRoomName(_))));
    }

    #[tokio::test]
    async fn test_room_name_rejects_too_long() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let result = store.create("a".repeat(41), 30, 50).await;
        assert!(matches!(result, Err(Error::InvalidRoomName(_))));
    }

    #[tokio::test]
    async fn test_room_name_rejects_empty() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let result = store.create("".into(), 30, 50).await;
        assert!(matches!(result, Err(Error::InvalidRoomName(_))));
    }

    // ── SIGHUP room store reload (rubrics 8.15, 8.16) ─────────────────────────

    #[test]
    fn test_reload_missing_file_is_err() {
        // Rubric 8.16: a missing file must error, not silently produce an empty store.
        let dir = TempDir::new().unwrap();
        let err = make_store(&dir).reload().unwrap_err();
        assert!(matches!(err, Error::Io(_)));
    }

    #[tokio::test]
    async fn test_reload_corrupt_file_keeps_the_running_store() {
        // Rubric 8.16: malformed YAML must error, not silently produce an empty store.
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store.create("kept".into(), 1, 50).await.unwrap();
        std::fs::write(dir.path().join("rooms.yaml"), b"not: valid: yaml: {{{").unwrap();
        assert!(store.reload().is_err());
        assert!(store.get_by_name("kept").is_some());
        store.create("saved".into(), 1, 50).await.unwrap();
        assert!(make_store(&dir).get_by_name("saved").is_some());
    }

    #[tokio::test]
    async fn test_reload_picks_up_hand_edited_expiry() {
        // Rubric 8.15: the operator's use case is extending a room's expires_at_secs on
        // disk and having a reload pick it up, without needing to recreate the room.
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        let mut store = RoomStore::load(store_path.clone()).unwrap();
        store.create("myroom".into(), 1, 50).await.unwrap();

        let raw = std::fs::read_to_string(&store_path).unwrap();
        let edited = raw.replace(
            &format!(
                "expires_at_secs: {}",
                store.get_by_name("myroom").unwrap().expires_at_secs
            ),
            "expires_at_secs: 9999999999",
        );
        assert_ne!(raw, edited, "hand-edit must actually change the file");
        std::fs::write(&store_path, edited).unwrap();

        store.reload().unwrap();
        assert_eq!(
            store.get_by_name("myroom").unwrap().expires_at_secs,
            9999999999
        );
    }

    fn expire_room(store: &mut RoomStore, name: &str) {
        store.rooms.get_mut(name).unwrap().expires_at_secs = 1;
    }

    // Rubric 10.28.
    #[tokio::test]
    async fn test_refresh_room_extends_room_and_persists() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let before = store.create("myroom".into(), 2, 50).await.unwrap();

        let earliest = now_secs().unwrap() + 30 * 86400;
        let refreshed = store.refresh_room("myroom", 30).await.unwrap();

        assert_eq!(refreshed.old_expires_at_secs, before.expires_at_secs);
        assert!(refreshed.expires_at_secs >= earliest);
        let reloaded = make_store(&dir);
        let after = reloaded.get_by_name("myroom").unwrap();
        assert_eq!(after.expires_at_secs, refreshed.expires_at_secs);
        assert_eq!(after.created_at_secs, before.created_at_secs);
    }

    // Rubric 10.29.
    #[tokio::test]
    async fn test_refresh_room_never_shortens() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store.create("myroom".into(), 300, 50).await.unwrap();
        let refreshed = store.refresh_room("myroom", 30).await.unwrap();
        assert_eq!(refreshed.expires_at_secs, refreshed.old_expires_at_secs);
    }

    // Rubric 10.30.
    #[tokio::test]
    async fn test_refresh_expired_room_is_refused() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store.create("myroom".into(), 2, 50).await.unwrap();
        expire_room(&mut store, "myroom");

        assert!(matches!(
            store.refresh_room("myroom", 30).await,
            Err(Error::RoomExpired(_))
        ));
        assert_eq!(store.get_by_name("myroom").unwrap().expires_at_secs, 1);
    }

    // ── Version 1 files ───────────────────────────────────────────────────────

    #[test]
    fn version_1_file_is_refused_untouched_without_quoting_tokens() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("rooms.yaml");
        let room = "    name: qa\n    created_at_secs: 1\n    expires_at_secs: 9999999999\n";
        for (raw, friendly) in [
            (
                format!("rooms:\n  SECRET:\n{room}    token: SECRET\n    seats: {{}}\n"),
                true,
            ),
            // Written before seats existed.
            (
                format!("rooms:\n  SECRET:\n{room}    token: SECRET\n"),
                true,
            ),
            // Half upgraded by hand: fields removed, but the key is still the token.
            (format!("rooms:\n  SECRET:\n{room}"), false),
            (format!("rooms:\n  SECRET:\n{room}    colour: red\n"), false),
            ("rooms:\n  SECRET:\n    name: qa\n".to_string(), false),
        ] {
            std::fs::write(&path, &raw).unwrap();
            let error = RoomStore::load(path.clone()).unwrap_err();
            assert_eq!(matches!(error, Error::OldRoomStore), friendly, "{raw}");
            assert!(!error.to_string().contains("SECRET"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }

        // What the README's upgrade steps lead to.
        std::fs::write(&path, format!("rooms:\n  qa:\n{room}")).unwrap();
        assert!(RoomStore::load(path).unwrap().get_by_name("qa").is_some());
    }

    // ── Admission ─────────────────────────────────────────────────────────────

    async fn muffin(change: impl FnOnce(&mut Payload)) -> VerifiedMuffin {
        let mut payload = Payload {
            key_id: 0,
            baked_at_ms: 1_000,
            expires_at_ms: None,
            room: "myroom".into(),
            seat: None,
            description: None,
        };
        change(&mut payload);
        let keyring = keyring().await;
        keyring.verify(keyring.sign(payload).unwrap()).unwrap()
    }

    // Rubrics M.6 and M.7.
    #[tokio::test]
    async fn admission_respects_start_and_expiration() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store.create("myroom".into(), 2, 50).await.unwrap();

        let muffin = muffin(|p| p.expires_at_ms = Some(2_000)).await;
        match store.admit(&muffin, 999).unwrap_err() {
            Error::MuffinNotStarted(when) => assert_eq!(when, "1970-01-01 00:00:01 UTC"),
            other => panic!("expected MuffinNotStarted, got {other:?}"),
        }
        assert!(store.admit(&muffin, 1_000).is_ok());
        assert!(store.admit(&muffin, 1_999).is_ok());
        assert!(matches!(
            store.admit(&muffin, 2_000),
            Err(Error::MuffinExpired(_))
        ));
    }

    // Rubrics M.8 and M.9.
    #[tokio::test]
    async fn admission_needs_a_live_room_of_the_same_name() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store.create("other".into(), 2, 50).await.unwrap();
        let muffin = muffin(|_| ()).await;
        let now = now_ms().unwrap();
        assert!(matches!(
            store.admit(&muffin, now),
            Err(Error::RoomNotFound(_))
        ));
        store.create("myroom".into(), 2, 50).await.unwrap();
        assert!(store.admit(&muffin, now).is_ok());
        expire_room(&mut store, "myroom");
        assert!(matches!(
            store.admit(&muffin, now),
            Err(Error::RoomExpired(_))
        ));
        store.delete("myroom").await.unwrap();
        store.create("myroom".into(), 2, 50).await.unwrap();
        assert!(store.admit(&muffin, now).is_ok(), "the new room revives it");
    }

    // ── Burns ─────────────────────────────────────────────────────────────────

    fn burn_of(muffin: &VerifiedMuffin) -> (Fingerprint, Burn) {
        let p = muffin.payload();
        let burn = Burn {
            room: p.room.as_str().into(),
            seat: p.seat.as_deref().map(crate::test_support::mn),
            burnt_at_secs: 1,
            expires_at_ms: p.expires_at_ms,
            key_id: p.key_id,
        };
        (muffin.fingerprint(), burn)
    }

    // Rubrics M.20 and M.27.
    #[tokio::test]
    async fn burn_outlasts_a_restart_and_the_room_until_lifted() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store.create("myroom".into(), 2, 50).await.unwrap();
        let muffin = muffin(|p| p.seat = Some("alice".into())).await;
        store.burn([burn_of(&muffin)]).await.unwrap();

        store.delete("myroom").await.unwrap();
        store.create("myroom".into(), 2, 50).await.unwrap();
        let mut restarted = make_store(&dir);
        for store in [&store, &restarted] {
            let refused = store.admit(&muffin, 5_000);
            assert!(matches!(refused, Err(Error::MuffinBurnt)));
        }

        let burn = restarted.unburn(&muffin.fingerprint()).await.unwrap();
        assert_eq!(burn.seat.unwrap(), "alice");
        assert!(make_store(&dir).admit(&muffin, 5_000).is_ok());
        assert!(matches!(
            restarted.unburn(&muffin.fingerprint()).await,
            Err(Error::NotBurnt(_))
        ));
    }

    #[tokio::test]
    async fn burn_or_unburn_that_cannot_be_saved_changes_nothing() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let (kept, new) = (muffin(|_| ()).await, muffin(|p| p.baked_at_ms = 2).await);
        store.burn([burn_of(&kept)]).await.unwrap();

        // A directory where the temp file goes makes every save fail.
        std::fs::create_dir(dir.path().join("rooms.yaml.tmp")).unwrap();
        assert!(store.burn([burn_of(&new)]).await.is_err());
        assert!(store.unburn(&kept.fingerprint()).await.is_err());
        assert!(store.is_burnt(&kept.fingerprint()));
        assert!(!store.is_burnt(&new.fingerprint()));
    }

    #[tokio::test]
    async fn spent_burns_are_dropped() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let lasting = muffin(|_| ()).await;
        let expiring = muffin(|p| p.expires_at_ms = Some(9_000)).await;
        store
            .burn([burn_of(&lasting), burn_of(&expiring)])
            .await
            .unwrap();
        let key = lasting.payload().key_id;

        assert_eq!(store.drop_spent_burns(8_999, |_| true).await.unwrap(), 0);
        assert_eq!(store.drop_spent_burns(9_000, |_| true).await.unwrap(), 1);
        assert!(make_store(&dir).is_burnt(&lasting.fingerprint()));
        assert_eq!(
            store.drop_spent_burns(9_000, |id| id != key).await.unwrap(),
            1
        );
        assert_eq!(make_store(&dir).burns().count(), 0);
    }

    /// A fingerprint or name that looks like a number must come back as text.
    #[tokio::test]
    async fn numeric_looking_text_survives_the_file() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        for room in ["123", "true", "1e5", "0x10"] {
            store.create(room.into(), 2, 50).await.unwrap();
        }
        let (_, burn) = burn_of(&muffin(|_| ()).await);
        let digits = ["1".repeat(64), format!("1e{}", "5".repeat(62))];
        let prints = digits.map(|d| d.parse::<Fingerprint>().unwrap());
        store.burn(prints.map(|f| (f, burn.clone()))).await.unwrap();
        let reloaded = make_store(&dir);
        assert_eq!(reloaded.list().len(), 4);
        assert!(prints.iter().all(|f| reloaded.is_burnt(f)));
    }
}
