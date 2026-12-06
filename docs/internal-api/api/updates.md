## Updates

> [!NOTE]
> Last updated: `December 6, 2026`

**Base path:** `/api/system`

All endpoints require an authenticated admin session.

### Check for updates

```
GET /api/system/update/check
```

Returns an `UpdateStatus` object. The Rust port currently reports the running
version as the latest version and does not query the GitHub Releases API.

| Field | Description |
|---|---|
| `current_version` | Running version string |
| `latest_version` | Latest known version (same as `current_version` in this port) |
| `update_available` | Always `false` in this port |
| `releases` | Empty array |
| `commits` | Empty array |
| `config_files_changed` | Always `false` |
| `changed_config_files` | Empty array |
| `asset_urls` | Empty object |
| `deployment_type` | `"docker_local"` |
| `notices` | Empty array |

### Perform update

```
POST /api/system/update/perform
Content-Type: application/json

{ "target": {} }
```

Automatic in-app updates are not supported. The endpoint returns
`success: false` with an explanatory message. Update a local deployment by
pulling the new source and rebuilding (`cargo build --release`), or by pulling
a new container image and recreating the container.

**Response:**

```json
{
  "log": "Automatic updates are not supported for locally built images.",
  "message": "Automatic updates are not supported for locally built images.",
  "success": false
}
```
