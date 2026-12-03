# apple-notes-web-cli

An unofficial **Rust CLI** for reading, searching, and updating Apple Notes on Linux, macOS, and Windows using your **iCloud web session** (`icloud.com/notes`). No Mac required.

**Safe by default:** read commands just run, write commands print a dry-run preview unless `--yes` is passed, and **note deletion is purposefully omitted** (you can remove an individual item/line from a list, never delete a whole note).

## Install

```bash
cargo install --locked --git https://github.com/andrewfurman/apple-notes-web-cli
```

Or build from a local clone:

```bash
gh repo clone andrewfurman/apple-notes-web-cli ~/repos/andrewfurman/apple-notes-web-cli
cd ~/repos/andrewfurman/apple-notes-web-cli/cli
cargo install --locked --path .
```

## First-Time Sign-In

1. Sign in to [https://www.icloud.com/notes](https://www.icloud.com/notes) in a browser (complete Apple ID 2FA and choose **Trust this browser** / **Keep me signed in**).
2. Export your `icloud.com` cookies as a Netscape `cookies.txt` file, import them, and delete the export file:

```bash
apple-notes-web-cli auth cookies ~/Downloads/icloud-cookies.txt
rm ~/Downloads/icloud-cookies.txt
apple-notes-web-cli auth status
```

Your session is saved with `0600` permissions at `~/.config/apple-notes-web-cli/session.json` (override with `--session-file PATH` or `APPLE_NOTES_SESSION_FILE`). An incremental CloudKit sync cache is stored at `~/.cache/apple-notes-web-cli/sync-cache.json` (`0600`) so repeat commands only pull deltas from iCloud.

## Usage

### Read & Search (always sorted newest-modified first)

```bash
# List private and shared folders
apple-notes-web-cli folders
apple-notes-web-cli folders --shared --json

# List notes newest-modified first (supports --from / --to date ranges)
apple-notes-web-cli list --limit 10
apple-notes-web-cli list --shared --from 2026-12-01 --to 2026-12-31
apple-notes-web-cli list --folder "Groceries" --include-body --json

# Search notes by title, snippet, or decoded body text
apple-notes-web-cli search "Trader Joe" --limit 5
apple-notes-web-cli search "packing" --shared --from 2026-11-01 --json

# Read a single note with numbered lines and [ ] / [x] checklist states
apple-notes-web-cli read <NOTE_ID>
apple-notes-web-cli read <NOTE_ID> --json
```

### Create, Update Lines, Check Off Items & Share (all require `--yes`)

Without `--yes`, every write command prints a dry-run preview and changes nothing.

```bash
# Check off or uncheck a checklist item (losslessly preserves Apple Notes CRDT history)
apple-notes-web-cli check <NOTE_ID> --match "Sparkling water" --yes
apple-notes-web-cli uncheck <NOTE_ID> --line 4 --yes

# Add an item to a list (auto-uses checklist style if the note already has checklists)
apple-notes-web-cli add-item <NOTE_ID> "Oat milk" --checklist --yes

# Remove a single line/item from a list (never deletes the note itself)
apple-notes-web-cli remove-item <NOTE_ID> --match "Pancakes" --yes

# Update a single line or replace the full note body
apple-notes-web-cli update <NOTE_ID> --line 4 --text "Sparkling water (2 cases)" --yes

# Create a new note
apple-notes-web-cli create --title "Weekend Errands" --item "Milk" --item "Eggs" --checklist --yes

# Create a CloudKit share link for a private note
apple-notes-web-cli share <NOTE_ID> --read-write --yes
```

## Keeping the Session Alive

```cron
0 */6 * * * /usr/bin/timeout 2m $HOME/.cargo/bin/apple-notes-web-cli auth keepalive --quiet >> $HOME/.local/state/apple-notes-web-cli/keepalive.log 2>&1
```

## Limitations

- **Locked (password-protected) notes** are detected (`"locked": true`) and cannot be read or edited from the CLI.
- **Advanced Data Protection** requires iCloud web access to be enabled in your Apple ID settings.
- Uses Apple's private iCloud CloudKit web endpoints (`setup.icloud.com` and `ckdatabasews.icloud.com`), which may change without notice.

## Development

```bash
cd cli
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```
