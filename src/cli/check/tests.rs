use std::time::Duration;

use axum::{
    Json, Router,
    http::{HeaderMap, header},
    routing::{get, post},
};
use clap::Parser;
use serde_json::json;
use tempfile::tempdir;

use super::super::test_support::{spawn_upstream, upstream_config};
use super::*;
use crate::cli::{Cmd, Command};
use crate::config::{Config, Protocol, ProviderConfig};

#[tokio::test]
async fn check_models_probe_reports_model_count() {
    let upstream = spawn_upstream(Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            assert_eq!(
                headers[header::AUTHORIZATION].to_str().unwrap(),
                "Bearer sk-test"
            );
            Json(json!({"data": [{"id": "one"}, {"id": "two"}]}))
        }),
    ))
    .await;
    let provider = upstream_config(
        Protocol::OpenAiChat,
        format!("{upstream}/v1"),
        Some("sk-test"),
    );

    let outcome = probe_provider(&reqwest::Client::new(), &provider, None, None, None)
        .await
        .unwrap();

    assert_eq!(outcome.status.as_u16(), 200);
    assert_eq!(outcome.detail, "2 models");
}

#[tokio::test]
async fn check_model_probe_uses_provider_protocol() {
    let upstream = spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(
                headers[header::AUTHORIZATION].to_str().unwrap(),
                "Bearer sk-test"
            );
            assert_eq!(body["model"], "deepseek-chat");
            assert_eq!(body["messages"][0]["content"], "ping");
            assert_eq!(body["stream"], false);
            Json(json!({"choices": [{"message": {"content": "pong"}}]}))
        }),
    ))
    .await;
    let mut provider = upstream_config(
        Protocol::OpenAiChat,
        format!("{upstream}/v1"),
        Some("sk-test"),
    );
    provider.models = vec!["deepseek-chat".into()];
    let client = reqwest::Client::new();

    let outcome = probe_provider(&client, &provider, None, Some("deepseek-chat"), None)
        .await
        .unwrap();

    assert_eq!(outcome.status.as_u16(), 200);
    assert_eq!(outcome.detail, "reply: pong");

    let rejected = probe_provider(&client, &provider, None, Some("other-model"), None).await;
    assert!(matches!(rejected, Err(err) if err.to_string().contains("model is not allowed")));
}

#[tokio::test]
async fn check_model_probe_resolves_alias_before_sending() {
    let upstream = spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["model"], "upstream-model");
            Json(json!({"choices": [{"message": {"content": "pong"}}]}))
        }),
    ))
    .await;
    let mut provider = upstream_config(
        Protocol::OpenAiChat,
        format!("{upstream}/v1"),
        Some("sk-test"),
    );
    provider.models = vec!["fast".into()];
    provider
        .model_aliases
        .insert("fast".into(), "upstream-model".into());

    let outcome = probe_provider(&reqwest::Client::new(), &provider, None, Some("fast"), None)
        .await
        .unwrap();

    assert_eq!(outcome.detail, "reply: pong");
}

#[tokio::test]
async fn check_failure_reports_status_and_error_body() {
    let upstream = spawn_upstream(Router::new().route(
        "/v1/models",
        get(|| async {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                Json(json!({"error": {"message": "bad key"}})),
            )
        }),
    ))
    .await;
    let provider = upstream_config(
        Protocol::OpenAiChat,
        format!("{upstream}/v1"),
        Some("sk-test"),
    );

    let outcome = probe_provider(&reqwest::Client::new(), &provider, None, None, None)
        .await
        .unwrap();

    assert_eq!(outcome.status.as_u16(), 401);
    assert!(outcome.detail.contains("bad key"));
}

#[tokio::test]
async fn probe_detail_redacts_credentials_embedded_in_member_url() {
    let rejected = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(|| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                "invalid password: s3cr3t-url-pass",
            )
        }),
    ))
    .await;
    let host = rejected.trim_start_matches("http://");
    let upstream = UpstreamConfig {
        instance_id: None,
        protocol: Protocol::OpenAiChat,
        base_url: format!("http://alice:s3cr3t-url-pass@{host}/v1"),
        api_key: None,
        models: Vec::new(),
        ..UpstreamConfig::default()
    };
    let secrets = probe_secrets(&upstream, None);
    assert!(
        secrets.iter().any(|secret| secret == "s3cr3t-url-pass"),
        "{secrets:?}"
    );

    let client = reqwest::Client::new();
    let probe = send_probe(
        &client,
        &upstream,
        None,
        None,
        Some(Duration::from_secs(5)),
        None,
        None,
    )
    .await
    .unwrap();
    let outcome = finish_probe(probe, upstream.protocol, None, false, &secrets)
        .await
        .unwrap();
    assert_eq!(outcome.status, axum::http::StatusCode::BAD_REQUEST);
    assert!(
        !outcome.detail.contains("s3cr3t-url-pass"),
        "{}",
        outcome.detail
    );
    assert!(
        outcome.detail.contains("invalid password"),
        "{}",
        outcome.detail
    );
}

#[tokio::test]
async fn probe_detail_redacts_sensitive_query_values_from_member_url() {
    let rejected = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(|| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                "bad key: sk-query-secret",
            )
        }),
    ))
    .await;
    let upstream = UpstreamConfig {
        instance_id: None,
        protocol: Protocol::OpenAiChat,
        base_url: format!("{rejected}/v1?api_key=sk-query-secret"),
        api_key: None,
        models: Vec::new(),
        ..UpstreamConfig::default()
    };
    let secrets = probe_secrets(&upstream, None);
    assert!(
        secrets.iter().any(|secret| secret == "sk-query-secret"),
        "{secrets:?}"
    );

    let client = reqwest::Client::new();
    let probe = send_probe(
        &client,
        &upstream,
        None,
        None,
        Some(Duration::from_secs(5)),
        None,
        None,
    )
    .await
    .unwrap();
    let outcome = finish_probe(probe, upstream.protocol, None, false, &secrets)
        .await
        .unwrap();
    assert!(
        !outcome.detail.contains("sk-query-secret"),
        "{}",
        outcome.detail
    );
    assert!(outcome.detail.contains("bad key"), "{}", outcome.detail);
}

#[tokio::test]
async fn probe_detail_redacts_generated_basic_authorization() {
    #[derive(Clone)]
    struct EchoBasic {
        authorization: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    }
    async fn echo_basic(
        axum::extract::State(state): axum::extract::State<EchoBasic>,
        headers: HeaderMap,
    ) -> (axum::http::StatusCode, String) {
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        *state.authorization.lock().unwrap() = Some(authorization.clone());
        (
            axum::http::StatusCode::BAD_REQUEST,
            format!("rejected authorization: {authorization}"),
        )
    }

    // The second case has an invalid UTF-8 password: reqwest drops it and
    // sends `alice:` only, so the scrubber must predict the same value.
    for (userinfo, payload, password) in [
        (
            "alice:s3cr3t-url-pass",
            "alice:s3cr3t-url-pass",
            "s3cr3t-url-pass",
        ),
        ("alice:%FF", "alice:", "%FF"),
    ] {
        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let mock = spawn_upstream(
            Router::new()
                .route("/{*path}", axum::routing::any(echo_basic))
                .with_state(EchoBasic {
                    authorization: observed.clone(),
                }),
        )
        .await;
        let host = mock.trim_start_matches("http://");
        let upstream = UpstreamConfig {
            instance_id: None,
            protocol: Protocol::OpenAiChat,
            base_url: format!("http://{userinfo}@{host}/v1"),
            api_key: None,
            models: Vec::new(),
            ..UpstreamConfig::default()
        };
        let expected = format!("Basic {}", base64_encode(payload.as_bytes()));
        let secrets = probe_secrets(&upstream, None);
        assert!(secrets.contains(&expected), "{userinfo}: {secrets:?}");

        let client = reqwest::Client::new();
        let probe = send_probe(
            &client,
            &upstream,
            None,
            None,
            Some(Duration::from_secs(5)),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            observed.lock().unwrap().as_deref(),
            Some(expected.as_str()),
            "{userinfo}"
        );
        let outcome = finish_probe(probe, upstream.protocol, None, false, &secrets)
            .await
            .unwrap();
        assert!(
            !outcome.detail.contains(&expected),
            "{userinfo}: {}",
            outcome.detail
        );
        assert!(
            !outcome.detail.contains(password),
            "{userinfo}: {}",
            outcome.detail
        );
        assert!(
            outcome.detail.contains("rejected authorization"),
            "{userinfo}: {}",
            outcome.detail
        );
    }
}

#[tokio::test]
async fn probe_detail_redacts_raw_encoded_query_secrets() {
    let rejected = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(|| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                "invalid query: api_key=sk%2Dquery%2Dsecret",
            )
        }),
    ))
    .await;
    let upstream = UpstreamConfig {
        instance_id: None,
        protocol: Protocol::OpenAiChat,
        base_url: format!("{rejected}/v1?api_key=sk%2Dquery%2Dsecret"),
        api_key: None,
        models: Vec::new(),
        ..UpstreamConfig::default()
    };
    let secrets = probe_secrets(&upstream, None);
    for expected in ["sk%2Dquery%2Dsecret", "sk-query-secret"] {
        assert!(
            secrets.iter().any(|secret| secret == expected),
            "{expected}: {secrets:?}"
        );
    }

    let client = reqwest::Client::new();
    let probe = send_probe(
        &client,
        &upstream,
        None,
        None,
        Some(Duration::from_secs(5)),
        None,
        None,
    )
    .await
    .unwrap();
    let outcome = finish_probe(probe, upstream.protocol, None, false, &secrets)
        .await
        .unwrap();
    assert!(
        !outcome.detail.contains("sk%2Dquery%2Dsecret"),
        "{}",
        outcome.detail
    );
    assert!(
        !outcome.detail.contains("sk-query-secret"),
        "{}",
        outcome.detail
    );
    assert!(
        outcome.detail.contains("invalid query"),
        "{}",
        outcome.detail
    );
}

#[tokio::test]
async fn probe_detail_redacts_json_escaped_credentials() {
    let secret = "p\"ass-word";
    let rejected = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(|| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": "invalid password: p\"ass-word"}})),
            )
        }),
    ))
    .await;
    let host = rejected.trim_start_matches("http://");
    let upstream = UpstreamConfig {
        instance_id: None,
        protocol: Protocol::OpenAiChat,
        base_url: format!("http://alice:p%22ass-word@{host}/v1"),
        api_key: None,
        models: Vec::new(),
        ..UpstreamConfig::default()
    };
    let secrets = probe_secrets(&upstream, None);
    assert!(secrets.iter().any(|value| value == secret), "{secrets:?}");

    let client = reqwest::Client::new();
    let probe = send_probe(
        &client,
        &upstream,
        None,
        None,
        Some(Duration::from_secs(5)),
        None,
        None,
    )
    .await
    .unwrap();
    let outcome = finish_probe(probe, upstream.protocol, None, false, &secrets)
        .await
        .unwrap();

    assert!(
        outcome.detail.contains("invalid password"),
        "{}",
        outcome.detail
    );
    assert!(!outcome.detail.contains(secret), "{}", outcome.detail);
    assert!(
        !outcome.detail.contains("p\\\"ass-word"),
        "{}",
        outcome.detail
    );
}

#[tokio::test]
async fn probe_detail_redacts_before_truncating_error_summary() {
    let secret = "sk-boundary-secret-value";
    let body = format!("{}{secret}", "x".repeat(235));
    let upstream = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(move || {
            let body = body.clone();
            async move { (axum::http::StatusCode::BAD_REQUEST, body) }
        }),
    ))
    .await;
    let response = reqwest::get(format!("{upstream}/models")).await.unwrap();
    let secrets = vec![secret.to_string()];
    let outcome = finish_probe(
        ProbeResponse {
            response,
            latency: Duration::ZERO,
        },
        Protocol::OpenAiChat,
        None,
        false,
        &secrets,
    )
    .await
    .unwrap();

    assert!(!outcome.detail.contains(secret), "{}", outcome.detail);
    assert!(!outcome.detail.contains(&secret[..8]), "{}", outcome.detail);
}

#[tokio::test]
async fn probe_detail_redacts_before_truncating_success_reply() {
    let secret = "sk-reply-secret-value";
    let content = format!("{}{secret}", "y".repeat(75));
    let upstream = spawn_upstream(Router::new().route(
        "/{*path}",
        get(move || {
            let content = content.clone();
            async move { Json(json!({"choices": [{"message": {"content": content}}]})) }
        }),
    ))
    .await;
    let response = reqwest::get(format!("{upstream}/models")).await.unwrap();
    let secrets = vec![secret.to_string()];
    let outcome = finish_probe(
        ProbeResponse {
            response,
            latency: Duration::ZERO,
        },
        Protocol::OpenAiChat,
        Some("shared-model"),
        false,
        &secrets,
    )
    .await
    .unwrap();

    assert!(outcome.detail.starts_with("reply: "), "{}", outcome.detail);
    assert!(!outcome.detail.contains(secret), "{}", outcome.detail);
    assert!(!outcome.detail.contains(&secret[..8]), "{}", outcome.detail);
}

#[tokio::test]
async fn check_all_reports_every_failed_provider() {
    let upstream = spawn_upstream(Router::new().route(
        "/models",
        get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
    ))
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    config.injects.codex = false;
    for name in ["first", "second"] {
        config
            .add_provider(
                name.into(),
                ProviderConfig::upstream(Protocol::OpenAiChat, upstream.clone(), None),
            )
            .unwrap();
    }
    config.save(&path).unwrap();
    for flag in ["--all", "-a"] {
        let cmd = Cmd::parse_from(["llmapi", "-c", path.to_str().unwrap(), "check", flag]);
        let Command::Check(args) = &cmd.command else {
            unreachable!()
        };
        let error = cmd.check(args).await.unwrap_err().to_string();
        for name in ["first", "second"] {
            assert!(
                error.contains(&format!("provider {name} check failed: 401")),
                "{error}"
            );
        }
    }
    assert!(Cmd::try_parse_from(["llmapi", "check", "--all", "first"]).is_err());
}

#[tokio::test]
async fn check_lb_uses_member_order_and_reports_final_member() {
    let unauthorized = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(|| async {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                Json(json!({"error": {"message": "nope"}})),
            )
        }),
    ))
    .await;
    let healthy = spawn_upstream(
        Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data": [{"id": "one"}]})) }),
            )
            .route(
                "/v1/chat/completions",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["model"], "shared-model");
                    Json(json!({"choices": [{"message": {"content": "pong"}}]}))
                }),
            ),
    )
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    config
        .add_provider(
            "first".into(),
            ProviderConfig::upstream(Protocol::OpenAiChat, format!("{unauthorized}/v1"), None),
        )
        .unwrap();
    config
        .add_provider(
            "second".into(),
            ProviderConfig::upstream(Protocol::OpenAiChat, format!("{healthy}/v1"), None),
        )
        .unwrap();
    config
        .add_provider(
            "pool".into(),
            ProviderConfig::lb(vec!["first".into(), "second".into()]),
        )
        .unwrap();
    config.default = "pool".into();
    config.save(&path).unwrap();

    for model in [None, Some("shared-model")] {
        let mut args = vec!["llmapi", "-c", path.to_str().unwrap(), "check", "pool"];
        if let Some(model) = model {
            args.extend(["--model", model]);
        }
        args.extend(["--timeout", "5"]);
        let cmd = Cmd::parse_from(args);
        let Command::Check(args) = &cmd.command else {
            unreachable!()
        };
        cmd.check(args).await.unwrap();
    }
}

#[tokio::test]
async fn check_lb_spends_one_shared_timeout_budget() {
    async fn slow_failure() -> impl axum::response::IntoResponse {
        tokio::time::sleep(Duration::from_millis(700)).await;
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "down"})),
        )
    }
    async fn slow_success() -> Json<Value> {
        tokio::time::sleep(Duration::from_millis(500)).await;
        Json(json!({"data": [{"id": "late"}]}))
    }
    let first = spawn_upstream(Router::new().route("/models", get(slow_failure))).await;
    let second = spawn_upstream(Router::new().route("/models", get(slow_success))).await;
    let third_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = third_calls.clone();
    let third = spawn_upstream(Router::new().route(
        "/models",
        get(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"data": []}))
            }
        }),
    ))
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    for (name, url) in [("first", &first), ("second", &second), ("third", &third)] {
        config
            .add_provider(
                name.into(),
                ProviderConfig::upstream(Protocol::OpenAiChat, url.clone(), None),
            )
            .unwrap();
    }
    config
        .add_provider(
            "pool".into(),
            ProviderConfig::lb(vec!["first".into(), "second".into(), "third".into()]),
        )
        .unwrap();
    config.default = "pool".into();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "check",
        "pool",
        "--timeout",
        "1",
    ]);
    let Command::Check(args) = &cmd.command else {
        unreachable!()
    };
    let started = Instant::now();
    let error = cmd.check(args).await.unwrap_err();
    // The second member needs more time than the first left over: a
    // per-member budget would let it succeed instead.
    assert!(
        error.to_string().contains("timeout budget exhausted"),
        "{error}"
    );
    assert_eq!(
        third_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "members after an exhausted budget must not be attempted"
    );
    assert!(started.elapsed() < Duration::from_secs(3), "{error}");
}

#[tokio::test]
async fn check_lb_budget_covers_response_body_read_without_replay() {
    let first = spawn_upstream(Router::new().route(
        "/models",
        get(|| async {
            let chunks = async_stream::stream! {
                tokio::time::sleep(Duration::from_secs(5)).await;
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{\"data\":[]}"));
            };
            axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header("content-type", "application/json")
                .body(axum::body::Body::from_stream(chunks))
                .unwrap()
        }),
    ))
    .await;
    let second_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = second_calls.clone();
    let second = spawn_upstream(Router::new().route(
        "/models",
        get(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"data": [{"id": "ok"}]}))
            }
        }),
    ))
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    for (name, url) in [("first", &first), ("second", &second)] {
        config
            .add_provider(
                name.into(),
                ProviderConfig::upstream(Protocol::OpenAiChat, url.clone(), None),
            )
            .unwrap();
    }
    config
        .add_provider(
            "pool".into(),
            ProviderConfig::lb(vec!["first".into(), "second".into()]),
        )
        .unwrap();
    config.default = "pool".into();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "check",
        "pool",
        "--timeout",
        "1",
    ]);
    let Command::Check(args) = &cmd.command else {
        unreachable!()
    };
    let started = Instant::now();
    let error = cmd.check(args).await.unwrap_err();
    // The budget covers reading the already-accepted response body.
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "body reads must stay inside the total budget: {error}"
    );
    assert_eq!(
        second_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an accepted response must never be replayed"
    );
}

#[tokio::test]
async fn check_lb_switches_on_retryable_status_without_reading_the_body() {
    let first = spawn_upstream(Router::new().route(
        "/models",
        get(|| async {
            let chunks = async_stream::stream! {
                tokio::time::sleep(Duration::from_secs(5)).await;
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{}"));
            };
            axum::response::Response::builder()
                .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                .header("content-type", "application/json")
                .body(axum::body::Body::from_stream(chunks))
                .unwrap()
        }),
    ))
    .await;
    let second = spawn_upstream(Router::new().route(
        "/models",
        get(|| async { Json(json!({"data": [{"id": "ok"}]})) }),
    ))
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    for (name, url) in [("first", &first), ("second", &second)] {
        config
            .add_provider(
                name.into(),
                ProviderConfig::upstream(Protocol::OpenAiChat, url.clone(), None),
            )
            .unwrap();
    }
    config
        .add_provider(
            "pool".into(),
            ProviderConfig::lb(vec!["first".into(), "second".into()]),
        )
        .unwrap();
    config.default = "pool".into();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "check",
        "pool",
        "--timeout",
        "1",
    ]);
    let Command::Check(args) = &cmd.command else {
        unreachable!()
    };
    let started = Instant::now();
    cmd.check(args).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "check must switch before reading the failing body"
    );
}

#[tokio::test]
async fn check_lb_does_not_replay_after_accepting_headers() {
    let unavailable_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = unavailable_calls.clone();
    let unavailable = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::http::StatusCode::UNAUTHORIZED
            }
        }),
    ))
    .await;
    let first = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(|| async {
            let chunks = async_stream::stream! {
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{"));
                tokio::time::sleep(Duration::from_millis(50)).await;
                yield Err(std::io::Error::other("response broke"));
            };
            axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header("content-type", "application/json")
                .body(axum::body::Body::from_stream(chunks))
                .unwrap()
        }),
    ))
    .await;
    let second_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = second_calls.clone();
    let second = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"choices": [{"message": {"content": "ok"}}]}))
            }
        }),
    ))
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    for (name, url) in [
        ("unavailable", &unavailable),
        ("first", &first),
        ("second", &second),
    ] {
        config
            .add_provider(
                name.into(),
                ProviderConfig::upstream(Protocol::OpenAiChat, url.clone(), None),
            )
            .unwrap();
    }
    config
        .add_provider(
            "pool".into(),
            ProviderConfig::lb(vec!["unavailable".into(), "first".into(), "second".into()]),
        )
        .unwrap();
    config.default = "pool".into();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "check",
        "pool",
        "--model",
        "shared-model",
        "--timeout",
        "5",
    ]);
    let Command::Check(args) = &cmd.command else {
        unreachable!()
    };
    let error = cmd.check(args).await.unwrap_err();
    assert_eq!(
        unavailable_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert!(
        error
            .to_string()
            .contains("member first after 2 attempt(s)"),
        "{error}"
    );
    assert_eq!(
        second_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an accepted response must never be replayed"
    );
}

#[tokio::test]
async fn check_lb_caps_each_member_header_wait_but_keeps_total_budget() {
    async fn slow_headers() -> Json<Value> {
        tokio::time::sleep(Duration::from_secs(5)).await;
        Json(json!({"data": []}))
    }
    let first = spawn_upstream(Router::new().route("/models", get(slow_headers))).await;
    let second = spawn_upstream(Router::new().route(
        "/models",
        get(|| async { Json(json!({"data": [{"id": "ok"}]})) }),
    ))
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    for (name, url) in [("first", &first), ("second", &second)] {
        config
            .add_provider(
                name.into(),
                ProviderConfig::upstream(Protocol::OpenAiChat, url.clone(), None),
            )
            .unwrap();
    }
    config
        .add_provider(
            "pool".into(),
            ProviderConfig::lb(vec!["first".into(), "second".into()]),
        )
        .unwrap();
    config.default = "pool".into();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "check",
        "pool",
        "--timeout",
        "32",
    ]);
    let Command::Check(args) = &cmd.command else {
        unreachable!()
    };
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        cmd.check_with_header_timeout(args, Duration::from_millis(200)),
    )
    .await;
    assert!(
        result.is_ok(),
        "each member header wait must be capped below the total budget"
    );
    result.unwrap().unwrap();
}

#[tokio::test]
async fn check_lb_bounds_accepted_error_body_without_replay() {
    let first = spawn_upstream(Router::new().route(
        "/models",
        get(|| async {
            axum::response::Response::builder()
                .status(axum::http::StatusCode::BAD_REQUEST)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(vec![
                    b'x';
                    proxy::MAX_ERROR_BODY_BYTES + 1
                ]))
                .unwrap()
        }),
    ))
    .await;
    let second_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = second_calls.clone();
    let second = spawn_upstream(Router::new().route(
        "/models",
        get(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"data": [{"id": "ok"}]}))
            }
        }),
    ))
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    for (name, url) in [("first", &first), ("second", &second)] {
        config
            .add_provider(
                name.into(),
                ProviderConfig::upstream(Protocol::OpenAiChat, url.clone(), None),
            )
            .unwrap();
    }
    config
        .add_provider(
            "pool".into(),
            ProviderConfig::lb(vec!["first".into(), "second".into()]),
        )
        .unwrap();
    config.default = "pool".into();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "check",
        "pool",
        "--timeout",
        "5",
    ]);
    let Command::Check(args) = &cmd.command else {
        unreachable!()
    };
    let started = Instant::now();
    let error = cmd.check(args).await.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(3), "{error}");
    assert!(error.to_string().contains("400 Bad Request"), "{error}");
    assert_eq!(
        second_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an accepted response must never be replayed"
    );
}

#[tokio::test]
async fn client_only_follows_same_origin_redirects() {
    use axum::response::Redirect;
    let upstream = spawn_upstream(
        Router::new()
            .route("/same", get(|| async { Redirect::temporary("/done") }))
            .route("/done", get(|| async { "ok" }))
            .route(
                "/other",
                get(|| async { Redirect::temporary("http://127.0.0.1:0/done") }),
            ),
    )
    .await;
    let client = reqwest::Client::builder()
        .redirect(auth::cross_origin_redirect_policy())
        .build()
        .unwrap();
    assert_eq!(
        client
            .get(format!("{upstream}/same"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
    let error = client
        .get(format!("{upstream}/other"))
        .send()
        .await
        .unwrap_err();
    assert!(error.is_redirect());
}

#[tokio::test]
async fn check_concrete_provider_still_follows_redirects() {
    let upstream = spawn_upstream(
        Router::new()
            .route(
                "/models",
                get(|| async {
                    (
                        axum::http::StatusCode::TEMPORARY_REDIRECT,
                        [(axum::http::header::LOCATION, "/models-final")],
                    )
                }),
            )
            .route(
                "/models-final",
                get(|| async { Json(json!({"data": [{"id": "redirected"}]})) }),
            ),
    )
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    config
        .add_provider(
            "first".into(),
            ProviderConfig::upstream(Protocol::OpenAiChat, upstream, None),
        )
        .unwrap();
    config.default = "first".into();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "check",
        "first",
        "--timeout",
        "5",
    ]);
    let Command::Check(args) = &cmd.command else {
        unreachable!()
    };
    cmd.check(args).await.unwrap();
}

#[tokio::test]
async fn check_does_not_follow_redirects_or_replay_members() {
    let first_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = first_calls.clone();
    let first = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    axum::http::StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/chat/completions")],
                    Json(json!({"error": "redirect"})),
                )
            }
        }),
    ))
    .await;
    let second_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = second_calls.clone();
    let second = spawn_upstream(Router::new().route(
        "/{*path}",
        axum::routing::any(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"choices": [{"message": {"content": "ok"}}]}))
            }
        }),
    ))
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    for (name, url) in [("first", &first), ("second", &second)] {
        config
            .add_provider(
                name.into(),
                ProviderConfig::upstream(Protocol::OpenAiChat, url.clone(), None),
            )
            .unwrap();
    }
    config
        .add_provider(
            "pool".into(),
            ProviderConfig::lb(vec!["first".into(), "second".into()]),
        )
        .unwrap();
    config.default = "pool".into();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "check",
        "pool",
        "--model",
        "shared-model",
        "--timeout",
        "5",
    ]);
    let Command::Check(args) = &cmd.command else {
        unreachable!()
    };
    assert!(cmd.check(args).await.is_err());
    assert_eq!(
        first_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a member must be attempted once"
    );
    assert_eq!(
        second_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "307 is a final response, not a failover"
    );
}

#[tokio::test]
async fn check_lb_reports_failure_when_every_member_is_unavailable() {
    let unauthorized = spawn_upstream(Router::new().route(
        "/models",
        get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
    ))
    .await;
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    config
        .add_provider(
            "only".into(),
            ProviderConfig::upstream(Protocol::OpenAiChat, unauthorized, None),
        )
        .unwrap();
    config
        .add_provider("pool".into(), ProviderConfig::lb(vec!["only".into()]))
        .unwrap();
    config.default = "pool".into();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "check",
        "pool",
        "--timeout",
        "5",
    ]);
    let Command::Check(args) = &cmd.command else {
        unreachable!()
    };
    let error = cmd.check(args).await.unwrap_err();
    assert!(error.to_string().contains("only"), "{error}");
}
