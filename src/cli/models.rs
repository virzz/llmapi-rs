use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use axum::http::HeaderMap;
use comfy_table::Table;
use serde_json::Value;

use super::check::{
    ProbeResponse, compact_text, probe_client, probe_secrets, read_probe_body, redact_error_body,
    remaining_budget, send_probe,
};
use super::{Cmd, ModelsArgs};
use crate::config::{Config, Protocol, ProviderConfig, UpstreamConfig};
use crate::lb;
use crate::{codex, proxy};

impl Cmd {
    pub(super) async fn models(&self, args: &ModelsArgs) -> Result<()> {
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
        let timeout = Duration::from_secs(args.timeout);
        let targets: Vec<(&str, &ProviderConfig)> = if args.all {
            config
                .providers
                .iter()
                .map(|(name, provider)| (name.as_str(), provider))
                .collect()
        } else {
            vec![config.provider(args.provider.as_deref())?]
        };

        let mut sections = Vec::new();
        let mut failures = Vec::new();
        for (name, provider) in targets {
            let body =
                match Self::list_models(name, provider, &config, codex_headers.as_ref(), timeout)
                    .await
                {
                    Ok(models) if models.is_empty() => "(no models)".to_string(),
                    Ok(models) => format_models_body(&models),
                    Err(error) => {
                        failures.push(format!("{name}: {error:#}"));
                        "(error)".to_string()
                    }
                };
            sections.push(format!("{name}\n{body}"));
        }
        println!("{}", sections.join("\n\n"));
        if !failures.is_empty() {
            bail!("{}", failures.join("\n"));
        }
        Ok(())
    }

    async fn list_models(
        name: &str,
        provider: &ProviderConfig,
        config: &Config,
        codex_headers: Option<&HeaderMap>,
        timeout: Duration,
    ) -> Result<Vec<String>> {
        match provider {
            ProviderConfig::Upstream(upstream) => {
                let client = probe_client(upstream.protocol)?;
                fetch_models(&client, upstream, codex_headers, timeout).await
            }
            ProviderConfig::Lb(lb) => {
                // One member probe equals one upstream request: no redirects
                // and no implicit protocol-NACK retries.
                let client = reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(15))
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .build()
                    .context("build HTTP client")?;
                let deadline = Instant::now() + timeout;
                let mut failures = Vec::new();
                let mut attempts = 0;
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
                    let header_timeout = remaining.min(lb::ATTEMPT_HEADER_TIMEOUT);
                    let probe = match send_probe(
                        &client,
                        upstream,
                        codex_headers,
                        None,
                        Some(remaining),
                        Some(header_timeout),
                        None,
                    )
                    .await
                    {
                        Ok(probe) => probe,
                        Err(error) => {
                            failures.push(format!("{member}: {error}"));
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
                    let secrets = probe_secrets(upstream, codex_headers);
                    let models = collect_models(
                        &client,
                        upstream,
                        codex_headers,
                        deadline,
                        Some(header_timeout),
                        probe,
                        &secrets,
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "load balancer {name} models request failed on member {member} after {attempts} attempt(s)"
                        )
                    })?;
                    return Ok(models);
                }
                bail!(
                    "load balancer {name} models request failed after {attempts} attempt(s): {}",
                    if failures.is_empty() {
                        "timeout budget exhausted".to_string()
                    } else {
                        failures.join("; ")
                    }
                );
            }
        }
    }
}

/// Fetch the upstream model catalog for a single provider and return the model
/// IDs it exposes, honoring the provider's configured allow-list.
async fn fetch_models(
    client: &reqwest::Client,
    upstream: &UpstreamConfig,
    codex_headers: Option<&HeaderMap>,
    timeout: Duration,
) -> Result<Vec<String>> {
    let deadline = Instant::now() + timeout;
    let probe = send_probe(
        client,
        upstream,
        codex_headers,
        None,
        Some(timeout),
        None,
        None,
    )
    .await?;
    let secrets = probe_secrets(upstream, codex_headers);
    collect_models(
        client,
        upstream,
        codex_headers,
        deadline,
        None,
        probe,
        &secrets,
    )
    .await
}

/// Safety cap on Gemini catalog pagination, guarding against an upstream that
/// keeps returning a `nextPageToken`.
const GEMINI_MAX_PAGES: usize = 100;

/// Read the catalog starting from `first`, following Gemini `nextPageToken`
/// pages until the catalog is exhausted, the deadline is hit, or the page cap
/// is reached. Applies the provider's configured allow-list.
async fn collect_models(
    client: &reqwest::Client,
    upstream: &UpstreamConfig,
    codex_headers: Option<&HeaderMap>,
    deadline: Instant,
    header_timeout: Option<Duration>,
    first: ProbeResponse,
    secrets: &[String],
) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    let mut response = first.response;
    let mut pages = 0;
    for _ in 0..GEMINI_MAX_PAGES {
        let (page, next) = read_models_page(response, upstream, secrets).await?;
        pages += 1;
        ids.extend(page);
        let Some(token) = next.filter(|_| upstream.protocol == Protocol::Gemini) else {
            pages = 0;
            break;
        };
        let remaining = remaining_budget(deadline)?;
        let page_header_timeout = header_timeout.map(|limit| remaining.min(limit));
        let query = gemini_page_query(&token);
        let probe = send_probe(
            client,
            upstream,
            codex_headers,
            None,
            Some(remaining),
            page_header_timeout,
            Some(&query),
        )
        .await?;
        response = probe.response;
    }
    if pages >= GEMINI_MAX_PAGES {
        tracing::warn!(
            pages,
            "stopped reading the Gemini catalog at the pagination cap; the list may be incomplete"
        );
    }
    if !upstream.models.is_empty() {
        ids.retain(|id| upstream.models.iter().any(|allowed| allowed == id));
    }
    Ok(ids)
}

fn gemini_page_query(token: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("pageToken", token);
    serializer.finish()
}

/// Read one model catalog page, returning its model IDs plus the Gemini
/// `nextPageToken` (if any) for the caller to follow.
async fn read_models_page(
    response: reqwest::Response,
    upstream: &UpstreamConfig,
    secrets: &[String],
) -> Result<(Vec<String>, Option<String>)> {
    let status = response.status();
    if !status.is_success() {
        let detail = match proxy::read_upstream_body(response, proxy::MAX_ERROR_BODY_BYTES).await {
            Ok(body) => compact_text(&redact_error_body(&body, secrets)),
            Err(err) => format!("response body unavailable: {err}"),
        };
        bail!("upstream status {status}: {detail}");
    }
    let body = read_probe_body(response).await?;
    let mut value: Value = serde_json::from_slice(&body).context("parse models response")?;
    let next = value
        .get("nextPageToken")
        .and_then(Value::as_str)
        .map(str::to_string);
    if upstream.protocol == Protocol::Gemini {
        value = crate::models::from_gemini_catalog(value).map_err(|err| anyhow!(err))?;
    }
    Ok((model_ids(&value), next))
}

fn format_models_body(models: &[String]) -> String {
    let mut table = Table::new();
    table.set_header(["MODEL"]);
    for model in models {
        table.add_row([model.as_str()]);
    }
    table.to_string()
}

fn model_ids(value: &Value) -> Vec<String> {
    let entries = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array));
    let Some(entries) = entries else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            entry
                .get("id")
                .or_else(|| entry.get("slug"))
                .and_then(Value::as_str)
                .map(|id| id.strip_prefix("models/").unwrap_or(id).to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests;
