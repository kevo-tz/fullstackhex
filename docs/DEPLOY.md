# Deploy

Production deployment — use `docker compose` directly. Previous Makefile targets for blue-green, canary, rollback, and health verification have been removed.

## Configuration

| Env Var | Description |
|---------|-------------|
| `DEPLOY_HOST` | Target server hostname/IP. |
| `DEPLOY_USER` | SSH user on target server. |
| `DEPLOY_PATH` | Deployment directory on target. |

## Manual Deploy

The images are built on the server, so sync the sources too, then start the production stack:

```bash
rsync -avzR --exclude target --exclude node_modules --exclude .venv --exclude "compose/nginx/certs/*.pem" \
  compose scripts backend frontend py-api .dockerignore .env "$DEPLOY_USER@$DEPLOY_HOST:$DEPLOY_PATH/"
ssh "$DEPLOY_USER@$DEPLOY_HOST" "cd $DEPLOY_PATH && docker compose --env-file .env -f compose/prod.yml up -d --build --wait"
```

nginx does not start without a certificate, and the sync leaves out your development one. Before the first `up`, run the `rsync` above, then issue the certificate on the server (its DNS records must point there, and port 80 must be free). certbot asks for an email address and agreement to its terms, so `-t` gives it a terminal:

```bash
ssh -t "$DEPLOY_USER@$DEPLOY_HOST" "cd $DEPLOY_PATH && bash scripts/deploy-tls.sh --prod --domain app.example.com"
```

Compose looks for `.env` next to the compose file, so every command names the one in the repository root with `--env-file .env`.

Inside the stack, services reach each other by name. In the production `.env`, replace `localhost` and the host ports:

```env
DATABASE_URL=postgres://app_user:<password>@postgres:5432/app_database
REDIS_URL=redis://:<password>@redis:6379
RUSTFS_ENDPOINT=http://rustfs:9000
ALLOWED_ORIGIN=https://app.example.com
```

## Stop Production

```bash
ssh "$DEPLOY_USER@$DEPLOY_HOST" "cd $DEPLOY_PATH && docker compose --env-file .env -f compose/prod.yml down"
```

## Nginx Config

| Template | Purpose |
|----------|---------|
| \`compose/nginx/upstream.conf.template\` | Blue-green upstream switching. |
| \`compose/nginx/canary.conf\` | Canary traffic split (10/90 default). |

## Production Compose

`compose/prod.yml` includes:
- nginx reverse proxy with TLS termination
- Redis, PostgreSQL, and Nginx Prometheus exporters
- Resource limits per service
- Health checks on all containers
- Certbot for automatic TLS renewal

## Deploy Lock

No automated deploy lock exists currently. Use `flock` manually if you need to prevent concurrent deployments.

## Health Verification

Poll health endpoints until all services report healthy:

```bash
ssh "$DEPLOY_USER@$DEPLOY_HOST" "curl -fk https://localhost/health"
```
