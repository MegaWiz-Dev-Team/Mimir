use axum::{
    extract::{Json, Path, State},
    http::HeaderMap,
    response::IntoResponse,
    routing::{delete, get, post},
    Router,
};
use tracing::{error, info};

use crate::routes::tenant::extract_tenant_id;
use mimir_core_ai::{
    qa_qc::indexer::run_indexer,
    services::{
        db::DbPool,
        qdrant::{PointOwner, QdrantService},
    },
};
use serde::Deserialize;

/// Batch embed texts via Heimdall /v1/embeddings (OpenAI-compatible)
pub async fn embed_texts(texts: &[String], model: &str) -> Result<Vec<Vec<f32>>, String> {
    // Heimdall handles all embedding batches uniformly
    let embed_base_url = std::env::var("HEIMDALL_API_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://host.docker.internal:8080/v1".to_string());
    let embed_url = format!("{}/embeddings", embed_base_url.trim_end_matches('/'));
    let api_key = std::env::var("HEIMDALL_API_KEY").unwrap_or_default();
    let client = reqwest::Client::new();

    let resp = client
        .post(&embed_url)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", api_key))
        .json(&serde_json::json!({
            "model": model,
            "input": texts,
        }))
        .send()
        .await
        .map_err(|e| format!("Embedding HTTP error: {}", e))?;

    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        return Err(format!("Embedding API error: {}", err));
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse embedding response: {}", e))?;

    let data = body["data"]
        .as_array()
        .ok_or("No 'data' array in response")?;
    let mut vectors = Vec::with_capacity(data.len());
    for item in data {
        let vec: Vec<f32> = item["embedding"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_f64().map(|f| f as f32))
                    .collect()
            })
            .unwrap_or_default();
        vectors.push(vec);
    }
    Ok(vectors)
}

#[derive(Deserialize)]
pub struct SearchRequest {
    query: String,
    limit: Option<usize>,
    tenant_id: Option<String>,
    show_expired: Option<bool>,
}

#[derive(Deserialize)]
pub struct QaBulkRequest {
    pub items: Vec<QaBulkItem>,
}

#[derive(Deserialize)]
pub struct QaBulkItem {
    pub question: String,
    pub answer: String,
    pub source_id: Option<i64>,
    pub metadata: Option<serde_json::Value>,
}

#[derive(Deserialize)]
pub struct EmbedChunksRequest {
    pub source_id: Option<i64>,
    pub collection: Option<String>,
}

pub fn vector_routes() -> Router<DbPool> {
    Router::new()
        .route("/stats", get(get_vector_stats))
        .route("/index", post(trigger_indexing))
        .route("/search", post(search_vectors))
        .route("/qa/bulk", post(bulk_index_qa))
        .route("/embed-chunks", post(embed_chunks))
        .route("/{id}", delete(delete_vector_handler))
}

async fn get_vector_stats(headers: HeaderMap, State(pool): State<DbPool>) -> impl IntoResponse {
    let collection_name = "source_chunks";
    let qdrant = QdrantService::new();
    let tenant_id = extract_tenant_id(&headers).to_string();

    // 1. Get Qdrant stats
    let qdrant_info = qdrant
        .get_collection_info(collection_name)
        .await
        .unwrap_or(serde_json::Value::Null);
    let qdrant_points = qdrant_info["result"]["points_count"].as_i64().unwrap_or(0);

    // 2. Count QA stats (tenant-scoped)
    let total_qa = sqlx::query("SELECT count(*) as count FROM qa_results WHERE tenant_id = ?")
        .bind(&tenant_id)
        .fetch_one(&pool)
        .await
        .map(|r| {
            use sqlx::Row;
            r.get::<i64, _>("count")
        })
        .unwrap_or(0);

    let indexed_qa = sqlx::query(
        "SELECT count(*) as count FROM qa_results WHERE tenant_id = ? AND indexed_at IS NOT NULL",
    )
    .bind(&tenant_id)
    .fetch_one(&pool)
    .await
    .map(|r| {
        use sqlx::Row;
        r.get::<i64, _>("count")
    })
    .unwrap_or(0);

    let pending_results: i64 = sqlx::query(
        "SELECT count(*) as count FROM qa_results \
         WHERE tenant_id = ? AND qc_scanned = 1 \
         AND id NOT IN (SELECT qa_id FROM qa_cluster_items) \
         AND indexed_at IS NULL",
    )
    .bind(&tenant_id)
    .fetch_one(&pool)
    .await
    .map(|r| {
        use sqlx::Row;
        r.get("count")
    })
    .unwrap_or(0);

    let pending_clusters: i64 = sqlx::query(
        "SELECT count(*) as count FROM qa_clusters \
         WHERE tenant_id = ? AND status != 'PENDING' \
         AND indexed_at IS NULL AND golden_answer IS NOT NULL",
    )
    .bind(&tenant_id)
    .fetch_one(&pool)
    .await
    .map(|r| {
        use sqlx::Row;
        r.get("count")
    })
    .unwrap_or(0);

    let pending_golden = pending_results + pending_clusters;

    let unscanned_raw: i64 = sqlx::query(
        "SELECT count(*) as count FROM qa_results WHERE tenant_id = ? AND qc_scanned = 0",
    )
    .bind(&tenant_id)
    .fetch_one(&pool)
    .await
    .map(|r| {
        use sqlx::Row;
        r.get("count")
    })
    .unwrap_or(0);

    let pending_cluster_items: i64 = sqlx::query(
        "SELECT count(*) as count FROM qa_results qr \
         JOIN qa_cluster_items ci ON qr.id = ci.qa_id \
         JOIN qa_clusters c ON ci.cluster_id = c.id \
         WHERE qr.tenant_id = ? AND c.status = 'PENDING'",
    )
    .bind(&tenant_id)
    .fetch_one(&pool)
    .await
    .map(|r| {
        use sqlx::Row;
        r.get("count")
    })
    .unwrap_or(0);

    // 3. Get chunk stats (tenant-scoped via source ownership)
    let total_chunks = sqlx::query(
        "SELECT count(*) as count FROM chunks c \
         JOIN data_sources ds ON c.source_id = ds.id \
         WHERE ds.tenant_id = ?",
    )
    .bind(&tenant_id)
    .fetch_one(&pool)
    .await
    .map(|r| {
        use sqlx::Row;
        r.get::<i64, _>("count")
    })
    .unwrap_or(0);

    let chunk_sync_pct = if total_chunks > 0 {
        ((qdrant_points as f64 / total_chunks as f64) * 100.0).min(100.0)
    } else {
        0.0
    };

    // 4. Get active status & potential error from tenant_configs.search_settings
    let settings_row = sqlx::query(
        r#"SELECT 
           CAST(COALESCE(JSON_UNQUOTE(JSON_EXTRACT(search_settings, '$.indexing_active')) = 'true', 0) AS SIGNED) as indexing_active,
           CAST(JSON_UNQUOTE(JSON_EXTRACT(search_settings, '$.indexing_error')) AS CHAR) as indexing_error
           FROM tenant_configs WHERE tenant_id = ?"#
    )
    .bind(&tenant_id)
    .fetch_optional(&pool)
    .await
    .unwrap_or(None);

    let (indexing_active, indexing_error): (i32, Option<String>) = if let Some(row) = settings_row {
        use sqlx::Row;
        // Depending on MariaDB version, CAST AS SIGNED might yield an i64 instead.
        let active_val: i32 = row.try_get("indexing_active").unwrap_or_else(|_| row.try_get::<i64, _>("indexing_active").unwrap_or(0) as i32);
        
        let err_val: Option<String> = row.try_get("indexing_error").unwrap_or_else(|_| {
            row.try_get::<Vec<u8>, _>("indexing_error").ok().and_then(|v| String::from_utf8(v).ok())
        });
        let err_val = err_val.filter(|s| s != "null" && s != "NULL" && !s.is_empty());
        
        (active_val, err_val)
    } else {
        (0, None)
    };

    Json(serde_json::json!({
        "qdrant": qdrant_info,
        "database": {
            "total_qa": total_qa,
            "indexed_qa": indexed_qa,
            "pending_golden": pending_golden,
            "unscanned_raw": unscanned_raw,
            "pending_cluster_items": pending_cluster_items,
            "total_chunks": total_chunks,
            "qdrant_points": qdrant_points,
            "chunk_sync_pct": chunk_sync_pct,
            "indexing_active": indexing_active == 1,
            "indexing_error": indexing_error

        }
    }))
}

async fn trigger_indexing(State(pool): State<DbPool>) -> impl IntoResponse {
    let qdrant = QdrantService::new();

    let pool_clone = pool.clone();
    tokio::spawn(async move {
        // Clear errors and set active
        let _ = sqlx::query("UPDATE tenant_configs SET search_settings = JSON_SET(COALESCE(search_settings, '{}'), '$.indexing_active', 'true', '$.indexing_error', null)")
           .execute(&pool_clone)
           .await;

        let result = run_indexer(&pool_clone, &qdrant, "golden_qa").await;
        
        if let Err(e) = result {
            error!("Background indexing failed: {}", e);
            let err_msg = e.to_string();
            let _ = sqlx::query("UPDATE tenant_configs SET search_settings = JSON_SET(search_settings, '$.indexing_active', 'false', '$.indexing_error', ?)")
               .bind(err_msg)
               .execute(&pool_clone)
               .await;
        } else {
            let _ = sqlx::query("UPDATE tenant_configs SET search_settings = JSON_SET(search_settings, '$.indexing_active', 'false', '$.indexing_error', null)")
               .execute(&pool_clone)
               .await;
        }
    });

    axum::http::StatusCode::ACCEPTED
}

async fn search_vectors(
    headers: HeaderMap,
    State(pool): State<DbPool>,
    Json(payload): Json<SearchRequest>,
) -> impl IntoResponse {
    let qdrant = QdrantService::new();
    let tenant_id = extract_tenant_id(&headers).to_string();

    // Resolve embedding model from tenant config
    let iam = mimir_core_ai::services::iam::IamService::new_with_env(pool.clone());
    let tenant_config = iam.get_tenant_config(&tenant_id).await.ok();
    let llm_config = tenant_config
        .as_ref()
        .and_then(|c| c.llm_config.as_ref())
        .map(|c| c.0.clone())
        .unwrap_or_default();
    let embed_slot = llm_config.resolve_slot("embedding", None, None);
    let embed_model_name = embed_slot.model;

    // Always use Heimdall for UI searches and background embeddings
    let embed_base_url = std::env::var("HEIMDALL_API_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://host.docker.internal:8080/v1".to_string());
    let embed_url = format!("{}/embeddings", embed_base_url.trim_end_matches('/'));

    // Call OpenAI-compatible /v1/embeddings endpoint via HTTP POST
    let client = reqwest::Client::new();
    let api_key = std::env::var("HEIMDALL_API_KEY").unwrap_or_default();

    let embed_response = client
        .post(&embed_url)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", api_key))
        .json(&serde_json::json!({
            "model": embed_model_name,
            "input": payload.query,
        }))
        .send()
        .await;

    let vector_f32: Vec<f32> = match embed_response {
        Ok(resp) => {
            if !resp.status().is_success() {
                let error_text = resp.text().await.unwrap_or_default();
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, 
                    Json(serde_json::json!({"error": format!("Embedding API error: {}", error_text)}))
                ).into_response();
            }
            match resp.json::<serde_json::Value>().await {
                Ok(body) => body["data"][0]["embedding"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_f64().map(|f| f as f32))
                            .collect()
                    })
                    .unwrap_or_default(),
                Err(e) => {
                    return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": format!("Failed to parse embedding response: {}", e)}))
                    ).into_response();
                }
            }
        }
        Err(e) => {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("Failed to call embedding API at {}: {}", embed_url, e)}))
            ).into_response();
        }
    };

    if vector_f32.is_empty() {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "Empty embedding vector returned"})),
        )
            .into_response();
    }

    let target_tenant = payload.tenant_id.unwrap_or(tenant_id);
    let show_expired = payload.show_expired.unwrap_or(false);

    // Wire search_settings from tenant config (Phase 2.1)
    let search_settings = tenant_config
        .as_ref()
        .and_then(|c| c.search_settings.as_ref())
        .map(|s| s.0.clone())
        .unwrap_or(serde_json::json!({}));
    let config_top_k = search_settings
        .get("top_k")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    let limit = payload.limit.or(config_top_k).unwrap_or(5);

    // Generate BM25 sparse vector from query for hybrid search
    let sparse = mimir_core_ai::services::bm25::text_to_sparse_vector(&payload.query);

    // Try hybrid search first (source_chunks with named vectors)
    match qdrant
        .search_hybrid(
            "source_chunks",
            vector_f32.clone(),
            &sparse,
            limit,
            &target_tenant,
        )
        .await
    {
        Ok(results) => Json(results).into_response(),
        Err(_) => {
            // Fallback to legacy dense-only search
            match qdrant
                .search(
                    "source_chunks",
                    vector_f32,
                    limit,
                    &target_tenant,
                    show_expired,
                )
                .await
            {
                Ok(results) => Json(results).into_response(),
                Err(e) => (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": e.to_string()})),
                )
                    .into_response(),
            }
        }
    }
}

async fn delete_vector_handler(
    headers: HeaderMap,
    State(_pool): State<DbPool>,
    Path(id): Path<u64>,
) -> impl IntoResponse {
    let tenant_id = extract_tenant_id(&headers).to_string();
    remove_tenant_point(&QdrantService::new(), "source_chunks", &tenant_id, id).await
}

/// Delete point `id` of `collection` when it belongs to `tenant_id`.
///
/// A point of another tenant, a point whose payload names no tenant and a
/// missing point all answer 404 and stay as they are; the answer never names
/// another tenant. The delete itself is limited to the tenant too, and waits
/// until Qdrant has applied it.
pub(crate) async fn remove_tenant_point(
    qdrant: &QdrantService,
    collection: &str,
    tenant_id: &str,
    id: u64,
) -> axum::response::Response {
    match qdrant.point_tenant(collection, id).await {
        Ok(Some(owner)) if owner == tenant_id => {}
        Ok(_) => {
            return (
                axum::http::StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "Point not found"})),
            )
                .into_response()
        }
        Err(e) => {
            error!("vector delete: could not read point {} in {}: {}", id, collection, e);
            return (
                axum::http::StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({"error": "Could not read the point; nothing was deleted"})),
            )
                .into_response();
        }
    }

    match qdrant.delete_tenant_point(collection, id, tenant_id).await {
        Ok(_) => (
            axum::http::StatusCode::OK,
            Json(serde_json::json!({"status": "success"})),
        )
            .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// POST /vector/qa/bulk — batch embed QA pairs and upsert into golden_qa
async fn bulk_index_qa(
    headers: HeaderMap,
    State(pool): State<DbPool>,
    Json(payload): Json<QaBulkRequest>,
) -> impl IntoResponse {
    let tenant_id = extract_tenant_id(&headers).to_string();
    let qdrant = QdrantService::new();

    // Resolve embedding model
    let iam = mimir_core_ai::services::iam::IamService::new_with_env(pool.clone());
    let tenant_config = iam.get_tenant_config(&tenant_id).await.ok();
    let llm_config = tenant_config
        .as_ref()
        .and_then(|c| c.llm_config.as_ref())
        .map(|c| c.0.clone())
        .unwrap_or_default();
    let embed_model = llm_config.resolve_slot("embedding", None, None).model;

    if payload.items.is_empty() {
        return Json(serde_json::json!({"inserted": 0, "error": null})).into_response();
    }

    // Batch embed questions (max 64 per batch)
    let batch_size = 64;
    let mut all_vectors: Vec<Vec<f32>> = Vec::new();
    for chunk in payload.items.chunks(batch_size) {
        let texts: Vec<String> = chunk.iter().map(|q| q.question.clone()).collect();
        match embed_texts(&texts, &embed_model).await {
            Ok(vecs) => all_vectors.extend(vecs),
            Err(e) => {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": e})),
                )
                    .into_response();
            }
        }
    }

    // Build Qdrant points
    let mut points = Vec::new();
    for (i, item) in payload.items.iter().enumerate() {
        let point_id = uuid::Uuid::new_v4().as_u128() as u64;
        points.push(serde_json::json!({
            "id": point_id,
            "vector": { "dense": all_vectors[i] },
            "payload": {
                "question": item.question,
                "answer": item.answer,
                "source_id": item.source_id,
                "tenant_id": tenant_id,
                "is_active": true,
                "indexed_at": chrono::Utc::now().to_rfc3339(),
            }
        }));
    }

    // Upsert in batches of 100
    let upsert_batch = 100;
    let mut inserted = 0;
    for chunk in points.chunks(upsert_batch) {
        let body = serde_json::json!({ "points": chunk });
        match qdrant.upsert_points("golden_qa", body).await {
            Ok(_) => inserted += chunk.len(),
            Err(e) => {
                error!("Qdrant upsert error: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"inserted": inserted, "error": e.to_string()})),
                )
                    .into_response();
            }
        }
    }

    info!(
        "✅ Indexed {} QA pairs into golden_qa for tenant {}",
        inserted, tenant_id
    );
    Json(serde_json::json!({"inserted": inserted, "error": null})).into_response()
}

/// POST /vector/embed-chunks — embed source chunks and upsert into source_chunks
async fn embed_chunks(
    headers: HeaderMap,
    State(pool): State<DbPool>,
    Json(payload): Json<EmbedChunksRequest>,
) -> impl IntoResponse {
    let tenant_id = extract_tenant_id(&headers).to_string();
    let qdrant = QdrantService::new();
    let collection = payload
        .collection
        .unwrap_or_else(|| "source_chunks".to_string());

    // Resolve embedding model
    let iam = mimir_core_ai::services::iam::IamService::new_with_env(pool.clone());
    let tenant_config = iam.get_tenant_config(&tenant_id).await.ok();
    let llm_config = tenant_config
        .as_ref()
        .and_then(|c| c.llm_config.as_ref())
        .map(|c| c.0.clone())
        .unwrap_or_default();
    let embed_model = llm_config.resolve_slot("embedding", None, None).model;

    // Fetch chunks from DB.
    //
    // The `chunks` table has no `tenant_id` column — tenant ownership is on
    // `data_sources`. Filter via JOIN. Previous code referenced a
    // non-existent `chunks.tenant_id` and used `unwrap_or_default()`, which
    // silently returned `Vec::new()` whenever MariaDB raised
    // ER_BAD_FIELD_ERROR — every embed-chunks call appeared to succeed with
    // zero chunks even when chunks were present.
    let chunks_result: Result<Vec<(i64, String, i64, String)>, sqlx::Error> = if let Some(sid) = payload.source_id {
        sqlx::query_as(
            "SELECT c.id, c.content, c.source_id, d.name \
             FROM chunks c JOIN data_sources d ON c.source_id = d.id \
             WHERE c.source_id = ? AND d.tenant_id = ?",
        )
        .bind(sid)
        .bind(&tenant_id)
        .fetch_all(&pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT c.id, c.content, c.source_id, d.name \
             FROM chunks c JOIN data_sources d ON c.source_id = d.id \
             WHERE d.tenant_id = ?",
        )
        .bind(&tenant_id)
        .fetch_all(&pool)
        .await
    };

    let chunks: Vec<EmbedChunk> = match chunks_result {
        Ok(rows) => rows
            .into_iter()
            .map(|(id, content, source_id, title)| EmbedChunk { id, content, source_id, title })
            .collect(),
        Err(e) => {
            error!("embed-chunks DB error (tenant={}): {}", tenant_id, e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "embedded": 0,
                    "error": format!("DB error: {}", e),
                })),
            )
                .into_response();
        }
    };

    if chunks.is_empty() {
        return Json(serde_json::json!({"embedded": 0, "message": "No chunks found"}))
            .into_response();
    }

    embed_and_upsert(&qdrant, &collection, &tenant_id, &chunks, |texts| {
        let model = embed_model.clone();
        async move { embed_texts(&texts, &model).await }
    })
    .await
}

/// Why a chunk write was refused before anything was written.
#[derive(Debug)]
pub enum OwnerCheckRefusal {
    /// These point ids already hold points of another tenant or source.
    Foreign(Vec<u64>),
    /// Qdrant could not be read, so the ids could not be checked.
    Unchecked(String),
}

/// How many refused ids a refusal lists; the count is always given.
const LISTED_IDS: usize = 50;

impl std::fmt::Display for OwnerCheckRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Foreign(ids) => {
                let listed: Vec<String> =
                    ids.iter().take(LISTED_IDS).map(|id| id.to_string()).collect();
                let more = if ids.len() > LISTED_IDS {
                    format!(" and {} more", ids.len() - LISTED_IDS)
                } else {
                    String::new()
                };
                write!(
                    f,
                    "{} point id(s) already hold a point of another tenant or source, \
                     so nothing was written: {}{}",
                    ids.len(),
                    listed.join(", "),
                    more
                )
            }
            Self::Unchecked(e) => write!(
                f,
                "could not check who owns the target point ids, so nothing was written: {}",
                e
            ),
        }
    }
}

/// Check that writing these chunks, given as (chunk id, source id), of
/// `tenant_id` into `collection` replaces no point of another tenant or
/// source. The point id of a chunk is its chunk id.
pub async fn check_chunk_point_owners(
    qdrant: &QdrantService,
    collection: &str,
    tenant_id: &str,
    chunks: impl IntoIterator<Item = (i64, i64)>,
) -> Result<(), OwnerCheckRefusal> {
    let wanted: Vec<(u64, PointOwner)> = chunks
        .into_iter()
        .map(|(chunk_id, source_id)| {
            let owner = PointOwner {
                tenant_id: tenant_id.to_string(),
                source_id,
            };
            (chunk_id as u64, owner)
        })
        .collect();
    match qdrant.foreign_point_ids(collection, &wanted).await {
        Ok(ids) if ids.is_empty() => Ok(()),
        Ok(ids) => Err(OwnerCheckRefusal::Foreign(ids)),
        Err(e) => Err(OwnerCheckRefusal::Unchecked(e.to_string())),
    }
}

/// Embed `chunks` (id, content, source_id) of `tenant_id` and upsert them into
/// `collection`, one point per chunk, the point id being the chunk id.
/// `embed` turns a batch of texts into one vector each.
/// A chunk to embed: its id (also its point id), text, source and the
/// source's name, which every point carries as its title.
#[derive(Debug, Clone)]
pub(crate) struct EmbedChunk {
    pub id: i64,
    pub content: String,
    pub source_id: i64,
    pub title: String,
}

/// The payload of a `source_chunks` point. Every writer of chunk points
/// builds it here, so no writer can leave the title out: search shows the
/// title to the model, and a chunk without one comes back as "Unknown".
pub(crate) fn chunk_point_payload(
    content: &str,
    chunk_id: i64,
    source_id: i64,
    tenant_id: &str,
    title: &str,
) -> serde_json::Value {
    serde_json::json!({
        "content": content,
        "chunk_id": chunk_id,
        "source_id": source_id,
        "tenant_id": tenant_id,
        "title": title,
        "is_active": true,
    })
}

async fn embed_and_upsert<E, Fut>(
    qdrant: &QdrantService,
    collection: &str,
    tenant_id: &str,
    chunks: &[EmbedChunk],
    embed: E,
) -> axum::response::Response
where
    E: Fn(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Vec<f32>>, String>>,
{
    // Check every id before embedding anything, and write nothing if one of
    // them holds a point of another tenant or source.
    let ids = chunks.iter().map(|c| (c.id, c.source_id));
    if let Err(refusal) = check_chunk_point_owners(qdrant, collection, tenant_id, ids).await {
        error!(
            "embed-chunks refused (tenant={}, collection={}): {}",
            tenant_id, collection, refusal
        );
        let (status, listed): (axum::http::StatusCode, Vec<u64>) = match &refusal {
            OwnerCheckRefusal::Foreign(ids) => (
                axum::http::StatusCode::CONFLICT,
                ids.iter().take(LISTED_IDS).copied().collect(),
            ),
            OwnerCheckRefusal::Unchecked(_) => (axum::http::StatusCode::BAD_GATEWAY, Vec::new()),
        };
        return (
            status,
            Json(serde_json::json!({
                "embedded": 0,
                "error": refusal.to_string(),
                "foreign_point_ids": listed,
            })),
        )
            .into_response();
    }

    // Batch embed
    let batch_size = 64;
    let mut all_vectors: Vec<Vec<f32>> = Vec::new();
    for chunk_batch in chunks.chunks(batch_size) {
        let texts: Vec<String> = chunk_batch
            .iter()
            .map(|c| c.content.clone())
            .collect();
        match embed(texts).await {
            Ok(vecs) => all_vectors.extend(vecs),
            Err(e) => {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": e, "embedded": all_vectors.len()})),
                )
                    .into_response();
            }
        }
    }

    // Build points
    let mut points = Vec::new();
    for (i, c) in chunks.iter().enumerate() {
        points.push(serde_json::json!({
            "id": c.id as u64,
            "vector": { "dense": all_vectors[i] },
            "payload": chunk_point_payload(&c.content, c.id, c.source_id, tenant_id, &c.title),
        }));
    }

    // Upsert in batches
    let mut embedded = 0;
    for batch in points.chunks(100) {
        let body = serde_json::json!({ "points": batch });
        match qdrant.upsert_points(collection, body).await {
            Ok(_) => embedded += batch.len(),
            Err(e) => {
                error!("Qdrant upsert error: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"embedded": embedded, "error": e.to_string()})),
                )
                    .into_response();
            }
        }
    }

    info!(
        "✅ Embedded {} chunks into {} for tenant {}",
        embedded, collection, tenant_id
    );
    Json(serde_json::json!({"embedded": embedded, "collection": collection})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };

    #[tokio::test]
    async fn test_vector_routes_build() {
        assert!(true);
    }

    // ── embed_and_upsert must not overwrite another owner's point ─────────
    //
    // The point id is the chunk id, and a Qdrant upsert replaces whatever
    // point holds an id. If the chunk counter ever falls below ids that old
    // points still use (a database restored from an older backup, points
    // left behind by a deleted source), an embed would silently replace
    // another tenant's or another source's point.

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const COLLECTION: &str = "chunks_under_test";

    fn point(id: u64, tenant: &str, source: i64) -> serde_json::Value {
        serde_json::json!({"id": id, "payload": {"tenant_id": tenant, "source_id": source}})
    }

    /// A Qdrant whose owner read answers `existing` with `read_status`, and
    /// which must receive exactly `upserts` upsert calls.
    async fn fake_qdrant(read_status: u16, existing: serde_json::Value, upserts: u64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/collections/{COLLECTION}/points")))
            .respond_with(
                ResponseTemplate::new(read_status)
                    .set_body_json(serde_json::json!({"result": existing, "status": "ok"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("/collections/{COLLECTION}/points")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"result": {"status": "completed"}, "status": "ok"})),
            )
            .expect(upserts)
            .mount(&server)
            .await;
        server
    }

    fn two_chunks() -> Vec<EmbedChunk> {
        [(10, "first"), (11, "second")]
            .into_iter()
            .map(|(id, text)| EmbedChunk {
                id,
                content: text.to_string(),
                source_id: 1,
                title: "Care guide 1".to_string(),
            })
            .collect()
    }

    #[tokio::test]
    async fn every_point_carries_its_source_title() {
        let server = fake_qdrant(200, serde_json::json!([]), 1).await;
        let (status, body, _) = embed_two_chunks(&server).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let upserts: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "PUT")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(upserts.len(), 1);
        let points = upserts[0]["points"].as_array().unwrap();
        assert_eq!(points.len(), 2);
        for p in points {
            assert_eq!(p["payload"]["title"], "Care guide 1", "point: {p}");
            assert_eq!(p["payload"]["tenant_id"], "tenant_a");
        }
    }

    #[test]
    fn chunk_payload_has_every_field_search_reads() {
        let p = chunk_point_payload("text", 5, 2, "tenant_a", "Doc two");
        assert_eq!(p["content"], "text");
        assert_eq!(p["chunk_id"], 5);
        assert_eq!(p["source_id"], 2);
        assert_eq!(p["tenant_id"], "tenant_a");
        assert_eq!(p["title"], "Doc two");
        assert_eq!(p["is_active"], true);
    }

    /// Embeds chunks 10 and 11 of tenant_a, source 1. Returns the status, the
    /// JSON body and how many times the embedder was called.
    async fn embed_two_chunks(server: &MockServer) -> (StatusCode, serde_json::Value, usize) {
        let qdrant = QdrantService::with_base_url(&server.uri());
        let chunks = two_chunks();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let resp = embed_and_upsert(&qdrant, COLLECTION, "tenant_a", &chunks, move |texts: Vec<String>| {
            counter.fetch_add(1, Ordering::SeqCst);
            async move { Ok::<_, String>(texts.iter().map(|_| vec![0.0_f32; 4]).collect()) }
        })
        .await;
        let status = resp.status();
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (status, body, calls.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn refuses_to_overwrite_a_point_of_another_source_and_writes_nothing() {
        // Chunk 10 is new, chunk 11's id holds a point of source 2.
        let server = fake_qdrant(200, serde_json::json!([point(11, "tenant_a", 2)]), 0).await;
        let (status, body, embed_calls) = embed_two_chunks(&server).await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        assert_eq!(body["embedded"], 0);
        assert_eq!(body["foreign_point_ids"], serde_json::json!([11]));
        assert_eq!(embed_calls, 0, "nothing is embedded once the check refuses");
    }

    #[tokio::test]
    async fn refuses_to_overwrite_a_point_of_another_tenant_without_naming_it() {
        let server = fake_qdrant(200, serde_json::json!([point(10, "tenant_b", 1)]), 0).await;
        let (status, body, _) = embed_two_chunks(&server).await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        assert_eq!(body["foreign_point_ids"], serde_json::json!([10]));
        assert!(
            !body.to_string().contains("tenant_b"),
            "the caller must not learn another tenant's id: {body}"
        );
    }

    #[tokio::test]
    async fn refuses_to_overwrite_a_point_with_no_readable_owner() {
        let server = fake_qdrant(200, serde_json::json!([{"id": 10, "payload": {}}]), 0).await;
        let (status, body, _) = embed_two_chunks(&server).await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        assert_eq!(body["foreign_point_ids"], serde_json::json!([10]));
    }

    #[tokio::test]
    async fn refuses_when_the_owner_check_cannot_read_qdrant() {
        let server = fake_qdrant(500, serde_json::json!(null), 0).await;
        let (status, body, embed_calls) = embed_two_chunks(&server).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "body: {body}");
        assert_eq!(body["embedded"], 0);
        assert_eq!(embed_calls, 0);
    }

    #[tokio::test]
    async fn re_embeds_its_own_source() {
        let existing = serde_json::json!([point(10, "tenant_a", 1), point(11, "tenant_a", 1)]);
        let server = fake_qdrant(200, existing, 1).await;
        let (status, body, _) = embed_two_chunks(&server).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["embedded"], 2);
    }

    #[tokio::test]
    async fn writes_ids_that_hold_no_point() {
        let server = fake_qdrant(200, serde_json::json!([]), 1).await;
        let (status, body, _) = embed_two_chunks(&server).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["embedded"], 2);
    }

    // ── DELETE /vector/{id} deletes only a point of the caller's tenant ───
    //
    // A point id is only a number, so any caller can name any point. The
    // delete must read the point's owner first and leave another tenant's
    // point exactly as it is.

    /// A Qdrant whose point read answers `existing` with `read_status`, and
    /// which must receive exactly `deletes` delete calls.
    async fn fake_qdrant_for_delete(
        read_status: u16,
        existing: serde_json::Value,
        deletes: u64,
    ) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/collections/{COLLECTION}/points")))
            .respond_with(
                ResponseTemplate::new(read_status)
                    .set_body_json(serde_json::json!({"result": existing, "status": "ok"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/collections/{COLLECTION}/points/delete")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"result": {"status": "completed"}, "status": "ok"})),
            )
            .expect(deletes)
            .mount(&server)
            .await;
        server
    }

    /// tenant_a deletes point 5. Returns the status and the JSON body.
    async fn delete_point_five(server: &MockServer) -> (StatusCode, serde_json::Value) {
        let qdrant = QdrantService::with_base_url(&server.uri());
        let resp = remove_tenant_point(&qdrant, COLLECTION, "tenant_a", 5).await;
        let status = resp.status();
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, body)
    }

    /// The delete requests the fake Qdrant received.
    async fn delete_requests(server: &MockServer) -> Vec<wiremock::Request> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.url.path().ends_with("/points/delete"))
            .collect()
    }

    #[tokio::test]
    async fn refuses_to_delete_a_point_of_another_tenant_and_leaves_it() {
        let server = fake_qdrant_for_delete(200, serde_json::json!([point(5, "tenant_b", 1)]), 0).await;
        let (status, body) = delete_point_five(&server).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
        assert!(delete_requests(&server).await.is_empty(), "another tenant's point was deleted");
        assert!(
            !body.to_string().contains("tenant_b"),
            "the caller must not learn another tenant's id: {body}"
        );
    }

    #[tokio::test]
    async fn deletes_its_own_point_scoped_to_the_tenant_and_waits() {
        let server = fake_qdrant_for_delete(200, serde_json::json!([point(5, "tenant_a", 1)]), 1).await;
        let (status, body) = delete_point_five(&server).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let sent = delete_requests(&server).await;
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].url.query_pairs().any(|(k, v)| k == "wait" && v == "true"),
            "the delete must wait until Qdrant has applied it: {}",
            sent[0].url
        );
        let filter: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
        let text = filter.to_string();
        assert!(
            text.contains("\"has_id\":[5]") && text.contains("\"tenant_id\"") && text.contains("tenant_a"),
            "the delete itself must name the point and the tenant: {text}"
        );
    }

    #[tokio::test]
    async fn a_missing_point_answers_404_and_deletes_nothing() {
        let server = fake_qdrant_for_delete(200, serde_json::json!([]), 0).await;
        let (status, body) = delete_point_five(&server).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    }

    #[tokio::test]
    async fn a_point_with_no_readable_tenant_is_not_deleted() {
        let server = fake_qdrant_for_delete(200, serde_json::json!([{"id": 5, "payload": {}}]), 0).await;
        let (status, body) = delete_point_five(&server).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    }

    #[tokio::test]
    async fn refuses_to_delete_when_the_owner_cannot_be_read() {
        let server = fake_qdrant_for_delete(500, serde_json::json!(null), 0).await;
        let (status, body) = delete_point_five(&server).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "body: {body}");
    }
}
