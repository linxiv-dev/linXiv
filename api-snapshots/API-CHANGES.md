# API changes

Breaking or visible changes to the public API surfaces (HTTP routes, wire
types, error envelopes, MCP tools, CLI), newest first. Every change that
alters an `api-snapshots/` file, or a surface the snapshot does not capture
(such as a tool's output), gets an entry here in the same change. Each entry
says what changed, why, and what to do instead. `scripts/api_snapshot_diff.sh`
drafts the list; at release time `## Unreleased` becomes `## <version>`.

## Unreleased

### One status rule for request bodies (HTTP)

The dev shim and the headless bin now share one HTTP shell
(`linxiv_server::http`), and every door follows one rule for request bodies:

| Body | Status |
| --- | --- |
| Larger than the door's cap | 413 |
| Bytes that are not JSON | 400 |
| JSON that does not fit the route's body type (missing body, missing field, wrong type, unknown enum value) | 422 |
| Well-typed body with a bad value (blank name, bad hex id, bad base64) | route-specific, usually 400 |

Why: the HTTP doors read the body with `.ok()`, so bad JSON and over-limit
bodies were silently dropped and the route answered a misleading 422
`invalid type: null, expected struct ...`. The router answered shape failures
with 422 but the headless admin routes answered 400.

- **HTTP (dev, headless), bad JSON** (status, detail). Was: body dropped,
  then the route's 422 for a missing body (or success on a route that reads
  no body). Now: 400 `request body is not valid JSON: <serde error>`, on
  every route, before routing. A body of only whitespace counts as bad JSON;
  an empty body is still "no body". Instead: send valid JSON or no body.
- **HTTP (dev, headless), body over 200 MiB** (status, detail). Was: body
  dropped, then 422 for a missing body. Now: 413 `request body exceeds
  209715200 bytes`, on every route. Instead: upload smaller files.
- **HTTP headless `POST /api/admin/relay/members`** (status, detail). Shape
  failures are now 422 with the serde message: missing or non-object body,
  missing or non-string `endpoint_id` (was 400 `endpoint_id must be 64 hex
  chars`), unknown `role` (was 400 `role must be none|read|read-write`),
  non-string `name` (was 400 `name must be a string`), `actors` not an array
  of strings (was 400 `actors must be an array of strings`). The reserved
  `role: "admin"` is now 422 with the old message. Unchanged 400s: an
  `endpoint_id` string that is not 64 hex chars, an invalid actor hex id.
  Instead: treat 422 as "fix the body's shape", 400 as "fix a value".
- **HTTP headless `POST /api/admin/db/import`** (status). A body that is not
  `{file_b64, mode: "merge"|"replace"}` is now 422 (was 400); the detail is
  unchanged. Invalid base64 and a file that is not a linXiv database stay 400.
- **iroh (`linxiv-api/1`): unchanged, already this rule.** An envelope that
  is not an `ApiRequest` is 400, a request over the role's cap is 413, and
  body shape failures come from the router as 422.
- **Tauri IPC: unchanged.** The webview sends parsed JSON, so there is no
  bad-JSON case (a bad `init.body` string throws in `client.ts` before
  `invoke`), and IPC has no body cap. Shape failures are the router's 422.

### Secrets are redacted wherever settings are read

One rule in core (`linxiv_core::config::is_secret_key`): a settings key is a
secret when a non-leading `_`-separated segment is `KEY` or `TOKEN`, or the
last segment is `hash` (case-insensitive). Examples: `GEMINI_API_KEY`,
`ANTHROPIC_API_KEY`, `GENAI_API_KEY_TAG_GEN`, `NCBI_API_KEY`,
`p2p_relay_auth_token`, `web_mcp_token_hash`. Each secret is removed from the
output and a `<KEY>_SET` boolean is appended, true when a non-empty value is
stored. `GEMINI_API_KEY_SET` and `OPENAI_API_KEY_SET` are always present and
are also true when the env var is set.

Why: MCP `get_settings` returned every stored API key and token hash, and
`GET /api/settings` hid only the Gemini and OpenAI keys. Remote MCP (planned)
must never reach secrets.

- **MCP `get_settings`** (output and description). Was: the raw settings
  object. Now: the redacted object. Instead: an agent that needs to know
  whether a key is configured reads `<KEY>_SET`. There is no MCP way to read
  a secret back.
- **HTTP `GET /api/settings`** (output). Was: only `GEMINI_API_KEY` and
  `OPENAI_API_KEY` replaced by `_SET` flags. Now: every secret, so
  `p2p_relay_auth_token` is returned as `p2p_relay_auth_token_SET`. The two
  existing flags keep their shape and position. Instead: read the flag; send
  a new value with `PATCH /api/settings` to replace a secret. The app's relay
  token field now keeps the stored token when left blank and has a Clear
  button.
- **HTTP `PATCH /api/settings`** (behavior). `<KEY>_SET` keys in `updates`
  are now skipped, so echoing a GET body back cannot store flag keys. A
  secret is only overwritten when the body names the secret key itself.
- **MCP `update_setting`, CLI `settings update`** (errors). Writing a
  `<secret>_SET` key is now refused (MCP invalid-params, CLI exit 1 with
  `{"error": ...}`), because the flag is computed, not stored. Instead: set
  the secret key itself.
- **CLI `settings get`: unchanged, still unredacted.** It is a local operator
  tool, and the web clone reads `ANTHROPIC_API_KEY`, `NCBI_API_KEY` and
  `web_mcp_token_hash` through it. Redacting it would break those features
  without protecting anything the settings file does not already expose.
