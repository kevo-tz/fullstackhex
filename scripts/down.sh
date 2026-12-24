#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/config.sh"

REPO_ROOT="$(get_repo_root)"
cd "$REPO_ROOT"

log_info "Stopping services..."

# Stop a process and everything it started (`uv run` and `bun run` start the
# actual server as a child).
stop_tree() {
    local child
    for child in $(pgrep -P "$1" 2>/dev/null); do
        stop_tree "$child"
    done
    kill "$1" 2>/dev/null || true
}

# Kill by PID files (clean shutdown)
for pidfile in "$PID_DIR"/*.pid; do
    if [ -f "$pidfile" ]; then
        read -r pid < "$pidfile" 2>/dev/null || true
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            stop_tree "$pid"
        fi
        rm -f "$pidfile"
    fi
done

# Force-free the ports and the socket used by dev stack. This also catches
# servers that outlived their PID file, without touching those of other projects.
fuser -k 8001/tcp 2>/dev/null || true
fuser -k 4321/tcp 2>/dev/null || true
if [ -S "$PYTHON_SOCK" ]; then
    fuser -k "$PYTHON_SOCK" 2>/dev/null || true
fi

# Docker compose services
$COMPOSE_DEV down 2>/dev/null || true
if $COMPOSE_MON ps -q 2>/dev/null | grep -q .; then
    $COMPOSE_MON down 2>/dev/null || true
fi

# Cleanup socket and PID dir
rm -f "$PYTHON_SOCK"
rm -rf "$PID_DIR"

# Brief wait for ports to drain
sleep 1

# Verify ports free
if fuser 8001/tcp 4321/tcp 2>/dev/null | grep -q .; then
    log_warning "Some ports still in use — retrying with SIGKILL"
    fuser -k -9 8001/tcp 4321/tcp 2>/dev/null || true
    sleep 1
fi

log_success "All services stopped, ports freed"
