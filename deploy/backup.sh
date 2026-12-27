#!/bin/bash
# Copies the database to another machine each night, while the server runs,
# and drops copies older than 30 days.
set -euo pipefail
umask 077
. /etc/memory/backup.env # BACKUP_TARGET=user@host and BACKUP_SSH_PORT
port=${BACKUP_SSH_PORT:-22}
ssh=(ssh -p "$port" -i /etc/memory/backup_key -o BatchMode=yes -o StrictHostKeyChecking=accept-new)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

file=memory-$(date -u +%Y-%m-%dT%H%MZ).db.gz
# Read-only, so a missing database is an error and not an empty backup.
sqlite3 -readonly /var/lib/memory/notes.db "VACUUM INTO '$work/notes.db'"
gzip -c "$work/notes.db" > "$work/$file"
rsync -e "${ssh[*]}" "$work/$file" "$BACKUP_TARGET:backups/"
touch /var/lib/memory/last-backup

oldest=$(date -u -d '-30 days' +%Y-%m-%d)
"${ssh[@]}" "$BACKUP_TARGET" ls backups | while read -r name; do
	if [[ $name =~ ^memory-([0-9]{4}-[0-9]{2}-[0-9]{2}) && ${BASH_REMATCH[1]} < $oldest ]]; then
		"${ssh[@]}" -n "$BACKUP_TARGET" rm "backups/$name"
	fi
done
echo "backed up $file"
