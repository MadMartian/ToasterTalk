use crate::{error::Error, state::MemberName};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{collections::HashMap, path::PathBuf};
pub use toaster_talk_common::sanitize_filename;
use toaster_talk_common::{ct_bytes_eq, format_duration_secs, is_valid_room_name};
use tracing::{debug, error, info, warn};

type HmacSha256 = Hmac<Sha256>;

/// A room access credential. Newtype over `String` (M-R5-002) so the compiler
/// rejects accidental confusion between room tokens, seat tokens, and session
/// tokens — all of which are otherwise indistinguishable `String`s.
///
/// `#[serde(transparent)]` keeps the on-disk YAML representation identical to a
/// bare string. `Borrow<str>` lets `HashMap<RoomToken, _>` be queried with `&str`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomToken(pub String);

/// A per-member seat credential. See [`RoomToken`] for the newtype rationale.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SeatToken(pub String);

/// Read-only `str` views shared by every `String` newtype in the crate (room,
/// seat, session tokens and member names). Deliberately omits `Display`, `Deref`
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

/// `impl_str_newtype!` plus a transparent `Deref`/`Display` and an unchecked
/// `From<String>` — the full surface for the room/seat token newtypes.
macro_rules! impl_token_newtype {
    ($t:ty) => {
        impl_str_newtype!($t);
        impl std::ops::Deref for $t {
            type Target = str;
            fn deref(&self) -> &str {
                &self.0
            }
        }
        impl std::fmt::Display for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
        impl From<String> for $t {
            fn from(s: String) -> Self {
                Self(s)
            }
        }
    };
}

impl_token_newtype!(RoomToken);
impl_token_newtype!(SeatToken);

// ── Token generation ──────────────────────────────────────────────────────────

/// Generate a room token: HMAC-SHA256(key=master_secret, msg=room_name).
///
/// Output is 32 bytes base64url-no-pad encoded (43 chars). HMAC accepts any
/// key length; the `.expect` is unreachable.
fn generate_room_token(secret: &[u8], room_name: &str) -> RoomToken {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(room_name.as_bytes());
    RoomToken(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

/// Generate a seat token: HMAC-SHA256(key=master_secret, msg=room_name || '\0' || member_name).
///
/// The null-byte separator prevents collisions between (room="foo", member="bar")
/// and (room="f", member="oobar").
pub fn generate_seat_token(secret: &[u8], room_name: &str, member_name: &str) -> SeatToken {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(room_name.as_bytes());
    mac.update(b"\0");
    mac.update(member_name.as_bytes());
    SeatToken(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

// ── MemberSeat ────────────────────────────────────────────────────────────────

/// A persisted seat token entry within a room. Stored in `Room.seats`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemberSeat {
    pub member_name: MemberName,
    pub created_at_secs: u64,
    pub expires_at_secs: u64,
}

impl MemberSeat {
    pub fn is_expired(&self) -> bool {
        is_expired_at(self.expires_at_secs)
    }

    pub fn expires_in(&self) -> String {
        expires_in_str(self.expires_at_secs)
    }
}

// ── Room ─────────────────────────────────────────────────────────────────────

/// A persistent room definition. Serialized to the room store YAML file.
/// In-flight message queues are NOT stored here — those live in AppState.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Room {
    pub name: String,
    pub token: RoomToken,
    /// Unix timestamp (seconds since epoch) when the room was created.
    pub created_at_secs: u64,
    /// Unix timestamp (seconds since epoch) when the room expires.
    pub expires_at_secs: u64,
    /// Registered seat tokens for this room. `#[serde(default)]` ensures rooms
    /// stored before seat tokens were introduced deserialize correctly.
    #[serde(default)]
    pub seats: HashMap<SeatToken, MemberSeat>,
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

/// Outcome of refreshing a room or seat token: its expiry before and after. The
/// two are equal when the token already lasted at least as long as a new one would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refreshed {
    pub old_expires_at_secs: u64,
    pub expires_at_secs: u64,
}

// ── RoomStore ─────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct RoomStore {
    pub rooms: HashMap<RoomToken, Room>,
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
    /// an empty store. Falling back to empty here silently destroys every room and seat:
    /// the empty store is written back over `rooms.yaml` on the next mutation, and
    /// because no room was ever *deleted* or *expired*, nothing is logged by those paths
    /// — the rooms simply vanish and operators are left with orphaned token files whose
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
                     rather than silently discarding every persisted room and seat. The file on \
                     disk has not been modified — fix its permissions or contents, or restore a \
                     backup, then start the server again."
                );
                return Err(e);
            }
        };

        store.store_path = store_path;
        Ok(store)
    }

    /// Re-read the room store from disk for a live `SIGHUP` reload — this is what lets
    /// an operator hand-edit `rooms.yaml` (for example to extend a room's or seat's
    /// `expires_at_secs`) and have it take effect without a restart.
    ///
    /// Unlike `load`, a missing or corrupt file is an `Err`, never a silent empty-store
    /// fallback: `load`'s forgiving default is safe at startup (no agent has connected
    /// yet) but would be catastrophic on a live reload, wiping every room and seat out
    /// from under connected agents because of a transient read or a typo. The caller
    /// must keep the running store unchanged on error, mirroring `Config::reload`.
    ///
    /// No reconciliation with `AppState` is needed: post-connect operations (send,
    /// receive) authorize purely against `AppState`, never against `RoomStore` — only
    /// `connect` and the TTL sweeper consult it. A room or seat removed by this reload
    /// therefore decays the same way an expired one already does (via the next sweep),
    /// not by an immediate disconnect.
    pub fn reload(store_path: PathBuf) -> Result<Self, Error> {
        let mut store = Self::parse(&store_path)?.ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("room store file not found: {}", store_path.display()),
            ))
        })?;
        store.store_path = store_path;
        Ok(store)
    }

    /// Parse the room store file, if present. `Ok(None)` means the file does not
    /// exist; `Err` means it exists but failed to read or parse.
    fn parse(store_path: &std::path::Path) -> Result<Option<Self>, Error> {
        if !store_path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(store_path)?;
        let store: RoomStore = serde_yml::from_str(&raw)?;
        info!(
            path = %store_path.display(),
            room_count = store.rooms.len(),
            "room store loaded"
        );
        Ok(Some(store))
    }

    /// Persist the store to disk **atomically**: serialize to a sibling temp file,
    /// `fsync` it, then `rename` it over the real path.
    ///
    /// A plain `fs::write` truncates the target before writing, so a crash, kill, or
    /// full disk mid-write leaves a truncated or empty `rooms.yaml` — which the next
    /// startup cannot parse, silently losing every room and seat. `rename` within the
    /// same directory is atomic on POSIX, so a reader either sees the whole previous
    /// file or the whole new one, never a partial write. The `fsync` on the temp file
    /// orders its contents before the rename; the directory `fsync` afterward makes the
    /// rename itself durable across power loss.
    async fn save(&self) -> Result<(), Error> {
        let yaml = serde_yml::to_string(self)?;
        let path = self.store_path.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }

            // Temp file must be a sibling: `rename` is only atomic within one filesystem.
            let tmp_path = match path.file_name() {
                Some(name) => {
                    let mut n = name.to_os_string();
                    n.push(".tmp");
                    path.with_file_name(n)
                }
                None => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("room store path has no file name: {}", path.display()),
                    ))
                }
            };

            let write_result = (|| {
                let mut f = std::fs::File::create(&tmp_path)?;
                std::io::Write::write_all(&mut f, yaml.as_bytes())?;
                f.sync_all()?;
                drop(f);
                std::fs::rename(&tmp_path, &path)?;

                // Durably record the rename itself. Not all platforms support opening a
                // directory for fsync (Windows notably does not), so a failure here is
                // logged and tolerated: the rename has already happened and is visible.
                if let Some(parent) = path.parent() {
                    match std::fs::File::open(parent) {
                        Ok(dir) => {
                            if let Err(e) = dir.sync_all() {
                                debug!(
                                    path = %parent.display(),
                                    error = %e,
                                    "could not fsync room store directory; rename is visible but may not survive power loss"
                                );
                            }
                        }
                        Err(e) => debug!(
                            path = %parent.display(),
                            error = %e,
                            "could not open room store directory to fsync"
                        ),
                    }
                }
                Ok::<_, std::io::Error>(())
            })();

            if write_result.is_err() {
                // Leave the previous rooms.yaml untouched; drop the partial temp file.
                let _ = std::fs::remove_file(&tmp_path);
            }
            write_result
        })
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?
        .map_err(|e| {
            error!(
                path = %self.store_path.display(),
                error = %e,
                "FAILED to persist room store; on-disk state is now stale relative to memory"
            );
            Error::Io(e)
        })?;
        debug!(path = %self.store_path.display(), "room store saved atomically");
        Ok(())
    }

    // ── Token verification ────────────────────────────────────────────────────

    /// Verify a room token using constant-time comparison to resist timing attacks.
    pub fn verify_token(&self, token: &str) -> Option<&Room> {
        // Linear scan with constant-time comparison — O(n) over max_rooms (≤50 by default),
        // which avoids the timing side-channel of HashMap's non-constant-time key comparison.
        let token_bytes = token.as_bytes();
        self.rooms
            .iter()
            .find(|(k, _)| ct_bytes_eq(k.as_bytes(), token_bytes))
            .map(|(_, v)| v)
    }

    /// Find the room and seat that matches a given seat token.
    /// O(rooms × seats per room) scan with constant-time comparison.
    pub fn seat_for_token(&self, seat_token: &str) -> Option<(&Room, &MemberSeat)> {
        let token_bytes = seat_token.as_bytes();
        for room in self.rooms.values() {
            if let Some((_, seat)) = room
                .seats
                .iter()
                .find(|(k, _)| ct_bytes_eq(k.as_bytes(), token_bytes))
            {
                return Some((room, seat));
            }
        }
        None
    }

    pub fn get_by_name(&self, name: &str) -> Option<&Room> {
        self.rooms.values().find(|r| r.name == name)
    }

    pub fn list(&self) -> Vec<&Room> {
        let mut rooms: Vec<&Room> = self.rooms.values().collect();
        rooms.sort_by_key(|r| r.created_at_secs);
        rooms
    }

    // ── Create ────────────────────────────────────────────────────────────────

    /// Create a new room. Token is HMAC-SHA256(master_secret, room_name).
    /// Returns the room definition including the generated token.
    /// The caller (CLI via mgmt socket) is responsible for writing the token file.
    ///
    /// Refuses with [`Error::RoomExists`] if a room of that name already exists:
    /// the token is deterministic in the name, so a second create would land on
    /// the same key and silently replace the live room — emptying its seats and
    /// resetting its timestamps. Use [`RoomStore::create_or_replace`] to do that
    /// deliberately.
    pub async fn create(
        &mut self,
        name: String,
        ttl_days: u64,
        max_rooms: usize,
        master_secret: &[u8],
    ) -> Result<Room, Error> {
        self.create_inner(name, ttl_days, max_rooms, master_secret, false)
            .await
            .map(|(room, _)| room)
    }

    /// Create a room, replacing any existing room of the same name. A replaced
    /// room loses all of its seats and gets fresh created/expiry timestamps; its
    /// room token is unchanged (it is derived from the name). Returns the new
    /// room and whether an existing room was replaced. Evicting the replaced
    /// room's live members is the caller's job (the store holds no sessions).
    pub async fn create_or_replace(
        &mut self,
        name: String,
        ttl_days: u64,
        max_rooms: usize,
        master_secret: &[u8],
    ) -> Result<(Room, bool), Error> {
        self.create_inner(name, ttl_days, max_rooms, master_secret, true)
            .await
    }

    async fn create_inner(
        &mut self,
        name: String,
        ttl_days: u64,
        max_rooms: usize,
        master_secret: &[u8],
        overwrite: bool,
    ) -> Result<(Room, bool), Error> {
        if !is_valid_room_name(&name) {
            return Err(Error::InvalidRoomName(name));
        }

        let existing = self.get_by_name(&name).map(|r| r.token.clone());
        if existing.is_some() && !overwrite {
            return Err(Error::RoomExists(name));
        }

        // A replacement does not grow the store, so it is exempt from the cap.
        if existing.is_none() && self.rooms.len() >= max_rooms {
            return Err(Error::RoomLimitReached { max: max_rooms });
        }

        let now = now_secs()?;
        let expires_at_secs = room_expiry(now, ttl_days)?;

        let token = generate_room_token(master_secret, &name);

        let room = Room {
            name: name.clone(),
            token: token.clone(),
            created_at_secs: now,
            expires_at_secs,
            seats: HashMap::new(),
        };

        // Remove under the existing key too, in case it was keyed by a token
        // derived from a since-rotated master secret.
        let replaced = match existing {
            Some(old_token) => self.rooms.remove(&old_token),
            None => None,
        };
        self.rooms.insert(token, room.clone());
        self.save().await?;

        match &replaced {
            Some(old) => warn!(
                room = %name,
                seats_dropped = old.seats.len(),
                old_expires_at_secs = old.expires_at_secs,
                expires_in = room.expires_in(),
                "room replaced by explicit overwrite: all seats dropped, timestamps reset"
            ),
            None => info!(room = %name, expires_in = room.expires_in(), "room created"),
        }

        Ok((room, replaced.is_some()))
    }

    // ── Delete ────────────────────────────────────────────────────────────────

    pub async fn delete(&mut self, name: &str) -> Result<Room, Error> {
        let token = self
            .rooms
            .values()
            .find(|r| r.name == name)
            .map(|r| r.token.clone())
            .ok_or_else(|| Error::RoomNotFound(name.to_string()))?;

        let room = self
            .rooms
            .remove(&token)
            .ok_or_else(|| Error::RoomNotFound(name.to_string()))?;
        self.save().await?;

        info!(room = %name, "room deleted");
        Ok(room)
    }

    // ── Refresh ───────────────────────────────────────────────────────────────

    /// Extend a room to the expiry it would get if created now with `ttl_days`,
    /// and every live seat in it to the room's resulting expiry (the default for a
    /// new seat). Tokens, creation timestamps and connected members are untouched.
    ///
    /// Never shortens: a room or seat that already expires later keeps its expiry.
    /// An expired room is refused, and an expired seat skipped, even when the
    /// sweeper has yet to remove it — a lapsed credential must not come back to life.
    ///
    /// Returns the room's old and new expiry and the number of seats covered.
    pub async fn refresh_room(
        &mut self,
        name: &str,
        ttl_days: u64,
    ) -> Result<(Refreshed, usize), Error> {
        let room = self.room_mut_by_name(name)?;
        if room.is_expired() {
            return Err(Error::RoomExpired(name.to_string()));
        }

        let old_expires_at_secs = room.expires_at_secs;
        let expires_at_secs = room_expiry(now_secs()?, ttl_days)?.max(old_expires_at_secs);
        room.expires_at_secs = expires_at_secs;

        let mut seats_refreshed = 0usize;
        for seat in room.seats.values_mut().filter(|s| !s.is_expired()) {
            seat.expires_at_secs = seat.expires_at_secs.max(expires_at_secs);
            seats_refreshed += 1;
        }

        self.save().await?;
        info!(
            room = %name,
            old_expires_at_secs,
            expires_at_secs,
            seats_refreshed,
            "room token refreshed along with its seat tokens"
        );
        Ok((
            Refreshed {
                old_expires_at_secs,
                expires_at_secs,
            },
            seats_refreshed,
        ))
    }

    /// Extend one seat to its room's expiry — the default for a new seat. The room
    /// itself is not extended. Never shortens, and refuses an expired room or seat,
    /// as [`RoomStore::refresh_room`] does.
    pub async fn refresh_seat(
        &mut self,
        room_name: &str,
        member_name: &str,
    ) -> Result<Refreshed, Error> {
        let room = self.room_mut_by_name(room_name)?;
        if room.is_expired() {
            return Err(Error::RoomExpired(room_name.to_string()));
        }
        let room_expires_at_secs = room.expires_at_secs;
        let seat = room
            .seats
            .values_mut()
            .find(|s| s.member_name == member_name)
            .ok_or_else(|| Error::SeatNotFound(member_name.to_string()))?;
        if seat.is_expired() {
            return Err(Error::SeatExpired(member_name.to_string()));
        }

        let old_expires_at_secs = seat.expires_at_secs;
        let expires_at_secs = old_expires_at_secs.max(room_expires_at_secs);
        seat.expires_at_secs = expires_at_secs;

        self.save().await?;
        info!(
            room = %room_name,
            member = %member_name,
            old_expires_at_secs,
            expires_at_secs,
            "seat token refreshed"
        );
        Ok(Refreshed {
            old_expires_at_secs,
            expires_at_secs,
        })
    }

    // ── Seat management ───────────────────────────────────────────────────────

    /// Get a mutable reference to the room with the given name.
    fn room_mut_by_name(&mut self, name: &str) -> Result<&mut Room, Error> {
        let token = self
            .rooms
            .values()
            .find(|r| r.name == name)
            .map(|r| r.token.clone())
            .ok_or_else(|| Error::RoomNotFound(name.to_string()))?;
        self.rooms
            .get_mut(&token)
            .ok_or_else(|| Error::RoomNotFound(name.to_string()))
    }

    /// Create a seat token for `member_name` in `room_name`.
    /// `ttl_days = 0` defaults to the room's remaining lifetime.
    /// Returns `(seat_token, expires_at_secs)`.
    pub async fn create_seat(
        &mut self,
        room_name: &str,
        member_name: &str,
        ttl_days: u64,
        master_secret: &[u8],
    ) -> Result<(SeatToken, u64), Error> {
        // Validate the member name up front, before any room lookup.
        let member = MemberName::new(member_name)?;

        let (seat_token, expires_at_secs) = {
            let room = self.room_mut_by_name(room_name)?;

            if room.is_expired() {
                return Err(Error::RoomExpired(room_name.to_string()));
            }

            let now = now_secs()?;

            let expires_at_secs = if ttl_days == 0 {
                room.expires_at_secs
            } else {
                let max_remaining_days = room.expires_at_secs.saturating_sub(now).div_ceil(86400);
                if ttl_days > max_remaining_days {
                    return Err(Error::SeatTtlExceeded {
                        given_days: ttl_days,
                        max_days: max_remaining_days,
                    });
                }
                now.saturating_add(ttl_days * 86400)
                    .min(room.expires_at_secs)
            };

            let seat_token = generate_seat_token(master_secret, room_name, member_name);

            room.seats.insert(
                seat_token.clone(),
                MemberSeat {
                    member_name: member,
                    created_at_secs: now,
                    expires_at_secs,
                },
            );
            (seat_token, expires_at_secs)
        };

        self.save().await?;
        info!(room = %room_name, member = %member_name, "seat token created");
        Ok((seat_token, expires_at_secs))
    }

    /// Delete the seat token for `member_name` in `room_name`.
    pub async fn delete_seat(&mut self, room_name: &str, member_name: &str) -> Result<(), Error> {
        // Single lookup (M-R4-C11): find the seat key and remove it under one
        // mutable borrow rather than resolving the room twice.
        let room = self.room_mut_by_name(room_name)?;
        let key = room
            .seats
            .iter()
            .find(|(_, s)| s.member_name == member_name)
            .map(|(k, _)| k.clone())
            .ok_or_else(|| Error::SeatNotFound(member_name.to_string()))?;
        room.seats.remove(&key);

        self.save().await?;
        info!(room = %room_name, member = %member_name, "seat token deleted");
        Ok(())
    }

    /// List seats for a room, sorted by member_name.
    pub fn list_seats(&self, room_name: &str) -> Option<Vec<&MemberSeat>> {
        let room = self.get_by_name(room_name)?;
        let mut seats: Vec<&MemberSeat> = room.seats.values().collect();
        seats.sort_by(|a, b| a.member_name.cmp(&b.member_name));
        Some(seats)
    }

    /// Remove expired seat tokens from all rooms. Returns total seats removed.
    /// Saves to disk only if at least one seat was removed.
    pub async fn remove_expired_seats(&mut self) -> Result<usize, Error> {
        let now = now_secs()?;
        let mut total = 0usize;
        for room in self.rooms.values_mut() {
            let before = room.seats.len();
            room.seats.retain(|_, s| s.expires_at_secs > now);
            total += before - room.seats.len();
        }
        if total > 0 {
            self.save().await?;
            debug!(removed = total, "expired seat tokens swept");
        }
        Ok(total)
    }

    // ── TTL sweep ─────────────────────────────────────────────────────────────

    /// Remove all expired rooms. Returns the list of expired rooms for eviction.
    pub async fn remove_expired(&mut self) -> Result<Vec<Room>, Error> {
        let now = now_secs()?;
        let expired: Vec<RoomToken> = self
            .rooms
            .iter()
            .filter(|(_, r)| r.expires_at_secs <= now)
            .map(|(t, _)| t.clone())
            .collect();

        if expired.is_empty() {
            return Ok(vec![]);
        }

        let mut removed = Vec::with_capacity(expired.len());
        for token in &expired {
            if let Some(room) = self.rooms.remove(token) {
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
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| Error::Config("system clock is set before the Unix epoch".into()))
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
    use crate::test_support::TEST_MASTER_SECRET;
    use tempfile::TempDir;

    /// The `MemberName` newtype must not change the persisted seat YAML: the
    /// member name is still a bare scalar, and that bare scalar loads back.
    #[test]
    fn test_member_seat_yaml_keeps_member_name_a_bare_string() {
        let seat = MemberSeat {
            member_name: crate::test_support::mn("alice"),
            created_at_secs: 1,
            expires_at_secs: 2,
        };
        let yaml = serde_yml::to_string(&seat).unwrap();
        assert_eq!(
            yaml,
            "member_name: alice\ncreated_at_secs: 1\nexpires_at_secs: 2\n"
        );
        let back: MemberSeat = serde_yml::from_str(&yaml).unwrap();
        assert_eq!(back.member_name, "alice");
    }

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
            store
                .create("important".into(), 30, 50, TEST_MASTER_SECRET)
                .await
                .unwrap();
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
        store
            .create("myroom".into(), 30, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();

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
        store
            .create("myroom".into(), 30, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();

        assert!(store_path.exists(), "save must create missing parent dirs");
        let reloaded = RoomStore::load(store_path).unwrap();
        assert!(reloaded.get_by_name("myroom").is_some());
    }

    #[tokio::test]
    async fn test_round_trip_create_and_reload() {
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");

        let token = {
            let mut store = RoomStore::load(store_path.clone()).unwrap();
            store
                .create("testroom".into(), 30, 50, TEST_MASTER_SECRET)
                .await
                .unwrap()
                .token
        };

        let store2 = RoomStore::load(store_path).unwrap();
        let room = store2
            .verify_token(&token)
            .expect("room should persist after reload");
        assert_eq!(room.name, "testroom");
    }

    #[tokio::test]
    async fn test_room_limit_reached() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store
            .create("room1".into(), 30, 1, TEST_MASTER_SECRET)
            .await
            .unwrap();
        let err = store
            .create("room2".into(), 30, 1, TEST_MASTER_SECRET)
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::RoomLimitReached { .. }));
    }

    #[tokio::test]
    async fn test_create_refuses_existing_room_and_keeps_seats() {
        // A second create of a live room's name must not replace it: the token
        // is deterministic in the name, so a replace would empty its seats.
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        let mut store = RoomStore::load(store_path.clone()).unwrap();
        let first = store
            .create("myroom".into(), 30, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();
        let (seat_token, _) = store
            .create_seat("myroom", "alice", 0, TEST_MASTER_SECRET)
            .await
            .unwrap();

        let err = store
            .create("myroom".into(), 1, 50, TEST_MASTER_SECRET)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, crate::error::Error::RoomExists(n) if n == "myroom"),
            "expected RoomExists, got {err:?}"
        );

        let room = store.get_by_name("myroom").unwrap();
        assert_eq!(room.created_at_secs, first.created_at_secs);
        assert_eq!(room.expires_at_secs, first.expires_at_secs);
        assert!(
            store.seat_for_token(&seat_token).is_some(),
            "seat must survive"
        );

        let reloaded = RoomStore::load(store_path).unwrap();
        assert!(reloaded.seat_for_token(&seat_token).is_some());
        assert_eq!(
            reloaded.get_by_name("myroom").unwrap().expires_at_secs,
            first.expires_at_secs
        );
    }

    #[tokio::test]
    async fn test_create_or_replace_drops_seats_and_resets_expiry() {
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        let mut store = RoomStore::load(store_path.clone()).unwrap();
        let first = store
            .create("myroom".into(), 30, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();
        let (seat_token, _) = store
            .create_seat("myroom", "alice", 0, TEST_MASTER_SECRET)
            .await
            .unwrap();

        let (room, replaced) = store
            .create_or_replace("myroom".into(), 1, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();
        assert!(replaced);
        assert_eq!(room.token, first.token, "room token is name-derived");
        assert!(room.expires_at_secs < first.expires_at_secs);
        assert!(room.seats.is_empty());
        assert!(store.seat_for_token(&seat_token).is_none());
        assert_eq!(store.list().len(), 1);

        let reloaded = RoomStore::load(store_path).unwrap();
        assert!(reloaded.seat_for_token(&seat_token).is_none());
        assert_eq!(
            reloaded.get_by_name("myroom").unwrap().expires_at_secs,
            room.expires_at_secs
        );
    }

    #[tokio::test]
    async fn test_create_or_replace_new_room_reports_not_replaced() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let (_, replaced) = store
            .create_or_replace("fresh".into(), 30, 50, TEST_MASTER_SECRET)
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
        store
            .create("room1".into(), 30, 1, TEST_MASTER_SECRET)
            .await
            .unwrap();
        let (_, replaced) = store
            .create_or_replace("room1".into(), 30, 1, TEST_MASTER_SECRET)
            .await
            .unwrap();
        assert!(replaced);
        let err = store
            .create_or_replace("room2".into(), 30, 1, TEST_MASTER_SECRET)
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
        store
            .create("deleteme".into(), 30, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();
        store.delete("deleteme").await.unwrap();

        assert!(store.get_by_name("deleteme").is_none());

        let reloaded = RoomStore::load(store_path).unwrap();
        assert!(
            reloaded.get_by_name("deleteme").is_none(),
            "deletion must be persisted to disk"
        );
    }

    #[tokio::test]
    async fn test_seat_round_trip() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store
            .create("myroom".into(), 30, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();

        let (token, _expires) = store
            .create_seat("myroom", "alice", 0, TEST_MASTER_SECRET)
            .await
            .unwrap();

        let (room, seat) = store.seat_for_token(&token).expect("seat must be found");
        assert_eq!(room.name, "myroom");
        assert_eq!(seat.member_name, "alice");
    }

    #[tokio::test]
    async fn test_seat_token_is_deterministic() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store
            .create("myroom".into(), 30, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();

        let (t1, _) = store
            .create_seat("myroom", "alice", 0, TEST_MASTER_SECRET)
            .await
            .unwrap();

        // Delete and recreate — should produce the same token.
        store.delete_seat("myroom", "alice").await.unwrap();
        let (t2, _) = store
            .create_seat("myroom", "alice", 0, TEST_MASTER_SECRET)
            .await
            .unwrap();

        assert_eq!(t1, t2, "seat token must be deterministic for same inputs");
    }

    #[tokio::test]
    async fn test_seat_null_byte_separator() {
        // HMAC("foo\0bar") != HMAC("f\0oobar") — collision safety check.
        let t1 = generate_seat_token(TEST_MASTER_SECRET, "foo", "bar");
        let t2 = generate_seat_token(TEST_MASTER_SECRET, "f", "oobar");
        assert_ne!(
            t1, t2,
            "seat tokens must be collision-safe across room/member split"
        );
    }

    #[tokio::test]
    async fn test_delete_seat_removes_entry() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        store
            .create("myroom".into(), 30, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();
        let (token, _) = store
            .create_seat("myroom", "alice", 0, TEST_MASTER_SECRET)
            .await
            .unwrap();

        store.delete_seat("myroom", "alice").await.unwrap();

        assert!(
            store.seat_for_token(&token).is_none(),
            "seat must be gone after delete"
        );
    }

    // ── TDD 11.1–11.3: room name validation ──────────────────────────────────

    #[tokio::test]
    async fn test_room_name_rejects_space() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let result = store
            .create("my room".into(), 30, 50, TEST_MASTER_SECRET)
            .await;
        assert!(matches!(result, Err(Error::InvalidRoomName(_))));
    }

    #[tokio::test]
    async fn test_room_name_rejects_quote() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let result = store
            .create("my\"room".into(), 30, 50, TEST_MASTER_SECRET)
            .await;
        assert!(matches!(result, Err(Error::InvalidRoomName(_))));
    }

    #[tokio::test]
    async fn test_room_name_rejects_too_long() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let result = store
            .create("a".repeat(41), 30, 50, TEST_MASTER_SECRET)
            .await;
        assert!(matches!(result, Err(Error::InvalidRoomName(_))));
    }

    #[tokio::test]
    async fn test_room_name_rejects_empty() {
        let dir = TempDir::new().unwrap();
        let mut store = make_store(&dir);
        let result = store.create("".into(), 30, 50, TEST_MASTER_SECRET).await;
        assert!(matches!(result, Err(Error::InvalidRoomName(_))));
    }

    // ── SIGHUP room store reload (rubrics 8.15, 8.16) ─────────────────────────

    #[test]
    fn test_reload_missing_file_is_err() {
        // Rubric 8.16: a missing file must error, not silently produce an empty store.
        let dir = TempDir::new().unwrap();
        let err = RoomStore::reload(dir.path().join("rooms.yaml")).unwrap_err();
        assert!(matches!(err, Error::Io(_)));
    }

    #[test]
    fn test_reload_corrupt_file_is_err() {
        // Rubric 8.16: malformed YAML must error, not silently produce an empty store.
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        std::fs::write(&store_path, b"not: valid: yaml: {{{").unwrap();
        assert!(RoomStore::reload(store_path).is_err());
    }

    #[tokio::test]
    async fn test_reload_picks_up_hand_edited_expiry() {
        // Rubric 8.15: the operator's use case is extending a room's expires_at_secs on
        // disk and having a reload pick it up, without needing to recreate the room
        // (which would mint a token — the tokens are deterministic, but this path
        // shouldn't require it).
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        let mut store = RoomStore::load(store_path.clone()).unwrap();
        store
            .create("myroom".into(), 1, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();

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

        let reloaded = RoomStore::reload(store_path).unwrap();
        assert_eq!(
            reloaded.get_by_name("myroom").unwrap().expires_at_secs,
            9999999999
        );
    }

    /// A store holding "myroom" (`room_ttl` days) with a one-day seat for alice.
    async fn store_with_seat(dir: &TempDir, room_ttl: u64) -> RoomStore {
        let mut store = make_store(dir);
        store
            .create("myroom".into(), room_ttl, 50, TEST_MASTER_SECRET)
            .await
            .unwrap();
        store
            .create_seat("myroom", "alice", 1, TEST_MASTER_SECRET)
            .await
            .unwrap();
        store
    }

    fn seat_expiry(store: &RoomStore) -> u64 {
        store.list_seats("myroom").unwrap()[0].expires_at_secs
    }

    /// Force the expiry of alice's seat to a moment already past.
    fn expire_seat(store: &mut RoomStore) {
        let room = store.room_mut_by_name("myroom").unwrap();
        room.seats.values_mut().next().unwrap().expires_at_secs = 1;
    }

    // Rubric 10.28.
    #[tokio::test]
    async fn test_refresh_room_extends_room_and_seats_and_persists() {
        let dir = TempDir::new().unwrap();
        let mut store = store_with_seat(&dir, 2).await;
        let before = store.get_by_name("myroom").unwrap().clone();

        let earliest = now_secs().unwrap() + 30 * 86400;
        let (refreshed, seats) = store.refresh_room("myroom", 30).await.unwrap();

        assert_eq!(refreshed.old_expires_at_secs, before.expires_at_secs);
        assert!(refreshed.expires_at_secs >= earliest);
        assert_eq!(seats, 1);

        let reloaded = make_store(&dir);
        let after = reloaded.get_by_name("myroom").unwrap();
        assert_eq!(after.expires_at_secs, refreshed.expires_at_secs);
        assert_eq!(seat_expiry(&reloaded), refreshed.expires_at_secs);
        assert_eq!(after.token, before.token);
        assert_eq!(after.created_at_secs, before.created_at_secs);
        assert!(after.seats.keys().eq(before.seats.keys()));
    }

    // Rubric 10.29.
    #[tokio::test]
    async fn test_refresh_room_never_shortens_but_still_extends_seats() {
        let dir = TempDir::new().unwrap();
        let mut store = store_with_seat(&dir, 300).await;

        let (refreshed, _) = store.refresh_room("myroom", 30).await.unwrap();

        assert_eq!(refreshed.expires_at_secs, refreshed.old_expires_at_secs);
        assert_eq!(seat_expiry(&store), refreshed.expires_at_secs);
    }

    // Rubric 10.30.
    #[tokio::test]
    async fn test_refresh_room_does_not_revive_expired_seat() {
        let dir = TempDir::new().unwrap();
        let mut store = store_with_seat(&dir, 2).await;
        expire_seat(&mut store);

        let (_, seats) = store.refresh_room("myroom", 30).await.unwrap();

        assert_eq!(seats, 0);
        assert_eq!(seat_expiry(&store), 1);
    }

    // Rubric 10.30.
    #[tokio::test]
    async fn test_refresh_expired_room_is_refused() {
        let dir = TempDir::new().unwrap();
        let mut store = store_with_seat(&dir, 2).await;
        store.room_mut_by_name("myroom").unwrap().expires_at_secs = 1;

        assert!(matches!(
            store.refresh_room("myroom", 30).await,
            Err(Error::RoomExpired(_))
        ));
        assert!(matches!(
            store.refresh_seat("myroom", "alice").await,
            Err(Error::RoomExpired(_))
        ));
        assert_eq!(store.get_by_name("myroom").unwrap().expires_at_secs, 1);
    }

    // Rubric 12.8.
    #[tokio::test]
    async fn test_refresh_seat_extends_to_room_expiry_only() {
        let dir = TempDir::new().unwrap();
        let mut store = store_with_seat(&dir, 10).await;
        let room_expiry = store.get_by_name("myroom").unwrap().expires_at_secs;
        let old_seat_expiry = seat_expiry(&store);

        let refreshed = store.refresh_seat("myroom", "alice").await.unwrap();

        assert_eq!(refreshed.old_expires_at_secs, old_seat_expiry);
        assert_eq!(refreshed.expires_at_secs, room_expiry);
        let reloaded = make_store(&dir);
        assert_eq!(seat_expiry(&reloaded), room_expiry);
        assert_eq!(
            reloaded.get_by_name("myroom").unwrap().expires_at_secs,
            room_expiry,
            "refreshing a seat must not extend its room"
        );
    }

    // Rubric 10.30.
    #[tokio::test]
    async fn test_refresh_seat_refuses_missing_and_expired_seats() {
        let dir = TempDir::new().unwrap();
        let mut store = store_with_seat(&dir, 10).await;

        assert!(matches!(
            store.refresh_seat("myroom", "ghost").await,
            Err(Error::SeatNotFound(_))
        ));
        expire_seat(&mut store);
        assert!(matches!(
            store.refresh_seat("myroom", "alice").await,
            Err(Error::SeatExpired(_))
        ));
    }

    #[tokio::test]
    async fn test_seat_persists_after_reload() {
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        let token = {
            let mut store = RoomStore::load(store_path.clone()).unwrap();
            store
                .create("myroom".into(), 30, 50, TEST_MASTER_SECRET)
                .await
                .unwrap();
            let (token, _) = store
                .create_seat("myroom", "alice", 0, TEST_MASTER_SECRET)
                .await
                .unwrap();
            token
        };
        let store2 = RoomStore::load(store_path).unwrap();
        assert!(
            store2.seat_for_token(&token).is_some(),
            "seat must persist across reload"
        );
    }
}
