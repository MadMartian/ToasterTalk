//! Management commands that concern muffins and the keys that sign them.

use super::{err_response, render_batch, unique_names, MgmtConfig};
use crate::{
    error::Error,
    keyring::Keyring,
    rooms::{now_ms, now_secs, Burn, RoomName, RoomStore},
    state::{AuthMethod, MemberName, SharedAppState},
};
use toaster_talk_common::muffin::{Fingerprint, Muffin, Payload};
use tokio::sync::RwLock;
use tracing::{info, warn};

/// A request line fit for the log: a muffin is a complete credential, so it is
/// replaced by its fingerprint, and any other word long enough to be one is dropped.
pub(super) fn redact(line: &str) -> String {
    const SHORTEST_MUFFIN: usize = 100;
    line.split(' ')
        .map(|word| match Muffin::parse(word.trim_matches('"')) {
            Ok(muffin) => format!("<muffin {}>", muffin.fingerprint()),
            Err(_) if word.len() >= SHORTEST_MUFFIN => "<redacted>".to_string(),
            Err(_) => word.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ── BAKE / ADDMB ──────────────────────────────────────────────────────────────

/// What an operator may ask of a muffin beyond its room and seat.
#[derive(Debug, Default)]
pub(super) struct Recipe {
    /// Lifetime in days from the start, or `None` for a muffin that never expires.
    ttl_days: Option<u64>,
    /// When the muffin starts (Unix ms), or `None` for now.
    from_ms: Option<u64>,
    description: Option<String>,
}

/// Separate `ttl:<days>`, `from:<unix_ms>` and `desc:"<text>"` from the names among
/// `args`. A seat name cannot hold a `:`, so neither can be taken for the other.
fn parse_recipe(args: &[String]) -> Result<(Vec<String>, Recipe), String> {
    let number = |tag: &str, value: &str| {
        value
            .parse::<u64>()
            .map_err(|_| format!("{tag} must be a whole number"))
    };
    let mut names = Vec::new();
    let mut recipe = Recipe::default();
    for arg in args {
        match arg.split_once(':') {
            Some(("ttl", days)) => recipe.ttl_days = Some(number("ttl", days)?),
            Some(("from", ms)) => recipe.from_ms = Some(number("from", ms)?),
            Some(("desc", text)) => {
                recipe.description = Some(text.to_string()).filter(|t| !t.is_empty());
            }
            _ => names.push(arg.clone()),
        }
    }
    Ok((names, recipe))
}

/// Refuse a lifetime over the configured maximum, or a start that has passed.
fn check_recipe(recipe: &Recipe, config: &MgmtConfig) -> Result<(), Error> {
    let max_days = config.max_room_ttl_days;
    match recipe.ttl_days {
        Some(0) => return Err(Error::MuffinTtlZero),
        Some(given_days) if given_days > max_days => {
            return Err(Error::MuffinTtlExceeded {
                given_days,
                max_days,
            })
        }
        _ => {}
    }
    match recipe.from_ms {
        Some(from) if from < now_ms()? => Err(Error::MuffinStartPassed),
        _ => Ok(()),
    }
}

/// Bake a muffin for a live room, and for one of its seats if named.
///
/// The baked-at time is all that tells a new muffin from an earlier one with the same
/// names, so it moves on for as long as the result would be a burnt muffin.
pub(super) async fn bake(
    store: &RwLock<RoomStore>,
    keyring: &Keyring,
    room: &str,
    seat: Option<&MemberName>,
    recipe: &Recipe,
) -> Result<Muffin, Error> {
    const DAY_MS: u64 = 86_400_000;
    let mut later_start = recipe.from_ms;
    loop {
        let start = match later_start {
            Some(from) => from,
            None => keyring.next_bake_time().await?,
        };
        let expires_at_ms = recipe
            .ttl_days
            .map(|days| start.saturating_add(days.saturating_mul(DAY_MS)));

        // Held while signing, so that the key cannot be removed meanwhile.
        let store = store.read().await;
        let muffin = keyring.sign(Payload {
            key_id: 0, // replaced by the signing key's
            baked_at_ms: start,
            expires_at_ms,
            room: store.require_live(room)?.name.to_string(),
            seat: seat.map(ToString::to_string),
            description: recipe.description.clone(),
        })?;
        if !store.is_burnt(&muffin.fingerprint()) {
            return Ok(muffin);
        }
        later_start = later_start.map(|from| from + 1);
    }
}

/// `BAKE "<room>" [ttl:<days>] [from:<unix_ms>]` bakes another room muffin.
pub(super) async fn cmd_bake(
    args: &[String],
    store: &RwLock<RoomStore>,
    keyring: &Keyring,
    config: &MgmtConfig,
) -> String {
    let Some((room, rest)) = args.split_first() else {
        return err_response("BAKE requires a room name");
    };
    let recipe = match parse_recipe(rest) {
        Ok((names, recipe)) if names.is_empty() => recipe,
        Ok(_) => return err_response("BAKE takes one room; use ADDMB to bake for a seat"),
        Err(e) => return err_response(&e),
    };
    if recipe.description.is_some() {
        return err_response(
            "a room muffin cannot carry a description, because a description belongs to one \
             seat. Use `addmb` to bake a seat muffin with one",
        );
    }
    if let Err(e) = check_recipe(&recipe, config) {
        return err_response(&e.to_string());
    }
    match bake_and_report(store, keyring, room, None, &recipe).await {
        Ok(line) => line,
        Err(e) => err_response(&e),
    }
}

/// `ADDMB "<room>" "<seat>"... [ttl:<days>] [from:<unix_ms>] [desc:"<text>"]` bakes a
/// seat muffin for each seat, all to the same recipe.
pub(super) async fn cmd_addmb(
    args: &[String],
    store: &RwLock<RoomStore>,
    keyring: &Keyring,
    config: &MgmtConfig,
) -> String {
    const USAGE: &str = "ADDMB requires a room name and at least one seat name";
    let Some((room, rest)) = args.split_first() else {
        return err_response(USAGE);
    };
    let (seats, recipe) = match parse_recipe(rest) {
        Ok((seats, _)) if seats.is_empty() => return err_response(USAGE),
        Ok(parsed) => parsed,
        Err(e) => return err_response(&e),
    };
    // Faults of the whole command are reported once, before anything is baked.
    let checked = match check_recipe(&recipe, config) {
        Ok(()) => store.read().await.require_live(room).map(|_| ()),
        Err(e) => Err(e),
    };
    if let Err(e) = checked {
        return err_response(&e.to_string());
    }

    let mut results = Vec::new();
    for seat in unique_names(&seats) {
        let result = match MemberName::new(seat.as_str()) {
            Ok(name) => bake_and_report(store, keyring, room, Some(&name), &recipe).await,
            Err(e) => Err(e.to_string()),
        };
        results.push((seat.clone(), result));
    }
    render_batch(results)
}

/// Bake one muffin. `Ok` is the `+MUFFIN_BAKED <muffin>` line, from which the CLI reads
/// everything it prints and the file it writes. `Err` is the bare message.
async fn bake_and_report(
    store: &RwLock<RoomStore>,
    keyring: &Keyring,
    room: &str,
    seat: Option<&MemberName>,
    recipe: &Recipe,
) -> Result<String, String> {
    match bake(store, keyring, room, seat, recipe).await {
        Ok(muffin) => {
            info!(room = %room, seat = ?seat, muffin = %muffin.fingerprint(), "muffin baked via CLI");
            Ok(format!("+MUFFIN_BAKED {}", muffin.to_text()))
        }
        Err(e) => {
            warn!(room = %room, seat = ?seat, error = %e, "baking failed");
            Err(e.to_string())
        }
    }
}

// ── INSPECT ───────────────────────────────────────────────────────────────────

/// Say whether `join` would admit a muffin now: `+ACCEPTED`, or `+REFUSED <reason>`.
pub(super) async fn cmd_inspect(
    args: &[String],
    store: &RwLock<RoomStore>,
    keyring: &Keyring,
) -> String {
    let [text] = args else {
        return err_response("INSPECT requires exactly one muffin");
    };
    match would_admit(text, store, keyring).await {
        Ok(()) => "+ACCEPTED".to_string(),
        Err(e) => format!("+REFUSED {e}"),
    }
}

async fn would_admit(
    text: &str,
    store: &RwLock<RoomStore>,
    keyring: &Keyring,
) -> Result<(), Error> {
    let muffin = keyring.verify_text(text)?;
    store.read().await.admit(&muffin, now_ms()?).map(|_| ())
}

// ── LSKEY / ADDKEY / DELKEY ───────────────────────────────────────────────────

/// `*<n>`, then `key:<id> created:<unix_secs> signs:<yes|no>` for each, oldest first.
pub(super) fn cmd_lskey(keyring: &Keyring) -> String {
    let keys = keyring.list();
    let mut out = format!("*{}", keys.len());
    for key in keys {
        out.push_str(&format!(
            "\r\nkey:{} created:{} signs:{}",
            key.id,
            key.created_at_ms / 1000,
            if key.signs { "yes" } else { "no" }
        ));
    }
    out
}

pub(super) async fn cmd_addkey(store: &RwLock<RoomStore>, keyring: &Keyring) -> String {
    let _exclusive = store.write().await;
    match keyring.add().await {
        Ok((new, old)) => format!("+KEY_ADDED key:{new} old:{old}"),
        Err(e) => err_response(&e.to_string()),
    }
}

/// `DELKEY <id>` removes a key and evicts everyone who joined with a muffin it signed:
/// `+KEY_REMOVED key:<id> evicted:<room>/<member>...`.
///
/// The store is held exclusively throughout, so that no join can be admitted by the
/// key and then register after the eviction.
pub(super) async fn cmd_delkey(
    args: &[String],
    store: &RwLock<RoomStore>,
    app: &SharedAppState,
    keyring: &Keyring,
) -> String {
    let id = match args {
        [id] => id.parse::<u8>(),
        _ => return err_response("DELKEY requires exactly one key identifier"),
    };
    let Ok(id) = id else {
        return err_response("a key identifier is a number from 1 to 255");
    };
    let mut store = store.write().await;
    if let Err(e) = keyring.remove(id).await {
        return err_response(&e.to_string());
    }
    // Only housekeeping, and the sweep tries again: the key is gone either way.
    let spent = match now_ms() {
        Ok(now) => store.drop_spent_burns(now, |id| keyring.holds(id)).await,
        Err(e) => Err(e),
    };
    if let Err(e) = spent {
        warn!(error = %e, "could not drop the burns of the removed key");
    }
    let evicted = app
        .write()
        .await
        .evict_by_key(id, "signing key removed")
        .await;
    let mut out = format!("+KEY_REMOVED key:{id}");
    for (room, member) in evicted {
        out.push_str(&format!(" evicted:{room}/{member}"));
    }
    out
}

// ── BURN / KCKM_BURN ──────────────────────────────────────────────────────────

/// `BURN <muffin>` bans one muffin and evicts everyone who joined with it. One per
/// request, because a request is limited to 64 KiB. Replies
/// `+BURNT <fingerprint> room:"<room>" [seat:"<seat>"] [already] evicted:<member>...`.
///
/// An expired muffin can be burnt, since its users may still be connected.
pub(super) async fn cmd_burn(
    args: &[String],
    store: &RwLock<RoomStore>,
    app: &SharedAppState,
    keyring: &Keyring,
) -> String {
    let [text] = args else {
        return err_response("BURN requires exactly one muffin");
    };
    match burn_muffin(text, store, app, keyring).await {
        Ok(line) => line,
        Err(e) => {
            warn!(error = %e, "BURN failed");
            err_response(&e.to_string())
        }
    }
}

async fn burn_muffin(
    text: &str,
    store: &RwLock<RoomStore>,
    app: &SharedAppState,
    keyring: &Keyring,
) -> Result<String, Error> {
    let muffin = keyring.verify_text(text)?;
    let fingerprint = muffin.fingerprint();
    let mut store = store.write().await;
    if !keyring.still_accepts(&muffin) {
        return Err(Error::MuffinNotAuthentic);
    }
    let payload = muffin.payload();
    let burn = Burn {
        room: payload.room.as_str().into(),
        seat: payload.seat.as_deref().map(MemberName::new).transpose()?,
        burnt_at_secs: now_secs()?,
        expires_at_ms: payload.expires_at_ms,
        key_id: payload.key_id,
    };
    let mut out = format!("+BURNT {fingerprint}{}", names(&burn));
    if store.is_burnt(&fingerprint) {
        out.push_str(" already");
    }
    store.burn([(fingerprint, burn)]).await?;
    let evicted = app
        .write()
        .await
        .evict_by_muffin(&[fingerprint], "muffin burnt")
        .await;
    info!(muffin = %fingerprint, evicted = evicted.len(), "muffin burnt via CLI");
    push_members(&mut out, &evicted);
    Ok(out)
}

/// `KCKM_BURN "<room>" "<member>"...` burns the muffin each member joined with and
/// evicts everyone who used one of them. Replies
/// `+KICKED_BURNT "<room>" burnt:<fingerprint>... evicted:<member>... notfound:<member>...`.
///
/// One step: joining needs shared access to the store, so nobody can rejoin between
/// the burn and the eviction. If the burn cannot be saved, nobody is evicted.
pub(super) async fn cmd_kckm_burn(
    args: &[String],
    store: &RwLock<RoomStore>,
    app: &SharedAppState,
) -> String {
    let (room, members) = match args.split_first() {
        Some((room, members)) if !members.is_empty() => (room, members),
        _ => return err_response("KCKM_BURN requires a room name and at least one member name"),
    };
    let mut store = store.write().await;
    let (room, burnt_at_secs) = match (store.require(room), now_secs()) {
        (Ok(room), Ok(now)) => (room, now),
        (Err(e), _) | (_, Err(e)) => return err_response(&e.to_string()),
    };

    let mut burns: Vec<(Fingerprint, Burn)> = Vec::new();
    let mut not_found: Vec<&String> = Vec::new();
    {
        let app = app.read().await;
        let present = app.rooms.get(&room).map(|state| &state.members);
        for name in unique_names(members) {
            let Some((name, member)) = present.and_then(|m| m.get_key_value(name.as_str())) else {
                not_found.push(name);
                continue;
            };
            let admission = member.admission;
            let burn = Burn {
                room: room.clone(),
                seat: (admission.auth == AuthMethod::Seat).then(|| name.clone()),
                burnt_at_secs,
                expires_at_ms: admission.expires_at_ms,
                key_id: admission.key_id,
            };
            if burns.iter().all(|(f, _)| *f != admission.fingerprint) {
                burns.push((admission.fingerprint, burn));
            }
        }
    }
    if burns.is_empty() {
        let names: Vec<&str> = not_found.iter().map(|n| n.as_str()).collect();
        return err_response(&format!("member(s) not found: {}", names.join(", ")));
    }

    let fingerprints: Vec<Fingerprint> = burns.iter().map(|(f, _)| *f).collect();
    if let Err(e) = store.burn(burns).await {
        return err_response(&format!(
            "the burn could not be saved, so nobody was kicked or banned: {e}"
        ));
    }
    let evicted = app
        .write()
        .await
        .evict_by_muffin(&fingerprints, "kicked by operator and muffin burnt")
        .await;
    info!(room = %room, burnt = ?fingerprints, evicted = evicted.len(), "member(s) kicked and burnt via CLI");

    let mut out = format!("+KICKED_BURNT \"{room}\"");
    for fingerprint in fingerprints {
        out.push_str(&format!(" burnt:{fingerprint}"));
    }
    push_members(&mut out, &evicted);
    for name in not_found {
        out.push_str(&format!(" notfound:\"{name}\""));
    }
    out
}

/// ` room:"<room>"`, and ` seat:"<seat>"` for a seat muffin.
fn names(burn: &Burn) -> String {
    let seat = burn.seat.as_ref();
    let seat = seat.map_or(String::new(), |s| format!(" seat:\"{s}\""));
    format!(" room:\"{}\"{seat}", burn.room)
}

/// Append ` evicted:<member>` for each. A muffin opens one room, so that is not named.
fn push_members(out: &mut String, evicted: &[(RoomName, MemberName)]) {
    for (_, member) in evicted {
        out.push_str(&format!(" evicted:{member}"));
    }
}

// ── UNBURN / LSBURNT ──────────────────────────────────────────────────────────

/// `UNBURN <fingerprint>...` lifts burns, replying `+UNBURNT <fingerprint> room:"<room>"
/// [seat:"<seat>"]` for each.
pub(super) async fn cmd_unburn(args: &[String], store: &RwLock<RoomStore>) -> String {
    if args.is_empty() {
        return err_response("UNBURN requires at least one fingerprint");
    }
    let mut results = Vec::new();
    for text in unique_names(args) {
        let result = match text.parse::<Fingerprint>() {
            Ok(fingerprint) => match store.write().await.unburn(&fingerprint).await {
                Ok(burn) => {
                    info!(muffin = %fingerprint, "muffin unburnt via CLI");
                    Ok(format!("+UNBURNT {fingerprint}{}", names(&burn)))
                }
                Err(e) => Err(e.to_string()),
            },
            Err(e) => Err(e.to_string()),
        };
        results.push((text.clone(), result));
    }
    render_batch(results)
}

/// `LSBURNT ["<room>"]`: `*<n>`, then `<fingerprint> room:"<room>" [seat:"<seat>"]
/// burnt:<unix_secs> expires:<unix_secs|never>` for each, by room, seat and time.
///
/// The room need not exist: burns outlive it.
pub(super) async fn cmd_lsburnt(args: &[String], store: &RwLock<RoomStore>) -> String {
    let store = store.read().await;
    let mut burns: Vec<(&Fingerprint, &Burn)> = store
        .burns()
        .filter(|(_, burn)| args.first().is_none_or(|room| *room == *burn.room))
        .collect();
    burns.sort_by_key(|(_, burn)| (&burn.room, &burn.seat, burn.burnt_at_secs));

    let mut out = format!("*{}", burns.len());
    for (fingerprint, burn) in burns {
        let expires = burn
            .expires_at_ms
            .map_or("never".to_string(), |ms| (ms / 1000).to_string());
        out.push_str(&format!(
            "\r\n{fingerprint}{} burnt:{} expires:{expires}",
            names(burn),
            burn.burnt_at_secs
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use toaster_talk_common::muffin::{Payload, SIGNATURE_LEN};

    #[test]
    fn redaction_replaces_muffins_and_keeps_the_rest() {
        let muffin = Muffin::bake(
            Payload {
                key_id: 1,
                baked_at_ms: 1,
                expires_at_ms: None,
                room: "r".into(),
                seat: None,
                description: None,
            },
            |_| [7; SIGNATURE_LEN],
        )
        .unwrap();
        let text = muffin.to_text();
        assert_eq!(
            redact(&format!("BURN {text} \"{text}\" x")),
            format!("BURN <muffin {0}> <muffin {0}> x", muffin.fingerprint())
        );
        assert_eq!(redact(&format!("BURN {text}A")), "BURN <redacted>");
        assert_eq!(redact("ADDRM \"qa\" TTL 3"), "ADDRM \"qa\" TTL 3");
    }
}
