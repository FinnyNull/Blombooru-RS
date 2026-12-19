# Blombooru-RS

A Rust reimplementation of [Blombooru](https://github.com/mrblomblo/blombooru) — a
self-hosted, personal booru for organizing and tagging a private media collection.
The UI display name in this build is **Blombooru-RS**.

Runs on **Linux** with either **Docker Compose** or **Podman + Quadlet**. Pick one —
the two are separate installs and switching an existing installation between Docker
and Podman is not supported.

Both installs are deliberately minimal:

- PostgreSQL 17 for all data (tags, albums, users, settings references)
- One Rust application container
- Redis **optional** (cache only; the app runs fine without it)
- AI auto-tagging **optional and disabled by default** (enable later from the admin panel)

## Requirements

| | Docker install | Podman install |
|---|---|---|
| Runtime | Docker Engine + Compose v2 | Podman ≥ 4.4 (Quadlet; ≥ 5 recommended) |
| Init | systemd not required | systemd **user** services |

Only port `8000` (configurable) is exposed. No other setup is needed — ffmpeg for
video thumbnails/transcoding is baked into the application image.

## Configuration (`.env`)

Both installs read the same variable names. Create `.env` from `example.env` and
change the marked values. The only difference between the two installs is the
service hostnames (`db`/`redis` are Docker service names; Podman resolves by
container name):

```ini
# Web UI port (host side)
APP_PORT=8000

# Database — used to initialize PostgreSQL on first start.
# NOTE: after the first start these only describe the existing database;
# changing POSTGRES_PASSWORD later does NOT change the database password.
POSTGRES_USER=postgres
POSTGRES_PASSWORD=CHANGE_ME_long_random_password
POSTGRES_DB=blombooru
POSTGRES_HOST=db                 # Docker: db      Podman: blombooru-db
POSTGRES_PORT=5432

# Admin account, created automatically on first start if the database is empty.
# If these are unset, the setup/onboarding page is shown instead.
BLOMBOORU_ADMIN_USERNAME=admin
BLOMBOORU_ADMIN_PASSWORD=CHANGE_ME_admin_password

# Redis (only needed if you enable the optional cache)
REDIS_ENABLED=false
REDIS_HOST=redis                 # Docker: redis   Podman: blombooru-redis
REDIS_PORT=6379
REDIS_DB=0
REDIS_PASSWORD=CHANGE_ME_redis_password

# Optional: local AI tagger device (auto|cuda|cpu; cuda fails loudly without a GPU)
# BLOMBOORU_WD_TAGGER_DEVICE=auto
# Optional: trusted reverse proxies for per-IP login rate limiting (comma-separated IPs/CIDRs)
# BLOMBOORU_TRUSTED_PROXIES=
```

---

## Option A — Docker Compose

### 1. Get the files

```bash
mkdir -p ~/blombooru && cd ~/blombooru
# place compose.yml (below) and .env (above) in this folder
```

### 2. `compose.yml`

```yaml
services:
  web:
    image: ghcr.io/finnynull/blombooru-rs:latest
    ports: ["${APP_PORT:-8000}:${APP_PORT:-8000}"]
    env_file: [.env]
    depends_on: [db]
    volumes:
      - media:/app/media
      - data:/app/data
    restart: unless-stopped

  db:
    image: postgres:17
    restart: unless-stopped
    environment:
      - POSTGRES_USER=${POSTGRES_USER:-postgres}
      - POSTGRES_PASSWORD=${POSTGRES_PASSWORD}
      - POSTGRES_DB=${POSTGRES_DB:-blombooru}
    volumes:
      - pgdata:/var/lib/postgresql/data

  redis:                                   # optional cache
    image: redis:7-alpine
    restart: unless-stopped
    profiles: [cache]
    command: redis-server --requirepass ${REDIS_PASSWORD}
    volumes:
      - redisdata:/data

volumes:
  pgdata:
  redisdata:
  media:
  data:
```

### 3. Start it

```bash
docker compose up -d
docker compose logs -f web        # watch first boot, Ctrl+C to stop following
```

On first boot the app creates the database schema and the admin account from
`.env`, then writes its configuration to `data/settings.json` inside the `data`
volume. Open <http://localhost:8000> and log in with
`BLOMBOORU_ADMIN_USERNAME` / `BLOMBOORU_ADMIN_PASSWORD`. Change the admin
password afterwards in the admin panel, and remove it from `.env` if you like.

### Docker commands

```bash
docker compose ps                 # status
docker compose down               # stop (keeps all data)
docker compose up -d              # start again
docker compose up -d --pull always   # update to latest image
docker compose --profile cache up -d # also start the optional Redis cache
```

> ⚠️ Never run `docker compose down -v` — `-v` deletes the `pgdata`, `media`,
> and `data` volumes, i.e. your entire library.

### Upgrading an existing (Python) Blombooru Docker install

If you already run Blombooru with Docker Compose, there is nothing to migrate:

1. `docker compose down` in the existing folder (never `-v`).
2. In the existing `compose.yml`, change only the `web` image to the Rust image
   above. Keep the `.env`, folder name, and volume lines exactly as they are.
3. `docker compose up -d`.

The same volumes are reused: PostgreSQL data, `data/settings.json` (including
your secret key — existing logins keep working), and all media files. The Rust
app detects the existing install, applies only additive database migrations,
and skips setup entirely.

---

## Option B — Podman + Quadlet

Quadlet unit files live in `quadlet/` in this repo and are converted by Podman
into systemd **user** services. Full unit contents are in the Appendix.

### 1. Install the units

```bash
mkdir -p ~/blombooru ~/.config/containers/systemd
cp quadlet/*.network quadlet/*.volume quadlet/*.container \
   ~/.config/containers/systemd/
cp example.env ~/blombooru/.env     # edit passwords (see Configuration above)
```

The units reference the `.env` as `%h/blombooru/.env` (`%h` = your home
directory). Copying `blombooru-redis.container` along with the rest is harmless
— it has no `[Install]` section and won't start until you explicitly start it
(see Optional features below).

### 2. Start it

```bash
loginctl enable-linger "$USER"      # keep containers running after logout
systemctl --user daemon-reload
systemctl --user enable --now blombooru-web.service
journalctl --user -u blombooru-web -f
```

Volumes `blombooru-pgdata`, `blombooru-data`, and `blombooru-media` are created
automatically by the `.volume` units. Open <http://localhost:8000> and log in
with the admin credentials from `.env` (created automatically on first start,
same as the Docker install).

To use a different host port, edit `PublishPort=` in
`blombooru-web.container`, then re-run `systemctl --user daemon-reload` and
restart the service.

### Podman commands

```bash
systemctl --user status blombooru-web.service
systemctl --user stop blombooru-web.service        # stop (keeps all data)
systemctl --user start blombooru-web.service       # start again
podman pull ghcr.io/finnynull/blombooru-rs:latest   # update…
systemctl --user restart blombooru-web.service     # …then restart
journalctl --user -u blombooru-web                 # logs
```

> ⚠️ Never delete the volumes (`podman volume rm blombooru-pgdata` etc.) —
> that is your entire library.

---

## Images and tags

Release images are built to `ghcr.io/finnynull/blombooru-rs` by
the multi-arch release workflow in `.github/workflows/release.yml` (builds the
`final`, `cuda-latest`, and `cuda-legacy` targets of the shipped `Dockerfile`;
no build args are used). The workflow has not yet published to GHCR — that
happens once this tree is the canonical/pushed repo (see `HANDOFF.md`).

| Tag | Architectures | Contents |
|---|---|---|
| `latest` | `linux/amd64`, `linux/arm64` | Rust app + ffmpeg (default); boots with no ONNX Runtime library — external HTTP tagger only |
| `latest-cuda` | `linux/amd64` only | `latest` + recent CUDA runtime (`onnxruntime-gpu==1.23.2`, `nvidia-cudnn-cu12==9.24.0.43` + CUDA 12.9 libs) supplying `libonnxruntime` via `LD_LIBRARY_PATH` for built-in local inference |
| `legacy-cuda` | `linux/amd64` only | `latest` + legacy CUDA runtime (`onnxruntime-gpu==1.22.0`, `nvidia-cudnn-cu12==9.10.2.21` instead) supplying `libonnxruntime` the same way |

Release builds pushed from a `v*` git tag also carry semver tags
(`<version>`, `<major>.<minor>`, and `<version>-cuda` / `<version>-legacy-cuda`
for the CUDA images). The CUDA images are amd64-only because the NVIDIA
runtime wheels they bundle are amd64-only; everything else is the same app,
the same volumes, and the same configuration. Linux images decode AVIF stills
(and generate thumbnails/pHash for them).

---

## Upgrading, downgrading, and rolling back

**The rule for every move below: objects in `pgdata`, `data`, and `media` are
never touched, renamed, or converted.** Swap only the `web` image, stop the
stack without deleting volumes, and start it again with the same volumes.
Stay within the same container engine — Docker ↔ Podman cross-install
migration is not supported; Python ↔ Rust within the same install is.

Before any downgrade (or first upgrade), take a backup you trust: stop the
stack and copy the three volumes (`pgdata` from PostgreSQL 17, `data`,
`media`). See "Where your data lives" below.

### Rust → newer Rust (update)

- **Docker Compose:** `docker compose down` (never `-v`), optionally bump the
  `web` image tag in `compose.yml` to a pinned version, then
  `docker compose up -d --pull always`.
- **Podman Quadlet:** `systemctl --user stop blombooru-web.service`, (optionally
  edit `Image=` in `blombooru-web.container` to a pinned tag),
  `podman pull ghcr.io/finnynull/blombooru-rs:<tag>`,
  `systemctl --user daemon-reload`, `systemctl --user start blombooru-web.service`.
  Never `podman volume rm` the `blombooru-*` volumes.

### Python → Rust (upgrade)

See "Upgrading an existing (Python) Blombooru Docker install" above; the
Podman equivalent is: stop `blombooru-web.service`, change only `Image=` in
`blombooru-web.container` to `ghcr.io/finnynull/blombooru-rs:latest`,
`systemctl --user daemon-reload`, start the service. Same volumes, same
`.env`, same `settings.json` (including `secret_key` — existing logins and
API keys keep working). The Rust app detects the existing install and applies
only additive database migrations.

### Rust → Python (rollback / downgrade)

Rollback is the reverse swap, on the same engine and the same volumes:

- **Docker Compose:** `docker compose down` (never `-v`), change only the
  `web` image back to the upstream Python image, e.g.
  `ghcr.io/mrblomblo/blombooru:latest` (pin the exact version tag you ran
  before if you need a specific build), keep
  `.env` and all volume lines unchanged, then `docker compose up -d`.
- **Podman Quadlet:** stop `blombooru-web.service`, change only `Image=` in
  `blombooru-web.container` to the upstream Python image above,
  `systemctl --user daemon-reload`, start the service.

Why this is safe: the Rust build only ever makes **additive** database
changes (new columns/tables/indexes via `IF NOT EXISTS`; no renamed or
dropped user tables or columns, no new storage format, no new backup
format), and it keeps its own bookkeeping in a separate additive history
table that the Python app simply ignores. `settings.json` is merged, never
round-tripped through a strict schema, and `secret_key` is never
regenerated for existing installs. Redis (`redisdata`) is cache-only,
ffmpeg is probed at startup, the AI tagger is disabled by default (external
or, on the CUDA images, local only when configured), and the shared-tags
database stays optional — none of them block a rollback boot either. A scripted smoke test that boots the Python app on a copy of a
Rust-migrated library lives at `scripts/rollback-smoke.sh` in this repo.

---

## Optional features

Everything below is **off by default** and the app runs fully without it:

- **Redis cache** — Docker: `docker compose --profile cache up -d`.
  Podman: `blombooru-redis.container` is already copied with the other units
  (it has no `[Install]` section, so it never autostarts) —
  `systemctl --user start blombooru-redis.service`. The Quadlet unit runs
  Redis without a password on the internal network only, so leave
  `REDIS_PASSWORD` empty in `.env` for Podman (Docker keeps its password).
  Then set `REDIS_ENABLED=true` (or toggle in the admin panel) and restart the
  web service. Redis is cache-only; losing its volume costs nothing.
- **AI auto-tagging** — disabled until you configure it in the admin panel.
  No effect on startup either way. Two kinds of tagger, both implemented:
  - **Local (built-in) ONNX** — model registry/labels (CSV/PixAI/Camie/TXT),
    WD/EVA02/PixAI preprocessing, threshold/category extraction, multi-frame
    aggregation, and DB blacklist/alias/implication post-processing. Models
    download from Hugging Face into `data/models/`; custom models go in
    `data/custom_models/` plus `data/custom_models.json`. The plain image
    contains no ONNX Runtime library and boots fine without one (external
    taggers still work); the CUDA images supply `libonnxruntime` via
    `LD_LIBRARY_PATH` and run local inference for real.
  - **External HTTP taggers** — `blombooru_tagger`, `danbooru_autotagger`, and
    a generic client, with `fallback_to_local` when the external call fails.
    Background jobs (create/list/get/delete/resume/promote/cancel downloads)
    and predictions (`predict`, `predict-batch`, `predict-stream`) are
    available through the admin/API routes.
  - Device selection: `BLOMBOORU_WD_TAGGER_DEVICE=auto|cuda|cpu`. With `cuda`,
    a missing CUDA execution provider or no visible NVIDIA GPU
    (`/dev/nvidia*`) fails loudly (HTTP 500) — it never silently falls back
    to CPU.

  For local GPU tagging there are two optional CUDA images, same app and
  volumes — only the GPU runtime differs: `latest-cuda` (recent:
  `onnxruntime-gpu==1.23.2`, `nvidia-cudnn-cu12==9.24.0.43`) for current
  drivers, and `legacy-cuda` (`onnxruntime-gpu==1.22.0`,
  `nvidia-cudnn-cu12==9.10.2.21` instead) for older NVIDIA hardware/drivers.
  To use one: **Docker** — uncomment the `extends:` block under `web` in
  `compose.yml` (uses the shipped `hwaccel.yml` GPU reservation; set
  `BLOMBOORU_TAG=legacy` in `.env` for the legacy image), then
  `docker compose up -d`. **Podman** — in `blombooru-web.container` change
  `Image=` to the `:latest-cuda` (or `:legacy-cuda`) tag and uncomment the
  `#Device=nvidia.com/gpu=all` line (requires the NVIDIA container toolkit /
  CDI on the host), then `systemctl --user daemon-reload` and restart.
- **Shared tag database** — separate optional PostgreSQL instance, configured in
  the admin panel; local tags keep working if it is unreachable.

## Where your data lives

| Engine | Database | Settings | Media |
|---|---|---|---|
| Docker | volume `…_pgdata` | volume `…_data` (`settings.json`) | volume `…_media` |
| Podman | volume `blombooru-pgdata` | volume `blombooru-data` | volume `blombooru-media` |

Find the exact paths with `docker volume inspect <name>` /
`podman volume inspect <name>`. Back up by stopping the stack and copying the
three volumes (`pgdata` must come from PostgreSQL 17, as in both installs).

### Bind-mount variant (pre-existing host folders — optional, not the default)

New installs use the named volumes above. If you *already* keep the data as
plain folders — all four (`pgdata`, `media`, `data`, `redisdata`) under one
host root of your choosing; the maintainer's own deployment uses
`/mnt/media/selfhost/blombooru/`, which is an example from that machine, not a
default — mount those folders instead. Set the root in `.env`:

```ini
BLOMBOORU_HOST_ROOT=/your/host/root
```

Container paths stay the same, so an existing Python install's folders are
reused as-is:

Docker (`compose.bind.yml`, used as `docker compose -f compose.yml -f compose.bind.yml up -d`):

```yaml
services:
  web:
    volumes:
      - ${BLOMBOORU_HOST_ROOT}/media:/app/media
      - ${BLOMBOORU_HOST_ROOT}/data:/app/data
  db:
    volumes:
      - ${BLOMBOORU_HOST_ROOT}/pgdata:/var/lib/postgresql/data
  redis:
    volumes:
      - ${BLOMBOORU_HOST_ROOT}/redisdata:/data
```

Podman/Quadlet: replace the `.volume` references in the `.container` units with
plain bind mounts and disable SELinux labelling for these containers, e.g. in
`blombooru-db.container` (same pattern for `data`/`media`/`redisdata`):

```ini
Volume=/your/host/root/pgdata:/var/lib/postgresql/data
SecurityOpt=label=disable
```

> ⚠️ Do **not** use `:Z` on a bind-mounted `pgdata` that another container
> also mounts (even at a different time): `:Z` relabels the whole tree with
> that container's private SELinux categories and locks every other container
> out (`could not open file "global/pg_filenode.map": Permission denied` is
> the symptom). Plain binds + `label=disable` avoid relabelling entirely —
> this is the setup the maintainer's own deployment runs. If Postgres refuses
> to start on ownership, fix it once with
> `podman unshare chown -R 999:999 <…>/pgdata` (and `1000:1000` for
> `data`/`media`).

## Troubleshooting

- **Port already in use** — change `APP_PORT` (Docker) or `PublishPort=`
  (Podman), then restart.
- **"password authentication failed" for PostgreSQL** — `POSTGRES_PASSWORD` in
  `.env` no longer matches the password the existing `pgdata` was initialized
  with. Restore the original value; editing `.env` cannot change an existing
  database's password.
- **Quadlet units not picked up** — Podman ≥ 4.4 is required; run
  `systemctl --user daemon-reload` after copying units and check
  `systemctl --user status` for generator errors.
- **Containers stop when you log out (Podman)** — run
  `loginctl enable-linger "$USER"` once.
- **Logs** — Docker: `docker compose logs -f web`.
  Podman: `journalctl --user -u blombooru-web -f`.
- **Video seeking / Range requests** — media file serving honours single
  `Range` requests (`206 Partial Content`, `Content-Range`, `Accept-Ranges:
  bytes`, including suffix and open-ended ranges), which is what browser
  video playback/seeking uses. Multi-range requests are served as the first
  range only.
- **Login rate limiting** — built in, per IP: 5 failed logins within the
  window (anchored at the first failure) bans that IP for 15 minutes (HTTP
  429); a successful login clears the counter. Failed attempts report the
  remaining tries in the 401 detail. Behind a reverse proxy, set
  `BLOMBOORU_TRUSTED_PROXIES` (comma-separated IPs/CIDRs) so `X-Forwarded-For`
  is honoured only from trusted proxies; without it, the direct peer IP is
  used. Rate limiting does not replace TLS — put TLS in your reverse proxy
  if you expose the app beyond your LAN.

---

## Appendix — Quadlet units (`quadlet/`)

`blombooru.network`

```ini
[Network]
NetworkName=blombooru
```

`blombooru-pgdata.volume` (identical pattern for `-data` and `-media`,
with `VolumeName=blombooru-data` / `blombooru-media`)

```ini
[Volume]
VolumeName=blombooru-pgdata
```

`blombooru-db.container`

```ini
[Container]
Image=docker.io/library/postgres:17
ContainerName=blombooru-db
Network=blombooru.network
EnvironmentFile=%h/blombooru/.env
Volume=blombooru-pgdata.volume:/var/lib/postgresql/data

[Service]
Restart=always

[Install]
WantedBy=default.target
```

`blombooru-web.container`

```ini
[Container]
Image=ghcr.io/finnynull/blombooru-rs:latest
ContainerName=blombooru-web
Network=blombooru.network
EnvironmentFile=%h/blombooru/.env
# Keep the in-container app port fixed at 8000; customize the host side via
# PublishPort only (APP_PORT in .env is for Docker Compose).
Environment=UVICORN_PORT=8000
PublishPort=8000:8000
Volume=blombooru-data.volume:/app/data
Volume=blombooru-media.volume:/app/media

[Unit]
After=blombooru-db.service

[Service]
Restart=always

[Install]
WantedBy=default.target
```

`blombooru-redis.container` (optional cache — copied with the other units but
not autostarted; no `[Install]` section, internal network only, no password):

```ini
[Container]
Image=docker.io/library/redis:7-alpine
ContainerName=blombooru-redis
Network=blombooru.network
EnvironmentFile=%h/blombooru/.env
Exec=redis-server --save 60 1 --loglevel warning
Volume=blombooru-redisdata.volume:/data

[Service]
Restart=always
```
