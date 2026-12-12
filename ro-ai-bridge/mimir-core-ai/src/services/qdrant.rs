use anyhow::Result;
use reqwest::Client;
use serde_json::json;
use std::collections::HashMap;
use std::env;
use tracing::info;

use crate::services::bm25::SparseVector;

#[derive(Clone)]
pub struct QdrantService {
    client: Client,
    base_url: String,
}

impl QdrantService {
    pub fn new() -> Self {
        let base_url = env::var("QDRANT_URL").unwrap_or_else(|_| {
            let host = env::var("QDRANT_HOST").unwrap_or_else(|_| "localhost".to_string());
            let port = env::var("QDRANT_PORT").unwrap_or_else(|_| "6333".to_string());
            if port.starts_with("tcp://") {
                // Handle Kubernetes automatic service port injection
                format!("http://{}:6333", host)
            } else {
                format!("http://{}:{}", host, port)
            }
        });

        Self::with_base_url(&base_url)
    }

    /// A service for the Qdrant at `base_url`, whatever the environment says.
    pub fn with_base_url(base_url: &str) -> Self {
        Self {
            client: Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    pub async fn init_collection(&self, collection_name: &str, vector_size: u64) -> Result<()> {
        info!("🔍 Checking Qdrant collection: {}", collection_name);

        // Check if exists
        let url = format!("{}/collections/{}", self.base_url, collection_name);
        let resp = self.client.get(&url).send().await?;

        if resp.status().is_success() {
            let info: serde_json::Value = resp.json().await?;
            let current_size = info
                .pointer("/result/config/params/vectors/dense/size")
                .or_else(|| info.pointer("/result/config/params/vectors/size"))
                .and_then(|v| v.as_u64());
            
            let has_sparse = info.pointer("/result/config/params/sparse_vectors/bm25").is_some();
            let is_named_dense = info.pointer("/result/config/params/vectors/dense/size").is_some();

            if let Some(size) = current_size {
                if size != vector_size || !has_sparse || !is_named_dense {
                    info!(
                        "⚠️ Schema mismatch in {}: found {}d (sparse={}, named={}), need {}d + sparse. Recreating...",
                        collection_name, size, has_sparse, is_named_dense, vector_size
                    );
                    self.delete_collection(collection_name).await?;
                    return self.create_collection(collection_name, vector_size).await;
                }
            }

            info!(
                "✅ Collection {} already exists and matches hybrid dimensions ({}d)",
                collection_name, vector_size
            );
            return Ok(());
        }

        self.create_collection(collection_name, vector_size).await
    }

    pub async fn delete_collection(&self, collection_name: &str) -> Result<()> {
        info!("🗑️ Deleting Qdrant collection: {}", collection_name);
        let url = format!("{}/collections/{}", self.base_url, collection_name);
        let resp = self.client.delete(&url).send().await?;

        if !resp.status().is_success() {
            // It's okay if it doesn't exist, but log error if other issues
            if resp.status() != 404 {
                let error = resp.text().await?;
                return Err(anyhow::anyhow!("Failed to delete collection: {}", error));
            }
        }
        Ok(())
    }

    async fn create_collection(&self, collection_name: &str, vector_size: u64) -> Result<()> {
        info!(
            "🏗️ Creating Qdrant collection: {} (hybrid: dense={}d + sparse bm25)",
            collection_name, vector_size
        );
        let create_url = format!("{}/collections/{}", self.base_url, collection_name);
        let body = json!({
            "vectors": {
                "dense": {
                    "size": vector_size,
                    "distance": "Cosine"
                }
            },
            "sparse_vectors": {
                "bm25": {
                    "modifier": "idf"
                }
            }
        });

        let create_resp = self.client.put(&create_url).json(&body).send().await?;

        if !create_resp.status().is_success() {
            let error = create_resp.text().await?;
            return Err(anyhow::anyhow!("Failed to create collection: {}", error));
        }

        info!(
            "✅ Collection {} created successfully (hybrid mode)",
            collection_name
        );
        Ok(())
    }

    pub async fn upsert_points(
        &self,
        collection_name: &str,
        points: serde_json::Value,
    ) -> Result<()> {
        let url = format!("{}/collections/{}/points?wait=true", self.base_url, collection_name);
        let resp = self.client.put(&url).json(&points).send().await?;

        if !resp.status().is_success() {
            let error = resp.text().await?;
            return Err(anyhow::anyhow!("Failed to upsert points: {}", error));
        }

        Ok(())
    }

    pub async fn get_collection_info(&self, collection_name: &str) -> Result<serde_json::Value> {
        let url = format!("{}/collections/{}", self.base_url, collection_name);
        let resp = self.client.get(&url).send().await?;

        if !resp.status().is_success() {
            let error = resp.text().await?;
            return Err(anyhow::anyhow!("Failed to get collection info: {}", error));
        }

        let body = resp.json().await?;
        Ok(body)
    }

    /// Dense-only search (legacy, used by wiki_qa)
    pub async fn search(
        &self,
        collection_name: &str,
        vector: Vec<f32>,
        limit: usize,
        tenant_id: &str,
        show_expired: bool,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/collections/{}/points/search",
            self.base_url, collection_name
        );

        let mut must_conditions =
            vec![json!({ "key": "tenant_id", "match": { "value": tenant_id } })];

        if !show_expired {
            must_conditions.push(json!({ "key": "is_active", "match": { "value": true } }));
        }

        let body = json!({
            "vector": {
                "name": "dense",
                "vector": vector,
            },
            "limit": limit,
            "with_payload": true,
            "filter": {
                "must": must_conditions
            }
        });

        let resp = self.client.post(&url).json(&body).send().await?;

        if !resp.status().is_success() {
            let error = resp.text().await?;
            return Err(anyhow::anyhow!("Failed to search vectors: {}", error));
        }

        let res = resp.json().await?;
        Ok(res)
    }

    /// Semantic clustering recommendation based on positive IDs
    pub async fn recommend(
        &self,
        collection_name: &str,
        positive_id: u64,
        limit: usize,
        tenant_id: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/collections/{}/points/recommend",
            self.base_url, collection_name
        );

        let must_conditions = vec![json!({ "key": "tenant_id", "match": { "value": tenant_id } })];

        let body = json!({
            "positive": [positive_id],
            "using": "dense",
            "limit": limit,
            "with_payload": true,
            "filter": {
                "must": must_conditions
            }
        });

        let resp = self.client.post(&url).json(&body).send().await?;

        if !resp.status().is_success() {
            let error = resp.text().await?;
            return Err(anyhow::anyhow!("Failed to recommend points: {}", error));
        }

        let res = resp.json().await?;
        Ok(res)
    }

    /// Hybrid search using dense + sparse vectors with Reciprocal Rank Fusion (RRF).
    /// Uses Qdrant's /points/query endpoint with prefetch + fusion.
    /// Optionally filters by source_ids at Qdrant level for efficient retrieval.
    pub async fn search_hybrid(
        &self,
        collection_name: &str,
        dense_vector: Vec<f32>,
        sparse_vector: &SparseVector,
        limit: usize,
        tenant_id: &str,
    ) -> Result<serde_json::Value> {
        self.search_hybrid_filtered(collection_name, dense_vector, sparse_vector, limit, tenant_id, None, 0.7).await
    }

    pub async fn search_hybrid_filtered(
        &self,
        collection_name: &str,
        dense_vector: Vec<f32>,
        sparse_vector: &SparseVector,
        limit: usize,
        tenant_id: &str,
        source_ids: Option<&[i64]>,
        alpha: f64,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/collections/{}/points/query",
            self.base_url, collection_name
        );

        // Tenant layer filter: global (tenant_id IS NULL) OR tenant-specific.
        // Global documents have no tenant_id and no is_active — both conditions are optional for them.
        let tenant_filter = json!({
            "should": [
                { "is_null": { "key": "tenant_id" } },
                { "key": "tenant_id", "match": { "value": tenant_id } }
            ]
        });
        let active_filter = json!({
            "should": [
                { "is_null": { "key": "is_active" } },
                { "key": "is_active", "match": { "value": true } }
            ]
        });
        let mut must_conditions = vec![tenant_filter, active_filter];
        if let Some(ids) = source_ids {
            if !ids.is_empty() {
                must_conditions.push(json!({
                    "key": "source_id",
                    "match": { "any": ids }
                }));
            }
        }
        let filter = json!({ "must": must_conditions });

        let base_limit = (limit * 3) as f64;
        let dense_limit = (base_limit * alpha).ceil() as usize;
        let sparse_limit = (base_limit * (1.0 - alpha)).ceil() as usize;

        let body = json!({
            "prefetch": [
                {
                    "query": dense_vector,
                    "using": "dense",
                    "limit": dense_limit,
                    "filter": filter.clone(),
                },
                {
                    "query": {
                        "indices": sparse_vector.indices,
                        "values": sparse_vector.values,
                    },
                    "using": "bm25",
                    "limit": sparse_limit,
                    "filter": filter,
                }
            ],
            "query": { "fusion": "rrf" },
            "limit": limit,
            "with_payload": true,
        });

        let resp = self.client.post(&url).json(&body).send().await?;

        if !resp.status().is_success() {
            let error = resp.text().await?;
            return Err(anyhow::anyhow!("Hybrid search failed: {}", error));
        }

        let res = resp.json().await?;
        Ok(res)
    }

    /// Delete point `point_id`, waiting until Qdrant has applied the delete.
    pub async fn delete_point(&self, collection_name: &str, point_id: u64) -> Result<()> {
        let url = format!(
            "{}/collections/{}/points/delete?wait=true",
            self.base_url, collection_name
        );
        let body = json!({
            "points": [point_id]
        });

        let resp = self.client.post(&url).json(&body).send().await?;

        if !resp.status().is_success() {
            let error = resp.text().await?;
            return Err(anyhow::anyhow!("Failed to delete point: {}", error));
        }

        Ok(())
    }

    /// The tenant named in the payload of point `point_id`. `None` when the
    /// id holds no point, the collection does not exist, or the payload
    /// names no tenant.
    pub async fn point_tenant(&self, collection_name: &str, point_id: u64) -> Result<Option<String>> {
        let url = format!("{}/collections/{}/points", self.base_url, collection_name);
        let body = json!({
            "ids": [point_id],
            "with_payload": ["tenant_id"],
            "with_vector": false,
        });
        let resp = self.client.post(&url).json(&body).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let error = resp.text().await.unwrap_or_default();
            return Err(anyhow::anyhow!("Failed to read point {} ({}): {}", point_id, status, error));
        }
        let found: serde_json::Value = resp.json().await?;
        let points = found["result"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Point read: Qdrant sent no result list"))?;
        Ok(points
            .iter()
            .find(|p| p["id"].as_u64() == Some(point_id))
            .and_then(|p| p["payload"]["tenant_id"].as_str())
            .map(str::to_string))
    }

    /// Delete point `point_id` only if its payload names `tenant_id`, waiting
    /// until Qdrant has applied the delete. A point of another tenant stays.
    pub async fn delete_tenant_point(
        &self,
        collection_name: &str,
        point_id: u64,
        tenant_id: &str,
    ) -> Result<()> {
        self.delete_by_filter(
            collection_name,
            json!({
                "must": [
                    {"has_id": [point_id]},
                    {"key": "tenant_id", "match": {"value": tenant_id}},
                ]
            }),
        )
        .await
    }

    /// Delete every point of source `source_id` of tenant `tenant_id`,
    /// waiting until Qdrant has applied the delete. Older points may hold the
    /// source id as text, so both forms match. A collection that does not
    /// exist holds no points.
    pub async fn delete_source_points(
        &self,
        collection_name: &str,
        tenant_id: &str,
        source_id: i64,
    ) -> Result<()> {
        self.delete_by_filter(
            collection_name,
            json!({
                "must": [{"key": "tenant_id", "match": {"value": tenant_id}}],
                "should": [
                    {"key": "source_id", "match": {"value": source_id}},
                    {"key": "source_id", "match": {"value": source_id.to_string()}},
                ]
            }),
        )
        .await
    }

    async fn delete_by_filter(&self, collection_name: &str, filter: serde_json::Value) -> Result<()> {
        let url = format!(
            "{}/collections/{}/points/delete?wait=true",
            self.base_url, collection_name
        );
        let resp = self.client.post(&url).json(&json!({ "filter": filter })).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let error = resp.text().await.unwrap_or_default();
            return Err(anyhow::anyhow!("Failed to delete points ({}): {}", status, error));
        }
        Ok(())
    }

    /// The ids among `wanted` that already hold a point of another owner.
    ///
    /// An upsert replaces whatever point holds an id, whoever it belongs to,
    /// so a writer calls this first and writes nothing while the answer is
    /// not empty. An id with no point is free, and a point of the same tenant
    /// and source is a re-embed. A point whose payload names no readable
    /// owner counts as another owner's. A collection that does not exist
    /// holds no points.
    pub async fn foreign_point_ids(
        &self,
        collection_name: &str,
        wanted: &[(u64, PointOwner)],
    ) -> Result<Vec<u64>> {
        let url = format!("{}/collections/{}/points", self.base_url, collection_name);
        let mut foreign = Vec::new();
        for batch in wanted.chunks(OWNER_CHECK_BATCH) {
            let ids: Vec<u64> = batch.iter().map(|(id, _)| *id).collect();
            let body = json!({
                "ids": ids,
                "with_payload": ["tenant_id", "source_id"],
                "with_vector": false,
            });
            let resp = self.client.post(&url).json(&body).send().await?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                continue;
            }
            if !resp.status().is_success() {
                let status = resp.status();
                let error = resp.text().await.unwrap_or_default();
                return Err(anyhow::anyhow!(
                    "Failed to read points for the owner check ({}): {}",
                    status,
                    error
                ));
            }
            let found: serde_json::Value = resp.json().await?;
            let points = found["result"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("Owner check: Qdrant sent no result list"))?;
            let expected: HashMap<u64, &PointOwner> =
                batch.iter().map(|(id, owner)| (*id, owner)).collect();
            for point in points {
                let Some(id) = point["id"].as_u64() else {
                    continue;
                };
                let Some(owner) = expected.get(&id) else {
                    continue;
                };
                if point_owner(&point["payload"]).as_ref() != Some(*owner) {
                    foreign.push(id);
                }
            }
        }
        foreign.sort_unstable();
        foreign.dedup();
        Ok(foreign)
    }
}

/// The tenant and source a point in a chunk collection belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointOwner {
    pub tenant_id: String,
    pub source_id: i64,
}

/// How many ids one owner-check request asks Qdrant for.
pub const OWNER_CHECK_BATCH: usize = 500;

/// The owner a point's payload names, if it names one readably.
fn point_owner(payload: &serde_json::Value) -> Option<PointOwner> {
    let tenant_id = payload.get("tenant_id")?.as_str()?.to_string();
    let source = payload.get("source_id")?;
    let source_id = source
        .as_i64()
        .or_else(|| source.as_str().and_then(|s| s.trim().parse().ok()))?;
    Some(PointOwner {
        tenant_id,
        source_id,
    })
}
