# Security

Keeping your personal media collection safe and private is important. Blombooru
is designed primarily as a **single-user, self-hosted** application. It includes
authentication and access controls, but it is not hardened for public internet
exposure in the same way as a large multi-tenant service.

Before you expose an instance to the web (for example through a reverse proxy),
review the considerations below.

## Deployment considerations

### Reverse proxy

If Blombooru sits behind a reverse proxy (Nginx, Caddy, Traefik, and so on):

- **Set `X-Forwarded-For` correctly.** Blombooru uses this header for login rate
  limiting. Your proxy should completely overwrite (not append to) this header
  with the real client IP. If this is misconfigured, attackers could spoof their
  IP address to bypass rate limits.
- **Use HTTPS.** The authentication cookie is set with the `Secure` flag only
  when the request scheme is HTTPS (or `COOKIE_SECURE=true`). Without HTTPS the
  cookie is transmitted in plaintext.

### API keys

Blombooru accepts API keys in three ways:

1. `Authorization: Bearer blom_...` header (recommended)
2. HTTP Basic Auth with the API key as the password (Danbooru client compatibility)
3. `?api_key=blom_...` query parameter (Danbooru client compatibility)

> [!IMPORTANT]
> Prefer method 1 or 2. Method 3 exists only for compatibility with third-party
> Danbooru clients. An API key in a URL can appear in server logs, browser
> history, reverse-proxy logs, and `Referer` headers.

> [!NOTE]
> API keys are stored as SHA-256 hashes in the database. Only the key prefix
> (for example `blom_abcd12`) is stored in plaintext so it can be identified in
> the UI. The full key is shown only once, at creation time.

### Authentication modes

The security level of an instance is determined by the `REQUIRE_AUTH` setting:

- **`REQUIRE_AUTH=true`**: All routes require authentication, including the
  Danbooru-compatible API routes. Appropriate for a fully private collection.
- **`REQUIRE_AUTH=false`** (default): The web UI and API are accessible without
  logging in. Administrative actions (uploading, editing, deleting) still
  require admin authentication.

### Admin mode

The `admin_mode` cookie is a **UI safety toggle**, not a security mechanism. It
prevents accidental destructive actions while you are not actively managing the
library. Authentication for admin endpoints is enforced by JWT validation; see
`src/auth.rs` and `src/routes/auth.rs`.

### Logging

Run with `RUST_LOG=info` in normal operation. `RUST_LOG=debug` or `trace` can
expose request details and other sensitive information. Do not enable verbose
logging on a publicly reachable instance.

## Reporting vulnerabilities

Please report vulnerabilities privately through the **Security** tab of this
repository ("Report a vulnerability"). Do not open a public issue for an
unfixed vulnerability.

If you used AI assistance for a report, disclose it and manually verify every
claim and proof of concept. Unverified or machine-generated reports may be
closed without further response.

There is no bug bounty program. Security contributions are appreciated.
