#!/usr/bin/env bash
set -euo pipefail
# restore.sh — Restore PostgreSQL database and Redis data from a backup.
# Usage: ./scripts/restore.sh <backup-dir> <timestamp>
# Example: ./scripts/restore.sh .backup 20260510-120000

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/config.sh"

if [ $# -lt 2 ]; then
  echo "Usage: $0 <backup-dir> <timestamp>"
  echo "Example: $0 .backup 20260510-120000"
  echo "Available backups:"
  find "$REPO_ROOT/.backup/" -maxdepth 1 -printf '- %f\n' 2>/dev/null || echo "  (no backups found)"
  exit 1
fi

BACKUP_DIR="$1"
TIMESTAMP="$2"
PG_FILE="$BACKUP_DIR/pg_dump-$TIMESTAMP.sql"
REDIS_FILE="$BACKUP_DIR/redis_dump-$TIMESTAMP.rdb"

echo "Restoring from $BACKUP_DIR (timestamp: $TIMESTAMP)..."
echo ""

# PostgreSQL restore
if [ -f "$PG_FILE" ]; then
  echo "  → restoring postgres from $PG_FILE"
  $COMPOSE_DEV exec -T postgres \
    psql -q -v ON_ERROR_STOP=1 --single-transaction \
    -U "$POSTGRES_USER" -d "$POSTGRES_DB" < "$PG_FILE"
  echo "    postgres restore complete"
else
  echo "  → postgres: no backup found at $PG_FILE (skipping)"
fi

# Redis restore
if [ -f "$REDIS_FILE" ]; then
  echo "  → restoring redis from $REDIS_FILE"
  # Redis writes dump.rdb when it stops, and with an append-only file it does
  # not read dump.rdb at startup. So a temporary server turns the backup into a
  # new append-only file, in a folder of its own: the current data is replaced
  # only when that has worked.
  $COMPOSE_DEV stop redis
  RESTORED=true
  $COMPOSE_DEV cp "$REDIS_FILE" redis:/data/restore.rdb || RESTORED=false
  # shellcheck disable=SC2016  # expanded inside the container
  [ "$RESTORED" = true ] && $COMPOSE_DEV run --rm --no-deps -T redis sh -euc '
    cd /data
    trap "rm -rf /data/restore /data/restore.rdb" EXIT
    redis-check-rdb restore.rdb >/dev/null || { echo "not a valid Redis dump" >&2; exit 1; }
    rm -rf restore
    mkdir restore
    mv restore.rdb restore/dump.rdb
    redis-server --dir /data/restore --appendonly no --save "" >restore/log &
    server=$!
    field() { redis-cli INFO persistence 2>/dev/null | tr -d "\r" | sed -n "s/^$1://p"; }
    # Loading takes as long as it takes, but only while the server lives.
    wait_for() {
      until [ "$(field "$1")" = "$2" ]; do
        kill -0 "$server" 2>/dev/null || { cat restore/log >&2; exit 1; }
        sleep 0.2
      done
    }
    wait_for loading 0
    redis-cli CONFIG SET appendonly yes >/dev/null
    wait_for aof_rewrite_scheduled 0
    wait_for aof_rewrite_in_progress 0
    [ "$(field aof_last_bgrewrite_status)" = ok ] || { cat restore/log >&2; exit 1; }
    redis-cli SHUTDOWN NOSAVE
    wait "$server" || true
    rm -rf appendonlydir
    mv restore/appendonlydir restore/dump.rdb .
    chown -R redis:redis /data
  ' || RESTORED=false
  $COMPOSE_DEV start redis
  if [ "$RESTORED" = false ]; then
    echo "    redis restore failed; Redis runs with the data it had" >&2
    exit 1
  fi
  echo "    redis restore complete"
else
  echo "  → redis: no backup found at $REDIS_FILE (skipping)"
fi

echo ""
echo "Restore complete."
