# 9routerx-rs

A fast, lightweight Rust rebuild of the [9routerx](https://github.com/yanstd888/9routerx) LLM gateway
(Go + Svelte, MIT). It mirrors the routing behavior and provider catalog of the Go gateway while
keeping the binary tiny (~3.5 MB, 7–12 MB RSS) and the hot path allocation-light.

- OpenAI-compatible `POST /v1/chat/completions` (stream SSE passthrough + non-stream JSON)
- Anthropic-compatible `POST /v1/messages` (translated to OpenAI upstreams, streaming + non-stream,
  tool use, images) and `POST /v1/messages/count_tokens`
- `POST /v1/embeddings` passthrough, `GET /v1/models` (catalog + combos + aliases), `GET /v1/models/{id}`
- `GET /health`, `/healthz`, `/api/health`, `/api/status`, `/api/providers`, `/api/combos`,
  `/api/breaker`, `/api/stats`
- 425 provider entries and 249 free models (248 from the upstream catalog + Pollinations), including
  the 24 upstream keyless rows (OpenCode, Blackbox, Antigravity) plus Pollinations
- Model routing via `provider/model`, short aliases (`oc/big-pickle`, `bb/gpt-5.5`), combos with
  `fallback`, `round-robin`, `random`, and `hedge` (hedged racing), model aliases, circuit breaker
  with per-provider cooldown, fast failover on 404/402/429/5xx/timeouts
- OpenAI-compatible upstream pool from env (`UPSTREAMS`, `UPSTREAM_N_URL/KEY/MODELS`) for routing to
  the existing 9routerx service, NVIDIA NIM, Ollama/vLLM, or any other compatible endpoint
- Optional per-key rate limiting, body-size cap, and tool-output compaction (`ROUTERX_TOOL_MAX_CHARS`)
- Multi-stage Dockerfile on Alpine with a small runtime image

The Svelte dashboard, SQLite persistence, OAuth/web-cookie provider executors, native Gemini/Bedrock
translation and the full token-saver stack are intentionally out of scope for this build.

## Build and test

```bash
cargo build --release
cargo test
```

The release profile uses fat LTO, a single codegen unit, `panic = "abort"` and stripped symbols.

## Run

```bash
./target/release/9routerx-rs
# listens on http://127.0.0.1:20128 by default
curl http://127.0.0.1:20128/health
```

Send a request through a keyless model with no configuration:

```bash
curl http://127.0.0.1:20128/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"pollinations/openai-fast","messages":[{"role":"user","content":"hello"}]}'
```

OpenCode keyless models work as `oc/big-pickle` (upstream rate limits apply). To require local
gateway keys, set `ROUTERX_API_KEYS=sk-key1,sk-key2`; both `Authorization: Bearer` and `x-api-key`
are accepted.

## Configuration (environment)

| Variable | Default | Purpose |
| --- | --- | --- |
| `ROUTERX_HOST` / `HOST` | `127.0.0.1` | Bind address (use `0.0.0.0` in containers). |
| `ROUTERX_PORT` / `PORT` | `20128` | Listen port. |
| `ROUTERX_API_KEYS` / `API_KEYS` | empty (open) | Comma-separated local gateway keys. |
| `ROUTERX_PROVIDER_KEYS` | none | JSON map `{"openai":"sk-..."}`; or use per-provider `<PROVIDER>_API_KEY` (e.g. `OPENAI_API_KEY`, `NVIDIA_API_KEY`, `OPENROUTER_API_KEY`). |
| `ROUTERX_COMBOS` / `ROUTERX_COMBOS_FILE` | none | JSON combo config; see `combos.example.json`. |
| `ROUTERX_DEFAULT_COMBO` | `default` if defined | Combo used when the requested model is `auto`. |
| `ROUTERX_MODEL_ALIASES` / `MODEL_ALIASES` | none | JSON map or `alias=provider/model,other=combo` list. |
| `UPSTREAMS` / `ROUTERX_UPSTREAMS` | none | JSON array `[{"name":"live","url":"https://.../v1","key":"...","models":["..."]}]`. URL is normalized to `/chat/completions` if needed. |
| `UPSTREAM_N_URL` / `_KEY` / `_MODELS` / `_NAME` | none | Numbered upstream pool entries (`N` = 1..32). |
| `ROUTERX_EXTRA_PROVIDERS` | none | JSON array of custom keyless OpenAI-compatible providers `{id,baseUrl,models,noAuth}`. |
| `ROUTERX_CONNECT_TIMEOUT` | `5` | Upstream TCP/TLS connect timeout (seconds). |
| `ROUTERX_TIMEOUT` | `600` | Non-stream request timeout (seconds). |
| `ROUTERX_BREAKER_THRESHOLD` | `3` | Consecutive failures before a provider circuit opens. |
| `ROUTERX_BREAKER_COOLDOWN` | `30` | Circuit-open cooldown (seconds). |
| `ROUTERX_HEDGE_DELAY_MS` | `300` | Default hedge race delay for `hedge` combos. |
| `ROUTERX_MAX_BODY_BYTES` | `33554432` | Request body limit. |
| `ROUTERX_RATE_LIMIT_RPM` | `0` (off) | Per-gateway-key requests/minute limit. |
| `ROUTERX_TOOL_MAX_CHARS` | `0` (off) | Truncate long `role: tool` message bodies in the middle. |
| `ROUTERX_LOG` | off | Log one line per completion request. |
| `ROUTERX_BACKUP_FILE` | none | Path to a 9routerx backup export JSON to import provider connections, combos, custom models and the local gateway key at startup (secrets stay in memory, never written to disk or logs). |

Provider keys are never logged or printed.

## Routing

- `provider/model` — prefix is a provider id or short alias (`oc/big-pickle`, `pollinations/openai-fast`).
- Unprefixed model ids resolve against the free catalog, then the provider model lists.
- Combo names are resolved from `ROUTERX_COMBOS` / `ROUTERX_COMBOS_FILE`.
  - `fallback`: ordered targets, circuit breaker moves open providers to the back.
  - `round-robin`: rotate the starting target per combo.
  - `random`: random starting target.
  - `hedge`: start the next target after `hedgeDelayMs` (or `ROUTERX_HEDGE_DELAY_MS`) while earlier
    targets are still in flight; first 2xx response wins.
- Model aliases (`MODEL_ALIASES`) map any model name to a provider/model or combo.

Response headers `x-routerx-provider`, `x-routerx-model`, `x-routerx-attempts`, `x-routerx-combo`
and `x-routerx-targets` report what served the request.

## Catalog provenance

`catalog/providers.json`, `aliases.json`, `free_models.json` and `provider_models.json` are generated
from the upstream 9routerx Go checkout with:

```bash
node scripts/extract-catalog.mjs <path-to-9routerx-checkout> catalog
```

Counts: 425 provider entries (424 extracted + Pollinations), 249 free models (248 upstream + 1
Pollinations), 25 keyless free rows (24 upstream + Pollinations), 2,809 model ids exposed by
`/v1/models` including combos/aliases.

Extra keyless provider wired on top of the upstream list:

- **Pollinations** (`pollinations/openai-fast`, alias `poll/openai-fast`) — verified live at
  `https://text.pollinations.ai/openai` with no API key, fast, text-only at the time of writing.

Vision-capable keyless: the public keyless providers available to verify here (OpenCode free,
Pollinations) are rate-limited or text-only from this network. For vision-capable keyless models,
register a local or self-hosted endpoint with `ROUTERX_EXTRA_PROVIDERS` / `UPSTREAMS`, e.g. Ollama
`qwen2.5vl` or vLLM with a Vision model on `http://127.0.0.1:11434/v1/chat/completions`.


## Backup import (9routerx export JSON)

Set `ROUTERX_BACKUP_FILE=/path/to/9routerx-backup.json` and start the router. The importer reads:

- `providerConnections` (active connections) -> per-provider credentials taken from `apiKey` (falling back
  to `accessToken` / `authToken`), used by the existing OpenAI-compatible provider lane.
- `combos[]` -> fallback combos with the exported model order (alias prefixes such as `cl/`, `kc/`, `kgw/`,
  `cbai/`, `nous/`, `nvidia/`, `oc/` resolve to the catalog providers).
- `customModels[]` -> merged into the catalog per `providerAlias`, exposed by `/v1/models` and routable.
- `apiKeys[]` (active) -> local gateway keys used when `ROUTERX_API_KEYS` is not set.

Credentials are only kept in memory; startup logs print counts only
(`connections=8 combos=1 models=415`), never tokens.

With the Steve export (2026-12-21) the router starts with 425 providers, 249 free models, 25 keyless
rows, 1 combo and 3,223 `/v1/models` entries (2,809 built-in + 415 custom + combo).

### Provider connection probe results (live, no secrets printed)

| Provider | Result | Notes |
| --- | --- | --- |
| `nvidia` | **200 OK** | Works with `Authorization: Bearer`. |
| `kilo-gateway` (`kgw`) | **200 OK** | Works with `kilo-auto/free`. |
| `kilocode` (`kc`) | **200 OK** | Works with `kilo-auto/free` and `~recursive/flint-latest:free`. |
| `codebuddy-intl` (`cbai`) | 400 | Credential accepted; non-stream rejected (`11101 Non-stream chat request is currently not supported`), stream rejected with channel verification (`11128 request illegal`) without the official CodeBuddy client envelope. |
| `cline` (`cl`) | 401 | Exported OAuth token no longer valid. |
| `clinepass` | 401 | Exported OAuth token no longer valid. |
| `nous` | 401 | Token rejected (invalid/blocked/out of funds). |
| `freebuff` (`fb`) | 400 | Chat endpoint answers `No runId found in request body`; plain chat-completions unsupported (needs the Go `/api/v1/agent-runs` executor flow). |

The `claude-astra-6.44` combo (16 ordered targets) was exercised end-to-end on this build: the two dead
`cl` targets failed over in milliseconds and `kilocode` answered on attempt 3; streaming TTFT was
1.39 s / total 1.67 s, and the first non-stream call returned 200 after ~72 s of upstream latency.

## Benchmarks

Mock upstream (`scripts/bench.mjs`, Windows, localhost, 400 requests, concurrency 16, release build):

- Binary: **3.51 MB** (`9routerx-rs.exe`, 3,677,696 bytes)
- Startup to `/health`: **~0.1 s warm / 0.4–0.5 s cold**
- RSS: **7.4–8.6 MB idle**, **8.1–10.9 MB loaded** at concurrency 16
- Non-stream, concurrency 16: routed **835 req/s**, p50 17.1 ms, p99 39.1 ms; direct-to-mock
  mean 19.21 ms vs routed mean 18.87 ms (router overhead within localhost noise, < 0.2 ms on
  single-connection runs where mean was 1.29 ms direct vs 1.19 ms routed, ~820 req/s)
- Stream SSE, concurrency 16: **679 req/s**, TTFT p50 **10.3 ms**, zero-copy passthrough

Go 9routerx v1.14.0 (reference, Windows release binary, same machine):

- Binary: **59.0 MB** (Linux 58.3 MB) — ~16x larger
- Startup to `/health`: **723 ms**
- Idle RSS: **32 MB** (after 100 health requests: **32.6 MB**) — ~4x our idle RSS

Live smoke test against Pollinations (keyless): non-stream and streamed SSE returned 200 through the
router, `x-routerx-provider: pollinations`; Anthropic `/v1/messages` returned a translated message.
Pollinations anonymous quota is 1 reply / 45 s per IP, so high-volume live runs hit HTTP 402
`FREE_LIMIT` (`scripts/bench-real.mjs` is included for keyed endpoints).

## Docker

```bash
docker build -t 9routerx-rs .
docker run --rm -p 20128:20128 -e ROUTERX_API_KEYS=sk-local 9routerx-rs
```

In Docker, `ROUTERX_HOST` defaults to `0.0.0.0` via the image environment. The image is Alpine with
the static-ish Rust binary (~10 MB base) and no proxy/dashboard/database.

## Attribution

Catalog data and routing behavior are derived from [yanstd888/9routerx](https://github.com/yanstd888/9routerx)
(MIT). See its `LICENSE` and `THIRD_PARTY_LICENSES` for upstream provenance.

## Web dashboard (login-gated)

The router serves a single self-contained dashboard at `GET /` (also `/ui`), embedded in the binary
(no CDN, no build step). Public API routes under `/v1/*` keep using bearer gateway keys.

- **Password gate:** `POST /api/admin/login` with `ROUTERX_ADMIN_PASSWORD` (default `103258`) sets an
  HttpOnly session cookie; every `/api/admin/*` route requires it. `POST /api/admin/logout` clears it.
- **Models:** the catalog is trimmed to the models referenced by combos plus models you add on provider
  connections (`ROUTERX_MODEL_SCOPE=combos` by default; set `all` to expose the full catalog).
- **API keys:** create named gateway keys with an optional per-key RPM limit, reveal/copy masked keys,
  disable, revoke. Keys are persisted to `<ROUTERX_DATA_DIR>/state.json`; `ROUTERX_API_KEYS` env keys
  are listed read-only.
- **Providers:** add any OpenAI-compatible base URL + API key, fetch its live model list, test the
  connection, enable/disable, edit or delete. Existing env providers are editable. Changes hot-reload
  the routing table without a restart.
- **Combos:** add/remove/reorder targets, pick strategy (fallback, round-robin, random, hedge), save.
- **OAuth:** device-code/auth-code flows for `kilocode`, `codebuddy-intl`, `nous`, `freebuff` and
  `cline`/`clinepass` (PKCE paste-code). Tokens are stored in `state.json` and applied immediately.
- **Backup import:** upload a 9routerx backup JSON (or set `ROUTERX_BACKUP_FILE`) to merge provider
  connections, model locks, custom models, combos and gateway keys into the store.

### Vision routing (`src/vision.rs`)

Every image sent to a text-only model is transparently converted into a vision description before
the request is forwarded, so all text models behave as if they had vision.

- **Detection:** `POST /v1/chat/completions` content parts `image_url` / `input_image` (string or
  `{url}`) and `POST /v1/messages` `image` blocks (base64 or url, converted to OpenAI parts) are
  detected anywhere in `messages`.
- **Known vision-capable targets** (matched against the upstream model id: `-vl`, `vision`, `omni`,
  `gpt-4o/4.1/5`, `claude-3/4`, `gemini`, `llava`, `pixtral`, `internvl`, `llama-4`, `grok-4`, plus
  any `ROUTERX_VISION_CAPABLE_MODELS` substrings) receive the request unchanged
  (`x-routerx-vision: passthrough`).
- **Otherwise** each image is sent to the vision model chain with the conversation text as context
  and a prompt asking for verbatim OCR, layout, UI elements with approximate coordinates, charts and
  code. Each image part is replaced with `{"type":"text","text":"[vision: ...]"}` and the request is
  forwarded to the original (combo) target (`x-routerx-vision: rewritten`). Responses carry
  `x-routerx-vision`, `x-routerx-vision-images`, `x-routerx-vision-model` and, when relevant,
  `x-routerx-vision-cache: hit` and `x-routerx-vision-error`.
- **Direct vision route:** model ids `vision` and `blood-vision` bypass rewriting and route straight
  to the vision model chain (fallback across the configured vision models), for computer-use agents
  such as Blood that post a screenshot and expect text actions. Both appear in `/v1/models`.
- **Fail-open policy:** if every vision model fails, times out, or returns an empty description the
  request is forwarded **unchanged** to the original model and marked
  `x-routerx-vision: failed-open` (per-image partial failures: `partial`). Mixed requests continue to
  serve rather than erroring; the error text is in `x-routerx-vision-error`. Timeouts are governed by
  `ROUTERX_VISION_TIMEOUT_MS`.
- **Cache:** successful descriptions are cached in memory keyed by SHA-256 of the image URL/data for
  24 h (max 256 entries), so repeated screenshots skip the vision call.
- **Observability:** `/health` exposes the vision config (`vision.enabled/models/aliases/...`);
  `/api/stats` reports `vision.{calls,descriptions,failures,cacheHits,rewrites}`.

`ROUTERX_VISION_MODEL` (primary) and `ROUTERX_VISION_FALLBACKS` (comma list) name targets in the
same `provider/model` form used by combos. Live-verified defaults at deploy time:
`nvidia/thinkingmachines/inkling-2-mini` and `nvidia/qwen/qwen4-35b-a3b` (fast multimodal NVIDIA
models, ~2 s), `ovh/Qwen2.5-VL-72B-Instruct` (accurate but rate-limited on the free tier),
`kgw/particle-ai/particle-1:free`, then `kgw/nvidia/nemotron-3.5-super-vl:free` and
`nvidia/nvidia/nemotron-3.5-super-vl-120b-a12b` (these two were answering 503 `content safety
screening` at deploy time and act as late fallbacks). `kgw/openrouter/free` is deliberately not in
the chain: it is a meta-router that may pick a text-only free model.

### Environment

| Variable | Default | Purpose |
| --- | --- | --- |
| `ROUTERX_ADMIN_PASSWORD` | `103258` | Dashboard login password |
| `ROUTERX_DATA_DIR` | `/data` | Where `state.json` (keys, providers, tokens, combos) is persisted |
| `ROUTERX_MODEL_SCOPE` | `combos` | `combos` trims `/v1/models` to combo + custom models; `all` disables trimming |
| `ROUTERX_VISION_ENABLE` | `true` | Master switch for the vision routing layer (`0/false/off` disables) |
| `ROUTERX_VISION_MODEL` | `nvidia/thinkingmachines/inkling-2-mini` | Primary vision model |
| `ROUTERX_VISION_FALLBACKS` | `nvidia/qwen/qwen4-35b-a3b,ovh/Qwen2.5-VL-72B-Instruct,kgw/particle-ai/particle-1:free,kgw/nvidia/nemotron-3.5-super-vl:free,nvidia/nvidia/nemotron-3.5-super-vl-120b-a12b` | Comma list of fallback vision models |
| `ROUTERX_VISION_TIMEOUT_MS` | `30000` | Per-vision-model call timeout |
| `ROUTERX_VISION_CACHE` | `true` | Cache descriptions keyed by image hash |
| `ROUTERX_VISION_CAPABLE_MODELS` | (empty) | Extra model-id substrings treated as vision-capable |
| `ROUTERX_PUBLIC_URL` | derived from request Host | Public base URL used for OAuth redirect/callback links |

### Persistence on Railway

`state.json` lives in `ROUTERX_DATA_DIR`. On Railway a container's filesystem is ephemeral unless a
volume is attached, so changes made in the dashboard survive redeploys only with a volume mounted at
`/data`: Railway → service `9routerx-rs` → Settings → Volumes → **Add Volume**, mount path `/data`
(no extra env var needed, the default `ROUTERX_DATA_DIR` is `/data`). Without a volume the dashboard
warns "in-memory (no writable data dir)" and edits reset on the next deploy.

### OAuth providers (via `src/oauth_ext.rs`)

`/api/admin/oauth/*` exposes 16 flows: kilocode, kilo-gateway, openrouter (PKCE), opencode,
opencode-zen, opencode-go, cline, clinepass, codebuddy-intl, codebuddy-cn, nous, minimax-code,
minimax-code-global, minimax (API key), freebuff, glm (Z.ai GLM). Tokens are stored in
`state.json` and refreshed in the background every 60 s. Cline/clinepass treat the `?code=` value
from app.cline.bot as a base64url token bundle and decode it locally (paste the callback URL).
`POST /api/admin/oauth/fetch-models` pulls the provider's free model list on login.
`minimax` is an API-key connection (no OAuth); `start` returns an explanatory no-op. OpenRouter PKCE
redirects back to `/callback` and the dashboard completes the exchange automatically. CodeBuddy
International calls `www.codebuddy.ai`; override its host with `ROUTERX_CODEBUDDY_INTL_BASE` if a
deployment cannot reach it.

### Target testing

`POST /api/admin/test-model {model, timeoutMs?}` probes one model/target through the router and
returns `{ok, status, latencyMs, provider, upstreamModel, sample | error}`. The Combos tab's
**Test models** button runs it over every target and offers "Move working to front".

Verified working models from the MANA-9 probe are embedded in `catalog/recommended_models.json` and
exposed alongside combo targets in `/v1/models`.
