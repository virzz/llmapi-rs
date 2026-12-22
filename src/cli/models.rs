use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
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
            let body = match Self::list_models(
                name,
                provider,
                &config,
                codex_headers.as_ref(),
                args,
            )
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
        args: &ModelsArgs,
    ) -> Result<Vec<String>> {
        match provider {
            ProviderConfig::Upstream(upstream) => {
                let client = probe_client()?;
                fetch_models(&client, upstream, codex_headers, args).await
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
                let deadline = Instant::now() + Duration::from_secs(args.timeout);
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
                    let models = collect_models(
                        &client, upstream, codex_headers, probe, deadline, Some(header_timeout), args.upstream,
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

/// Fetch a single provider's model catalog.
async fn fetch_models(
    client: &reqwest::Client,
    upstream: &UpstreamConfig,
    codex_headers: Option<&HeaderMap>,
    args: &ModelsArgs,
) -> Result<Vec<String>> {
    let timeout = Duration::from_secs(args.timeout);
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
    collect_models(
        client,
        upstream,
        codex_headers,
        probe,
        deadline,
        None,
        args.upstream,
    )
    .await
}

async fn collect_models(
    client: &reqwest::Client,
    upstream: &UpstreamConfig,
    codex_headers: Option<&HeaderMap>,
    first: ProbeResponse,
    deadline: Instant,
    header_timeout: Option<Duration>,
    upstream_only: bool,
) -> Result<Vec<String>> {
    let secrets = probe_secrets(upstream, codex_headers);
    let mut page = read_models_page(first.response, &secrets).await?;
    if upstream_only {
        let mut ids: Vec<_> = model_ids(&page).map(str::to_owned).collect();
        // Anthropic paginates /models. Keep the selected member and timeout budget.
        while upstream.protocol == Protocol::Anthropic && page["has_more"] == true {
            let cursor = page["last_id"]
                .as_str()
                .context("missing last_id in paginated models response")?;
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("after_id", cursor)
                .finish();
            let remaining = remaining_budget(deadline)?;
            let next = send_probe(
                client,
                upstream,
                codex_headers,
                None,
                Some(remaining),
                header_timeout.map(|limit| limit.min(remaining)),
                Some(&query),
            )
            .await?;
            page = read_models_page(next.response, &secrets).await?;
            ids.extend(model_ids(&page).map(str::to_owned));
        }
        return Ok(ids);
    }
    let mut ids: Vec<_> = model_ids(&page)
        .map(|id| id.strip_prefix("models/").unwrap_or(id).to_owned())
        .collect();
    for alias in upstream.model_aliases.keys() {
        if !ids.iter().any(|id| id == alias) {
            ids.push(alias.clone());
        }
    }
    if !upstream.models.is_empty() {
        // A configured alias is an explicit opt-in that generation accepts even
        // when the allow-list names neither it nor its target, so keep it here
        // too; `/models` applies the same rule.
        ids.retain(|id| {
            upstream.model_aliases.contains_key(id)
                || upstream.models.iter().any(|allowed| allowed == id)
        });
    }
    Ok(ids)
}

async fn read_models_page(response: reqwest::Response, secrets: &[String]) -> Result<Value> {
    let status = response.status();
    if !status.is_success() {
        let detail = match proxy::read_upstream_body(response, proxy::MAX_ERROR_BODY_BYTES).await {
            Ok(body) => compact_text(&redact_error_body(&body, secrets)),
            Err(err) => format!("response body unavailable: {err}"),
        };
        bail!("upstream status {status}: {detail}");
    }
    let body = read_probe_body(response).await?;
    serde_json::from_slice(&body).context("parse models response")
}

fn format_models_body(models: &[String]) -> String {
    let mut table = Table::new();
    table.set_header(["MODEL"]);
    for model in models {
        table.add_row([model.as_str()]);
    }
    table.to_string()
}

fn model_ids(value: &Value) -> impl Iterator<Item = &str> {
    value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            entry
                .get("id")
                .or_else(|| entry.get("slug"))
                .and_then(Value::as_str)
        })
}

#[cfg(test)]
mod tests;
