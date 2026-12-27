# memory

A small shared memory for AI tools. Claude Code, claude.ai, Codex and others read and save the same notes over MCP, and a web page lets you read, correct and undo what they save.

It keeps notes only. There are no saved conversations and no AI running in the background: a note exists because a tool saved it or you wrote it.

## Notes

A note has a name, one line that says what's in it, and a body in Markdown. There are three kinds:

- **Preference**: how you want things done. The one line is the rule itself, and the note must quote your exact words. The page shows them next to the rule, so a guess stands out.
- **About**: facts about you.
- **Project**: something you're working on.

At the start of a task a tool reads the index, which is one line per note, and then opens only the notes it needs. Tools can't grow the index past 6,000 characters (about 1,500 tokens): when it's full, they have to merge or archive something before they can add more. Archived notes leave the index but still turn up in searches.

Every change can be undone on the page for 30 days, including deletions.

**Private** notes are hidden from every tool until you allow that tool to see them. A tool can make a note private, but only you can make it visible again.

## Run it

```sh
cargo run -- serve   # http://127.0.0.1:8750
cargo run -- link    # prints a link that signs your browser in, once
```

Then open **Tools** on the page and connect one. It shows the token and, for Claude Code, the command to run. For other apps, the address is `/mcp` with the header `Authorization: Bearer <token>`.

`memory` with no arguments lists the commands and settings.

## Tools it offers

| Tool | What it does |
| --- | --- |
| `memory_index` | Lists the notes, one line each |
| `memory_read` | Reads a note |
| `memory_search` | Searches all notes, archived ones included |
| `memory_write` | Saves a new note or replaces one |
| `memory_edit` | Changes part of a note, archives it or makes it private |
| `memory_forget` | Deletes a note |

## Deploy

It runs on a Linux machine with systemd that you can reach over SSH as root, behind a proxy that serves it over HTTPS. The notes live in one SQLite file on a volume mounted at `/var/lib/memory`. `deploy/cloud-init.yaml` sets up a new Ubuntu 24.04 machine: it mounts the volume labeled `memory-data` there and lets only `10.0.0.0/16` reach the server, so change that range if your proxy is elsewhere.

1. Copy `deploy/config.example` to `deploy/config` and fill it in.
2. Run `deploy/deploy.sh`. It builds on the machine, installs, restarts and prints `/health`.
3. For nightly backups, put `BACKUP_TARGET=user@host` and `BACKUP_SSH_PORT` in `/etc/memory/backup.env` on the server, and the SSH key in `/etc/memory/backup_key` with mode 600. The target needs a folder named `backups`. `systemctl start memory-backup` makes the first one; until then `/health` answers 503.
4. Run `deploy/link.sh` for a link that signs your browser in. To sign in with Google instead, create an OAuth client (a web application) in the Google Cloud console with the redirect address `https://<your address>/signin/callback`. Put `MEMORY_OWNER` (your Google account), `MEMORY_GOOGLE_ID` and `MEMORY_GOOGLE_SECRET` in `/etc/memory/google.env` on the server, and restart `memory`.

To restore a backup, stop `memory`, unpack the copy over `/var/lib/memory/notes.db`, delete `notes.db-wal` and `notes.db-shm`, make `memory` its owner, and start it again.

`GET /health` answers 200 while the database works and the last backup is under 26 hours old, and 503 with the reason otherwise.
