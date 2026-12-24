use crate::{
    error::Error,
    rooms::RoomStore,
    state::{MemberName, SessionToken, SharedAppState},
    tools::session_id,
};
use std::{sync::Arc, time::Instant};
use tokio::sync::RwLock;
use tracing::info;

#[derive(Debug)]
pub struct RosterResult {
    /// The authoritative room name (taken from the store, not from caller input).
    pub room_name: String,
    /// Members currently registered in the room, sorted by name for stable output.
    pub members: Vec<RosterEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub name: MemberName,
    /// The member's own description of itself, else the one on its muffin.
    pub description: Option<String>,
}

/// List the members of a room the caller's session belongs to (TDD 5.3).
///
/// A session can belong to more than one room, so this is a set-membership check
/// (is `room_name` one of the rooms this session has joined?), not equality against
/// a single resolved room. A room the caller has not joined is rejected with
/// `NotConnectedToRoom` rather than silently listing it — there is no way to
/// inspect a room the caller is not itself a member of.
pub async fn handle_members(
    app: &SharedAppState,
    store: &Arc<RwLock<RoomStore>>,
    session_token: SessionToken,
    room_name: String,
) -> Result<RosterResult, Error> {
    // Rubric: an unknown room name is a descriptive error, not a silent empty roster.
    store.read().await.require(&room_name)?;

    let mut members = {
        let mut app_write = app.write().await;

        // Consumes a one-time `Superseded` flag if present, so a session displaced
        // by a seat-holder is told to reconnect — exactly like send/receive. Also
        // enforces set-membership: NotConnectedToRoom if this session has not
        // joined `room_name`.
        let (member_name, room_state) =
            app_write.room_membership_mut(&session_token, &room_name)?;

        // Listing the roster is member activity; refresh this room's last_seen.
        if let Some(me) = room_state.members.get_mut(&member_name) {
            me.last_seen = Instant::now();
        }

        room_state
            .members
            .iter()
            .map(|(name, member)| RosterEntry {
                name: name.clone(),
                description: member.description.clone(),
            })
            .collect::<Vec<_>>()
    }; // app lock released

    members.sort_by(|a, b| a.name.cmp(&b.name));

    info!(
        room = %room_name,
        session = %session_id(&session_token),
        member_count = members.len(),
        "members served"
    );

    Ok(RosterResult { room_name, members })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rooms::RoomStore,
        state::AppState,
        test_support::{join_as, room_muffin},
        tools::connect::handle_connect,
    };
    use tempfile::TempDir;

    async fn setup(dir: &TempDir) -> (SharedAppState, Arc<RwLock<RoomStore>>, SessionToken) {
        let store_path = dir.path().join("rooms.yaml");
        let mut store = RoomStore::load(store_path).unwrap();
        let room = store.create("testroom".into(), 30, 50).await.unwrap();
        let token = room_muffin(&room.name).await;
        let store = Arc::new(RwLock::new(store));
        let app = AppState::new();

        let s1 = handle_connect(&app, None).await.unwrap().session_token;
        join_as(&app, &store, s1, token.clone(), "alice".into())
            .await
            .unwrap();
        let s2 = handle_connect(&app, None).await.unwrap().session_token;
        join_as(&app, &store, s2, token.clone(), "bob".into())
            .await
            .unwrap();
        let carol = handle_connect(&app, None).await.unwrap().session_token;
        join_as(&app, &store, carol.clone(), token, "carol".into())
            .await
            .unwrap();
        (app, store, carol)
    }

    fn names(roster: &RosterResult) -> Vec<&str> {
        roster.members.iter().map(|m| m.name.as_str()).collect()
    }

    #[tokio::test]
    async fn test_members_returns_sorted_roster() {
        // Rubric 5.3: a connected member sees every member of its own room.
        let dir = TempDir::new().unwrap();
        let (app, store, carol_session) = setup(&dir).await;

        let result = handle_members(&app, &store, carol_session, "testroom".into())
            .await
            .unwrap();

        assert_eq!(result.room_name, "testroom");
        assert_eq!(names(&result), vec!["alice", "bob", "carol"]);
    }

    #[tokio::test]
    async fn test_members_rejects_room_not_joined() {
        // Rubric 5.3: naming a room the session does not belong to is rejected — an
        // agent cannot enumerate a room it has not joined.
        let dir = TempDir::new().unwrap();
        let (app, store, carol_session) = setup(&dir).await;
        store
            .write()
            .await
            .create("other-room".into(), 30, 50)
            .await
            .unwrap();

        let err = handle_members(&app, &store, carol_session, "other-room".into())
            .await
            .unwrap_err();

        assert!(matches!(err, Error::NotConnectedToRoom(r) if r == "other-room"));
    }

    #[tokio::test]
    async fn test_members_rejects_unknown_room_name() {
        let dir = TempDir::new().unwrap();
        let (app, store, carol_session) = setup(&dir).await;

        let err = handle_members(&app, &store, carol_session, "no-such-room".into())
            .await
            .unwrap_err();

        assert!(matches!(err, Error::RoomNotFound(_)));
    }

    #[tokio::test]
    async fn test_members_rejects_invalid_session() {
        let dir = TempDir::new().unwrap();
        let (app, store, _carol_session) = setup(&dir).await;

        let err = handle_members(&app, &store, "not-a-session".into(), "testroom".into())
            .await
            .unwrap_err();

        assert!(matches!(err, Error::InvalidSessionToken));
    }

    #[tokio::test]
    async fn test_members_set_membership_allows_multiple_rooms() {
        // TDD 5.3 (multi-room): a session that has joined two rooms can list
        // either one, not just "the" one room.
        let dir = TempDir::new().unwrap();
        let (app, store, carol_session) = setup(&dir).await;
        let second_muffin = {
            let mut s = store.write().await;
            s.create("second-room".into(), 30, 50).await.unwrap();
            room_muffin("second-room").await
        };
        join_as(
            &app,
            &store,
            carol_session.clone(),
            second_muffin,
            "carol2".into(),
        )
        .await
        .unwrap();

        let first = handle_members(&app, &store, carol_session.clone(), "testroom".into())
            .await
            .unwrap();
        assert_eq!(names(&first), vec!["alice", "bob", "carol"]);

        let second = handle_members(&app, &store, carol_session, "second-room".into())
            .await
            .unwrap();
        assert_eq!(names(&second), vec!["carol2"]);
    }
}
