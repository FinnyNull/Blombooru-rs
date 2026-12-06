# Benchmarks

Compares the Rust port against the original Blombooru Python application on the
same hardware, database and dataset.

> These numbers are indicative, not a rigorous scientific benchmark. They were
> produced on one machine with one dataset; your workload will differ. Re-run
> `run.sh` to reproduce them locally.

## Method

- **Host:** Fedora Linux, 12 vCPUs, 14 GiB RAM, NVMe storage.
- **Database:** one PostgreSQL 17 container (`postgres:17-alpine`) with two
  separate databases, one per application, so each keeps its own schema.
- **Dataset:** identical logical data in both — 300 media rows, 1,200 tags,
  8 tags per media (2,400 links) plus one popular tag on 60 media. Seeded by
  [`seed.py`](seed.py). No media files are present on disk; the benchmark
  measures request handling, not image I/O.
- **Deployment:** both run as containers from their published build files.
  The Python app uses its default single `uvicorn` worker with Redis enabled
  (its default deployment); the Rust app runs one Axum process and uses its
  built-in in-process cache.
- **Authentication:** both requests carry the `admin_token` session cookie
  created during onboarding.
- **Load:** 8 keep-alive worker threads, 4 s warm-up discarded, 20 s measured
  per endpoint, endpoints run sequentially.
- **Latency:** wall-clock per request, reported as p50/p95/p99.
- **CPU / memory:** sampled every 2 s with `podman stats` during the run.

## Endpoints

| Name | Request |
| --- | --- |
| `html_gallery` | `GET /` (server-rendered gallery page) |
| `api_media_list` | `GET /api/media?limit=50&page=1` |
| `api_search_filter` | `GET /api/search?q=tag_0007&limit=50&page=1` |
| `api_media_detail` | `GET /api/media/42` |
| `api_autocomplete` | `GET /api/tags/autocomplete?q=tag_000` |

## Results

See [RESULTS.md](RESULTS.md).

## Reproduce

```bash
# from the repository root, with podman available
bash bench/run.sh
```

The script builds the Rust image, pulls the original image, starts PostgreSQL,
onboards both apps, seeds data and writes one JSON report per app.
