//! CRUD operations for data sources: list, create, update, delete.

use crate::config::Config;
use crate::routes::tenant::extract_tenant_id;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Extension, Json,
};
use mimir_core_ai::models::sources::{
    CreateDataSourceRequest, DataSource, UpdateDataSourceRequest,
};
use mimir_core_ai::services::db::DbPool;
use mimir_core_ai::services::qdrant::QdrantService;
use s3::Bucket;
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::error;

/// The collection that holds the chunk points of uploaded sources.
const SOURCE_CHUNKS: &str = "source_chunks";

pub(crate) async fn list_sources(
    headers: HeaderMap,
    State(pool): State<DbPool>,
) -> Result<Json<Vec<DataSource>>, (StatusCode, Json<Value>)> {
    let tenant_id = extract_tenant_id(&headers);

    // Include global sources (PrimeKG, HealthBench, etc.) alongside tenant-specific ones.
    let sources = sqlx::query_as::<_, DataSource>(
        "SELECT * FROM data_sources WHERE tenant_id = ? OR tenant_id = '__global__'
         ORDER BY tenant_id = '__global__' DESC, name",
    )
    .bind(tenant_id)
    .fetch_all(&pool)
    .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
        })?;

    Ok(Json(sources))
}

pub(crate) async fn create_source(
    headers: HeaderMap,
    State(pool): State<DbPool>,
    Json(payload): Json<CreateDataSourceRequest>,
) -> Result<(StatusCode, Json<DataSource>), (StatusCode, Json<Value>)> {
    let tenant_id = extract_tenant_id(&headers);

    let result = sqlx::query(
        "INSERT INTO data_sources (tenant_id, name, source_type, config_json, schedule) VALUES (?, ?, ?, ?, ?)"
    )
    .bind(&tenant_id)
    .bind(&payload.name)
    .bind(&payload.source_type)
    .bind(&payload.config_json)
    .bind(&payload.schedule)
    .execute(&pool)
    .await
    .map_err(|e| {
        (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()})))
    })?;

    let new_source = sqlx::query_as::<_, DataSource>("SELECT * FROM data_sources WHERE id = ?")
        .bind(result.last_insert_id())
        .fetch_one(&pool)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
        })?;

    Ok((StatusCode::CREATED, Json(new_source)))
}

pub(crate) async fn update_source(
    headers: HeaderMap,
    State(pool): State<DbPool>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateDataSourceRequest>,
) -> Result<Json<DataSource>, (StatusCode, Json<Value>)> {
    let tenant_id = extract_tenant_id(&headers);

    // Check if source exists
    let existing = sqlx::query_as::<_, DataSource>(
        "SELECT * FROM data_sources WHERE id = ? AND tenant_id = ?",
    )
    .bind(id)
    .bind(tenant_id)
    .fetch_optional(&pool)
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
    })?;

    if existing.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Source not found"})),
        ));
    }

    let current = existing.unwrap();
    let updated_name = payload.name.unwrap_or(current.name);
    let updated_config = payload.config_json.unwrap_or(current.config_json);
    let updated_schedule = payload.schedule.or(current.schedule);
    let updated_raw_markdown = payload.raw_markdown.clone().or(current.raw_markdown);
    
    let mut updated_status = current.last_sync_status.clone();
    if payload.raw_markdown.is_some() && current.last_sync_status.as_deref() == Some("FAILED") {
        updated_status = Some("COMPLETED".to_string());
    }

    sqlx::query(
        "UPDATE data_sources SET name = ?, config_json = ?, schedule = ?, raw_markdown = ?, last_sync_status = ? WHERE id = ? AND tenant_id = ?"
    )
    .bind(&updated_name)
    .bind(&updated_config)
    .bind(&updated_schedule)
    .bind(&updated_raw_markdown)
    .bind(&updated_status)
    .bind(id)
    .bind(&tenant_id)
    .execute(&pool)
    .await
    .map_err(|e| {
        (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()})))
    })?;

    let updated_source = sqlx::query_as::<_, DataSource>("SELECT * FROM data_sources WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
        })?;

    Ok(Json(updated_source))
}

/// DELETE /api/v1/sources/{id}: the source's points, its uploaded file and
/// its row, in that order. See [`remove_source`].
pub(crate) async fn delete_source(
    headers: HeaderMap,
    State(pool): State<DbPool>,
    Extension(config): Extension<Arc<Config>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    let tenant_id = extract_tenant_id(&headers).to_string();

    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT s3_key FROM data_sources WHERE id = ? AND tenant_id = ?")
            .bind(id)
            .bind(&tenant_id)
            .fetch_optional(&pool)
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": e.to_string()})),
                )
            })?;
    let Some((s3_key,)) = row else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Source not found or access denied"})),
        ));
    };
    let s3_key = s3_key.filter(|k| !k.trim().is_empty());
    let bucket = match s3_key {
        Some(_) => Some(super::upload::create_s3_bucket(&config)?),
        None => None,
    };
    let file = bucket.as_deref().zip(s3_key.as_deref());

    remove_source(
        &QdrantService::new(),
        SOURCE_CHUNKS,
        file,
        &tenant_id,
        id,
        || async {
            sqlx::query("DELETE FROM data_sources WHERE id = ? AND tenant_id = ?")
                .bind(id)
                .bind(&tenant_id)
                .execute(&pool)
                .await
                .map(|r| r.rows_affected())
                .map_err(|e| e.to_string())
        },
    )
    .await
}

/// Delete source `source_id` of `tenant_id`: its points in `collection`, its
/// uploaded file (`file`: the bucket and the source's key) and its row
/// (`delete_row`, which answers how many rows it deleted).
///
/// The points go first, limited to the tenant and the source, and the delete
/// waits until Qdrant has applied it; they hold the full chunk text and stay
/// searchable otherwise. Then the file, then the row. A step that fails stops
/// the delete with 502 and keeps the row, so the same call can be repeated:
/// a file that is already gone counts as deleted.
pub(crate) async fn remove_source<F, Fut>(
    qdrant: &QdrantService,
    collection: &str,
    file: Option<(&Bucket, &str)>,
    tenant_id: &str,
    source_id: i64,
    delete_row: F,
) -> Result<StatusCode, (StatusCode, Json<Value>)>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<u64, String>>,
{
    if let Err(e) = qdrant.delete_source_points(collection, tenant_id, source_id).await {
        error!("source delete {}: the point delete failed: {}", source_id, e);
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": "Could not delete the source's vectors; the source was kept, try again"})),
        ));
    }

    if let Some((bucket, key)) = file {
        let status = match bucket.delete_object(key).await {
            Ok(resp) => resp.status_code(),
            Err(s3::error::S3Error::HttpFailWithBody(status, _)) => status,
            Err(e) => {
                error!("source delete {}: the file delete failed: {}", source_id, e);
                return Err(file_kept());
            }
        };
        if !(200..300).contains(&status) && status != 404 {
            error!("source delete {}: the file store answered {}", source_id, status);
            return Err(file_kept());
        }
    }

    match delete_row().await {
        Ok(0) => Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Source not found or access denied"})),
        )),
        Ok(_) => Ok(StatusCode::NO_CONTENT),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e})))),
    }
}

fn file_kept() -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({"error": "Could not delete the source's file; the source was kept, try again"})),
    )
}

#[cfg(test)]
mod tests {
    //! Deleting a source removes everything it left behind: its Qdrant points
    //! (which hold the full chunk text and stay searchable), then its
    //! uploaded file in RustFS, then its row. A step that fails stops the
    //! delete and keeps the row, so the same call can be made again.

    use super::*;
    use s3::creds::Credentials;
    use s3::Region;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const COLLECTION: &str = "chunks_under_test";
    const BUCKET: &str = "uploads-under-test";
    const KEY: &str = "tenant_a/7/docs/guide.md";

    /// A fake Qdrant whose point delete answers `status`.
    async fn fake_qdrant(status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/collections/{COLLECTION}/points/delete")))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_json(json!({"result": {"status": "completed"}, "status": "ok"})),
            )
            .mount(&server)
            .await;
        server
    }

    /// A fake RustFS whose object delete answers `status`.
    async fn fake_files(status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path(format!("/{BUCKET}/{KEY}")))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        server
    }

    fn bucket_at(server: &MockServer) -> Box<Bucket> {
        let region = Region::Custom {
            region: "us-east-1".to_string(),
            endpoint: server.uri(),
        };
        let credentials = Credentials::new(Some("test"), Some("test"), None, None, None).unwrap();
        Bucket::new(BUCKET, region, credentials).unwrap().with_path_style()
    }

    async fn sent(server: &MockServer, verb: &str) -> Vec<wiremock::Request> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.method.as_str() == verb)
            .collect()
    }

    /// What the row delete saw when it ran: point deletes and file deletes
    /// already sent.
    #[derive(Debug, Default, Clone, Copy, PartialEq)]
    struct SeenAtRowDelete {
        point_deletes: usize,
        file_deletes: usize,
    }

    /// Deletes source 7 of tenant_a. Returns the result, how many times the
    /// row delete ran, and what it saw when it ran.
    async fn remove_source_seven(
        qdrant: &MockServer,
        files: Option<&MockServer>,
    ) -> (Result<StatusCode, (StatusCode, Json<Value>)>, usize, SeenAtRowDelete) {
        let service = QdrantService::with_base_url(&qdrant.uri());
        let bucket = files.map(bucket_at);
        let file = bucket.as_deref().map(|b| (b, KEY));
        let row_deletes = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(SeenAtRowDelete::default()));
        let (count, seen_in) = (row_deletes.clone(), seen.clone());
        let result = remove_source(&service, COLLECTION, file, "tenant_a", 7, || async move {
            count.fetch_add(1, Ordering::SeqCst);
            let at = SeenAtRowDelete {
                point_deletes: sent(qdrant, "POST").await.len(),
                file_deletes: match files {
                    Some(f) => sent(f, "DELETE").await.len(),
                    None => 0,
                },
            };
            *seen_in.lock().unwrap() = at;
            Ok(1)
        })
        .await;
        let at = *seen.lock().unwrap();
        (result, row_deletes.load(Ordering::SeqCst), at)
    }

    #[tokio::test]
    async fn deletes_the_points_then_the_file_then_the_row() {
        let (qdrant, files) = (fake_qdrant(200).await, fake_files(204).await);
        let (result, row_deletes, at_row) = remove_source_seven(&qdrant, Some(&files)).await;
        assert_eq!(result.map_err(|e| e.0), Ok(StatusCode::NO_CONTENT));
        assert_eq!(row_deletes, 1);
        assert_eq!(
            at_row,
            SeenAtRowDelete { point_deletes: 1, file_deletes: 1 },
            "the points and the file go before the row"
        );

        let point_delete = &sent(&qdrant, "POST").await[0];
        assert!(
            point_delete.url.query_pairs().any(|(k, v)| k == "wait" && v == "true"),
            "the point delete must wait until Qdrant has applied it: {}",
            point_delete.url
        );
        let filter: Value = serde_json::from_slice(&point_delete.body).unwrap();
        let text = filter.to_string();
        assert!(
            text.contains("\"tenant_id\"") && text.contains("tenant_a"),
            "the point delete must be limited to the tenant: {text}"
        );
        assert!(
            text.contains("\"source_id\"") && text.contains('7'),
            "the point delete must be limited to the source: {text}"
        );
    }

    #[tokio::test]
    async fn keeps_the_row_when_the_point_delete_fails() {
        let (qdrant, files) = (fake_qdrant(500).await, fake_files(204).await);
        let (result, row_deletes, _) = remove_source_seven(&qdrant, Some(&files)).await;
        assert_eq!(result.map_err(|e| e.0), Err(StatusCode::BAD_GATEWAY));
        assert_eq!(row_deletes, 0, "the row must stay so the delete can be repeated");
        assert!(sent(&files, "DELETE").await.is_empty(), "nothing after the failed step runs");
    }

    #[tokio::test]
    async fn keeps_the_row_when_the_file_delete_fails() {
        let (qdrant, files) = (fake_qdrant(200).await, fake_files(500).await);
        let (result, row_deletes, _) = remove_source_seven(&qdrant, Some(&files)).await;
        assert_eq!(result.map_err(|e| e.0), Err(StatusCode::BAD_GATEWAY));
        assert_eq!(row_deletes, 0, "the row must stay so the delete can be repeated");
    }

    #[tokio::test]
    async fn a_file_already_gone_still_lets_the_row_go() {
        let (qdrant, files) = (fake_qdrant(200).await, fake_files(404).await);
        let (result, row_deletes, _) = remove_source_seven(&qdrant, Some(&files)).await;
        assert_eq!(result.map_err(|e| e.0), Ok(StatusCode::NO_CONTENT));
        assert_eq!(row_deletes, 1);
    }

    #[tokio::test]
    async fn a_source_with_no_file_deletes_its_points_and_its_row() {
        let qdrant = fake_qdrant(200).await;
        let (result, row_deletes, at_row) = remove_source_seven(&qdrant, None).await;
        assert_eq!(result.map_err(|e| e.0), Ok(StatusCode::NO_CONTENT));
        assert_eq!(row_deletes, 1);
        assert_eq!(at_row.point_deletes, 1, "the points go before the row");
    }
}
