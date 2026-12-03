mod cookies;
mod icloud;
mod proto;
mod session;

use anyhow::{bail, Context, Result};
use chrono::{NaiveDate, Utc};
use clap::{Parser, Subcommand};
use cookies::{has_webauth_cookie, parse_netscape_file};
use icloud::{ICloudClient, NoteItem, DEFAULT_SETUP_URL};
use serde_json::{json, Value};
use session::{default_session_path, delete_session, load_session, save_session, SessionFile};
use std::path::{Path, PathBuf};

const TOP_HELP: &str = "\
apple-notes-web-cli: read and search your Apple Notes from the terminal via iCloud web.
Unofficial (not affiliated with Apple). Reuses your icloud.com browser session; no Mac required.
Read-only: never modifies, creates, or deletes notes.

FIRST-TIME SETUP (sign in at https://www.icloud.com/notes, export cookies.txt):
  apple-notes-web-cli auth cookies cookies.txt
  apple-notes-web-cli auth status
The session is saved to a private 0600 file in your config directory
(override with --session-file PATH or APPLE_NOTES_SESSION_FILE).

COMMANDS:
  Sign in
    auth cookies FILE       Import a Netscape cookies.txt exported from icloud.com
    auth status             Validate the saved iCloud session (never prints cookies)
    auth keepalive          Revalidate and save rotated iCloud cookies (for cron)
    auth export             Print portable session JSON to move to another machine
    auth import FILE        Import a session JSON file created by 'auth export'
    auth logout             Delete the saved session file
  Read (never changes your notes)
    folders                 List private and shared iCloud Notes folders
    list                    List notes newest first (filter by folder, shared, or date)
    search QUERY            Search notes by title, snippet, or decoded body text
    read NOTE_ID            Show one note's full decoded text and metadata

EXAMPLES:
  apple-notes-web-cli auth cookies ~/Downloads/icloud-cookies.txt
  apple-notes-web-cli list --limit 10
  apple-notes-web-cli list --shared --json
  apple-notes-web-cli search \"Trader Joe\" --limit 5
  apple-notes-web-cli read NOTE_ID --json";

#[derive(Parser, Debug)]
#[command(
    name = "apple-notes-web-cli",
    version,
    about = "Read and search Apple Notes via your iCloud web session",
    override_help = TOP_HELP,
    arg_required_else_help = true
)]
struct Cli {
    /// Path to the saved session JSON file [default: ~/.config/apple-notes-web-cli/session.json]
    #[arg(long, global = true, env = "APPLE_NOTES_SESSION_FILE")]
    session_file: Option<PathBuf>,

    /// Override the iCloud setup base URL (for testing)
    #[arg(long, global = true, env = "APPLE_NOTES_SETUP_URL", hide = true)]
    setup_url: Option<String>,

    /// Print machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Manage the saved iCloud web session
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli auth cookies cookies.txt\n  apple-notes-web-cli auth status --json\n  apple-notes-web-cli auth keepalive --quiet"
    )]
    Auth {
        #[command(subcommand)]
        action: AuthCommand,
    },

    /// List private and shared iCloud Notes folders
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli folders\n  apple-notes-web-cli folders --shared --json"
    )]
    Folders {
        /// Only include shared folders
        #[arg(long)]
        shared: bool,
    },

    /// List notes newest first
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli list --limit 10\n  apple-notes-web-cli list --folder \"Groceries\" --limit 20\n  apple-notes-web-cli list --shared --since 2026-12-01 --json"
    )]
    List {
        /// Filter to a folder name (case-insensitive substring match)
        #[arg(long)]
        folder: Option<String>,

        /// Only include shared notes
        #[arg(long)]
        shared: bool,

        /// Only include notes modified on or after YYYY-MM-DD
        #[arg(long)]
        since: Option<String>,

        /// Maximum number of notes to return (default: 20)
        #[arg(long, default_value_t = 20)]
        limit: usize,

        /// Include full decoded note body in output
        #[arg(long)]
        include_body: bool,
    },

    /// Search notes by title, snippet, or decoded body text
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli search \"Trader Joe\"\n  apple-notes-web-cli search \"packing\" --shared --limit 5 --json"
    )]
    Search {
        /// Case-insensitive search query
        query: String,

        /// Filter to a folder name (case-insensitive substring match)
        #[arg(long)]
        folder: Option<String>,

        /// Only search shared notes
        #[arg(long)]
        shared: bool,

        /// Maximum number of matching notes to return (default: 20)
        #[arg(long, default_value_t = 20)]
        limit: usize,

        /// Include full decoded note body in output
        #[arg(long)]
        include_body: bool,
    },

    /// Show one note's full decoded text and metadata
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli read NOTE_RECORD_ID\n  apple-notes-web-cli read NOTE_RECORD_ID --json"
    )]
    Read {
        /// Note record ID from `list` or `search`
        note_id: String,
    },
}

#[derive(Subcommand, Debug)]
enum AuthCommand {
    /// Import a Netscape cookies.txt exported from icloud.com
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli auth cookies ~/Downloads/icloud-cookies.txt\n  apple-notes-web-cli auth cookies cookies.txt --no-verify"
    )]
    Cookies {
        /// Path to a Netscape cookies.txt file exported from icloud.com
        file: PathBuf,

        /// Save cookies without calling iCloud to validate them
        #[arg(long)]
        no_verify: bool,
    },

    /// Check whether the saved iCloud session is valid (never prints cookies)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli auth status\n  apple-notes-web-cli auth status --json"
    )]
    Status,

    /// Revalidate the session and persist any rotated cookies (for cron)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli auth keepalive\n  apple-notes-web-cli auth keepalive --quiet"
    )]
    Keepalive {
        /// Suppress stdout on success (errors still print to stderr)
        #[arg(long)]
        quiet: bool,
    },

    /// Export the saved session JSON to move it to another machine
    #[command(after_help = "Examples:\n  apple-notes-web-cli auth export > session.json")]
    Export,

    /// Import a session JSON file created by `auth export`
    #[command(after_help = "Examples:\n  apple-notes-web-cli auth import session.json")]
    Import {
        /// Path to a session JSON file created by `auth export`
        file: PathBuf,
    },

    /// Delete the saved session file
    #[command(after_help = "Examples:\n  apple-notes-web-cli auth logout")]
    Logout,
}

fn run(cli: Cli) -> Result<()> {
    let session_path = cli.session_file.unwrap_or_else(default_session_path);
    let as_json = cli.json;

    match cli.command {
        Commands::Auth { action } => handle_auth(action, &session_path, cli.setup_url, as_json),
        Commands::Folders { shared } => {
            let mut sess = load_session(&session_path)?;
            if let Some(ref u) = cli.setup_url {
                sess.setup_url = Some(u.clone());
            }
            let client = ICloudClient::new()?;
            let (folders, _) = client.fetch_all(&mut sess, !shared, true)?;
            let _ = save_session(&session_path, &sess);

            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "folders": folders }))?
                );
            } else if folders.is_empty() {
                println!("(no folders found)");
            } else {
                for f in folders {
                    let tag = if f.shared { " [shared]" } else { "" };
                    println!("{}  {}{}", f.id, f.name, tag);
                }
            }
            Ok(())
        }
        Commands::List {
            folder,
            shared,
            since,
            limit,
            include_body,
        } => {
            let since_ms = parse_since_date(since.as_deref())?;
            let mut sess = load_session(&session_path)?;
            if let Some(ref u) = cli.setup_url {
                sess.setup_url = Some(u.clone());
            }
            let client = ICloudClient::new()?;
            let (_, mut notes) = client.fetch_all(&mut sess, !shared, true)?;
            let _ = save_session(&session_path, &sess);

            filter_notes(&mut notes, folder.as_deref(), shared, since_ms);
            notes.truncate(limit);
            if !include_body {
                for n in &mut notes {
                    n.body = None;
                }
            }
            print_notes(&notes, as_json)
        }
        Commands::Search {
            query,
            folder,
            shared,
            limit,
            include_body,
        } => {
            let q = query.trim().to_ascii_lowercase();
            if q.is_empty() {
                bail!("search query cannot be empty");
            }
            let mut sess = load_session(&session_path)?;
            if let Some(ref u) = cli.setup_url {
                sess.setup_url = Some(u.clone());
            }
            let client = ICloudClient::new()?;
            let (_, mut notes) = client.fetch_all(&mut sess, !shared, true)?;
            let _ = save_session(&session_path, &sess);

            filter_notes(&mut notes, folder.as_deref(), shared, None);
            notes.retain(|n| {
                n.title.to_ascii_lowercase().contains(&q)
                    || n.snippet.to_ascii_lowercase().contains(&q)
                    || n.body
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&q)
            });
            notes.truncate(limit);
            if !include_body {
                for n in &mut notes {
                    n.body = None;
                }
            }
            print_notes(&notes, as_json)
        }
        Commands::Read { note_id } => {
            let mut sess = load_session(&session_path)?;
            if let Some(ref u) = cli.setup_url {
                sess.setup_url = Some(u.clone());
            }
            let client = ICloudClient::new()?;
            let (_, notes) = client.fetch_all(&mut sess, true, true)?;
            let _ = save_session(&session_path, &sess);

            let Some(note) = notes.into_iter().find(|n| n.id == note_id) else {
                bail!("note not found: {note_id}");
            };

            if as_json {
                println!("{}", serde_json::to_string_pretty(&note)?);
            } else {
                println!("# {}", note.title);
                let mut meta = Vec::new();
                if let Some(ref f) = note.folder_name {
                    meta.push(format!("Folder: {f}"));
                }
                if note.shared {
                    meta.push("Shared".to_string());
                }
                if let Some(ref m) = note.modified_at_et {
                    meta.push(format!("Modified: {m}"));
                }
                if !meta.is_empty() {
                    println!("_{}_", meta.join(" | "));
                }
                println!();
                if note.locked {
                    println!("(This note is password-protected in Apple Notes.)");
                } else if let Some(ref body) = note.body {
                    println!("{body}");
                } else {
                    println!("{}", note.snippet);
                }
            }
            Ok(())
        }
    }
}

fn handle_auth(
    action: AuthCommand,
    session_path: &Path,
    setup_url: Option<String>,
    as_json: bool,
) -> Result<()> {
    match action {
        AuthCommand::Cookies { file, no_verify } => {
            let cookies = parse_netscape_file(&file)?;
            let has_auth = has_webauth_cookie(&cookies);
            let mut sess = SessionFile {
                version: 1,
                updated_at: Utc::now().to_rfc3339(),
                setup_url: setup_url.or_else(|| Some(DEFAULT_SETUP_URL.to_string())),
                ckdatabasews_url: None,
                apple_id: None,
                full_name: None,
                dsid: None,
                cookies,
            };

            let validated = if no_verify {
                None
            } else {
                let client = ICloudClient::new()?;
                Some(client.validate(&mut sess)?)
            };

            save_session(session_path, &sess)?;

            let out = json!({
                "saved": true,
                "session_file": session_path.display().to_string(),
                "cookie_count": sess.cookies.len(),
                "has_webauth_cookie": has_auth,
                "verified": validated.is_some(),
                "apple_id": sess.apple_id,
                "full_name": sess.full_name,
            });
            if as_json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "Saved {} iCloud cookies to {}{}",
                    sess.cookies.len(),
                    session_path.display(),
                    sess.apple_id
                        .as_deref()
                        .map(|a| format!(" (signed in as {a})"))
                        .unwrap_or_default()
                );
            }
            Ok(())
        }
        AuthCommand::Status => {
            let mut sess = load_session(session_path)?;
            if let Some(u) = setup_url {
                sess.setup_url = Some(u);
            }
            let client = ICloudClient::new()?;
            let res = client.validate(&mut sess)?;
            let _ = save_session(session_path, &sess);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "authenticated: true{}",
                    res.apple_id
                        .as_deref()
                        .map(|a| format!(" ({a})"))
                        .unwrap_or_default()
                );
            }
            Ok(())
        }
        AuthCommand::Keepalive { quiet } => {
            let mut sess = load_session(session_path)?;
            if let Some(u) = setup_url {
                sess.setup_url = Some(u);
            }
            let client = ICloudClient::new()?;
            let res = client.validate(&mut sess)?;
            save_session(session_path, &sess)?;
            if !quiet {
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    println!("session valid (rotated {} cookie(s))", res.cookies_rotated);
                }
            }
            Ok(())
        }
        AuthCommand::Export => {
            let sess = load_session(session_path)?;
            eprintln!("Warning: output contains live iCloud session cookies; store privately.");
            println!("{}", serde_json::to_string_pretty(&sess)?);
            Ok(())
        }
        AuthCommand::Import { file } => {
            let raw = std::fs::read_to_string(&file)
                .with_context(|| format!("failed to read {}", file.display()))?;
            let sess: SessionFile = serde_json::from_str(&raw)
                .with_context(|| format!("invalid session JSON in {}", file.display()))?;
            save_session(session_path, &sess)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "imported": true,
                        "session_file": session_path.display().to_string(),
                        "cookie_count": sess.cookies.len(),
                    }))?
                );
            } else {
                println!(
                    "Imported session ({} cookies) to {}",
                    sess.cookies.len(),
                    session_path.display()
                );
            }
            Ok(())
        }
        AuthCommand::Logout => {
            let removed = delete_session(session_path)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "removed": removed }))?
                );
            } else if removed {
                println!("Removed saved session at {}", session_path.display());
            } else {
                println!("No saved session at {}", session_path.display());
            }
            Ok(())
        }
    }
}

fn parse_since_date(since: Option<&str>) -> Result<Option<i64>> {
    let Some(raw) = since else {
        return Ok(None);
    };
    let date = NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
        .with_context(|| format!("invalid --since date '{raw}', expected YYYY-MM-DD"))?;
    let dt = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow::anyhow!("invalid date"))?
        .and_utc();
    Ok(Some(dt.timestamp_millis()))
}

fn filter_notes(
    notes: &mut Vec<NoteItem>,
    folder: Option<&str>,
    shared_only: bool,
    since_ms: Option<i64>,
) {
    if shared_only {
        notes.retain(|n| n.shared);
    }
    if let Some(f) = folder {
        let needle = f.trim().to_ascii_lowercase();
        notes.retain(|n| {
            n.folder_name
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains(&needle)
        });
    }
    if let Some(min_ms) = since_ms {
        notes.retain(|n| n.modified_ms >= min_ms);
    }
}

fn print_notes(notes: &[NoteItem], as_json: bool) -> Result<()> {
    if as_json {
        let payload: Value = json!({
            "count": notes.len(),
            "notes": notes,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }
    if notes.is_empty() {
        println!("(no matching notes)");
        return Ok(());
    }
    for n in notes {
        let mut tags = Vec::new();
        if n.pinned {
            tags.push("pinned");
        }
        if n.shared {
            tags.push("shared");
        }
        if n.locked {
            tags.push("locked");
        }
        let tag_s = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(", "))
        };
        let folder_s = n
            .folder_name
            .as_deref()
            .map(|f| format!(" ({f})"))
            .unwrap_or_default();
        let when_s = n.modified_at_et.as_deref().unwrap_or("");
        println!(
            "- **{}**{}{}  {}  [id: {}]",
            n.title, folder_s, tag_s, when_s, n.id
        );
        if let Some(ref body) = n.body {
            for line in body.lines().take(5) {
                let t = line.trim();
                if !t.is_empty() {
                    println!("  > {t}");
                }
            }
        } else if !n.snippet.is_empty() {
            println!("  > {}", n.snippet);
        }
    }
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(cli) {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn every_command_and_flag_is_documented() {
        fn walk(cmd: &clap::Command, path: &str) {
            for arg in cmd.get_arguments() {
                if arg.is_hide_set() || arg.get_id() == "help" || arg.get_id() == "version" {
                    continue;
                }
                assert!(
                    arg.get_help().is_some(),
                    "flag/arg `{}` on `{path}` is missing help text",
                    arg.get_id()
                );
            }
            for sub in cmd.get_subcommands() {
                let sub_path = format!("{path} {}", sub.get_name());
                assert!(
                    sub.get_about().is_some(),
                    "subcommand `{sub_path}` is missing about text"
                );
                assert!(
                    sub.get_after_help().is_some(),
                    "subcommand `{sub_path}` is missing examples in after_help"
                );
                walk(sub, &sub_path);
            }
        }
        let root = Cli::command();
        walk(&root, "apple-notes-web-cli");
    }

    #[test]
    fn top_level_help_lists_every_command_once() {
        for expected in [
            "auth cookies",
            "auth status",
            "auth keepalive",
            "auth export",
            "auth import",
            "auth logout",
            "folders",
            "list",
            "search",
            "read",
        ] {
            assert!(
                TOP_HELP.contains(expected),
                "TOP_HELP missing command `{expected}`"
            );
        }
    }

    /// Fake HTTP server simulating `setup.icloud.com` + `ckdatabasews` with placeholder data.
    fn spawn_fake_icloud() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_clone = base.clone();

        thread::spawn(move || {
            let note_proto = proto::encode_test_note_proto(
                "Trader Joe's List\n- Oat milk\n- Everything bagel seasoning\n- Sourdough",
            );
            let folder_title =
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "Family Shared");
            let note_title = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                "Trader Joe's List",
            );

            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");

                let (status, extra_hdr, body) = if path == "/setup/ws/1/validate" {
                    (
                        "200 OK",
                        "Set-Cookie: X-APPLE-WEBAUTH-TOKEN=rotated-secret; Domain=.icloud.com; Path=/; Secure\r\n",
                        json!({
                            "dsInfo": {
                                "appleId": "jane@contoso.com",
                                "fullName": "Jane Doe",
                                "dsid": "123456789"
                            },
                            "webservices": {
                                "ckdatabasews": {
                                    "url": base_clone
                                }
                            }
                        })
                        .to_string(),
                    )
                } else if path.ends_with("/zones/list") {
                    (
                        "200 OK",
                        "",
                        json!({"zones": [{"zoneID": {"zoneName": "Notes"}}]}).to_string(),
                    )
                } else if path.contains("/shared/records/changes") {
                    (
                        "200 OK",
                        "",
                        json!({
                            "moreComing": false,
                            "records": [
                                {
                                    "recordName": "folder-shared-1",
                                    "recordType": "Folder",
                                    "modified": {"timestamp": 1796318000000i64},
                                    "fields": {
                                        "TitleEncrypted": {"value": folder_title}
                                    }
                                },
                                {
                                    "recordName": "note-tj-1",
                                    "recordType": "Note",
                                    "created": {"timestamp": 1796310000000i64},
                                    "modified": {"timestamp": 1796319000000i64},
                                    "fields": {
                                        "TitleEncrypted": {"value": note_title},
                                        "TextDataEncrypted": {"value": note_proto},
                                        "Folders": {"value": [{"recordName": "folder-shared-1"}]},
                                        "IsPinned": {"value": 1}
                                    }
                                }
                            ]
                        })
                        .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        "",
                        json!({"moreComing": false, "records": []}).to_string(),
                    )
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        base
    }

    #[test]
    fn end_to_end_validate_and_read_shared_note() {
        let base = spawn_fake_icloud();
        let tmp = tempfile::tempdir().unwrap();
        let cookie_file = tmp.path().join("cookies.txt");
        let sess_file = tmp.path().join("session.json");

        std::fs::write(
            &cookie_file,
            ".icloud.com\tTRUE\t/\tTRUE\t1999999999\tX-APPLE-WEBAUTH-TOKEN\tfake-secret-tok\n",
        )
        .unwrap();

        let cookies = parse_netscape_file(&cookie_file).unwrap();
        let mut sess = SessionFile {
            version: 1,
            updated_at: Utc::now().to_rfc3339(),
            setup_url: Some(base),
            ckdatabasews_url: None,
            apple_id: None,
            full_name: None,
            dsid: None,
            cookies,
        };

        let client = ICloudClient::new().unwrap();
        let val = client.validate(&mut sess).unwrap();
        assert!(val.authenticated);
        assert_eq!(val.apple_id.as_deref(), Some("jane@contoso.com"));
        assert_eq!(val.cookies_rotated, 1);

        save_session(&sess_file, &sess).unwrap();
        let mut reloaded = load_session(&sess_file).unwrap();
        let (folders, notes) = client.fetch_all(&mut reloaded, true, true).unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].name, "Family Shared");
        assert!(folders[0].shared);

        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "Trader Joe's List");
        assert_eq!(notes[0].folder_name.as_deref(), Some("Family Shared"));
        assert!(notes[0].pinned);
        assert!(notes[0].shared);
        assert!(notes[0]
            .body
            .as_deref()
            .unwrap()
            .contains("Everything bagel seasoning"));
    }
}
