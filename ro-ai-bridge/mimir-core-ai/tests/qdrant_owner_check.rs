//! `QdrantService::foreign_point_ids`: the check a writer runs before an
//! upsert, because an upsert replaces whatever point holds an id, whoever
//! owns it. Tested against a fake Qdrant.
//!
//! Lives here rather than in a `#[cfg(test)]` module because the crate's lib
//! test target does not compile on main (unrelated test modules).

use mimir_core_ai::services::qdrant::{OWNER_CHECK_BATCH, PointOwner, QdrantService};
use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn owner(tenant: &str, source: i64) -> PointOwner {
    PointOwner {
        tenant_id: tenant.to_string(),
        source_id: source,
    }
}

async fn answer(server: &MockServer, status: u16, result: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path("/collections/c/points"))
        .respond_with(ResponseTemplate::new(status).set_body_json(json!({"result": result})))
        .mount(server)
        .await;
}

#[tokio::test]
async fn asks_for_the_owner_fields_of_the_wanted_ids_only() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/collections/c/points"))
        .and(body_partial_json(json!({
            "ids": [1, 2],
            "with_payload": ["tenant_id", "source_id"],
            "with_vector": false,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"result": []})))
        .expect(1)
        .mount(&server)
        .await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    let wanted = [(1, owner("a", 1)), (2, owner("a", 1))];
    assert_eq!(qdrant.foreign_point_ids("c", &wanted).await.unwrap(), Vec::<u64>::new());
}

#[tokio::test]
async fn names_only_ids_held_by_another_tenant_or_source() {
    let server = MockServer::start().await;
    answer(
        &server,
        200,
        json!([
            {"id": 1, "payload": {"tenant_id": "a", "source_id": 1}},
            {"id": 2, "payload": {"tenant_id": "a", "source_id": 9}},
            {"id": 3, "payload": {"tenant_id": "b", "source_id": 1}},
            {"id": 4, "payload": {"tenant_id": "a"}},
            {"id": 5, "payload": {"tenant_id": "a", "source_id": "1"}},
        ]),
    )
    .await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    let wanted: Vec<(u64, PointOwner)> = (1..=6).map(|id| (id, owner("a", 1))).collect();
    // 1 and 5 are the same owner (5 stores its source as text); 6 holds no point.
    assert_eq!(qdrant.foreign_point_ids("c", &wanted).await.unwrap(), vec![2, 3, 4]);
}

#[tokio::test]
async fn a_missing_collection_holds_nothing() {
    let server = MockServer::start().await;
    answer(&server, 404, json!(null)).await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    let wanted = [(1, owner("a", 1))];
    assert!(qdrant.foreign_point_ids("c", &wanted).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_qdrant_error_is_an_error_not_an_empty_answer() {
    let server = MockServer::start().await;
    answer(&server, 500, json!(null)).await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    let wanted = [(1, owner("a", 1))];
    assert!(qdrant.foreign_point_ids("c", &wanted).await.is_err());
}

#[tokio::test]
async fn reads_large_requests_in_batches() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/collections/c/points"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"result": []})))
        .expect(2)
        .mount(&server)
        .await;
    let qdrant = QdrantService::with_base_url(&server.uri());
    let wanted: Vec<(u64, PointOwner)> = (1..=(OWNER_CHECK_BATCH as u64 + 1))
        .map(|id| (id, owner("a", 1)))
        .collect();
    assert!(qdrant.foreign_point_ids("c", &wanted).await.unwrap().is_empty());
}
