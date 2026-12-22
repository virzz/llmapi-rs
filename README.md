# LLMApi

[English](README.en.md) | 简体中文 | [变更日志](CHANGELOG.md)

`llmapi` 是一个独立的 Rust CLI 和 HTTP 代理，用于在 OpenAI Chat Completions、OpenAI Responses 和 Anthropic Messages API 之间转换协议。它也支持 provider 轮询与故障切换、按模型限制请求，以及中继到远端 llmapi。

## 快速开始

在仓库目录运行 `cargo install --path . --locked`，然后创建 `llmapi.toml`。

```toml
server = "127.0.0.1:8080"
apikey = "${LLMAPI_API_KEY}"
default = "openai"

[providers.openai]
type = "responses"
baseurl = "https://api.openai.com/v1"
apikey = "${OPENAI_API_KEY}"
```

设置环境变量 `OPENAI_API_KEY` 作为上游凭据，`LLMAPI_API_KEY` 作为客户端访问本服务的密钥。启动服务后，可从另一个终端检查当前配置。

```bash
llmapi --config llmapi.toml server
```

```bash
curl -H "Authorization: Bearer $LLMAPI_API_KEY" http://127.0.0.1:8080/providers
```

客户端可使用 `http://127.0.0.1:8080/v1` 访问默认 provider，或使用 `http://127.0.0.1:8080/openai/v1` 显式选择 `openai`。完整配置见 [TOML 示例](examples/config.toml) 和 [YAML 示例](examples/config.yaml)。

## 命令

```bash
llmapi version # 也可使用 --version 或 -v；版本来自 CARGO_PKG_VERSION
llmapi list # 别名 ls、l
llmapi usage [--name <provider>] [--date <YYYY-MM-DD> | --date-range <START> <END>]
llmapi check [provider | --all | -a] [--model <model>] [--timeout <seconds>]
llmapi models [provider | --all | -a] [--upstream | --up] [--timeout <seconds>] # 别名 m
llmapi completion [bash|elvish|fish|powershell|zsh] # 别名: comp
llmapi generate-config # 输出示例配置到 stdout
llmapi add <name> --type <chat|responses|messages|llmapi> --baseurl <url> [--apikey|--apikey-stdin] # 别名 a
llmapi add <name> --type lb --members <provider,provider>
llmapi rm <name>
llmapi default <provider>
llmapi server [--server 127.0.0.1:8080] [--default <provider>]
llmapi daemon install [--workdir <path>] [--args server ...]
llmapi daemon start|stop|restart|status|uninstall|remove
```

使用 `llmapi check -a` 或 `llmapi check --all` 按名称顺序检查所有 provider。每个 provider 独立使用 `--timeout`；遇到失败会继续检查，最后以非零状态退出。

`check` 在不启动服务的情况下探测 provider。使用参数指定的 provider；省略参数时使用配置的默认 provider。不带 `--model` 时请求 `GET /models` 并报告模型数量；带 `--model` 时改为发送一个最小补全请求。命令会输出 provider、状态、延迟和简短响应摘要，并在传输错误或非 2xx 响应时以非零状态退出。`--timeout` 默认 30 秒，是本次命令的总时间预算。对负载均衡 provider，`check` 从首成员开始按配置顺序探测，输出最终响应的成员和尝试次数，并使用与请求路由相同的失败分类。

`models`（别名 `m`）直接请求上游 `GET /models`，无需启动服务。省略名称时查询默认 provider，`--all` 或 `-a` 查询所有 provider。默认应用本地 `models` 允许列表，并列出配置的 `alias`。`--upstream`（别名 `--up`）列出上游返回的全部原始模型 ID，跳过本地过滤和别名添加。此选项只影响本次查询，不改变代理的模型访问限制。

```bash
llmapi models deepseek --upstream
llmapi m deepseek --up
llmapi models --all --upstream
```

输出按 provider 分组，每个模型占一行。遇到失败时以非零状态退出。对负载均衡 provider，`models` 按配置顺序取第一个成功成员的目录。`--upstream` 会读取 Anthropic 目录的所有分页。`--timeout` 默认为 30 秒，同一 provider 的成员尝试和分页请求共用这段时间。

`completion` 将 shell 补全脚本写入 stdout。未指定 shell 参数时使用检测到的当前 shell，否则使用 Bash。

`generate-config` 将一份可直接保存为 `llmapi.toml` 的示例配置写入 stdout，包含 Chat、Responses、Messages 和负载均衡 provider。命令不读取或修改现有配置文件。

`add --apikey` 以不回显的方式提示输入密钥。管道输入使用
`printf '%s\n' "$API_KEY" | llmapi add <name> --type chat --baseurl <url> --apikey-stdin`。
`add` 拒绝空密钥和明文密钥参数。省略两个参数时不设置上游密钥。`remove`（别名 `rm`）删除 provider；删除默认 provider 后按名称选择剩余的第一个 provider。最后一个 provider 也可以删除，但被 `lb` 组引用的 provider 必须先从组中移除。保存的 provider 密钥以明文保留在配置文件中。

macOS 和 Linux 的 `daemon` 命令由 `daemon-rs` 提供后端。默认工作目录是当前目录，默认参数是 `server`。`--args` 会替换完整参数列表。`daemon uninstall` 会先停止服务，再移除服务定义，`remove` 是它的别名。

在 macOS 上，普通用户安装的 LaunchAgent 位于 `~/Library/LaunchAgents/com.virzz.enyo.llmapi.plist`，日志写入 `~/Library/Logs/com.virzz.enyo.llmapi/`。以 root 运行时，命令管理 `/Library/LaunchDaemons/com.virzz.enyo.llmapi.plist`，日志写入 `/Library/Logs/com.virzz.enyo.llmapi/`。`daemon restart` 重新加载 plist 并重启服务。

在 Linux 上，`daemon` 通过 D-Bus 管理 systemd。普通用户安装的 unit 位于 `${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/llmapi.service`，随用户的 systemd 会话启动。以 root 运行时，命令管理 `/etc/systemd/system/llmapi.service`，服务随系统启动。安装后用 `daemon start` 立即启动。

```bash
llmapi daemon install --workdir "$PWD" --args server --config llmapi.toml
llmapi daemon start
llmapi daemon status
journalctl --user -u llmapi.service -f
```

`daemon restart` 重新加载 unit 并重启服务。卸载时还会禁用服务。systemd 会读取工作目录中的可选 `llmapi.env`，可用它为配置提供环境变量。

配置按以下顺序加载：指定 `--config <path>` 时使用该文件；否则依次查找
`./config.{toml,yaml,yml,json}`，再依次查找
`~/.config/enyo/llmapi.{yaml,toml,yml,json}`。全部不存在时，回退路径为
`~/.config/enyo/llmapi.yaml`。显式选择的文件不会回退；`add` 可以在该路径创建新文件。`server` 命令的 `--server` 和 `--default` 参数会覆盖所选文件中的监听地址和默认 provider，但不修改文件。
设置顶层 `apikey`（例如 `apikey: ${LLMAPI_API_KEY}`）后，除 `/health` 外的 HTTP 路由都要求客户端密钥。客户端可以通过 `Authorization: Bearer <key>`、`x-api-key`、`api-key` 或 `key` 查询参数发送密钥。缺失或错误的密钥返回 401。未设置顶层 `apikey` 时服务器保持开放；provider 的 `apikey` 仍是独立的上游凭据。
设置顶层 `access_log = true`（YAML：`access_log: true`）后，每个 HTTP 请求都会向 stdout 写入一行访问日志，包含客户端地址、方法、脱敏后的路径、响应状态和处理耗时。所有请求都会记录，包括被拒绝的请求；默认关闭。服务器重新加载配置文件后，该设置对新请求生效。
浏览器跨域访问默认开启：响应带上 `Access-Control-Allow-Origin: *` 和 `Access-Control-Expose-Headers: *`，`OPTIONS` 预检直接以 `204` 回应（回显请求的方法与请求头，`Access-Control-Max-Age: 600`），因此部署在另一个源上的 Web UI 能直接调用代理。预检请求不携带凭据，任何情况下都不会被 `apikey` 校验拦下。设置顶层 `cors = false`（YAML：`cors: false`）可关闭，此时不再返回任何 CORS 头，`OPTIONS` 按普通请求处理；重新加载配置后对新请求生效。
服务运行期间，每 500 ms 检查一次所选配置文件，并将有效的 provider/默认 provider 变更应用到新请求。修改 `server` 时先绑定新监听器，再关闭旧监听器；绑定失败时保留旧监听器并重试。无效或缺失的文件保留最后一次有效配置；修改所选配置路径需要重启。

## HTTP 路由

| 客户端协议         | 默认 provider       | 命名 provider                  |
| ------------------ | ------------------- | ------------------------------ |
| OpenAI Chat        | `/chat/completions` | `/{provider}/chat/completions` |
| OpenAI Responses   | `/responses`        | `/{provider}/responses`        |
| Anthropic Messages | `/messages`         | `/{provider}/messages`         |
| Anthropic Token Count | `/messages/count_tokens` | `/{provider}/messages/count_tokens` |
| DeepSeek Search    | `/tools/search`     | `/{provider}/tools/search`     |
| DeepSeek Fetch     | `/tools/fetch`      | `/{provider}/tools/fetch`      |

以上路由均支持 `/v1`，例如 `/v1/responses` 和 `/{provider}/v1/responses`。

同一个 provider 可以用 `extensions` 为不同请求协议指定独立的上游地址。TOML 中每个扩展使用一组双中括号。

```toml
[providers.deepseek]
type = "responses"
baseurl = "https://api.deepseek.com/v1"
apikey = "${DEEPSEEK_API_KEY}"

[[providers.deepseek.extensions]]
type = "messages"
baseurl = "https://api.deepseek.com/anthropic"
```

选中 `deepseek` 时，Claude 的 `/v1/messages` 请求直达 `/anthropic/v1/messages`，`count_tokens` 也使用该扩展。Codex 的 `/v1/responses` 请求走主地址。Chat 请求没有匹配的扩展，仍由代理转换为主上游的 Responses 协议。模型列表、搜索和抓取始终走主地址。

扩展支持 `chat`、`responses` 和 `messages`，与主上游共用 `apikey`、`models` 和 `alias`。每种协议只能配置一次，短名和完整名称视为同一协议。负载均衡按成员自己的扩展配置分流。

[Claude Messages](https://platform.claude.com/docs/en/api/rust/messages) 的普通请求和流式请求都使用 `POST /v1/messages`。转给 OpenAI 时，代理保留消息中的 `system` 角色，省略 Claude 专属的缓存提示，并将缓存读取和写入计入 OpenAI 的输入 token 数。创建消息需要 `max_tokens`，其中 `0` 表示仅预热 Claude 缓存，跨协议转换时返回 `400`。

`POST /v1/messages/count_tokens` 由 `messages` 或 `llmapi` 上游计数，支持模型别名和允许列表，无需 `max_tokens`。负载均衡会跳过不支持计数的成员。没有兼容上游时返回 `400`。计数请求不会生成回复或写入 token 用量。

```bash
curl http://127.0.0.1:8080/anthropic/v1/messages/count_tokens \
  -H "x-api-key: $LLMAPI_API_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"Hello"}]}'
```

[DeepSeek 网页搜索与抓取](https://api-docs.deepseek.com/zh-cn/guides/search/) 在每个 provider 的 `tools` 下分别开启。两个开关默认关闭，设为 `false` 或省略即可关闭对应接口，不影响对话中的工具调用。

```toml
[providers.deepseek]
type = "chat"
baseurl = "https://api.deepseek.com/v1"
apikey = "${DEEPSEEK_API_KEY}"

[providers.deepseek.tools]
search = true
fetch = true
```

负载均衡组只尝试已开启所请求工具的成员。直连的 provider 未开启该工具，或组内所有成员均未开启该工具时，代理返回 `400`，不会请求上游。

`baseurl` 也可填 `https://api.deepseek.com`。代理原样转发 JSON，由上游校验参数并应用默认值。Search 返回 `results` 列表，Fetch 由上游抓取单个网页并返回 `title` 和 Markdown 正文 `content`。两个接口均无需 `model`，不受模型允许列表或别名影响。DeepSeek 对有结果的成功请求按次计费，代理不计入 token 用量。

```bash
curl http://127.0.0.1:8080/deepseek/v1/tools/search \
  -H "Authorization: Bearer $LLMAPI_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"query":"DeepSeek site:github.com","count":5,"need_content":true}'

curl http://127.0.0.1:8080/deepseek/v1/tools/fetch \
  -H "Authorization: Bearer $LLMAPI_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"url":"https://api-docs.deepseek.com/zh-cn/"}'
```

端点前的路径段多于一个时（provider 名从不包含 `/`），该前缀会被当作客户端自身的基础路径，选择默认 provider。因此 Codex 这类把基础地址指到更深路径的客户端可以直接工作：`/backend-api/codex/v1/models`、`/backend-api/codex/v1/responses` 都路由到默认 provider。只有单段前缀才必须匹配已配置的 provider，否则仍返回 `404 provider not found`。

当选中的 provider 使用 `openai-responses`、`llmapi` 或配置了 `responses` 扩展时，`/responses` 也接受 WebSocket 升级。

普通 provider 可配置 `models = ["gpt-5", "gpt-5-mini"]`，按区分大小写的模型 ID 限制生成请求。省略 `models` 或设置为空列表时不限制模型。直连 HTTP 请求使用未列出的模型时返回 `400`，WebSocket 请求违反限制时关闭连接，`check --model` 也遵守此限制。

普通 provider 还可用 `alias` 定义模型别名，并按模型覆盖模型目录中的元数据。模型元数据只有 `metadata.<model-id>` 一个入口，没有 provider 级默认值：一个 provider 提供多种规格模型时，不会把某个上限套用到它服务的每个模型，也不会让客户端按这个不真实的上限去请求。旧配置里留在 provider 上的 `contextWindow`、`maxTokens`、`input`、`reasoning` 会被忽略（加载配置时未定义的键一律忽略，不报错），只是不再生效：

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
contextWindow = 64000       # 只对这个模型生效
maxTokens = 16384
input = ["text", "image"]
```

客户端请求别名时，代理在转发前把请求体中的 `model` 替换为对应的上游模型 ID；WebSocket 请求和负载均衡成员请求同样适用。`models` 允许列表接受客户端请求名、别名解析后的上游模型 ID，以及配置中显式定义的别名。配置的别名作为独立的模型条目出现在 `/models` 和 `models` 命令的默认输出里，即使允许列表只点名了它指向的模型（因为生成请求始终接受配置别名）；内置别名（如 `deepseek-chat`）不具备这一豁免，未在允许列表中时不会出现。`metadata.<model-id>` 里的 `contextWindow`、`maxTokens`、`input` 和 `reasoning` 分别覆盖 `/models` 目录中的 `context_window`、`max_output_tokens`、`input_modalities` 和 `reasoning`；没有在 `metadata` 中列出的模型保持上游值，别名条目（配置别名或内置别名，如 `deepseek-chat`）继承其指向模型的 `metadata`。所有覆盖都只影响已配置的字段，其余字段仍保留上游值，上游缺失的字段再使用内置默认元数据补齐。配置任一别名或元数据后，目录响应不再直接透传上游原始内容，也不再复用 `ETag`。目录中每个模型条目都带 `cost` 对象（`input`、`output`、`cacheRead`、`cacheWrite` 四个字段），上游或内置元数据提供时保留其值、缺失时补 `0`，供客户端无需判断字段是否存在就能读取单价；因为目录总会被补齐，`/models` 通常不再复用上游 `ETag`，只有上游目录本就带完整 `cost` 时才原样透传。

`GET /models` 和 `GET /v1/models`（也支持 `/{provider}` 前缀，以及 `/backend-api/codex/v1` 这类多段客户端基础路径）接受上游 OpenAI `data` 或 Codex `models` 列表，并按所选 provider 的模型限制过滤。Codex 请求（通过 `client_version` 或 Codex User-Agent 识别）收到 `models`；其他客户端收到 OpenAI `data`。转换结果与 [DeepSeek 模型列表格式](https://api-docs.deepseek.com/zh-cn/api/list-models) 对齐：补齐 `name`、`context_window`、`max_input_tokens`、`max_output_tokens`、`input_modalities`、`output_modalities`、`api_capabilities`，并把 Codex 的推理档位或 `reasoning_effort` 归一化为 `effort.supported_levels` 与 `effort.default_level`。内置默认元数据会补齐上游缺失的字段：`deepseek-flash`、`deepseek-v4-pro`、`tencent/hy4`、`tencent/hy4-flash` 对所有 provider 生效，`gpt-6.2-astra`、`gpt-6.2-sol`、`gpt-6.1-terra`、`gpt-6-luna` 则按 provider 区分（`openai-chat`/`openai-responses`/`llmapi` 使用 `openai` 版本，`codex` 使用 `openai-codex` 版本）；内置模型条目里的 `alias` 映射会以别名 ID 和显示名暴露为额外模型（例如 `deepseek-flash-cyber = "Deepseek Flash Cyber"`），并继承目标模型的元数据，仅当上游已提供目标模型时才会出现；未命中内置表的模型保持上游原样；其中仍缺少 `context_window` 或 `max_output_tokens` 的模型，会按 `owned_by`（或 `author/slug` 形式的模型 ID）向 `https://openrouter.ai/api/v1/model/{author}/{slug}` 查询公开元数据，只补缺、不覆盖上游字段，并按进程缓存（命中 24 小时、未找到 1 小时）。

`GET /providers` 返回当前默认 provider 和所有已配置 provider。每个已配置的 `apikey` 返回为 `***`；未设置的密钥会被省略。该端点不会展开环境变量，也不会联系上游 provider。

## 健康检查与上游地址发现

`GET /health` 无需鉴权，仅返回 `{"service":"llmapi","instance_id":"<唯一标识>"}`。`server` 首次启动时生成 UUID，保存为配置顶层的 `instance_id`；重启和 IP 变化不改变标识。复制配置部署独立实例时，应删除顶层 `instance_id` 以生成新标识。

`type = "llmapi"` 的 provider 在服务启动时检测健康状态，首次成功后把上游的 `instance_id` 写入该 provider。运行中仅在连接失败时重新检测；HTTP 错误状态和已开始的响应不会触发发现或重放生成请求。配置新增或修改的 provider 在首次使用时检测。

已知实例不可达或标识不匹配时，扫描原 IPv4 的 `/24` 网段（`.1`–`.254`），保持协议、端口和路径，仅接受相同 `instance_id` 的唯一实例，然后原子更新配置中的 `baseurl` 并重试连接。扫描最多并发 32 个请求，单个健康请求限时 750 ms，不携带 API 密钥。多个实例报告相同标识时拒绝更新；未知标识且首次连接失败时也不会随意选择其他上游。域名和 IPv6 地址不进行网段扫描。

```toml
[providers.remote]
type = "llmapi"
baseurl = "http://192.168.1.10:8080/v1"
instance_id = "上游 /health 返回的 instance_id" # 可预填；首次连通后自动记录
```

自动写回要求配置文件可写，会重新序列化配置（不保留注释和原排版）。嵌入式 `serve` 没有配置路径，仅在内存中维护发现结果；嵌入式 `app` 只提供路由，需由调用方管理实例标识及发现。

## Token 用量

默认启用本地 Turso 用量记录，首次写入时在配置文件所在目录创建 `usage.db`。要关闭记录，在配置文件顶层设置 `usage_db = false`。也可指定其他数据库路径，相对路径以配置文件所在目录为基准。

服务和查询命令通过 Turso 多进程 WAL 协调同一数据库的访问。每次用量更新原子提交，查询读取一致快照。数据库应放在支持共享 WAL 的本地文件系统上。

代理按实际处理请求的 provider 和模型记录上游报告的用量。流式响应的累计值更新到同一条记录，缺失的计数保留为 SQL `NULL`。OpenAI Chat 流式请求可以设置 `stream_options.include_usage = true` 获取用量。

`usage` 显示当前 UTC 日期范围和 provider 筛选，按 provider / model 分组并追加合计行。Token 使用十进制 `K / M / B / T` 缩写，最多保留两位小数（例如 `12.35K`、`1.2M`）；请求数使用千分位分隔。完全未上报的缓存和推理列隐藏，已上报的零值保留。`-` 表示未上报，合计只汇总已上报数值，不推算缺失的 total，也不把缓存或推理计数再次加到 total。

用量快照通过容量为 1024 的后台队列异步写入。队列满或数据库写入失败时会记录警告并丢弃该快照；进程退出时尚未写入的快照可能丢失。

```toml
usage_db = false
```

按 provider 和模型汇总。名称精确匹配 provider，日期使用 UTC，范围包含起止两天。

```sh
llmapi usage
llmapi usage --name deepseek --date 2026-11-24
llmapi usage --date-range 2026-11-01 2026-11-24
```

## llmapi 中继

```toml
[providers.relay]
upstream = "llmapi" # 也可以写成 type = "llmapi"
baseurl = "https://remote.example.com/pool/v1"
apikey = "${REMOTE_LLMAPI_API_KEY}"
```

中继保留客户端的生成协议，转发 Chat Completions、Responses、Messages、SSE 和模型列表，由远端 llmapi 选择上游并转换协议。`baseurl` 只写远端地址时使用其默认 provider，带 `/pool/v1` 时路由到远端的 `pool`。Responses WebSocket 需要远端选中的 provider 支持升级。`apikey` 填远端 llmapi 的服务端密钥。`check --model` 使用远端的 Chat Completions 入口。

## 负载均衡 provider

`type = "lb"` 将已有 provider 组成等权轮询组。每个请求只领取一次起始位置，然后按配置顺序尝试成员，因此 `[A, B, C]` 的请求起点依次为 `A`、`B`、`C`、`A`……；起点为 `B` 时尝试顺序为 `B → C → A`。同一请求中每个成员最多尝试一次，故障切换不会再次推动共享游标。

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

`lb` provider 不接受 `baseurl`、`apikey`、`extensions`、`tools` 或 `models`。`members` 必须是非空、有序且不重复的成员列表。成员必须是现有普通 provider，未知名称、自引用和嵌套 `lb` 都会被拒绝。被 `lb` 引用的 provider 在组被修改或删除前不能删除。删除 `lb` 本身不会删除成员。

故障切换只作用于通过 `lb` 发起的请求：

| 结果                                                         | 行为                     |
| ------------------------------------------------------------ | ------------------------ |
| DNS、连接、TLS、发送或等待响应头阶段的传输失败               | 尝试下一成员             |
| 30 秒响应头等待超时                                          | 尝试下一成员             |
| Fetch 返回 `403`（上游安全策略拒绝）                          | 直接返回该响应           |
| 其余上游 `401`、`403`、`408`、`429`、`500..=599`             | 尝试下一成员             |
| 成员凭据缺失                                                 | 跳过该成员               |
| 请求的模型不在成员的允许列表中                               | 跳过该成员               |
| 其他上游状态（如 `400`、`404`、`422`）                       | 返回该响应               |
| 本服务鉴权、路由、方法或请求转换错误                         | 立即返回错误             |
| 已选定响应后的解析错误、响应体读取失败或流中断               | 沿用现有响应错误处理     |
| 重定向（`3xx`）                                              | 返回该响应及 `Location`，不自动跟随 |

每次成员尝试最多等待 30 秒响应头，并复用 15 秒连接超时；已建立的 SSE 流不受该 30 秒限制。经 LB 的请求不会自动跟随重定向，因此单次成员尝试最多对应一次上游请求。CLI `check` 对每个成员应用相同的响应头上限，同时保持 `--timeout` 为整条命令的总预算。N 个成员全部耗尽前最多等待约 N × 30 秒，不包含响应体读取时间。所有成员均因可切换结果失败时，客户端收到符合自身协议错误结构的 `503 Service Unavailable`，其中包含 `lb` 名称和简短失败摘要。不会把某个成员的 `Retry-After` 冒充为整组状态。请求体只读取一次，每次尝试都从原始客户端输入重新转换，因此跨协议切换不会复用上一成员转换后的请求体或密钥。`upstream_raw` 返回选定成员的原始响应。故障切换不保证上游恰好执行一次，`idempotency-key` 不会在不同 provider 之间去重。

`GET /models`（也支持 `/v1`、`/{provider}` 以及多段客户端基础路径）与生成请求共享轮询游标，只返回选定成员的目录，不合并多个目录。只有直连、未配置模型限制或模型元数据、且上游目录已带完整 `cost` 的 provider 才会转发 `If-None-Match` 并保留原有的 `ETag` 行为。依赖上游会话状态的请求（`previous_response_id`、`conversation`）应使用具体 provider 路由，因为 `lb` 可能在请求之间切换成员。模型别名由实际处理请求的成员按其自身配置解析。

每个生效配置版本原子发布自己的配置和游标。有效配置变更会从零开始新游标，在途请求继续使用旧版本；无效热加载保留上一版本。访问具体 provider 的请求不消耗 `lb` 游标。

`lb` 组不支持 WebSocket；升级请求会在连接上游前收到 HTTP 400。首版不提供后台健康检查、熔断冷却、嵌套组、权重、会话粘性或跨进程游标协调。

限制与错误行为详见上述表格；provider 配置格式见 [examples/config.yaml](examples/config.yaml)。

## 开发

```bash
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets -- -D warnings
```
