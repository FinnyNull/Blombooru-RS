# Blombooru Rust — Implementation Plan

Goal: a Rust reimplementation of Blombooru (Python/FastAPI) that is a
**storage-drop-in replacement**. Pointed at an existing Python install's four
volumes — `pgdata`, `media`, `data`, `redisdata` — it works with no conversion,
no re-login, and no re-upload: the user swaps the `web` image and restarts.

**Status (2026-12-19):** P0–P6 code complete — `cargo test` **520 passed**
(0 ignored; 329 new property/regression tests), `cargo clippy --all-targets`
clean, `cargo fmt --check` clean. All frontend-referenced endpoints
implemented plus residual swarm fixes (range video, commit implications,
embedded EXIF breadth, date bounds, AVIF stripped cache, P5 memory/checkpoints/
download integrity). Read-path optimizations + additive index migration
(`20261219000001`) cut selective tag list search from 215 ms to ~2.2–2.8 ms
(~77–98×) and autocomplete 10–11× with 86/86 API responses unchanged. Public
amd64-only GHCR images `latest`, `latest-cuda`, `legacy-cuda` published by
final run `50542048693` (commit `7855204`, 6m42s); live was reset from the
private repo (`FinnyNull/Blombooru-rs-private`) into a bind-mount Podman
Quadlet deployment using the existing `/mnt/media/selfhost/blombooru` data
in place (16 media, 128,784 tags, login + smoke 11/11) with `latest` digest
`sha256:64c88b1b…`; Docker Engine smoke re-run `50539569559` passed. CUDA
images GPU-verified on the RTX 4060 box with actual GPU memory use and
sub-second PixAI fp16 inference. Private mirror has a gitleaks history scan
workflow + allowlist for the test-only JWT fixture (no leaks).

## Scope

- **Linux only** (release images currently amd64 only; CUDA images amd64-only).
- Two first-class installs, chosen by the user at install time:
  - **Docker Compose** (`compose.yml`, named volumes)
  - **Podman + Quadlet** (`quadlet/`, named volumes)
- **No Docker ↔ Podman migration** in v1. The only promised migration is
  Python → Rust *within* the same engine (image swap, same volumes).
- Redis, ffmpeg transcoding, local AI tagging, and the shared-tags DB are
  **runtime-optional subsystems**: probed/configured at startup, never blocking.

## 1. Compatibility contract, per volume

### 1.1 `pgdata` — PostgreSQL 17 (the hard constraint)

- **Stay on `postgres:17`.** A PG17 data directory does not start on other majors.
- **Table/column names verbatim** (upstream `backend/app/models.py`):
  `blombooru_users`, `blombooru_media`, `blombooru_tags`, `blombooru_media_tags`,
  `blombooru_tag_aliases`, `blombooru_tag_implications`,
  `blombooru_implication_targets`, `blombooru_implication_implied`,
  `blombooru_albums`, `blombooru_album_media`, `blombooru_album_hierarchy`,
  `blombooru_api_keys`, `blombooru_booru_config`.
  (The optional shared-tags database is a separate Postgres, out of this schema.)
- **Native PG enum types with upstream names/labels** — e.g. `ratingenum`
  (`safe|questionable|explicit`), tag categories
  (`general|artist|character|copyright|meta`), file types (`image|video|gif`) —
  plus upstream `ix_*` index naming. Exact type names are verified against a real
  database (`\dT+`) before migrations are written, never guessed. In Rust, enum
  columns are bound via `::text` casts or `#[sqlx(type_name = "...")]`; a second
  enum type is never created.
- **SERIAL primary keys** with owned sequences; inserts omit the id.
  Restores that insert explicit ids reset sequences via
  `setval(pg_get_serial_sequence(...))`.
- **JSONB columns** (`blombooru_media_tags.implied_by`,
  `blombooru_tag_implications.target_tag_patterns`) map to `serde_json::Value`.
- **Legacy auth data must verify** or every migrated user is locked out:
  - Passwords: PBKDF2-HMAC-SHA256, 100 000 iterations, stored as
    `<salt_hex>$<hash_hex>` where the salt fed to PBKDF2 is the **UTF-8 bytes of
    the 64-char hex string** (upstream `auth.py`).
  - Sessions: JWT HS256 signed with `secret_key` from `data/settings.json`,
    `sub=<username>`, 30-day `exp`, cookie `admin_token`.
  - API keys: `key_hash = sha256("blom_…")` hex, `key_prefix`, `permission`
    (`read|write|admin`). Keys are accepted via `Bearer`, bare header, HTTP
    Basic (key as password), `?api_key=`, and Danbooru `login`+`api_key` params.
- **Additive-only migrations.** Upstream's boot migrations
  (`backend/app/database.py`: `phash`, `transcoded_path`, `custom_date`,
  parent/sort columns, share/description columns, album cached columns and sort
  positions, tag `rating`, API-key `permission`, media-tags implied columns,
  bigint `file_size`, source→TEXT, JSON→JSONB, …) are ported as a baseline using
  `CREATE TABLE/INDEX IF NOT EXISTS` + `ADD COLUMN IF NOT EXISTS`, so current
  *and older* Python `pgdata` volumes upgrade in place. Upstream
  `SCHEMA_VERSION = 19`; Rust tracks its own history in a new additive table
  (unknown to Python, so rollback to the Python image still boots).
  Never rename or drop user tables/columns.

### 1.2 `media`

Container layout (DB stores these paths **relative to `/app`**, forward slashes;
absolute host paths are never written to the DB):

```
media/original/<file>            # uploads flat; filesystem scans may add subfolders
media/thumbnails/<stem>.webp     # ≤320×320, WebP q80 (legacy .jpg tolerated on read)
media/transcoded/<relpath>.…     # mirrors the subpath under original/
media/cache/stripped/…           # derived, disposable
```

- Serve `media.path` / `thumbnail_path` / `transcoded_path` exactly as stored
  (normalize `\` → `/` on read for Windows-created Python installs).
- **File hash = MD5 hex of contents** (upstream `calculate_file_hash`; the
  64-char column holds a 32-char MD5). MD5 is required for dedupe/scan
  compatibility — not SHA-256.
- Filename sanitization (240-byte cap, charset, `_N` uniqueness suffixes) is
  ported from `media_helpers/paths.py` so new uploads land identically.
- Thumbnails for stills: `image` crate (Lanczos, WebP). AVIF decoding is
  enabled on Linux via the `avif-native` feature (target-specific dependency;
  Windows dev builds keep the lighter feature set; the Dockerfile builder
  installs meson+ninja+nasm and builds dav1d statically). Video frames and
  transcoding: `ffmpeg` binary **probed at startup** — if absent, serve
  originals and skip thumbs/transcodes, regenerating later (optional subsystem).

### 1.3 `data`

```
data/settings.json            # critical — see below
data/custom_themes.json       # custom theme registry
data/custom_themes/<id>.css   # served at /data/themes/
data/custom_models.json
data/models/                  # downloaded WD tagger models (optional subsystem)
data/custom_models/
data/custom_backgrounds/      # files referenced by settings.custom_background
data/ai_tagger_jobs/          # tagger job state
```

- **`settings.json` is loaded and saved as `serde_json::Value` and merged,
  never round-tripped through a strict struct.** Unknown keys (theme,
  keybindings, `wd_tagger`, `metadata_parsers`, sidebar buttons, …) survive forever.
- **Precedence replicates upstream:** `settings.json` values win over `.env` for
  `database.*`, `redis.*`, `shared_tags.*`, `app_name`, theme, language;
  `BLOMBOORU_SECRET_KEY` env overrides the file's `secret_key`.
- **`secret_key` is never regenerated** when the file exists — rotating it would
  silently log everyone out. It is generated only on a fresh install.
- **First-run detection:** file present with `first_run: false` (or a populated
  users table) ⇒ migrated install: connect and serve, no onboarding.
  Empty/fresh ⇒ create schema + admin (from `BLOMBOORU_ADMIN_*` env, else the
  onboarding page) and write `settings.json`.
- Directory tree is created on boot if missing, as upstream does.

### 1.4 `redisdata` — disposable by design

Redis is cache-only upstream; losing this volume must lose nothing.

- Connection config/precedence as in Python (`redis.enabled` in settings →
  `REDIS_ENABLED` env → host/port/db/password), short connect timeout,
  **fail-open**: unreachable ⇒ in-process no-op cache, app unaffected.
- Upstream key scheme reused: JSON-string values (`SET … EX 3600`), keys
  `{prefix}:{md5(url + api_key_component)}` with prefixes `media_list`,
  `media_detail`, `search`, `danbooru`, `tags`, `tag_detail`, `tags_list`,
  `autocomplete`, `related_media`, `album_tree`, `album_autocomplete`;
  invalidation = scan-delete by prefix.
- Foreign/legacy values in a migrated `redisdata` are tolerated (miss ⇒ recompute).

### 1.5 Host-folder (bind-mount) variant — personal deployment, not a default

Shipped defaults are named volumes for new users (below). The maintainer's own
deployment additionally keeps all four volumes as plain folders under one
personal host root — `/mnt/media/selfhost/blombooru/` on that machine — and the
bind variant takes the root from an operator-set `BLOMBOORU_HOST_ROOT` with
**no built-in default** (that path is an example from the maintainer's machine):

| Host folder | Volume key | Container path |
|---|---|---|
| `$BLOMBOORU_HOST_ROOT/pgdata` | `pgdata` | `/var/lib/postgresql/data` |
| `$BLOMBOORU_HOST_ROOT/media` | `media` | `/app/media` |
| `$BLOMBOORU_HOST_ROOT/data` | `data` | `/app/data` |
| `$BLOMBOORU_HOST_ROOT/redisdata` | `redisdata` | `/data` |

Container paths are unchanged, so DB-relative `media/…` paths and
`settings.json` location are unaffected. Ownership: Docker (rootful) expects
`pgdata` owned by in-image postgres (999) and `media`/`data` writable by uid
1000; rootless Podman needs `:U` + `podman unshare chown` fixups and `:Z` for
SELinux. Ship as `compose.bind.yml` override (Docker) / `Volume=…:Z,U` units
(Podman); named-volume defaults avoid all of this for new users.

## 2. Deployment artifacts

| | Docker | Podman |
|---|---|---|
| File(s) | `compose.yml` | `quadlet/` (`*.network`, `*.volume`, `*.container`) |
| Service names | `web`, `db`, `redis` (profile `cache`) | `blombooru-web`, `blombooru-db`, `blombooru-redis` (optional unit) |
| Volumes | `<project>_pgdata`, `_media`, `_data`, `_redisdata` | `blombooru-pgdata`, `-media`, `-data`, `-redisdata` |
| Ports | `${APP_PORT:-8000}` | `PublishPort=8000:8000` (edit unit for other ports) |
| Network/DNS | Compose network, hosts `db`/`redis` | Quadlet network, hosts `blombooru-db`/`blombooru-redis` |

Container-side mount paths are identical in both: `/app/media`, `/app/data`,
`/var/lib/postgresql/data`, `/data`. The app binds `0.0.0.0:$APP_PORT`
(Docker `UVICORN_PORT` env kept for compat) / 8000 (Quadlet).

**New-user flow (both):** copy files + create `.env` (passwords, optional admin
credentials) → start → schema and admin are auto-created on first boot →
log in at `http://localhost:8000`. Podman adds `loginctl enable-linger`.
**Upgrade flow (Docker, Python → Rust):** `docker compose down` (never `-v`),
change only the `web` image, `docker compose up -d` — same project folder means
the same `<project>_*` volumes attach.

## 3. Images

Same application code in all images; only bundled extras differ.

| Image tag | Contents | For |
|---|---|---|
| `latest` (default) | Rust app + ffmpeg; no bundled `libonnxruntime` — boots plain, external HTTP tagger only | most users |
| `latest-cuda` (recent) | + recent runtime supplying `libonnxruntime` via `LD_LIBRARY_PATH`: `onnxruntime-gpu==1.23.2`, `nvidia-cudnn-cu12==9.24.0.43` (+ CUDA 12.9 libs); local inference implemented | current NVIDIA driver/GPU |
| `legacy-cuda` | + legacy runtime supplying `libonnxruntime` the same way: `onnxruntime-gpu==1.22.0`, `nvidia-cudnn-cu12==9.10.2.21` **instead** of the above | older driver/GPU the recent runtime rejects |

- The pins are upstream's Python wheel names from `requirements-cuda.txt`.
  The P5 spike is settled: the `ort` crate (`2.0.0-rc.15`, `load-dynamic`,
  `api-22`, explicit CUDA provider; `half` for fp16) loads
  `libonnxruntime` dynamically — supplied by the CUDA images via
  `LD_LIBRARY_PATH`, absent (harmlessly) in the plain image. GPU-verified on
  a Linux box (RTX 4060, `localhost/blombooru-rs:test-cuda`, PixAI fp16:
  predict + `/test` succeeded; cuda-without-GPU returns 500).
- CUDA images are amd64-only initially. GPU passthrough follows upstream's
  `hwaccel` pattern: Docker device reservation (`nvidia.com/gpu`) /
  Podman CDI (`--device nvidia.com/gpu=all` in the web Quadlet unit).
- `BLOMBOORU_WD_TAGGER_DEVICE=auto|cuda|cpu` keeps upstream semantics; `cuda`
  on a non-CUDA image must **fail loudly**, never silently fall back to CPU.
- The app runs as uid 1000 (`appuser`), matching the Python image, so migrated
  `media`/`data` files under rootful Docker stay writable.

## 4. Stack and module layout

| Layer | Choice | Why |
|---|---|---|
| HTTP | Axum (Tokio) | tower middleware (static, range, tracing) |
| DB | sqlx + embedded migrations | raw SQL, verbatim identifiers; no ORM inventing names/enums/indexes |
| Templates | Tera | Jinja2-like; upstream templates port mechanically |
| Frontend assets | upstream `frontend/static/` copied verbatim | 93 JS files + CSS themes already speak the upstream APIs |
| JSON/settings | `serde_json::Value` | §1.3 merge preservation |
| Images | `image` crate (WebP) | stills/thumbnails in-process |
| Video | `ffmpeg` binary, probed | optional at runtime |
| Crypto/hash | `md5`, `sha2`, `pbkdf2`, `hmac` | exact legacy formats (§1.1–1.2) |
| Redis | `redis` crate behind a trait | `Cache { Noop, Redis }` selected at startup |
| AI tagging | trait backends | `Disabled` default; external HTTP clients + local ONNX (`ort` load-dynamic, §3) with `fallback_to_local` |

Module layout mirrors upstream route names (`routes/media`, `routes/admin`,
`routes/uploads`, `routes/danbooru`, `albums`, `tags`, …) so porting diffs
against the Python stay reviewable.

## 5. Behavior parity targets

- JSON response shapes identical to upstream `schemas.py`; Danbooru v2 API
  compatibility endpoints for third-party clients.
- Auth surface: cookie JWT, Bearer/Basic/query API keys, permission tiers
  (`read` never writes; only `admin` reaches `/api/admin`), `require_auth`
  secure mode, `admin_mode` cookie as a UI gate only, login rate limiting
  (per-IP, 5 failures → 15-min ban, window anchored at first failure, success
  clears; 429 detail + remaining-attempts 401 detail), trusted-proxy CIDRs
  (`BLOMBOORU_TRUSTED_PROXIES` gates `X-Forwarded-For` parsing).
- Danbooru search syntax port (tokens → canonicalizer → query builder →
  sorting), rating filters/shorthands, alias/implication resolution on read
  and write with `implied_by` bookkeeping.
- Tag post-count maintenance, rating escalation, per-media-type auto tags,
  album cached rating/count recomputation at upstream's trigger points.
- Similarity (category-weighted TF-IDF) and near-duplicate pHash (256-bit PDQ
  hex in `media.phash`): in-process indexes rebuilt from the DB at startup and
  rebuilt on mutation; no external service required.

## 6. Optional subsystems (runtime-selected, never blocking)

Each logs `enabled|disabled|degraded` at startup and is reported in the admin
System panel:

- **Redis cache** — §1.4; off ⇒ no-op cache.
- **ffmpeg** — transcoding/video thumbs; absent ⇒ originals only, regen later.
- **AI tagger** — `Disabled` default → external HTTP (upstream client contract:
  multipart/base64 formats, auth header/prefix, timeout; clients
  `blombooru_tagger`/`danbooru_autotagger`/generic with `fallback_to_local`)
  and local ONNX (§3: model registry/labels CSV/PixAI/Camie/TXT, WD/EVA02/PixAI
  preprocessing, threshold/category extraction, multi-frame aggregation,
  blacklist/DB alias+implication postprocess, HF cache downloads, custom
  models in `data/custom_models/` + `data/custom_models.json`). Routes:
  settings, load, test, predict/predict-batch/predict-stream,
  external/test-connection, custom-models, model delete/status,
  download+cancel, jobs CRUD/resume/promote. Job state under
  `data/ai_tagger_jobs/` is rebuilt safely across restarts.
- **Shared-tags DB** — second Postgres behind `shared_tags.enabled`;
  unreachable ⇒ local tags only, as upstream.

## 7. Phases

- **P0 — Scaffold + compatibility harness.** Workspace, Axum skeleton,
  Docker/Quadlet artifacts, CI (Linux: Docker on Debian/Ubuntu, rootless
  Podman + SELinux on Fedora; named-volume **and** bind-mount boots).
  Golden fixture: a small library seeded by the *Python* app, its four volumes
  snapshotted; every later phase tests against copies. Auth vectors
  (PBKDF2 verify, JWT accept, MD5) as unit tests.
- **P1 — Read path (MVP).** Config/settings (§1.3), additive migrations (§1.1),
  auth (login/JWT/API keys), media list/detail/search, tags, albums,
  file/thumbnail serving, sharing views, Danbooru read API, static assets +
  Tera templates.
  *Acceptance:* boots on the Python fixture volumes (named-volume and
  bind-mount), logs in with the Python-created admin, API responses match upstream.
- **P2 — Write path.** *(Maintenance slice done: scan-media, relink-media,
  thumbnail generate/regenerate, library transcode + status, near-duplicate
  pHash backfill, toggle-admin-mode, update-admin-username. Tag/album slice
  done: tag get/put/delete/merge-into, bulk-category/rating, bulk-create,
  clear-tags, search-tags, check-alias, cleanup-aliased-tags, CSV import,
  simulate apply-aliases/tag-ratings, album create/update/delete(+cascade),
  media add/remove, media/sub-album/root reorder (+clear), recalculate,
  prune — all verified on a test copy and smoke-tested live. Upload-session
  slice done: sessions (create/get/delete), staged files + untracked files,
  item PATCH/bulk-update/delete/analyze, pending tags/albums, folder
  mapping, session near-duplicates, commit; chunked single uploads
  (upload-chunk/upload-finalize) and archive uploads (archive-chunk/
  extract-archive/archive-file/archive-cleanup) with startup+periodic
  expiry cleanup. Remaining: URL/booru importers, update-post flows
  (update-file-finalize/update-from-source), gallery batch endpoints,
  sharing endpoints.)* Uploads (single, zip/tar.gz archives, chunked resumable
  sessions + commit), filesystem scan, URL/booru import, media CRUD +
  parent/children reorder, tag CRUD + aliases/implications, albums
  CRUD/hierarchy/manual sort, sharing management, admin (settings, themes,
  keybindings, custom background, API keys, thumbnail maintenance).
- **P3 — Integrations & derived data.** *(URL-import slice done: probe/proxy
  with SSRF validation + manual redirects, booru detection/parsing for
  Danbooru/Gelbooru/Philomena/Szurubooru/Shimmie/Blombooru with config
  credentials + proxy, DB tag enrichment; update-post flows:
  update-file-finalize (chunked replacement) and update-from-source
  (merge/replace tags, rating escalation, filename rename, in-place file
  replacement from URL or staged item, additive albums). Batch/sharing
  slice done: batch (tags_only/ai_metadata/info/full projections),
  batch-metadata, batch-scan-dates, bulk-update-tags/ratings/metadata
  (single-transaction tag updates with pattern-aware implication
  validation/expansion), share create/remove/settings, public
  /api/shared/* with stripped-cache serving (legacy migration, animated
  GIF preservation, LRU eviction) and Range/chunked file serving.
  Sidecar/AI metadata slice done: `sidecar_parsers.rs` mirrors upstream
  `services/metadata_parsers/` — GalleryDlParser (sniff/reject LoliSnatcher,
  categorized/fallback tags, rating, source reconstruction, DText artist
  commentary, pools, dates), LoliSnatcherParser (camelCase + legacy, category
  validation, safebooru rating, booru-date fallback), ExifXmpParser (.xmp
  sidecar local-name extraction + earliest created date, merged over embedded
  PNG chunks/JSON/XMP and EXIF JSON dicts via `exif_metadata_field_map`);
  factory order from `settings.json -> metadata_parsers` (one parser chosen,
  `metadata_source` = parser name). Wired into upload staging + untracked
  exact/stem sidecar matching, `auto_apply_ai_tags` prompt tags at staging,
  and `batch-scan-dates`. `batch_share::extract_media_metadata` now quarantines
  PNG/graph prompt chunks, calls `normalize_ai_metadata`, emits `ai`
  (A1111/ComfyUI/SwarmUI/Fooocus/NovelAI/InvokeAI + `prompt_tags`), keeps
  top-level `prompt` a string, and pop duplicates of `workflow`; `batch-scan-dates`
  uses the suite. Verified on the test copy (staged items + commit tags/categories/
  dates + untracked full-name sidecar + scan-dates sidecar origin) and live
  read-only smoke. Parity follow-ups done: shared embedded metadata (PNG eXIf,
  JPEG APP1 XMP+EXIF, WebP EXIF/XMP chunks, bare TIFF), broader date
  parsing/offset/digitized/XMP dates + explicit date coercion, name-aware
  implication expansion for not-yet-DB proposed tags (`implied_by` tag names),
  default `metadata_parsers` in `default_settings`, `auto_apply_ai_tags`
  Python truthiness, hardened `parse_xmp_packet`. Residuals: commit-time
  expansion still ID-only for pattern-only implications (preview
  `pre_implied` carries names); JPEG Extended XMP/AVIF/JXL/GIF embedded EXIF
  not covered; `parse_ts` explicit/unbounded (bounds in `resolve_date`).
  P3 complete.)*
  Booru importers (Danbooru, Gelbooru,
  Philomena, Shimmie, Szurubooru; SOCKS5/HTTP proxy from settings), sidecar
  metadata parsers (gallery-dl, LoliSnatcher, EXIF/XMP), AI-metadata prompt
  extraction (A1111/ComfyUI/SwarmUI/…), similarity + near-duplicate indexes,
  stripped-metadata cache.
- **P4 — Backup/restore compatibility.** *(Done: tags CSV export, media ZIP,
  full backup ZIP export (`backup.json` schema_version 19), full restore
  (tags/media/albums/implications/booru/themes/settings + custom
  background), onboarding-with-backup import; verified round-trip on a test
  copy and live. Added `zip` + `futures-core` deps for archive/streaming.)*
  Read/write upstream's full-backup ZIP
  (`backup.json` with `schema_version: 19`, `tags.csv`, media by hash, custom
  themes/backgrounds; settings export excludes `secret_key`, `database`,
  `redis`, `shared_tags`, `first_run`). Rust restores Python backups and
  ideally vice-versa. No new backup format is introduced.
- **P5 — Local AI tagger.** *(Done: `src/ai_tagger.rs` + `interface_api`/main
  wiring — registries/labels, preprocessing, postprocess, external clients
  with `fallback_to_local`, settings/load/test/predict(-batch/-stream)/
  external-test/custom-models/model-download-cancel-delete-status/jobs
  routes; `ort` 2.0.0-rc.15 `load-dynamic` + explicit CUDA provider,
  `BLOMBOORU_WD_TAGGER_DEVICE=auto|cuda|cpu` with fail-loud CUDA EP
  registration (`error_on_failure` propagated; auto EP selection disabled
  via `PreferCPU`). **Both published CUDA images GPU-verified on the RTX
  4060**: `onnxruntime-gpu[cuda]` supplies cuda-runtime/cufft/curand; GPU
  memory `38 -> 3144 MiB` during PixAI fp16 test, inference `0.59 s`
  (`latest-cuda`) / `0.75 s` (`legacy-cuda`), predict 200 with tags (older
  provider label-only check could mask CPU fallback at `~26.9 s`). Residuals
  addressed: serialized
  inference/load/unload, CPU arena off on CUDA, thread cap, adaptive batch
  OOM halving, streamed cleanup, idle unload, on-disk job/stream checkpoints
  + resume/frame progress/SSE progress, HF metadata size/SHA-256/etag
  verification + atomic rename, strict snapshot model detection. Remaining:
  huge repeated PixAI inference can still be memory-heavy on 14 GB boxes;
  stream cancel stops between items; HF metadata-unreachable fallback uses
  size/non-empty.)*
  Mechanism spike (§3), external-ready local WD ONNX inference from
  `data/models/` + `custom_models.json`, shipped in both `latest-cuda` and
  `legacy-cuda` images. Verified: each CUDA image passes a real GPU
  inference smoke test (actual GPU allocation + latency), so silent CPU
  fallback cannot pass; legacy compatibility was tested on the current
  driver/RTX 4060 only.
- **P6 — Hardening.** *(Done: upgrade/downgrade/rollback documentation in
  `README.md` (Docker Compose + Quadlet, `down` never `-v`, web-image-only
  swap incl. Rust→Python, runtime-optional Redis/ffmpeg/AI/shared-tags,
  image-tag/architecture table); GHCR placeholders replaced with
  `ghcr.io/finnynull/blombooru-rs` (owner from `gh auth` / existing
  `FinnyNull/Blombooru-rs` repo) in `compose.yml`, `hwaccel.yml`, `quadlet/`,
  `README.md`, `Dockerfile`; amd64-only release workflow
  `.github/workflows/release.yml` (`latest`, `latest-cuda`, `legacy-cuda`, all
  amd64-only; `build-binary` compiles once, `final-prebuilt` /
  `cuda-latest-prebuilt` / `cuda-legacy-prebuilt` push images; CUDA runtime
  bases built separately by `.github/workflows/cuda-base.yml` from
  `Dockerfile.cuda-base`; no GHA cache export/QEMU; semver tags on `v*`
  pushes - running/published via branch dispatch);
  rollback smoke test `scripts/rollback-smoke.sh` **run on the test box**:
  upstream Python `ghcr.io/mrblomblo/blombooru:latest` booted on a copy of
  the Rust-migrated test library (`GET /` 200,
  `GET /api/media/?limit=1` 200), live stack untouched. **Range video serving
  fixed + live-tested** (`serve_media_range` in `api.rs`/`batch_share.rs`;
  shared + authenticated media `Range`, suffix/open-ended, 416 with
  `Content-Range: bytes */len` for unsatisfiable/reversed/`-0`, 206 chunked
  video, streamed range bodies, `Content-Length`; E2E passed on isolated
  copy; multi-range serves first range only); **login rate limiting implemented** upstream-style in
  `src/login_rate_limiter.rs` (per-IP, 5 failures → 15-min ban, window
  anchored at first failure, success clears, `BLOMBOORU_TRUSTED_PROXIES` XFF
  parsing, 429 + remaining-attempts 401 details; E2E verified on test copy);
  **AVIF decoding enabled on Linux** (`avif-native`; builder builds dav1d
  statically; `sniff_type` recognizes `ftyp avif/avis` before mp4; E2E:
  64×48 decode, phash, thumbnail). Publishing **done**: branch
  `storage-port` pushed on `FinnyNull/Blombooru-rs`; amd64-only tags
  `latest`, `latest-cuda`, `legacy-cuda` published public to
  `ghcr.io/finnynull/blombooru-rs` and anonymously pullable; live Quadlet
  runs the pulled `latest` digest `sha256:6d11e25f…` (final run `50539542833`,
  commit `51e6c62`, 6m11s; `latest-cuda` `sha256:8a028776…`, `legacy-cuda`
  `sha256:b868b37c…`). Docker Engine smoke passed on GitHub Actions
  (`docker-engine-smoke.yml`, re-run `50539569559` after the final Dockerfile
  and migration changes). Remote `main` is a divergent tree
  and was left untouched — see HANDOFF.md.)* Completed: rollback smoke test
  (Python boots on a Rust-migrated copy), upgrade/downgrade documentation,
  amd64-only release pipeline for all three image tags, login rate limiting,
  AVIF decoding, live Quadlet migration, Docker Engine smoke.

## 8. Verification strategy

1. **Fixture parity:** scripted seed library (each media type; tags in every
   category; aliases/implications; nested albums; shares; API keys) created by
   upstream Python; Rust boots on copies and API responses are diffed.
2. **Migration idempotency:** Rust migrations run twice cleanly; Rust boots on an
   older-schema fixture (pre-`phash` etc.); Python boots on a Rust-migrated copy.
3. **Auth/hash vectors:** Python PBKDF2 hashes, HS256 tokens, API keys, and MD5
   file hashes all verify in Rust unit tests.
4. **Install smoke tests (CI, Linux):** `docker compose config` + Quadlet
   generation lint; fresh installs boot under Docker and rootless Podman
   (named volumes and bind-mount variant); upload → thumbnail → search
   round-trip; degraded boots (no Redis, no ffmpeg); both CUDA images pass a
   GPU inference check where hardware is available.

## 9. Non-goals (v1) and open decisions

- Docker ↔ Podman cross-install migration (separate installs by design).
- SQLite, renamed storage, new backup formats — any storage-format change.
- Local ONNX as a startup requirement — never required at startup: the plain
  image boots with no ONNX Runtime library; local inference runs only on the
  CUDA images / when a library is supplied.
- **Decisions closed during implementation:** `ort` (load-dynamic) chosen for
  local ONNX (§3, P5 spike — no Python sidecar). Remaining open items are the
  publish/verification steps in P6/HANDOFF (GHCR publish, Docker Engine,
  live range-request test), not design decisions.
