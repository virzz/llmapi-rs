use axum::{Json, Router, routing::get};
use clap::Parser;
use serde_json::json;

use super::super::test_support::{spawn_upstream, upstream_config};
use super::*;
use crate::config::{Config, Protocol, ProviderConfig};

#[tokio::test]
async fn fetch_models_reads_catalog_and_applies_allow_list() {
    let upstream = spawn_upstream(Router::new().route(
        "/models",
        get(|| async { Json(json!({"data": [{"id": "alpha"}, {"id": "beta"}]})) }),
    ))
    .await;
    let mut config = upstream_config(Protocol::OpenAiChat, upstream, None);
    let client = probe_client(config.protocol).unwrap();
    let models = fetch_models(&client, &config, None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(models, vec!["alpha", "beta"]);

    config.models = vec!["beta".into()];
    let models = fetch_models(&client, &config, None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(models, vec!["beta"]);
}

#[tokio::test]
async fn fetch_models_converts_gemini_catalog() {
    let upstream = spawn_upstream(Router::new().route(
        "/models",
        get(|| async {
            Json(json!({"models": [
                {"name": "models/gemini-2.5-flash", "supportedGenerationMethods": ["generateContent"]},
                {"name": "models/embedding-001", "supportedGenerationMethods": ["embedContent"]}
            ]}))
        }),
    ))
    .await;
    let config = upstream_config(Protocol::Gemini, upstream, None);
    let client = probe_client(Protocol::Gemini).unwrap();
    let models = fetch_models(&client, &config, None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(models, vec!["gemini-2.5-flash"]);
}

#[tokio::test]
async fn fetch_models_follows_gemini_pagination() {
    use axum::extract::Query;
    use std::collections::HashMap;

    let upstream = spawn_upstream(Router::new().route(
        "/models",
        get(|Query(params): Query<HashMap<String, String>>| async move {
            if params.get("pageToken").map(String::as_str) == Some("next+token") {
                Json(json!({"models": [
                    {"name": "models/gemini-2.5-pro", "supportedGenerationMethods": ["generateContent"]}
                ]}))
            } else {
                Json(json!({
                    "models": [
                        {"name": "models/gemini-2.5-flash", "supportedGenerationMethods": ["generateContent"]}
                    ],
                    "nextPageToken": "next+token"
                }))
            }
        }),
    ))
    .await;
    let config = upstream_config(Protocol::Gemini, upstream, None);
    let client = probe_client(Protocol::Gemini).unwrap();
    let models = fetch_models(&client, &config, None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(models, vec!["gemini-2.5-flash", "gemini-2.5-pro"]);
}

#[tokio::test]
async fn list_models_falls_over_lb_members_in_order() {
    let bad = spawn_upstream(Router::new().route(
        "/models",
        get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
    ))
    .await;
    let good = spawn_upstream(Router::new().route(
        "/models",
        get(|| async { Json(json!({"data": [{"id": "one"}]})) }),
    ))
    .await;
    let mut config = Config::default();
    config.injects.codex = false;
    config
        .add_provider(
            "first".into(),
            ProviderConfig::upstream(Protocol::OpenAiChat, bad, None),
        )
        .unwrap();
    config
        .add_provider(
            "second".into(),
            ProviderConfig::upstream(Protocol::OpenAiChat, good, None),
        )
        .unwrap();
    config
        .add_provider(
            "pool".into(),
            ProviderConfig::lb(vec!["first".into(), "second".into()]),
        )
        .unwrap();
    config.default = "pool".into();
    let provider = config.providers.get("pool").unwrap();
    let models = Cmd::list_models("pool", provider, &config, None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(models, vec!["one"]);
}

#[test]
fn models_rejects_all_with_provider() {
    assert!(Cmd::try_parse_from(["llmapi", "models", "--all", "first"]).is_err());
}

#[test]
fn format_models_body_lists_one_model_per_row() {
    let body = format_models_body(&["gpt-5".into(), "gpt-5-mini".into()]);
    assert!(body.contains("MODEL"), "{body}");
    assert_eq!(body.matches("gpt-5").count(), 2, "{body}");
}
