mod cache;
mod cookies;
mod icloud;
mod proto;
mod session;

use anyhow::{anyhow, bail, Context, Result};
use cache::{default_cache_path, load_cache, save_cache, SyncCache};
use chrono::{NaiveDate, Utc};
use clap::{Parser, Subcommand};
use cookies::{has_webauth_cookie, parse_netscape_file};
use icloud::{derive_snippet, ICloudClient, NoteItem, DEFAULT_SETUP_URL};
use proto::{build_note_proto, toggle_checklist_in_proto, NoteLine};
use serde_json::{json, Value};
use session::{default_session_path, delete_session, load_session, save_session, SessionFile};
use std::path::{Path, PathBuf};

const TOP_HELP: &str = "\
apple-notes-web-cli: read, search, and update Apple Notes from the terminal via iCloud web.
Unofficial (not affiliated with Apple). Reuses your icloud.com browser session; no Mac required.
Safe by default: reads just run; writes require --yes; note deletion is intentionally omitted.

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
    list                    List notes newest-modified first (filter by folder, shared, date range)
    search QUERY            Search notes by title, snippet, or body (with optional date range)
    read NOTE_ID            Show one note's full numbered lines, checkboxes, and metadata
  Change (requires --yes; dry-run without --yes; no delete-note command)
    create                  Create a new note (with optional body or checklist items)
    add-item NOTE_ID TEXT   Append a line or checklist item to an existing note
    check NOTE_ID           Check off a checklist item by --line N or --match TEXT
    uncheck NOTE_ID         Uncheck a checklist item by --line N or --match TEXT
    remove-item NOTE_ID     Remove a single line/item by --line N or --match TEXT
    update NOTE_ID          Update one line (--line N --text ...) or replace full --body
    share NOTE_ID           Create or show a CloudKit share link for a private note

EXAMPLES:
  apple-notes-web-cli list --limit 10
  apple-notes-web-cli list --shared --from 2026-12-01 --to 2026-12-31
  apple-notes-web-cli search \"Trader Joe\" --limit 5
  apple-notes-web-cli read NOTE_ID
  apple-notes-web-cli check NOTE_ID --match \"Sparkling water\" --yes
  apple-notes-web-cli add-item NOTE_ID \"Oat milk\" --checklist --yes
  apple-notes-web-cli remove-item NOTE_ID --match \"Pancakes\" --yes";

#[derive(Parser, Debug)]
#[command(
    name = "apple-notes-web-cli",
    version,
    about = "Read, search, and update Apple Notes via your iCloud web session",
    override_help = TOP_HELP,
    arg_required_else_help = true
)]
struct Cli {
    /// Path to the saved session JSON file [default: ~/.config/apple-notes-web-cli/session.json]
    #[arg(long, global = true, env = "APPLE_NOTES_SESSION_FILE")]
    session_file: Option<PathBuf>,

    /// Path to the local incremental sync cache [default: ~/.cache/apple-notes-web-cli/sync-cache.json]
    #[arg(long, global = true, env = "APPLE_NOTES_CACHE_FILE")]
    cache_file: Option<PathBuf>,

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

        /// Ignore local sync cache and fetch a full snapshot from iCloud
        #[arg(long)]
        refresh: bool,
    },

    /// List notes sorted by latest modification date (newest first)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli list --limit 10\n  apple-notes-web-cli list --shared --from 2026-12-01 --to 2026-12-31\n  apple-notes-web-cli list --folder \"Groceries\" --include-body --json"
    )]
    List {
        /// Filter to a folder name (case-insensitive substring match)
        #[arg(long)]
        folder: Option<String>,

        /// Only include shared notes
        #[arg(long)]
        shared: bool,

        /// Only include notes modified on or after YYYY-MM-DD (inclusive)
        #[arg(long, alias = "since")]
        from: Option<String>,

        /// Only include notes modified on or before YYYY-MM-DD (inclusive)
        #[arg(long)]
        to: Option<String>,

        /// Maximum number of notes to return (default: 20)
        #[arg(long, default_value_t = 20)]
        limit: usize,

        /// Include full decoded note body and checklist lines in output
        #[arg(long)]
        include_body: bool,

        /// Ignore local sync cache and fetch a full snapshot from iCloud
        #[arg(long)]
        refresh: bool,
    },

    /// Search notes by title, snippet, or decoded body text
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli search \"Trader Joe\"\n  apple-notes-web-cli search \"packing\" --shared --from 2026-11-01 --limit 5 --json"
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

        /// Only include notes modified on or after YYYY-MM-DD (inclusive)
        #[arg(long, alias = "since")]
        from: Option<String>,

        /// Only include notes modified on or before YYYY-MM-DD (inclusive)
        #[arg(long)]
        to: Option<String>,

        /// Maximum number of matching notes to return (default: 20)
        #[arg(long, default_value_t = 20)]
        limit: usize,

        /// Include full decoded note body and checklist lines in output
        #[arg(long)]
        include_body: bool,

        /// Ignore local sync cache and fetch a full snapshot from iCloud
        #[arg(long)]
        refresh: bool,
    },

    /// Show one note's full numbered lines, checkboxes, and metadata
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli read NOTE_RECORD_ID\n  apple-notes-web-cli read NOTE_RECORD_ID --json"
    )]
    Read {
        /// Note record ID from `list` or `search`
        note_id: String,

        /// Ignore local sync cache and fetch a fresh snapshot from iCloud
        #[arg(long)]
        refresh: bool,
    },

    /// Create a new note in your iCloud Notes (requires --yes)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli create --title \"Weekend Errands\" --item \"Milk\" --item \"Eggs\" --checklist --yes\n  apple-notes-web-cli create --title \"Meeting Notes\" --body \"Agenda item 1\" --yes"
    )]
    Create {
        /// Title of the new note (becomes line 1)
        #[arg(long)]
        title: String,

        /// Optional multi-line body text (each line becomes a note line)
        #[arg(long)]
        body: Option<String>,

        /// Add one or more individual lines/items (repeatable)
        #[arg(long = "item")]
        items: Vec<String>,

        /// Format body/items as Apple Notes checklist items
        #[arg(long)]
        checklist: bool,

        /// Optional folder name or folder record ID
        #[arg(long)]
        folder: Option<String>,

        /// Confirm creating the note in iCloud (without --yes, prints a dry-run preview)
        #[arg(long)]
        yes: bool,
    },

    /// Append a new line or checklist item to an existing note (requires --yes)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli add-item NOTE_ID \"Oat milk\" --checklist --yes\n  apple-notes-web-cli add-item NOTE_ID \"Pick up dry cleaning\" --yes"
    )]
    AddItem {
        /// Note record ID from `list` or `search`
        note_id: String,

        /// Text of the new line or checklist item
        text: String,

        /// Format the new line as a checklist item (defaults to true if note already has checklists)
        #[arg(long)]
        checklist: bool,

        /// Mark the new checklist item as already checked
        #[arg(long)]
        checked: bool,

        /// Confirm writing the update to iCloud (without --yes, prints a dry-run preview)
        #[arg(long)]
        yes: bool,
    },

    /// Check off a checklist item on a note (requires --yes)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli check NOTE_ID --match \"Sparkling water\" --yes\n  apple-notes-web-cli check NOTE_ID --line 4 --yes"
    )]
    Check {
        /// Note record ID from `list` or `search`
        note_id: String,

        /// 1-based line number from `read`
        #[arg(long)]
        line: Option<usize>,

        /// Case-insensitive substring matching the item text
        #[arg(long = "match")]
        match_text: Option<String>,

        /// Confirm writing the update to iCloud (without --yes, prints a dry-run preview)
        #[arg(long)]
        yes: bool,
    },

    /// Uncheck a checklist item on a note (requires --yes)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli uncheck NOTE_ID --match \"Sparkling water\" --yes\n  apple-notes-web-cli uncheck NOTE_ID --line 4 --yes"
    )]
    Uncheck {
        /// Note record ID from `list` or `search`
        note_id: String,

        /// 1-based line number from `read`
        #[arg(long)]
        line: Option<usize>,

        /// Case-insensitive substring matching the item text
        #[arg(long = "match")]
        match_text: Option<String>,

        /// Confirm writing the update to iCloud (without --yes, prints a dry-run preview)
        #[arg(long)]
        yes: bool,
    },

    /// Remove a single line or item from a note without deleting the note (requires --yes)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli remove-item NOTE_ID --match \"Pancakes\" --yes\n  apple-notes-web-cli remove-item NOTE_ID --line 5 --yes"
    )]
    RemoveItem {
        /// Note record ID from `list` or `search`
        note_id: String,

        /// 1-based line number from `read`
        #[arg(long)]
        line: Option<usize>,

        /// Case-insensitive substring matching the item text
        #[arg(long = "match")]
        match_text: Option<String>,

        /// Confirm writing the update to iCloud (without --yes, prints a dry-run preview)
        #[arg(long)]
        yes: bool,
    },

    /// Update a single line or replace the full body of a note (requires --yes)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli update NOTE_ID --line 4 --text \"Sparkling water (2 cases)\" --yes\n  apple-notes-web-cli update NOTE_ID --body \"Title\\nLine 2\\nLine 3\" --yes"
    )]
    Update {
        /// Note record ID from `list` or `search`
        note_id: String,

        /// 1-based line number to replace (pair with --text)
        #[arg(long)]
        line: Option<usize>,

        /// Replacement text for --line N
        #[arg(long)]
        text: Option<String>,

        /// Replace the entire note text (newline-separated)
        #[arg(long)]
        body: Option<String>,

        /// Format replaced line(s) as checklist items
        #[arg(long)]
        checklist: bool,

        /// Confirm writing the update to iCloud (without --yes, prints a dry-run preview)
        #[arg(long)]
        yes: bool,
    },

    /// Create a CloudKit share link for a private note (requires --yes)
    #[command(
        after_help = "Examples:\n  apple-notes-web-cli share NOTE_ID --yes\n  apple-notes-web-cli share NOTE_ID --read-write --yes --json"
    )]
    Share {
        /// Private note record ID from `list` or `search`
        note_id: String,

        /// Allow anyone with the link to edit (default: read-only)
        #[arg(long)]
        read_write: bool,

        /// Confirm creating the share link in iCloud (without --yes, prints a dry-run preview)
        #[arg(long)]
        yes: bool,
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

type SyncedState = (
    ICloudClient,
    SessionFile,
    SyncCache,
    Vec<icloud::NoteFolder>,
    Vec<NoteItem>,
);

fn load_synced(
    session_path: &Path,
    cache_path: &Path,
    setup_url: Option<&str>,
    include_private: bool,
    include_shared: bool,
    refresh: bool,
) -> Result<SyncedState> {
    let mut sess = load_session(session_path)?;
    if let Some(u) = setup_url {
        sess.setup_url = Some(u.to_string());
    }
    let mut cache = if refresh {
        SyncCache {
            version: 1,
            ..Default::default()
        }
    } else {
        load_cache(cache_path)
    };
    let client = ICloudClient::new()?;
    let (folders, notes) =
        client.sync_all(&mut sess, &mut cache, include_private, include_shared)?;
    let _ = save_session(session_path, &sess);
    save_cache(cache_path, &cache);
    Ok((client, sess, cache, folders, notes))
}

fn run(cli: Cli) -> Result<()> {
    let session_path = cli.session_file.unwrap_or_else(default_session_path);
    let cache_path = cli.cache_file.unwrap_or_else(default_cache_path);
    let as_json = cli.json;
    let setup_url = cli.setup_url.as_deref();

    match cli.command {
        Commands::Auth { action } => handle_auth(action, &session_path, cli.setup_url, as_json),
        Commands::Folders { shared, refresh } => {
            let (_, _, _, folders, _) = load_synced(
                &session_path,
                &cache_path,
                setup_url,
                !shared,
                true,
                refresh,
            )?;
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
            from,
            to,
            limit,
            include_body,
            refresh,
        } => {
            let from_ms = parse_date_bound(from.as_deref(), false)?;
            let to_ms = parse_date_bound(to.as_deref(), true)?;
            let (_, _, _, _, mut notes) = load_synced(
                &session_path,
                &cache_path,
                setup_url,
                !shared,
                true,
                refresh,
            )?;
            filter_notes(&mut notes, folder.as_deref(), shared, from_ms, to_ms);
            notes.truncate(limit);
            let views: Vec<NoteItem> = notes.iter().map(|n| n.public_view(include_body)).collect();
            print_notes(&views, as_json)
        }
        Commands::Search {
            query,
            folder,
            shared,
            from,
            to,
            limit,
            include_body,
            refresh,
        } => {
            let q = query.trim().to_ascii_lowercase();
            if q.is_empty() {
                bail!("search query cannot be empty");
            }
            let from_ms = parse_date_bound(from.as_deref(), false)?;
            let to_ms = parse_date_bound(to.as_deref(), true)?;
            let (_, _, _, _, mut notes) = load_synced(
                &session_path,
                &cache_path,
                setup_url,
                !shared,
                true,
                refresh,
            )?;
            filter_notes(&mut notes, folder.as_deref(), shared, from_ms, to_ms);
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
            let views: Vec<NoteItem> = notes.iter().map(|n| n.public_view(include_body)).collect();
            print_notes(&views, as_json)
        }
        Commands::Read { note_id, refresh } => {
            let (_, _, _, _, notes) =
                load_synced(&session_path, &cache_path, setup_url, true, true, refresh)?;
            let note = notes
                .into_iter()
                .find(|n| n.id == note_id)
                .ok_or_else(|| anyhow!("note not found: {note_id}"))?;
            print_single_note(&note.public_view(true), as_json)
        }
        Commands::Create {
            title,
            body,
            items,
            checklist,
            folder,
            yes,
        } => {
            let mut lines = vec![NoteLine {
                line: 1,
                text: title.trim().to_string(),
                is_checklist: false,
                checked: None,
            }];
            if let Some(ref b) = body {
                for raw_line in b.lines() {
                    lines.push(NoteLine {
                        line: lines.len() + 1,
                        text: raw_line.to_string(),
                        is_checklist: checklist,
                        checked: if checklist { Some(false) } else { None },
                    });
                }
            }
            for item in &items {
                lines.push(NoteLine {
                    line: lines.len() + 1,
                    text: item.clone(),
                    is_checklist: checklist,
                    checked: if checklist { Some(false) } else { None },
                });
            }

            if !yes {
                return print_dry_run(
                    "create",
                    json!({ "title": title, "folder": folder, "lines": lines }),
                    as_json,
                );
            }

            let (client, mut sess, mut cache, folders, _) =
                load_synced(&session_path, &cache_path, setup_url, true, false, false)?;
            let folder_id = folder.as_deref().map(|f| {
                let flc = f.to_ascii_lowercase();
                folders
                    .iter()
                    .find(|x| x.id == f || x.name.to_ascii_lowercase() == flc)
                    .map(|x| x.id.as_str())
                    .unwrap_or(f)
            });
            let created = client.create_note(&mut sess, &title, &lines, folder_id)?;
            cache.notes.insert(created.id.clone(), created.clone());
            save_cache(&cache_path, &cache);
            print_single_note(&created.public_view(true), as_json)
        }
        Commands::AddItem {
            note_id,
            text,
            checklist,
            checked,
            yes,
        } => {
            let (client, mut sess, mut cache, _, notes) =
                load_synced(&session_path, &cache_path, setup_url, true, true, false)?;
            let note = notes
                .into_iter()
                .find(|n| n.id == note_id)
                .ok_or_else(|| anyhow!("note not found: {note_id}"))?;
            ensure_editable(&note)?;

            let use_checklist = checklist || checked || note.lines.iter().any(|l| l.is_checklist);
            let mut new_lines = note.lines.clone();
            if new_lines.is_empty() {
                new_lines.push(NoteLine {
                    line: 1,
                    text: note.title.clone(),
                    is_checklist: false,
                    checked: None,
                });
            }
            new_lines.push(NoteLine {
                line: new_lines.len() + 1,
                text: text.clone(),
                is_checklist: use_checklist,
                checked: if use_checklist { Some(checked) } else { None },
            });

            if !yes {
                return print_dry_run(
                    "add-item",
                    json!({
                        "note_id": note.id,
                        "title": note.title,
                        "added": new_lines.last(),
                    }),
                    as_json,
                );
            }

            let proto_b64 = build_note_proto(&new_lines)?;
            let title = new_lines[0].text.trim().to_string();
            let snippet = derive_snippet(&new_lines);
            let updated = client.update_note(&mut sess, &note, &title, &snippet, &proto_b64)?;
            cache.notes.insert(updated.id.clone(), updated.clone());
            save_cache(&cache_path, &cache);
            print_single_note(&updated.public_view(true), as_json)
        }
        Commands::Check {
            note_id,
            line,
            match_text,
            yes,
        } => handle_toggle(
            &session_path,
            &cache_path,
            setup_url,
            &note_id,
            line,
            match_text.as_deref(),
            true,
            yes,
            as_json,
        ),
        Commands::Uncheck {
            note_id,
            line,
            match_text,
            yes,
        } => handle_toggle(
            &session_path,
            &cache_path,
            setup_url,
            &note_id,
            line,
            match_text.as_deref(),
            false,
            yes,
            as_json,
        ),
        Commands::RemoveItem {
            note_id,
            line,
            match_text,
            yes,
        } => {
            let (client, mut sess, mut cache, _, notes) =
                load_synced(&session_path, &cache_path, setup_url, true, true, false)?;
            let note = notes
                .into_iter()
                .find(|n| n.id == note_id)
                .ok_or_else(|| anyhow!("note not found: {note_id}"))?;
            ensure_editable(&note)?;

            let target_idx = resolve_line_index(&note.lines, line, match_text.as_deref())?;
            if target_idx == 0 && note.lines.len() == 1 {
                bail!("refusing to remove the only line of a note (note deletion is disabled)");
            }
            let removed = note.lines[target_idx].clone();
            let mut new_lines = note.lines.clone();
            new_lines.remove(target_idx);
            for (i, l) in new_lines.iter_mut().enumerate() {
                l.line = i + 1;
            }

            if !yes {
                return print_dry_run(
                    "remove-item",
                    json!({
                        "note_id": note.id,
                        "title": note.title,
                        "removed": removed,
                    }),
                    as_json,
                );
            }

            let proto_b64 = build_note_proto(&new_lines)?;
            let title = new_lines
                .first()
                .map(|l| l.text.trim().to_string())
                .unwrap_or_else(|| note.title.clone());
            let snippet = derive_snippet(&new_lines);
            let updated = client.update_note(&mut sess, &note, &title, &snippet, &proto_b64)?;
            cache.notes.insert(updated.id.clone(), updated.clone());
            save_cache(&cache_path, &cache);
            print_single_note(&updated.public_view(true), as_json)
        }
        Commands::Update {
            note_id,
            line,
            text,
            body,
            checklist,
            yes,
        } => {
            let (client, mut sess, mut cache, _, notes) =
                load_synced(&session_path, &cache_path, setup_url, true, true, false)?;
            let note = notes
                .into_iter()
                .find(|n| n.id == note_id)
                .ok_or_else(|| anyhow!("note not found: {note_id}"))?;
            ensure_editable(&note)?;

            let new_lines: Vec<NoteLine> = if let Some(ref full_body) = body {
                full_body
                    .lines()
                    .enumerate()
                    .map(|(idx, s)| NoteLine {
                        line: idx + 1,
                        text: s.to_string(),
                        is_checklist: checklist && idx > 0,
                        checked: if checklist && idx > 0 {
                            Some(false)
                        } else {
                            None
                        },
                    })
                    .collect()
            } else if let (Some(line_num), Some(new_text)) = (line, text) {
                let mut nl = note.lines.clone();
                if line_num == 0 || line_num > nl.len() {
                    bail!("line {line_num} out of range (note has {} lines)", nl.len());
                }
                let entry = &mut nl[line_num - 1];
                entry.text = new_text;
                if checklist {
                    entry.is_checklist = true;
                    if entry.checked.is_none() {
                        entry.checked = Some(false);
                    }
                }
                nl
            } else {
                bail!("pass either `--line N --text NEW_TEXT` or `--body FULL_BODY`");
            };

            if new_lines.is_empty() {
                bail!("updated note cannot be empty");
            }

            if !yes {
                return print_dry_run(
                    "update",
                    json!({ "note_id": note.id, "lines": new_lines }),
                    as_json,
                );
            }

            let proto_b64 = build_note_proto(&new_lines)?;
            let title = new_lines[0].text.trim().to_string();
            let snippet = derive_snippet(&new_lines);
            let updated = client.update_note(&mut sess, &note, &title, &snippet, &proto_b64)?;
            cache.notes.insert(updated.id.clone(), updated.clone());
            save_cache(&cache_path, &cache);
            print_single_note(&updated.public_view(true), as_json)
        }
        Commands::Share {
            note_id,
            read_write,
            yes,
        } => {
            let (client, mut sess, _, _, notes) =
                load_synced(&session_path, &cache_path, setup_url, true, true, false)?;
            let note = notes
                .into_iter()
                .find(|n| n.id == note_id)
                .ok_or_else(|| anyhow!("note not found: {note_id}"))?;
            if note.shared {
                bail!("note {} is already shared", note.id);
            }
            if !yes {
                return print_dry_run(
                    "share",
                    json!({
                        "note_id": note.id,
                        "title": note.title,
                        "public_permission": if read_write { "READ_WRITE" } else { "READ_ONLY" },
                    }),
                    as_json,
                );
            }
            let res = client.share_note(&mut sess, &note, read_write)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Shared \"{}\" ({}): {}",
                    note.title,
                    res.get("public_permission")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    res.get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("(no URL returned)")
                );
            }
            Ok(())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_toggle(
    session_path: &Path,
    cache_path: &Path,
    setup_url: Option<&str>,
    note_id: &str,
    line: Option<usize>,
    match_text: Option<&str>,
    done: bool,
    yes: bool,
    as_json: bool,
) -> Result<()> {
    let (client, mut sess, mut cache, _, notes) =
        load_synced(session_path, cache_path, setup_url, true, true, false)?;
    let note = notes
        .into_iter()
        .find(|n| n.id == note_id)
        .ok_or_else(|| anyhow!("note not found: {note_id}"))?;
    ensure_editable(&note)?;

    let target_idx = resolve_line_index(&note.lines, line, match_text)?;
    let target_line_num = note.lines[target_idx].line;
    let action_name = if done { "check" } else { "uncheck" };

    if !yes {
        return print_dry_run(
            action_name,
            json!({
                "note_id": note.id,
                "title": note.title,
                "line": target_line_num,
                "text": note.lines[target_idx].text,
                "checked": done,
            }),
            as_json,
        );
    }

    let raw_b64 = note
        .raw_text_data_b64
        .as_deref()
        .ok_or_else(|| anyhow!("note has no raw protobuf data to edit"))?;
    // Losslessly flip only Checklist.done in the original NoteStoreProto (preserving CRDT field 3!)
    let updated_proto_b64 = toggle_checklist_in_proto(raw_b64, target_line_num, done)?;
    let updated = client.update_note(
        &mut sess,
        &note,
        &note.title,
        &note.snippet,
        &updated_proto_b64,
    )?;
    cache.notes.insert(updated.id.clone(), updated.clone());
    save_cache(cache_path, &cache);
    print_single_note(&updated.public_view(true), as_json)
}

fn ensure_editable(note: &NoteItem) -> Result<()> {
    if note.locked {
        bail!(
            "note {} is password-protected and cannot be edited from the CLI",
            note.id
        );
    }
    Ok(())
}

fn resolve_line_index(
    lines: &[NoteLine],
    line: Option<usize>,
    match_text: Option<&str>,
) -> Result<usize> {
    if let Some(n) = line {
        if n == 0 || n > lines.len() {
            bail!("line {n} out of range (note has {} lines)", lines.len());
        }
        return Ok(n - 1);
    }
    if let Some(m) = match_text {
        let needle = m.trim().to_ascii_lowercase();
        if needle.is_empty() {
            bail!("--match cannot be empty");
        }
        let matches: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.text.to_ascii_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect();
        match matches.len() {
            0 => bail!("no line matched '{m}'"),
            1 => return Ok(matches[0]),
            _ => {
                let preview: Vec<String> = matches
                    .iter()
                    .map(|&i| format!("line {}: {}", lines[i].line, lines[i].text))
                    .collect();
                bail!(
                    "multiple lines matched '{m}' ({}); pass --line N to pick one",
                    preview.join("; ")
                );
            }
        }
    }
    bail!("specify either --line N or --match TEXT")
}

fn print_dry_run(action: &str, preview: Value, as_json: bool) -> Result<()> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "dry_run": true,
                "action": action,
                "hint": "Re-run with --yes to apply this change to iCloud Notes.",
                "preview": preview,
            }))?
        );
    } else {
        println!(
            "Dry run ({action}): no changes written. Re-run with --yes to apply.\n{}",
            serde_json::to_string_pretty(&preview)?
        );
    }
    Ok(())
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

fn parse_date_bound(raw: Option<&str>, end_of_day: bool) -> Result<Option<i64>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let date = NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
        .with_context(|| format!("invalid date '{raw}', expected YYYY-MM-DD"))?;
    let dt = if end_of_day {
        date.and_hms_opt(23, 59, 59)
    } else {
        date.and_hms_opt(0, 0, 0)
    }
    .ok_or_else(|| anyhow!("invalid date"))?
    .and_utc();
    Ok(Some(dt.timestamp_millis()))
}

fn filter_notes(
    notes: &mut Vec<NoteItem>,
    folder: Option<&str>,
    shared_only: bool,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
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
    if let Some(min_ms) = from_ms {
        notes.retain(|n| n.modified_ms >= min_ms);
    }
    if let Some(max_ms) = to_ms {
        notes.retain(|n| n.modified_ms <= max_ms);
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
        if !n.lines.is_empty() {
            for l in n.lines.iter().skip(1).take(5) {
                let prefix = match (l.is_checklist, l.checked) {
                    (true, Some(true)) => "[x] ",
                    (true, _) => "[ ] ",
                    _ => "",
                };
                if !l.text.trim().is_empty() {
                    println!("  > {prefix}{}", l.text.trim());
                }
            }
        } else if !n.snippet.is_empty() {
            println!("  > {}", n.snippet);
        }
    }
    Ok(())
}

fn print_single_note(note: &NoteItem, as_json: bool) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(note)?);
        return Ok(());
    }
    println!("# {}  [id: {}]", note.title, note.id);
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
    } else if !note.lines.is_empty() {
        for l in &note.lines {
            let prefix = match (l.is_checklist, l.checked) {
                (true, Some(true)) => "[x] ",
                (true, _) => "[ ] ",
                _ => "",
            };
            println!("{:>3}. {prefix}{}", l.line, l.text);
        }
    } else if let Some(ref body) = note.body {
        println!("{body}");
    } else {
        println!("{}", note.snippet);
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
    use std::sync::{Arc, Mutex};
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
            "create",
            "add-item",
            "check",
            "uncheck",
            "remove-item",
            "update",
            "share",
        ] {
            assert!(
                TOP_HELP.contains(expected),
                "TOP_HELP missing command `{expected}`"
            );
        }
    }

    #[test]
    fn no_delete_note_command_exists() {
        let root = Cli::command();
        for sub in root.get_subcommands() {
            let name = sub.get_name();
            assert!(
                !name.contains("delete"),
                "note deletion command `{name}` must not exist"
            );
        }
    }

    fn spawn_fake_icloud() -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_clone = base.clone();
        let recorded_writes: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let writes_clone = Arc::clone(&recorded_writes);

        thread::spawn(move || {
            let initial_lines = vec![
                NoteLine {
                    line: 1,
                    text: "Trader Joe's".into(),
                    is_checklist: false,
                    checked: None,
                },
                NoteLine {
                    line: 2,
                    text: "Sparkling water".into(),
                    is_checklist: true,
                    checked: Some(false),
                },
                NoteLine {
                    line: 3,
                    text: "Pancakes".into(),
                    is_checklist: true,
                    checked: Some(false),
                },
            ];
            let note_proto = build_note_proto(&initial_lines).unwrap();
            let folder_title = proto::encode_base64_utf8("Family Shared");
            let note_title = proto::encode_base64_utf8("Trader Joe's");

            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 16384];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body_str = req_str.split("\r\n\r\n").nth(1).unwrap_or("");

                let (status, extra_hdr, body) = if path == "/setup/ws/1/validate" {
                    (
                        "200 OK",
                        "Set-Cookie: X-APPLE-WEBAUTH-TOKEN=rotated; Domain=.icloud.com; Path=/; Secure\r\n",
                        json!({
                            "dsInfo": {
                                "appleId": "jane@contoso.com",
                                "fullName": "Jane Doe",
                                "dsid": "123456789"
                            },
                            "webservices": { "ckdatabasews": { "url": base_clone } }
                        })
                        .to_string(),
                    )
                } else if path.ends_with("/zones/list") {
                    (
                        "200 OK",
                        "",
                        json!({"zones": [
                            {"zoneID": {"zoneName": "Notes", "ownerRecordName": "_owner1"}},
                            {"zoneID": {"zoneName": "_defaultZone", "ownerRecordName": "_owner1"}}
                        ]})
                        .to_string(),
                    )
                } else if path.contains("/records/modify") {
                    let req_json: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
                    writes_clone.lock().unwrap().push(req_json.clone());
                    let ops = req_json
                        .get("operations")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let resp_records: Vec<Value> = ops
                        .into_iter()
                        .map(|op| {
                            let mut rec = op.get("record").cloned().unwrap_or(Value::Null);
                            if rec.get("recordType").and_then(Value::as_str)
                                == Some("cloudkit.share")
                            {
                                rec["url"] = json!("https://www.icloud.com/notes/share-example");
                                rec["shortGUID"] = json!("abc123");
                            } else {
                                rec["recordChangeTag"] = json!("new-tag-2");
                            }
                            rec
                        })
                        .collect();
                    ("200 OK", "", json!({"records": resp_records}).to_string())
                } else if path.contains("/shared/records/changes") {
                    (
                        "200 OK",
                        "",
                        json!({
                            "moreComing": false,
                            "syncToken": "tok-shared-1",
                            "records": [
                                {
                                    "recordName": "folder-shared-1",
                                    "recordType": "Folder",
                                    "modified": {"timestamp": 1796318000000i64},
                                    "fields": { "TitleEncrypted": {"value": folder_title} }
                                },
                                {
                                    "recordName": "note-tj-1",
                                    "recordType": "Note",
                                    "recordChangeTag": "tag-1",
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
                        json!({"moreComing": false, "syncToken": "tok-priv-1", "records": []})
                            .to_string(),
                    )
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        (base, recorded_writes)
    }

    #[test]
    fn end_to_end_sync_check_create_and_share() {
        let (base, writes) = spawn_fake_icloud();
        let tmp = tempfile::tempdir().unwrap();
        let cookie_file = tmp.path().join("cookies.txt");
        let sess_file = tmp.path().join("session.json");
        let cache_file = tmp.path().join("cache.json");

        std::fs::write(
            &cookie_file,
            ".icloud.com\tTRUE\t/\tTRUE\t1999999999\tX-APPLE-WEBAUTH-TOKEN\tfake-secret\n",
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
        save_session(&sess_file, &sess).unwrap();

        let mut cache = load_cache(&cache_file);
        let (_, notes) = client.sync_all(&mut sess, &mut cache, true, true).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].lines.len(), 3);
        assert_eq!(notes[0].lines[1].checked, Some(false));

        // Lossless checklist toggle
        let toggled_b64 =
            toggle_checklist_in_proto(notes[0].raw_text_data_b64.as_deref().unwrap(), 2, true)
                .unwrap();
        let updated = client
            .update_note(
                &mut sess,
                &notes[0],
                &notes[0].title,
                &notes[0].snippet,
                &toggled_b64,
            )
            .unwrap();
        assert_eq!(updated.lines[1].checked, Some(true));

        // Create a new private note + share it
        let created = client
            .create_note(
                &mut sess,
                "Weekend List",
                &[
                    NoteLine {
                        line: 1,
                        text: "Weekend List".into(),
                        is_checklist: false,
                        checked: None,
                    },
                    NoteLine {
                        line: 2,
                        text: "Coffee beans".into(),
                        is_checklist: true,
                        checked: Some(false),
                    },
                ],
                None,
            )
            .unwrap();
        assert_eq!(created.title, "Weekend List");

        let shared = client.share_note(&mut sess, &created, true).unwrap();
        assert_eq!(
            shared.get("url").and_then(Value::as_str),
            Some("https://www.icloud.com/notes/share-example")
        );
        assert_eq!(writes.lock().unwrap().len(), 3);
    }
}
