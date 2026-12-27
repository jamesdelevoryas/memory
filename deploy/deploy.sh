#!/bin/bash
# Builds the server on its machine, installs it and restarts it.
# Usage: deploy/deploy.sh   (needs deploy/config; see config.example)
set -euo pipefail
cd "$(dirname "$0")/.."
. deploy/config
: "${MEMORY_HOST:?}" "${MEMORY_URL:?}" "${MEMORY_ADDR:?}"

ssh "$MEMORY_HOST" mkdir -p src/memory
rsync -az --delete --exclude /target --exclude /.git --exclude /.claude --exclude /deploy/config \
	--exclude '*.db*' ./ "$MEMORY_HOST:src/memory/"
ssh "$MEMORY_HOST" bash -s -- "$MEMORY_URL" "$MEMORY_ADDR" <<'REMOTE'
set -euo pipefail
cd ~/src/memory
~/.cargo/bin/cargo build --release --locked
install target/release/memory /usr/local/bin/memory
install deploy/backup.sh /usr/local/bin/memory-backup
install -m 0644 deploy/memory-backup.service deploy/memory-backup.timer /etc/systemd/system/
sed "s|@URL@|$1|; s|@ADDR@|$2|" deploy/memory.service > /etc/systemd/system/memory.service
systemctl daemon-reload
systemctl enable --now memory-backup.timer
systemctl enable memory
systemctl restart memory
sleep 1
curl -sS "http://$2/health" || { journalctl -u memory -n 5 -o cat --no-pager; exit 1; }
REMOTE
