use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use axum::http::{HeaderMap, Method, header};
use comfy_table::Table;
use serde_json::{Value, json};

use super::{CheckArgs, Cmd};
use crate::config::{Config, Protocol, ProviderConfig, UpstreamConfig};
use crate::lb;
use crate::{auth, codex, models, proxy, redact};

impl Cmd {
    pub(super) async fn check(&self, args: &CheckArgs) -> Result<()> {
        self.check_with_header_timeout(args, lb::ATTEMPT_HEADER_TIMEOUT)
            .await
    }

    async fn check_with_header_timeout(
        &self,
        args: &CheckArgs,
        lb_header_timeout: Duration,
    ) -> Result<()> {
        let config = self.load_config()?;
        let codex_headers = if config.injects.codex {
            codex::auth_path().and_then(|path| codex::read_auth(&path).ok().flatten())
        } else {
            None
        };
        let config = config.with_codex(codex_headers.is_some());
        if config.providers.is_empty() {
            bail!("no providers configured");
        }
        let check = |(name, provider)| {
            Self::check_one_provider(
                name,
                provider,
                &config,
                codex_headers.as_ref(),
                args,
                lb_header_timeout,
            )
        };
        if !args.all {
            return check(config.provider(args.provider.as_deref())?).await;
        }

        let mut failures = Vec::new();
        for (name, provider) in &config.providers {
            if let Err(error) = check((name.as_str(), provider)).await {
                failures.push(format!("{name}: {error:#}"));
            }
        }
        if !failures.is_empty() {
            bail!("{}", failures.join("\n"));
        }
        Ok(())
    }

    async fn check_one_provider(
        name: &str,
        provider: &ProviderConfig,
        config: &Config,
        codex_headers: Option<&HeaderMap>,
        args: &CheckArgs,
        lb_header_timeout: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(args.timeout);
        let probe = if args.model.is_some() {
            "model"
        } else {
            "models"
        };
        match provider {
            ProviderConfig::Upstream(upstream) => {
                let client = probe_client(upstream.protocol)?;
                let timeout = remaining_budget(deadline)?;
                let outcome = probe_provider(
                    &client,
                    upstream,
                    codex_headers,
                    args.model.as_deref(),
                    Some(timeout),
                )
                .await
                .with_context(|| format!("check provider {name}"))?;
                print!(
                    "{}",
                    format_check_report(name, upstream.protocol.as_str(), probe, &outcome)
                );
                if !outcome.status.is_success() {
                    bail!("provider {name} check failed: {}", outcome.status);
                }
            }
            ProviderConfig::Lb(lb) => {
                // One member probe equals one upstream request: no redirects
                // and no implicit protocol-NACK retries.
                let lb_client = reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(15))
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .build()
                    .context("build HTTP client")?;
                let started = Instant::now();
                let mut attempts = 0;
                let mut failures = Vec::new();
                let mut final_outcome = None;
                for member in &lb.members {
                    attempts += 1;
                    let Some(upstream) = config
                        .providers
                        .get(member)
                        .and_then(ProviderConfig::as_upstream)
                    else {
                        failures.push(format!("{member}: provider is not configured"));
                        continue;
                    };
                    if upstream.protocol == Protocol::Codex && codex_headers.is_none() {
                        failures.push(format!("{member}: Codex credentials are unavailable"));
                        continue;
                    }
                    let Ok(remaining) = remaining_budget(deadline) else {
                        failures.push(format!("{member}: timeout budget exhausted"));
                        break;
                    };
                    let header_timeout = remaining.min(lb_header_timeout);
                    let probe = match send_probe(
                        &lb_client,
                        upstream,
                        codex_headers,
                        args.model.as_deref(),
                        Some(remaining),
                        Some(header_timeout),
                        None,
                    )
                    .await
                    {
                        Ok(probe) => probe,
                        Err(err) => {
                            failures.push(format!("{member}: {err}"));
                            continue;
                        }
                    };
                    // Switch on the status code immediately; never wait for a
                    // failing member's error body before trying the next one.
                    if lb::is_retryable_status(probe.response.status()) {
                        failures.push(format!(
                            "{member}: upstream status {}",
                            probe.response.status()
                        ));
                        continue;
                    }
                    // Once headers are accepted, body/stream failures are final
                    // and must not be replayed against another member.
                    let secrets = probe_secrets(upstream, codex_headers);
                    let outcome = finish_probe(
                        probe,
                        upstream.protocol,
                        args.model.as_deref(),
                        upstream.protocol == Protocol::Codex,
                        &secrets,
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "load balancer {name} check failed on member {member} after {attempts} attempt(s)"
                        )
                    })?;
                    final_outcome = Some((member.clone(), outcome));
                    break;
                }
                let Some((member, mut outcome)) = final_outcome else {
                    bail!(
                        "load balancer {name} check failed after {attempts} attempt(s): {}",
                        if failures.is_empty() {
                            "timeout budget exhausted".to_string()
                        } else {
                            failures.join("; ")
                        }
                    );
                };
                outcome.latency = started.elapsed();
                outcome.detail = format!(
                    "member {} after {} attempt(s): {}",
                    member, attempts, outcome.detail
                );
                print!("{}", format_check_report(name, "lb", probe, &outcome));
                if !outcome.status.is_success() {
                    bail!(
                        "load balancer {name} check failed: member {member} returned {}",
                        outcome.status
                    );
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct CheckOutcome {
    status: reqwest::StatusCode,
    latency: Duration,
    detail: String,
}

pub(super) struct ProbeResponse {
    pub(super) response: reqwest::Response,
    pub(super) latency: Duration,
}

pub(super) async fn send_probe(
    client: &reqwest::Client,
    upstream: &UpstreamConfig,
    codex_headers: Option<&HeaderMap>,
    model: Option<&str>,
    timeout: Option<Duration>,
    header_timeout: Option<Duration>,
    query: Option<&str>,
) -> Result<ProbeResponse> {
    if let Some(model) = model {
        anyhow::ensure!(
            upstream.allows_model(model),
            "model is not allowed by this provider"
        );
    }
    let api_key = upstream.api_key()?;
    let mut headers = HeaderMap::new();
    auth::apply_api_key(&mut headers, upstream.protocol, api_key.as_deref(), None);
    auth::apply_protocol_headers(&mut headers, upstream.protocol, &HeaderMap::new());

    let codex = upstream.protocol == Protocol::Codex;
    let (method, path, body) = match (upstream.protocol, model) {
        (_, None) => (Method::GET, "/models", None),
        (Protocol::OpenAiChat | Protocol::Llmapi, Some(model)) => (
            Method::POST,
            "/chat/completions",
            Some(json!({
                "model": model,
                "messages": [{"role": "user", "content": "ping"}],
                "stream": false
            })),
        ),
        (Protocol::OpenAiResponses, Some(model)) => (
            Method::POST,
            "/responses",
            Some(json!({
                "model": model,
                "input": "ping",
                "stream": false
            })),
        ),
        (Protocol::Anthropic, Some(model)) => (
            Method::POST,
            "/messages",
            Some(json!({
                "model": model,
                "max_tokens": 16,
                "messages": [{"role": "user", "content": "ping"}]
            })),
        ),
        (Protocol::Gemini, Some(_)) => (
            Method::POST,
            "/models",
            Some(json!({
                "contents": [{"role": "user", "parts": [{"text": "ping"}]}],
                "generationConfig": {"maxOutputTokens": 16}
            })),
        ),
        (Protocol::Codex, Some(model)) => {
            let mut body = json!({"model": model, "input": "ping"});
            codex::prepare_request(&mut body)?;
            (Method::POST, "/responses", Some(body))
        }
    };
    if codex {
        let auth = codex_headers.context("Codex credentials are unavailable")?;
        codex::apply_headers(&mut headers, auth, model.is_some());
    }
    let body = body
        .map(|body| serde_json::to_vec(&body))
        .transpose()
        .context("serialize probe request")?;
    let mut url = match (upstream.protocol, model) {
        (Protocol::Gemini, Some(model)) => {
            proxy::gemini_generate_url(&upstream.base_url, model, false, None)?
        }
        _ => proxy::upstream_url(&upstream.base_url, path, query),
    };
    if codex && model.is_none() {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str("client_version=");
        url.push_str(codex::CLIENT_VERSION);
    }

    let request = client
        .request(method, &url)
        .headers(headers)
        .header(header::CONTENT_TYPE, "application/json");
    let request = match body {
        Some(body) => request.body(body),
        None => request,
    };
    let request = match timeout {
        Some(timeout) => request.timeout(timeout),
        None => request,
    };
    let started = Instant::now();
    let send = request.send();
    let response = match header_timeout {
        Some(limit) => match tokio::time::timeout(limit, send).await {
            Ok(result) => result,
            Err(_) => bail!(
                "request upstream {}: response header timeout after {}ms",
                redact::url(&url),
                limit.as_millis()
            ),
        },
        None => send.await,
    };
    let response = response.map_err(|err| {
        anyhow!(
            "request upstream {}: {}",
            redact::url(&url),
            redact::transport_error(err)
        )
    })?;
    Ok(ProbeResponse {
        response,
        latency: started.elapsed(),
    })
}

/// Read the probe result after the response headers have been accepted.
///
/// Errors here happen after a member has been chosen, so callers must not fail
/// over to another member for them.
async fn finish_probe(
    probe: ProbeResponse,
    protocol: Protocol,
    model: Option<&str>,
    codex: bool,
    secrets: &[String],
) -> Result<CheckOutcome> {
    let ProbeResponse {
        mut response,
        latency,
    } = probe;
    let status = response.status();
    if !status.is_success() {
        // Do not require a well-formed body for an error report, but never
        // buffer an unbounded response. Redact before summarizing so a secret
        // crossing the summary boundary cannot survive as a truncated prefix.
        let detail = match proxy::read_upstream_body(response, proxy::MAX_ERROR_BODY_BYTES).await {
            Ok(body) => compact_text(&redact_error_body(&body, secrets)),
            Err(err) => format!("response body unavailable: {err}"),
        };
        return Ok(CheckOutcome {
            status,
            latency,
            detail,
        });
    }

    let detail = match (model, codex) {
        (None, _) => {
            let body = read_probe_body(response).await?;
            serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|value| {
                    if protocol == Protocol::Gemini {
                        models::from_gemini_catalog(value).ok()
                    } else {
                        Some(value)
                    }
                })
                .and_then(|value| model_count(&value))
                .map(|count| format!("{count} models"))
                .unwrap_or_else(|| "reachable".into())
        }
        (Some(_), true) => match response
            .chunk()
            .await
            .map_err(|err| anyhow!("read upstream stream: {}", redact::transport_error(err)))?
        {
            Some(chunk) => format!("stream received ({} bytes)", chunk.len()),
            None => "empty stream".into(),
        },
        (Some(_), false) => {
            let body = read_probe_body(response).await?;
            response_text(protocol, &body)
                .map(|text| {
                    format!(
                        "reply: {}",
                        truncate(&collapse(&redact_known_secrets(&text, secrets)), 80)
                    )
                })
                .unwrap_or_else(|| "reachable".into())
        }
    };
    Ok(CheckOutcome {
        status,
        latency,
        detail,
    })
}

/// Read a probe response body with the same upper bound as proxied responses.
pub(super) async fn read_probe_body(response: reqwest::Response) -> Result<bytes::Bytes> {
    proxy::read_upstream_body(response, proxy::MAX_JSON_BODY_BYTES)
        .await
        .map_err(|err| anyhow!("read upstream response: {err}"))
}

fn codex_bearer_token(headers: Option<&HeaderMap>) -> Option<String> {
    headers?
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::to_string)
}

/// Credentials that may appear in request diagnostics for this provider.
pub(super) fn probe_secrets(
    upstream: &UpstreamConfig,
    codex_headers: Option<&HeaderMap>,
) -> Vec<String> {
    let mut secrets = Vec::new();
    if let Ok(Some(key)) = upstream.api_key() {
        secrets.push(key);
    }
    if upstream.protocol == Protocol::Codex {
        secrets.extend(codex_bearer_token(codex_headers));
    }
    secrets.extend(redact::url_secrets(&upstream.base_url));
    // The HTTP client turns URL userinfo into an `Authorization: Basic` value;
    // scrub both the full header value and its reversible payload.
    if let Some(token) = url_basic_token(&upstream.base_url) {
        if let Some(payload) = token.strip_prefix("Basic ") {
            secrets.push(payload.to_string());
        }
        secrets.push(token);
    }

    let mut seen = std::collections::BTreeSet::new();
    secrets.retain(|secret| !secret.is_empty() && seen.insert(secret.clone()));
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets
}

/// The header value `reqwest` generates from URL userinfo.
fn url_basic_token(url: &str) -> Option<String> {
    let (username, password) = redact::url_basic_auth(url)?;
    let payload = format!("{username}:{}", password.unwrap_or_default());
    Some(format!("Basic {}", base64_encode(payload.as_bytes())))
}

fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        output.push(ALPHABET[(first >> 2) as usize] as char);
        output.push(ALPHABET[(((first & 0b11) << 4) | (second >> 4)) as usize] as char);
        output.push(if chunk.len() > 1 {
            ALPHABET[(((second & 0b1111) << 2) | (third >> 6)) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            ALPHABET[(third & 0b111111) as usize] as char
        } else {
            '='
        });
    }
    output
}

/// Replace every known credential before any summarizing/truncation step.
fn redact_known_secrets(text: &str, secrets: &[String]) -> String {
    let mut redacted = text.to_string();
    for secret in secrets {
        redacted = redacted.replace(secret.as_str(), "***");
    }
    redacted
}

/// Redact an error body before summarizing it.
///
/// JSON bodies are decoded first so escaped forms of a secret (quotes,
/// backslashes, unicode escapes) match the decoded values collected by
/// `probe_secrets`; other bodies are redacted as plain text.
pub(super) fn redact_error_body(body: &[u8], secrets: &[String]) -> String {
    match serde_json::from_slice::<Value>(body) {
        Ok(value) => {
            serde_json::to_string(&redact_json_strings(value, secrets)).unwrap_or_default()
        }
        Err(_) => redact_known_secrets(&String::from_utf8_lossy(body), secrets),
    }
}

fn redact_json_strings(value: Value, secrets: &[String]) -> Value {
    match value {
        Value::String(text) => Value::String(redact_known_secrets(&text, secrets)),
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| redact_json_strings(value, secrets))
                .collect(),
        ),
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, redact_json_strings(value, secrets)))
                .collect(),
        ),
        other => other,
    }
}

pub(super) fn probe_client(protocol: Protocol) -> Result<reqwest::Client> {
    let client = if protocol == Protocol::Gemini {
        auth::gemini_http_client()
    } else {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .build()
    };
    client.context("build HTTP client")
}

async fn probe_provider(
    client: &reqwest::Client,
    upstream: &UpstreamConfig,
    codex_headers: Option<&HeaderMap>,
    model: Option<&str>,
    timeout: Option<Duration>,
) -> Result<CheckOutcome> {
    let probe = send_probe(client, upstream, codex_headers, model, timeout, None, None).await?;
    let codex = upstream.protocol == Protocol::Codex;
    let secrets = probe_secrets(upstream, codex_headers);
    finish_probe(probe, upstream.protocol, model, codex, &secrets).await
}

fn model_count(value: &Value) -> Option<usize> {
    value
        .get("data")
        .or_else(|| value.get("models"))?
        .as_array()
        .map(Vec::len)
}

fn response_text(protocol: Protocol, body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let text =
        match protocol {
            Protocol::OpenAiChat | Protocol::Llmapi => {
                json_text(&value["choices"][0]["message"]["content"])
            }
            Protocol::OpenAiResponses => value
                .get("output_text")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .or_else(|| {
                    value.get("output")?.as_array()?.iter().find_map(|item| {
                        item.get("content")?.as_array()?.iter().find_map(json_text)
                    })
                }),
            Protocol::Anthropic => value.get("content")?.as_array()?.iter().find_map(json_text),
            Protocol::Gemini => value["candidates"][0]["content"]["parts"]
                .as_array()?
                .iter()
                .filter(|part| part["thought"] != true)
                .find_map(|part| part["text"].as_str().map(str::to_owned)),
            Protocol::Codex => None,
        }?;
    Some(text)
}

fn json_text(value: &Value) -> Option<String> {
    value.as_str().map(ToString::to_string).or_else(|| {
        value
            .as_array()?
            .iter()
            .find_map(|part| part.get("text")?.as_str().map(ToString::to_string))
    })
}

pub(super) fn compact_text(text: &str) -> String {
    let text = collapse(text);
    if text.is_empty() {
        "empty response".into()
    } else {
        truncate(&text, 240)
    }
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut output: String = text.chars().take(limit).collect();
    output.push_str("...");
    output
}

fn format_check_report(
    name: &str,
    provider_type: &str,
    probe: &str,
    outcome: &CheckOutcome,
) -> String {
    let status = outcome.status.to_string();
    let latency = format!("{} ms", outcome.latency.as_millis());
    let mut table = Table::new();
    table.set_header(["PROVIDER", "TYPE", "PROBE", "STATUS", "LATENCY", "DETAIL"]);
    table.add_row([
        name,
        provider_type,
        probe,
        &status,
        &latency,
        &outcome.detail,
    ]);
    format!("{table}\n")
}

pub(super) fn remaining_budget(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    anyhow::ensure!(!remaining.is_zero(), "timeout budget exhausted");
    Ok(remaining)
}

#[cfg(test)]
mod tests;
