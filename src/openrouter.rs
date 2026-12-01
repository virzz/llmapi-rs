//! OpenRouter model metadata lookup.
//!
//! The bundled model table only covers a handful of models. For any other
//! model we ask OpenRouter for its public model card and cache the result.
//! Upstream metadata always wins; these cards only fill in missing fields.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use axum::http::header;
use serde_json::{Map, Value, json};

const BASE_URL: &str = "https://openrouter.ai/api/v1/model";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const HIT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MISS_TTL: Duration = Duration::from_secs(60 * 60);

struct Cached {
    card: Option<Value>,
    expires: Instant,
}

fn cache() -> &'static Mutex<HashMap<String, Cached>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Look up one model card, using the in-process cache when possible.
///
/// Returns `None` when OpenRouter does not know the model. Negative results
/// are cached for a shorter period so a newly published model is picked up
/// without hammering the API.
pub async fn lookup(client: &reqwest::Client, author: &str, slug: &str) -> Option<Value> {
    if author.is_empty() || slug.is_empty() {
        return None;
    }
    let key = format!("{author}/{slug}");
    if let Some(card) = cached(&key) {
        return card;
    }
    // Tests use mock upstreams whose model IDs also exist on OpenRouter;
    // never reach the public network from `cargo test`.
    let card = if cfg!(test) {
        None
    } else {
        fetch(client, author, slug).await
    };
    let ttl = if card.is_some() { HIT_TTL } else { MISS_TTL };
    let mut cache = cache().lock().unwrap();
    if cache.len() >= 256 {
        let now = Instant::now();
        cache.retain(|_, cached| cached.expires > now);
    }
    cache.insert(
        key,
        Cached {
            card: card.clone(),
            expires: Instant::now() + ttl,
        },
    );
    card
}

fn cached(key: &str) -> Option<Option<Value>> {
    let mut cache = cache().lock().unwrap();
    let cached = cache.get(key)?;
    if cached.expires <= Instant::now() {
        cache.remove(key);
        return None;
    }
    Some(cached.card.clone())
}

async fn fetch(client: &reqwest::Client, author: &str, slug: &str) -> Option<Value> {
    let mut url = url::Url::parse(BASE_URL).ok()?;
    url.path_segments_mut().ok()?.push(author).push(slug);
    let response = tokio::time::timeout(
        REQUEST_TIMEOUT,
        client
            .get(url)
            .header(header::ACCEPT, "application/json")
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let payload: Value = tokio::time::timeout(REQUEST_TIMEOUT, response.json())
        .await
        .ok()?
        .ok()?;
    card_from_payload(&payload)
}

fn card_from_payload(payload: &Value) -> Option<Value> {
    let model = payload.get("data")?.as_object()?;
    let mut card = Map::new();
    if let Some(name) = model.get("name").and_then(Value::as_str) {
        let name = name.rsplit_once(": ").map_or(name, |(_, name)| name);
        card.insert("name".into(), json!(name));
    }
    if let Some(context) = model
        .get("context_length")
        .or_else(|| {
            model
                .get("top_provider")
                .and_then(|value| value.get("context_length"))
        })
        .and_then(Value::as_u64)
        .filter(|context| *context > 0)
    {
        card.insert("context_window".into(), json!(context));
    }
    if let Some(output) = model
        .get("top_provider")
        .and_then(|value| value.get("max_completion_tokens"))
        .or_else(|| model.get("max_output_tokens"))
        .and_then(Value::as_u64)
        .filter(|output| *output > 0)
    {
        card.insert("max_output_tokens".into(), json!(output));
    }
    for (field, target) in [
        ("input_modalities", "input_modalities"),
        ("output_modalities", "output_modalities"),
    ] {
        let Some(modalities) = model
            .get("architecture")
            .and_then(|value| value.get(field))
            .and_then(Value::as_array)
        else {
            continue;
        };
        let modalities: Vec<Value> = modalities
            .iter()
            .filter_map(Value::as_str)
            .filter(|modality| matches!(*modality, "text" | "image"))
            .map(|modality| json!(modality))
            .collect();
        if !modalities.is_empty() {
            card.insert(target.into(), Value::Array(modalities));
        }
    }
    if model
        .get("supported_parameters")
        .and_then(Value::as_array)
        .is_some_and(|parameters| {
            parameters.iter().any(|parameter| {
                matches!(
                    parameter.as_str(),
                    Some("reasoning" | "reasoning_effort" | "include_reasoning")
                )
            })
        })
    {
        card.insert("reasoning".into(), json!(true));
    }
    (!card.is_empty()).then_some(Value::Object(card))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_an_openrouter_model_card_to_catalog_fields() {
        let payload = json!({
            "data": {
                "id": "openai/gpt-5",
                "name": "OpenAI: GPT-5",
                "context_length": 400000,
                "architecture": {
                    "input_modalities": ["text", "image", "file"],
                    "output_modalities": ["text"]
                },
                "top_provider": {"max_completion_tokens": 128000},
                "supported_parameters": ["tools", "reasoning", "reasoning_effort"]
            }
        });
        let card = card_from_payload(&payload).unwrap();
        assert_eq!(card["name"], "GPT-5");
        assert_eq!(card["context_window"], 400000);
        assert_eq!(card["max_output_tokens"], 128000);
        assert_eq!(card["input_modalities"], json!(["text", "image"]));
        assert_eq!(card["output_modalities"], json!(["text"]));
        assert_eq!(card["reasoning"], true);
    }

    #[test]
    fn ignores_payloads_without_model_data() {
        assert!(card_from_payload(&json!({"error": {"code": 404}})).is_none());
        assert!(card_from_payload(&json!({"data": {}})).is_none());
    }
}
