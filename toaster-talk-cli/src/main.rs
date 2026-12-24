mod muffins;

use clap::{Parser, Subcommand};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
/// ToasterTalk CLI — translates subcommands into wire requests sent to the
/// running toaster-talk-server over its management transport (a Unix domain
/// socket on Unix, a named pipe on Windows).
///
/// Muffin files are written and read locally by this binary; the server
/// never touches the operator's filesystem.
use toaster_talk_common::{muffin::Fingerprint, parse_quoted_line};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(windows)]
use tokio::net::windows::named_pipe::ClientOptions;
#[cfg(unix)]
use tokio::net::UnixStream;

#[derive(Debug, Parser)]
#[command(name = "toaster-talk-cli", about = "ToasterTalk management CLI")]
struct Cli {
    /// Path to the management socket on Unix, or the named pipe name on Windows
    /// (default: /run/toaster-talk/mgmt.sock on Linux, /usr/local/var/run/toaster-talk/mgmt.sock
    /// on macOS, or \\.\pipe\toaster-talk on Windows)
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Directory where muffin files are written (default: ~/.toaster-talk/muffins)
    #[arg(long, global = true)]
    muffin_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create one or more rooms, and bake a room muffin for each
    Addrm {
        /// Human-readable room name(s) (e.g. "qa-review") — one or more
        #[arg(required = true, num_args = 1..)]
        names: Vec<String>,
        /// Room TTL in days, applied to every room (default: server default)
        #[arg(long)]
        ttl: Option<u64>,
        /// Muffin filename without extension (default: derived from name);
        /// only valid when creating a single room
        #[arg(long)]
        file: Option<String>,
        /// Overwrite any named room that already exists without asking. An
        /// overwritten room gets a fresh expiry and has its connected members
        /// evicted. Muffins already baked for it keep working. Without this flag an existing room is refused: interactively you are asked
        /// to confirm each one; non-interactively the command fails.
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Refresh one or more rooms
    ///
    /// Extends the expiry to what a room created now would get by default; an expiry
    /// that is already later is kept. Connected members are unaffected. Each muffin
    /// then works until the room's new expiry or its own, whichever comes first.
    Refrm {
        /// Room name(s) to refresh — one or more
        #[arg(required = true, num_args = 1..)]
        names: Vec<String>,
    },
    /// Delete one or more rooms
    Delrm {
        /// Room name(s) to delete — one or more
        #[arg(required = true, num_args = 1..)]
        names: Vec<String>,
    },
    /// List all active rooms
    Lsrm,
    /// Get details about a specific room (including member names)
    Gtrm {
        /// Room name to inspect
        name: String,
    },
    /// Kick one or more named members from a room (does not delete the room)
    ///
    /// A kicked member can join again with the same muffin, unless you add `--burn`.
    Kckm {
        /// Also burn the muffin each member joined with, in one step. This evicts
        /// everyone who used it: for a room muffin, that may be the whole room
        #[arg(long)]
        burn: bool,
        /// Room name
        name: String,
        /// Member name(s) to kick — one or more
        #[arg(required = true, num_args = 1..)]
        members: Vec<String>,
    },
    /// Kick all members from one or more rooms (does not delete the rooms)
    Kckall {
        /// Room name(s) — one or more
        #[arg(required = true, num_args = 1..)]
        names: Vec<String>,
    },
    /// Bake another room muffin for an existing room
    ///
    /// A room muffin admits any member name. `addrm` already bakes one per room.
    Bake {
        /// Room name
        name: String,
        #[command(flatten)]
        recipe: muffins::RecipeArgs,
        /// Muffin filename without extension (default: derived from the room name)
        #[arg(long)]
        file: Option<String>,
    },
    /// Bake a seat muffin for one or more members of a room
    #[command(name = "addmb")]
    AddMember {
        /// Room name the seats belong to
        name: String,
        /// Member name(s) to authorise (1–40 chars, [a-zA-Z0-9_-]) — one or more
        #[arg(required = true, num_args = 1..)]
        members: Vec<String>,
        #[command(flatten)]
        recipe: muffins::RecipeArgs,
        /// Muffin filename without extension, written under muffins/user/<room>/
        /// (default: the member name); only valid when adding a single member
        #[arg(long)]
        file: Option<String>,
    },
    /// Show what a muffin file says, and whether the server would accept it
    ///
    /// Without a reachable server the fields are shown marked as unverified. The
    /// signature is never shown.
    Inspect {
        /// Muffin file
        file: PathBuf,
    },
    /// Burn one or more muffins: ban each and evict everyone who joined with it
    ///
    /// Only the muffin itself is banned. Someone who holds another valid one can join
    /// with that, and a replacement baked for the same seat works.
    Burn {
        /// Muffin file(s) — one or more
        #[arg(required = true, num_args = 1..)]
        files: Vec<PathBuf>,
    },
    /// Lift the burn on one or more muffins
    Unburn {
        /// Muffin file(s)
        #[arg(required_unless_present = "ids", conflicts_with = "ids")]
        files: Vec<PathBuf>,
        /// Fingerprint(s), as `lsburnt` shows them, in place of files
        #[arg(long = "id", value_name = "FINGERPRINT", num_args = 1..)]
        ids: Vec<Fingerprint>,
    },
    /// List burnt muffins
    #[command(name = "lsburnt")]
    ListBurnt {
        /// Only those for this room, whether or not it still exists
        room: Option<String>,
    },
    /// List the keys whose muffins the server accepts, and which one signs
    #[command(name = "lskey")]
    ListKeys,
    /// Start a key rotation: add a key, which signs every muffin from now on
    ///
    /// Existing muffins keep working until `delkey` removes the key that signed them.
    /// Refused while an earlier rotation is unfinished.
    #[command(name = "addkey")]
    AddKey,
    /// End a key rotation: remove a key, so that no muffin it signed is accepted
    ///
    /// Members who joined with one of its muffins are evicted. Refused for the key
    /// that signs.
    #[command(name = "delkey")]
    DeleteKey {
        /// Key identifier, as `lskey` shows it
        id: u8,
    },
    /// Dump a read-only YAML snapshot of the server's live in-memory state
    /// (rooms, members, inboxes, sessions) for diagnosing stuck deliveries.
    /// Output is YAML — pipe to `yq` for analysis.
    Dump,
    /// Trigger a live configuration + room-store reload (TDD 8.17) — the same
    /// effect as `systemctl reload` (SIGHUP) on Unix, and the only reload
    /// trigger on Windows. Blocks until the reload has actually been applied.
    Reload,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    let socket_path = cli.socket.unwrap_or_else(default_socket);
    let muffin_dir = cli.muffin_dir.unwrap_or_else(default_muffin_dir);

    match &cli.command {
        Command::Addrm {
            names,
            ttl,
            file,
            force,
        } => {
            require_single_for_file(file.as_deref(), names.len());
            run_addrm(
                &socket_path,
                &muffin_dir,
                names,
                *ttl,
                file.as_deref(),
                *force,
            )
            .await;
        }
        Command::Refrm { names } => {
            let req = batch_request("REFRM", &[], names);
            match send_request(&socket_path, &req).await {
                Ok(response) => handle_refresh_response(&response),
                Err(e) => fatal(e),
            }
        }
        Command::Delrm { names } => {
            let req = batch_request("DELRM", &[], names);
            match send_request(&socket_path, &req).await {
                Ok(response) => handle_delrm_response(&response),
                Err(e) => fatal(e),
            }
        }
        Command::Lsrm => match send_request(&socket_path, "LSRM").await {
            Ok(response) => handle_lsrm_response(&response),
            Err(e) => fatal(e),
        },
        Command::Gtrm { name } => {
            let req = format!("GTRM \"{name}\"");
            match send_request(&socket_path, &req).await {
                Ok(response) => handle_gtrm_response(&response),
                Err(e) => fatal(e),
            }
        }
        Command::Kckm {
            burn: true,
            name,
            members,
        } => {
            let req = batch_request("KCKM_BURN", &[name], members);
            match send_request(&socket_path, &req).await {
                Ok(response) => muffins::handle_kckm_burn_response(&response),
                Err(e) => fatal(e),
            }
        }
        Command::Kckm {
            burn: false,
            name,
            members,
        } => {
            let mut req = format!("KCKM \"{name}\"");
            for member in members {
                req.push_str(&format!(" \"{member}\""));
            }
            match send_request(&socket_path, &req).await {
                Ok(response) => handle_kckm_response(&response),
                Err(e) => fatal(e),
            }
        }
        Command::Kckall { names } => {
            let req = batch_request("KCKALL", &[], names);
            match send_request(&socket_path, &req).await {
                Ok(response) => handle_kckall_response(&response),
                Err(e) => fatal(e),
            }
        }
        Command::Bake { name, recipe, file } => {
            let req = format!("BAKE \"{name}\"{}", recipe.to_request());
            match send_request(&socket_path, &req).await {
                Ok(response) => {
                    muffins::handle_baked_response(&response, file.as_deref(), &muffin_dir)
                }
                Err(e) => fatal(e),
            }
        }
        Command::AddMember {
            name,
            members,
            recipe,
            file,
        } => {
            require_single_for_file(file.as_deref(), members.len());
            let mut req = batch_request("ADDMB", &[name], members);
            req.push_str(&recipe.to_request());
            match send_request(&socket_path, &req).await {
                Ok(response) => {
                    muffins::handle_baked_response(&response, file.as_deref(), &muffin_dir)
                }
                Err(e) => fatal(e),
            }
        }
        Command::Inspect { file } => muffins::run_inspect(&socket_path, file).await,
        Command::Burn { files } => muffins::run_burn(&socket_path, files).await,
        Command::Unburn { files, ids } => muffins::run_unburn(&socket_path, files, ids).await,
        Command::ListBurnt { room } => {
            let req = batch_request("LSBURNT", &[], room.as_slice());
            match send_request(&socket_path, &req).await {
                Ok(response) => muffins::handle_lsburnt_response(&response),
                Err(e) => fatal(e),
            }
        }
        Command::ListKeys => match send_request(&socket_path, "LSKEY").await {
            Ok(response) => muffins::handle_lskey_response(&response),
            Err(e) => fatal(e),
        },
        Command::AddKey => match send_request(&socket_path, "ADDKEY").await {
            Ok(response) => muffins::handle_addkey_response(&response),
            Err(e) => fatal(e),
        },
        Command::DeleteKey { id } => {
            match send_request(&socket_path, &format!("DELKEY {id}")).await {
                Ok(response) => muffins::handle_delkey_response(&response),
                Err(e) => fatal(e),
            }
        }
        Command::Dump => match send_request(&socket_path, "DUMP").await {
            Ok(response) => handle_dump_response(&response),
            Err(e) => fatal(e),
        },
        Command::Reload => match send_request(&socket_path, "RELOAD").await {
            Ok(response) => handle_reload_response(&response),
            Err(e) => fatal(e),
        },
    }
}

/// Build `COMMAND "<lead>" ... "<item>" ...` with every argument double-quoted.
fn batch_request(command: &str, lead: &[&String], items: &[String]) -> String {
    let mut req = command.to_string();
    for arg in lead.iter().copied().chain(items.iter()) {
        req.push_str(&format!(" \"{arg}\""));
    }
    req
}

/// `--file` names one muffin file, so it cannot be applied to several items.
fn require_single_for_file(file: Option<&str>, count: usize) {
    if file.is_some() && count > 1 {
        eprintln!("error: --file names a single muffin file and cannot be used with {count} names");
        std::process::exit(2);
    }
}

/// Split a (possibly multi-line) mgmt response into its per-item lines, printing
/// each `-` failure line as it is met. Returns the `+` lines and whether any
/// item failed; the caller finishes by calling `exit_if_failed`.
fn split_batch_response(response: &str) -> (Vec<&str>, bool) {
    let mut ok_lines = Vec::new();
    let mut failed = false;
    for line in response.lines().filter(|l| !l.is_empty()) {
        if let Some(msg) = line.strip_prefix('-') {
            eprintln!("Server error: {msg}");
            failed = true;
        } else {
            ok_lines.push(line.strip_prefix('+').unwrap_or(line));
        }
    }
    (ok_lines, failed)
}

/// The value of the first `<tag><value>` field, or `?` when there is none.
fn tagged<'a>(fields: &'a [String], tag: &str) -> &'a str {
    fields
        .iter()
        .find_map(|f| f.strip_prefix(tag))
        .unwrap_or("?")
}

fn exit_if_failed(failed: bool) {
    if failed {
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
fn default_socket() -> PathBuf {
    // Matches RUN_DIR in the Makefile's _install-macos recipe: NOT /run, which
    // macOS clears on every boot with no systemd RuntimeDirectory= equivalent.
    PathBuf::from("/usr/local/var/run/toaster-talk/mgmt.sock")
}
#[cfg(all(unix, not(target_os = "macos")))]
fn default_socket() -> PathBuf {
    PathBuf::from("/run/toaster-talk/mgmt.sock")
}
#[cfg(windows)]
fn default_socket() -> PathBuf {
    PathBuf::from(r"\\.\pipe\toaster-talk")
}

fn default_muffin_dir() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".toaster-talk/muffins")
}

fn fatal(msg: String) -> ! {
    eprintln!("error: {msg}");
    eprintln!("Is toaster-talk-server running? {}", server_status_hint());
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn server_status_hint() -> &'static str {
    "(sudo launchctl list | grep toaster-talk)"
}
#[cfg(all(unix, not(target_os = "macos")))]
fn server_status_hint() -> &'static str {
    "(systemctl status toaster-talk)"
}
#[cfg(windows)]
fn server_status_hint() -> &'static str {
    "(check with: Get-Service ToasterTalk)"
}

/// Open the management transport: a Unix domain socket on Unix, a named pipe on
/// Windows. Kept separate from `send_request` so the retry-on-busy loop needed
/// only on Windows (`ERROR_PIPE_BUSY`) doesn't leak into the shared protocol code.
#[cfg(unix)]
async fn connect(socket_path: &Path) -> Result<UnixStream, String> {
    UnixStream::connect(socket_path)
        .await
        .map_err(|e| format!("could not connect to {}: {e}", socket_path.display()))
}

#[cfg(windows)]
async fn connect(
    pipe_path: &Path,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, String> {
    let pipe_name = pipe_path.to_string_lossy().into_owned();
    // ERROR_PIPE_BUSY (231): a server is listening but every instance is
    // momentarily taken — the mgmt listener always keeps one spare instance ready
    // (see toaster-talk-server::mgmt::run_mgmt_listener), so this clears within a
    // request or two. Retry briefly instead of failing the call outright.
    const ERROR_PIPE_BUSY: i32 = 231;
    const MAX_ATTEMPTS: u32 = 20;
    let mut last_err = None;
    for _ in 0..MAX_ATTEMPTS {
        match ClientOptions::new().open(&pipe_name) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                last_err = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(e) => return Err(format!("could not connect to {pipe_name}: {e}")),
        }
    }
    Err(format!(
        "could not connect to {pipe_name}: still busy after {MAX_ATTEMPTS} attempts ({})",
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

async fn send_request(socket_path: &Path, request: &str) -> Result<String, String> {
    let stream = connect(socket_path).await?;

    let (reader, mut writer) = tokio::io::split(stream);

    writer
        .write_all(format!("{request}\r\n").as_bytes())
        .await
        .map_err(|e| format!("write error: {e}"))?;
    writer
        .flush()
        .await
        .map_err(|e| format!("flush error: {e}"))?;

    let mut lines = BufReader::new(reader).lines();
    let mut response_lines = Vec::new();
    loop {
        match lines.next_line().await {
            Ok(Some(l)) => response_lines.push(l.trim_end_matches('\r').to_string()),
            Ok(None) => break,
            Err(e) => return Err(format!("read error: {e}")),
        }
    }

    Ok(response_lines.join("\n"))
}

// ── ADDRM ─────────────────────────────────────────────────────────────────────

/// `addrm`: send one batch `ADDRM` (or `ADDRM_FORCE` with `--force`), then deal
/// with each name the server refused as already existing — one at a time,
/// asking the operator on a TTY and failing otherwise. A declined or refused
/// overwrite skips that room only; the rest of the batch is unaffected, and the
/// command exits non-zero because that room was not (re)created.
async fn run_addrm(
    socket_path: &Path,
    muffin_dir: &Path,
    names: &[String],
    ttl: Option<u64>,
    file_hint: Option<&str>,
    force: bool,
) {
    let verb = if force { "ADDRM_FORCE" } else { "ADDRM" };
    let response = match send_request(socket_path, &addrm_request(verb, names, ttl)).await {
        Ok(r) => r,
        Err(e) => fatal(e),
    };
    let (mut failed, existing) = handle_addrm_response(&response, file_hint, muffin_dir);

    let interactive = std::io::stdin().is_terminal();
    for name in existing {
        if !interactive {
            eprintln!(
                "error: room '{name}' already exists; not overwritten \
                 (re-run with --force to overwrite it, which evicts its members)"
            );
            failed = true;
            continue;
        }
        if !confirm_overwrite(&name) {
            println!("Skipped '{name}': room already exists and was not overwritten.");
            failed = true;
            continue;
        }
        let req = addrm_request("ADDRM_FORCE", std::slice::from_ref(&name), ttl);
        match send_request(socket_path, &req).await {
            Ok(r) => failed |= handle_addrm_response(&r, file_hint, muffin_dir).0,
            Err(e) => fatal(e),
        }
    }
    exit_if_failed(failed);
}

fn addrm_request(verb: &str, names: &[String], ttl: Option<u64>) -> String {
    let mut req = batch_request(verb, &[], names);
    if let Some(t) = ttl {
        req.push_str(&format!(" TTL {t}"));
    }
    req
}

/// Ask on the terminal whether to overwrite an existing room. Default is No:
/// anything but `y`/`yes` (including EOF or a read error) declines.
fn confirm_overwrite(name: &str) -> bool {
    eprint!("Room '{name}' exists; overwrite (resets its expiry, evicts its members)? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    match std::io::stdin().read_line(&mut answer) {
        Ok(_) => matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        Err(_) => false,
    }
}

/// The room name in a `ROOM_EXISTS "<name>" ...` failure line (bare, or with a
/// batch `<name>: ` label in front). Room names hold no space or `"`, so the
/// `ROOM_EXISTS "` marker cannot occur inside a label.
fn room_exists_name(msg: &str) -> Option<String> {
    let at = msg.find("ROOM_EXISTS \"")?;
    parse_quoted_line(&msg[at..]).get(1).cloned()
}

/// Print the outcome of each `ADDRM`/`ADDRM_FORCE` response line, writing a
/// muffin file per created room. Returns whether any line was a failure other
/// than "room exists", and the names the server refused as already existing
/// (left for the caller to confirm or refuse).
fn handle_addrm_response(
    response: &str,
    file_hint: Option<&str>,
    muffin_dir: &Path,
) -> (bool, Vec<String>) {
    let mut failed = false;
    let mut existing = Vec::new();
    for line in response.lines().filter(|l| !l.is_empty()) {
        if let Some(err) = line.strip_prefix('-') {
            match room_exists_name(err) {
                Some(name) => existing.push(name),
                None => {
                    eprintln!("Server error: {err}");
                    failed = true;
                }
            }
            continue;
        }
        let msg = line.strip_prefix('+').unwrap_or(line);
        // ROOM_CREATED "<name>" <muffin> <expires_unix> [replaced evicted:<n>]
        let fields = parse_quoted_line(msg);
        if fields.first().map(|s| s.as_str()) == Some("ROOM_CREATED") && fields.len() >= 4 {
            if fields.get(4).map(|s| s.as_str()) == Some("replaced") {
                println!(
                    "Room overwritten: {} member(s) evicted.",
                    tagged(&fields, "evicted:")
                );
            } else {
                println!("Room created.");
            }
            println!("  Name:        {}", fields[1]);
            println!("  Expires:     {}", format_unix_ts(&fields[3]));
            if let Err(e) = muffins::save_baked(&fields[2], file_hint, muffin_dir) {
                eprintln!("error: {e}");
                failed = true;
            }
        } else {
            println!("{msg}");
        }
    }
    (failed, existing)
}

// ── REFRM ─────────────────────────────────────────────────────────────────────

fn handle_refresh_response(response: &str) {
    let (ok_lines, failed) = split_batch_response(response);
    for msg in ok_lines {
        // ROOM_REFRESHED "<room>" expires:<ts> was:<ts>
        let fields = parse_quoted_line(msg);
        if fields.first().map(|s| s.as_str()) != Some("ROOM_REFRESHED") || fields.len() < 4 {
            println!("{msg}");
            continue;
        }
        println!("Room refreshed.");
        println!("  Name:       {}", fields[1]);
        let (expires, was) = (tagged(&fields, "expires:"), tagged(&fields, "was:"));
        if expires == was {
            println!("  Expires:    {} (unchanged)", format_unix_ts(expires));
        } else {
            println!(
                "  Expires:    {} (was {})",
                format_unix_ts(expires),
                format_unix_ts(was)
            );
        }
    }
    exit_if_failed(failed);
}

// ── DELRM ─────────────────────────────────────────────────────────────────────

fn handle_delrm_response(response: &str) {
    let (ok_lines, failed) = split_batch_response(response);
    for msg in ok_lines {
        // ROOM_DELETED "<name>" evicted:<count>
        let fields = parse_quoted_line(msg);
        if fields.first().map(|s| s.as_str()) == Some("ROOM_DELETED") {
            println!(
                "Room deleted: {}",
                fields.get(1).map(|s| s.as_str()).unwrap_or("?")
            );
            for field in &fields[1..] {
                if let Some(n) = field.strip_prefix("evicted:") {
                    println!("  Members evicted: {n}");
                }
            }
        } else {
            println!("{msg}");
        }
    }
    exit_if_failed(failed);
}

// ── LSRM ──────────────────────────────────────────────────────────────────────

fn handle_lsrm_response(response: &str) {
    let lines = multiline_response_lines(response);
    let first = lines[0];

    if let Some(count_str) = first.strip_prefix('*') {
        let count: usize = match count_str.trim().parse() {
            Ok(n) => n,
            Err(_) => {
                eprintln!(
                    "error: malformed server response (expected room count, got {:?})",
                    count_str.trim()
                );
                std::process::exit(1);
            }
        };
        if count == 0 {
            println!("No active rooms.");
            return;
        }
        println!("{count} active room(s):\n");
        for line in &lines[1..] {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let raw = fields.first().copied().unwrap_or("?");
            let name = raw.trim_matches('"');
            let created = fields
                .iter()
                .find_map(|f| f.strip_prefix("created:"))
                .unwrap_or("?");
            let expires = fields
                .iter()
                .find_map(|f| f.strip_prefix("expires:"))
                .unwrap_or("?");
            let members = fields
                .iter()
                .find_map(|f| f.strip_prefix("members:"))
                .unwrap_or("?");
            println!("  {name}");
            println!("    Created:  {}", format_unix_ts(created));
            println!("    Expires:  {}", format_unix_ts(expires));
            println!("    Members:  {members}");
        }
    } else {
        println!("{response}");
    }
}

// ── GTRM ──────────────────────────────────────────────────────────────────────

fn handle_gtrm_response(response: &str) {
    let lines = multiline_response_lines(response);
    let first = lines[0];

    if let Some(rest) = first.strip_prefix("+ROOM ") {
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let raw_name = fields.first().copied().unwrap_or("?");
        let name = raw_name.trim_matches('"');
        let created = fields
            .iter()
            .find_map(|f| f.strip_prefix("created:"))
            .unwrap_or("?");
        let expires = fields
            .iter()
            .find_map(|f| f.strip_prefix("expires:"))
            .unwrap_or("?");
        let members_count = fields
            .iter()
            .find_map(|f| f.strip_prefix("members:"))
            .unwrap_or("0");

        println!("Room: {name}");
        println!("  Created:  {}", format_unix_ts(created));
        println!("  Expires:  {}", format_unix_ts(expires));
        println!("  Members:  {members_count}");

        let member_lines: Vec<&str> = lines[1..]
            .iter()
            .copied()
            .filter(|l| !l.is_empty())
            .collect();
        if !member_lines.is_empty() {
            println!("  Member names:");
            for member in member_lines {
                println!("    - {member}");
            }
        }
    } else {
        println!("{response}");
    }
}

// ── KCKM ──────────────────────────────────────────────────────────────────────

fn handle_kckm_response(response: &str) {
    if let Some(msg) = response.strip_prefix('+') {
        // +KICKED "<room>" kicked:<member> [kicked:<member> ...] [notfound:<member> ...]
        let fields = parse_quoted_line(msg);
        if fields.first().map(|s| s.as_str()) == Some("KICKED") {
            let kicked: Vec<&str> = fields
                .iter()
                .filter_map(|f| f.strip_prefix("kicked:"))
                .collect();
            let not_found: Vec<&str> = fields
                .iter()
                .filter_map(|f| f.strip_prefix("notfound:"))
                .collect();
            if kicked.len() == 1 && not_found.is_empty() {
                println!("Member kicked: {}", kicked[0]);
            } else {
                println!("Members kicked ({}): {}", kicked.len(), kicked.join(", "));
            }
            if !not_found.is_empty() {
                println!("Not found ({}): {}", not_found.len(), not_found.join(", "));
            }
        } else {
            println!("{msg}");
        }
    } else if let Some(msg) = response.strip_prefix('-') {
        eprintln!("Server error: {msg}");
        std::process::exit(1);
    } else {
        println!("{response}");
    }
}

// ── KCKALL ────────────────────────────────────────────────────────────────────

fn handle_kckall_response(response: &str) {
    let (ok_lines, failed) = split_batch_response(response);
    for msg in ok_lines {
        // KICKED_ALL "<room>" evicted:N
        let fields = parse_quoted_line(msg);
        if fields.first().map(|s| s.as_str()) == Some("KICKED_ALL") {
            let count = fields
                .iter()
                .find_map(|f| f.strip_prefix("evicted:"))
                .unwrap_or("?");
            println!(
                "All members kicked: {}",
                fields.get(1).map(|s| s.as_str()).unwrap_or("?")
            );
            println!("  Members evicted: {count}");
        } else {
            println!("{msg}");
        }
    }
    exit_if_failed(failed);
}

// ── DUMP ──────────────────────────────────────────────────────────────────────

/// Print the YAML diagnostic body verbatim so it can be piped to `yq`. The
/// server response is a `+DUMP` header line followed by the YAML body; only the
/// body is printed (the header is stripped).
fn handle_dump_response(response: &str) {
    let lines = multiline_response_lines(response);
    if lines[0].trim() == "+DUMP" {
        for line in &lines[1..] {
            println!("{line}");
        }
    } else {
        // Unexpected shape — print as-is rather than silently swallowing.
        println!("{response}");
    }
}

// ── RELOAD ────────────────────────────────────────────────────────────────────

fn handle_reload_response(response: &str) {
    if response.trim() == "+RELOADED" {
        println!("Configuration and room store reloaded.");
    } else if let Some(msg) = response.strip_prefix('-') {
        eprintln!("Server error: {msg}");
        std::process::exit(1);
    } else {
        println!("{response}");
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Split a multi-line server response into its lines, handling the shared
/// preamble for the list handlers (M-R4-C06): exit on an empty
/// response or a server-error (`-`) first line. Returns the lines on success.
fn multiline_response_lines(response: &str) -> Vec<&str> {
    let lines: Vec<&str> = response.lines().collect();
    if lines.is_empty() {
        eprintln!("error: empty response from server");
        std::process::exit(1);
    }
    if let Some(msg) = lines[0].strip_prefix('-') {
        eprintln!("Server error: {msg}");
        std::process::exit(1);
    }
    lines
}

/// Convert a raw Unix timestamp string (e.g. "1749340800") to a human-readable
/// local-timezone date/time string (e.g. "2025-06-08 14:30 +0200"). Non-numeric
/// values are returned unchanged so callers need not special-case missing/unknown
/// fields.
fn format_unix_ts(raw: &str) -> String {
    use chrono::{DateTime, Local, TimeZone};
    match raw.trim().parse::<i64>() {
        Ok(secs) => Local
            .timestamp_opt(secs, 0)
            .single()
            .map(|dt: DateTime<Local>| dt.format("%Y-%m-%d %H:%M %z").to_string())
            .unwrap_or_else(|| raw.to_string()),
        Err(_) => raw.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_room_exists_name_bare_and_batch_labelled() {
        assert_eq!(
            room_exists_name("ROOM_EXISTS \"qa\" room already exists; ...").as_deref(),
            Some("qa")
        );
        assert_eq!(
            room_exists_name("qa: ROOM_EXISTS \"qa\" room already exists").as_deref(),
            Some("qa")
        );
        assert_eq!(room_exists_name("room limit reached"), None);
    }

    #[test]
    fn test_format_unix_ts_looks_like_date() {
        // Result is local-timezone dependent, so just verify the shape.
        let result = format_unix_ts("1767225600");
        assert!(
            !result.chars().all(|c| c.is_ascii_digit()),
            "must not be a raw integer"
        );
        // Expect "YYYY-MM-DD HH:MM ±HHMM"
        assert!(result.contains('-'), "must contain date separators");
        assert!(
            result.contains('+') || result.contains('-'),
            "must contain a UTC offset"
        );
    }

    #[test]
    fn test_format_unix_ts_passthrough_non_numeric() {
        assert_eq!(format_unix_ts("?"), "?");
        assert_eq!(format_unix_ts("unknown"), "unknown");
    }
}
