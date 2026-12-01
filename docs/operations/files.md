# Files: disk or bucket (R2)

`ctx.storage` keeps file metadata in the `files` table in Postgres. The bytes go to one of two
places:

- **Disk** (default): `FILE_ROOT/blobs/<fileId>` (`FILE_ROOT` defaults to `./data/files`; in the
  Docker image it is `/data/files`). The engine streams them from `GET /files/{id}`.
- **An S3-compatible bucket** (R2, MinIO, S3): when `VITRAL_FILES_S3_BUCKET` is set. Give each
  deployment its own prefix.

Scenes do not change: `ctx.storage.reserve`, `POST /files/{fileId}`, `ctx.storage.get` and
`ctx.storage.getUrl` behave the same in both cases.

## Scene API

| call | where | what it does |
|---|---|---|
| `ctx.storage.reserve({ tenantId, contentType })` | mutation | Returns `{ fileId, token }`. `fileId` is a ULID; `token` is a one-time upload token (32 random bytes in hex, stored only as SHA-256). `contentType` must be printable ASCII, at most 200 characters. Checks the tenant's storage quota. |
| `ctx.storage.get(fileId, { tenantId })` | query, mutation | `{ fileId, status, contentType, byteSize, sha256 }`, or `null` if the file was deleted or belongs to another tenant. |
| `ctx.storage.getUrl(fileId, { tenantId, expiresInSecs })` | query, mutation | A **relative** signed URL, `/files/<id>?exp=<unix seconds>&sig=<hex>`, or `null` if the file is not `ready`. `expiresInSecs` is an integer from 1 to 604800 (7 days), default 3600. `exp` is rounded up to a 5-minute boundary, so a URL lives between the TTL and TTL + 299 s. |
| `ctx.storage.delete(fileId, { tenantId })` | mutation | Marks the file `deleted`; the hourly sweep removes the bytes. |

## Uploading

The client uploads the raw bytes (not multipart) with the token as a Bearer header:

```bash
curl -X POST "https://api.example.com/files/$FILE_ID" \
  -H "Authorization: Bearer $UPLOAD_TOKEN" \
  --data-binary @photo.png
```

From the browser client: `client.uploadFile(fileId, token, body)` (`client/vitral.ts`). It turns
the `ws(s)://` URL of the client into `http(s)://` on the same origin. `/files` sends no CORS
headers and has no `OPTIONS` route, so a cross-origin browser upload fails its preflight: serve the
app and the engine from the same origin, or put a proxy in front.

- The request's `Content-Type` is ignored: the type is the one given to `reserve`.
- Maximum size: 100 MiB (104 857 600 bytes). A larger `Content-Length` is rejected before reading
  and the stream is cut at the limit.
- Responses (plain text):

  | status | body |
  |---|---|
  | 201 | `listo` |
  | 401 | `token is required` / `invalid token` |
  | 404 | `does not exist` |
  | 409 | `already uploaded` |
  | 413 | `supera 100 MB` |
  | 500 | `internal error` (disk, database or bucket failure; the detail goes to stderr) |

A reservation expires after an hour; the hourly sweep removes expired reservations, so in practice
an upload can still succeed for up to about two hours.

## Downloading

`GET /files/{id}?exp=…&sig=…` checks the engine's signature. A missing, expired or wrong signature,
a file that is not `ready` and a missing blob all answer **404** `does not exist`. A file over the
100 MiB cap answers **413** `the file exceeds the size limit` (not the upload's `exceeds 100 MB`). A failure
reading the signing secret or the `files` row, or presigning the bucket URL, answers **500**
`internal error`.

```bash
curl -L "https://api.example.com$SIGNED_PATH"   # -L follows the bucket redirect
```

Only these types are served inline: `image/png`, `image/jpeg`, `image/gif`, `image/webp`,
`image/avif`, `text/plain`, `audio/mpeg`, `audio/ogg`, `video/mp4`, `video/webm` (parameters such
as `; charset=…` are dropped). Everything else — including `image/svg+xml`, `text/html`, `text/csv`
and `audio/wav` — is sent as `application/octet-stream` with
`Content-Disposition: attachment; filename="<fileId>"`.

- **From disk** the response also carries `X-Content-Type-Options: nosniff`,
  `Content-Security-Policy: default-src 'none'; sandbox`, `Content-Length`,
  `Cache-Control: private, max-age=300` and `Referrer-Policy: no-referrer`.
- **From the bucket** the engine answers **302** (`Cache-Control: no-store`,
  `Referrer-Policy: no-referrer`) to a presigned URL. The presigned URL lives for whatever is left
  of `exp`, clamped between 1 s and 5 minutes, and signs `response-content-type`,
  `response-content-disposition` and `response-cache-control=private, max-age=300`, so the same
  type and disposition apply. The bytes do not pass through the engine (and R2 does not charge for
  egress).

## Bucket configuration

```bash
export VITRAL_FILES_S3_BUCKET=vitral-files
export VITRAL_FILES_S3_ENDPOINT=https://<account>.r2.cloudflarestorage.com
export VITRAL_FILES_S3_PREFIX=app1/files/        # one per deployment (default files/)
export VITRAL_FILES_S3_ACCESS_KEY_ID=...
export VITRAL_FILES_S3_SECRET_ACCESS_KEY=...
# VITRAL_FILES_S3_REGION=auto                       # R2 uses "auto" (the default)
```

Requests are path-style (`<endpoint>/<bucket>/<key>`) and signed with SigV4. The endpoint must start
with `http://` or `https://`. A leading `/` in the prefix is removed and a trailing `/` is added. If
the bucket is set but the endpoint or a credential is missing, the engine does not start. The R2 key
only needs read, write, list and delete within that bucket.

## What happens at each step

1. **Upload.** `POST /files/{fileId}` first writes to `FILE_ROOT/incoming/<fileId>.<ulid>.part` to
   measure the size and compute the SHA-256. On disk, the file is then renamed to
   `blobs/<fileId>` inside the transaction that marks it `ready`. With a bucket, the engine PUTs to
   the key `<prefix><fileId>/<ulid>` and only then opens the transaction that marks the file
   `ready`. If that transaction fails (another upload won, the token is no longer valid), the key is
   deleted. Each attempt has its own key, so the loser never deletes the winner's object. The
   `incoming/` file is removed at the end.
2. **Download.** See above.
3. **Deletion.** `ctx.storage.delete` marks the file `deleted`. The sweep runs every hour (the first
   one an hour after start-up). With a bucket, it first marks expired pending reservations as
   `deleted` (so an upload finishing right then can no longer become `ready`), then deletes
   everything under `<prefix><fileId>/` in the bucket (including attempts that died before being
   recorded) and only then the row. If R2 fails, the row stays and the next sweep retries. Each
   sweep touches at most 500 bucket files. Without a bucket, expired pending rows are deleted
   directly.

An upload whose `COMMIT` fails without knowing whether it went through does not delete its key: if
it did not commit, the row stays `pending` and the sweep cleans it up when it expires. A bucket PUT
error does not reach the client with details (host, bucket, prefix): it answers `internal error` and
the detail goes to stderr.

In `files.path` a bucket file is recorded as `s3:<key>`. Files that were already on disk keep being
served from disk after the bucket is turned on: there is no need to migrate them at once.

## Differences from disk

- **Headers.** An R2 URL cannot carry `nosniff` or the CSP header. Dangerous types (html, svg, js…)
  download as attachments in both cases, and anything that opens in the browser opens on the R2
  domain, not the app's.
- **Backups.** `vitral backup` copies the database and `FILE_ROOT`, except `incoming/` (uploads
  still in progress) and `.vitral-restore/` (restore staging and the tree kept from the previous
  restore). Bucket bytes are not in `files.zip` and do not count as missing: R2 keeps them. If you
  restore an old database,
  files deleted after that backup will no longer be in the bucket. To cover that, enable retention
  rules or versioning on the bucket.
- **Export.** `vitral export` still writes only the file manifest (`files.jsonl`: `id`,
  `tenantId`, `status`, `contentType`, `byteSize`, `sha256`, `createdAt`; deleted rows are left
  out), without bytes.

## If the bucket is removed

With `s3:` rows and no `VITRAL_FILES_S3_BUCKET`, downloading those files answers 404 and the engine
logs it to stderr. Put the configuration back to serve them. While it is missing, the sweep deletes
the rows of deleted files without being able to touch the bucket: those objects are orphaned and
must be removed by hand or with a bucket lifecycle rule.

