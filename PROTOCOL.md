# Drime API — reverse-engineered notes (for drime-od)

Sources: Drime desktop 2.9.307 (`app.asar` JS + `drime-syncd.exe` strings), web app
`app.drime.cloud/build/assets/*` (main, sidebar, drimev-layout, vault-routes chunks), 2026-11-18.
The desktop sync daemon is a fork of Infomaniak kDrive's sync engine (same `sync` table schema:
`supportVfs`, `virtualFileMode`, `navigationPaneClsid`, listing cursors).

Base: `https://app.drime.cloud/api/v1`, `Authorization: Bearer <token>`.
Rate limit: `x-ratelimit-limit: 10000`/min **per account** (shared by every client of the account).

## Drive (plain)

| Purpose | Request |
|---|---|
| Current user | `GET users/me` |
| Workspaces | `GET me/workspaces` |
| Full tree (paged) | `GET sync/tree?limit=5000&cursor=<last id>` |
| Change feed | `GET sync/changes?cursor=<n>`, long-poll `GET sync/poll?cursor=<n>` |
| Folder listing | `GET drive/file-entries?workspaceId=<w>&parentIds=<id>&perPage=500&page=<n>` |
| Entry | `GET file-entries/<id>?workspaceId=<w>` |
| Download | `GET file-entries/download/<hash>` (302 → storage URL, 5–10 s) |
| Create folder | `POST folders` `{name, parentId}` |
| Small upload | `POST uploads` multipart (`file`, `parentId`, `relativePath`) |
| Large upload | `s3/multipart/create` → `s3/multipart/batch-sign-part-urls` → PUT parts → `s3/multipart/complete` → `s3/entries`; abort `s3/multipart/abort`; resume `s3/multipart/get-uploaded-parts` |
| Replace content | `file-entries/<id>/s3-multipart-replace/{create,finalize}` |
| Move | `POST file-entries/move` `{entryIds, destinationId}` |
| Rename | `PUT file-entries/<id>` `{name}` |
| Delete | `POST file-entries/delete` `{entryIds, deleteForever}` |
| Max file size | `GET uploads/server-max-file-size` |
| Push | Pusher channel (desktop: "remote push mode ON (Pusher primary, long-poll parked)") |

## Vault (end-to-end encrypted, rclone-crypt compatible)

### Listing — avoid the HTTP 500
The desktop daemon requests `vault/file-entries?vaultId=<v>&all=1` in **one** call; with ~16k
nodes this times out server-side (HTTP 500 after ~60 s). The web app pages instead:

```
GET vault/file-entries?vaultId=<v>&all=1&fields=index&page=<n>&perPage=2000   (3 attempts per page)
GET vault/file-entries?vaultId=<v>&all=1&since=<indexCursor>                   (incremental)
```

### Vault object
`GET vault` / `vault/<id>` → `{id, name, salt (base64, 16 B), check ("v2:" + base64url), iv?, ...}`.

### Key derivation
```
k = scrypt(password_utf8, salt, N=16384, r=8, p=1, dkLen=80)
dataKey = k[0:32], nameKey = k[32:64], nameTweak = k[64:80]
```
(when salt is absent: rclone default salt `A8 0D F4 3A 8F BD 03 08 A7 CA B8 3E 58 1F 86 B1`)

### Password check
`check = "v2:" + base64url_nopad( "RCLONE\0\0" || nonce[24] || secretbox(validator, nonce, dataKey) )`
Unlock succeeds iff secretbox_open with dataKey succeeds.

### Per-file key
`entry.wrapped_file_key` (base64) = `nonce[24] || secretbox(fileKey[32], nonce, dataKey)`.
If absent/empty → legacy file, content key = dataKey.
Uploads send `wrappedFileKey` alongside the encrypted body.

### Content
rclone crypt file format:
`"RCLONE\0\0" || baseNonce[24] || for each 64 KiB plaintext block: secretbox(block, nonce_i, fileKey)`
with `nonce_i = baseNonce + i`, the nonce read as a **big-endian** number (Drime's `addToNonce`;
stock rclone counts little-endian, so these files are NOT rclone-compatible past block 0), MAC 16 B per block.
`encSize = 32 + n + ceil(n/65536)*16`.
Download: `GET file-entries/download/<hash>?encrypted=true` (supports Range → random access per block).

### Names
Like rclone "standard" filename encryption, but **not byte-identical** to it:
- padding: append `16 - len%16` **zero bytes** (always 1..16), strip trailing `\0` on decrypt (rclone uses PKCS#7)
- cipher: EME (rfjakob/eme construction) over AES-256 with nameKey, tweak = nameTweak
- encoding: **RFC 4648 standard base32** (`A–Z2–7`), lowercased, no `=` padding (rclone uses base32hex)
Each path segment separately; the server stores the encrypted segment as `name`.

### Vault mutations
`vault/file-entries/move`, `vault/file-entries/copy`, `vault/delete-entries`,
`vault/entries/<id>/replace-content`, folder create via `vault-create-folder` equivalent
(`POST vault/folders`? — to confirm live).
