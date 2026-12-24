# TLS Certificate Management

## Automatic Renewal

The certbot container (`compose/prod.yml`) runs a loop that attempts renewal every 12 hours:

```yaml
entrypoint: "/bin/sh -c 'trap exit TERM; while :; do certbot renew --webroot -w /var/www/certbot --deploy-hook /certbot-deploy-hook.sh; sleep 12h & wait $${!}; done'"
```

Certificates are stored in `compose/nginx/certs/` (mounted at `/etc/letsencrypt` inside the container). After a renewal, `compose/nginx/certbot-deploy-hook.sh` copies the certificate to `fullchain.pem` and `privkey.pem` in that folder, where nginx reads it. nginx reloads every 6 hours, so it picks the new one up by itself.

## Manual Renewal

```bash
# Trigger renewal check
docker compose --env-file .env -f compose/prod.yml exec certbot certbot renew --webroot -w /var/www/certbot --deploy-hook /certbot-deploy-hook.sh

# Reload nginx to use renewed certificates
docker compose --env-file .env -f compose/prod.yml exec nginx nginx -s reload
```

## Monitoring

Check certbot logs for renewal failures:

```bash
docker compose --env-file .env -f compose/prod.yml logs certbot
```

Add a Prometheus alert for certificates expiring within 30 days using the `certbot` exporter or an external TLS monitoring service.

## Certificate Paths

| File | Container Path | Host Path |
|------|---------------|-----------|
| Full chain | `/etc/letsencrypt/live/<domain>/fullchain.pem` | `compose/nginx/certs/live/<domain>/fullchain.pem` |
| Private key | `/etc/letsencrypt/live/<domain>/privkey.pem` | `compose/nginx/certs/live/<domain>/privkey.pem` |

Nginx reads certificates from `/etc/nginx/certs/` which maps to `compose/nginx/certs/` on the host.

## Initial Setup

Use the convenience script for first-time setup:

```bash
# Self-signed certificates for local development
bash scripts/deploy-tls.sh --dev

# Let's Encrypt certificates for production (requires DNS records pointing at the server)
bash scripts/deploy-tls.sh --prod --domain your-domain.com
```

Or manually:

```bash
# First-time certificate issuance, before the first `up`: nginx needs the certificate to
# start, so port 80 is still free (requires DNS records pointing at the server)
docker compose --env-file .env -f compose/prod.yml run --rm --no-deps -p 80:80 --entrypoint certbot certbot \
  certonly --standalone --deploy-hook /certbot-deploy-hook.sh -d <domain>
```

## Troubleshooting

- If renewal fails, check port 80 is reachable from the internet (certbot uses HTTP-01 challenge)
- Certificate files must be readable by nginx user (UID 101)
- nginx uses a changed certificate after its next reload (at most 6 hours)
