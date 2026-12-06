## Acknowledgements

> [!NOTE]
> Last updated: `December 6, 2026`

**Base path:** `/api/acknowledgements`

### Get acknowledgements

No auth required.

```
GET /api/acknowledgements
```

Reads `ACKNOWLEDGEMENTS.md` from the application root (the parent of
`FRONTEND_DIR`) and returns it as HTML-escaped plain text inside a `<pre>`
element. The file is read per request; there is no structured parsing or
caching.

**Response:**

```json
{
  "html": "<pre class=\"whitespace-pre-wrap\"># Acknowledgements\n...</pre>"
}
```

If the file is missing, the response is:

```json
{ "html": "<p>Acknowledgements are unavailable.</p>" }
```
