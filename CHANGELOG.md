# 变更日志

版本日期取自对应 Git 标签指向的提交。

## [未发布]

- 新增 `llmapi models <provider> --upstream`（别名 `--up`），列出上游返回的全部模型 ID，跳过本地允许列表和别名添加。可与 `--all` 组合查询所有 provider。

- 新增浏览器跨域支持（顶层 `cors`,默认开启）：所有响应带上 `Access-Control-Allow-Origin: *` 与 `Access-Control-Expose-Headers: *`，`OPTIONS` 预检在鉴权之前直接返回 `204`（回显请求方法与请求头，`Access-Control-Max-Age: 600`），因此另一个源上的 Web UI 可以直接调用代理，包括 `Authorization` 等自定义请求头；预检不携带凭据，不会被 `apikey` 拦下。`cors = false` 关闭后不再返回 CORS 头，`OPTIONS` 按普通请求处理；配置重载后对新请求生效。

- 模型目录元数据新增按模型生效的 `metadata.<model-id>` 表（`contextWindow`、`maxTokens`、`input`、`reasoning`）：一个 provider 提供不同规格模型时可分别描述，配置别名与内置别名继承其指向模型的 `metadata`。当配置与上游目录已提供完整的上下文窗口和输出 token 上限时，该模型不再触发 OpenRouter 元数据查询。

- 取消 provider 级 `contextWindow`、`maxTokens`、`input`、`reasoning`：模型目录元数据改为只按模型声明（`metadata.<model-id>`），`/models` 不再把统一上限套用到 provider 服务的每个模型上（真上限更低的模型会让客户端按超限的 `max_output_tokens` 请求，被上游以 `400 InvalidParameter` 拒绝）。配置里继续写这四个 provider 字段不会报错,而是被忽略(加载配置时未定义的键一律忽略),因此旧配置仍可加载,只是这些值不再生效。

- `/models` 目录中每个模型条目新增 `cost` 对象（`input`、`output`、`cacheRead`、`cacheWrite`）：上游或内置元数据提供的值保留，缺失字段补 `0`；两种客户端形状与别名条目同样带上该字段。因为目录总会被补齐，`/models` 一般不再复用上游 `ETag`。

- `/models` 与 `llmapi models` 始终把配置的别名作为单独的模型条目列出：即使 `models` 允许列表只点名了别名指向的模型，别名也不再被过滤掉（生成请求本来就会放行配置别名）；内置别名不具备该豁免。

- 修复 `/{...}/models?client_version=...` 这类多段前缀请求无法被识别的问题：端点前的路径段多于一个时（provider 名不含 `/`）按客户端基础路径处理并路由到默认 provider，因此 Codex 的 `/backend-api/codex/v1/models`、`/backend-api/codex/v1/responses` 现在可用；单段前缀仍必须是已配置 provider，否则继续返回 `404 provider not found`。

- 新增 `llmapi models [provider | --all | -a]`（别名 `m`），在不启动服务的情况下列出 provider 当前暴露的模型 ID，应用配置的 `models` 允许列表，并按 provider 分组输出。`--timeout` 为每个 provider 的预算；LB provider 在成员间依序故障切换并共用同一预算。
- `set default <provider>` 改为顶层 `default <provider>`。
- 新增 `generate-config` 命令，将包含 Chat、Responses、Messages 和负载均衡 provider 的示例配置输出到 stdout。
- 普通 provider 新增 `alias` 模型别名，以及 `contextWindow`、`maxTokens`、`input`、`reasoning` 模型目录元数据覆盖。别名在转发前替换为上游模型 ID，`models` 命令同时列出别名；配置覆盖后 `/models` 不再直接透传上游原始目录。
- 修复 `/models` 元数据与 OpenRouter 补全的若干问题：仅配置元数据时目录不再回退为上游原始内容；补齐允许列表过滤、超时预算和固定大小缓存；转换后的目录不再复用上游 `Cache-Control`；允许列表接受别名及其解析后的模型；上游目录中的单条非法条目会被跳过而不是使整个目录失败。另修复配置中未设置的 `${VAR}` 导致加载失败、CLI 探测客户端跨源重定向、LB 全部成员拒绝模型时错误返回 503、WebSocket 无类型控制帧误判、LB 用量归因、服务发现并发写回旧地址、配置文件原子写入与 `generate-config` 默认格式不一致等问题。
- `/models` 转换结果与 DeepSeek 模型列表格式对齐：补齐 `name`、`output_modalities`、`api_capabilities` 等字段，并将推理档位归一化为 `effort.supported_levels` / `effort.default_level`。内置默认元数据覆盖 `deepseek-flash`、`deepseek-v4-pro`、`tencent/hy4`、`tencent/hy4-flash` 以及按 provider 区分的 `gpt-6.2-astra`、`gpt-6.2-sol`、`gpt-6.1-terra`、`gpt-6-luna`（`openai` 与 `openai-codex` 两套），用于补齐上游缺失字段（含 `max_input_tokens`）；内置 `alias` 映射会以别名和显示名暴露额外模型条目，并继承目标模型元数据；未内置的模型在缺少上下文/输出长度时通过 OpenRouter 模型接口查询并缓存元数据；其他模型保持上游原样。

## [v0.1.7]（2026-11-20）

- Codex Responses 请求保留缓存选项和显式会话头。
- 更新 DeepSeek 模型目录的最低客户端版本，从各模型条目加载指令模板。
- `llmapi daemon` 使用 `daemon-rs` 管理 macOS launchd 和 Linux systemd 服务。Linux 通过 D-Bus 管理服务。普通用户管理用户服务，root 管理系统服务。
- 项目切换至 Rust 2024 edition，并升级依赖。

## [v0.1.6]（2026-11-20）

### 新增

- 支持 `upstream = "llmapi"` 或 `type = "llmapi"`，将 Chat Completions、Responses、Messages、SSE 和模型列表中继到远端 llmapi。Responses WebSocket 由支持升级的远端 provider 处理。
- 新增负载均衡 provider（`type = "lb"`），在成员间等权轮询，并在单次请求内对可重试错误进行故障切换。`check` 支持探测负载均衡组。
- 上游 provider 可通过 `models` 设置模型允许列表。省略或留空时允许任意模型，配置后也会过滤该 provider 的模型目录。
- 给 `list` 添加 `ls`、`l` 别名，给 `add` 添加 `a` 别名。

### Rust API 兼容性

- `ProviderConfig` 拆分为 `Upstream(UpstreamConfig)` 和 `Lb(LbConfig)`。原先通过结构体字段构造 `ProviderConfig` 的代码可改用 `ProviderConfig::upstream(...)`。
- 直接构造 `UpstreamConfig` 时需填写 `models` 字段。使用穷尽匹配的调用方需处理 `Provider::Lb`、`Provider::Llmapi` 和 `Protocol::Llmapi`。

## [v0.1.5]（2026-10-31）

- 新增 `llmapi check [provider]`，可查询模型数量或通过 `--model` 发送最小生成请求。`--timeout` 控制总时间预算。
- 移除 `status` 和 `select`。使用 `list` 查看默认 provider，使用 `set default <provider>` 更改默认项。
- 新增可选 HTTP 访问日志（`access_log`），包含客户端地址、方法、脱敏路径、状态码和耗时。
- 新增中文 README，并保留英文版。

## [v0.1.4]（2026-10-28）

- 支持 Codex 格式的模型目录。
- 补齐 DeepSeek 模型的默认指令模板。

## [v0.1.3]（2026-09-24）

- 支持向 OpenAI Responses 上游转发 WebSocket。
- 新增 `status` 和 `select`，用于查看和切换默认 provider。

## [v0.1.2]（2026-09-24）

- 新增 shell 补全命令 `completion` 和别名 `comp`。
- 支持删除 provider，并通过交互提示或标准输入录入上游 API 密钥。

## [v0.1.1]（2026-09-24）

- 新增服务端 API 密钥鉴权。
- 发布流程可触发 Homebrew 公式更新。

## [v0.1.0]（2026-09-23）

- 首次发布独立 Rust CLI 和 HTTP 代理，支持在 OpenAI Chat Completions、Responses 和 Anthropic Messages 之间进行协议转换。
- 支持发现和加载 TOML、YAML、YML、JSON 配置，并热加载 provider 配置、默认 provider 和监听地址。
- 按客户端协议返回模型目录，内置 DeepSeek 模型默认元数据。`GET /providers` 提供脱敏后的 provider 配置。
- 支持通过 CLI 查看和管理 provider，并通过 macOS LaunchAgent 管理服务。

[未发布]: https://github.com/virzz/llmapi-rs/compare/v0.1.7...main
[v0.1.7]: https://github.com/virzz/llmapi-rs/compare/v0.1.6...v0.1.7
[v0.1.6]: https://github.com/virzz/llmapi-rs/compare/v0.1.5...v0.1.6
[v0.1.5]: https://github.com/virzz/llmapi-rs/compare/v0.1.4...v0.1.5
[v0.1.4]: https://github.com/virzz/llmapi-rs/compare/v0.1.3...v0.1.4
[v0.1.3]: https://github.com/virzz/llmapi-rs/compare/v0.1.2...v0.1.3
[v0.1.2]: https://github.com/virzz/llmapi-rs/compare/v0.1.1...v0.1.2
[v0.1.1]: https://github.com/virzz/llmapi-rs/compare/v0.1.0...v0.1.1
[v0.1.0]: https://github.com/virzz/llmapi-rs/tree/v0.1.0
