# Blombooru-RS — Handoff

Last updated: 2026-12-19 (evening). Read this first, then `PLAN.md`.

## Goal

Reimplement Blombooru (https://github.com/mrblomblo/blombooru, Python/FastAPI)
in Rust as a **storage-drop-in replacement**: pointed at an existing Python
install's volumes (`pgdata`, `media`, `data`, `redisdata`) it must just work —
no conversion, no re-login, no re-upload. User swaps the `web` image and
restarts. Continue until the feature set is complete (see Remaining).

## Hard constraints (do not violate)

- **Setup must stay as simple as possible for new users.** Docker Compose
  (`compose.yml`, named volumes) and Podman Quadlet (`quadlet/`) installs
  only; Linux only. No Docker↔Podman cross-migration in v1.
- **Plug-and-play with existing data is the product.** If a user already has
  `pgdata`, `data`, and `media`, the Rust app must populate and serve them
  as-is. Never introduce a new storage format, renamed table/column,
  new backup format, or a setup step. Upgrade path stays:
  `docker compose down` (never `-v`) → change only the `web` image in the
  existing `compose.yml` → `docker compose up -d`.
- Redis, ffmpeg, local AI tagging, shared-tags DB are **runtime-optional** —
  probed/configured at startup, never startup blockers (cache is fail-open).
- UI branding/display name is **Blombooru-RS** (code default in
  `config.rs`; live `settings.json` already set). Restore upstream
  presentation/UI verbatim; don't invent a new look.
- Additive-only DB migrations (raw SQL, verbatim upstream identifiers,
  PG enum type names). `secret_key` in `data/settings.json` is never
  regenerated for existing installs (would log everyone out).
- Ship **two** local-ONNX CUDA images: recent runtime (`onnxruntime-gpu[cuda]==1.23.2`,
  `nvidia-cudnn-cu12==9.24.0.43`) and legacy
  (`onnxruntime-gpu[cuda]==1.22.0`, `nvidia-cudnn-cu12==9.10.2.21`). The
  `[cuda]` extra (cuda-runtime/cufft/curand + cublas/nvrtc) is required so
  `libonnxruntime_providers_cuda.so` actually loads; without it ORT falls
  back to CPU (or crashes on 1.22 auto EP selection). P5 is done: the CUDA
  images **implement local inference** - `ort` 2.0.0-rc.15 `load-dynamic`
  loads `libonnxruntime` supplied via `LD_LIBRARY_PATH` (plain image boots
  with no ONNX lib at all), CUDA registration is fail-loud, and both images
  are GPU-verified with actual GPU memory use (not just the configured
  provider label).

## The Linux box (all deployment/testing happens here)

- **Host:** `192.168.1.13` (LAN), Fedora 45 KDE, x86_64
- **SSH user:** `opencode` (password auth; password supplied by the user in
  chat this session — stored for tooling at
  `C:\Users\Finny\AppData\Local\Temp\opencode\ssh_secret.txt`, do not commit it)
- Podman 6.2.1 (rootless; subuid range starts 589824), cargo 1.100.1,
  linger enabled. **No Docker on the box** — Docker Engine path verified on a
  GitHub Actions Ubuntu runner (`.github/workflows/docker-engine-smoke.yml`:
  Docker build + fresh `docker compose up`, health endpoint + admin login).
- Live stack (Podman **Quadlet** user services, reset 2026-12-19 from the
  private repo `FinnyNull/Blombooru-rs-private` cloned at `~/blombooru`):
  containers `blombooru-db`, `blombooru-web`, `blombooru-redis`, network
  `blombooru`, env file `~/blombooru/.env` (600, preserved from existing
  install), units in `~/.config/containers/systemd/` with web
  `PublishPort=18080:8000` and `Environment=UVICORN_PORT=8000` (URL preserved).
  All four data directories are mounted directly from the existing
  `/mnt/media/selfhost/blombooru/` tree:
  - db `pgdata:/var/lib/postgresql/data`, web `data:/app/data` +
    `media:/app/media`, redis `redisdata:/data`
  - each unit sets `SecurityLabelDisable=true` (Quadlet rejects
    `SecurityOpt=label=disable`)
  Old named volumes/units/containers were removed; the source data folders
  were never deleted. `settings.json` already had `database.host=blombooru-db`
  and `redis.host=blombooru-redis`. Web pulls published
  `ghcr.io/finnynull/blombooru-rs:latest` (image `c99189dd…`, digest
  `sha256:64c88b1bb49fbf90e9bdc2754afb725fcdc0c2ea7c204a6b5b782ba62c3c6a47`).
  Post-switch checks: `/healthz` ok, bind DB has admin + 16 media + 128,784
  tags, live smoke 11/11, migration `20261219000001` applied to bind pgdata.
  Safety copy taken before switch at `~/blombooru-bind-backup-20261219-223646`
  (~1.2 GB). Update/deploy live with `podman pull
  ghcr.io/finnynull/blombooru-rs:latest` then
  `systemctl --user restart blombooru-web.service`; use `systemctl --user
  start|stop` for generated units (systemd 262 `enable` rejects generated
  units, while Quadlet's `[Install]` already supplies
  `default.target.wants` links).
- Live URLs: `http://192.168.1.13:18080` (UI), `/healthz`,
  `/api/media/?limit=1` → total 16 media, 128,784 tags.
- Live admin: username `admin`; password rotated during the final session and
  stored outside the repo at
  `C:\Users\Finny\AppData\Local\Temp\opencode\live_admin_password.txt` (box
  login verified with the new password). Test-only account
  `rusttest`/`rusttest123` exists only in the test-copy DB.
- Key paths on box: private repo clone (live setup) `~/blombooru`; old
  tooling mirror `~/blombooru-rs`; real data `/mnt/media/selfhost/blombooru/`
  (used in place via bind mounts); pre-switch backup
  `~/blombooru-backup-20261219-020103`; bind-data safety copy
  `~/blombooru-bind-backup-20261219-223646`; throwaway test copy
  `~/blombooru-test-root` was removed after final verification (recreate via
  the box test scripts for future slices).

## Tooling (Windows side, all under `C:\Users\Finny\AppData\Local\Temp\opencode\`)

All take the secret-file path as first arg:
- `remote_script.py <secret> 192.168.1.13 opencode <script.sh>` — run bash on box
- `upload_file.py <secret> 192.168.1.13 opencode <local> <remote>` — SFTP put
- `transfer.py <secret> 192.168.1.13 opencode` — tar source (excl. `target/`)
  from `C:\Users\Finny\Documents\blombooru-rs` to `~/blombooru-rs` on box
  (note: tar does not delete stale files on the box)

Box-side scripts (same dir):
- `buildonly.sh` — build image `:test` only (no deploy)
- `buildweb.sh` — build + redeploy **live** web container + health check
- `teststack2.sh` — (re)create test stack: network `blombooru-test-net`,
  `db-test` (test pgdata) + `web-test` on **18081** (new image), patches
  test settings host to `db-test`, redis disabled
- `restarttest.sh` — restart only `web-test` with current `:test` image
- `cleanuptest.sh` — remove test containers/network (restore box state)
- `e2e_*.sh` — per-slice end-to-end scripts (maintenance, tags/albums,
  backup, uploads, urlimport, batchshare, sharegate, bulkrating,
  `e2e_sidecar.sh`, `e2e_avif.sh`, `e2e_auth_tagger.sh` — all passed on the
  test copy in the latest swarm run)

**Workflow per slice:** tests locally (`cargo test`, `cargo clippy
--all-targets`) → `transfer.py` → `buildonly.sh` → `teststack2.sh` →
e2e on test copy (:18081) → `buildweb.sh` (live) → live smoke (read-only
checks) → `cleanuptest.sh`.

## Repo state

- Windows working copy: `C:\Users\Finny\Documents\blombooru-rs` (no `.git`
  in this tree). This tree is pushed to branch `storage-port` of
  `github.com/FinnyNull/Blombooru-rs`; remote `main` is a divergent
  Containerfile-based tree (`-gpu` tags, own ci/release workflows) and was
  left untouched. Images are built/published amd64-only from the
  `storage-port` workflow.
- Stack: Axum + sqlx (raw SQL) + MiniJinja rendering **upstream templates
  verbatim**; upstream `web/static` + `web/templates` vendored unchanged.
  Deps include: `zip`, `tar`, `flate2`, `reqwest` (rustls+socks+cookies+
  multipart/json), `futures-core`, serde_json `preserve_order`, `ort`
  2.0.0-rc.15 (`load-dynamic`, api-22, cuda, half) + `half` for local ONNX;
  `image` gets `avif-native` on Linux only (target-specific).
- `PLAN.md` is the phase plan (P0–P6) with per-slice status notes — keep it
  updated. `README.md` is user-facing install docs.
- Language/runtime: **Rust** (existing stack; no new deps without stating why).
  Test/lint: `cargo test`, `cargo clippy --all-targets`, `cargo fmt`.
- Last verified state: **`cargo test` 520 passed (0 ignored), `cargo clippy
  --all-targets -- -D warnings` clean, `cargo fmt --check` clean** (includes
  329 new property/regression tests across 17 modules). Endpoint/range E2E
  passed on a throwaway test copy and was cleaned. Final optimized amd64-only
  release run `50542048693` (branch `storage-port`, commit `7855204`)
  succeeded in **6m42s**: `latest` digest
  `sha256:64c88b1bb49fbf90e9bdc2754afb725fcdc0c2ea7c204a6b5b782ba62c3c6a47`,
  `latest-cuda` `sha256:d7f4b4ef…`, `legacy-cuda` `sha256:aee30532…`. Live was
  rebuilt from the private repo with existing bind data at
  `/mnt/media/selfhost/blombooru` and passed health, admin login, library
  counts (16 media / 128,784 tags), media API, and smoke 11/11. Docker Engine
  smoke (`docker-engine-smoke.yml` run `50539569559`, source-build default
  target + fresh compose) passed in 5m01s. Read-path optimization details
  below.

### Sidecar/AI metadata slice (P3 remainder) — done, verified on test copy + live

- `src/ai_metadata.rs` wired (`mod ai_metadata;` in `main.rs`); fixed compile
  issues. `src/sidecar_parsers.rs` implements GalleryDlParser (`gallery-dl`),
  LoliSnatcherParser (`LoliSnatcher`), ExifXmpParser (`EXIF/XMP`, `.xmp` +
  embedded PNG/EXIF/XMP), factory ordering from `metadata_parsers` settings,
  date parsing/bounds, rating map, HTML unescape, and `dtext_to_plain` /
  `build_artist_commentary`.
- `uploads.rs`: stage uses `parse_sidecars(file, sidecars, settings)` and sets
  `metadata_source` from the chosen parser; session sidecar staged names carry
  the item prefix so exact/stem matching works; untracked collection matches
  `{filename}.json`, `{stem}.json`, `{filename}.xmp`, `{stem}.xmp`
  (case-insensitive); `auto_apply_ai_tags` adds `extract_media_metadata`'s
  `ai.prompt_tags` as staging candidates.
- `batch_share.rs`: `extract_media_metadata` quarantines PNG/EXIF prompt graph
  vs text, parses PNG XMP via `parse_xmp_packet`, runs `normalize_ai_metadata`
  into `metadata["ai"]` (pops normalized workflow when top-level workflow exists),
  keeps `metadata["prompt"]` a string; `batch_scan_dates` uses the suite.
- E2E: `e2e_sidecar.sh` on test copy passed all checks (gallery-dl exact
  `{filename}.json`, LoliSnatcher stem `.json`, XMP sidecar with
  `dc:subject`/`photoshop:DateCreated`, A1111 PNG with `auto_apply_ai_tags`,
  untracked full-name sibling sidecar, commit tag categories/dates, batch
  scan-dates sidecar origin). Test copy settings were patched with
  `auto_apply_ai_tags: true` (disposable; test containers cleaned, files remain).

### Implemented earlier (all verified live, plug-and-play intact)

- P0/P1: config/settings merge semantics, additive migrations (no-op on real
  Python pgdata), auth (legacy PBKDF2, HS256 JWT, `blom_` API keys), read
  APIs (media/search/tags/albums/Danbooru), Redis cache, upstream UI via
  MiniJinja, `Blombooru-RS` branding.
- Maintenance: scan-media, relink-media, thumbnail generate/regenerate,
  transcode + status, near-duplicate pHash backfill, toggle-admin-mode,
  update-admin-username.
- Tag/album writes: tag CRUD/merge/bulk-category/bulk-rating/bulk-create/
  clear/search/check-alias/cleanup-aliased/CSV import, simulate
  apply-aliases/tag-ratings, album CRUD/membership/reorder/recalculate/prune.
- Backup/restore (P4): tags CSV export, media ZIP, full backup ZIP
  (`backup.json` schema_version 19), full restore, onboarding-with-backup.
- Upload sessions/archives: sessions CRUD, staged+untracked add, PATCH/
  bulk-update/delete/analyze items, pending tags/albums, folder mapping,
  session near-duplicates, commit; chunked uploads + upload-finalize;
  archive-chunk/extract-archive (zip+tar.gz)/archive-file/archive-cleanup;
  startup+periodic expiry cleanup.
- URL import + update-post: probe/proxy (SSRF-validated manual redirects),
  booru clients (Danbooru/Gelbooru/Philomena/Szurubooru/Shimmie/Blombooru),
  update-file-finalize, update-from-source (replace semantics validated
  before any mutation — deliberate deviation, noted in code).
- Batch + sharing: batch projections (tags_only/ai_metadata/info/full),
  batch-metadata, batch-scan-dates, bulk-update-tags/ratings/metadata,
  share create/remove/settings, public `/api/shared/*` with stripped-cache
  serving (legacy migration, animated GIF preservation, LRU eviction).

## Sidecar/AI slice verification notes (done)

- Unit: `cargo test` (123 passed at last verified state), `cargo clippy
  --all-targets` clean, `cargo fmt`.
- E2E: `e2e_sidecar.sh` on test copy passed all assertions; then deployed live
  via `buildweb.sh` with read-only smoke and cleaned test containers via
  `cleanuptest.sh`.
- Post-review hardening (parity review vs upstream): fixed non-ASCII/loop
  panics in prompt-tag extraction, non-ASCII DText slicing, zTXt/compressed
  iTXt PNG chunks, EXIF UserComment decoding via the upstream-compatible
  decoder, truthy `parameters` selection, staging embedded EXIF/container
  date fallback (`exif` origin), A1111/Fooocus/ComfyUI/SwarmUI parser parity
  fixes, XMP empty-attribute precedence, sidecar `user_assigned` and
  invalid `base_rating` staging semantics.
- Follow-ups from the review now done (parity slice): shared embedded
  metadata (PNG eXIf, JPEG APP1 XMP+EXIF, WebP EXIF/XMP chunks, bare TIFF),
  broader date parsing/offset/digitized/XMP dates + explicit date coercion,
  name-aware implication expansion for not-yet-DB proposed tags
  (`implied_by` tag names), default `metadata_parsers` in
  `default_settings()`, `auto_apply_ai_tags` Python truthiness, hardened
  `parse_xmp_packet`. Residuals: commit-time expansion still ID-only for
  pattern-only implications (preview `pre_implied` carries names); JPEG
  Extended XMP/AVIF/JXL/GIF embedded EXIF not covered; `parse_ts`
  explicit/unbounded with bounds in `resolve_date`. Embedded-metadata E2E
  and sidecar e2e passed (sidecar e2e rerun green after all changes).
- Upstream reference clone: `C:\Users\Finny\AppData\Local\Temp\blombooru-upstream`.

## P6 hardening/docs/deployment slice — done (docs + CI + rollback test)

- **GHCR names resolved:** owner `FinnyNull` determinable locally (`gh auth
  status`, existing `FinnyNull/Blombooru-rs` repo). All
  `ghcr.io/YOURNAME/blombooru-rs:...` placeholders replaced with
  `ghcr.io/finnynull/blombooru-rs:...` in `compose.yml`, `hwaccel.yml`,
  `quadlet/blombooru-web.container`, `README.md`, `Dockerfile` comments.
  **Not published yet:** local `gh` token scopes are
  `gist/read:org/repo/workflow` (no `packages` — local push impossible,
  token not printed), and the remote repo is the divergent tree noted
  above. The new workflow's `GITHUB_TOKEN` (`packages: write`) can publish
  once this tree is the canonical repo content and a release runs.
- **Release pipeline (optimized):** `.github/workflows/release.yml` -
  `validate` (placeholder grep + `docker compose config`), `build-binary`
  (compiles the Rust binary once from Dockerfile target `binary-export`,
  uploads artifact), then parallel image jobs (`final-prebuilt`,
  `cuda-latest-prebuilt`, `cuda-legacy-prebuilt`) pushing `latest` /
  `latest-cuda` / `legacy-cuda` (all amd64 only) with metadata/semver tags.
  CUDA targets start from public runtime base images built/pushed by
  `.github/workflows/cuda-base.yml` from `Dockerfile.cuda-base`
  (`ghcr.io/finnynull/blombooru-rs:cuda-base-latest` / `:cuda-base-legacy`,
  which install `onnxruntime-gpu[cuda]` + cuDNN once). Re-run the base
  workflow only when pinned ORT/cuDNN/CUDA versions change (`cuda-base.yml`
  has `workflow_dispatch` + push path triggers on `storage-port`). No
  `cache-to: type=gha,mode=max` (that exported multi-GB CUDA layers every
  release and cost 5-7+ min per CUDA job) and no QEMU setup. Default
  `docker build .` still builds from source via the `final` stage.
- **Upgrade/downgrade docs:** `README.md` gained "Images and tags" and
  "Upgrading, downgrading, and rolling back" (Compose + Quadlet, never
  `-v`, web-image-only swap, Python↔Rust both ways, additive migrations,
  runtime-optional subsystems).
- **Rollback smoke test run:** `scripts/rollback-smoke.sh` (copies a
  Rust-migrated test library, patches only the copy's settings host,
  boots upstream Python `ghcr.io/mrblomblo/blombooru:latest` on :18082
  with throwaway containers) — **passed on the box: `GET /` 200,
  `GET /api/media/?limit=1` 200**; containers/network/copy cleaned up,
  live stack verified untouched (`/healthz` ok). First run had a script
  bug (`curl || echo 000` masking failure as `000000`) — caught, fixed,
  re-ran clean.
- **Rate-limiting / range-video:** range serving exists
  (`batch_share::serve_with_range`: single range, suffix/open-ended, 206
  `Content-Range`, `Accept-Ranges`, chunked caps) — still code-inspected
  only, not live range-tested. **Login rate limiting now implemented**
  upstream-style in `src/login_rate_limiter.rs`, wired in `main.rs`
  (per-IP, 5 failures → 15-min ban, window anchored at first failure,
  success clears, trusted-proxy XFF via `BLOMBOORU_TRUSTED_PROXIES`, 429
  detail, remaining-attempts 401 detail) — E2E on test copy passed all 4
  remaining-attempt details, 5th failure, 6th 429, correct password blocked
  while banned. README updated (no longer says absent).

## P5 / AVIF / rate-limit / parity swarm — done, locally verified

- **P5 local ONNX tagger** (`src/ai_tagger.rs` + `interface_api`/main wiring):
  model registry/labels (CSV/PixAI/Camie/TXT), WD/EVA02/PixAI preprocessing,
  threshold/category extraction, multi-frame aggregation, blacklist/DB
  alias+implication postprocess; `ort` 2.0.0-rc.15 `load-dynamic` CPU +
  explicit CUDA provider; `BLOMBOORU_WD_TAGGER_DEVICE=auto|cuda|cpu` with
  cuda fail-loud (missing EP or no `/dev/nvidia*`); HF cache downloads;
  custom models in `data/custom_models/` + `data/custom_models.json`;
  external HTTP clients (`blombooru_tagger`/`danbooru_autotagger`/generic)
  with `fallback_to_local`; background jobs/jobs CRUD. Routes: PUT|POST
  settings, load, test, predict/{id}, predict-batch, predict-stream,
  external/test-connection, custom-models, model delete/status,
  download+cancel, jobs CRUD/resume/promote. `ort` + `half` in `Cargo.toml`;
  reqwest multipart/json. Plain image boots without ONNX lib; CUDA images
  provide `libonnxruntime` via `LD_LIBRARY_PATH`. GPU verified on Linux box
  RTX 4060 with `localhost/blombooru-rs:test-cuda` (PixAI fp16,
  `CUDAExecutionProvider`; predict + `/test` succeeded; cuda-without-GPU
  returns 500). Residuals: repeated large PixAI inferences can OOM on the
  14 GB box; job frame checkpoints/predict-stream hires progress simplified;
  download hashes not verified; lenient filename model scan kept.
- **AVIF decoding (Linux):** `image` feature `avif-native` (target-specific:
  Linux gets it, Windows dev stays light). Dockerfile builder installs
  meson+ninja-build+nasm, `SYSTEM_DEPS_DAV1D_BUILD_INTERNAL=always` (dav1d
  built statically for dav1d-sys); runtime unchanged; Dockerfile copies
  `Cargo.lock`. Verified on test copy (`e2e_avif.sh`): uploaded AVIF decoded
  64×48, `file_type=image` (`sniff_type` recognizes `ftyp avif/avis` before
  mp4), phash present, thumbnail generated/served. Backup background
  validation still accepts AVIF via ftyp check.
- **Login rate limiting:** see P6 note above (`e2e_auth_tagger.sh` passed).
- **Parity follow-ups:** see Sidecar/AI notes above (embedded metadata,
  dates, name-aware implications, defaults, truthiness, XMP hardening);
  embedded-metadata E2E + sidecar e2e passed.

## Endpoint audit + non-blocking residuals swarm (implemented + tested)

- **Endpoint audit:** Rust 194 vs upstream 259 method+path routes initially;
  31 frontend-called endpoints were missing (P0/P1). Implemented in three
  new modules wired in `main.rs`:
  - `src/endpoints_admin.rs`: PATCH/POST `/api/admin/settings` (unmask
    `***`, unknown keys/secret_key preservation, bg sanitize), custom-bg
    upload, custom-themes CRUD/import/export, near-duplicates PUT,
    test-redis/test-shared/shared-tags status+sync+reconnect, system
    update check/perform (perform returns explicit unsupported 400 instead
    of mutating git/pip), acknowledgements, legacy untracked helpers
    (wired from `endpoints_misc` instead).
  - `src/endpoints_tags.rs`: tag POST, PATCH/DELETE id/name routes with
    upstream query params, batch-validate, batch-resolve-combined,
    tag-implications CRUD/expand/simulate-apply-all/backfill-implied-tags,
    search random/syntax-guide, related/search-related tags,
    preview-description.
  - `src/endpoints_misc.rs`: media children reorder PUT/DELETE, legacy
    admin untracked-file info/file, legacy booru-import fetch/download/
    proxy-image + url-import/import, full Danbooru compatibility surface
    (users/artists/pools/profile/autocomplete/related_tag/counts/explore
    + empty stubs; `.json` suffix handled by existing `/posts/{id}` style
    handlers), etc.
  - E2E verified on throwaway test copy: settings PATCH persistence/secret
    preservation, tag id ops with query params, implication CRUD/expand/
    jobs, themes create/export/update/delete/import, near-dup, ack, bg
    upload, search/tags related, preview-description, Danbooru routes,
    video range (see below).
- **Endpoint audit after fixes (re-run):** Rust **256 distinct routes** vs
  upstream **259** (253 exact-common, 13 page GETs common); the only 6
  strict misses are `.json`-suffix aliases handled by capture+strip in
  `/posts/{id}`, `/users/{id}`, `/artists/{id}`, `/pools/{id}`,
  `/wiki_pages/{name}`. **Frontend-called endpoints missing: 0** (all 31
  formerly missing now covered). No route-registration conflicts; minor
  P3 cosmetics documented (trailing-slash redirects absent, unencoded slash
  tag names only).
- **Range-request video fixed + live-tested on isolated throwaway stack:**
  `api::media_file` now streams via `batch_share::serve_media_range`
  honoring `Range`/`?chunked=true`; shared endpoint fixed reversed-range
  panic (checked range parsing/streaming), 416 + `Content-Range: bytes */len`
  for unsatisfiable/`-0`/reversed ranges, invalid syntax ignored 200,
  `Content-Length` on full responses, range body streamed (no giant
  allocation). E2E: shared/media full, `0-99`, suffix, open-ended,
  clamped, 416, invalid, chunked, download all pass; live leftover cleanup
  confirmed. Multi-range still serves first range only (no multipart).
- **Parity residuals fixed:** commit-time implication expansion now
  pattern/new-name aware in two-phase upstream algorithm; embedded metadata
  now handles JPEG Extended XMP, AVIF/HEIF `Exif`/`mime` via meta/iinf/iloc,
  JXL boxes + complete XMP, GIF XMP; automatic dates bounded via
  `parse_candidate_ts` (explicit `parse_ts` alias; write PATCH custom date
  explicit semantics); AVIF/HEIC/JXL/TIFF stripped-cache targets now
  transcode to `.webp` with magic validation/migration and matching MIME.
- **P5 residual improvements:** serialized inference/load/unload, CPU arena
  off on CUDA, thread cap, adaptive batch doubling/halving on OOM, streamed
  input/output cleanup, idle unload; on-disk checkpoints (NPZ local/JSON
  external) + resume + frames_done/total + interrupted scan; SSE
  predict-stream with heartbeat/frame_progress/upfront errors; HF metadata
  size/SHA-256/etag verification + atomic rename + tmp cleanup; strict
  snapshot/repo-scoped `is_downloaded`. **GPU fix + re-verification:** the
  CUDA stages now install `onnxruntime-gpu[cuda]` so the provider's
  `cuda-runtime`/`cufft`/`curand` libs exist, `build_session` disables ort's
  default auto EP policy (ORT 1.22 crashed in `PreferNpuEpPolicy` when no
  devices were registered), and CUDA registration is propagated/fail-loud
  instead of silently swallowing failures (the JSON `provider` label was
  config-derived, so the old check could mask CPU fallback). Verified on the
  published images: both `latest-cuda` and `legacy-cuda` allocate ~3.1 GiB
  GPU memory during the test and run PixAI fp16 inference in <1 s.
  Remaining: repeated huge PixAI inference can still be memory-heavy on the
  14 GB box; cancelling a stream mid-file still stops between items.

## Scientific performance + property-test hardening (2026-12-19)

- **Read-path migration:** `migrations/20261219000001_read_path_indexes.sql`
  (additive/idempotent, no data changes) ensures `pg_trgm` + indexes:
  tags `lower(name)`/`name gin_trgm_ops`/`name text_pattern_ops`, aliases
  `lower(alias_name)`/`alias_name gin_trgm_ops`/`alias_name text_pattern_ops`/
  `target_tag_id`, media_tags `(tag_id, media_id)`, implication
  targets/implied `tag_id`. Verified on a fresh PostgreSQL 17 database and
  applied live (`_sqlx_migrations` version `20261219000001` success).
  Existing Python DBs that already have some of these indexes are untouched
  (`IF NOT EXISTS`); no setup step or volume change.
- **Query optimization (`src/api.rs`):**
  - `/api/tags/list`: lowercased `LIKE` uses the tag/alias indexes. 2+ char
    searches drive a materialized indexed name/alias match set and return
    page rows + window `total_count` + JSON aliases in **one SQL round-trip**;
    1-char searches keep LIKE + alias subquery (they match most of the tag
    table anyway). Exact parity: **86/86** captured responses identical before/
    after (queries, aliases, filters, sorts, pagination, escaping).
  - `/api/tags/autocomplete`: exact → prefix → substring phases using
    lower/pattern/trigram indexes, each ordered like upstream's CASE order;
    alias fallback only when <50 results.
  - **Measured on the box (same localhost endpoint medians; 5 reps before,
    20 reps after):** `/api/tags/list?limit=50&q=blue_shirt` **215.1 ms →
    2.2–2.8 ms (~77–98× faster; 2.80 ms 20-rep median)**;
    `/api/tags/autocomplete?q=a` **129.1 ms → 12.0 ms (~11×)**; `q=b`
    **85.4 ms → 8.5 ms (~10×)**; everything else unchanged/noise. Broad
    single-character list searches (`q=a`, ~98k matches) remain ~130 ms
    because counting/sorting all matches is inherent; cached counts or async
    jobs would be the next step if needed. Tag names/aliases are lowercased
    by the upstream data contract, which is why `LIKE` (not per-row `ILIKE`)
    is safe and fast.
- **Property-based regression suite:** added `proptest` as a dev-dependency
  (test-only; no runtime image impact). **520 tests total** (191 → 520; 329
  new, 0 ignored) cover every historical bug family: metadata/sidecar parsers
  (prompt extraction Unicode/loops, XMP hardening, PNG/JPEG/WebP containers,
  EXIF UserComment, dates), range-request byte parsing/serving, uploads and
  archive traversal/UTF-8 truncation, implication cycles/patterns, auth
  PBKDF2/JWT/API keys, rate-limiter windows/XFF/trusted CIDRs, search
  tokenizer/SQL helpers, config merge/secret persistence, admin/tag/album
  endpoints, markdown/DText sanitization, CSV, URL/SSRF safety, media
  sanitization, and AI tagger clamps/labels/URLs/shapes/blacklist/checkpoints/
  download verification/model detection.
- **Bugs surfaced by the new properties and fixed (with enabled regression
  properties):**
  - bare named DText links (`"label":https://…`) over-counted the URL scheme
    and panicked slicing short trailing text (`sidecar_parsers.rs`)
  - `decode_exif_user_comment_str` byte-sliced UTF-8 at index 7 for short/
    non-ASCII `ASCII`/`UNICODE` prefixes (`ai_metadata.rs`, now char-skip
    matching Python semantics)
  - login limiter with `max_attempts=1` never banned on the first failure
    (`login_rate_limiter.rs`; default 5 was unaffected)
  - markdown autolinks kept a wrapping trailing `)` in the href; balanced URL
    parentheses are preserved (`endpoints_tags.rs`)
- **Final release/deploy:** run `50539542833` (commit `51e6c62`) took **6m11s**
  (validate 4s, build-binary 3m57s, latest 1m05s, latest-cuda 1m49s,
  legacy-cuda 1m12s). Live `latest` digest `sha256:6d11e25f…`;
  `latest-cuda` `sha256:8a028776…` and `legacy-cuda` `sha256:b868b37c…` both
  passed actual GPU verification (~0.69 s PixAI fp16 test + predict 200).
  Live smoke 11/11, saved baseline comparison 86/86, and Docker Engine
  fresh-install smoke `50539569559` (5m01s) all passed.

## Completed deployment / ops (final)

- **Multi-arch / release publication:** pushed this tree to branch
  `storage-port` of `FinnyNull/Blombooru-rs` (remote `main` is a divergent
  codebase and was left untouched). `docker-engine-smoke.yml` passed on a
  GitHub Ubuntu runner (Docker Engine build + fresh `docker compose up`,
  `/healthz` 200, admin login 200). Release run `50522733723` **succeeded**
  and published **linux/amd64-only** tags `latest`, `latest-cuda`,
  `legacy-cuda` to public `ghcr.io/finnynull/blombooru-rs` (anonymous pull
  verified; live pulled `latest` and restarted under Quadlet). Arm64 was
  explicitly cancelled/removed from the release. Release run `50529281021`
  republished all three amd64 tags from commit `a49df2c` (CUDA user-mode
  libs + fail-loud GPU registration fix). Final optimized run `50533925144`
  (commit `fc59f39`) rebuilt all three tags in **5m57s** using a shared
  binary artifact and CUDA runtime base images; CUDA base images were
  published by run `50533538023` (`cuda-base-latest` 3m22s,
  `cuda-base-legacy` 3m09s). Image digests from `50533925144`: `latest`
  `sha256:322205fcdc278cfb1e2f652a66ae3f6d1b87a656ca62e326f08647216f1a11df`,
  `latest-cuda` `sha256:3ee3522f8de7714aed12056837550d1ad56a4d24580caecc6b2008d2fe75fbda`,
  `legacy-cuda` `sha256:da035e88102288d0bb56a7a5534f25059ee8dd4ab5eaf03259d1af0279f08edf`.
  Live now runs the new `latest` with smoke/live login/media/new-endpoint
  checks green (11/11), both CUDA tags passed actual-GPU verification on the
  RTX 4060 box, and Docker Engine source-build smoke run `50535082978`
  passed in 4m04s.
- **Why the old release took 14m11s (fixed):** run `50529281021` spent
  84s / 438s / 336s in `cache-to: type=gha,mode=max` for latest /
  latest-cuda / legacy-cuda (CUDA cache export wrote multi-GB layers and
  ran 5-7 min after the image push had already finished), plus separate
  full Rust builds (~191-270s) and CUDA pip installs (~60-91s) in all three
  jobs. New run `50533925144` timing: validate 6s, build-binary 4m22s
  (234s compile), image jobs latest 1m16s / latest-cuda 1m14s /
  legacy-cuda 1m14s (pushes 51-56s) in parallel. Current bottleneck is the
  single Rust release compile (deps + dav1d built from source); building a
  dependency cache layer/sccache is the next possible improvement if needed.
- **Live Quadlet migration done:** shipped units copied to
  `~/.config/containers/systemd/` (web `PublishPort=18080:8000`, preserved
  URL); named volumes `blombooru-{pgdata,media,data,redisdata}` populated
  from the old bind mounts with ownership preserved (`tar` copy; old bind
  paths retained as backup); `~/blombooru/.env` (600) built from old DB env;
  live settings DNS patched to `blombooru-db`/`blombooru-redis`; services
  `blombooru-db/web` active and symlinked in `default.target.wants`; redis
  started manually per shipped unit design. Fixed shipped web unit bug
  (`After` belongs in `[Unit]`, not `[Container]`), added
  `Requires=blombooru-db.service` so enabling the web service starts
  PostgreSQL automatically, and added the container port env; README
  appendix matches. Live `/healthz`, media API, admin login all verified
  after migration and after pulling the published image.
- **Private mirror + secret scanning:** pushed to private repo
  `FinnyNull/Blombooru-rs-private` (`main`). Added
  `.github/workflows/gitleaks.yml` (push to `main`, PRs, manual dispatch;
  pinned gitleaks 8.30.1; scans full git history with redacted output) and
  `.gitleaks.toml` allowlisting only the test-only JWT fixture in
  `src/auth.rs` (`test-secret-key`, exp 2000000000). Initial scan
  `50541400315` flagged only that fixture; after the allowlist, run
  `50541516161` scanned 20 commits (~5.46 MB) and reported **no leaks found**.
- **Private-repo bind-mount live reset (2026-12-19):** cloned
  `FinnyNull/Blombooru-rs-private` at `~/blombooru`, removed the old
  named-volume Quadlet deployment (units/containers/network/volumes), and
  installed bind-mount Quadlet units pointing directly at
  `/mnt/media/selfhost/blombooru/{pgdata,data,media,redisdata}` with
  `SecurityLabelDisable=true`, port `18080:8000`, preserved `.env`. Took a
  safety copy at `~/blombooru-bind-backup-20261219-223646` first; source
  data untouched. Verified DB admin + 16 media + 128,784 tags, migration
  `20261219000001` applied, media API, and smoke 11/11. Fixed README:
  Quadlet bind mounts use `SecurityLabelDisable=true` (not
  `SecurityOpt=label=disable`) and start generated units with
  `systemctl --user start blombooru-web.service` (Quadlet `[Install]`
  supplies boot links).
- **Live admin password rotated** (stored outside repo at
  `C:\Users\Finny\AppData\Local\Temp\opencode\live_admin_password.txt`;
  login verified against the Quadlet live stack).
- **`~/blombooru-test-root` removed** after final verification; recreate via
  the box test scripts if a throwaway test copy is needed again.

## Remaining after this slice

- **P5 residuals:** repeated huge PixAI inference can still be memory-heavy on
  the 14 GB box (mitigations above); cancelling a stream mid-file still stops
  between media items; HF metadata-unreachable fallback uses size/non-empty
  when no etag/hash. Both CUDA images are GPU-verified; legacy remains tested
  on the current driver/RTX 4060 only (older-driver/GPU compatibility not
  physically tested here).
- **Parity residuals:** GIF EXIF has no standard slot and codestream-only
  JXL EXIF sits behind frame data (both documented, not parsed); multi-range
  HTTP serves first range only; `url_import` internal booru timestamps use
  explicit parser but all owned consumers re-bound; endpoint deviations
  documented in-code (e.g. update perform unsupported 400, markdown/CSS
  renderer subsets, shared-tags schema must pre-exist, simulate/backfill
  progress bars not updated since `patch_job` private).
- **Remote `main` branch:** canonical repo decision still open (work is on
  `storage-port`; images publish from that branch workflow).
- **Arm64 images:** not built or published (explicit user instruction).
- **AVIF stripped-cache transcode -> WebP** not exercised on Windows host
  (Linux-only decode); target/magic/migration tests pass.
- Known correct 404: `/api/admin/custom-background/file` on live (settings
  reference a PNG not present in `data/custom_backgrounds/`).

## Pitfalls learned (save yourself the debugging)

- PowerShell quoting mangles inline `python -c` with regexes — write scripts
  to files with the write tool instead (see temp dir `*.py` helpers).
- `zip` crate: `ZipWriter` needs `Write + Seek`; `unix_mode()` returns
  `Option<u32>` (Linux-only code paths don't compile on Windows — verify on box).
- Axum default 2 MB body limit silently breaks multipart uploads — upload
  routes live in a sub-router with `DefaultBodyLimit::disable()` in `main.rs`.
- serde_json needs `preserve_order` for meta.json insertion order (done).
- Test-copy state persists between e2e runs (tags/shares/ratings) — two
  "failures" in the batch/share e2e were state artifacts, verified correct
  upstream semantics with targeted checks. Design e2e checks to be idempotent.
- `cargo fmt` must run before clippy checks in scripts (fmt rewrites code).
- Docker Compose `extends`: keys in the extending service override the parent.
  `hwaccel.yml` is therefore a reservation-only fragment; the Docker GPU
  path edits `web.image` to `:latest-cuda`/`:legacy-cuda` and uncomments the
  `extends:` block (do not rely on a parent `image:` overriding the child).
- CUDA release images now start from published runtime bases
  (`ghcr.io/finnynull/blombooru-rs:cuda-base-latest` / `:cuda-base-legacy`)
  built from `Dockerfile.cuda-base`. If you change the pinned ORT/cuDNN/CUDA
  versions there, rebuild/push those bases first (push to `storage-port`
  triggers `cuda-base.yml` by path, or dispatch it once on the default
  branch); `release.yml` only adds the prebuilt binary and web assets.
- Podman Quadlet bind mounts: use `SecurityLabelDisable=true` (Quadlet
  rejects `SecurityOpt=label=disable` with "unsupported key"); do not use
  `:Z` on shared bind `pgdata`. On systemd 262 `systemctl --user enable`
  refuses generated units — start them with `systemctl --user start` and let
  Quadlet's `[Install] WantedBy=default.target` create generator wants links.
- CUDA images: `onnxruntime-gpu` alone is NOT enough; install
  `onnxruntime-gpu[cuda]` (or the runtime/cufft/curand libs) or the EP
  shared library fails to load. Verify actual GPU use (e.g. `nvidia-smi`
  memory delta / inference latency), not just the API's configured provider
  label. `ort` 2.0.0-rc.15 defaults session options to auto EP selection
  (`MaxEfficiency` -> prefer NPU), which crashes ORT 1.22 when no devices are
  registered; call `.with_auto_device(AutoDevicePolicy::PreferCPU)` when
  registering EPs explicitly, and propagate `.with_execution_providers`
  errors (CUDA dispatch `.error_on_failure()`) so fallback is never silent.
