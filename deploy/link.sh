#!/bin/bash
# Prints a link that signs one browser in to the notes page, once.
set -euo pipefail
. "$(dirname "$0")/config"
ssh "$MEMORY_HOST" "MEMORY_DB=/var/lib/memory/notes.db MEMORY_URL='$MEMORY_URL' memory link"
