#!/bin/sh
# Runs in the certbot container after a certificate was issued or renewed.
# Copies it to where nginx.conf expects it; nginx reloads every 6 hours.
set -eu

certs=/etc/letsencrypt
# nginx runs as uid 101 and has to read the key.
install -o 101 -g 101 -m 644 "$RENEWED_LINEAGE/fullchain.pem" "$certs/fullchain.pem"
install -o 101 -g 101 -m 400 "$RENEWED_LINEAGE/privkey.pem" "$certs/privkey.pem"
