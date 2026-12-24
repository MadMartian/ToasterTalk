use crate::{
    error::Error,
    keyring::{Keyring, VerifiedMuffin},
    rooms::{now_ms, RoomName, RoomStore},
    state::{
        Admission, AppState, AuthMethod, FlapOutcome, MemberName, MembershipCheck, QueuedMessage,
        SeatFlapPolicy, SessionToken, SharedAppState,
    },
    tools::session_id,
};
use std::{sync::Arc, time::Instant};
use toaster_talk_common::muffin::check_description;
use tokio::sync::RwLock;
use tracing::{debug, info, trace, warn};

/// What an agent presents to [`handle_join`].
pub struct JoinRequest {
    pub session_token: SessionToken,
    /// The text of a muffin file.
    pub muffin: String,
    /// Required with a room muffin. Optional with a seat muffin, where it must match.
    pub member_name: Option<String>,
    /// Shown to the room in place of any description the muffin carries.
    pub description: Option<String>,
}

#[derive(Debug)]
pub struct JoinResult {
    pub room_name: RoomName,
    pub member_name: MemberName,
    /// The muffin's own description: a suggested role, which does not bind the agent.
    pub description: Option<String>,
}

/// Attach a room membership to an existing session. The *only* path by which any
/// room membership is ever created (TDD 1b) — including an agent's very first room.
///
/// - Missing/unrecognized `session_token`: hard `InvalidSessionToken` — `join`
///   never silently mints a session (TDD 1b.2, 1b.6).
/// - The caller's own session already belongs to this room: rejected as redundant
///   with `AlreadyJoinedRoom`, not treated as a no-op (TDD 1b.7).
/// - The member name is held by a *different* session. With a room muffin that is
///   `MemberNameTaken` (TDD 1b.3). With a seat muffin the holder's membership in this
///   room, and only this room, is superseded (TDD 12.2), unless the seat is frozen for
///   contention (see [`supersede`]).
pub async fn handle_join(
    app: &SharedAppState,
    store: &Arc<RwLock<RoomStore>>,
    keyring: &Keyring,
    policy: SeatFlapPolicy,
    request: JoinRequest,
) -> Result<JoinResult, Error> {
    let description = request.description.filter(|d| !d.is_empty());
    if let Some(text) = &description {
        check_description(text)?;
    }
    let muffin = keyring.verify_text(&request.muffin)?;
    let member_name = member_name_for(&muffin, request.member_name)?;
    let admission = Admission::from(&*muffin);
    let session_token = request.session_token;

    // Lock order: RoomStore read guard FIRST, then the AppState write lock — the
    // same store → app nesting `LSRM` and the TTL sweep use; no path ever takes the
    // store while holding app state, so this cannot deadlock. The store guard is
    // deliberately held until the membership is registered: deleting a room, burning a
    // muffin and removing a key all need the store WRITE lock, so none can slip in
    // between "credential verified" and "membership registered" and leave a membership
    // that its eviction already missed (TDD 1b.8).
    let store_read = store.read().await;
    let room_name = admit(&store_read, keyring, &muffin)?.clone();
    debug!(room = %room_name, member = %member_name, muffin = %admission.fingerprint, "muffin admitted");

    let mut app_write = app.write().await;
    trace!(room = %room_name, member = %member_name, "join holding store read + app write locks");

    match app_write.check_room_membership(&session_token, &room_name) {
        MembershipCheck::Superseded => return Err(Error::Superseded),
        MembershipCheck::InvalidSession => return Err(Error::InvalidSessionToken),
        MembershipCheck::Member(_) => return Err(Error::AlreadyJoinedRoom(room_name.to_string())),
        MembershipCheck::NotMember => {}
    }

    let is_held = app_write
        .rooms
        .get(&room_name)
        .is_some_and(|rs| rs.members.contains_key(&member_name));
    let now = Instant::now();
    let carried = match (is_held, admission.auth) {
        (false, _) => Vec::new(),
        (true, AuthMethod::Room) => {
            warn!(room = %room_name, member = %member_name, "join rejected — member name already in use");
            return Err(Error::MemberNameTaken(member_name.into_string()));
        }
        (true, AuthMethod::Seat) => {
            supersede(
                &mut app_write,
                &room_name,
                &member_name,
                &session_token,
                now,
                policy,
            )
            .await?
        }
    };

    let suggested = muffin.payload().description.clone();
    app_write.register_room_membership(
        room_name.clone(),
        member_name.clone(),
        &session_token,
        now,
        admission,
        description.or_else(|| suggested.clone()),
    );
    let inbox = app_write.session_inbox(&session_token);
    drop(app_write);
    drop(store_read);

    if !carried.is_empty() {
        if let Some(inbox) = inbox {
            inbox.seed(carried).await;
        }
    }

    info!(
        room = %room_name,
        member = %member_name,
        session = %session_id(&session_token),
        auth = ?admission.auth,
        muffin = %admission.fingerprint,
        "member joined room"
    );

    Ok(JoinResult {
        room_name,
        member_name,
        description: suggested,
    })
}

/// The name to join under: the seat's own, or for a room muffin the one asked for.
fn member_name_for(
    muffin: &VerifiedMuffin,
    requested: Option<String>,
) -> Result<MemberName, Error> {
    match (&muffin.payload().seat, requested) {
        (Some(seat), Some(requested)) if *seat != requested => {
            warn!(seat = %seat, "join rejected — seat muffin presented under another name");
            Err(Error::SeatNameMismatch { seat: seat.clone() })
        }
        (Some(seat), _) => MemberName::new(seat.as_str()),
        (None, Some(requested)) => MemberName::new(requested),
        (None, None) => Err(Error::MemberNameRequired),
    }
}

/// The room the muffin opens now. The caller holds the store until it has registered
/// the membership.
fn admit<'a>(
    store: &'a RoomStore,
    keyring: &Keyring,
    muffin: &VerifiedMuffin,
) -> Result<&'a RoomName, Error> {
    // The muffin was verified before the store was locked; its key may have gone since.
    let admitted = if keyring.still_accepts(muffin) {
        now_ms().and_then(|now| store.admit(muffin, now))
    } else {
        Err(Error::MuffinNotAuthentic)
    };
    admitted
        .map(|room| &room.name)
        .inspect_err(|e| warn!(muffin = %muffin.fingerprint(), reason = %e, "join rejected"))
}

/// Evict a seat's current holder from this room only, returning its still-valid,
/// room-tagged queued messages for the new holder's inbox (ANTI-PATTERNS #11).
///
/// Every supersession is counted per seat (TDD 12.6, 12.7); once the seat has been
/// superseded more than `policy.threshold` times within `policy.window`, it is frozen
/// for `policy.hold_down`: a join that would supersede the holder is refused with
/// `SeatContention` and the holder keeps its membership, so two agents sharing one
/// seat muffin settle on one winner instead of evicting each other forever. A frozen
/// seat with no current holder can still be claimed — the freeze only blocks
/// supersession.
async fn supersede(
    app: &mut AppState,
    room: &RoomName,
    member: &MemberName,
    session_token: &SessionToken,
    now: Instant,
    policy: SeatFlapPolicy,
) -> Result<Vec<QueuedMessage>, Error> {
    if let Some(remaining) = app.seat_freeze_remaining(room, member, now) {
        // Round up: a freeze with 0.4 s left must not tell the caller "0s".
        let retry_after_secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
        warn!(
            room = %room,
            member = %member,
            session = %session_id(session_token),
            retry_after_secs,
            "seat join rejected — seat frozen for credential contention; current holder kept"
        );
        return Err(Error::SeatContention {
            room: room.to_string(),
            member: member.to_string(),
            retry_after_secs,
        });
    }

    let carried = app.evict_member_superseded(room, member).await;
    info!(
        room = %room,
        member = %member,
        session = %session_id(session_token),
        carried = carried.len(),
        "prior room membership superseded by seat-holder join"
    );
    if let FlapOutcome::Frozen { count, hold_down } =
        app.record_seat_supersede(room, member, now, policy)
    {
        // The joiner that tripped the threshold becomes the frozen holder.
        info!(
            room = %room,
            member = %member,
            session = %session_id(session_token),
            supersedes_in_window = count,
            hold_down_secs = hold_down.as_secs(),
            "seat frozen with this join's session as the holder"
        );
    }
    Ok(carried)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{keyring, mn};
    use crate::{
        rooms::RoomStore,
        state::AppState,
        test_support::{join_as, room_muffin, seat_muffin},
        tools::connect::handle_connect,
    };
    use tempfile::TempDir;
    use toaster_talk_common::muffin::Payload;

    async fn make_store_with_room(dir: &TempDir) -> (Arc<RwLock<RoomStore>>, String) {
        let store_path = dir.path().join("rooms.yaml");
        let mut store = RoomStore::load(store_path).unwrap();
        let room = store.create("testroom".into(), 30, 50).await.unwrap();
        (Arc::new(RwLock::new(store)), room_muffin(&room.name).await)
    }

    #[tokio::test]
    async fn test_join_room_muffin_happy_path() {
        // Rubric 1b.1/1b.5: a valid session can join a room with a free name.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_room(&dir).await;
        let app = AppState::new();
        let session = handle_connect(&app, None).await.unwrap().session_token;

        let result = join_as(&app, &store, session.clone(), muffin, "alice".into())
            .await
            .unwrap();
        assert_eq!(result.room_name, "testroom");
        assert!(app
            .read()
            .await
            .session_memberships(&session)
            .unwrap()
            .iter()
            .any(|(_, mn)| mn == "alice"));
    }

    #[tokio::test]
    async fn test_join_requires_valid_session_token() {
        // Rubric 1b.2/1b.6: join never silently mints a session — a missing or
        // invalid session_token is a hard InvalidSessionToken.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_room(&dir).await;
        let app = AppState::new();

        let result = join_as(&app, &store, "bogus-session".into(), muffin, "alice".into()).await;
        assert!(matches!(result.unwrap_err(), Error::InvalidSessionToken));
    }

    #[tokio::test]
    async fn test_join_room_muffin_name_taken_by_different_session() {
        // Rubric 1b.3: a second session cannot join under a name already active.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_room(&dir).await;
        let app = AppState::new();

        let s1 = handle_connect(&app, None).await.unwrap().session_token;
        join_as(&app, &store, s1, muffin.clone(), "alice".into())
            .await
            .unwrap();

        let s2 = handle_connect(&app, None).await.unwrap().session_token;
        let result = join_as(&app, &store, s2, muffin, "alice".into()).await;
        assert!(matches!(result.unwrap_err(), Error::MemberNameTaken(_)));
    }

    #[tokio::test]
    async fn test_join_invalid_muffin_rejected() {
        // Rubric 1b.4: text that is no muffin is rejected.
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("rooms.yaml");
        let store = Arc::new(RwLock::new(RoomStore::load(store_path).unwrap()));
        let app = AppState::new();
        let session = handle_connect(&app, None).await.unwrap().session_token;

        let result = join_as(&app, &store, session, "bad-token".into(), "alice".into()).await;
        assert!(matches!(result.unwrap_err(), Error::MuffinNotAuthentic));
    }

    #[tokio::test]
    async fn test_join_rejects_rejoining_own_room() {
        // Rubric 1b.7: rejoining a room the caller's own session already belongs
        // to is a descriptive error, not a silent no-op.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_room(&dir).await;
        let app = AppState::new();
        let session = handle_connect(&app, None).await.unwrap().session_token;

        join_as(
            &app,
            &store,
            session.clone(),
            muffin.clone(),
            "alice".into(),
        )
        .await
        .unwrap();

        let result = join_as(&app, &store, session, muffin, "alice-again".into()).await;
        assert!(matches!(result.unwrap_err(), Error::AlreadyJoinedRoom(_)));
    }

    #[tokio::test]
    async fn test_join_different_session_can_join_second_room() {
        // Rubric 1b.6: a different (invalid) session token is rejected even when
        // another session has already joined a room.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_room(&dir).await;
        let app = AppState::new();
        let session = handle_connect(&app, None).await.unwrap().session_token;
        join_as(&app, &store, session, muffin.clone(), "alice".into())
            .await
            .unwrap();

        let result = join_as(
            &app,
            &store,
            "not-a-real-session".into(),
            muffin,
            "bob".into(),
        )
        .await;
        assert!(matches!(result.unwrap_err(), Error::InvalidSessionToken));
    }

    // ── Seat muffins ────────────────────────────────────────────────────────

    async fn make_store_with_seat(dir: &TempDir) -> (Arc<RwLock<RoomStore>>, String) {
        let store_path = dir.path().join("rooms.yaml");
        let mut store = RoomStore::load(store_path).unwrap();
        store.create("testroom".into(), 30, 50).await.unwrap();
        let muffin = seat_muffin("testroom", "alice").await;
        (Arc::new(RwLock::new(store)), muffin)
    }

    #[tokio::test]
    async fn test_join_seat_happy_path() {
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_seat(&dir).await;
        let app = AppState::new();
        let session = handle_connect(&app, None).await.unwrap().session_token;

        let result = join_as(&app, &store, session, muffin, "alice".into())
            .await
            .unwrap();
        assert_eq!(result.room_name, "testroom");
    }

    #[tokio::test]
    async fn test_join_seat_evicts_prior_holder_only_in_that_room() {
        // Rubric 12.2 + 10.21: a seat collision evicts the existing
        // holder's membership in this room only — a second, unrelated room
        // membership under the same victim session is left untouched.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_seat(&dir).await;
        // A second, independent room the victim also belongs to.
        let other_muffin = {
            let mut s = store.write().await;
            s.create("other-room".into(), 30, 50).await.unwrap();
            room_muffin("other-room").await
        };

        let app = AppState::new();
        let victim_session = handle_connect(&app, None).await.unwrap().session_token;
        join_as(
            &app,
            &store,
            victim_session.clone(),
            muffin.clone(),
            "alice".into(),
        )
        .await
        .unwrap();
        join_as(
            &app,
            &store,
            victim_session.clone(),
            other_muffin.clone(),
            "alice-elsewhere".into(),
        )
        .await
        .unwrap();

        let new_session = handle_connect(&app, None).await.unwrap().session_token;
        join_as(&app, &store, new_session.clone(), muffin, "alice".into())
            .await
            .unwrap();

        let state = app.read().await;
        // Victim's session survives (still has the other room) — not torn down,
        // and not marked Superseded (that flag is reserved for whole-session
        // teardown; see TDD 10.21).
        assert!(
            state.session_exists(&victim_session),
            "victim session must survive via its other room membership"
        );
        assert!(!state.superseded_sessions.contains(&victim_session));
        assert!(state
            .session_memberships(&victim_session)
            .unwrap()
            .iter()
            .any(|(_, mn)| mn == "alice-elsewhere"));
    }

    #[tokio::test]
    async fn test_join_seat_wrong_member_name_rejected() {
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_seat(&dir).await;
        let app = AppState::new();
        let session = handle_connect(&app, None).await.unwrap().session_token;

        let result = join_as(&app, &store, session, muffin, "bob".into()).await;
        assert!(matches!(
            result.unwrap_err(),
            Error::SeatNameMismatch { .. }
        ));
    }

    #[tokio::test]
    async fn test_join_seat_rejects_rejoining_own_room() {
        // Rubric 1b.7 applies identically with a seat muffin.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_seat(&dir).await;
        let app = AppState::new();
        let session = handle_connect(&app, None).await.unwrap().session_token;
        join_as(
            &app,
            &store,
            session.clone(),
            muffin.clone(),
            "alice".into(),
        )
        .await
        .unwrap();

        let result = join_as(&app, &store, session, muffin, "alice".into()).await;
        assert!(matches!(result.unwrap_err(), Error::AlreadyJoinedRoom(_)));
    }

    // ── Seat-contention flap detection (TDD 12.6, 12.7) ───────────────────────

    /// Join the seat from a brand-new session (each thrashing agent reconnects
    /// with a fresh session after being superseded out of its last room).
    async fn seat_join_fresh(
        app: &SharedAppState,
        store: &Arc<RwLock<RoomStore>>,
        policy: SeatFlapPolicy,
        muffin: &str,
    ) -> (SessionToken, Result<JoinResult, Error>) {
        let session = handle_connect(app, None).await.unwrap().session_token;
        let request = JoinRequest {
            session_token: session.clone(),
            muffin: muffin.to_string(),
            member_name: None,
            description: None,
        };
        let result = handle_join(app, store, &*keyring().await, policy, request).await;
        (session, result)
    }

    fn holder_of(app: &AppState, room: &str) -> Option<SessionToken> {
        app.rooms
            .get(room)
            .and_then(|rs| rs.members.get("alice"))
            .map(|m| m.session_token.clone())
    }

    fn policy(threshold: u32, window_ms: u64, hold_down_ms: u64) -> SeatFlapPolicy {
        SeatFlapPolicy {
            threshold,
            window: std::time::Duration::from_millis(window_ms),
            hold_down: std::time::Duration::from_millis(hold_down_ms),
        }
    }

    #[tokio::test]
    async fn test_seat_thrash_freezes_seat_and_keeps_holder() {
        // Rubric 12.6: more than `threshold` supersessions inside the window
        // freezes the seat; the next superseding join is rejected with
        // SeatContention and the current holder keeps its membership.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_seat(&dir).await;
        let app = AppState::new();
        let p = policy(3, 60_000, 60_000);

        // Initial claim (no supersede) + 4 supersessions: the 4th trips 4 > 3.
        let mut last_holder = SessionToken::from(String::new());
        for _ in 0..5 {
            let (session, result) = seat_join_fresh(&app, &store, p, &muffin).await;
            result.expect("joins up to and including the tripping one succeed");
            last_holder = session;
        }
        assert_eq!(
            holder_of(&*app.read().await, "testroom"),
            Some(last_holder.clone())
        );

        let (_, result) = seat_join_fresh(&app, &store, p, &muffin).await;
        match result.unwrap_err() {
            Error::SeatContention {
                room,
                member,
                retry_after_secs,
            } => {
                assert_eq!(room, "testroom");
                assert_eq!(member, "alice");
                assert!((1..=60).contains(&retry_after_secs));
            }
            other => panic!("expected SeatContention, got {other:?}"),
        }
        // The livelock is broken with one winner: the holder was not evicted.
        assert_eq!(holder_of(&*app.read().await, "testroom"), Some(last_holder));
    }

    #[tokio::test]
    async fn test_seat_freeze_lapses_after_hold_down() {
        // Rubric 12.7: once the hold-down lapses, a superseding join is accepted
        // again and counting restarts from zero.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_seat(&dir).await;
        let app = AppState::new();
        let p = policy(1, 60_000, 50);

        for _ in 0..3 {
            seat_join_fresh(&app, &store, p, &muffin).await.1.unwrap();
        }
        let (_, frozen) = seat_join_fresh(&app, &store, p, &muffin).await;
        assert!(matches!(frozen.unwrap_err(), Error::SeatContention { .. }));

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let (session, result) = seat_join_fresh(&app, &store, p, &muffin).await;
        result.expect("freeze lapsed — superseding join must be accepted");
        assert_eq!(holder_of(&*app.read().await, "testroom"), Some(session));
    }

    #[tokio::test]
    async fn test_seat_flap_detection_disabled_by_zero_threshold() {
        // Rubric 12.6 (opt-out): threshold 0 never freezes.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_seat(&dir).await;
        let app = AppState::new();
        let p = policy(0, 60_000, 60_000);
        for _ in 0..10 {
            seat_join_fresh(&app, &store, p, &muffin).await.1.unwrap();
        }
        assert!(app
            .read()
            .await
            .seat_flaps
            .values()
            .all(|f| f.frozen_until.is_none()));
    }

    #[tokio::test]
    async fn test_frozen_seat_without_holder_can_be_claimed() {
        // Rubric 12.6: the freeze only blocks supersession — if the holder has
        // left, the seat can be claimed without displacing anyone.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_seat(&dir).await;
        let app = AppState::new();
        let p = policy(1, 60_000, 60_000);
        for _ in 0..3 {
            seat_join_fresh(&app, &store, p, &muffin).await.1.unwrap();
        }
        assert!(
            app.write()
                .await
                .evict_member("testroom", &mn("alice"), "test: holder left")
                .await
        );
        seat_join_fresh(&app, &store, p, &muffin)
            .await
            .1
            .expect("an unheld frozen seat must still be claimable");
    }

    #[tokio::test]
    async fn test_operator_clear_unfreezes_seat() {
        // Rubric 12.7: the operator clear (KCKM path) drops the freeze.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_seat(&dir).await;
        let app = AppState::new();
        let p = policy(1, 60_000, 60_000);
        for _ in 0..3 {
            seat_join_fresh(&app, &store, p, &muffin).await.1.unwrap();
        }
        assert!(app
            .write()
            .await
            .clear_seat_flap("testroom", &mn("alice"), Instant::now()));
        seat_join_fresh(&app, &store, p, &muffin)
            .await
            .1
            .expect("cleared seat must accept a superseding join");
    }

    #[tokio::test]
    async fn test_prune_drops_stale_flap_history_only() {
        // Every piece of server data has a TTL: the sweep prunes a history that is
        // neither frozen nor inside its window, and keeps a frozen one.
        let app = AppState::new();
        let mut a = app.write().await;
        let now = Instant::now();
        a.record_seat_supersede("rt", &mn("stale"), now, policy(5, 10, 10));
        a.record_seat_supersede("rt", &mn("frozen"), now, policy(0, 10, 10));
        a.record_seat_supersede("rt", &mn("frozen"), now, policy(1, 10, 60_000));
        let later = now + std::time::Duration::from_millis(100);
        assert_eq!(a.prune_seat_flaps(later), 1);
        assert!(a
            .seat_flaps
            .contains_key(&(RoomName::from("rt"), mn("frozen"))));
    }

    // ── Join vs. concurrent delete ────────────────────────────────────────────

    /// Spawn `join_fut`, let it run until it is parked on the AppState write lock
    /// (held by the caller), then report whether a deletion's first step — taking
    /// the RoomStore write lock — is excluded while the join is mid-flight.
    async fn store_write_excluded_during_join(store: &Arc<RwLock<RoomStore>>) -> bool {
        // Current-thread runtime: each yield lets the spawned join run until it
        // blocks; it needs no more than one, the bound is just a safety margin.
        for _ in 0..100 {
            tokio::task::yield_now().await;
            if store.try_write().is_err() {
                return true;
            }
        }
        false
    }

    #[tokio::test]
    async fn test_muffin_join_excludes_concurrent_room_delete() {
        // Rubric 1b.8: a room deletion can no longer slip in between join's
        // credential check and its membership registration. With the AppState
        // write lock held by the test, the join is parked exactly in that window;
        // the deletion's store write must be excluded until the join finishes, so
        // the deletion then evicts the new membership instead of leaving it
        // attached to a room that no longer exists.
        let dir = TempDir::new().unwrap();
        let (store, muffin) = make_store_with_room(&dir).await;
        let app = AppState::new();
        let session = handle_connect(&app, None).await.unwrap().session_token;

        let app_guard = app.write().await;
        let join = tokio::spawn({
            let (app, store, session, muffin) =
                (app.clone(), store.clone(), session.clone(), muffin.clone());
            async move { join_as(&app, &store, session, muffin, "alice".into()).await }
        });
        assert!(
            store_write_excluded_during_join(&store).await,
            "a room delete must not be able to take the store write lock while a join \
             that has verified the muffin is still registering"
        );
        drop(app_guard);
        join.await.unwrap().unwrap();

        // The deletion now runs exactly as DELRM does: store first, then evict.
        store.write().await.delete("testroom").await.unwrap();
        app.write()
            .await
            .evict_room("testroom", "room deleted")
            .await;
        let a = app.read().await;
        assert!(!a.rooms.contains_key("testroom"));
        assert!(
            !a.session_exists(&session),
            "no membership may survive the delete"
        );
    }

    // ── Names and descriptions ────────────────────────────────────────────────

    /// Join `testroom` with a fresh session. Returns the result and the description
    /// the room then shows for alice.
    async fn join_described(
        muffin_description: Option<&str>,
        seat: Option<&str>,
        member_name: Option<&str>,
        description: Option<&str>,
    ) -> (Result<JoinResult, Error>, Option<String>) {
        let dir = TempDir::new().unwrap();
        let (store, _) = make_store_with_room(&dir).await;
        let app = AppState::new();
        let keyring = keyring().await;
        let muffin = keyring
            .sign(Payload {
                key_id: 0,
                baked_at_ms: 1,
                expires_at_ms: None,
                room: "testroom".into(),
                seat: seat.map(Into::into),
                description: muffin_description.map(Into::into),
            })
            .unwrap();
        let request = JoinRequest {
            session_token: handle_connect(&app, None).await.unwrap().session_token,
            muffin: muffin.to_text(),
            member_name: member_name.map(Into::into),
            description: description.map(Into::into),
        };
        let result = handle_join(&app, &store, &keyring, SeatFlapPolicy::default(), request).await;
        let app = app.read().await;
        let shown = app
            .rooms
            .get("testroom")
            .and_then(|room| room.members.get("alice")?.description.clone());
        (result, shown)
    }

    // Rubrics M.2 and M.3.
    #[tokio::test]
    async fn seat_muffin_supplies_the_name_and_refuses_another() {
        let (result, _) = join_described(None, Some("alice"), None, None).await;
        assert_eq!(result.unwrap().member_name, "alice");
        let (result, _) = join_described(None, Some("alice"), Some("bob"), None).await;
        assert!(matches!(result, Err(Error::SeatNameMismatch { seat }) if seat == "alice"));
    }

    // Rubric M.1.
    #[tokio::test]
    async fn room_muffin_needs_a_name() {
        let (result, _) = join_described(None, None, None, None).await;
        assert!(matches!(result, Err(Error::MemberNameRequired)));
    }

    // Rubric M.28.
    #[tokio::test]
    async fn own_description_is_shown_in_place_of_the_muffins() {
        let muffins = Some("Reviewer");
        let (result, shown) = join_described(muffins, Some("alice"), None, None).await;
        assert_eq!(result.unwrap().description.as_deref(), muffins);
        assert_eq!(shown.as_deref(), muffins);

        let own = Some("Tester");
        let (result, shown) = join_described(muffins, Some("alice"), None, own).await;
        assert_eq!(result.unwrap().description.as_deref(), muffins);
        assert_eq!(shown.as_deref(), own);

        let (_, shown) = join_described(None, None, Some("alice"), own).await;
        assert_eq!(shown.as_deref(), own);
        let (_, shown) = join_described(muffins, Some("alice"), None, Some("")).await;
        assert_eq!(shown.as_deref(), muffins, "empty means none given");
    }

    #[tokio::test]
    async fn own_description_follows_the_muffin_rules() {
        for bad in ["a\"b", "a\nb", &"a".repeat(256)] {
            let (result, _) = join_described(None, Some("alice"), None, Some(bad)).await;
            assert!(matches!(result, Err(Error::InvalidDescription(_))));
        }
    }

    // Rubric M.13, for a join whose muffin was verified before the key went.
    #[tokio::test]
    async fn join_under_way_is_refused_once_its_key_is_removed() {
        let dir = TempDir::new().unwrap();
        let (store, _) = make_store_with_room(&dir).await;
        let secret = crate::config::MasterSecret::new(crate::test_support::TEST_MASTER_SECRET);
        let keyring = Keyring::load(dir.path().join("keyring.yaml"), secret)
            .await
            .unwrap();
        let payload = Payload {
            key_id: 0,
            baked_at_ms: 1,
            expires_at_ms: None,
            room: "testroom".into(),
            seat: None,
            description: None,
        };
        let verified = keyring.verify(keyring.sign(payload).unwrap()).unwrap();
        let store = store.read().await;
        assert!(admit(&store, &keyring, &verified).is_ok());
        keyring.add().await.unwrap();
        assert!(admit(&store, &keyring, &verified).is_ok());
        keyring.remove(1).await.unwrap();
        assert!(matches!(
            admit(&store, &keyring, &verified),
            Err(Error::MuffinNotAuthentic)
        ));
    }
}
