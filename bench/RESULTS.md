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
  `https://github.com/FinnyNull/Blombooru-rs-v2` commit
  `1b113d0fda76e94226de2881abcfa90a892bfd15` (`main`, repository formerly
  named `Blombooru-rs-private`) with its `Dockerfile` (image `91edb943…`,
  size 583,258,590 B; build labels recorded the source URL at the time as
  `https://github.com/FinnyNull/Blombooru-rs-private`, which now redirects
  to `Blombooru-rs-v2`)

Both applications were measured with the Redis response cache enabled for the
main tables. The Rust build also has an always-on in-process L1 response cache
(no Redis required); `CACHE=off` (below) disables Redis for both, while Rust
keeps its built-in L1 cache.

## Latency

| Endpoint | Python p50 | Python p95 | Python p99 | Rust p50 | Rust p95 | Rust p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `html_gallery` (`/`) | 18.47 | 24.13 | 26.29 | **1.12** | **2.17** | **2.83** |
| `api_media_list` | 60.21 | 68.38 | 82.40 | **0.80** | **2.53** | **4.02** |
| `api_search_filter` | 64.20 | 72.43 | 85.91 | **0.81** | **2.56** | **4.09** |
| `api_media_detail` | 95.05 | 124.99 | 143.43 | **0.76** | **2.44** | **3.56** |
| `api_autocomplete` | 9.50 | 11.27 | 12.52 | **0.73** | **2.48** | **3.64** |

## Throughput

| Endpoint | Python req/s | Rust req/s | Speed-up |
| --- | ---: | ---: | ---: |
| `html_gallery` | 404.4 | 6,537.9 | 16.2× |
| `api_media_list` | 131.8 | 7,493.9 | 56.9× |
| `api_search_filter` | 123.1 | 7,440.8 | 60.5× |
| `api_media_detail` | 83.3 | 8,156.5 | 97.9× |
| `api_autocomplete` | 831.7 | 8,310.5 | 10.0× |

## Resources

| Metric | Python | Rust |
| --- | ---: | ---: |
| Idle memory (`podman stats`) | 152.4 MB | **7.8 MB** |
| Memory under load | 153.2–158.4 MB | **14.7–23.6 MB** |
| Peak CPU during a run (one core = 100%) | 94.0% | **29.2%** |
| CPU per request (`api_search_filter`) | ~7.56 ms | **~0.035 ms** |

Rust serves roughly 60× the search requests while using less than a third of a
core; per request it uses about 214× less CPU (computed as average CPU% × 10 /
req/s, one core = 100%). Large 94–122 KB responses are now limited mainly by
the ~0.7–0.8 GB/s localhost loopback / 8-thread Python client in this harness,
not by server CPU.

## Artifact size

| Artifact | Original (Python) | Rust |
| --- | ---: | ---: |
| Container image | 1.05 GB (1,051,357,303 B) | **583 MB** (583,258,590 B) |
| Runtime dependencies | 778 MB (`site-packages`) | **34.7 MB** (single binary) |
| App files in `/app` | 11 MB | 3.2 MB (`/app/web`; binary above) |

## Without the Redis cache

Both applications were measured with `CACHE=off` (Redis disabled). Python runs
the uncached query path on one worker; Rust keeps its always-on in-process L1
cache (it needs no Redis for this cache), so these rows show Python uncached
versus the Rust **no-external-services** default path.

| Endpoint | Python req/s | Python p50 | Python p95 | Python p99 | Rust req/s | Rust p50 | Rust p95 | Rust p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `html_gallery` | 427.4 | 17.99 | 22.25 | 24.22 | **6,354.9** | **1.18** | **2.10** | **2.66** |
| `api_media_list` | 11.8 | 671.78 | 821.89 | 824.75 | **7,143.0** | **0.90** | **2.49** | **3.71** |
| `api_search_filter` | 10.6 | 744.46 | 885.93 | 901.57 | **6,989.8** | **0.94** | **2.47** | **3.62** |
| `api_media_detail` | 90.0 | 89.47 | 128.57 | 137.95 | **8,226.8** | **0.76** | **2.40** | **3.50** |
| `api_autocomplete` | 107.3 | 74.50 | 95.13 | 105.68 | **8,343.5** | **0.72** | **2.48** | **3.70** |

Without Redis, Rust is 15×–659× faster by throughput, and needs no external
cache service to do it.

## Notes and caveats

- **Different concurrency models.** The original runs one `uvicorn` worker
  (its default) on one core (peak 94.0% CPU); the Rust port runs one
  multi-threaded Axum process and uses at most ~29% of one core in these runs
  because responses are served from its in-process cache. Running uvicorn with
  more workers would raise Python throughput, but it is not the default
  deployment and each worker needs its own memory.
- **Caching is part of both designs.** Python caches JSON responses in Redis;
  Rust caches in process (L1, always on) with optional Redis as an L2 shared
  cache. The main tables repeat the same URLs, so steady-state numbers are
  cache hits. That is representative of a gallery being browsed, and makes
  Redis optional for a simple plug-and-play Rust deployment. Writes invalidate
  all cache prefixes in-process (and in Redis when connected); the L1 TTL is
  60 s as an extra bound.
- **Harness/loopback ceiling.** At 6.5–8.3k req/s the Rust container uses only
  11–29% CPU; the 94–122 KB list/search/gallery responses reach ~0.7–0.8 GB/s
  over localhost, and the 8-thread stdlib Python load generator is the
  remaining bottleneck. These numbers are near the ceiling of this test
  setup, not a server CPU limit.
- **Response sizes are comparable.** For `limit=50`, the Python list response
  was 93.7 KB and the Rust response 94.7 KB (search: 99.9 KB vs 101.0 KB;
  gallery page: 129.7 KB vs 122.5 KB), so the speedups are not from returning
  smaller payloads.
- **No media files on disk.** Only database and template work is measured, not
  image decoding or thumbnail generation.
- **One host, one dataset.** Run [`run.sh`](run.sh) on your own hardware to get
  numbers for your workload. Raw reports: [`results/`](results/).
