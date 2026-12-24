//! Muffin files, and the commands that deal in muffins and the keys that sign them.

use crate::{
    exit_if_failed, fatal, format_unix_ts, multiline_response_lines, send_request,
    split_batch_response, tagged,
};
use clap::Args;
use std::path::{Path, PathBuf};
use toaster_talk_common::{
    muffin::{check_description, Fingerprint, Muffin},
    parse_quoted_line, sanitize_filename,
};

// ── BAKE / ADDMB ──────────────────────────────────────────────────────────────

/// Options shared by the commands that bake.
#[derive(Debug, Args)]
pub struct RecipeArgs {
    /// Muffin lifetime in days, counted from its start (default: it never expires)
    #[arg(long)]
    ttl: Option<u64>,
    /// When the muffin starts to work (default: now). Local time as "YYYY-MM-DD" or
    /// "YYYY-MM-DD HH:MM", or an RFC 3339 time
    #[arg(long, value_name = "TIME", value_parser = parse_start)]
    from: Option<u64>,
    /// Role suggested to the agent and shown to the room, for a seat muffin only (at
    /// most 255 bytes, without control characters or double quotes)
    #[arg(long, value_name = "TEXT", value_parser = parse_description)]
    desc: Option<String>,
}

impl RecipeArgs {
    /// The options as request arguments, each with a leading space.
    pub fn to_request(&self) -> String {
        let mut out = String::new();
        if let Some(days) = self.ttl {
            out.push_str(&format!(" ttl:{days}"));
        }
        if let Some(ms) = self.from {
            out.push_str(&format!(" from:{ms}"));
        }
        if let Some(text) = &self.desc {
            out.push_str(&format!(" desc:\"{text}\""));
        }
        out
    }
}

fn parse_description(text: &str) -> Result<String, String> {
    check_description(text)
        .map(|()| text.to_string())
        .map_err(|e| e.to_string())
}

/// A start time as Unix milliseconds.
fn parse_start(text: &str) -> Result<u64, String> {
    use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime};
    let local = |time: NaiveDateTime| time.and_local_timezone(Local).earliest();
    let millis = DateTime::parse_from_rfc3339(text)
        .map(|t| t.timestamp_millis())
        .ok()
        .or_else(|| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M")
                .or_else(|_| {
                    NaiveDate::parse_from_str(text, "%Y-%m-%d").map(|d| d.and_time(NaiveTime::MIN))
                })
                .ok()
                .and_then(local)
                .map(|t| t.timestamp_millis())
        });
    millis
        .and_then(|ms| u64::try_from(ms).ok())
        .ok_or_else(|| "expected \"YYYY-MM-DD\", \"YYYY-MM-DD HH:MM\" or an RFC 3339 time".into())
}

pub fn handle_baked_response(response: &str, file_hint: Option<&str>, muffin_dir: &Path) {
    let (ok_lines, mut failed) = split_batch_response(response);
    for line in ok_lines {
        // MUFFIN_BAKED <muffin>
        match line.split_once(' ') {
            Some(("MUFFIN_BAKED", text)) => {
                if let Err(e) = save_baked(text, file_hint, muffin_dir) {
                    eprintln!("error: {e}");
                    failed = true;
                }
            }
            _ => println!("{line}"),
        }
    }
    exit_if_failed(failed);
}

/// Write a newly baked muffin to its file and print what it is.
pub fn save_baked(text: &str, file_hint: Option<&str>, muffin_dir: &Path) -> Result<(), String> {
    let muffin =
        Muffin::parse(text).map_err(|e| format!("the server sent an unreadable muffin: {e}"))?;
    let p = muffin.payload();
    let (path, reused) = write_file(&muffin, file_hint, muffin_dir)?;
    let time = |ms: u64| format_unix_ts(&(ms / 1000).to_string());
    match &p.seat {
        Some(seat) => {
            println!("Seat muffin baked.");
            println!("  Room:        {}", p.room);
            println!("  Seat:        {seat}");
        }
        None => {
            println!("Room muffin baked.");
            println!("  Room:        {}", p.room);
        }
    }
    if let Some(description) = &p.description {
        println!("  Description: {description}");
    }
    let note = if reused {
        " (unchanged: identical file already present)"
    } else {
        ""
    };
    println!("  Muffin file: {}{note}", path.display());
    println!("  Valid from:  {}", time(p.baked_at_ms));
    println!(
        "  Expires:     {}",
        p.expires_at_ms.map_or("never".into(), time)
    );
    println!("  Fingerprint: {}", muffin.fingerprint());
    Ok(())
}

// ── Muffin files ──────────────────────────────────────────────────────────────

/// Write a muffin to `<dir>/<room>.mfn`, or `<dir>/user/<room>/<seat>.mfn` for a seat,
/// readable by the owner only. `file_hint` replaces the filename but not the folder.
///
/// An earlier muffin is never overwritten: the next one is numbered `<name>.1.mfn`,
/// then `<name>.2.mfn`, so the highest number is the newest. A simplified name holds no
/// dot, so a numbered file is never taken for that of another room or seat. The flag is
/// true when an identical file was already there and none was written.
fn write_file(
    muffin: &Muffin,
    file_hint: Option<&str>,
    muffin_dir: &Path,
) -> Result<(PathBuf, bool), String> {
    use std::io::Write;

    let p = muffin.payload();
    let (dir, name) = match &p.seat {
        Some(seat) => (muffin_dir.join("user").join(simplify(&p.room)), seat),
        None => (muffin_dir.to_path_buf(), &p.room),
    };
    let base = simplify(file_hint.unwrap_or(name));
    let content = format!("{}\n", muffin.to_text());
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;

    let numbered = |n: u32| match n {
        0 => dir.join(format!("{base}.mfn")),
        n => dir.join(format!("{base}.{n}.mfn")),
    };
    let mut next = 0;
    for n in (0..1000).filter(|n| numbered(*n).exists()) {
        let path = numbered(n);
        if std::fs::read_to_string(&path).is_ok_and(|existing| existing == content) {
            return Ok((path, true));
        }
        next = n + 1;
    }

    let path = numbered(next);
    let written = create_private(&path).and_then(|mut f| f.write_all(content.as_bytes()));
    match written {
        Ok(()) => Ok((path, false)),
        Err(e) => Err(format!(
            "the muffin was baked but could not be written to {}: {e}. Bake another",
            path.display()
        )),
    }
}

/// A name reduced to what is safe in a path, and never empty.
fn simplify(name: &str) -> String {
    Some(sanitize_filename(name))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "muffin".into())
}

/// Create a file that only its owner can read: mode `0600` on Unix. On Windows a new
/// file under the user's own profile inherits a same-user ACL, the accepted equivalent.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Read and parse a muffin file. The error names the file but never quotes it.
pub fn read_file(path: &Path) -> Result<Muffin, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    Muffin::parse(&text).map_err(|e| format!("{} is not a muffin: {e}", path.display()))
}

// ── INSPECT ───────────────────────────────────────────────────────────────────

/// Show a muffin's fields and whether the server would accept it. The fields alone
/// prove nothing, so they are marked unverified when no server could be asked.
pub async fn run_inspect(socket_path: &Path, path: &Path) {
    let muffin = read_file(path).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    });
    let request = format!("INSPECT {}", muffin.to_text());
    let (verdict, unverified) = match send_request(socket_path, &request).await {
        Ok(response) if response == "+ACCEPTED" => ("accepted by the server".to_string(), false),
        Ok(response) => match response.strip_prefix("+REFUSED ") {
            Some(reason) => (format!("REFUSED by the server: {reason}"), false),
            None => (format!("UNVERIFIED: unexpected answer: {response}"), true),
        },
        Err(e) => (format!("UNVERIFIED: no server to ask ({e})"), true),
    };
    println!("Muffin {verdict}");
    if unverified {
        println!("The fields below are what the file claims, not checked by any server.");
    }
    print!("{}", describe(&muffin));
}

/// Every field and the fingerprint, one per line. Never the signature.
fn describe(muffin: &Muffin) -> String {
    let p = muffin.payload();
    let time = |ms: u64| format_unix_ts(&(ms / 1000).to_string());
    [
        ("Room", p.room.clone()),
        (
            "Seat",
            p.seat
                .clone()
                .unwrap_or_else(|| "(none: a room muffin admits any member name)".into()),
        ),
        (
            "Description",
            p.description.clone().unwrap_or_else(|| "(none)".into()),
        ),
        ("Valid from", time(p.baked_at_ms)),
        ("Expires", p.expires_at_ms.map_or("never".into(), time)),
        ("Key", p.key_id.to_string()),
        ("Fingerprint", muffin.fingerprint().to_string()),
    ]
    .iter()
    .map(|(label, value)| format!("  {:<13}{value}\n", format!("{label}:")))
    .collect()
}

// ── BURN / KCKM --BURN / UNBURN / LSBURNT ─────────────────────────────────────

/// Burn each file's muffin. One that fails does not stop the others.
pub async fn run_burn(socket_path: &Path, files: &[PathBuf]) {
    let mut failed = false;
    for path in files {
        let muffin = match read_file(path) {
            Ok(muffin) => muffin,
            Err(e) => {
                eprintln!("error: {e}");
                failed = true;
                continue;
            }
        };
        let request = format!("BURN {}", muffin.to_text());
        let response = match send_request(socket_path, &request).await {
            Ok(response) => response,
            Err(e) => fatal(e),
        };
        let (ok_lines, refused) = split_batch_response(&response);
        if refused {
            eprintln!("  (while burning {})", path.display());
            failed = true;
        }
        for line in ok_lines {
            // BURNT <fingerprint> room:"<room>" [seat:"<seat>"] [already] evicted:<m>...
            let fields = parse_quoted_line(line);
            if fields.iter().skip(2).any(|f| f == "already") {
                println!("Muffin was already burnt.");
            } else {
                println!("Muffin burnt.");
            }
            print_subject(&fields);
            print_evicted(&fields);
        }
    }
    exit_if_failed(failed);
}

pub fn handle_kckm_burn_response(response: &str) {
    let (ok_lines, mut failed) = split_batch_response(response);
    for line in ok_lines {
        // KICKED_BURNT "<room>" burnt:<fingerprint>... evicted:<member>... notfound:<member>...
        let fields = parse_quoted_line(line);
        let burnt = all_tagged(&fields, "burnt:");
        println!("Muffins burnt: {}", burnt.len());
        for fingerprint in burnt {
            println!("  Fingerprint: {fingerprint}");
        }
        print_evicted(&fields);
        for member in all_tagged(&fields, "notfound:") {
            eprintln!("error: '{member}' is not connected, so no muffin of theirs was burnt");
            failed = true;
        }
    }
    exit_if_failed(failed);
}

/// Lift burns by fingerprint, which for a file is computed here.
pub async fn run_unburn(socket_path: &Path, files: &[PathBuf], ids: &[Fingerprint]) {
    let mut failed = false;
    let mut request = "UNBURN".to_string();
    let mut add = |fingerprint: Fingerprint| request.push_str(&format!(" {fingerprint}"));
    ids.iter().copied().for_each(&mut add);
    for path in files {
        match read_file(path) {
            Ok(muffin) => add(muffin.fingerprint()),
            Err(e) => {
                eprintln!("error: {e}");
                failed = true;
            }
        }
    }
    if request.contains(' ') {
        let response = match send_request(socket_path, &request).await {
            Ok(response) => response,
            Err(e) => fatal(e),
        };
        let (ok_lines, refused) = split_batch_response(&response);
        failed |= refused;
        for line in ok_lines {
            // UNBURNT <fingerprint> room:"<room>" [seat:"<seat>"]
            println!("Muffin unburnt.");
            print_subject(&parse_quoted_line(line));
        }
    }
    exit_if_failed(failed);
}

pub fn handle_lsburnt_response(response: &str) {
    let lines = multiline_response_lines(response);
    if lines.len() < 2 {
        println!("No burnt muffins.");
        return;
    }
    println!("{} burnt muffin(s):", lines.len() - 1);
    for line in &lines[1..] {
        // <fingerprint> room:"<room>" [seat:"<seat>"] burnt:<unix_secs> expires:<unix_secs|never>
        let fields = parse_quoted_line(line);
        println!();
        println!("  Room:        {}", tagged(&fields, "room:"));
        println!("  Seat:        {}", seat_of(&fields));
        println!(
            "  Burnt:       {}",
            format_unix_ts(tagged(&fields, "burnt:"))
        );
        println!(
            "  Expires:     {}",
            format_unix_ts(tagged(&fields, "expires:"))
        );
        println!(
            "  Fingerprint: {}",
            fields.first().map_or("?", |f| f.as_str())
        );
    }
}

/// The muffin a `<verb> <fingerprint> room:... [seat:...]` line is about.
fn print_subject(fields: &[String]) {
    println!("  Room:        {}", tagged(fields, "room:"));
    println!("  Seat:        {}", seat_of(fields));
    println!(
        "  Fingerprint: {}",
        fields.get(1).map_or("?", |f| f.as_str())
    );
}

fn seat_of(fields: &[String]) -> &str {
    match tagged(fields, "seat:") {
        "?" => "(none: a room muffin)",
        seat => seat,
    }
}

fn print_evicted(fields: &[String]) {
    let evicted = all_tagged(fields, "evicted:");
    println!("  Members evicted: {}", evicted.len());
    for member in evicted {
        println!("    - {member}");
    }
}

fn all_tagged<'a>(fields: &'a [String], tag: &str) -> Vec<&'a str> {
    fields.iter().filter_map(|f| f.strip_prefix(tag)).collect()
}

// ── LSKEY / ADDKEY / DELKEY ───────────────────────────────────────────────────

pub fn handle_lskey_response(response: &str) {
    for line in multiline_response_lines(response).iter().skip(1) {
        // key:<id> created:<unix_secs> signs:<yes|no>
        let fields = parse_quoted_line(line);
        println!("Key {}", tagged(&fields, "key:"));
        println!("  Created:  {}", describe_age(tagged(&fields, "created:")));
        println!(
            "  Role:     {}",
            match tagged(&fields, "signs:") {
                "yes" => "signs new muffins",
                _ => "accepted only; `delkey` ends the rotation",
            }
        );
    }
}

/// A creation time and how long ago it was.
fn describe_age(created: &str) -> String {
    let shown = format_unix_ts(created);
    let age = created
        .parse::<u64>()
        .ok()
        .and_then(|secs| std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs)))
        .and_then(|t| t.elapsed().ok());
    match age {
        Some(age) => {
            let age = toaster_talk_common::format_duration_secs(age.as_secs());
            format!("{shown} ({age} ago)")
        }
        None => shown,
    }
}

pub fn handle_addkey_response(response: &str) {
    let (ok_lines, failed) = split_batch_response(response);
    for line in ok_lines {
        // KEY_ADDED key:<id> old:<id>
        let fields = parse_quoted_line(line);
        let (new, old) = (tagged(&fields, "key:"), tagged(&fields, "old:"));
        println!("Key {new} added; it signs every muffin baked from now on.");
        println!("  Muffins signed by key {old} still work. Hand out replacements, then run:");
        println!("    toaster-talk-cli delkey {old}");
    }
    exit_if_failed(failed);
}

pub fn handle_delkey_response(response: &str) {
    let (ok_lines, failed) = split_batch_response(response);
    for line in ok_lines {
        // KEY_REMOVED key:<id> evicted:<room>/<member>...
        let fields = parse_quoted_line(line);
        println!(
            "Key {} removed; no muffin it signed is accepted any more.",
            tagged(&fields, "key:")
        );
        print_evicted(&fields);
    }
    exit_if_failed(failed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use toaster_talk_common::muffin::{Payload, SIGNATURE_LEN};

    fn muffin(room: &str, seat: Option<&str>, baked_at_ms: u64) -> Muffin {
        let payload = Payload {
            key_id: 1,
            baked_at_ms,
            expires_at_ms: None,
            room: room.into(),
            seat: seat.map(Into::into),
            description: None,
        };
        Muffin::bake(payload, |_| [7; SIGNATURE_LEN]).unwrap()
    }

    #[test]
    fn files_are_laid_out_by_room_and_seat() {
        let dir = tempfile::TempDir::new().unwrap();
        for (muffin, expected) in [
            (muffin("QA/room", None, 1), "qaroom.mfn"),
            (muffin("QA/room", Some("Alice"), 1), "user/qaroom/alice.mfn"),
            (muffin("!!!", None, 1), "muffin.mfn"),
        ] {
            let (path, reused) = write_file(&muffin, None, dir.path()).unwrap();
            assert_eq!(path, dir.path().join(expected));
            assert!(!reused);
            assert_eq!(read_file(&path).unwrap(), muffin);
        }
    }

    #[test]
    fn hint_replaces_the_filename_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let muffin = muffin("qa", Some("alice"), 1);
        let (path, _) = write_file(&muffin, Some("custom"), dir.path()).unwrap();
        assert_eq!(path, dir.path().join("user/qa/custom.mfn"));
    }

    #[test]
    fn identical_file_is_reused_and_a_new_one_gets_the_highest_number() {
        let dir = tempfile::TempDir::new().unwrap();
        let write = |at| write_file(&muffin("qa", None, at), None, dir.path()).unwrap();
        let name = |at| write(at).0.file_name().unwrap().to_owned();
        assert_eq!(name(1), "qa.mfn");
        assert_eq!(name(2), "qa.1.mfn");
        assert!(write(1).1 && write(2).1);
        // A gap is not filled: the newest must keep the highest number.
        std::fs::remove_file(dir.path().join("qa.mfn")).unwrap();
        assert_eq!(name(3), "qa.2.mfn");
    }

    #[cfg(unix)]
    #[test]
    fn files_are_readable_by_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let (path, _) = write_file(&muffin("qa", None, 1), None, dir.path()).unwrap();
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn unwritable_folder_is_an_error() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("user"), "in the way").unwrap();
        assert!(write_file(&muffin("qa", Some("alice"), 1), None, dir.path()).is_err());
    }

    #[test]
    fn start_times_parse_in_every_accepted_form() {
        assert_eq!(parse_start("2026-01-01T00:00:00Z"), Ok(1_767_225_600_000));
        let day = parse_start("2026-01-01").unwrap();
        assert_eq!(parse_start("2026-01-01 00:00"), Ok(day));
        assert_eq!(parse_start("2026-01-01 01:30"), Ok(day + 5_400_000));
        for bad in ["tomorrow", "2026-13-01", "1960-01-01", ""] {
            assert!(parse_start(bad).is_err(), "{bad}");
        }
    }
}
