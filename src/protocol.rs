use super::config::{Protocol, ProviderTools, UpstreamConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
    AnthropicCountTokens,
    Models,
    Tool(WebTool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebTool {
    Search,
    Fetch,
}

impl WebTool {
    pub(crate) const fn path(self) -> &'static str {
        match self {
            Self::Search => "/v1/tools/search",
            Self::Fetch => "/v1/tools/fetch",
        }
    }

    pub(crate) fn check_enabled(self, tools: ProviderTools) -> Result<(), &'static str> {
        match self {
            Self::Search if !tools.search => Err("search is disabled for this provider"),
            Self::Fetch if !tools.fetch => Err("fetch is disabled for this provider"),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamFormat {
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// Provider path in front of the endpoint. It names a provider when the
    /// configuration has one; a multi-segment path is an opaque client base
    /// path (for example Codex's `/backend-api/codex`) and resolves to the
    /// default provider.
    pub provider: Option<String>,
    pub input: InputFormat,
}

/// Endpoints llmapi serves, longest first so `/v1/models` wins over `/models`.
/// A path matches when it ends with one of these suffixes, so everything in
/// front of it is an optional provider path.
const ENDPOINTS: [(&str, InputFormat); 14] = [
    ("/v1/chat/completions", InputFormat::OpenAiChat),
    ("/chat/completions", InputFormat::OpenAiChat),
    ("/v1/responses", InputFormat::OpenAiResponses),
    ("/responses", InputFormat::OpenAiResponses),
    ("/v1/messages", InputFormat::AnthropicMessages),
    ("/messages", InputFormat::AnthropicMessages),
    (
        "/v1/messages/count_tokens",
        InputFormat::AnthropicCountTokens,
    ),
    ("/messages/count_tokens", InputFormat::AnthropicCountTokens),
    ("/v1/models", InputFormat::Models),
    ("/models", InputFormat::Models),
    (WebTool::Search.path(), InputFormat::Tool(WebTool::Search)),
    ("/tools/search", InputFormat::Tool(WebTool::Search)),
    (WebTool::Fetch.path(), InputFormat::Tool(WebTool::Fetch)),
    ("/tools/fetch", InputFormat::Tool(WebTool::Fetch)),
];

pub fn detect_route(path: &str) -> Option<Route> {
    // Clients routinely append a trailing slash; treat it as the same route.
    let path = match path.strip_suffix('/') {
        Some(stripped) if !stripped.is_empty() => stripped,
        _ => path,
    };
    let (prefix, input) = ENDPOINTS
        .iter()
        .find_map(|(suffix, input)| path.strip_suffix(suffix).map(|prefix| (prefix, *input)))?;

    // Everything before the endpoint names an optional provider path. Clients
    // may also point their base URL at a deeper path — Codex uses
    // `/backend-api/codex/models` — so any number of leading segments is
    // accepted here; resolution decides whether it names a provider.
    let segments = prefix
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments
        .iter()
        .any(|segment| matches!(*segment, "." | ".."))
    {
        return None;
    }
    let provider = (!segments.is_empty()).then(|| segments.join("/"));
    Some(Route { provider, input })
}

/// Canonical upstream endpoint.
/// Chat is the default for a relay without a client format.
pub fn upstream_for(protocol: Protocol) -> (UpstreamFormat, &'static str) {
    match protocol {
        Protocol::OpenAiChat | Protocol::Llmapi => {
            (UpstreamFormat::OpenAiChat, "/chat/completions")
        }
        Protocol::OpenAiResponses | Protocol::Codex => {
            (UpstreamFormat::OpenAiResponses, "/responses")
        }
        Protocol::Anthropic => (UpstreamFormat::AnthropicMessages, "/messages"),
    }
}

pub(crate) fn endpoint_for_input(
    upstream: &UpstreamConfig,
    input: InputFormat,
) -> (Protocol, &str) {
    let primary = (upstream.protocol, upstream.base_url.as_str());
    let protocol = match input {
        InputFormat::OpenAiChat => Protocol::OpenAiChat,
        InputFormat::OpenAiResponses => Protocol::OpenAiResponses,
        InputFormat::AnthropicMessages | InputFormat::AnthropicCountTokens => Protocol::Anthropic,
        InputFormat::Models | InputFormat::Tool(_) => return primary,
    };
    upstream
        .extensions
        .iter()
        .find(|extension| extension.provider_type.protocol() == Some(protocol))
        .map_or(primary, |extension| (protocol, extension.base_url.as_str()))
}

pub(crate) fn upstream_for_input(
    protocol: Protocol,
    input: InputFormat,
) -> (UpstreamFormat, &'static str) {
    let protocol = match (protocol, input) {
        (Protocol::Llmapi, InputFormat::OpenAiResponses) => Protocol::OpenAiResponses,
        (Protocol::Llmapi, InputFormat::AnthropicMessages) => Protocol::Anthropic,
        _ => protocol,
    };
    upstream_for(protocol)
}

pub fn is_transparent(input: InputFormat, upstream: UpstreamFormat) -> bool {
    matches!(
        (input, upstream),
        (InputFormat::OpenAiChat, UpstreamFormat::OpenAiChat)
            | (
                InputFormat::OpenAiResponses,
                UpstreamFormat::OpenAiResponses
            )
            | (
                InputFormat::AnthropicMessages,
                UpstreamFormat::AnthropicMessages
            )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_default_provider_routes() {
        assert_eq!(
            detect_route("/chat/completions"),
            Some(Route {
                provider: None,
                input: InputFormat::OpenAiChat,
            })
        );
        assert_eq!(
            detect_route("/responses").unwrap().input,
            InputFormat::OpenAiResponses
        );
        assert_eq!(
            detect_route("/messages").unwrap().input,
            InputFormat::AnthropicMessages
        );
    }

    #[test]
    fn detects_named_provider_routes() {
        assert_eq!(
            detect_route("/anthropic/chat/completions"),
            Some(Route {
                provider: Some("anthropic".into()),
                input: InputFormat::OpenAiChat,
            })
        );
        assert_eq!(
            detect_route("/openai/responses")
                .unwrap()
                .provider
                .as_deref(),
            Some("openai")
        );
        assert_eq!(
            detect_route("/deepseek/messages").unwrap().input,
            InputFormat::AnthropicMessages
        );
    }

    #[test]
    fn rejects_unknown_routes() {
        assert_eq!(detect_route("/"), None);
        assert_eq!(detect_route("/unknown"), None);
        assert_eq!(detect_route("/responses/extra"), None);
        assert_eq!(detect_route("/providers"), None);
    }

    #[test]
    fn keeps_multi_segment_prefixes_as_opaque_client_base_paths() {
        for path in [
            "/backend-api/codex/models",
            "/backend-api/codex/v1/models",
            "/api/backend-api/codex/models",
        ] {
            let route = detect_route(path).unwrap();
            assert_eq!(route.input, InputFormat::Models);
            assert!(route.provider.as_deref().unwrap().contains('/'));
        }
        assert_eq!(
            detect_route("/codex/models").unwrap().provider.as_deref(),
            Some("codex")
        );
        assert_eq!(
            detect_route("/backend-api/codex/responses")
                .unwrap()
                .provider
                .as_deref(),
            Some("backend-api/codex")
        );
        assert_eq!(
            detect_route("/backend-api/codex/v1/responses")
                .unwrap()
                .provider
                .as_deref(),
            Some("backend-api/codex")
        );
    }

    #[test]
    fn normalizes_trailing_slashes_and_rejects_dot_providers() {
        assert_eq!(
            detect_route("/anthropic/chat/completions/"),
            Some(Route {
                provider: Some("anthropic".into()),
                input: InputFormat::OpenAiChat,
            })
        );
        assert_eq!(
            detect_route("/messages/").unwrap().input,
            InputFormat::AnthropicMessages
        );
        assert_eq!(detect_route("/../messages"), None);
        assert_eq!(detect_route("/./responses"), None);
        assert_eq!(detect_route("/a/../messages"), None);
        assert_eq!(detect_route("//messages").unwrap().provider, None);
    }

    #[test]
    fn detects_model_routes() {
        for path in ["/models", "/v1/models"] {
            assert_eq!(
                detect_route(path),
                Some(Route {
                    provider: None,
                    input: InputFormat::Models,
                })
            );
        }
        for path in ["/openai/models", "/openai/v1/models"] {
            assert_eq!(
                detect_route(path),
                Some(Route {
                    provider: Some("openai".into()),
                    input: InputFormat::Models,
                })
            );
        }
    }

    #[test]
    fn maps_protocol_to_canonical_upstream_endpoint() {
        assert_eq!(
            upstream_for(Protocol::OpenAiChat),
            (UpstreamFormat::OpenAiChat, "/chat/completions")
        );
        assert_eq!(
            upstream_for(Protocol::OpenAiResponses),
            (UpstreamFormat::OpenAiResponses, "/responses")
        );
        assert_eq!(
            upstream_for(Protocol::Anthropic),
            (UpstreamFormat::AnthropicMessages, "/messages")
        );
    }
}
