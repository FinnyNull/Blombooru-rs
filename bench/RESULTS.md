# Results

Environment: Fedora Linux, 12 vCPUs, 14 GiB RAM, NVMe. Both applications run as
containers against the same PostgreSQL 17 server with identical seeded data
(300 media, 1,200 tags). 8 concurrent keep-alive clients, 4 s warm-up, 20 s
measured per endpoint. Full method: [README.md](README.md).

> Indicative numbers from a single host, not a controlled benchmark suite.
> Latencies are milliseconds; throughput is requests per second.

## Latency

| Endpoint | Python p50 | Python p95 | Python p99 | Rust p50 | Rust p95 | Rust p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `html_gallery` (`/`) | 20.22 | 31.96 | 35.18 | **1.15** | **1.57** | **1.91** |
| `api_media_list` | 63.78 | 71.91 | 86.94 | **1.67** | **2.69** | **3.30** |
| `api_search_filter` | 67.63 | 76.73 | 94.09 | **1.69** | **2.69** | **3.29** |
| `api_media_detail` | 50.11 | 64.77 | 80.86 | **1.42** | **3.28** | **4.47** |
| `api_autocomplete` | 12.95 | 14.92 | 16.39 | **1.42** | **3.29** | **4.49** |

## Throughput

| Endpoint | Python req/s | Rust req/s | Speed-up |
| --- | ---: | ---: | ---: |
| `html_gallery` | 363.2 | 6,688.0 | 18.4× |
| `api_media_list` | 124.7 | 4,521.6 | 36.3× |
| `api_search_filter` | 116.7 | 4,503.8 | 38.6× |
| `api_media_detail` | 155.9 | 4,908.5 | 31.5× |
| `api_autocomplete` | 609.6 | 4,881.9 | 8.0× |

## Resources

| Metric | Python | Rust |
| --- | ---: | ---: |
| Idle memory (RSS) | 143 MB | **30 MB** |
| Memory under load | 155–157 MB | **44–46 MB** |
| Peak CPU during a run (one core = 100%) | 44.6% | 68.5% |
| CPU per request (`api_search_filter`) | ~2.7 ms | **~0.15 ms** |

The Rust process burns more absolute CPU because it serves roughly 38× the
requests; per request it uses about 18× less CPU.

## Artifact size

| Artifact | Original (Python) | Rust |
| --- | ---: | ---: |
| Container image | 5.36 GB | **649 MB** |
| Runtime dependencies | 4.8 GB (`site-packages`) | **21 MB** (single binary) |
| Source tree | 7.9 MB | **5.2 MB** |
| Files in source tree | 397 | 296 |

## Without the Redis cache

The Python app was also measured with Redis disabled (non-default). The Rust
build has an in-process cache that is always on, so this table isolates the
Python side only: it shows the cost of the uncached, single-worker query path.

| Endpoint | req/s | p50 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: |
| `html_gallery` | 445.4 | 17.54 | 20.71 | 22.24 |
| `api_media_list` | 11.5 | 695.56 | 827.19 | 909.51 |
| `api_search_filter` | 10.2 | 774.87 | 932.62 | 960.73 |
| `api_media_detail` | 85.6 | 91.01 | 121.02 | 127.26 |
| `api_autocomplete` | 107.3 | 73.87 | 95.34 | 118.49 |

## Notes and caveats

- **Different concurrency models.** The original runs one `uvicorn` worker
  (its default); the Rust port runs one multi-threaded Axum process. Running
  uvicorn with more workers would raise Python throughput, but it is not the
  default deployment and each worker needs its own memory.
- **Caching is part of both designs.** The Python app caches JSON responses in
  Redis; the Rust port caches in process. The benchmark repeats the same URLs,
  so steady-state numbers are cache hits. That is representative of a gallery
  being browsed, but it does flatter both applications.
- **Response sizes differ.** For `limit=50` the Python response was 92 KB and
  the Rust response 63 KB, so the Rust server does less serialization work per
  request.
- **No media files on disk.** Only database and template work is measured, not
  image decoding or thumbnail generation.
- **One host, one dataset.** Run [`run.sh`](run.sh) on your own hardware to get
  numbers for your workload. Raw reports: [`results/`](results/).
