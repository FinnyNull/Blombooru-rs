#!/bin/sh
# Back up the PostgreSQL database and persistent data for the user stack.
set -eu
ROOT=/srv/blombooru
DATA_ROOT=/srv/blombooru
MEDIA_ROOT=/srv/blombooru
BACKUP_DIR="$ROOT/backups"
STAMP=$(date +%Y%m%d-%H%M%S)
DEST="$BACKUP_DIR/$STAMP"
mkdir -p "$DEST"
podman exec blombooru-postgres pg_dump -U postgres -d blombooru -Fc > "$DEST/blombooru.dump"
# The live data dir is the bind mount (secret.key, settings.json, uploads,
# custom themes), not $ROOT/data. AI model weights are excluded: they are
# large, unchanged, and re-downloadable.
tar -C "$DATA_ROOT" -czf "$DEST/data.tar.gz" --exclude='data/models' data
# The live library lives on the media mount; $ROOT/media is an empty placeholder
# directory inside the deployment folder, so archiving it produced an empty tar.
tar -C "$MEDIA_ROOT" -czf "$DEST/media.tar.gz" media
# Keep the seven most recent backups.
ls -1dt "$BACKUP_DIR"/* 2>/dev/null | tail -n +8 | xargs -r rm -rf
echo "backup written to $DEST"
