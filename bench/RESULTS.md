# Results

Environment: Fedora Linux 45, 12 vCPUs, 14 GiB RAM, NVMe. Both applications
run as containers against the same PostgreSQL 17 server with identical seeded
data (300 media, 1,200 tags). 8 concurrent keep-alive clients, 4 s warm-up,
20 s measured per endpoint. Full method: [README.md](README.md).

> Indicative numbers from a single host, not a controlled benchmark suite.
> Latencies are milliseconds; throughput is requests per second.

Images measured:

- Original Python: `ghcr.io/mrblomblo/blombooru:latest` (digest
  `sha256:fc3477cd…`, image `55467fa0…`)
- Rust: `localhost/blombooru-rs-private:latest`, built from
  `https://github.com/FinnyNull/Blombooru-rs-private` commit
  `636436f9ae17a0c3c0c73eca8b4a082f37be726c` (`main`) with its `Dockerfile`
  (image `5474ad10…`, size 583,338,462 B; labels confirm
  `org.opencontainers.image.source=https://github.com/FinnyNull/Blombooru-rs-private`
  and the same revision)

Both applications had the Redis response cache enabled for the main tables;
`CACHE=off` (below) disables it for both.

## Latency

| Endpoint | Python p50 | Python p95 | Python p99 | Rust p50 | Rust p95 | Rust p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `html_gallery` (`/`) | 18.44 | 24.01 | 26.38 | **2.85** | **3.73** | **4.51** |
| `api_media_list` | 60.87 | 68.89 | 84.04 | **1.55** | **2.38** | **3.16** |
| `api_search_filter` | 64.84 | 73.44 | 95.21 | **1.62** | **2.50** | **3.36** |
| `api_media_detail` | 91.31 | 116.16 | 126.37 | **1.13** | **1.67** | **2.22** |
| `api_autocomplete` | 9.65 | 12.25 | 13.87 | **0.72** | **3.08** | **4.79** |

## Throughput

| Endpoint | Python req/s | Rust req/s | Speed-up |
| --- | ---: | ---: | ---: |
| `html_gallery` | 414.6 | 2,716.0 | 6.6× |
| `api_media_list` | 129.4 | 4,869.0 | 37.6× |
| `api_search_filter` | 121.6 | 4,643.8 | 38.2× |
| `api_media_detail` | 86.0 | 6,559.6 | 76.3× |
| `api_autocomplete` | 822.4 | 7,333.9 | 8.9× |

## Resources

| Metric | Python | Rust |
| --- | ---: | ---: |
| Idle memory (`podman stats`) | 151.9 MB | **6.9 MB** |
| Memory under load | 153.3–157.6 MB | **24.4–31.2 MB** |
| Peak CPU during a run (one core = 100%) | 91.5% | 212.7% |
| CPU per request (`api_search_filter`) | ~7.40 ms | **~0.40 ms** |

The Rust process burns more absolute CPU because it is multi-threaded and
serves roughly 38× the requests; per request it uses about 18× less CPU
(computed as average CPU% × 10 / req/s, one core = 100%).

## Artifact size

| Artifact | Original (Python) | Rust |
| --- | ---: | ---: |
| Container image | 1.05 GB (1,051,357,303 B) | **583 MB** (583,338,462 B) |
| Runtime dependencies | 778 MB (`site-packages`) | **34.8 MB** (single binary) |
| App files in `/app` | 11 MB | 3.2 MB (`/app/web`; binary above) |

## Without the Redis cache

Both applications were also measured with `CACHE=off` (Redis cache disabled on
both, including Rust). This isolates the uncached request path.

| Endpoint | Python req/s | Python p50 | Python p95 | Python p99 | Rust req/s | Rust p50 | Rust p95 | Rust p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `html_gallery` | 407.9 | 18.39 | 26.14 | 31.03 | **2,727.8** | **2.83** | **3.67** | **4.45** |
| `api_media_list` | 11.5 | 684.70 | 850.88 | 914.78 | **1,587.4** | **4.86** | **6.57** | **7.85** |
| `api_search_filter` | 10.9 | 720.11 | 880.95 | 1,006.96 | **1,408.2** | **5.46** | **7.49** | **8.92** |
| `api_media_detail` | 91.0 | 89.12 | 123.17 | 130.27 | **6,811.0** | **1.10** | **1.62** | **2.14** |
| `api_autocomplete` | 113.6 | 67.95 | 93.29 | 106.67 | **7,638.0** | **0.99** | **1.41** | **1.88** |

Without cache, Rust is 7×–129× faster by throughput. Media list and search
drop sharply when Redis is disabled in Rust too (4,869.0 → 1,587.4 and
4,643.8 → 1,408.2 req/s), while detail and autocomplete are essentially
unchanged.

## Notes and caveats

- **Different concurrency models.** The original runs one `uvicorn` worker
  (its default) on one core (peak 91.5% CPU); the Rust port runs one
  multi-threaded Axum process (peak 212.7% CPU across ~2 cores). Running
  uvicorn with more workers would raise Python throughput, but it is not the
  default deployment and each worker needs its own memory.
- **Caching is part of both designs.** Both apps cache JSON responses in Redis;
  the main tables repeat the same URLs, so steady-state numbers are cache hits.
  That is representative of a gallery being browsed, but it does flatter both
  applications. The no-cache table shows the uncached query path.
- **Response sizes are comparable.** For `limit=50`, the Python list response
  was 93.7 KB and the Rust response 94.7 KB (search: 99.9 KB vs 101.0 KB;
  gallery page: 129.7 KB vs 122.5 KB), so the speedups are not from returning
  smaller payloads.
- **No media files on disk.** Only database and template work is measured, not
  image decoding or thumbnail generation.
- **One host, one dataset.** Run [`run.sh`](run.sh) on your own hardware to get
  numbers for your workload. Raw reports: [`results/`](results/).
