# LLMApi

English | [简体中文](README.md) | [Changelog](CHANGELOG.md)

`llmapi` is a standalone Rust CLI and HTTP proxy that converts between OpenAI Chat
Completions, OpenAI Responses, and Anthropic Messages APIs. It also supports
provider round-robin and failover, model allowlists, and relaying requests to
another llmapi server.

## Quick start

Run `cargo install --path . --locked` from the repository directory, then
create `llmapi.toml`.

```toml
server = "127.0.0.1:8080"
apikey = "${LLMAPI_API_KEY}"
default = "openai"

[providers.openai]
type = "responses"
baseurl = "https://api.openai.com/v1"
apikey = "${OPENAI_API_KEY}"
```

Set `OPENAI_API_KEY` to your upstream API key and `LLMAPI_API_KEY` to the key
clients use to access this server. Start the server, then check the active
configuration from a second terminal.

```bash
llmapi --config llmapi.toml server
```

```bash
curl -H "Authorization: Bearer $LLMAPI_API_KEY" http://127.0.0.1:8080/providers
```

Use `http://127.0.0.1:8080/v1` as the client base URL for the default provider,
or `http://127.0.0.1:8080/openai/v1` to select `openai` explicitly. See the
[TOML example](examples/config.toml) and [YAML example](examples/config.yaml).

## Commands

```bash
llmapi version # also --version or -v; version comes from CARGO_PKG_VERSION
llmapi list # aliases: ls, l
llmapi usage [--name <provider>] [--date <YYYY-MM-DD> | --date-range <START> <END>]
llmapi check [provider | --all | -a] [--model <model>] [--timeout <seconds>]
llmapi models [provider | --all | -a] [--upstream | --up] [--timeout <seconds>] # alias: m
llmapi completion [bash|elvish|fish|powershell|zsh] # alias: comp
llmapi generate-config # print an example configuration to stdout
llmapi add <name> --type <chat|responses|messages|llmapi> --baseurl <url> [--apikey|--apikey-stdin] # alias: a
llmapi add <name> --type lb --members <provider,provider>
llmapi rm <name>
llmapi default <provider>
llmapi server [--server 127.0.0.1:8080] [--default <provider>]
llmapi daemon install [--workdir <path>] [--args server ...]
llmapi daemon start|stop|restart|status|uninstall|remove
```

Use `llmapi check -a` or `llmapi check --all` to check every provider in name order. Each provider gets its own `--timeout`. Checks continue after failures and the command exits with a nonzero status if any provider fails.

`check` probes a provider without starting the server. It uses the provider
named by the argument, or the configured default when omitted. Without
`--model`, it requests `GET /models` and reports the model count; with
`--model`, it sends a minimal completion request instead. The command prints
the provider, status, latency, and a short response summary, then exits with a
non-zero status for transport errors or non-2xx responses. `--timeout` defaults
to 30 seconds and is the total budget for the command. For a load-balancer
provider, `check` tries members in configuration order starting from the first
one, reports the member and attempt count that answered, and uses the same
failure classification as request routing.

`models` (alias `m`) requests `GET /models` directly without starting the server.
Omit the provider name to use the configured default, or pass `--all` or `-a`
to query every provider. By default, the command applies the local `models`
allow-list and includes configured aliases. Use `--upstream` (alias `--up`) to
list all original upstream IDs without local filtering or added aliases. This
affects only the listing and leaves proxy access rules unchanged.

```bash
llmapi models deepseek --upstream
llmapi m deepseek --up
llmapi models --all --upstream
```

Output is grouped by provider with one model per row. The command exits with
a non-zero status on failure. For a load balancer, it uses the first successful
member in configuration order. `--upstream` reads all pages of an Anthropic
catalog. Member attempts and page requests share the provider's `--timeout`
budget, which defaults to 30 seconds.

`completion` writes a shell completion script to stdout. With no shell
argument, it uses the current shell when detected, or Bash otherwise.

`generate-config` writes an example configuration to stdout that can be saved
directly as `llmapi.toml`, covering Chat, Responses, Messages, and load-balancer
providers. It does not read or modify an existing configuration file.

`add --apikey` prompts without echoing the key. For piped input, use
`printf '%s\n' "$API_KEY" | llmapi add <name> --type chat --baseurl <url> --apikey-stdin`.
`add` rejects empty keys and plaintext key arguments. Omit both flags to leave
the upstream key unset. `remove` (alias `rm`) deletes a provider; deleting the
default selects the first remaining provider by name. The last provider can
also be removed, unless an `lb` provider references it. Saved provider keys
remain in the config file as plaintext.

On macOS and Linux, `daemon` uses `daemon-rs` as its backend. The working
directory defaults to the current directory and the argument list defaults to
`server`. Use `--args` to replace the full argument list. `daemon uninstall`
stops the service before removing its definition, and `remove` is its alias.

On macOS, the user LaunchAgent is installed at
`~/Library/LaunchAgents/com.virzz.enyo.llmapi.plist` and logs to
`~/Library/Logs/com.virzz.enyo.llmapi/`. When invoked as root, the command
manages `/Library/LaunchDaemons/com.virzz.enyo.llmapi.plist` and logs to
`/Library/Logs/com.virzz.enyo.llmapi/`. Use `daemon restart` to apply an updated
plist and restart the service.

On Linux, `daemon` manages systemd over D-Bus. The user unit is installed at
`${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/llmapi.service` and starts with
the user's systemd session. When invoked as root, the command manages
`/etc/systemd/system/llmapi.service`, which starts at boot. Use `daemon start`
to start it immediately after installation.

```bash
llmapi daemon install --workdir "$PWD" --args server --config llmapi.toml
llmapi daemon start
llmapi daemon status
journalctl --user -u llmapi.service -f
```

`daemon restart` reloads the unit and restarts the service. Uninstalling also
disables the service. systemd reads an optional `llmapi.env` in the working
directory, which can supply environment variables referenced by the configuration.

Configuration is loaded from `--config <path>` when specified; otherwise from
`./config.{toml,yaml,yml,json}` in that order, then
`~/.config/enyo/llmapi.{yaml,toml,yml,json}` in that order. When none exists,
the fallback path is `~/.config/enyo/llmapi.yaml`.
An explicitly selected file never falls back; `add` can create a new file there.
The `server` command's `--server` and `--default` arguments override the selected
file's listen address and default provider without modifying the file.
Set top-level `apikey` (for example, `apikey: ${LLMAPI_API_KEY}`) to require a
client key on every HTTP route except `/health`. Clients can send `Authorization: Bearer <key>`,
`x-api-key`, `api-key`, or the `key` query parameter. Missing or incorrect keys
return 401. An unset top-level `apikey` keeps the server open; provider `apikey`
values remain separate upstream credentials.
Set top-level `access_log = true` (YAML: `access_log: true`) to write one access
log line per HTTP request to stdout, including the client address, method and
redacted path, response status, and handling latency. Access logs are written
for every request, including rejected ones, and default to off. When the server
reloads the config file, the setting takes effect for new requests.
Cross-origin browser access is enabled by default: responses carry
`Access-Control-Allow-Origin: *` and `Access-Control-Expose-Headers: *`, and an
`OPTIONS` preflight is answered with `204` (echoing the requested method and
headers, `Access-Control-Max-Age: 600`), so a web UI on another origin can call
the proxy directly. Preflights never carry credentials, so the `apikey` check
never rejects one. Set top-level `cors = false` (YAML: `cors: false`) to turn it
off: no CORS headers are added and `OPTIONS` is handled like any other request.
Reloading the config applies the change to new requests.
While running, the server checks the selected file every 500 ms and applies valid
provider/default changes to new requests. Changes to `server` bind a new listener
before closing the old one; if binding fails, the old listener remains and the
server retries. Invalid or missing files keep the last valid config.
Changing the selected config path requires a restart.

## HTTP routes

| Client protocol    | Default provider    | Named provider                 |
| ------------------ | ------------------- | ------------------------------ |
| OpenAI Chat        | `/chat/completions` | `/{provider}/chat/completions` |
| OpenAI Responses   | `/responses`        | `/{provider}/responses`        |
| Anthropic Messages | `/messages`         | `/{provider}/messages`         |
| Anthropic Token Count | `/messages/count_tokens` | `/{provider}/messages/count_tokens` |
| DeepSeek Search    | `/tools/search`     | `/{provider}/tools/search`     |
| DeepSeek Fetch     | `/tools/fetch`      | `/{provider}/tools/fetch`      |

All routes above also accept `/v1`, as in `/v1/responses` and
`/{provider}/v1/responses`.

Use `extensions` to give one provider a different upstream URL for each request
protocol. In TOML, use double brackets for each entry.

```toml
[providers.deepseek]
type = "responses"
baseurl = "https://api.deepseek.com/v1"
apikey = "${DEEPSEEK_API_KEY}"

[[providers.deepseek.extensions]]
type = "messages"
baseurl = "https://api.deepseek.com/anthropic"
```

With `deepseek` selected, Claude's `/v1/messages` goes directly to
`/anthropic/v1/messages`. Token counting uses the same extension. Codex's
`/v1/responses` uses the primary URL. With no matching extension, Chat requests
are converted to Responses on the primary upstream. Model listings, search and
fetch always use the primary URL.

Extensions support `chat`, `responses` and `messages`. They share the provider's
`apikey`, `models` and `alias`. Each protocol can appear only once across the
primary and its extensions, including equivalent short and long names.
Each load balancer member uses its own extensions.

[Claude Messages](https://platform.claude.com/docs/en/api/rust/messages) uses
`POST /v1/messages` for both regular and streaming requests. When converting to
OpenAI, the proxy preserves inline `system` roles, omits Claude cache hints, and
includes cache reads and writes in the OpenAI input token count. Message creation
requires `max_tokens`. A value of `0` requests Claude cache prewarming and
returns `400` on cross-protocol conversion.

`POST /v1/messages/count_tokens` uses a `messages` or `llmapi` upstream. Model
aliases and allowlists apply. The request needs no `max_tokens`. A pool skips
incompatible members. If no provider supports counting, the proxy returns `400`.
Counting does not generate a reply or write to the token usage database.

```bash
curl http://127.0.0.1:8080/anthropic/v1/messages/count_tokens \
  -H "x-api-key: $LLMAPI_API_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"Hello"}]}'
```

Enable [DeepSeek Search and Fetch](https://api-docs.deepseek.com/guides/search/)
independently under each provider's `tools` table. Both default to disabled.
Set a flag to `false` or omit it to disable that endpoint. These settings leave
tool calls in conversations unchanged.

```toml
[providers.deepseek]
type = "chat"
baseurl = "https://api.deepseek.com/v1"
apikey = "${DEEPSEEK_API_KEY}"

[providers.deepseek.tools]
search = true
fetch = true
```

Configure tools on individual load-balancer members. The pool skips members
that disable the requested tool. If the selected provider or every member in
the pool disables it, the proxy returns `400` without contacting an upstream.

`baseurl` also accepts `https://api.deepseek.com`. The proxy forwards
JSON unchanged. The upstream validates parameters and applies defaults. Search
returns a `results` array. For Fetch, the upstream retrieves a single page and
returns its `title` and Markdown `content`. Both endpoints skip model allowlists
and aliases and require no `model`. DeepSeek bills per successful request with
results. The proxy excludes both tools from token usage.

```bash
curl http://127.0.0.1:8080/deepseek/v1/tools/search \
  -H "Authorization: Bearer $LLMAPI_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"query":"DeepSeek site:github.com","count":5,"need_content":true}'

curl http://127.0.0.1:8080/deepseek/v1/tools/fetch \
  -H "Authorization: Bearer $LLMAPI_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"url":"https://api-docs.deepseek.com/"}'
```

When the path in front of the endpoint has more than one segment (provider
names never contain `/`), that prefix is treated as the client's own base path
and selects the default provider. Clients that point their base URL at a deeper
path therefore work unchanged: Codex requests such as
`/backend-api/codex/v1/models` and `/backend-api/codex/v1/responses` route to
the default provider. Only a single-segment prefix has to name a configured
provider; otherwise the proxy still answers `404 provider not found`.

`/responses` also accepts a WebSocket upgrade when the selected provider uses
`openai-responses` or `llmapi`, or has a `responses` extension.

A concrete provider can set `models = ["gpt-5", "gpt-5-mini"]` to allow only
those case-sensitive model IDs. Omit `models` or use an empty list to allow
any model. Direct HTTP requests for disallowed models return `400`.
WebSocket requests that violate the restriction close the connection.
`check --model` also honors the list.

A concrete provider can also define model aliases and override catalog
metadata. The `metadata.<model-id>` table is the only entry point: there are no
provider-wide defaults, so a provider that serves models with different limits
never advertises one blanket value that clients then echo back. A config that still
carries `contextWindow`, `maxTokens`, `input`, or `reasoning` directly on a
provider loads without an error — undefined keys are ignored while loading — but
those values no longer have any effect:

```toml
[providers.deepseek]
type = "chat"
baseurl = "https://api.deepseek.com/v1"
alias = { fast = "deepseek-chat", smart = "deepseek-reasoner" }

[providers.deepseek.metadata.deepseek-chat]
contextWindow = 128000
maxTokens = 8192
input = ["text"]
reasoning = true

[providers.deepseek.metadata.deepseek-reasoner]
contextWindow = 64000       # this model only
maxTokens = 16384
input = ["text", "image"]
```

When a client requests an alias, the proxy replaces the request body's `model`
with the upstream model ID before forwarding. This also applies to WebSocket
requests and load-balanced member requests. The `models` allow-list accepts the
requested name, the resolved upstream model ID, and any alias defined in the
configuration. A configured alias appears as its own model item in
`/models` and in the default `models` listing, even when the allow-list only names the
model it points at, because generation accepts configured aliases either way;
bundled aliases (such as `deepseek-chat`) get no such exemption and disappear
when the allow-list omits them. Inside `metadata.<model-id>`, `contextWindow`,
`maxTokens`, `input`, and `reasoning` override `context_window`,
`max_output_tokens`, `input_modalities`, and `reasoning` in the `/models`
catalog. Models without a card keep the upstream value, and alias entries
(configured or bundled, such as `deepseek-chat`) inherit the card of the model
they point at. Overrides only touch the fields they name, unset fields keep the
upstream value, and fields the upstream omits are filled from the bundled
default metadata.
Configuring any alias or metadata disables the raw catalog passthrough and
`ETag` reuse. Every catalog entry carries a `cost` object (`input`, `output`,
`cacheRead`, `cacheWrite`): values the upstream or the bundled metadata
provides are kept, missing ones become `0`, so a client can read unit prices
without feature-detecting. Because the catalog is always completed, `/models`
usually no longer reuses the upstream `ETag`; it passes the catalog through
unchanged only when the upstream already carries complete `cost` data.

`GET /models` and `GET /v1/models` (also under `/{provider}`, or under a
multi-segment client base path such as `/backend-api/codex/v1`) accept upstream
OpenAI `data` or Codex `models` lists and filter them by the selected
provider's model allowlist. Codex requests (identified by
`client_version` or a Codex User-Agent) receive `models`; other clients receive
OpenAI `data`. Conversions follow the [DeepSeek model-list schema](https://api-docs.deepseek.com/zh-cn/api/list-models): `name`, `context_window`, `max_input_tokens`, `max_output_tokens`, `input_modalities`, `output_modalities`, and `api_capabilities` are preserved, and Codex reasoning levels or `reasoning_effort` are normalized into `effort.supported_levels` and `effort.default_level`. Bundled defaults fill missing fields: `deepseek-flash`, `deepseek-v4-pro`, `tencent/hy4`, and `tencent/hy4-flash` apply to every provider, while `gpt-6.2-astra`, `gpt-6.2-sol`, `gpt-6.1-terra`, and `gpt-6-luna` have separate `openai` and `openai-codex` cards (`openai-chat`/`openai-responses`/`llmapi` use `openai`, `codex` uses `openai-codex`). An `alias` mapping inside a bundled entry exposes alternate IDs with their display names (for example `deepseek-flash-cyber = "Deepseek Flash Cyber"`), inheriting the target model's metadata whenever the upstream serves that target; models without a bundled entry keep the upstream shape; when `context_window` or `max_output_tokens` is still missing, the proxy queries public metadata from `https://openrouter.ai/api/v1/model/{author}/{slug}` using `owned_by` (or the `author/slug` model ID), fills only the gaps, and caches the result per process (24 hours on a hit, 1 hour on a miss).

`GET /providers` returns the active default and all configured providers. Each
configured `apikey` is returned as `***`; unset keys are omitted. The endpoint
does not resolve environment variables or contact upstream providers.

## Health and upstream discovery

Unauthenticated `GET /health` returns only `{"service":"llmapi","instance_id":"<unique ID>"}`. On first startup, `server` generates a UUID and saves it as the top-level `instance_id`. It survives restarts and IP changes. Remove that top-level ID when copying a configuration to an independent instance.

Providers with `type = "llmapi"` are checked at startup and record the upstream `instance_id` on first successful contact. During normal operation, discovery runs only after connection failures, not HTTP error statuses or response-stream failures. Newly added or edited providers are checked on first use.

If a known instance is unreachable or its identity differs, discovery scans the original IPv4 `/24` (`.1`–`.254`), preserving the scheme, port and path. Only a unique matching `instance_id` is accepted; the provider's `baseurl` is then atomically saved and the connection retried. Probes use at most 32 concurrent requests, a 750 ms timeout each, and no API credentials. Duplicate matching IDs or an unreachable provider without a known ID cannot be automatically rebound. Hostnames and IPv6 addresses are not scanned.

```toml
[providers.remote]
type = "llmapi"
baseurl = "http://192.168.1.10:8080/v1"
instance_id = "ID returned by upstream /health" # Optional until first successful contact
```

Automatic updates require a writable configuration file and reserialize it, losing comments and original formatting. Embedded `serve` has no config path and keeps discovery state in memory; embedded `app` only supplies routes, leaving identity and discovery management to the caller.

## Token usage

`usage` shows the active UTC date range and provider filter, groups rows by provider / model, and adds a total row. Tokens use decimal `K / M / B / T` suffixes with up to two decimal places (for example, `12.35K` or `1.2M`); request counts use thousands separators. Cache and reasoning columns are hidden only when entirely unreported; reported zeros remain visible. `-` means unreported. Totals sum reported values only, without deriving missing totals or adding cache/reasoning counts to them again.

Token usage recording is enabled by default. The first write creates `usage.db` beside the configuration file. Set the top-level `usage_db = false` to disable recording. A custom relative database path resolves against the configuration file’s directory.

The server and the reporting CLI use Turso multiprocess WAL on a supported local filesystem. Each usage update commits atomically, and a report reads a consistent snapshot.

The proxy records usage reported by the upstream under the serving provider and model. Cumulative streaming updates share one row. Missing counters remain SQL `NULL`. For OpenAI Chat streams, request usage with `stream_options.include_usage = true`.

Usage snapshots are written asynchronously through a queue of 1024 entries. A full queue or a database write failure logs a warning and drops that snapshot. Pending snapshots can be lost when the process exits.

```toml
usage_db = false
```

Usage is grouped by provider and model. Names match providers exactly. Dates are in UTC and both range endpoints are inclusive.

```sh
llmapi usage
llmapi usage --name deepseek --date 2026-11-24
llmapi usage --date-range 2026-11-01 2026-11-24
```

## llmapi relay

```toml
[providers.relay]
upstream = "llmapi" # Also accepts type = "llmapi".
baseurl = "https://remote.example.com/pool/v1"
apikey = "${REMOTE_LLMAPI_API_KEY}"
```

The relay forwards Chat Completions, Responses, Messages, SSE, and model lists
in the client's protocol. The remote llmapi selects the upstream and performs
protocol conversion. Set `baseurl` to the remote server address for its default
provider, or append a prefix such as `/pool/v1` to select a named provider.
Responses WebSocket upgrades require support from the selected remote provider.
Set `apikey` to the remote llmapi server key. `check --model` uses the remote
Chat Completions endpoint.

## Load-balancer provider

`type = "lb"` groups existing providers and serves requests with equal-weight
round-robin. Each request takes one starting position and then tries members in
configuration order, so `[A, B, C]` receives requests at `A`, `B`, `C`, `A`, ...
and a request starting at `B` tries `B`, `C`, `A`. A member is tried at most
once per request, and failover never advances the shared cursor a second time.

```toml
default = "pool"

[providers.primary]
type = "chat"
baseurl = "https://primary.example.com/v1"
apikey = "${PRIMARY_API_KEY}"

[providers.secondary]
type = "responses"
baseurl = "https://secondary.example.com/v1"
apikey = "${SECONDARY_API_KEY}"

[providers.pool]
type = "lb"
members = ["primary", "secondary"]
```

```bash
llmapi add pool --type lb --members primary,secondary
llmapi default pool
llmapi list
```

`lb` providers do not accept `baseurl`, `apikey`, `extensions`, `tools`, or `models`. Set `members` to a
non-empty, ordered list without duplicates. Members must be existing concrete
providers: unknown names, self references, and nested `lb` providers are
rejected. A provider referenced by an `lb` group cannot be removed until that group is
changed or deleted. Deleting an `lb` group leaves its members intact.

Failover applies only to requests that go through an `lb` group:

| Result                                                                   | Behavior                          |
| ------------------------------------------------------------------------ | --------------------------------- |
| DNS, connection, TLS, send, or response-header transport failure         | try the next member               |
| 30-second response-header timeout                                        | try the next member               |
| Fetch returns `403` (blocked by upstream policy)                          | return the response immediately   |
| Other upstream `401`, `403`, `408`, `429`, `500..=599`                   | try the next member               |
| Missing member credentials                                               | skip the member                   |
| Requested model excluded by the member's allowlist                       | skip the member                   |
| Other upstream statuses (for example `400`, `404`, `422`)                | return the response               |
| Client auth, routing, method, or request conversion errors               | return the error immediately      |
| Parse failures, read failures, or stream breaks after a response is chosen | keep the existing error handling |
| Redirects (`3xx`)                                                        | return the response and its `Location`; never follow |

Every member attempt waits at most 30 seconds for response headers and reuses
the 15-second connect timeout; an established SSE stream is not limited by the
30-second value. Load-balanced requests never follow redirects automatically,
so one member attempt maps to at most one upstream request. `check` applies the
same per-member header cap while keeping `--timeout` as the total budget. Up to `N × 30` seconds may pass before `N` candidates are
exhausted, excluding response-body reading. When every member fails with a
retryable result, the client receives `503 Service Unavailable` in its own
protocol's error shape, naming the `lb` group and a short failure summary.
Member `Retry-After` metadata is never presented as the group's state. The
request body is read once and re-converted from the original client input for
each member, so cross-protocol failover does not reuse another member's
converted body or credentials. `upstream_raw` keeps the selected member's raw
response. Failover does not guarantee exactly-once upstream execution, and
`idempotency-key` is not deduplicated across providers.

`GET /models` (also under `/v1`, `/{provider}`, and multi-segment client base
paths) uses the same round-robin
cursor and returns the selected member's catalog without merging directories.
Only direct providers without a model restriction or model metadata whose
upstream catalog already carries complete `cost` data forward
`If-None-Match` and retain the existing `ETag` behavior. Model aliases are
resolved by the member that actually handles the request, using that member's
configuration.
Session state stored by an upstream (`previous_response_id`, `conversation`)
should be sent to a concrete provider route, because an `lb` group may switch
members between requests. Model names are not mapped.

Each config version keeps its own cursors and publishes them atomically with
the config. A valid config change starts the new cursors at zero and leaves
in-flight requests on the old version; invalid reloads keep the previous
version. Requests to a concrete provider do not consume an `lb` cursor.

`lb` groups do not support WebSocket requests; an upgrade is rejected with HTTP
400 before connecting upstream. There are no background health checks, circuit
breakers, nested groups, weights, sticky sessions, or cross-process cursor
coordination.

See [examples/config.yaml](examples/config.yaml) for the provider configuration format.

## Development

```bash
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets -- -D warnings
```
