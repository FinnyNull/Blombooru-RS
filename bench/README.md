# Benchmarks

Compares the Blombooru-RS port (storage-port branch) against the original
Blombooru Python application on the same hardware, database and dataset.

> These numbers are indicative, not a rigorous scientific benchmark. They were
> produced on one machine with one dataset; your workload will differ. Re-run
> `run.sh` to reproduce them locally.

## Method

- **Host:** Fedora Linux 45, kernel `7.3.9-300.fc45.x86_64`, 12 vCPUs,
  14 GiB RAM, NVMe storage, Podman 6.2.1 rootless.
- **Database:** one PostgreSQL 17 container (`postgres:17-alpine`) with two
  separate databases, one per application. Both use the upstream Python schema
  (`blombooru_*` tables and enum types), because Blombooru-RS is a storage
  drop-in replacement.
- **Dataset:** identical logical data in both — 300 media rows, 1,200 tags,
  8 tags per media (2,400 links) plus one popular tag on 60 media. Seeded by
  [`seed.py`](seed.py) (`--style py` and `--style rs` generate the same
  upstream-shaped SQL). No media files are present on disk; the benchmark
  measures request handling, not image I/O.
- **Deployment:** both run as containers. Python uses the published image
  `ghcr.io/mrblomblo/blombooru:latest` (default single `uvicorn` worker). The
  reported Rust numbers used an image built directly from the `Blombooru-rs-v2` repo
  `https://github.com/FinnyNull/Blombooru-rs-v2` at commit `1b113d0`
  (`Dockerfile`, default target), tagged `localhost/blombooru-rs-private:latest`
  (one multi-threaded Axum process). Both are configured with the Redis
  response cache enabled (`REDIS_ENABLED=true`) and share the same Redis
  container; Redis is flushed between the two runs. Rust also has an
  always-on in-process L1 response cache (works with no Redis at all). If no
  local image exists, `run.sh` pulls `ghcr.io/finnynull/blombooru-rs:latest`;
  set `BUILD_RS=1` (and optionally `RS_IMG=...`) to build from the checked-out
  source instead.
- **Authentication:** both requests carry the `admin_token` session cookie
  created during onboarding.
- **Load:** 8 keep-alive worker threads, 4 s warm-up discarded, 20 s measured
  per endpoint, endpoints run sequentially.
- **Latency:** wall-clock per request, reported as p50/p95/p99.
- **CPU / memory:** sampled every 2 s with `podman stats` during the run.
- **Without Redis:** `CACHE=off` runs both applications with the Redis response
  cache disabled. Python then uses its uncached query path; Rust keeps its
  always-on in-process L1 cache, which needs no external service.

## Endpoints

| Name | Request |
| --- | --- |
| `html_gallery` | `GET /` (server-rendered gallery page) |
| `api_media_list` | `GET /api/media?limit=50&page=1` |
| `api_search_filter` | `GET /api/search?q=tag_0007&limit=50&page=1` |
| `api_media_detail` | `GET /api/media/42` |
| `api_autocomplete` | `GET /api/tags/autocomplete?q=tag_000` |

## Results

See [RESULTS.md](RESULTS.md). Raw reports are in [`results/`](results/).

## Reproduce

```bash
# from the repository root, with podman available
bash bench/run.sh                 # Redis cache enabled (default deployment)
CACHE=off bash bench/run.sh       # both apps without Redis cache
BUILD_RS=1 bash bench/run.sh      # build Rust from this checkout instead of GHCR

# the reported results used the private-repo source build:
BUILD_RS=1 RS_IMG=localhost/blombooru-rs-private:latest bash bench/run.sh
```

The script starts PostgreSQL and Redis, onboards both apps, seeds data, and
writes JSON reports per app (`/tmp/bench-out` by default, override with
`OUT_DIR`). It leaves the benchmark containers running; remove them with the
command it prints at the end.
