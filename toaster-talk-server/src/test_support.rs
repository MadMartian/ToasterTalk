//! Shared helpers for in-crate unit tests (`#[cfg(test)]` only).
//! Integration tests in `tests/` use the parallel helpers in `tests/common/mod.rs`.

use crate::{
    config::{Config, MasterSecret},
    error::Error,
    keyring::Keyring,
    rooms::RoomStore,
    state::{Admission, AuthMethod, SeatFlapPolicy, SessionToken, SharedAppState},
    tools::join::{handle_join, JoinRequest, JoinResult},
};
use std::{path::PathBuf, sync::Arc};
use toaster_talk_common::muffin::Payload;
use tokio::sync::RwLock;

/// Canonical test master secret used across all unit test modules.
/// Integration tests in `tests/` use `common::TEST_MASTER_SECRET`.
pub const TEST_MASTER_SECRET: &[u8] = b"test-secret-for-toaster-talk-unit-tests-ok!!";

/// A `Config` populated with safe defaults for unit tests. Single definition
/// (M-R4-C09) shared by the `send` and any other in-crate test module.
pub fn test_config() -> Config {
    Config {
        bind: "127.0.0.1".into(),
        port: 0,
        tls: None,
        log_level: "error".into(),
        store_path: PathBuf::from("/tmp/rooms.yaml"),
        max_rooms: 50,
        default_room_ttl_days: 30,
        max_room_ttl_days: 365,
        default_message_ttl_secs: 300,
        max_message_ttl_secs: 3600,
        sweep_interval_secs: 60,
        idle_threshold_secs: 300,
        member_idle_ttl_secs: 1800,
        seat_idle_ttl_secs: 0, // reaper disabled in unit tests unless a test opts in
        seat_flap_threshold: 3,
        seat_flap_window_secs: 30,
        seat_flap_hold_down_secs: 60,
        default_receive_timeout_secs: 30,
        max_await_reply_secs: 3600,
        max_receive_timeout_secs: 3600,
        max_inbox_messages: 100,
        max_receive_batch: 16,
        mgmt_socket: PathBuf::from("/tmp/mgmt.sock"),
        master_secret: MasterSecret::new(TEST_MASTER_SECRET),
    }
}

/// Build a [`MemberName`](crate::state::MemberName) from a known-valid test
/// literal. Panics on an invalid name — test fixtures only.
pub fn mn(name: &str) -> crate::state::MemberName {
    crate::state::MemberName::new(name).expect("test member name must be valid")
}

/// The keyring shared by every unit test in the process. Its file is gone once
/// loaded, so a test that rotates or restarts loads its own.
pub async fn keyring() -> Arc<Keyring> {
    static SHARED: tokio::sync::OnceCell<Arc<Keyring>> = tokio::sync::OnceCell::const_new();
    SHARED
        .get_or_init(|| async {
            let dir = tempfile::TempDir::new().unwrap();
            let secret = MasterSecret::new(TEST_MASTER_SECRET);
            let keyring = Keyring::load(dir.path().join("keyring.yaml"), secret).await;
            Arc::new(keyring.unwrap())
        })
        .await
        .clone()
}

/// A muffin for `room` that starts now and never expires.
pub async fn room_muffin(room: &str) -> String {
    muffin(room, None).await
}

/// As [`room_muffin`], for one seat.
pub async fn seat_muffin(room: &str, seat: &str) -> String {
    muffin(room, Some(seat)).await
}

async fn muffin(room: &str, seat: Option<&str>) -> String {
    let keyring = keyring().await;
    let payload = Payload {
        key_id: 0,
        baked_at_ms: keyring.next_bake_time().await.unwrap(),
        expires_at_ms: None,
        room: room.into(),
        seat: seat.map(Into::into),
        description: None,
    };
    keyring.sign(payload).unwrap().to_text()
}

/// Join with a muffin from the shared keyring, under the default flap policy.
pub async fn join_as(
    app: &SharedAppState,
    store: &Arc<RwLock<RoomStore>>,
    session_token: SessionToken,
    muffin: String,
    member_name: String,
) -> Result<JoinResult, Error> {
    let request = JoinRequest {
        session_token,
        muffin,
        member_name: Some(member_name),
        description: None,
    };
    let policy = SeatFlapPolicy::default();
    handle_join(app, store, &*keyring().await, policy, request).await
}

/// An [`Admission`] for state tests, in which no real muffin exists.
pub fn admission(auth: AuthMethod) -> Admission {
    Admission {
        auth,
        fingerprint: "0".repeat(64).parse().unwrap(),
        key_id: 1,
        expires_at_ms: None,
    }
}
