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
    let client = probe_client().unwrap();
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
async fn fetch_models_lists_aliases_and_keeps_allow_list() {
    let upstream = spawn_upstream(Router::new().route(
        "/models",
        get(|| async { Json(json!({"data": [{"id": "alpha"}]})) }),
    ))
    .await;
    let mut config = upstream_config(Protocol::OpenAiChat, upstream, None);
    config.model_aliases.insert("fast".into(), "alpha".into());
    config
        .model_aliases
        .insert("orphan".into(), "missing".into());
    let client = probe_client().unwrap();
    let models = fetch_models(&client, &config, None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(models, vec!["alpha", "fast", "orphan"]);

    config.models = vec!["fast".into()];
    let models = fetch_models(&client, &config, None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(models, vec!["fast", "orphan"]);

    // The allow-list only names the model an alias resolves to: the alias stays
    // because generation accepts it either way.
    config.models = vec!["alpha".into()];
    let models = fetch_models(&client, &config, None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(models, vec!["alpha", "fast", "orphan"]);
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
