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
- Rust: `ghcr.io/finnynull/blombooru-rs:latest` (digest
  `sha256:64c88b1b…`, image `c99189dd…`, built from commit `7855204`)

Both applications had the Redis response cache enabled for the main tables;
`CACHE=off` (below) disables it for both.

## Latency

| Endpoint | Python p50 | Python p95 | Python p99 | Rust p50 | Rust p95 | Rust p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `html_gallery` (`/`) | 18.24 | 20.73 | 22.10 | **2.77** | **3.48** | **4.11** |
| `api_media_list` | 59.86 | 68.03 | 84.92 | **1.54** | **2.23** | **2.86** |
| `api_search_filter` | 63.58 | 71.82 | 88.57 | **1.65** | **2.39** | **3.01** |
| `api_media_detail` | 87.75 | 123.56 | 131.06 | **1.10** | **1.52** | **1.84** |
| `api_autocomplete` | 9.59 | 11.72 | 13.31 | **0.70** | **2.91** | **4.47** |

## Throughput

| Endpoint | Python req/s | Rust req/s | Speed-up |
| --- | ---: | ---: | ---: |
| `html_gallery` | 429.5 | 2,825.3 | 6.6× |
| `api_media_list` | 132.0 | 4,963.7 | 37.6× |
| `api_search_filter` | 124.2 | 4,641.0 | 37.4× |
| `api_media_detail` | 90.6 | 6,912.6 | 76.3× |
| `api_autocomplete` | 815.9 | 7,685.9 | 9.4× |

## Resources

| Metric | Python | Rust |
| --- | ---: | ---: |
| Idle memory (`podman stats`) | 158.9 MB | **5.4 MB** |
| Memory under load | 159.9–166.1 MB | **22.0–26.4 MB** |
| Peak CPU during a run (one core = 100%) | 93.2% | 217.7% |
| CPU per request (`api_search_filter`) | ~7.42 ms | **~0.41 ms** |

The Rust process burns more absolute CPU because it is multi-threaded and
serves roughly 37× the requests; per request it uses about 18× less CPU
(computed as average CPU% × 10 / req/s, one core = 100%).

## Artifact size

| Artifact | Original (Python) | Rust |
| --- | ---: | ---: |
| Container image | 1.05 GB (1,051,357,303 B) | **583 MB** (583,337,655 B) |
| Runtime dependencies | 778 MB (`site-packages`) | **34.8 MB** (single binary) |
| App files in `/app` | 11 MB | 3.2 MB (`/app/web`; binary above) |

## Without the Redis cache

Both applications were also measured with `CACHE=off` (Redis cache disabled on
both, including Rust). This isolates the uncached request path.

| Endpoint | Python req/s | Python p50 | Python p95 | Python p99 | Rust req/s | Rust p50 | Rust p95 | Rust p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `html_gallery` | 397.6 | 18.93 | 25.37 | 28.10 | **2,780.7** | **2.78** | **3.52** | **4.15** |
| `api_media_list` | 11.7 | 674.26 | 806.17 | 837.16 | **1,628.2** | **4.77** | **6.19** | **7.25** |
| `api_search_filter` | 10.8 | 738.93 | 891.52 | 930.43 | **1,465.6** | **5.28** | **6.89** | **8.07** |
| `api_media_detail` | 81.3 | 96.85 | 125.38 | 154.75 | **7,072.5** | **1.08** | **1.48** | **1.77** |
| `api_autocomplete` | 114.8 | 68.24 | 94.03 | 105.81 | **7,924.8** | **0.97** | **1.30** | **1.58** |

Without cache, Rust is 7.0×–139× faster by throughput. Media list and search
drop sharply when Redis is disabled in Rust too (4,963.7 → 1,628.2 and
4,641.0 → 1,465.6 req/s), while detail and autocomplete are essentially
unchanged.

## Notes and caveats

- **Different concurrency models.** The original runs one `uvicorn` worker
  (its default) on one core (peak 93.2% CPU); the Rust port runs one
  multi-threaded Axum process (peak 217.7% CPU across ~2 cores). Running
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
