# Storage

S3-compatible object storage via \`storage/\`. Backed by RustFS (local) or any S3-compatible endpoint (MinIO, AWS S3, Cloudflare R2).

## Configuration

| Env Var | Default | Description |
|---------|---------|-------------|
| `RUSTFS_ENDPOINT` | — | S3 endpoint. Example: `http://localhost:9000` |
| `RUSTFS_PUBLIC_ENDPOINT` | — | Public endpoint for presigned URLs. |
| `RUSTFS_ACCESS_KEY` | — | S3 access key. |
| `RUSTFS_SECRET_KEY` | — | S3 secret key. |
| `RUSTFS_BUCKET` | `fullstackhex` | Bucket name. |
| `RUSTFS_REGION` | `us-east-1` | Bucket region. |
| `RUSTFS_AUTO_CREATE_BUCKET` | `true` | Create bucket on startup if missing. |

Storage is optional — when `RUSTFS_ENDPOINT` is unset, storage endpoints return 503.

## RustFS (Local Development)

For local development without an S3 server, set `RUSTFS_ENDPOINT` to point at the Docker RustFS container (`http://localhost:9000`). Files are stored on local Docker volumes.

## Endpoints

All storage routes are nested under `/storage` (e.g. `PUT /storage/{key}`) and require authentication.

| Method | Path | Description |
|--------|------|-------------|
| PUT | `/storage/{key}` | Upload a file (streaming body). |
| GET | `/storage/{key}` | Download a file. |
| DELETE | `/storage/{key}` | Delete a file. |
| GET | `/storage` | List objects with optional `?prefix=`. |
| POST | `/storage/presign` | Generate a presigned URL. |

## Presigned URLs

Generate time-limited URLs without exposing storage credentials. `expiry_secs` must be between 1 and 604800 (7 days). Set `RUSTFS_PUBLIC_ENDPOINT` if clients reach the storage under another address than the backend does. Pass `method` (`GET` default) and `expiry_secs` (default 3600) in the request body:

```json
{
  "key": "path/to/file.txt",
  "method": "GET",
  "expiry_secs": 3600
}
```

Files are stored under `users/{user_id}/` to isolate per-user data. The API adds and removes this prefix: clients never see it.

## Streaming

Uploads and downloads are streamed. S3 needs to know the size in advance, so an upload without `Content-Length` (chunked) is first read into memory, up to 10 MB.

## Multipart Upload

For files larger than 5 MB, use multipart upload:
- `POST /storage/multipart/init` — start multipart upload.
- `PUT /storage/multipart/{key}/{upload_id}/part/{part_number}` — upload a part.
- `POST /storage/multipart/{key}/{upload_id}/complete` — finalize and assemble.
- `DELETE /storage/multipart/{key}/{upload_id}` — abort an in-progress upload.

## Size Limits

- Maximum single upload: 10 MB (larger ones get 413)
- Download size limit: 100 MB (prevents OOM from unbounded S3 responses)
- Multipart parts: 5 MB minimum, 5 GB maximum per part

## URL Safety

Object keys and prefixes are percent-encoded, so names may contain spaces, `?`, `#` or non-ASCII letters. Keys with `.` or `..` as a path segment are rejected.
