# feno-mcp-sentry

Feno MCP adapter for Sentry and GlitchTip. It uses the common `/api/0` issue,
project, organization, and latest-event APIs. Set:

```sh
export SENTRY_AUTH_TOKEN=...
export SENTRY_ORG=...
export SENTRY_URL=https://sentry.io # optional; for GlitchTip use its origin
cargo run --release
```

The token needs issue read access; mutations additionally require issue write
access. `--tools-json` prints the credential-free tool catalog without creating
an HTTP client. Mutating calls (`update_issue_status`, `post_issue_note`) should
be approval-gated by the host policy. The adapter rejects unsafe path segments,
limits response payloads to 2 MiB, bounds list sizes, and summarizes latest-event
stacktraces to in-app frames while retaining a count of collapsed framework
frames. Pass `include_system_frames: true` only when diagnosing runtime code.

Available tools: `list_issues`, `get_latest_event`,
`list_issue_hashes_or_events`, `update_issue_status`, and `post_issue_note`.
SEP-3415 polling exposes `issue.new` and `issue.regression`, filtered by
project and optionally environment/level. Event cursors are scoped to filters
and authenticated using the configured auth token. New-issue occurrence times
come from the API's `firstSeen` field; regression polling uses Sentry's
`is:regressed` search and the later `lastSeen` event time. Issue-list Link
pagination is followed with an origin check and bounded page/item limits.

Run unit tests with `cargo test`. Integration should use synthetic fixture data;
do not put real credentials in tests.

## Container or native binary

Build locally with rootless Podman (or replace `podman` with `docker`). The first command after the build checks the schema without any credentials.

```sh
podman build -t localhost/feno-mcp-sentry:local .
podman run --rm --network=none localhost/feno-mcp-sentry:local --tools-json
# Export the variables described above before launching the connector.
podman run --rm -i --read-only --cap-drop=ALL --security-opt=no-new-privileges \
  --env SENTRY_AUTH_TOKEN --env SENTRY_ORG \
  localhost/feno-mcp-sentry:local
```

Use `-i` without a TTY: MCP JSON-RPC uses stdin and stdout. The image runs as UID 65532. Pass secrets by environment variable name at runtime, never as build arguments.

For a release with a published image, `feno plugin install sentry --method container` and `feno plugin enable sentry --agent <agent-id> --method container` select the catalog's pinned GHCR image. Use `--method binary` for a native archive. Both modes expose the same tools and require the same host policy. See the [catalog guide](https://github.com/fenocroft/feno-plugins#native-and-container-delivery).
