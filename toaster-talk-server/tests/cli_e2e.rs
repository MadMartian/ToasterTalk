//! End-to-end CLI tests: spawn `toaster-talk-cli` as a subprocess against a
//! live management socket and verify filesystem and server state.
//!
//! These tests require the CLI binary to be compiled. Run with:
//!   cargo test --workspace
//! or build first:
//!   cargo build --workspace && cargo test -p toaster-talk-server
//!
//! Each test names the TDD rubric it covers. Muffin rubrics are in `muffins.rs`.

mod common;

use toaster_talk_server::{state::AppState, tools::connect::handle_connect};
// Shared test helpers (M-R6-B1): make_store / create_room / spawn_mgmt live in
// tests/common so every integration test file uses one definition.
use common::{cli_bin, create_room, make_store, run_cli, spawn_mgmt};
use tempfile::TempDir;

// ── Helpers ───────────────────────────────────────────────────────────────────

// ── TDD Rubric 10.5 ───────────────────────────────────────────────────────────

/// Rubric 10.5: When a room is deleted via `toaster-talk-cli delrm`, the local muffin
/// file is left intact on disk.
#[tokio::test]
async fn test_delrm_leaves_muffin_file_intact() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);
    let muffin_dir = dir.path().join("muffins");
    spawn_mgmt(&socket_path, &store, &app).await;

    let out = run_cli(&socket_path, &muffin_dir, &["addrm", "keep-file"]).await;
    assert!(out.status.success());
    let out = run_cli(&socket_path, &muffin_dir, &["delrm", "keep-file"]).await;
    assert!(out.status.success(), "CLI delrm must exit 0");

    assert!(store.read().await.get_by_name("keep-file").is_none());
    assert!(
        muffin_dir.join("keep-file.mfn").exists(),
        "muffin file must NOT be removed by delrm (rubric 10.5)"
    );
}

// ── TDD Rubric 10.6 ───────────────────────────────────────────────────────────

/// Rubric 10.6: timestamps in CLI output must be human-readable, not raw Unix
/// integer strings.
#[tokio::test]
async fn test_lsrm_timestamps_are_human_readable() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);

    create_room(&store, "ts-test-room").await;

    spawn_mgmt(&socket_path, &store, &app).await;

    let output = tokio::process::Command::new(cli_bin())
        .args(["--socket", socket_path.to_str().unwrap(), "lsrm"])
        .output()
        .await
        .expect("failed to spawn toaster-talk-cli — run `cargo build --workspace` first");

    assert!(output.status.success(), "CLI lsrm must exit 0");

    let stdout = String::from_utf8_lossy(&output.stdout);

    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed
            .strip_prefix("Created:")
            .or_else(|| trimmed.strip_prefix("Expires:"))
        {
            let val = val.trim();
            assert!(
                !val.chars().all(|c| c.is_ascii_digit()),
                "timestamp must not be a raw Unix integer; got: {val:?}"
            );
            // Expect "YYYY-MM-DD HH:MM ±HHMM" — contains hyphens and a UTC offset.
            assert!(
                val.contains('-') && (val.contains('+') || val.ends_with(|c: char| c.is_ascii_digit())),
                "timestamp must look like a formatted local date (YYYY-MM-DD HH:MM ±HHMM); got: {val:?}"
            );
        }
    }
}

// ── TDD Rubric 10.8 ───────────────────────────────────────────────────────────

/// Rubric 10.8: kckm removes a named member and invalidates their session,
/// leaving the room and any other members intact.
#[tokio::test]
async fn test_kckm_removes_member() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);

    let muffin = create_room(&store, "kick-room").await;
    let alice_session = handle_connect(&app, None).await.unwrap().session_token;
    common::join_as(
        &app,
        &store,
        alice_session.clone(),
        muffin.clone(),
        "alice".into(),
    )
    .await
    .unwrap();
    let bob_session = handle_connect(&app, None).await.unwrap().session_token;
    common::join_as(
        &app,
        &store,
        bob_session.clone(),
        muffin.clone(),
        "bob".into(),
    )
    .await
    .unwrap();

    spawn_mgmt(&socket_path, &store, &app).await;

    let status = tokio::process::Command::new(cli_bin())
        .args([
            "--socket",
            socket_path.to_str().unwrap(),
            "kckm",
            "kick-room",
            "alice",
        ])
        .status()
        .await
        .expect("failed to spawn toaster-talk-cli — run `cargo build --workspace` first");

    assert!(status.success(), "CLI kckm must exit 0");

    let app_read = app.read().await;
    let room_state = app_read
        .rooms
        .get("kick-room")
        .expect("room must still exist after kckm");

    assert!(
        !room_state.members.contains_key("alice"),
        "alice must be removed from room after kckm"
    );
    assert!(
        room_state.members.contains_key("bob"),
        "bob must remain in room after kckm"
    );

    // M-R5-T02: the kick must invalidate alice's session, not just remove her
    // from the room — a stale session token must no longer resolve.
    assert!(
        !app_read.sessions.contains_key(&alice_session),
        "alice's session must be invalidated after kckm"
    );
    assert!(
        app_read.sessions.contains_key(&bob_session),
        "bob's session must remain valid after kckm"
    );
}

/// Rubric 10.8 (multi-member): a single `kckm` with several member names removes
/// every named member that is present and invalidates their sessions, while
/// leaving unnamed members and the room intact.
#[tokio::test]
async fn test_kckm_removes_multiple_members() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);

    let muffin = create_room(&store, "multi-kick-room").await;
    let alice_session = handle_connect(&app, None).await.unwrap().session_token;
    common::join_as(
        &app,
        &store,
        alice_session.clone(),
        muffin.clone(),
        "alice".into(),
    )
    .await
    .unwrap();
    let bob_session = handle_connect(&app, None).await.unwrap().session_token;
    common::join_as(
        &app,
        &store,
        bob_session.clone(),
        muffin.clone(),
        "bob".into(),
    )
    .await
    .unwrap();
    let carol_session = handle_connect(&app, None).await.unwrap().session_token;
    common::join_as(
        &app,
        &store,
        carol_session.clone(),
        muffin.clone(),
        "carol".into(),
    )
    .await
    .unwrap();

    spawn_mgmt(&socket_path, &store, &app).await;

    // Kick alice and bob in one command; "ghost" is not a member and must be
    // tolerated (reported as not-found) without failing the command.
    let status = tokio::process::Command::new(cli_bin())
        .args([
            "--socket",
            socket_path.to_str().unwrap(),
            "kckm",
            "multi-kick-room",
            "alice",
            "bob",
            "ghost",
        ])
        .status()
        .await
        .expect("failed to spawn toaster-talk-cli — run `cargo build --workspace` first");

    assert!(
        status.success(),
        "CLI kckm must exit 0 when at least one member is kicked"
    );

    let app_read = app.read().await;
    let room_state = app_read
        .rooms
        .get("multi-kick-room")
        .expect("room must still exist after multi-member kckm");

    assert!(
        !room_state.members.contains_key("alice"),
        "alice must be removed after multi-member kckm"
    );
    assert!(
        !room_state.members.contains_key("bob"),
        "bob must be removed after multi-member kckm"
    );
    assert!(
        room_state.members.contains_key("carol"),
        "carol (unnamed) must remain after multi-member kckm"
    );

    assert!(
        !app_read.sessions.contains_key(&alice_session),
        "alice's session must be invalidated"
    );
    assert!(
        !app_read.sessions.contains_key(&bob_session),
        "bob's session must be invalidated"
    );
    assert!(
        app_read.sessions.contains_key(&carol_session),
        "carol's session must remain valid"
    );
}

// ── TDD Rubric 10.9 ───────────────────────────────────────────────────────────

/// Rubric 10.9: kckall removes all members and invalidates their sessions,
/// but the room itself remains.
#[tokio::test]
async fn test_kckall_removes_all_members() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);

    let muffin = create_room(&store, "kick-all-room").await;
    let alice_session = handle_connect(&app, None).await.unwrap().session_token;
    common::join_as(
        &app,
        &store,
        alice_session.clone(),
        muffin.clone(),
        "alice".into(),
    )
    .await
    .unwrap();
    let bob_session = handle_connect(&app, None).await.unwrap().session_token;
    common::join_as(
        &app,
        &store,
        bob_session.clone(),
        muffin.clone(),
        "bob".into(),
    )
    .await
    .unwrap();

    spawn_mgmt(&socket_path, &store, &app).await;

    let status = tokio::process::Command::new(cli_bin())
        .args([
            "--socket",
            socket_path.to_str().unwrap(),
            "kckall",
            "kick-all-room",
        ])
        .status()
        .await
        .expect("failed to spawn toaster-talk-cli — run `cargo build --workspace` first");

    assert!(status.success(), "CLI kckall must exit 0");

    let app_read = app.read().await;
    let room_state = app_read
        .rooms
        .get("kick-all-room")
        .expect("room must still exist after kckall");

    assert!(
        room_state.members.is_empty(),
        "all members must be removed after kckall; remaining: {:?}",
        room_state.members.keys().collect::<Vec<_>>()
    );
    // M-R5-T02: every kicked member's session must be invalidated.
    assert!(
        !app_read.sessions.contains_key(&alice_session),
        "alice's session must be invalidated after kckall"
    );
    assert!(
        !app_read.sessions.contains_key(&bob_session),
        "bob's session must be invalidated after kckall"
    );
}

// ── Batch management commands (TDD 10.23–10.25) ───────────────────────────────

/// Rubric 10.23/10.24: addrm / addmb take several names in one command, create each,
/// and write one muffin file per item. A muffin baked later gets a file of its own.
#[tokio::test]
async fn test_addrm_addmb_batch_write_one_file_per_muffin() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);
    let muffin_dir = dir.path().join("muffins");
    spawn_mgmt(&socket_path, &store, &app).await;

    let out = run_cli(&socket_path, &muffin_dir, &["addrm", "r-one", "r-two"]).await;
    assert!(out.status.success(), "addrm batch must exit 0");
    for room in ["r-one", "r-two"] {
        assert!(store.read().await.get_by_name(room).is_some());
        assert!(muffin_dir.join(format!("{room}.mfn")).exists());
    }

    let add = ["addmb", "r-one", "alice", "bob"];
    let seats = muffin_dir.join("user").join("r-one");
    for file in ["alice.mfn", "alice.1.mfn"] {
        assert!(!seats.join(file).exists());
        assert!(run_cli(&socket_path, &muffin_dir, &add)
            .await
            .status
            .success());
        assert!(seats.join(file).exists());
    }
    assert!(seats.join("bob.mfn").exists() && seats.join("bob.1.mfn").exists());
}

/// Rubric 10.25: a partly failing batch applies the items that can succeed,
/// reports the rest, and exits non-zero.
#[tokio::test]
async fn test_addmb_delrm_kckall_batch_partial_failure() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);
    let muffin_dir = dir.path().join("muffins");
    create_room(&store, "b-one").await;
    create_room(&store, "b-two").await;
    spawn_mgmt(&socket_path, &store, &app).await;

    let args = ["addmb", "b-one", "alice", "not a name", "bob"];
    let out = run_cli(&socket_path, &muffin_dir, &args).await;
    assert!(
        !out.status.success(),
        "a failed item must make addmb exit non-zero"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a name"));
    let seats = muffin_dir.join("user").join("b-one");
    assert!(seats.join("alice.mfn").exists() && seats.join("bob.mfn").exists());

    let out = run_cli(&socket_path, &muffin_dir, &["kckall", "b-one", "b-two"]).await;
    assert!(
        out.status.success(),
        "kckall over existing rooms must exit 0"
    );

    let args = ["delrm", "b-one", "nope", "b-two"];
    let out = run_cli(&socket_path, &muffin_dir, &args).await;
    assert!(
        !out.status.success(),
        "unknown room must make delrm exit non-zero"
    );
    assert!(store.read().await.get_by_name("b-one").is_none());
    assert!(store.read().await.get_by_name("b-two").is_none());
}

/// `--file` names one file and is refused when several items are given.
#[tokio::test]
async fn test_file_flag_rejected_for_multiple_names() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);
    let muffin_dir = dir.path().join("muffins");
    spawn_mgmt(&socket_path, &store, &app).await;

    let out = run_cli(
        &socket_path,
        &muffin_dir,
        &["addrm", "x", "y", "--file", "z"],
    )
    .await;
    assert!(!out.status.success());
    assert!(store.read().await.get_by_name("x").is_none());
}

// ── addrm on an existing room ─────────────────────────────────────────────────

/// Rubric 10.26: without `--force` and with no terminal on stdin, `addrm` of an
/// existing room is refused with a non-zero exit and leaves the room's
/// timestamps exactly as they were.
#[tokio::test]
async fn test_addrm_existing_room_refused_without_force_non_tty() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);
    let muffin_dir = dir.path().join("muffins");
    spawn_mgmt(&socket_path, &store, &app).await;

    let out = run_cli(&socket_path, &muffin_dir, &["addrm", "keep-me"]).await;
    assert!(out.status.success());
    let before = store.read().await.get_by_name("keep-me").unwrap().clone();

    let out = run_cli(
        &socket_path,
        &muffin_dir,
        &["addrm", "keep-me", "--ttl", "1"],
    )
    .await;
    assert!(
        !out.status.success(),
        "addrm of an existing room without --force must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("keep-me") && stderr.contains("--force"),
        "refusal must name the room and the way to overwrite: {stderr}"
    );

    let after = store.read().await.get_by_name("keep-me").unwrap().clone();
    assert_eq!(after.created_at_secs, before.created_at_secs);
    assert_eq!(after.expires_at_secs, before.expires_at_secs);
}

/// Rubric 10.26/10.23: in a batch, an existing room is refused on its own while
/// the new names are still created, and a name repeated within the one command
/// is processed once (never created and then silently replaced by its repeat).
#[tokio::test]
async fn test_addrm_batch_existing_room_skipped_others_created() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);
    let muffin_dir = dir.path().join("muffins");
    spawn_mgmt(&socket_path, &store, &app).await;

    run_cli(&socket_path, &muffin_dir, &["addrm", "old"]).await;
    let before = store.read().await.get_by_name("old").unwrap().clone();

    let out = run_cli(
        &socket_path,
        &muffin_dir,
        &["addrm", "fresh", "old", "fresh"],
    )
    .await;
    assert!(
        !out.status.success(),
        "a refused existing room must make the batch exit non-zero"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.matches("Room created.").count(),
        1,
        "the repeated new name is created exactly once: {stdout}"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("'old' already exists"));
    assert!(store.read().await.get_by_name("fresh").is_some());
    let after = store.read().await.get_by_name("old").unwrap().clone();
    assert_eq!(after.expires_at_secs, before.expires_at_secs);
    assert!(!muffin_dir.join("fresh.1.mfn").exists());
}

/// Rubric 10.27: `addrm --force` on an existing room overwrites it — its expiry is
/// reset and its connected members are evicted, and its muffins continue to work.
#[tokio::test]
async fn test_addrm_force_overwrites_and_keeps_muffins_working() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);
    let muffin_dir = dir.path().join("muffins");
    spawn_mgmt(&socket_path, &store, &app).await;

    let muffin = create_room(&store, "redo").await;
    let before = store.read().await.get_by_name("redo").unwrap().clone();
    let bob = common::join(&app, &store, &muffin, "bob").await;

    let args = ["addrm", "-f", "redo", "--ttl", "1"];
    let out = run_cli(&socket_path, &muffin_dir, &args).await;
    assert!(out.status.success(), "addrm --force must exit 0");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Room overwritten: 1 member(s) evicted"),
        "{stdout}"
    );

    let after = store.read().await.get_by_name("redo").unwrap().clone();
    assert!(after.expires_at_secs < before.expires_at_secs);
    assert!(
        !app.read().await.sessions.contains_key(&bob),
        "a member of the overwritten room must be evicted"
    );
    common::join(&app, &store, &muffin, "bob").await;
    let baked = std::fs::read_to_string(muffin_dir.join("redo.mfn")).unwrap();
    common::join(&app, &store, &baked, "carol").await;
}

// ── Room refresh ──────────────────────────────────────────────────────────────

/// Rubrics 10.28 and M.10: `refrm` extends the room, leaving its muffins and connected
/// members alone; an unknown room in the batch fails only itself.
#[tokio::test]
async fn test_refrm_extends_room() {
    let dir = TempDir::new().unwrap();
    let store = make_store(&dir);
    let app = AppState::new();
    let socket_path = common::test_mgmt_addr(&dir);
    let muffin_dir = dir.path().join("muffins");
    spawn_mgmt(&socket_path, &store, &app).await;

    let out = run_cli(&socket_path, &muffin_dir, &["addrm", "--ttl", "2", "r"]).await;
    assert!(out.status.success());
    let before = store.read().await.get_by_name("r").unwrap().clone();
    let muffin = std::fs::read_to_string(muffin_dir.join("r.mfn")).unwrap();
    let session = common::join(&app, &store, &muffin, "carol").await;

    let out = run_cli(&socket_path, &muffin_dir, &["refrm", "r", "ghost"]).await;
    assert!(!out.status.success(), "the unknown room must fail the exit");
    assert!(String::from_utf8_lossy(&out.stderr).contains("ghost"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Room refreshed."), "got: {stdout}");
    assert!(stdout.contains("(was "), "got: {stdout}");

    let after = store.read().await.get_by_name("r").unwrap().clone();
    // The room had 2 days; the default is 30.
    assert!(after.expires_at_secs >= before.expires_at_secs + 27 * 86400);
    assert!(app.read().await.sessions.contains_key(&session));
    common::join(&app, &store, &muffin, "dave").await;
}
