# Blombooru-RS

A self-hosted, personal booru for organizing and tagging your own images,
videos, and GIFs. Blombooru-RS is a Rust implementation of
[Blombooru](https://github.com/mrblomblo/blombooru) and a **drop-in
replacement** for existing Blombooru libraries: point it at the same
PostgreSQL data, `data/`, and media, and your library, settings, and logins
keep working.

Runs on **Linux (`amd64`)** with either **Docker Compose** or **Podman +
Quadlet**. Pick one for your install — switching an existing installation
between Docker and Podman later is not supported.

> **Already have a Blombooru library?** Point Blombooru-RS at your existing
> `pgdata`, `data`, and `media` and swap only the `web` image to
> `ghcr.io/finnynull/blombooru-rs:latest`. That is the whole upgrade. The
> Rust app reads Python Blombooru's PostgreSQL 17 data, `data/settings.json`,
> and media directly — existing users/logins, tags, albums, settings, and
> files work immediately with no conversion, re-upload, or onboarding step.
> See [Already have a Blombooru library?](#already-have-a-blombooru-library-plug-and-play).

## What runs

- One Blombooru-RS web container (Rust app, includes ffmpeg)
- PostgreSQL 17 for the database
- Redis **optional** (cache only, off by default)
- AI auto-tagging **optional** (off by default; can be enabled later)

## Requirements

- Linux x86_64 (`amd64`)
- One of:
  - **Docker Engine** + **Docker Compose v2**, or
  - **Podman ≥ 4.4** (5+ recommended) with **systemd user services** (Quadlet)
- Port `8000` free on the host (or choose another — see below)
- Optional, for local AI tagging: an NVIDIA GPU + NVIDIA Container
  Toolkit/CDI support
- No build step and nothing else to install: release images are pulled from
  `ghcr.io/finnynull/blombooru-rs` (public, no registry login needed). The
  image contains the web UI, backend, ffmpeg, and database migrations.

## Images and platforms

All images are public on GHCR and built for **`linux/amd64` only** (no arm64):

| Tag | Description |
|---|---|
| `ghcr.io/finnynull/blombooru-rs:latest` | Standard app + ffmpeg; no CUDA/ONNX runtime; external HTTP taggers work |
| `ghcr.io/finnynull/blombooru-rs:latest-cuda` | Standard app + CUDA runtime for local ONNX AI tagging on current NVIDIA setups |
| `ghcr.io/finnynull/blombooru-rs:legacy-cuda` | Standard app + older CUDA runtime (ONNX Runtime 1.22 / cuDNN 9.10) for older NVIDIA setups |

The images include ffmpeg for video thumbnails and transcoding, and Linux
AVIF still decoding. Blombooru-RS is based on
[Blombooru](https://github.com/mrblomblo/blombooru).

## Why Blombooru-RS?

A Rust implementation built as a **storage drop-in replacement** for the
Python app — same PostgreSQL schema, same `data/`/`media/` layout, same
users. On top of full compatibility with existing libraries (see
[plug-and-play migration](#already-have-a-blombooru-library-plug-and-play)):

|  | Original (Python) | Blombooru-RS |
| --- | ---: | ---: |
| Runtime | Python / FastAPI | Single Rust binary (+ ffmpeg) |
| Media list latency (p50) | ~60 ms | **~0.8 ms** |
| Media list throughput | ~132 req/s | **~7,494 req/s** |
| Idle memory | ~152 MB | **~8 MB** |

Indicative numbers from [bench/RESULTS.md](bench/RESULTS.md) (identical
seeded data, 8 concurrent clients, single host) — roughly 16×–98×
throughput depending on endpoint.

Also included:

- **Built-in toolkit** (no Tampermonkey userscript): bigger/sharper
  previews, infinite scroll, only-parents view, child-count badges, bulk
  copy/paste of post metadata, handy download button. Settings live under
  **Admin → Toolkit**.
- **AI tagging on GPU**: the optional `latest-cuda` / `legacy-cuda` images
  run WD Tagger v3 and PixAI locally (PixAI downloads an FP16 build,
  ~947 MB instead of ~1,980 MB). The plain image needs no GPU.
- **Caching that just works**: an always-on in-process cache needs no
  Redis; optionally share Redis with a Python instance while you test the
  migration side-by-side — both apps stay in sync.
- **Format support**: JPEG XL, HEIC/HEIF, AVIF, WebP — plus mid-size WebP
  previews so large PNG originals open fast even though originals are
  never modified or re-encoded in storage.
- **Hardened defaults**: strict admin gates for API keys, revocable
  session tokens, upload/decode size caps, contained file serving, and
  security headers — with no extra configuration to learn.

---

## 1. Get the setup files

Clone the public repository:

```bash
git clone https://github.com/FinnyNull/Blombooru-rs-v2.git ~/blombooru
cd ~/blombooru
cp example.env .env
chmod 600 .env
```

This gives you:

| File / folder | Purpose |
|---|---|
| `compose.yml` | Docker Compose stack (web + PostgreSQL; optional Redis) |
| `hwaccel.yml` | Optional Docker GPU passthrough for CUDA images |
| `quadlet/` | Podman + Quadlet unit files |
| `example.env` | Template for `.env` |

The rest of the repository is source code; you do **not** need to build
anything to run Blombooru-RS.

## 2. Configure `.env`

Open `.env` and set at least:

```ini
# Web UI port on the host (Docker Compose; for Quadlet edit PublishPort in the unit)
APP_PORT=8000

# PostgreSQL — used when the database is first initialized
POSTGRES_USER=postgres
POSTGRES_PASSWORD=replace_with_a_long_random_password
POSTGRES_DB=blombooru
POSTGRES_HOST=db
POSTGRES_PORT=5432

# Admin account created automatically on first start when the database is empty.
# Leave these empty to use the browser onboarding page instead.
BLOMBOORU_ADMIN_USERNAME=admin
BLOMBOORU_ADMIN_PASSWORD=replace_with_a_strong_admin_password

# Optional Redis cache (off by default)
REDIS_ENABLED=false
REDIS_HOST=redis
REDIS_PORT=6379
REDIS_DB=0
REDIS_PASSWORD=replace_with_a_redis_password
```

Generate strong passwords with:

```bash
openssl rand -hex 24
```

### Docker vs Podman values in `.env`

| Variable | Docker Compose | Podman + Quadlet |
|---|---|---|
| `POSTGRES_HOST` | `db` | `blombooru-db` |
| `REDIS_HOST` | `redis` | `blombooru-redis` |
| `REDIS_PASSWORD` | a strong password (if using Redis) | leave empty (internal network only) |
| `APP_PORT` | changes the published web port | ignored; edit `PublishPort=` in the web unit |

**Important:** `POSTGRES_PASSWORD` only initializes a new database. Once
`pgdata` exists, editing `.env` does not change the database password.

If you left `BLOMBOORU_ADMIN_USERNAME` / `BLOMBOORU_ADMIN_PASSWORD` empty,
the app shows the browser onboarding page on first visit instead of creating
an account automatically.

## 3. Start Blombooru-RS

### Option A — Docker Compose

```bash
docker compose up -d
docker compose logs -f web    # watch first boot; press Ctrl+C to stop following
```

Open <http://localhost:8000>.

### Option B — Podman + Quadlet

The Quadlet units read the environment file from `~/blombooru/.env`. Make
sure `.env` is there (the clone command above puts it there), with the Podman
hostnames set as shown in the table above.

```bash
mkdir -p ~/.config/containers/systemd
cp ~/blombooru/quadlet/*.network \
   ~/blombooru/quadlet/*.volume \
   ~/blombooru/quadlet/*.container \
   ~/.config/containers/systemd/
```

Start the database and web services:

```bash
loginctl enable-linger "$USER"     # keep containers running after logout
systemctl --user daemon-reload
systemctl --user start blombooru-web.service
journalctl --user -u blombooru-web -f
```

Quadlet's `[Install]` section registers the generated services for user login
automatically. On newer systemd versions `systemctl --user enable` can reject
generated units, so use `start`; the unit is still started at boot/login
through the generator's `default.target.wants` links.

The web unit requires `blombooru-db.service`, so PostgreSQL starts
automatically with the web app.

Copying `blombooru-redis.container` is harmless: it has no `[Install]`
section and will not start until you start it yourself (see Optional
features).

Open <http://localhost:8000>.

To use a different host port with Quadlet, edit the installed
`~/.config/containers/systemd/blombooru-web.container`:

```ini
PublishPort=8080:8000
```

Then reload and restart:

```bash
systemctl --user daemon-reload
systemctl --user restart blombooru-web.service
```

The container's internal port stays `8000`; only the host side changes.

### Option C — I already have a Blombooru library (plug and play)

Keep your existing `pgdata`, `data`, and `media` volumes/folders and swap
only the `web` image. No conversion, import, or re-upload — existing users,
settings, and files work immediately.

**Existing Docker Compose install:**

1. Stop it (never `-v` — that deletes your library volumes):
   ```bash
   docker compose down
   ```
2. In the same project folder, change only the `web` image in `compose.yml`:
   ```yaml
   image: ghcr.io/finnynull/blombooru-rs:latest
   ```
3. Keep `.env`, the project folder, and all volume lines unchanged.
4. Start Blombooru-RS:
   ```bash
   docker compose up -d
   ```

**Existing Podman install:**

1. Stop the web service:
   ```bash
   systemctl --user stop blombooru-web.service
   ```
2. Change only `Image=` in the installed web unit:
   ```ini
   Image=ghcr.io/finnynull/blombooru-rs:latest
   ```
3. Keep the same volumes and `.env`.
4. Reload and start again:
   ```bash
   systemctl --user daemon-reload
   systemctl --user start blombooru-web.service
   ```

If your units use different data paths, keep mounting the existing
`pgdata` at `/var/lib/postgresql/data`, `data` at `/app/data`, and
`media` at `/app/media`.

## 4. First login

If you set the admin values in `.env`, log in with that username and
password. Otherwise, finish the onboarding page in your browser.

If you pointed Blombooru-RS at an **existing Blombooru library**, onboarding
is already complete — your existing users, logins, settings, and library are
used as-is; just log in with your existing account.

After logging in, change the admin password in the admin panel. You can
remove `BLOMBOORU_ADMIN_PASSWORD` from `.env` once the account exists.

The first boot creates the database schema and `data/settings.json` inside
the data volume automatically.

---

## Optional: local GPU AI tagging

The default `latest` image has **no CUDA runtime**; it supports external
HTTP taggers only and runs fine without a GPU. For local ONNX inference on an
NVIDIA GPU, use one of the CUDA images:

| Image tag | Use when |
|---|---|
| `ghcr.io/finnynull/blombooru-rs:latest-cuda` | Current NVIDIA driver/GPU (ONNX Runtime 1.23.2, CUDA 12.9 libs, cuDNN 9.24) |
| `ghcr.io/finnynull/blombooru-rs:legacy-cuda` | Older NVIDIA driver/GPU if `latest-cuda` doesn't work (ONNX Runtime 1.22.0, cuDNN 9.10) |

Both CUDA images are `linux/amd64` only and are large downloads because they
bundle the NVIDIA user-mode libraries.

Set the device preference in `.env`:

```ini
# auto: use CUDA when available, otherwise CPU
# cuda: require CUDA (fails loudly if the GPU/runtime is missing)
# cpu:  force CPU
BLOMBOORU_WD_TAGGER_DEVICE=auto
```

### Docker Compose with GPU

1. In `compose.yml`, change the `image:` line under `web` to the CUDA image:

   ```yaml
   web:
     image: ghcr.io/finnynull/blombooru-rs:latest-cuda
   ```

   Use `legacy-cuda` instead if needed.

2. Uncomment the `extends:` block under `web` to enable the NVIDIA device
   reservation from `hwaccel.yml`:

   ```yaml
   web:
     image: ghcr.io/finnynull/blombooru-rs:latest-cuda
     extends:
       file: hwaccel.yml
       service: cuda
   ```

3. Start or recreate the stack:

   ```bash
   docker compose up -d
   ```

The NVIDIA Container Toolkit must be installed and configured for Docker.

### Podman + Quadlet with GPU

Edit the installed
`~/.config/containers/systemd/blombooru-web.container`:

```ini
Image=ghcr.io/finnynull/blombooru-rs:latest-cuda
Device=nvidia.com/gpu=all
```

Use `legacy-cuda` instead of `latest-cuda` if needed. Then:

```bash
systemctl --user daemon-reload
systemctl --user restart blombooru-web.service
```

The host must have the NVIDIA driver and NVIDIA Container Toolkit/CDI
configured (`nvidia-smi` should work). After the app starts, enable and
configure the AI tagger in the admin panel. Models download on demand into
the data volume.

## Optional: Redis cache

Redis is cache-only and off by default. The app works normally without it,
and losing the Redis volume costs nothing.

- **Docker Compose:** set a strong `REDIS_PASSWORD` and `REDIS_ENABLED=true`
  in `.env`, then run `docker compose --profile cache up -d` (this starts
  Redis and recreates the web container with the updated environment). You
  can also toggle Redis later in the admin panel.
- **Podman + Quadlet:** leave `REDIS_PASSWORD=` empty in `.env` (the shipped
  Redis unit has no password and is only reachable on the internal network),
  set `REDIS_ENABLED=true`, then start Redis and restart the web service:

  ```bash
  systemctl --user start blombooru-redis.service
  systemctl --user restart blombooru-web.service
  ```

  You can also toggle Redis later in the admin panel.

---

## Updating

### Docker Compose

```bash
docker compose pull web
docker compose up -d
```

### Podman + Quadlet

```bash
podman pull ghcr.io/finnynull/blombooru-rs:latest
systemctl --user restart blombooru-web.service
```

For a CUDA install, pull and use `latest-cuda` or `legacy-cuda` instead (and
keep `Image=` in the web unit matching it).

## Where your data lives

| Data | Docker Compose | Podman + Quadlet |
|---|---|---|
| PostgreSQL | volume `…_pgdata` | volume `blombooru-pgdata` |
| Settings + models | volume `…_data` (`settings.json`) | volume `blombooru-data` |
| Media files | volume `…_media` | volume `blombooru-media` |
| Redis (optional) | volume `…_redisdata` | volume `blombooru-redisdata` |

Find the exact volume names/paths with:

```bash
docker volume ls
docker volume inspect <volume-name>

podman volume ls
podman volume inspect <volume-name>
```

**Backups:** stop the stack, then copy/archive `pgdata`, `data`, and `media`
together. `pgdata` must be from PostgreSQL 17.

> **Never run `docker compose down -v` and never delete the volumes** — that
> removes your entire library. Use `docker compose down` (without `-v`) to
> stop the stack.

## Already have a Blombooru library? (plug and play)

Blombooru-RS is designed as a drop-in replacement for an existing Blombooru
installation. Keep your existing **`pgdata`**, **`data`**, and **`media`**
volumes/folders and point the Rust `web` container at them. There is no data
conversion, import, or re-upload step — existing PostgreSQL users, settings,
and media populate the app immediately.

- **Existing Docker Compose install:** stop it with `docker compose down`
  (never `-v`), change only the `web` image in `compose.yml` to
  `ghcr.io/finnynull/blombooru-rs:latest`, keep `.env`, the project folder,
  and all volume lines unchanged, then run `docker compose up -d`.
- **Existing Podman install:** stop the web service, change only `Image=` in
  the web unit to `ghcr.io/finnynull/blombooru-rs:latest`, keep the same
  volumes and `.env`, run `systemctl --user daemon-reload`, and start it
  again. If your units use different data paths, keep mounting the existing
  `pgdata` at `/var/lib/postgresql/data`, `data` at `/app/data`, and `media`
  at `/app/media`.

Your PostgreSQL 17 data, `data/settings.json` (including the existing secret
key, so existing logins keep working), and media files are reused as-is.
The Rust app skips onboarding when users already exist and applies only
additive database changes; its own migration bookkeeping lives in an extra
table that Python ignores. Rolling back is the reverse image swap on the
same engine and volumes.

If your existing install uses **host folders (bind mounts)** instead of named
volumes, keep mounting those same folders at `/app/media`, `/app/data`, and
`/var/lib/postgresql/data`. For Podman, use plain bind mounts with
`SecurityLabelDisable=true` in each container unit; do **not** use `:Z` on a
bind-mounted `pgdata` that other containers also use. For Docker, a
`compose.override.yml` can replace the volumes:

```yaml
services:
  web:
    volumes:
      - /your/host/root/media:/app/media
      - /your/host/root/data:/app/data
  db:
    volumes:
      - /your/host/root/pgdata:/var/lib/postgresql/data
```

For Podman, replace the `Volume=` lines in the installed `web`/`db` (and
optional `redis`) units with those same plain bind mounts and add
`SecurityLabelDisable=true` to each of those containers. Include the network
unit `blombooru.network` and run `systemctl --user daemon-reload` after editing
the installed units.

## Troubleshooting

- **Port already in use** — change `APP_PORT` in `.env` (Docker) or
  `PublishPort=` in the installed web unit (Podman), then restart.
- **`password authentication failed` for PostgreSQL** — `POSTGRES_PASSWORD`
  in `.env` does not match the password the existing `pgdata` was created
  with. Restore the original value; editing `.env` cannot change an existing
  database password.
- **Podman services don't start** — ensure Podman ≥ 4.4, run
  `loginctl enable-linger "$USER"`, and after copying/editing units run
  `systemctl --user daemon-reload`. Check status/logs with:

  ```bash
  systemctl --user status blombooru-db.service blombooru-web.service
  journalctl --user -u blombooru-web -f
  ```

  Also make sure the units read `~/blombooru/.env` and that it has the Podman
  hostnames (`blombooru-db`, `blombooru-redis`).
- **Logs** — Docker: `docker compose logs -f web`; Podman:
  `journalctl --user -u blombooru-web -f`.
- **GPU not used / AI tagger errors** — check that `nvidia-smi` works on the
  host, NVIDIA Container Toolkit/CDI is configured, the `Device=` line or
  `hwaccel.yml` is enabled, and you are using `latest-cuda` or `legacy-cuda`.
  With `BLOMBOORU_WD_TAGGER_DEVICE=cuda`, a missing GPU/runtime fails with an
  error instead of quietly using the CPU.
- **Accessing from another machine** — use `http://<server-ip>:8000` and
  make sure the host firewall allows the port. If exposed beyond your LAN,
  put TLS in a reverse proxy. When behind a reverse proxy, set
  `BLOMBOORU_TRUSTED_PROXIES` to the proxy IP(s)/CIDR(s) so login rate
  limiting sees real client IPs.
- **Login lockout** — 5 failed logins from one IP within the login window
  temporarily block that IP for 15 minutes (HTTP 429). A successful login
  clears the failure count.

