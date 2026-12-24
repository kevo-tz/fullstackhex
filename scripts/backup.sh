#!/usr/bin/env bash
set -euo pipefail
# backup.sh — Backup PostgreSQL database and Redis data.
# Usage: ./scripts/backup.sh [backup-dir]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/config.sh"

BACKUP_DIR="${1:-$REPO_ROOT/.backup}"
mkdir -p "$BACKUP_DIR"
# The dumps hold password hashes and sessions: readable for the owner only.
umask 077
TIMESTAMP="$(date -u +%Y%m%d-%H%M%S)"

echo "Backing up to $BACKUP_DIR ..."

# PostgreSQL backup
echo "  → postgres"
$COMPOSE_DEV exec -T postgres \
  pg_dump -U "$POSTGRES_USER" -d "$POSTGRES_DB" --clean --if-exists \
  > "$BACKUP_DIR/pg_dump-$TIMESTAMP.sql"

# Redis backup (SAVE + copy dump.rdb)
echo "  → redis"
# redis-cli exits with 0 even if Redis refuses the command, so check the answer.
# shellcheck disable=SC2016  # expanded inside the container
SAVED="$($COMPOSE_DEV exec -T redis sh -c 'REDISCLI_AUTH="$REDIS_PASSWORD" redis-cli SAVE')"
if [ "$SAVED" != "OK" ]; then
    echo "    redis backup failed: $SAVED" >&2
    exit 1
fi
$COMPOSE_DEV cp redis:/data/dump.rdb "$BACKUP_DIR/redis_dump-$TIMESTAMP.rdb"

echo "Backup complete: $BACKUP_DIR"
ls -lh "$BACKUP_DIR"/*-"$TIMESTAMP"*
