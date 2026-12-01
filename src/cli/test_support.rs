use crate::config::{Protocol, ProviderConfig, UpstreamConfig};

pub(super) fn upstream_config(
    protocol: Protocol,
    base_url: impl Into<String>,
    api_key: Option<&str>,
) -> UpstreamConfig {
    ProviderConfig::upstream(protocol, base_url, api_key.map(Into::into))
        .as_upstream()
        .unwrap()
        .clone()
}

pub(super) async fn spawn_upstream(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}
