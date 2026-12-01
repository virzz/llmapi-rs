use axum::http::{HeaderMap, HeaderValue, header};

use super::config::Protocol;

pub(crate) fn gemini_http_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .redirect(cross_origin_redirect_policy())
        .build()
}

/// Refuse to follow a redirect to a different origin.
///
/// Every upstream request carries a credential (`Authorization` for OpenAI-style
/// providers, `x-api-key` for Anthropic, `x-goog-api-key` for Gemini), and
/// reqwest only strips `Authorization`-family headers on a cross-host redirect.
/// Following a cross-origin redirect would therefore hand the key to whatever
/// host the redirect names.
pub(crate) fn cross_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt
            .previous()
            .last()
            .is_some_and(|previous| previous.origin() != attempt.url().origin())
        {
            return attempt.error("refusing cross-origin redirect");
        }
        reqwest::redirect::Policy::default().redirect(attempt)
    })
}

/// Query parameters that carry an API key. Shared with `forwarded_query` so a
/// key can never be both consumed for authentication and relayed upstream.
pub(crate) const API_KEY_QUERY_KEYS: [&str; 4] = ["key", "api_key", "api-key", "x-goog-api-key"];

pub fn extract_api_key(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.to_string())
    {
        return Some(token);
    }

    for name in ["x-api-key", "api-key", "x-goog-api-key"] {
        if let Some(value) = headers.get(name).and_then(|v| v.to_str().ok()) {
            return Some(value.to_string());
        }
    }

    query.and_then(extract_query_key)
}

pub fn apply_api_key(
    headers: &mut HeaderMap,
    protocol: Protocol,
    configured: Option<&str>,
    extracted: Option<&str>,
) {
    let Some(key) = configured.or(extracted) else {
        return;
    };

    // A credential that cannot be a header value (it contains control
    // characters) is a configuration error: report it instead of sending an
    // unauthenticated request that the upstream will reject confusingly.
    fn header_value(raw: String, name: &'static str) -> Option<HeaderValue> {
        match HeaderValue::from_str(&raw) {
            Ok(mut value) => {
                value.set_sensitive(true);
                Some(value)
            }
            Err(error) => {
                tracing::warn!(%error, header = name, "ignoring an api key that is not a valid header value");
                None
            }
        }
    }

    match protocol {
        Protocol::Codex => {}
        Protocol::OpenAiChat | Protocol::OpenAiResponses | Protocol::Llmapi => {
            if let Some(value) = header_value(format!("Bearer {key}"), "authorization") {
                headers.insert(header::AUTHORIZATION, value);
            }
        }
        Protocol::Anthropic | Protocol::Gemini => {
            let name = if protocol == Protocol::Gemini {
                "x-goog-api-key"
            } else {
                "x-api-key"
            };
            if let Some(value) = header_value(key.to_owned(), name) {
                headers.insert(name, value);
            }
        }
    }
}

pub fn apply_protocol_headers(headers: &mut HeaderMap, protocol: Protocol, source: &HeaderMap) {
    for name in ["accept", "idempotency-key", "x-client-request-id"] {
        if let Some(value) = source.get(name) {
            headers.insert(name, value.clone());
        }
    }

    match protocol {
        Protocol::Anthropic => {
            for name in ["anthropic-version", "anthropic-beta"] {
                if let Some(value) = source.get(name) {
                    headers.insert(name, value.clone());
                }
            }
            if !headers.contains_key("anthropic-version") {
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
        }
        Protocol::OpenAiChat | Protocol::OpenAiResponses | Protocol::Codex => {
            if let Some(value) = source.get("openai-beta") {
                headers.insert("openai-beta", value.clone());
            }
            if protocol == Protocol::Codex {
                for name in ["session-id", "thread-id"] {
                    if let Some(value) = source.get(name) {
                        headers.insert(name, value.clone());
                    }
                }
            }
        }
        Protocol::Llmapi => {
            for name in [
                "anthropic-version",
                "anthropic-beta",
                "openai-beta",
                "session-id",
                "thread-id",
                "user-agent",
            ] {
                if let Some(value) = source.get(name) {
                    headers.insert(name, value.clone());
                }
            }
        }
        Protocol::Gemini => {}
    }
}

fn extract_query_key(query: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| API_KEY_QUERY_KEYS.contains(&key.as_ref()))
        .map(|(_, value)| value.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_bearer_before_other_keys() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer sk-bearer"),
        );
        headers.insert("x-api-key", HeaderValue::from_static("sk-x"));

        assert_eq!(
            extract_api_key(&headers, None).as_deref(),
            Some("sk-bearer")
        );
    }

    #[test]
    fn extracts_query_key_last() {
        let headers = HeaderMap::new();

        assert_eq!(
            extract_api_key(&headers, Some("alt=sse&key=sk-query")).as_deref(),
            Some("sk-query")
        );
    }

    #[test]
    fn configured_key_overrides_extracted_key() {
        let mut headers = HeaderMap::new();

        apply_api_key(
            &mut headers,
            Protocol::OpenAiChat,
            Some("sk-config"),
            Some("sk-client"),
        );

        assert_eq!(
            headers
                .get(header::AUTHORIZATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "Bearer sk-config"
        );
    }

    #[test]
    fn applies_anthropic_key_and_version_headers() {
        let source = HeaderMap::new();
        let mut headers = HeaderMap::new();

        apply_api_key(&mut headers, Protocol::Anthropic, Some("sk-ant"), None);
        apply_protocol_headers(&mut headers, Protocol::Anthropic, &source);

        assert_eq!(headers["x-api-key"], "sk-ant");
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert!(!headers.contains_key(header::AUTHORIZATION));
    }

    #[test]
    fn forwards_only_safe_common_and_protocol_headers() {
        let mut source = HeaderMap::new();
        source.insert("accept", HeaderValue::from_static("text/event-stream"));
        source.insert("idempotency-key", HeaderValue::from_static("retry-1"));
        source.insert("x-client-request-id", HeaderValue::from_static("request-1"));
        source.insert("openai-beta", HeaderValue::from_static("responses=v1"));
        source.insert("anthropic-beta", HeaderValue::from_static("tools-2025"));
        source.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer client-secret"),
        );
        source.insert("x-api-key", HeaderValue::from_static("client-secret"));
        let mut headers = HeaderMap::new();

        apply_protocol_headers(&mut headers, Protocol::OpenAiResponses, &source);

        assert_eq!(headers["accept"], "text/event-stream");
        assert_eq!(headers["idempotency-key"], "retry-1");
        assert_eq!(headers["x-client-request-id"], "request-1");
        assert_eq!(headers["openai-beta"], "responses=v1");
        assert!(!headers.contains_key("anthropic-beta"));
        assert!(!headers.contains_key(header::AUTHORIZATION));
        assert!(!headers.contains_key("x-api-key"));
    }
}
