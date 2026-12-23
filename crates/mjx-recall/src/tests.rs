use super::*;
use axum::{Json, Router, http::HeaderMap, routing::post};
use serde_json::{Value, json};
use std::net::SocketAddr;

const ROOT: &str = "viking://resources/audit";

async fn fixture(router: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    address
}

#[tokio::test]
async fn ranked_search_never_returns_sibling_paths_or_unrequested_categories() {
    let app = Router::new().route("/api/v1/search/search", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["x-api-key"], "fixture-only");
        assert_eq!(body, json!({"query":"totals", "target_uri":ROOT, "mode":"list", "limit":5, "context_type":"resource"}));
        let hit = |uri: &str| json!({"uri":uri, "context_type":"resource", "abstract":"excerpt", "score":0.9, "overview":"excluded"});
        Json(json!({"status":"ok","result":{
            "resources":[hit("viking://resources/audit-other/note"),hit("viking://resources/audit/../private"),hit("viking://resources/audit/%2e%2e/note"),hit("viking://resources/audit/note"),hit("viking://resources/audit/note")],
            "skills":[hit("viking://resources/audit/skill")], "memories":[], "query_plan":{"reasoning":"excluded"}
        }}))
    }));
    let client = Recall::new(fixture(app).await, ROOT, "fixture-only").unwrap();
    let result = client.search("totals").await.unwrap();
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!([{"uri":"viking://resources/audit/note","excerpt":"excerpt","score":0.9}])
    );
}

#[test]
fn rejects_implicit_identity_broad_or_ambiguous_roots_and_remote_hosts() {
    let local = "127.0.0.1:1933".parse().unwrap();
    for root in [
        "",
        "viking://resources",
        "viking://~/memories",
        "viking://resources/../x",
        "viking://resources/x?y",
        "viking://resources/a//b",
    ] {
        assert!(Recall::new(local, root, "fixture-only").is_err());
    }
    assert!(Recall::new(local, ROOT, "").is_err());
    assert!(Recall::new("192.0.2.1:1933".parse().unwrap(), ROOT, "fixture-only").is_err());
}

#[tokio::test]
async fn rejects_oversized_responses_and_redirects() {
    let app = Router::new().route(
        "/api/v1/search/search",
        post(|| async { "x".repeat(MAX_RESPONSE + 1) }),
    );
    let client = Recall::new(fixture(app).await, ROOT, "fixture-only").unwrap();
    assert!(matches!(
        client.search("test").await,
        Err(RecallError::Response)
    ));
    let redirect = Router::new()
        .route(
            "/api/v1/search/search",
            post(|| async { axum::response::Redirect::temporary("/other") }),
        )
        .route(
            "/other",
            post(|| async { Json(json!({"status":"ok","result":{"resources":[]}})) }),
        );
    let client = Recall::new(fixture(redirect).await, ROOT, "fixture-only").unwrap();
    assert!(matches!(
        client.search("test").await,
        Err(RecallError::Unavailable)
    ));
}

#[tokio::test]
async fn stalled_search_fails_within_deadline() {
    let app = Router::new().route(
        "/api/v1/search/search",
        post(std::future::pending::<String>),
    );
    let client = Recall::new(fixture(app).await, ROOT, "fixture-only").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), client.search("test"))
        .await
        .unwrap();
    assert_eq!(result.err().unwrap().to_string(), "recall timed out");
}

#[tokio::test]
async fn memory_search_is_scoped_and_bounded() {
    let app = Router::new().route("/api/v1/search/search", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["context_type"], "memory");
        let hits: Vec<_> = (0..8).map(|i| json!({"uri":format!("viking://user/test/memories/project/{i}"),"context_type":"memory","abstract":"tip"})).collect();
        Json(json!({"status":"ok","result":{"memories":hits}}))
    }));
    let client = Recall::new(
        fixture(app).await,
        "viking://user/test/memories/project",
        "fixture-only",
    )
    .unwrap();
    assert_eq!(client.search("tips").await.unwrap().len(), 5);
    assert!(client.search(" ").await.is_err());
}
