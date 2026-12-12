//! `QdrantService` deletes must wait until Qdrant has applied them, so a read
//! right after a delete no longer finds the point. Tested against a fake
//! Qdrant that answers only a delete sent with `wait=true`.
//!
//! Lives here rather than in a `#[cfg(test)]` module because the crate's lib
//! test target does not compile on main (unrelated test modules).

use mimir_core_ai::services::qdrant::QdrantService;
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A fake Qdrant that accepts exactly one delete on collection `c`, and only
/// with `wait=true`; any other request gets wiremock's 404.
async fn qdrant_expecting_one_waited_delete() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/collections/c/points/delete"))
        .and(query_param("wait", "true"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"result": {"status": "completed"}, "status": "ok"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn delete_point_waits_for_the_delete() {
    let server = qdrant_expecting_one_waited_delete().await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    qdrant
        .delete_point("c", 7)
        .await
        .expect("a delete sent with wait=true succeeds");
}

/// A fake Qdrant that accepts any delete on collection `c` sent with
/// `wait=true`, answering `status`.
async fn qdrant_accepting_waited_deletes(status: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/collections/c/points/delete"))
        .and(query_param("wait", "true"))
        .respond_with(
            ResponseTemplate::new(status)
                .set_body_json(json!({"result": {"status": "completed"}, "status": "ok"})),
        )
        .mount(&server)
        .await;
    server
}

async fn only_filter_sent(server: &MockServer) -> serde_json::Value {
    let sent = server.received_requests().await.unwrap_or_default();
    assert_eq!(sent.len(), 1, "exactly one delete is sent");
    let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    body["filter"].clone()
}

#[tokio::test]
async fn delete_source_points_is_limited_to_the_tenant_and_the_source() {
    let server = qdrant_accepting_waited_deletes(200).await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    qdrant
        .delete_source_points("c", "tenant_a", 7)
        .await
        .expect("the delete succeeds");
    let filter = only_filter_sent(&server).await;
    assert_eq!(
        filter["must"],
        json!([{"key": "tenant_id", "match": {"value": "tenant_a"}}])
    );
    assert_eq!(
        filter["should"],
        json!([
            {"key": "source_id", "match": {"value": 7}},
            {"key": "source_id", "match": {"value": "7"}},
        ]),
        "a source id stored as a number or as text both match"
    );
}

#[tokio::test]
async fn delete_tenant_point_names_the_point_and_the_tenant() {
    let server = qdrant_accepting_waited_deletes(200).await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    qdrant
        .delete_tenant_point("c", 5, "tenant_a")
        .await
        .expect("the delete succeeds");
    let filter = only_filter_sent(&server).await;
    assert_eq!(
        filter["must"],
        json!([
            {"has_id": [5]},
            {"key": "tenant_id", "match": {"value": "tenant_a"}},
        ])
    );
}

#[tokio::test]
async fn a_failed_delete_is_an_error() {
    let server = qdrant_accepting_waited_deletes(500).await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    assert!(qdrant.delete_source_points("c", "tenant_a", 7).await.is_err());
}

#[tokio::test]
async fn a_collection_that_does_not_exist_holds_no_points_to_delete() {
    let server = qdrant_accepting_waited_deletes(404).await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    qdrant
        .delete_source_points("c", "tenant_a", 7)
        .await
        .expect("nothing to delete is not an error");
}

#[tokio::test]
async fn point_tenant_reads_the_tenant_of_the_point() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/collections/c/points"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": [{"id": 5, "payload": {"tenant_id": "tenant_b"}}]
        })))
        .mount(&server)
        .await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    assert_eq!(qdrant.point_tenant("c", 5).await.unwrap().as_deref(), Some("tenant_b"));
    assert_eq!(qdrant.point_tenant("c", 6).await.unwrap(), None, "an id with no point has no tenant");
}
