//! Muffins end to end: the CLI as a subprocess against a live management socket.
//! Test names carry the rubric they cover.

mod common;

use common::{make_store, run_cli};
use rmcp::{handler::server::tool::Parameters, model::CallToolResult};
use std::{
    path::{Path, PathBuf},
    process::Output,
    sync::Arc,
};
use tempfile::TempDir;
use toaster_talk_common::muffin::{Muffin, Payload};
use toaster_talk_server::{
    error::Error,
    keyring::Keyring,
    rooms::{now_ms, RoomStore},
    server::{JoinParams, MembersParams, ToasterServer},
    state::{AppState, MemberName, MemberState, SeatFlapPolicy, SessionToken, SharedAppState},
    tools::{
        connect::handle_connect,
        join::{handle_join, JoinRequest},
    },
    ttl::do_sweep,
};
use tokio::sync::RwLock;

/// A server's state and management socket, with the CLI pointed at it.
struct Bakery {
    dir: TempDir,
    store: Arc<RwLock<RoomStore>>,
    app: SharedAppState,
    keyring: Arc<Keyring>,
    socket: PathBuf,
}

impl Bakery {
    async fn open() -> Self {
        let dir = TempDir::new().unwrap();
        let store = make_store(&dir);
        let app = AppState::new();
        let keyring = common::make_keyring(&dir).await;
        let socket = common::test_mgmt_addr(&dir);
        common::spawn_mgmt_with_keyring(&socket, &store, &app, keyring.clone()).await;
        Self {
            dir,
            store,
            app,
            keyring,
            socket,
        }
    }

    async fn cli(&self, args: &[&str]) -> Output {
        run_cli(&self.socket, &self.dir.path().join("muffins"), args).await
    }

    /// Run a command that must succeed, and return what it printed.
    async fn ok(&self, args: &[&str]) -> String {
        let out = self.cli(args).await;
        assert!(out.status.success(), "{args:?} failed: {}", stderr(&out));
        stdout(&out)
    }

    /// Run a command that must fail, and return its error text.
    async fn fails(&self, args: &[&str]) -> String {
        let out = self.cli(args).await;
        assert!(
            !out.status.success(),
            "{args:?} must fail: {}",
            stdout(&out)
        );
        stderr(&out)
    }

    /// Join with the muffin in a file, as an agent would.
    async fn join(&self, file: &Path, member: Option<&str>) -> Result<SessionToken, Error> {
        self.join_text(&std::fs::read_to_string(file).unwrap(), member)
            .await
    }

    async fn join_text(&self, muffin: &str, member: Option<&str>) -> Result<SessionToken, Error> {
        let session = handle_connect(&self.app, None).await?.session_token;
        let request = JoinRequest {
            session_token: session.clone(),
            muffin: muffin.to_string(),
            member_name: member.map(Into::into),
            description: None,
        };
        let policy = SeatFlapPolicy::default();
        handle_join(&self.app, &self.store, &self.keyring, policy, request).await?;
        Ok(session)
    }

    /// Everyone in `qa-review`, as `name (description)`, sorted.
    async fn members(&self) -> Vec<String> {
        let app = self.app.read().await;
        let mut members: Vec<String> = app.rooms.get("qa-review").map_or(vec![], |room| {
            let shown = |(name, m): (&MemberName, &MemberState)| match &m.description {
                Some(d) => format!("{name} ({d})"),
                None => name.to_string(),
            };
            room.members.iter().map(shown).collect()
        });
        members.sort();
        members
    }

    /// A muffin file the CLI wrote.
    fn file(&self, relative: &str) -> PathBuf {
        self.dir.path().join("muffins").join(relative)
    }

    /// Sign a muffin directly and write it to a file.
    fn muffin_file(&self, name: &str, change: impl FnOnce(&mut Payload)) -> (PathBuf, Muffin) {
        let mut payload = Payload {
            key_id: 0,
            baked_at_ms: now_ms().unwrap(),
            expires_at_ms: None,
            room: "qa-review".into(),
            seat: Some("security".into()),
            description: Some("Security reviewer".into()),
        };
        change(&mut payload);
        let muffin = self.keyring.sign(payload).unwrap();
        let path = self.dir.path().join(name);
        std::fs::write(&path, muffin.to_text()).unwrap();
        (path, muffin)
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn read_muffin(path: &Path) -> Muffin {
    Muffin::parse(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn arg(path: &Path) -> &str {
    path.to_str().unwrap()
}

// ── Keyring ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn m14_m15_rotation_is_listed_and_cannot_pile_up() {
    let bakery = Bakery::open().await;
    let listing = bakery.ok(&["lskey"]).await;
    assert!(listing.contains("Key 1") && listing.contains("signs new muffins"));
    assert!(listing.contains("ago)"), "shows the key's age: {listing}");

    let added = bakery.ok(&["addkey"]).await;
    assert!(added.contains("Key 2 added") && added.contains("delkey 1"));
    let listing = bakery.ok(&["lskey"]).await;
    let (old, new) = listing.split_once("Key 2").unwrap();
    assert!(old.contains("accepted only") && new.contains("signs new muffins"));

    assert!(bakery.fails(&["addkey"]).await.contains("remove key 1"));
    assert!(bakery.fails(&["delkey", "2"]).await.contains("signs"));
    assert!(bakery.fails(&["delkey", "9"]).await.contains("no key 9"));
    bakery.ok(&["delkey", "1"]).await;
    assert!(!bakery.ok(&["lskey"]).await.contains("Key 1"));
    bakery.ok(&["addkey"]).await;
}

// ── Inspect ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn m16_inspect_shows_every_field_and_the_verdict() {
    let bakery = Bakery::open().await;
    let (path, muffin) = bakery.muffin_file("m", |_| ());

    let refused = bakery.ok(&["inspect", arg(&path)]).await;
    assert!(refused.contains("REFUSED by the server: room not found"));

    common::create_room(&bakery.store, "qa-review").await;
    let shown = bakery.ok(&["inspect", arg(&path)]).await;
    assert!(shown.contains("accepted by the server"), "{shown}");
    let fingerprint = muffin.fingerprint().to_string();
    for expected in [
        "qa-review",
        "security",
        "Security reviewer",
        "Valid from:",
        "Expires:     never",
        &fingerprint,
    ] {
        assert!(shown.contains(expected), "missing {expected}: {shown}");
    }
    let text = muffin.to_text();
    assert!(!shown.contains(&text[text.len() - 40..]), "{shown}");

    let (expired, _) = bakery.muffin_file("old", |p| p.expires_at_ms = Some(p.baked_at_ms));
    let shown = bakery.ok(&["inspect", arg(&expired)]).await;
    assert!(shown.contains("REFUSED by the server: muffin has expired"));
    let (early, _) = bakery.muffin_file("early", |p| p.baked_at_ms += 60_000);
    let shown = bakery.ok(&["inspect", arg(&early)]).await;
    assert!(shown.contains("not valid yet"), "{shown}");
}

#[tokio::test]
async fn m17_inspect_without_a_server_marks_fields_unverified() {
    let bakery = Bakery::open().await;
    let (path, _) = bakery.muffin_file("m", |_| ());
    let nowhere = bakery.dir.path().join("no.sock");
    let out = run_cli(&nowhere, bakery.dir.path(), &["inspect", arg(&path)]).await;
    assert!(out.status.success(), "{}", stderr(&out));
    let shown = stdout(&out);
    assert!(shown.contains("UNVERIFIED") && shown.contains("qa-review"));
}

#[tokio::test]
async fn inspect_refuses_a_file_that_is_not_a_muffin_without_quoting_it() {
    let bakery = Bakery::open().await;
    let path = bakery.dir.path().join("junk");
    std::fs::write(&path, "qa\nsecret-token\n").unwrap();
    let error = bakery.fails(&["inspect", arg(&path)]).await;
    assert!(error.contains("is not a muffin") && !error.contains("secret-token"));
}

// ── Baking ────────────────────────────────────────────────────────────────────

const ROOM_FILE: &str = "qa-review.mfn";
const SEAT_FILE: &str = "user/qa-review/security.mfn";

/// Rubrics M.1 and M.2, from the command that bakes to the file an agent reads.
#[tokio::test]
async fn m1_m2_baked_files_admit_their_members() {
    let bakery = Bakery::open().await;
    let printed = bakery.ok(&["addrm", "qa-review"]).await;
    assert!(printed.contains("Expires:     never"), "{printed}");
    let args = [
        "addmb",
        "qa-review",
        "security",
        "--desc",
        r"Checks C:\ & more",
    ];
    let printed = bakery.ok(&args).await;
    let written = std::fs::read_to_string(bakery.file(SEAT_FILE)).unwrap();
    assert!(!printed.contains(written.trim()), "must not print a muffin");

    bakery
        .join(&bakery.file(ROOM_FILE), Some("anyone"))
        .await
        .unwrap();
    let first = bakery.join(&bakery.file(SEAT_FILE), None).await.unwrap();
    bakery.join(&bakery.file(SEAT_FILE), None).await.unwrap();
    assert_eq!(
        bakery.members().await,
        ["anyone", r"security (Checks C:\ & more)"]
    );
    assert!(!bakery.app.read().await.session_exists(&first));
}

#[tokio::test]
async fn bake_adds_a_room_muffin_and_leaves_the_first_one_working() {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    let args = ["bake", "qa-review", "--ttl", "2"];
    let printed = bakery.ok(&args).await;
    assert!(printed.contains("Room muffin baked.") && !printed.contains("never"));
    let second = bakery.file("qa-review.1.mfn");
    bakery.join(&second, Some("alice")).await.unwrap();
    bakery
        .join(&bakery.file(ROOM_FILE), Some("bob"))
        .await
        .unwrap();

    let muffin = read_muffin(&second);
    let p = muffin.payload();
    assert_eq!(p.expires_at_ms, Some(p.baked_at_ms + 2 * 86_400_000));

    assert!(bakery
        .fails(&["bake", "nope"])
        .await
        .contains("room not found"));
    assert!(bakery
        .fails(&["addmb", "nope", "a", "b"])
        .await
        .contains("room not found"));
}

#[tokio::test]
async fn m6_a_later_start_is_refused_until_then() {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    let args = [
        "addmb",
        "qa-review",
        "security",
        "--from",
        "2126-01-01T00:00:00Z",
    ];
    bakery.ok(&args).await;
    let error = bakery
        .join(&bakery.file(SEAT_FILE), None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("2126-01-01 00:00:00 UTC"),
        "{error}"
    );
    let args = ["bake", "qa-review", "--from", "2020-01-01"];
    assert!(bakery.fails(&args).await.contains("already passed"));
}

/// Rubric M.9 through the commands: the credential outlives the room it names.
#[tokio::test]
async fn m9_recreating_a_room_revives_its_muffins() {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    bakery.ok(&["addmb", "qa-review", "security"]).await;
    bakery.ok(&["delrm", "qa-review"]).await;
    let file = bakery.file(SEAT_FILE);
    let refused = bakery.join(&file, None).await;
    assert!(matches!(refused, Err(Error::RoomNotFound(_))));
    bakery.ok(&["addrm", "qa-review"]).await;
    bakery.join(&file, None).await.unwrap();
}

/// Rubric M.11: a restart reloads the room store and the keyring from disk.
#[tokio::test]
async fn m11_muffins_survive_a_restart() {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    let muffin = std::fs::read_to_string(bakery.file(ROOM_FILE)).unwrap();
    let restarted = Bakery {
        store: make_store(&bakery.dir),
        app: AppState::new(),
        keyring: common::make_keyring(&bakery.dir).await,
        ..bakery
    };
    restarted.join_text(&muffin, Some("alice")).await.unwrap();
}

#[tokio::test]
async fn m18_room_muffin_refuses_a_description() {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    let args = ["bake", "qa-review", "--desc", "Reviewer"];
    let error = bakery.fails(&args).await;
    assert!(
        error.contains("cannot carry a description") && error.contains("addmb"),
        "{error}"
    );
    assert!(!bakery.file("qa-review.1.mfn").exists());
}

#[tokio::test]
async fn m30_lifetime_is_capped() {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    let max = common::TEST_MAX_ROOM_TTL_DAYS;
    let (over, at) = ((max + 1).to_string(), max.to_string());
    for args in [
        ["bake", "qa-review", "--ttl", &over].as_slice(),
        ["addmb", "qa-review", "security", "--ttl", &over].as_slice(),
    ] {
        let error = bakery.fails(args).await;
        assert!(error.contains(&format!("maximum {max} days")), "{error}");
    }
    bakery.ok(&["bake", "qa-review", "--ttl", &at]).await;
    let error = bakery.fails(&["bake", "qa-review", "--ttl", "0"]).await;
    assert!(error.contains("at least one day"), "{error}");
}

/// Two muffins baked back to back for one seat differ, and both work at once.
#[tokio::test]
async fn muffins_baked_together_are_distinct_and_have_started() {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    let seats: Vec<String> = (0..20).map(|n| format!("s{n}")).collect();
    let mut args = vec!["addmb", "qa-review"];
    args.extend(seats.iter().map(String::as_str));
    bakery.ok(&args).await;
    let mut starts = std::collections::HashSet::new();
    for seat in &seats {
        let file = bakery.file(&format!("user/qa-review/{seat}.mfn"));
        bakery.join(&file, None).await.unwrap();
        starts.insert(read_muffin(&file).payload().baked_at_ms);
    }
    assert_eq!(starts.len(), seats.len());
}

// ── Removing a key ────────────────────────────────────────────────────────────

#[tokio::test]
async fn m12_m13_m29_removing_a_key_evicts_only_its_members() {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    bakery.ok(&["addrm", "other-room"]).await;
    let old = bakery.file(ROOM_FILE);
    bakery.join(&old, Some("before")).await.unwrap();
    bakery
        .join(&bakery.file("other-room.mfn"), Some("elsewhere"))
        .await
        .unwrap();

    bakery.ok(&["addkey"]).await;
    bakery.join(&old, Some("during")).await.unwrap();
    bakery.ok(&["bake", "qa-review"]).await;
    let new = bakery.file("qa-review.1.mfn");
    bakery.join(&new, Some("renewed")).await.unwrap();

    let printed = bakery.ok(&["delkey", "1"]).await;
    assert!(printed.contains("Members evicted: 3"), "{printed}");
    for member in [
        "qa-review/before",
        "qa-review/during",
        "other-room/elsewhere",
    ] {
        assert!(printed.contains(member), "{printed}");
    }
    assert_eq!(bakery.members().await, ["renewed"]);
    let refused = bakery.join(&old, Some("before")).await;
    assert!(matches!(refused, Err(Error::MuffinNotAuthentic)));
    bakery.join(&new, Some("later")).await.unwrap();
}

// ── Burning ───────────────────────────────────────────────────────────────────

/// `qa-review` with a room muffin at [`ROOM_FILE`] and a seat muffin at [`SEAT_FILE`].
async fn stocked() -> Bakery {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    bakery.ok(&["addmb", "qa-review", "security"]).await;
    bakery
}

fn is_burnt(result: Result<SessionToken, Error>) -> bool {
    matches!(result, Err(Error::MuffinBurnt))
}

#[tokio::test]
async fn m19_m20_burning_evicts_its_users_and_lasts() {
    let bakery = stocked().await;
    let (room, seat) = (bakery.file(ROOM_FILE), bakery.file(SEAT_FILE));
    let alice = bakery.join(&room, Some("alice")).await.unwrap();
    bakery.join(&room, Some("bob")).await.unwrap();
    bakery.join(&seat, None).await.unwrap();

    let printed = bakery.ok(&["burn", arg(&room)]).await;
    assert!(printed.contains("Members evicted: 2"), "{printed}");
    assert!(printed.contains("- alice") && printed.contains("- bob"));
    assert_eq!(bakery.members().await, ["security"]);
    assert!(!bakery.app.read().await.session_exists(&alice));
    assert!(is_burnt(bakery.join(&room, Some("alice")).await));
    let shown = bakery.ok(&["inspect", arg(&room)]).await;
    assert!(shown.contains("REFUSED by the server: this muffin is burnt"));

    bakery.ok(&["delrm", "qa-review"]).await;
    bakery.ok(&["addrm", "qa-review"]).await;
    assert!(is_burnt(bakery.join(&room, Some("alice")).await));
    bakery.join(&seat, None).await.unwrap();
    let restarted = Bakery {
        store: make_store(&bakery.dir),
        ..bakery
    };
    assert!(is_burnt(restarted.join(&room, Some("alice")).await));

    let again = restarted.ok(&["burn", arg(&room)]).await;
    assert!(again.contains("already burnt"), "{again}");
}

#[tokio::test]
async fn m21_altered_copies_of_a_burnt_muffin_are_refused() {
    let bakery = stocked().await;
    let file = bakery.file(SEAT_FILE);
    bakery.ok(&["burn", arg(&file)]).await;
    let text = std::fs::read_to_string(file).unwrap().trim().to_string();
    for at in 0..text.len() {
        let mut altered = text.clone().into_bytes();
        altered[at] = if altered[at] == b'A' { b'B' } else { b'A' };
        let altered = String::from_utf8(altered).unwrap();
        assert!(bakery.join_text(&altered, None).await.is_err(), "at {at}");
    }
}

#[tokio::test]
async fn m22_m23_burning_spares_other_muffins_for_the_seat() {
    let bakery = stocked().await;
    bakery.ok(&["addmb", "qa-review", "security"]).await;
    let (first, second) = (
        bakery.file(SEAT_FILE),
        bakery.file("user/qa-review/security.1.mfn"),
    );
    bakery.ok(&["burn", arg(&first)]).await;
    assert!(is_burnt(bakery.join(&first, None).await));
    bakery.join(&second, None).await.unwrap();

    bakery.ok(&["burn", arg(&second)]).await;
    bakery.ok(&["addmb", "qa-review", "security"]).await;
    let third = bakery.file("user/qa-review/security.2.mfn");
    bakery.join(&third, None).await.unwrap();
}

/// Rubric M.23 with a given start, where nothing else would tell the two apart.
#[tokio::test]
async fn m23_replacement_with_the_same_later_start_differs() {
    let bakery = stocked().await;
    let start = "2126-01-01T00:00:00Z";
    let bake = ["addmb", "qa-review", "later", "--from", start];
    bakery.ok(&bake).await;
    let first = bakery.file("user/qa-review/later.mfn");
    bakery.ok(&["burn", arg(&first)]).await;
    bakery.ok(&bake).await;
    let second = read_muffin(&bakery.file("user/qa-review/later.1.mfn"));
    assert_eq!(
        second.payload().baked_at_ms,
        read_muffin(&first).payload().baked_at_ms + 1
    );
}

/// An agent that rejoins the moment it is evicted never gets back in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m24_kick_and_burn_leaves_no_gap() {
    let bakery = Arc::new(stocked().await);
    bakery.join(&bakery.file(SEAT_FILE), None).await.unwrap();
    let agents: Vec<_> = (0..4)
        .map(|_| {
            let bakery = bakery.clone();
            tokio::spawn(async move {
                let muffin = std::fs::read_to_string(bakery.file(SEAT_FILE)).unwrap();
                let mut joins = 0u32;
                // Default flap policy: contention refusals are part of the pressure.
                loop {
                    match bakery.join_text(&muffin, None).await {
                        Err(Error::MuffinBurnt) => return joins,
                        Err(_) => {}
                        Ok(_) => joins += 1,
                    }
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    let args = ["kckm", "--burn", "qa-review", "security"];
    let printed = bakery.ok(&args).await;
    assert!(printed.contains("Muffins burnt: 1") && printed.contains("- security"));
    let mut joins = 0;
    for agent in agents {
        joins += agent.await.unwrap();
    }
    assert!(
        joins > 0,
        "the agents must have been joining until the burn"
    );
    assert!(bakery.members().await.is_empty());
    assert!(is_burnt(bakery.join(&bakery.file(SEAT_FILE), None).await));
}

#[tokio::test]
async fn m25_kick_and_burn_that_cannot_be_saved_changes_nothing() {
    let bakery = stocked().await;
    let file = bakery.file(SEAT_FILE);
    let session = bakery.join(&file, None).await.unwrap();
    // A directory where the temp file goes makes every save fail.
    let blocker = bakery.dir.path().join("rooms.yaml.tmp");
    std::fs::create_dir(&blocker).unwrap();

    for args in [
        ["kckm", "--burn", "qa-review", "security"].as_slice(),
        ["burn", arg(&file)].as_slice(),
    ] {
        bakery.fails(args).await;
        assert_eq!(bakery.members().await, ["security"]);
        assert!(bakery.app.read().await.session_exists(&session));
    }
    let error = bakery
        .fails(&["kckm", "--burn", "qa-review", "security"])
        .await;
    assert!(error.contains("nobody was kicked or banned"), "{error}");
    bakery.join(&file, None).await.expect("still accepted");
}

#[tokio::test]
async fn m26_kick_and_burn_of_a_shared_muffin_evicts_all_its_users() {
    let bakery = stocked().await;
    let room = bakery.file(ROOM_FILE);
    for member in ["alice", "bob", "carol"] {
        bakery.join(&room, Some(member)).await.unwrap();
    }
    bakery.join(&bakery.file(SEAT_FILE), None).await.unwrap();

    let args = ["kckm", "--burn", "qa-review", "bob"];
    let printed = bakery.ok(&args).await;
    assert!(printed.contains("Members evicted: 3"), "{printed}");
    for member in ["- alice", "- bob", "- carol"] {
        assert!(printed.contains(member), "{printed}");
    }
    assert_eq!(bakery.members().await, ["security"]);

    let args = ["kckm", "--burn", "qa-review", "security", "ghost"];
    assert!(bakery
        .fails(&args)
        .await
        .contains("'ghost' is not connected"));
    assert!(bakery.members().await.is_empty(), "the others still go");
    let args = ["kckm", "--burn", "qa-review", "ghost"];
    assert!(bakery.fails(&args).await.contains("not found: ghost"));
}

#[tokio::test]
async fn m27_unburning_by_file_or_by_listed_fingerprint() {
    let bakery = stocked().await;
    assert!(bakery.ok(&["lsburnt"]).await.contains("No burnt muffins"));
    let (room, seat) = (bakery.file(ROOM_FILE), bakery.file(SEAT_FILE));
    bakery.ok(&["burn", arg(&room), arg(&seat)]).await;

    let listed = bakery.ok(&["lsburnt", "qa-review"]).await;
    assert!(listed.contains("2 burnt muffin(s)") && listed.contains("security"));
    assert!(bakery
        .ok(&["lsburnt", "elsewhere"])
        .await
        .contains("No burnt muffins"));
    for file in [&room, &seat] {
        let text = std::fs::read_to_string(file).unwrap();
        assert!(!listed.contains(&text.trim()[text.len() - 40..]));
    }

    bakery.ok(&["unburn", arg(&seat)]).await;
    bakery.join(&seat, None).await.unwrap();
    let listed = bakery.ok(&["lsburnt"]).await;
    let fingerprint = listed
        .lines()
        .find_map(|l| l.trim().strip_prefix("Fingerprint: "))
        .unwrap()
        .trim();
    bakery.ok(&["unburn", "--id", fingerprint]).await;
    bakery.join(&room, Some("alice")).await.unwrap();
    let error = bakery.fails(&["unburn", "--id", fingerprint]).await;
    assert!(error.contains("no burnt muffin"), "{error}");
}

#[tokio::test]
async fn burn_refuses_a_foreign_muffin_and_goes_on_with_the_rest() {
    let bakery = stocked().await;
    let other = Bakery::open().await;
    // Another server's key, though the test secret is the same.
    other.keyring.add().await.unwrap();
    let (foreign, _) = other.muffin_file("foreign", |_| ());
    let error = bakery
        .fails(&["burn", arg(&foreign), arg(&bakery.file(SEAT_FILE))])
        .await;
    assert!(error.contains("not authentic") && error.contains("foreign"));
    assert!(is_burnt(bakery.join(&bakery.file(SEAT_FILE), None).await));
}

/// A muffin that has expired no longer admits anyone, but its users stay connected, so
/// burning it must still evict them.
#[tokio::test]
async fn an_expired_muffin_can_be_burnt() {
    let bakery = stocked().await;
    let (file, _) = bakery.muffin_file("brief", |p| p.expires_at_ms = Some(p.baked_at_ms + 300));
    bakery.join(&file, None).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    assert!(matches!(
        bakery.join(&file, None).await,
        Err(Error::MuffinExpired(_))
    ));
    assert_eq!(bakery.members().await, ["security (Security reviewer)"]);
    bakery.ok(&["burn", arg(&file)]).await;
    assert!(bakery.members().await.is_empty());
}

#[tokio::test]
async fn removing_a_key_drops_its_burns() {
    let bakery = stocked().await;
    bakery.ok(&["burn", arg(&bakery.file(SEAT_FILE))]).await;
    bakery.ok(&["addkey"]).await;
    bakery.ok(&["bake", "qa-review"]).await;
    let new = bakery.file("qa-review.1.mfn");
    bakery.ok(&["burn", arg(&new)]).await;
    bakery.ok(&["delkey", "1"]).await;
    let listed = bakery.ok(&["lsburnt"]).await;
    assert!(listed.contains("1 burnt muffin(s)"), "{listed}");
    assert!(is_burnt(bakery.join(&new, Some("alice")).await));
}

#[tokio::test]
async fn the_sweep_drops_burns_of_expired_muffins_only() {
    let bakery = stocked().await;
    let (brief, _) = bakery.muffin_file("brief", |p| p.expires_at_ms = Some(p.baked_at_ms + 1));
    bakery
        .ok(&["burn", arg(&brief), arg(&bakery.file(SEAT_FILE))])
        .await;
    do_sweep(&bakery.app, &bakery.store, &bakery.keyring, 1800, 0).await;
    let listed = bakery.ok(&["lsburnt"]).await;
    assert!(listed.contains("1 burnt muffin(s)"), "{listed}");
    assert!(is_burnt(bakery.join(&bakery.file(SEAT_FILE), None).await));
}

/// Burning settles a seat two agents fight over: its replacement starts unfrozen.
#[tokio::test]
async fn burning_a_contended_seat_clears_its_freeze() {
    let bakery = stocked().await;
    let file = bakery.file(SEAT_FILE);
    while bakery.join(&file, None).await.is_ok() {}
    bakery.ok(&["burn", arg(&file)]).await;
    assert!(bakery.app.read().await.seat_flaps.is_empty());
    bakery.ok(&["addmb", "qa-review", "security"]).await;
    let next = bakery.file("user/qa-review/security.1.mfn");
    for _ in 0..2 {
        bakery.join(&next, None).await.unwrap();
    }
}

// ── Tool output ───────────────────────────────────────────────────────────────

/// What `join` and `members` return is YAML that carries descriptions unchanged
/// (rubric M.28).
#[tokio::test]
async fn m28_tools_return_descriptions_as_yaml() {
    let bakery = Bakery::open().await;
    bakery.ok(&["addrm", "qa-review"]).await;
    let suggested = r"Checks C:\ # not a comment";
    let args = ["addmb", "qa-review", "security", "--desc", suggested];
    bakery.ok(&args).await;
    let config = Arc::new(common::test_config());
    let server = ToasterServer::new(
        bakery.app.clone(),
        bakery.store.clone(),
        bakery.keyring.clone(),
        config,
    );
    let session = |s: &SessionToken| s.as_str().to_string();

    let alice = connect(&bakery).await;
    let join = JoinParams {
        session_token: session(&alice),
        muffin: std::fs::read_to_string(bakery.file(SEAT_FILE)).unwrap(),
        member_name: None,
        description: None,
    };
    let joined = yaml(server.join(Parameters(join)).await);
    assert_eq!(joined["room"], "qa-review");
    assert_eq!(joined["member_name"], "security");
    assert_eq!(joined["description"], suggested);

    let bob = connect(&bakery).await;
    let join = JoinParams {
        session_token: session(&bob),
        muffin: std::fs::read_to_string(bakery.file(ROOM_FILE)).unwrap(),
        member_name: Some("bob".into()),
        description: Some("Tester: ünit".into()),
    };
    let joined = yaml(server.join(Parameters(join)).await);
    assert!(joined.get("description").is_none(), "no muffin description");

    let members = MembersParams {
        session_token: session(&bob),
        room_name: "qa-review".into(),
    };
    let listed = yaml(server.members(Parameters(members)).await);
    assert_eq!(listed["members"][0]["name"], "bob");
    assert_eq!(listed["members"][0]["description"], "Tester: ünit");
    assert_eq!(listed["members"][1]["name"], "security");
    assert_eq!(listed["members"][1]["description"], suggested);
}

async fn connect(bakery: &Bakery) -> SessionToken {
    let connected = handle_connect(&bakery.app, None).await;
    connected.unwrap().session_token
}

fn yaml(result: Result<CallToolResult, rmcp::Error>) -> serde_yml::Value {
    let result = result.unwrap();
    let text = &result.content[0].as_text().unwrap().text;
    assert_ne!(result.is_error, Some(true), "{text}");
    serde_yml::from_str(text).unwrap()
}
