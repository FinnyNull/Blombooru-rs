# Importing from classic Blombooru (Python) into Blombooru-rs

This guide is for users switching from the original Python
[Blombooru](https://github.com/mrblomblo/blombooru) to Blombooru-rs. It covers
both supported migration paths, what is preserved, and how to bring over
settings, themes, custom backgrounds, booru credentials and AI tags without
rescanning or re-tagging your library.

There are two ways to migrate:

| | Full backup ZIP (UI) | Database migration script |
| --- | --- | --- |
| Best for | Small libraries / a quick restore | Large libraries (thousands of images/videos) |
| Effort | No command line | Run one shell script |
| Restores UI settings, themes, background, booru configs | Yes | Booru configs yes; old `settings.json`/themes/background need the full backup import or manual copy (see below) |
| Size limits | 64 MB HTTP body limit and the archive is held in memory | No HTTP limit; files are hashed from disk |

> **Back up first.** Keep a copy of the old Python `pgdata/` volume (or a fresh
> `pg_dump`), the old `media/` directory and the old `data/` directory until you
> have verified the Rust instance.

---

## Option 1 — Full backup ZIP from the browser (easiest)

Use this for a small library or when you want everything restored through the
UI, including UI settings, custom themes, the custom background and external
booru credentials.

1. In the classic Python Blombooru instance open **Admin → System → Backup &
   Restore** and click **Export Full Backup**. Keep the resulting
   `blombooru_full_backup-*.zip`.
2. Install and start Blombooru-rs (see the main README or
   `INSTALL_LINUX_PODMAN.md`). Open it in the browser.
3. On the **first-run onboarding page**:
   - Fill in the application name, admin username, admin password and the
     one-time setup token printed in the startup logs (or stored in
     `data/setup_token`).
   - Expand **Import Backup**, select the classic full backup ZIP, and click
     **Import Backup**. Blombooru-rs creates the admin account and restores the
     backup in one step.
   - If you have already completed onboarding, log in and use **Admin → System →
     Import Full Backup** instead.
4. Log in with the admin account you just created and verify the library.

The Rust importer accepts both classic Blombooru full backups and Blombooru-rs
full backups: media files, SHA-256 hashes (converted from classic MD5), paths,
ratings, sources, descriptions, dates, shares, tags, aliases, implied tags,
parent/child links, albums and hierarchy, tag implications, booru
configurations, custom themes, the uploaded custom background and settings are
restored. Re-importing the same backup skips existing media/albums/implications.

> The HTTP import endpoint has a 64 MB request-body limit and buffers the ZIP in
> memory. If your backup is larger (typical for large libraries or videos) use
> Option 2 instead.

### Other classic exports you can import individually

- **Tags CSV:** classic **Admin → Backup → Export tags** produces
  `blombooru_tags-*.csv`; import it in Blombooru-rs under **Admin → Content →
  Tags → Import CSV** (or `POST /api/admin/import-tags-csv`). Categories and
  aliases are restored; post counts are recalculated from your local media.
- **Custom theme:** classic **Admin → System → Custom Themes → Export** produces
  a `.blombooru-theme` ZIP bundle. Import it in Blombooru-rs under **Admin →
  System → Custom Themes → Import**. Blombooru-rs exports the same ZIP bundle
  format (`theme.css` + `theme.json`).
- **Media backup ZIP:** classic **Admin → Backup → Export media** contains only
  the original files under `media/` (no tags or database metadata). If you only
  need the files, extract the contents of its `media/` directory into the Rust
  `media/original/` directory, then use **Admin → Content → Scan Media** to
  discover them. Use Option 1 or Option 2 to keep tags, albums and other
  metadata.

---

## Option 2 — Direct database migration (recommended for large libraries)

`migrate-from-python.sh` copies the classic PostgreSQL rows into the Rust schema
in one transaction, converts classic 32-character MD5 media hashes to SHA-256
by hashing your original files, and normalizes stored paths. It leaves the old
`blombooru_*` tables untouched for rollback.

### What you need

- Blombooru-rs installed from a package that includes `migrate-from-python.sh`,
  or a source checkout (the script is in `deploy/migrate-from-python.sh`).
- Your old classic Blombooru `media/` directory (with `original/`,
  `thumbnails/` and `transcoded/`). This is already the layout Blombooru-rs
  expects. Point the Rust deployment's `MEDIA_DIR` at it (or copy its contents
  into `/srv/blombooru/media`).
- The old classic `blombooru_*` tables in the **same PostgreSQL database** the
  Rust app uses. Either:
  - **Reuse old data:** stop the old stack and point the new PostgreSQL service
    at a copy of the old `pgdata/` volume (never run two PostgreSQL servers on
    the same data directory at once), or
  - **Restore a dump:** create the Rust database and restore an old
    `pg_dump`/`pg_restore` into it.
- The classic database should be at the upstream Python 2.1.0 schema. If it is
  older, start the Python app once against it so its own column migrations run
  before stopping it.

### Steps

1. **Back up** the old database and `media/` directory.
2. **Prepare the Rust database.** Start the Blombooru-rs stack once so its
   own migrations create the unprefixed Rust tables alongside the legacy
   `blombooru_*` tables. The onboarding page will appear; do not complete
   onboarding yet. Then stop only the web app, keeping PostgreSQL running:

   ```bash
   # Rootless Podman + Quadlet package at /srv/blombooru/app
   systemctl --user stop blombooru.service

   # Docker Compose from the repo directory
   docker compose stop web
   ```

3. **Run a dry run first.** From `/srv/blombooru/app` (package) use:

   ```bash
   sh migrate-from-python.sh --dry-run --media-dir /srv/blombooru/media
   ```

   From a source checkout use `sh deploy/migrate-from-python.sh ...` instead.
   `--media-dir` is required for normal classic databases because their media
   rows use 32-character MD5 hashes; the script needs the original files to
   compute the SHA-256 hashes Blombooru-rs uses. It also verifies that every
   original exists. `--dry-run` prints row and file counts without changing
   anything.

4. **Run the real migration:**

   ```bash
   sh migrate-from-python.sh --media-dir /srv/blombooru/media
   ```

   The script refuses to write into non-empty Rust tables and wraps the copy
   in one transaction, so a failed run leaves the target untouched.

5. **Start the Rust web app and log in:**

   ```bash
   systemctl --user start blombooru.service   # or: docker compose start web
   ```

   Use the old classic admin username and password. Legacy PBKDF2-SHA256
   password hashes are upgraded to Argon2 automatically after the first
   successful login. Existing thumbnails/transcoded files are reused when
   present; run **Generate Missing Thumbnails** from the admin maintenance
   panel for any that are missing.

### Connection options for the script

The script selects the first match:

| Setting | When to use |
| --- | --- |
| *(auto)* | Podman container named `blombooru-postgres` (Quadlet/default) or a Docker Compose `db` container |
| `PG_CONTAINER=NAME` | Run `psql` inside a named Podman/Docker container; add `CONTAINER_RUNTIME=docker` or `podman` to force the runtime |
| `DATABASE_URL=postgres://...` | PostgreSQL is external/hosted and `psql` is installed on the host |

Example for Docker Compose where the container name is not auto-detected:

```bash
PG_CONTAINER=blombooru-db-1 CONTAINER_RUNTIME=docker \
  sh migrate-from-python.sh --media-dir /path/to/classic/media
```

If the target database is on another server use `-h HOST -p PORT` style
details in `DATABASE_URL`, for example:

```bash
DATABASE_URL='postgres://postgres:secret@db.example.lan:5432/blombooru' \
  sh migrate-from-python.sh --media-dir /path/to/classic/media
```

### Bringing over classic UI settings, themes and background after Option 2

The database script migrates the library, users, API keys, tags/AI tags,
aliases, implications, albums, shares and external booru configurations. The
classic Python app's appearance/UI preferences live in its `data/settings.json`
and custom themes/backgrounds live in its `data/` directory, so they are not
part of the PostgreSQL copy:

- **Easiest:** if your classic **full backup ZIP** is under 64 MB, log in to the
  migrated Blombooru-rs instance and use **Admin → System → Import Full Backup**
  with the ZIP exported from classic. Media rows (matched by new SHA-256 hash)
  and existing albums/implications are skipped/updated, while UI settings,
  custom themes, the custom background and booru credentials are restored.
- **Manual:** re-enter preferences in **Admin → Settings**, import classic theme
  `.blombooru-theme` bundles through **Custom Themes → Import**, and re-upload a
  custom background image if needed. AI model weights are not copied; download
  models from the AI tagger panel in Blombooru-rs.

Once you have verified the migrated library, the legacy `blombooru_*` tables can
be dropped or the database recreated; keeping them until then is harmless.

---

## Troubleshooting

- **`no PostgreSQL container or psql client found` / `docker is installed but
  cannot list containers`:** check `docker ps` (or `podman ps -a`) while the
  PostgreSQL container is running. If permission is denied, run as a user in
  the `docker` group or use `sudo`. Then pass the container explicitly:
  `PG_CONTAINER=<name> CONTAINER_RUNTIME=docker sh migrate-from-python.sh ...`.
- **`legacy media row(s) use classic MD5 hashes`:** pass
  `--media-dir /path/to/classic/media` pointing at the directory containing
  `original/`, `thumbnails/` and `transcoded/`.
- **`missing original` / files not found after migration:** the classic
  `media/original/` files must be present under the Rust `MEDIA_DIR/original/`
  (for example `/srv/blombooru/media/original`). The script normalizes old
  `media/original/...` paths to `original/...`; if your files live elsewhere,
  place them there before migrating.
- **`target Blombooru-rs tables already contain rows`:** the script expects a
  fresh Rust database (before onboarding/importing media). Start with an empty
  database or restore the dump into a new one.
- **`Blombooru-rs schema not found`:** start the Rust app once so its SQLx
  migrations run, then stop the web app and re-run the script.
- **Backup import fails with 413 / runs out of memory:** classic full backup
  ZIPs over 64 MB exceed the HTTP import limit; use the database migration
  script for large libraries.
- **Old login does not work:** you must run the script against the database the
  Rust app connects to; after the script, restart the web app and use the
  classic admin password (it is upgraded on first login). If you completed
  onboarding before migrating, the target tables are not empty and the script
  will refuse to run.
