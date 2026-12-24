#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$SCRIPT_DIR/.."
CERTS_DIR="$REPO_ROOT/compose/nginx/certs"

usage() {
  echo "Usage: $0 [--dev|--prod] [--domain DOMAIN]"
  echo "  --dev         Generate self-signed certificates for development"
  echo "  --prod        Set up Let's Encrypt certificates for production"
  echo "  --domain      Domain name (required for --prod)"
  exit 1
}

MODE=""
DOMAIN=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dev) MODE="dev"; shift ;;
    --prod) MODE="prod"; shift ;;
    --domain) DOMAIN="$2"; shift 2 ;;
    *) usage ;;
  esac
done

mkdir -p "$CERTS_DIR"

if [ "$MODE" = "dev" ]; then
  if [ -f "$CERTS_DIR/fullchain.pem" ] && [ -f "$CERTS_DIR/privkey.pem" ]; then
    echo "Self-signed certificates already exist in $CERTS_DIR"
    exit 0
  fi
  openssl req -x509 -nodes -days 3650 -newkey rsa:2048 \
    -keyout "$CERTS_DIR/privkey.pem" \
    -out "$CERTS_DIR/fullchain.pem" \
    -subj "/C=US/ST=Development/L=Local/O=FullStackHex/CN=localhost" 2>/dev/null
  chmod 644 "$CERTS_DIR/fullchain.pem"
  # Readable for the nginx container, which runs as another user (uid 101).
  chmod 644 "$CERTS_DIR/privkey.pem"
  echo "Self-signed certificates generated in $CERTS_DIR"
elif [ "$MODE" = "prod" ]; then
  if [ -z "$DOMAIN" ]; then
    echo "Error: --domain is required for --prod mode"
    exit 1
  fi
  # The certbot container keeps its state in compose/nginx/certs, where the
  # certbot service of compose/prod.yml finds it for renewals. Port 80 must be
  # free: run this before the first `up`.
  cd "$REPO_ROOT"
  docker compose --env-file .env -f compose/prod.yml run --rm --no-deps -p 80:80 \
    --entrypoint certbot certbot \
    certonly --standalone -d "$DOMAIN" --deploy-hook /certbot-deploy-hook.sh
  echo "Let's Encrypt certificates deployed for $DOMAIN"
else
  usage
fi
