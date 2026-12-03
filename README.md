# apple-notes-web-cli

An unofficial **Rust CLI** for reading and searching Apple Notes on Linux, macOS, and Windows using your **iCloud web session** (`icloud.com/notes`). No Mac required.

Strictly **read-only**: it never modifies, creates, or deletes notes, and it never prints cookies or tokens (except `auth export` when moving a session between machines).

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
2. Export your `icloud.com` cookies as a Netscape `cookies.txt` file (for example with a browser cookie export extension or headless browser export), then delete the temporary export file after importing.
3. Import and verify:

```bash
apple-notes-web-cli auth cookies ~/Downloads/icloud-cookies.txt
rm ~/Downloads/icloud-cookies.txt
apple-notes-web-cli auth status
```

Your session is saved with `0600` permissions at `~/.config/apple-notes-web-cli/session.json` (override with `--session-file PATH` or `APPLE_NOTES_SESSION_FILE`).

## Usage

```bash
# List private and shared folders
apple-notes-web-cli folders
apple-notes-web-cli folders --shared --json

# List newest notes (private + shared)
apple-notes-web-cli list --limit 10
apple-notes-web-cli list --shared --limit 10 --include-body
apple-notes-web-cli list --folder "Groceries" --since 2026-12-01 --json

# Search notes by title, snippet, or decoded body text
apple-notes-web-cli search "Trader Joe" --limit 5
apple-notes-web-cli search "packing" --shared --json

# Read a single note's full decoded text
apple-notes-web-cli read <NOTE_ID>
apple-notes-web-cli read <NOTE_ID> --json
```

## Keeping the Session Alive

Schedule a periodic keep-alive on Linux/macOS to validate the session and persist any rotated cookies:

```cron
0 */6 * * * /usr/bin/timeout 2m $HOME/.cargo/bin/apple-notes-web-cli auth keepalive --quiet >> $HOME/.local/state/apple-notes-web-cli/keepalive.log 2>&1
```

## Limitations

- **Locked (password-protected) notes** are detected (`"locked": true`) and their encrypted content is not decrypted.
- **Advanced Data Protection (end-to-end encrypted iCloud)** requires web access to be enabled in iCloud settings for `icloud.com/notes` to work.
- Uses Apple's private iCloud CloudKit web endpoints (`setup.icloud.com` and `ckdatabasews.icloud.com`), which may change without notice.

## Development

```bash
cd cli
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```
