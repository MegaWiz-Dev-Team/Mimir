//! Oum Oum (อุ้มอุ้ม) — Mega Care's nurse agent for the NeckCheck kiosk.
//!
//!   POST /api/v1/oumoum/ask        screen O7: a question → a checked card
//!   GET  /api/v1/oumoum/starters   screen O7: the first question buttons
//!   POST /api/v1/oumoum/recommend  screen O6: packages by fixed rules
//!   POST /api/v1/oumoum/handoff    screen O6: score → Mega Care, a QR for the result
//!   GET  /api/v1/oumoum/speech     the ready-made clips of Oum Oum speaking
//!   GET  /api/v1/oumoum/speech/{file}  one clip (only files in the index)
//!
//! Contract: mimir-skills/oumoum-*/ (agreed with the product owner and the kiosk,
//! 6 Dec 2026). Logic lives in the `mimir-oumoum` crate; this file is the
//! glue: the kiosk key, the Heimdall call, the admin-portal calls, timeouts.
//!
//! Every reply is a ToolResult; read its `status`, not only the HTTP code.
//! The question a person asks is never logged or stored; the log line holds
//! the kind of answer, how it was reached, the card id and the latency.
//!
//! Env:
//!   OUMOUM_API_KEY_SHA256  ";"-separated sha256 hex of the kiosk keys.
//!                          Unset = every request is refused (503).
//!   OUMOUM_DATA_DIR        kb.json + chunk snapshots (outside the repo).
//!   HEIMDALL_API_URL, HEIMDALL_API_KEY, OUMOUM_MODEL (default gemma-4-26b)
//!   OUMOUM_PORTAL_URL      Mega Care admin backend base URL.
//!   OUMOUM_PORTAL_KEY      Mimir's key for it, sent as X-Api-Key. Unset = no call.
//!   OUMOUM_BOOKING_URL     plain LIFF booking link, used when a handoff fails.
//!   OUMOUM_SPEECH_DIR      index.json + clips of the 3D Oum Oum (outside the
//!                          repo). Unset or broken = replies carry no `speech`
//!                          and the kiosk speaks the text itself.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::{
    body::Bytes,
    extract::{Path as UrlPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use mimir_core_ai::services::db::DbPool;
use mimir_oumoum::{
    ask::{self, AskRequest, Step},
    cards::{self, CardStore, ChunkFile, ChunkTexts, KbFile},
    envelope::{Status, ToolResult},
    handoff::{self, HandoffBody, HandoffRequest},
    matcher::{self, Message},
    recommend::{self, Package, RecommendRequest},
    screening::{self, ScreeningReceipt, ScreeningRequest},
    speech::{ClipIndex, SpeechRef},
    InputError, TENANT,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tracing::{info, warn};

pub const TOOL_ASK: &str = "oumoum_ask";
pub const TOOL_STARTERS: &str = "oumoum_starters";
pub const TOOL_RECOMMEND: &str = "oumoum_recommend";
pub const TOOL_HANDOFF: &str = "oumoum_handoff";
pub const TOOL_SCREENING: &str = "oumoum_screening";
pub const TOOL_WARM: &str = "oumoum_warm";
pub const TOOL_SPEECH: &str = "oumoum_speech";

/// The kiosk gives up at 8 s; answer before it does.
pub const MODEL_TIMEOUT: Duration = Duration::from_millis(7_500);
pub const PORTAL_TIMEOUT: Duration = Duration::from_millis(2_500);
/// Storing or deleting a record is off the speaking path: 4 s per attempt,
/// one retry when the outcome is unknown (the kiosk allows 10 s).
pub const RECORD_TIMEOUT: Duration = Duration::from_millis(4_000);
pub const RECORD_RETRY_AFTER: Duration = Duration::from_millis(300);
pub const PACKAGES_TTL: Duration = Duration::from_secs(300);
/// The admin runs on Cloud Run with no warm instance; a cold start took
/// ~24 s (dev, 7 Dec 2026). The warm-up waits that out in the background.
pub const WARM_TIMEOUT: Duration = Duration::from_secs(45);

// ── outside calls, behind traits so tests use fakes ─────────────────────

#[async_trait]
pub trait Model: Send + Sync {
    /// The model's raw reply to these messages.
    async fn complete(&self, messages: &[Message]) -> anyhow::Result<String>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffAck {
    #[serde(rename = "ref")]
    pub reference: String,
    pub booking_url: String,
    pub expires_at: Option<String>,
}

/// Why an admin call did not succeed. The difference matters to the kiosk:
/// after `Refused` nothing was stored; after `Unknown` it may have been.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalError {
    /// The admin answered and did not do it (a 4xx or its 503 "not
    /// configured"), or Mimir sent nothing at all.
    Refused { status: u16, detail: String },
    /// No usable answer: timeout, connection error, other 5xx.
    Unknown(String),
}

impl std::fmt::Display for PortalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PortalError::Refused { status, .. } => write!(f, "admin refused ({status})"),
            PortalError::Unknown(why) => write!(f, "no answer from admin: {why}"),
        }
    }
}

pub type PortalResult<T> = Result<T, PortalError>;

/// The Mega Care admin backend, as Mimir uses it (admin API contract).
#[async_trait]
pub trait Portal: Send + Sync {
    /// Active service packages.
    async fn packages(&self) -> anyhow::Result<Vec<Package>>;
    /// Store a consenting person's screening; same submission_id = same record.
    async fn create_screening(&self, req: &ScreeningRequest) -> PortalResult<ScreeningReceipt>;
    /// Delete a record; `false` = it was already gone.
    async fn delete_screening(&self, record_id: &str) -> PortalResult<bool>;
    /// Delete by submission id, for a kiosk that lost the record id (spec
    /// v1.4 item 2a). With no submission yet the admin leaves a tombstone,
    /// so a POST arriving later gets 410. `true` = a live record went.
    async fn delete_submission(&self, submission_id: &str) -> PortalResult<bool>;
    /// A 24 h ref on the record and the LIFF link the QR code opens.
    async fn handoff(&self, record_id: &str, body: &HandoffBody) -> PortalResult<HandoffAck>;
}

/// Heimdall's OpenAI-compatible chat endpoint.
pub struct Heimdall {
    http: reqwest::Client,
    url: String,
    key: Option<String>,
    model: String,
}

#[async_trait]
impl Model for Heimdall {
    async fn complete(&self, messages: &[Message]) -> anyhow::Result<String> {
        let body = json!({
            "model": self.model,
            "messages": messages,
            "max_tokens": matcher::MAX_TOKENS,
            "temperature": 0.0,
            "stream": false,
        });
        let mut req = self.http.post(&self.url).json(&body);
        if let Some(k) = &self.key {
            req = req.bearer_auth(k);
        }
        let v: Value = req.send().await?.error_for_status()?.json().await?;
        v["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("no choices[0].message.content in the reply"))
    }
}

/// The Mega Care admin backend (admin API contract, agreed with Mega Care
/// center 6 Dec 2026). Every call carries `X-Api-Key`; without a key or a
/// base URL nothing is sent.
pub struct MegaCarePortal {
    http: reqwest::Client,
    base_url: Option<String>,
    key: Option<String>,
}

impl MegaCarePortal {
    pub fn new(http: reqwest::Client, base_url: Option<String>, key: Option<String>) -> Self {
        Self { http, base_url, key }
    }

    /// A request with the key, or `Refused` without sending when Mimir has
    /// no URL or key.
    fn request(&self, method: reqwest::Method, path: &str) -> PortalResult<reqwest::RequestBuilder> {
        let missing = |what: &str| PortalError::Refused { status: 503, detail: format!("{what} not set") };
        let base = self.base_url.as_deref().ok_or_else(|| missing("OUMOUM_PORTAL_URL"))?;
        let key = self.key.as_deref().ok_or_else(|| missing("OUMOUM_PORTAL_KEY"))?;
        Ok(self
            .http
            .request(method, format!("{}{path}", base.trim_end_matches('/')))
            .header("X-Api-Key", key))
    }

    /// Send and read a 2xx JSON reply. A 4xx, or the admin's 503 "not
    /// configured", is `Refused`; anything else that fails is `Unknown`.
    async fn send<T: serde::de::DeserializeOwned>(&self, req: reqwest::RequestBuilder) -> PortalResult<T> {
        let res = req.send().await.map_err(|e| PortalError::Unknown(e.to_string()))?;
        let status = res.status();
        if status.is_success() {
            return res.json().await.map_err(|e| PortalError::Unknown(format!("unreadable reply: {e}")));
        }
        let detail: String = res.text().await.unwrap_or_default().chars().take(500).collect();
        if status.is_client_error() || status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            Err(PortalError::Refused { status: status.as_u16(), detail })
        } else {
            Err(PortalError::Unknown(format!("HTTP {status}")))
        }
    }
}

#[async_trait]
impl Portal for MegaCarePortal {
    async fn packages(&self) -> anyhow::Result<Vec<Package>> {
        let req = self.request(reqwest::Method::GET, "/api/v1/oumoum/packages").map_err(|e| match e {
            PortalError::Refused { detail, .. } => anyhow::anyhow!("{detail}"),
            other => anyhow::anyhow!("{other}"),
        })?;
        self.send(req).await.map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn create_screening(&self, req: &ScreeningRequest) -> PortalResult<ScreeningReceipt> {
        let r = self.request(reqwest::Method::POST, "/api/v1/oumoum/screenings")?.json(req);
        self.send(r).await
    }

    async fn delete_screening(&self, record_id: &str) -> PortalResult<bool> {
        #[derive(Deserialize)]
        struct Deleted {
            deleted: bool,
        }
        let r = self.request(reqwest::Method::DELETE, &format!("/api/v1/oumoum/screenings/{record_id}"))?;
        self.send::<Deleted>(r).await.map(|d| d.deleted)
    }

    async fn delete_submission(&self, submission_id: &str) -> PortalResult<bool> {
        #[derive(Deserialize)]
        struct Deleted {
            deleted: bool,
        }
        let r = self.request(reqwest::Method::DELETE, &format!("/api/v1/oumoum/submissions/{submission_id}"))?;
        self.send::<Deleted>(r).await.map(|d| d.deleted)
    }

    async fn handoff(&self, record_id: &str, body: &HandoffBody) -> PortalResult<HandoffAck> {
        let r = self
            .request(reqwest::Method::POST, &format!("/api/v1/oumoum/screenings/{record_id}/handoff"))?
            .json(body);
        self.send(r).await
    }
}

/// Heimdall's chat endpoint. HEIMDALL_API_URL is set both with `/v1` (the
/// cluster manifest, most Mimir routes) and without it (llm_provider); take
/// either.
fn chat_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

// ── what the knowledge catalog shows ────────────────────────────────────

/// Whether the card set loaded, for the row in /api/v1/knowledge/shared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbStatus {
    pub kb_version: Option<String>,
    pub cards: usize,
    pub error: Option<String>,
}

impl KbStatus {
    pub fn of(store: &Result<Arc<CardStore>, String>) -> Self {
        match store {
            Ok(s) => Self { kb_version: Some(s.kb_version().to_string()), cards: s.cards().len(), error: None },
            Err(e) => Self { kb_version: None, cards: 0, error: Some(e.clone()) },
        }
    }

    /// `active` with cards loaded, else `degraded` (set refused) or
    /// `pending_data` (no data dir configured).
    pub fn lifecycle(&self) -> &'static str {
        match &self.error {
            None => "active",
            Some(e) if e.contains("OUMOUM_DATA_DIR not set") => "pending_data",
            Some(_) => "degraded",
        }
    }
}

static KB_STATUS: std::sync::OnceLock<KbStatus> = std::sync::OnceLock::new();

/// The card set as the running server loaded it; `None` before the routes
/// are built.
pub fn kb_status() -> Option<&'static KbStatus> {
    KB_STATUS.get()
}

// ── state ───────────────────────────────────────────────────────────────

pub struct Oumoum {
    key_hashes: Vec<[u8; 32]>,
    store: Result<Arc<CardStore>, String>,
    model: Arc<dyn Model>,
    portal: Arc<dyn Portal>,
    booking_url: Option<String>,
    packages: Mutex<Option<CachedPackages>>,
    model_timeout: Duration,
    /// A warm-up read of the packages is running.
    warming: std::sync::atomic::AtomicBool,
    /// Ready-made clips and the folder they are in.
    speech: Option<(Arc<ClipIndex>, PathBuf)>,
}

struct CachedPackages {
    list: Vec<Package>,
    read_at: DateTime<Utc>,
    fetched: Instant,
}

enum Packages {
    Fresh(Vec<Package>, DateTime<Utc>),
    Stale(Vec<Package>, DateTime<Utc>),
    Unavailable,
}

impl Oumoum {
    pub fn new(
        key_hashes: Vec<[u8; 32]>,
        store: Result<CardStore, String>,
        model: Arc<dyn Model>,
        portal: Arc<dyn Portal>,
        booking_url: Option<String>,
    ) -> Self {
        Self {
            key_hashes,
            store: store.map(Arc::new),
            model,
            portal,
            booking_url,
            packages: Mutex::new(None),
            model_timeout: MODEL_TIMEOUT,
            warming: std::sync::atomic::AtomicBool::new(false),
            speech: None,
        }
    }

    pub fn with_speech(mut self, index: ClipIndex, dir: PathBuf) -> Self {
        self.speech = Some((Arc::new(index), dir));
        self
    }

    /// The clip of this exact line, if one was made.
    fn speech_for(&self, text: &str) -> Option<SpeechRef> {
        self.speech.as_ref().and_then(|(ix, _)| ix.for_text(text))
    }

    pub fn with_model_timeout(mut self, d: Duration) -> Self {
        self.model_timeout = d;
        self
    }

    pub fn from_env() -> Self {
        let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let key_hashes = parse_key_hashes(&env("OUMOUM_API_KEY_SHA256").unwrap_or_default());
        if key_hashes.is_empty() {
            warn!("oumoum: OUMOUM_API_KEY_SHA256 unset or invalid; every request will be refused");
        }
        let store = match env("OUMOUM_DATA_DIR") {
            Some(dir) => load_store(Path::new(&dir)),
            None => Err("OUMOUM_DATA_DIR not set".to_string()),
        };
        match &store {
            Ok(s) => info!(kb_version = s.kb_version(), cards = s.cards().len(), "oumoum: knowledge cards loaded"),
            Err(e) => warn!("oumoum: knowledge cards not loaded: {e}"),
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .unwrap_or_default();
        let base = env("HEIMDALL_API_URL").unwrap_or_else(|| "http://localhost:3000".into());
        let model = Heimdall {
            http: http.clone(),
            url: chat_url(&base),
            key: env("HEIMDALL_API_KEY"),
            model: env("OUMOUM_MODEL").unwrap_or_else(|| matcher::MODEL.into()),
        };
        let portal = MegaCarePortal::new(http, env("OUMOUM_PORTAL_URL"), env("OUMOUM_PORTAL_KEY"));
        let me = Self::new(key_hashes, store, Arc::new(model), Arc::new(portal), env("OUMOUM_BOOKING_URL"));
        let Some(dir) = env("OUMOUM_SPEECH_DIR").map(PathBuf::from) else {
            return me;
        };
        match load_speech(&dir) {
            Ok((ix, dropped)) => {
                for d in &dropped {
                    warn!("oumoum: speech clip dropped: {d}");
                }
                info!(clips = ix.len(), dropped = dropped.len(), voice = ix.voice(), "oumoum: speech clips loaded");
                me.with_speech(ix, dir)
            }
            Err(e) => {
                warn!("oumoum: speech clips not loaded: {e}");
                me
            }
        }
    }

    fn authorize(&self, tool: &'static str, headers: &HeaderMap) -> Result<(), Response> {
        if self.key_hashes.is_empty() {
            return Err(reply(StatusCode::SERVICE_UNAVAILABLE, ToolResult::error(tool, "oumoum is not configured")));
        }
        let tenant = headers.get("x-tenant-id").and_then(|v| v.to_str().ok()).unwrap_or("");
        if tenant != TENANT {
            return Err(reply(StatusCode::FORBIDDEN, ToolResult::error(tool, "X-Tenant-Id must be megacare")));
        }
        let token = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let known = !token.is_empty() && self.key_hashes.iter().any(|h| same(h, &digest));
        if known {
            Ok(())
        } else {
            Err(reply(StatusCode::UNAUTHORIZED, ToolResult::error(tool, "unknown kiosk key")))
        }
    }

    fn store(&self, tool: &'static str) -> Result<Arc<CardStore>, Response> {
        self.store.clone().map_err(|_| {
            reply(StatusCode::SERVICE_UNAVAILABLE, ToolResult::error(tool, "knowledge cards are not loaded"))
        })
    }

    /// Start reading the packages in the background, with a timeout long
    /// enough for the admin to cold-start, so the screening and prices a
    /// few minutes later find it awake. Never waits on the admin.
    async fn warm(self: &Arc<Self>) -> &'static str {
        use std::sync::atomic::Ordering;
        let fresh = self.packages.lock().await.as_ref().is_some_and(|c| c.fetched.elapsed() < PACKAGES_TTL);
        if fresh {
            return "fresh";
        }
        if self.warming.swap(true, Ordering::SeqCst) {
            return "in_progress";
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let t0 = Instant::now();
            // The cache lock is not held while the admin starts up.
            match tokio::time::timeout(WARM_TIMEOUT, me.portal.packages()).await {
                Ok(Ok(list)) => {
                    *me.packages.lock().await = Some(CachedPackages { list, read_at: Utc::now(), fetched: Instant::now() });
                    info!(latency_ms = ms(t0), "oumoum warm-up: admin answered, packages cached");
                }
                Ok(Err(e)) => warn!(latency_ms = ms(t0), "oumoum warm-up failed: {e}"),
                Err(_) => warn!(latency_ms = ms(t0), "oumoum warm-up timed out"),
            }
            me.warming.store(false, Ordering::SeqCst);
        });
        "started"
    }

    async fn packages(&self) -> Packages {
        let mut cache = self.packages.lock().await;
        if let Some(c) = cache.as_ref().filter(|c| c.fetched.elapsed() < PACKAGES_TTL) {
            return Packages::Fresh(c.list.clone(), c.read_at);
        }
        match tokio::time::timeout(PORTAL_TIMEOUT, self.portal.packages()).await {
            Ok(Ok(list)) => {
                let read_at = Utc::now();
                *cache = Some(CachedPackages { list: list.clone(), read_at, fetched: Instant::now() });
                Packages::Fresh(list, read_at)
            }
            outcome => {
                let why = match outcome {
                    Ok(Err(e)) => e.to_string(),
                    _ => "timed out".to_string(),
                };
                warn!("oumoum: could not read packages from the admin portal: {why}");
                match cache.as_ref() {
                    Some(c) => Packages::Stale(c.list.clone(), c.read_at),
                    None => Packages::Unavailable,
                }
            }
        }
    }
}

/// `a;b;c` of 64-hex sha256 digests. Anything malformed is dropped.
pub fn parse_key_hashes(s: &str) -> Vec<[u8; 32]> {
    s.split(';')
        .map(str::trim)
        .filter_map(|h| {
            if h.len() != 64 {
                return None;
            }
            let mut out = [0u8; 32];
            for (i, pair) in h.as_bytes().chunks(2).enumerate() {
                let s = std::str::from_utf8(pair).ok()?;
                out[i] = u8::from_str_radix(s, 16).ok()?;
            }
            Some(out)
        })
        .collect()
}

/// Constant-time compare of two digests.
fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Read kb.json and the chunk snapshots it names, then check the set.
pub fn load_store(dir: &Path) -> Result<CardStore, String> {
    let read = |rel: &str| -> Result<String, String> {
        let p = Path::new(rel);
        if p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("{rel}: must be a path inside OUMOUM_DATA_DIR"));
        }
        std::fs::read_to_string(dir.join(p)).map_err(|e| format!("{rel}: {e}"))
    };
    let kb: KbFile = serde_json::from_str(&read("kb.json")?).map_err(|e| format!("kb.json: {e}"))?;
    let mut chunks = ChunkTexts::new();
    for s in &kb.sources {
        let file: ChunkFile = serde_json::from_str(&read(&s.chunks)?).map_err(|e| format!("{}: {e}", s.chunks))?;
        if file.source_id != s.id {
            return Err(format!("{}: holds source {}, kb.json says {}", s.chunks, file.source_id, s.id));
        }
        chunks.insert(s.id.clone(), file.chunks.into_iter().map(|c| (c.chunk_id, c.text)).collect());
    }
    cards::load(kb, &chunks).map_err(|errs| errs.join("; "))
}

/// Read `index.json` in the clip folder and check it against the files there.
pub fn load_speech(dir: &Path) -> Result<(ClipIndex, Vec<String>), String> {
    let json = std::fs::read_to_string(dir.join("index.json")).map_err(|e| format!("index.json: {e}"))?;
    ClipIndex::from_json(&json, |file| dir.join(file).is_file())
}

// ── routes ──────────────────────────────────────────────────────────────

pub fn oumoum_routes() -> Router<DbPool> {
    let state = Oumoum::from_env();
    let _ = KB_STATUS.set(KbStatus::of(&state.store));
    router(Arc::new(state))
}

pub fn router<S: Clone + Send + Sync + 'static>(state: Arc<Oumoum>) -> Router<S> {
    Router::new()
        .route("/ask", post(ask_handler))
        .route("/starters", get(starters_handler))
        .route("/warm", post(warm_handler))
        .route("/recommend", post(recommend_handler))
        .route("/handoff", post(handoff_handler))
        .route("/screenings", post(screening_handler))
        .route("/screenings/{record_id}", delete(delete_screening_handler))
        .route("/submissions/{submission_id}", delete(delete_submission_handler))
        .route("/speech", get(speech_index_handler))
        .route("/speech/{file}", get(speech_file_handler))
        .with_state(state)
}

fn reply(code: StatusCode, r: ToolResult) -> Response {
    (code, Json(r)).into_response()
}

fn bad_input(tool: &'static str, e: impl std::fmt::Display) -> Response {
    reply(StatusCode::BAD_REQUEST, ToolResult::error(tool, e.to_string()))
}

fn ms(t0: Instant) -> u64 {
    t0.elapsed().as_millis() as u64
}

fn parse<T: serde::de::DeserializeOwned>(tool: &'static str, body: &Bytes) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|e| bad_input(tool, InputError(format!("bad JSON: {e}"))))
}

async fn ask_handler(State(s): State<Arc<Oumoum>>, headers: HeaderMap, body: Bytes) -> Response {
    let t0 = Instant::now();
    match ask_inner(&s, &headers, &body, t0).await {
        Ok(r) | Err(r) => r,
    }
}

async fn ask_inner(s: &Oumoum, headers: &HeaderMap, body: &Bytes, t0: Instant) -> Result<Response, Response> {
    s.authorize(TOOL_ASK, headers)?;
    let store = s.store(TOOL_ASK)?;
    let req: AskRequest = parse(TOOL_ASK, body)?;
    let input = ask::validate(&req).map_err(|e| bad_input(TOOL_ASK, e))?;
    let answer = match ask::start(&store, &input).map_err(|e| bad_input(TOOL_ASK, e))? {
        Step::Done(r) => r,
        Step::NeedModel(messages) => {
            let fail = |code: StatusCode, why: &str| {
                warn!(latency_ms = ms(t0), "oumoum ask: {why}");
                reply(code, ToolResult::error(TOOL_ASK, why).with_latency(ms(t0)))
            };
            match tokio::time::timeout(s.model_timeout, s.model.complete(&messages)).await {
                Err(_) => return Err(fail(StatusCode::GATEWAY_TIMEOUT, "model timed out")),
                Ok(Err(e)) => return Err(fail(StatusCode::SERVICE_UNAVAILABLE, &format!("model unavailable: {e}"))),
                Ok(Ok(raw)) => ask::finish(&store, &raw).ok_or_else(|| fail(StatusCode::BAD_GATEWAY, "model reply unusable"))?,
            }
        }
    };
    let latency = ms(t0);
    info!(
        kind = ?answer.data.kind,
        via = ?answer.via,
        card_id = answer.data.card_id.as_deref().unwrap_or("-"),
        latency_ms = latency,
        "oumoum ask"
    );
    let mut data = serde_json::to_value(&answer.data).unwrap_or_default();
    if let Some(sp) = s.speech_for(&answer.data.answer) {
        data["speech"] = json!(sp);
    }
    Ok(reply(StatusCode::OK, ToolResult::new(TOOL_ASK, Status::Ok, data, answer.sources).with_latency(latency)))
}

/// The kiosk calls this when a person starts (at consent): the admin wakes
/// up while they answer the 8 questions.
async fn warm_handler(State(s): State<Arc<Oumoum>>, headers: HeaderMap) -> Response {
    let t0 = Instant::now();
    if let Err(r) = s.authorize(TOOL_WARM, &headers) {
        return r;
    }
    let state = s.warm().await;
    reply(StatusCode::OK, ToolResult::new(TOOL_WARM, Status::Ok, json!({ "state": state }), vec![]).with_latency(ms(t0)))
}

/// What the kiosk fetches ahead of time: the voice, the idle loop and every
/// clip. No clips configured = an empty list, not an error.
async fn speech_index_handler(State(s): State<Arc<Oumoum>>, headers: HeaderMap) -> Response {
    let t0 = Instant::now();
    if let Err(r) = s.authorize(TOOL_SPEECH, &headers) {
        return r;
    }
    let data = match &s.speech {
        Some((ix, _)) => ix.summary(),
        None => json!({"voice": null, "made_at": null, "kb_version": null, "idle": null, "clips": []}),
    };
    reply(StatusCode::OK, ToolResult::new(TOOL_SPEECH, Status::Ok, data, vec![]).with_latency(ms(t0)))
}

/// One clip or the idle loop: only a file the index lists, so nothing else
/// in (or outside) the folder can be read. Clip names are content hashes,
/// so the kiosk may cache them.
async fn speech_file_handler(State(s): State<Arc<Oumoum>>, headers: HeaderMap, UrlPath(file): UrlPath<String>) -> Response {
    if let Err(r) = s.authorize(TOOL_SPEECH, &headers) {
        return r;
    }
    let Some((_, dir)) = s.speech.as_ref().filter(|(ix, _)| ix.lists_file(&file)) else {
        return reply(StatusCode::NOT_FOUND, ToolResult::error(TOOL_SPEECH, "no such clip"));
    };
    match tokio::fs::read(dir.join(&file)).await {
        Ok(bytes) => {
            let kind = if file.ends_with(".webm") { "video/webm" } else { "video/mp4" };
            let resp_headers = [
                (axum::http::header::CONTENT_TYPE, kind),
                (axum::http::header::CACHE_CONTROL, "private, max-age=86400"),
            ];
            (StatusCode::OK, resp_headers, bytes).into_response()
        }
        Err(e) => {
            warn!("oumoum speech: {file}: {e}");
            reply(StatusCode::NOT_FOUND, ToolResult::error(TOOL_SPEECH, "no such clip"))
        }
    }
}

async fn starters_handler(State(s): State<Arc<Oumoum>>, headers: HeaderMap) -> Response {
    let t0 = Instant::now();
    if let Err(r) = s.authorize(TOOL_STARTERS, &headers) {
        return r;
    }
    let store = match s.store(TOOL_STARTERS) {
        Ok(st) => st,
        Err(r) => return r,
    };
    let data = json!({"next": store.starters(), "kb_version": store.kb_version()});
    reply(StatusCode::OK, ToolResult::new(TOOL_STARTERS, Status::Ok, data, vec![]).with_latency(ms(t0)))
}

async fn recommend_handler(State(s): State<Arc<Oumoum>>, headers: HeaderMap, body: Bytes) -> Response {
    let t0 = Instant::now();
    match recommend_inner(&s, &headers, &body, t0).await {
        Ok(r) | Err(r) => r,
    }
}

async fn recommend_inner(s: &Oumoum, headers: &HeaderMap, body: &Bytes, t0: Instant) -> Result<Response, Response> {
    s.authorize(TOOL_RECOMMEND, headers)?;
    let req: RecommendRequest = parse(TOOL_RECOMMEND, body)?;
    let answers = recommend::validate(&req).map_err(|e| bad_input(TOOL_RECOMMEND, e))?;
    let rule = recommend::rule_for(&answers);

    // A rule with no packages (low risk) does not wait on the portal.
    let (listed, read_at, stale, available) = if rule.picks.is_empty() {
        (Vec::new(), None, false, true)
    } else {
        match s.packages().await {
            Packages::Fresh(l, at) => (l, Some(at), false, true),
            Packages::Stale(l, at) => (l, Some(at), true, true),
            Packages::Unavailable => (Vec::new(), None, false, false),
        }
    };
    let rec = recommend::recommend(&answers, &listed);
    let status = if stale || !available || !rec.missing.is_empty() { Status::Partial } else { Status::Ok };
    let latency = ms(t0);
    info!(rule_id = rec.rule_id, status = ?status, latency_ms = latency, "oumoum recommend");
    let mut data = serde_json::to_value(&rec).unwrap_or_default();
    data["packages_read_at"] = json!(read_at.map(|t| t.to_rfc3339()));
    data["stale"] = json!(stale);
    if let Some(sp) = s.speech_for(rec.say) {
        data["speech"] = json!(sp);
    }
    Ok(reply(StatusCode::OK, ToolResult::new(TOOL_RECOMMEND, status, data, vec![]).with_latency(latency)))
}

async fn handoff_handler(State(s): State<Arc<Oumoum>>, headers: HeaderMap, body: Bytes) -> Response {
    let t0 = Instant::now();
    match handoff_inner(&s, &headers, &body, t0).await {
        Ok(r) | Err(r) => r,
    }
}

async fn handoff_inner(s: &Oumoum, headers: &HeaderMap, body: &Bytes, t0: Instant) -> Result<Response, Response> {
    s.authorize(TOOL_HANDOFF, headers)?;
    let req: HandoffRequest = parse(TOOL_HANDOFF, body)?;
    // Only one of rule_id / package_id: 422, and nothing is sent.
    handoff::check_package_pair(&req)
        .map_err(|e| reply(StatusCode::UNPROCESSABLE_ENTITY, ToolResult::error(TOOL_HANDOFF, e.to_string())))?;
    let plan = handoff::validate(&req).map_err(|e| bad_input(TOOL_HANDOFF, e))?;
    let rule_id = plan.body.rule_id.as_deref().unwrap_or("-");
    let package_id = plan.body.package_id.as_deref().unwrap_or("-");
    let why = match &plan.record_id {
        // Nothing stored for this person: nothing to hand over.
        None => "no record_id (nothing stored)".to_string(),
        Some(record_id) => match tokio::time::timeout(PORTAL_TIMEOUT, s.portal.handoff(record_id, &plan.body)).await {
            Ok(Ok(ack)) => {
                let latency = ms(t0);
                info!(rule_id = %rule_id, package_id = %package_id, record_id = %record_id,
                      latency_ms = latency, "oumoum handoff: sent");
                let data = serde_json::to_value(&ack).unwrap_or_default();
                return Ok(reply(StatusCode::OK, ToolResult::new(TOOL_HANDOFF, Status::Ok, data, vec![]).with_latency(latency)));
            }
            // An admin that does not yet take a handoff without a package
            // answers 422. Pass it on: the plain link would not carry the
            // result, so the kiosk shows no QR.
            Ok(Err(PortalError::Refused { status: 422, .. })) if plan.body.package_id.is_none() => {
                let latency = ms(t0);
                warn!(record_id = %record_id, kiosk_id = %plan.kiosk_id, latency_ms = latency,
                      "oumoum handoff without a package refused by admin (422)");
                return Err(reply(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    ToolResult::error(TOOL_HANDOFF, "admin refused a handoff without a package (422)").with_latency(latency),
                ));
            }
            Ok(Err(e)) => e.to_string(),
            Err(_) => "timed out".to_string(),
        },
    };
    let latency = ms(t0);
    warn!(rule_id = %rule_id, kiosk_id = %plan.kiosk_id, latency_ms = latency, "oumoum handoff not sent: {why}");
    match &s.booking_url {
        Some(url) => {
            let data = json!({"ref": null, "booking_url": url, "expires_at": null});
            let mut r = ToolResult::new(TOOL_HANDOFF, Status::Partial, data, vec![]).with_latency(latency);
            r.error_message = Some(format!("score not handed over: {why}"));
            Ok(reply(StatusCode::OK, r))
        }
        None => Err(reply(
            StatusCode::SERVICE_UNAVAILABLE,
            ToolResult::error(TOOL_HANDOFF, format!("score not handed over ({why}) and no booking link set"))
                .with_latency(latency),
        )),
    }
}

/// Run an admin call that is safe to repeat (same submission id, or a
/// delete): one retry, 300 ms later, when the first outcome is unknown.
/// A refusal is final.
async fn with_one_retry<T, F, Fut>(per_try: Duration, call: F) -> PortalResult<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = PortalResult<T>>,
{
    let attempt = || async {
        tokio::time::timeout(per_try, call())
            .await
            .unwrap_or_else(|_| Err(PortalError::Unknown("timed out".into())))
    };
    match attempt().await {
        Err(PortalError::Unknown(_)) => {
            tokio::time::sleep(RECORD_RETRY_AFTER).await;
            attempt().await
        }
        done => done,
    }
}

/// An error reply for a screening call. `stored` tells the kiosk what to
/// say: `false` = nothing was stored, `null` = it may have been.
fn screening_error(code: StatusCode, stored: Option<bool>, message: String, latency: u64) -> Response {
    let mut r = ToolResult::error(TOOL_SCREENING, message).with_latency(latency);
    r.data = json!({ "stored": stored });
    if code == StatusCode::GONE {
        r.data["deleted"] = json!(true);
    }
    reply(code, r)
}

async fn screening_handler(State(s): State<Arc<Oumoum>>, headers: HeaderMap, body: Bytes) -> Response {
    let t0 = Instant::now();
    if let Err(r) = s.authorize(TOOL_SCREENING, &headers) {
        return r;
    }
    let req: ScreeningRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return screening_error(StatusCode::BAD_REQUEST, Some(false), format!("bad JSON: {e}"), ms(t0)),
    };
    if let Err(e) = screening::validate(&req) {
        return screening_error(StatusCode::BAD_REQUEST, Some(false), e.0, ms(t0));
    }
    let outcome = with_one_retry(RECORD_TIMEOUT, || s.portal.create_screening(&req)).await;
    let latency = ms(t0);
    // Never log answers, scores or the admin's reason (it may quote them).
    match outcome {
        Ok(receipt) => {
            info!(record_id = %receipt.record_id, kiosk_id = %req.kiosk_id, latency_ms = latency, "oumoum screening stored");
            let data = serde_json::to_value(&receipt).unwrap_or_default();
            reply(StatusCode::OK, ToolResult::new(TOOL_SCREENING, Status::Ok, data, vec![]).with_latency(latency))
        }
        Err(PortalError::Refused { status, detail }) => {
            warn!(kiosk_id = %req.kiosk_id, admin_status = status, latency_ms = latency, "oumoum screening refused");
            let (code, message) = match status {
                422 => (StatusCode::BAD_REQUEST, format!("admin refused the record: {detail}")),
                409 => (StatusCode::CONFLICT, "same submission_id with a different body".to_string()),
                410 => (StatusCode::GONE, "this submission was deleted; nothing stored".to_string()),
                _ => (StatusCode::SERVICE_UNAVAILABLE, format!("admin refused the call ({status})")),
            };
            screening_error(code, Some(false), message, latency)
        }
        Err(PortalError::Unknown(why)) => {
            warn!(kiosk_id = %req.kiosk_id, latency_ms = latency, "oumoum screening outcome unknown: {why}");
            screening_error(StatusCode::GATEWAY_TIMEOUT, None, format!("no answer from admin ({why}); the record may exist"), latency)
        }
    }
}

async fn delete_screening_handler(
    State(s): State<Arc<Oumoum>>,
    UrlPath(record_id): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    let t0 = Instant::now();
    if let Err(r) = s.authorize(TOOL_SCREENING, &headers) {
        return r;
    }
    if !screening::is_path_id(&record_id) {
        return bad_input(TOOL_SCREENING, "record_id must be 1-80 of A-Z a-z 0-9 - _");
    }
    let outcome = with_one_retry(RECORD_TIMEOUT, || s.portal.delete_screening(&record_id)).await;
    let latency = ms(t0);
    match outcome {
        Ok(deleted) => {
            info!(record_id = %record_id, deleted, latency_ms = latency, "oumoum screening delete");
            reply(StatusCode::OK, ToolResult::new(TOOL_SCREENING, Status::Ok, json!({ "deleted": deleted }), vec![]).with_latency(latency))
        }
        Err(e) => {
            warn!(record_id = %record_id, latency_ms = latency, "oumoum screening delete failed: {e}");
            let code = match e {
                PortalError::Refused { .. } => StatusCode::SERVICE_UNAVAILABLE,
                PortalError::Unknown(_) => StatusCode::GATEWAY_TIMEOUT,
            };
            reply(code, ToolResult::error(TOOL_SCREENING, format!("not deleted: {e}")).with_latency(latency))
        }
    }
}

/// `DELETE /submissions/{submission_id}`: the kiosk deletes a screening it
/// never got a receipt for (after a restart, or a person who left before
/// the code was shown). Safe to call whether or not the POST arrived.
async fn delete_submission_handler(
    State(s): State<Arc<Oumoum>>,
    UrlPath(submission_id): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    let t0 = Instant::now();
    if let Err(r) = s.authorize(TOOL_SCREENING, &headers) {
        return r;
    }
    if !screening::is_uuid_v4(&submission_id) {
        return bad_input(TOOL_SCREENING, "submission_id must be a uuid v4");
    }
    let outcome = with_one_retry(RECORD_TIMEOUT, || s.portal.delete_submission(&submission_id)).await;
    let latency = ms(t0);
    match outcome {
        Ok(deleted) => {
            info!(submission_id = %submission_id, deleted, latency_ms = latency, "oumoum submission delete");
            reply(StatusCode::OK, ToolResult::new(TOOL_SCREENING, Status::Ok, json!({ "deleted": deleted }), vec![]).with_latency(latency))
        }
        Err(e) => {
            warn!(submission_id = %submission_id, latency_ms = latency, "oumoum submission delete failed: {e}");
            let code = match e {
                PortalError::Refused { .. } => StatusCode::SERVICE_UNAVAILABLE,
                PortalError::Unknown(_) => StatusCode::GATEWAY_TIMEOUT,
            };
            reply(code, ToolResult::error(TOOL_SCREENING, format!("not deleted: {e}")).with_latency(latency))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    const KEY: &str = "kiosk-test-key";

    fn key_hash() -> [u8; 32] {
        Sha256::digest(KEY.as_bytes()).into()
    }

    struct FakeModel {
        reply: Result<String, String>,
        delay: Duration,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Model for FakeModel {
        async fn complete(&self, _m: &[Message]) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.reply.clone().map_err(|e| anyhow::anyhow!(e))
        }
    }

    use std::sync::Mutex as StdMutex;

    /// Replies used in order; the last one repeats.
    fn next<T: Clone>(q: &StdMutex<Vec<T>>) -> T {
        let mut q = q.lock().unwrap();
        if q.len() > 1 { q.remove(0) } else { q[0].clone() }
    }

    fn receipt() -> ScreeningReceipt {
        ScreeningReceipt { record_id: "ks_1".into(), code: "7KQ4".into(), delete_after: "2027-03-06T15:40:00Z".into() }
    }

    fn unknown<T>() -> PortalResult<T> {
        Err(PortalError::Unknown("timed out".into()))
    }

    fn refused<T>(status: u16) -> PortalResult<T> {
        Err(PortalError::Refused { status, detail: format!("admin said {status}") })
    }

    struct FakePortal {
        packages: StdMutex<Result<Vec<Package>, String>>,
        package_calls: AtomicUsize,
        packages_delay: StdMutex<Duration>,
        creates: StdMutex<Vec<PortalResult<ScreeningReceipt>>>,
        created: StdMutex<Vec<ScreeningRequest>>,
        deletes: StdMutex<Vec<PortalResult<bool>>>,
        deleted: StdMutex<Vec<String>>,
        submission_deletes: StdMutex<Vec<PortalResult<bool>>>,
        submissions_deleted: StdMutex<Vec<String>>,
        handoff: StdMutex<PortalResult<HandoffAck>>,
        handed: StdMutex<Vec<(String, HandoffBody)>>,
    }

    impl FakePortal {
        fn new() -> Self {
            Self {
                packages: StdMutex::new(Ok(vec![
                    pkg(recommend::PKG_HOME_TEST_WITH_DOCTOR, 200),
                    pkg(recommend::PKG_DOCTOR, 50),
                ])),
                package_calls: AtomicUsize::new(0),
                packages_delay: StdMutex::new(Duration::ZERO),
                creates: StdMutex::new(vec![Ok(receipt())]),
                created: StdMutex::new(vec![]),
                deletes: StdMutex::new(vec![Ok(true)]),
                deleted: StdMutex::new(vec![]),
                submission_deletes: StdMutex::new(vec![Ok(true)]),
                submissions_deleted: StdMutex::new(vec![]),
                handoff: StdMutex::new(unknown()),
                handed: StdMutex::new(vec![]),
            }
        }
    }

    #[async_trait]
    impl Portal for FakePortal {
        async fn packages(&self) -> anyhow::Result<Vec<Package>> {
            self.package_calls.fetch_add(1, Ordering::SeqCst);
            let delay = *self.packages_delay.lock().unwrap();
            tokio::time::sleep(delay).await;
            self.packages.lock().unwrap().clone().map_err(|e| anyhow::anyhow!(e))
        }
        async fn create_screening(&self, req: &ScreeningRequest) -> PortalResult<ScreeningReceipt> {
            self.created.lock().unwrap().push(req.clone());
            next(&self.creates)
        }
        async fn delete_screening(&self, record_id: &str) -> PortalResult<bool> {
            self.deleted.lock().unwrap().push(record_id.to_string());
            next(&self.deletes)
        }
        async fn delete_submission(&self, submission_id: &str) -> PortalResult<bool> {
            self.submissions_deleted.lock().unwrap().push(submission_id.to_string());
            next(&self.submission_deletes)
        }
        async fn handoff(&self, record_id: &str, body: &HandoffBody) -> PortalResult<HandoffAck> {
            self.handed.lock().unwrap().push((record_id.to_string(), body.clone()));
            self.handoff.lock().unwrap().clone()
        }
    }

    fn pkg(id: &str, price: i64) -> Package {
        serde_json::from_value(json!({"id": id, "label": id, "type": "Type 3", "price": price, "active": true})).unwrap()
    }

    fn data_dir() -> tempdir::Dir {
        tempdir::Dir::new(&[
            ("kb.json", include_str!("../../mimir-oumoum/tests/fixtures/kb.json")),
            ("chunks/test.json", include_str!("../../mimir-oumoum/tests/fixtures/chunks/test.json")),
        ])
    }

    /// A tiny temp dir that removes itself; avoids a dev-dependency.
    mod tempdir {
        pub struct Dir(pub std::path::PathBuf);
        impl Dir {
            pub fn new(files: &[(&str, &str)]) -> Self {
                let p = std::env::temp_dir().join(format!("oumoum-test-{}", uuid::Uuid::new_v4()));
                for (rel, text) in files {
                    let f = p.join(rel);
                    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                    std::fs::write(f, text).unwrap();
                }
                Self(p)
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    struct Rig {
        app: Router,
        state: Arc<Oumoum>,
        model: Arc<FakeModel>,
        portal: Arc<FakePortal>,
        _dir: tempdir::Dir,
    }

    fn rig_with(model_reply: Result<&str, &str>, delay_ms: u64, booking_url: Option<&str>) -> Rig {
        let dir = data_dir();
        let store = load_store(&dir.0);
        let model = Arc::new(FakeModel {
            reply: model_reply.map(str::to_string).map_err(str::to_string),
            delay: Duration::from_millis(delay_ms),
            calls: AtomicUsize::new(0),
        });
        let portal = Arc::new(FakePortal::new());
        let state = Arc::new(Oumoum::new(
            vec![key_hash()],
            store,
            model.clone(),
            portal.clone(),
            booking_url.map(str::to_string),
        ));
        Rig { app: router(state.clone()), state, model, portal, _dir: dir }
    }

    fn rig() -> Rig {
        rig_with(Ok("osa-danger"), 0, Some("https://liff.example/booking"))
    }

    async fn call(app: &Router, method: &str, path: &str, body: Option<Value>, headers: &[(&str, &str)]) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let res = app.clone().oneshot(req).await.unwrap();
        let code = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    const AUTH: &[(&str, &str)] = &[("x-tenant-id", "megacare"), ("authorization", "Bearer kiosk-test-key")];

    async fn post(r: &Rig, path: &str, body: Value) -> (StatusCode, Value) {
        call(&r.app, "POST", path, Some(body), AUTH).await
    }

    fn items(s: &str) -> Value {
        let mut m = serde_json::Map::new();
        for tok in s.split_whitespace() {
            let (k, v) = tok.split_at(1);
            m.insert(k.into(), if v == "?" { Value::Null } else { json!(v.parse::<i64>().unwrap()) });
        }
        Value::Object(m)
    }

    // ── auth ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn no_configured_key_refuses_everything() {
        let dir = data_dir();
        let r = rig();
        let state = Arc::new(Oumoum::new(vec![], load_store(&dir.0), r.model.clone(), r.portal.clone(), None));
        let app: Router = router(state);
        let (code, v) = call(&app, "GET", "/starters", None, AUTH).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["status"], "error");
    }

    #[tokio::test]
    async fn wrong_tenant_or_key_is_refused() {
        let r = rig();
        let (code, _) = call(&r.app, "GET", "/starters", None, &[("x-tenant-id", "asgard_medical"), ("authorization", "Bearer kiosk-test-key")]).await;
        assert_eq!(code, StatusCode::FORBIDDEN);
        let (code, _) = call(&r.app, "GET", "/starters", None, &[("x-tenant-id", "megacare"), ("authorization", "Bearer nope")]).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        let (code, _) = call(&r.app, "GET", "/starters", None, &[("x-tenant-id", "megacare")]).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        let (code, _) = call(&r.app, "GET", "/starters", None, &[("x-tenant-id", "megacare"), ("authorization", "Bearer ")]).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn key_hashes_parse_and_skip_junk() {
        let good = "a".repeat(64);
        let hashes = parse_key_hashes(&format!(" {good} ;short;{}", "z".repeat(64)));
        assert_eq!(hashes, vec![[0xaa; 32]]);
        assert!(parse_key_hashes("").is_empty());
    }

    // ── speech clips ────────────────────────────────────────────────────

    /// A clip folder with one clip per (text, file), an idle loop and one
    /// file on disk that the index does not list.
    fn speech_dir(clips: &[(&str, &str)]) -> tempdir::Dir {
        let list: Vec<Value> = clips
            .iter()
            .map(|(text, file)| json!({"id": mimir_oumoum::speech::speech_id(text), "text": text, "file": file, "duration_s": 4.25}))
            .collect();
        let index = json!({"voice": "test-voice", "idle": {"file": "idle.mp4", "duration_s": 6.0}, "clips": list}).to_string();
        let mut files: Vec<(&str, &str)> = vec![("index.json", index.as_str()), ("idle.mp4", "IDLE"), ("not-listed.mp4", "NO")];
        for (_, f) in clips {
            files.push((f, "CLIP"));
        }
        tempdir::Dir::new(&files)
    }

    fn low_rule() -> &'static recommend::Rule {
        recommend::RULES.iter().find(|r| r.picks.is_empty()).expect("a rule with no packages")
    }

    /// The fixture card osa-danger and the no-package rule have clips.
    fn speech_rig() -> (Rig, tempdir::Dir) {
        let r = rig();
        let danger = load_store(&r._dir.0).unwrap().get("osa-danger").unwrap().answer.clone();
        let clips = speech_dir(&[(danger.as_str(), "c1.mp4"), (low_rule().say, "r1.mp4")]);
        let (ix, dropped) = load_speech(&clips.0).unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        let state = Arc::new(
            Oumoum::new(vec![key_hash()], load_store(&r._dir.0), r.model.clone(), r.portal.clone(), None)
                .with_speech(ix, clips.0.clone()),
        );
        (Rig { app: router(state.clone()), state, model: r.model, portal: r.portal, _dir: r._dir }, clips)
    }

    async fn get_raw(app: &Router, path: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Bytes) {
        let mut b = Request::builder().method("GET").uri(path);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let res = app.clone().oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        let (parts, body) = res.into_parts();
        (parts.status, parts.headers, body.collect().await.unwrap().to_bytes())
    }

    #[tokio::test]
    async fn a_reply_carries_the_clip_of_its_exact_line() {
        let (r, _clips) = speech_rig();
        let (code, v) = post(&r, "/ask", json!({"card_id": "osa-danger", "lang": "th"})).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        let answer = v["data"]["answer"].as_str().unwrap();
        assert_eq!(v["data"]["speech"]["id"], mimir_oumoum::speech::speech_id(answer));
        assert_eq!(v["data"]["speech"]["file"], "c1.mp4");
        assert_eq!(v["data"]["speech"]["duration_s"], 4.25);
        assert_eq!(v["data"]["speech"]["voice"], "test-voice");

        let (_, v) = post(&r, "/ask", json!({"card_id": "cpap-what", "lang": "th"})).await;
        assert_eq!(v["data"]["kind"], "answer");
        assert!(v["data"].get("speech").is_none(), "no clip made = the kiosk speaks the text: {v}");

        let (code, v) =
            post(&r, "/recommend", json!({"score_low": 1, "score_high": 1, "items": items("S1 T0 O0 P0 B0 A0 N0 G0")})).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v["data"]["say"], low_rule().say);
        assert_eq!(v["data"]["speech"]["file"], "r1.mp4");
    }

    #[tokio::test]
    async fn without_a_clip_folder_replies_have_no_speech_and_the_index_is_empty() {
        let r = rig();
        let (_, v) = post(&r, "/ask", json!({"card_id": "osa-danger", "lang": "th"})).await;
        assert_eq!(v["data"]["kind"], "answer");
        assert!(v["data"].get("speech").is_none());
        let (code, v) = call(&r.app, "GET", "/speech", None, AUTH).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["data"]["clips"], json!([]));
        assert_eq!(v["data"]["idle"], Value::Null);
        let (code, _, _) = get_raw(&r.app, "/speech/c1.mp4", AUTH).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_kiosk_fetches_only_the_files_the_index_lists() {
        let (r, _clips) = speech_rig();
        let (code, v) = call(&r.app, "GET", "/speech", None, AUTH).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v["tool_name"], TOOL_SPEECH);
        assert_eq!(v["data"]["voice"], "test-voice");
        assert_eq!(v["data"]["idle"]["file"], "idle.mp4");
        assert_eq!(v["data"]["clips"].as_array().unwrap().len(), 2);

        let (code, h, body) = get_raw(&r.app, "/speech/c1.mp4", AUTH).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(h["content-type"], "video/mp4");
        assert_eq!(&body[..], b"CLIP");
        let (code, _, body) = get_raw(&r.app, "/speech/idle.mp4", AUTH).await;
        assert_eq!((code, &body[..]), (StatusCode::OK, &b"IDLE"[..]));

        for path in ["/speech/not-listed.mp4", "/speech/index.json", "/speech/..%2Findex.json", "/speech/%2E%2E%2Fkb.json"] {
            let (code, _, _) = get_raw(&r.app, path, AUTH).await;
            assert_eq!(code, StatusCode::NOT_FOUND, "{path}");
        }
        let (code, _, _) = get_raw(&r.app, "/speech/c1.mp4", &[("x-tenant-id", "megacare"), ("authorization", "Bearer nope")]).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        let (code, _) = call(&r.app, "GET", "/speech", None, &[("x-tenant-id", "megacare")]).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn a_missing_or_broken_clip_folder_is_an_error_not_a_crash() {
        let empty = tempdir::Dir::new(&[("x.txt", "")]);
        assert!(load_speech(&empty.0).unwrap_err().contains("index.json"));
        let broken = tempdir::Dir::new(&[("index.json", "{")]);
        assert!(load_speech(&broken.0).is_err());
    }

    /// Check a real clip folder before it is deployed, with the same code
    /// mimir-api runs at start-up:
    ///   OUMOUM_E2E_SPEECH_DIR=/path cargo test -p ro-ai-bridge --lib real_clip_folder -- --ignored
    #[test]
    #[ignore]
    fn real_clip_folder_loads_with_nothing_dropped() {
        let dir = std::env::var("OUMOUM_E2E_SPEECH_DIR").expect("set OUMOUM_E2E_SPEECH_DIR");
        let (ix, dropped) = load_speech(Path::new(&dir)).unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        assert!(!ix.is_empty());
        assert!(!ix.summary()["idle"].is_null(), "no idle loop");
        println!("PASS {} clips, voice {}", ix.len(), ix.voice());
    }

    // ── ask ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn starters_come_from_the_cards() {
        let r = rig();
        let (code, v) = call(&r.app, "GET", "/starters", None, AUTH).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["tool_name"], TOOL_STARTERS);
        assert_eq!(v["data"]["next"][0]["card_id"], "osa-danger");
        assert_eq!(v["data"]["kb_version"], "fixture-1");
    }

    #[tokio::test]
    async fn a_question_goes_to_the_model_and_comes_back_as_its_card() {
        let r = rig();
        let (code, v) = post(&r, "/ask", json!({"question": "ถ้าไม่รักษาจะเป็นอะไรไหม", "lang": "th"})).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["data"]["kind"], "answer");
        assert_eq!(v["data"]["card_id"], "osa-danger");
        assert_eq!(v["sources"][0]["type"], "guideline");
        assert_eq!(r.model.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_button_does_not_call_the_model() {
        let r = rig();
        let (code, v) = post(&r, "/ask", json!({"card_id": "osa-treat", "lang": "th"})).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["data"]["card_id"], "osa-treat");
        assert_eq!(r.model.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_emergency_does_not_wait_for_the_model() {
        let r = rig_with(Err("down"), 0, None);
        let (code, v) = post(&r, "/ask", json!({"question": "หายใจไม่ออก", "lang": "th"})).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["data"]["kind"], "emergency");
        assert!(v["data"]["answer"].as_str().unwrap().contains("1669"));
        assert_eq!(r.model.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_model_that_is_down_slow_or_chatty_gives_an_error_not_a_guess() {
        let r = rig_with(Err("connection refused"), 0, None);
        let (code, v) = post(&r, "/ask", json!({"question": "ถ้าไม่รักษาจะเป็นอะไรไหม", "lang": "th"})).await;
        assert_eq!((code, v["status"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("error")));
        assert!(v["data"].get("answer").is_none());

        let r = rig_with(Ok("หยุดหายใจขณะหลับรักษาได้ค่ะ"), 0, None);
        let (code, v) = post(&r, "/ask", json!({"question": "ถ้าไม่รักษาจะเป็นอะไรไหม", "lang": "th"})).await;
        assert_eq!((code, v["status"].as_str()), (StatusCode::BAD_GATEWAY, Some("error")));
    }

    #[test]
    fn the_model_gives_up_before_the_kiosk_does() {
        assert!(MODEL_TIMEOUT < Duration::from_secs(8), "the kiosk waits 8 s for ask");
    }

    #[tokio::test]
    async fn a_slow_model_times_out() {
        let dir = data_dir();
        let r = rig_with(Ok("osa-danger"), 5_000, None);
        let state = Oumoum::new(vec![key_hash()], load_store(&dir.0), r.model.clone(), r.portal.clone(), None)
            .with_model_timeout(Duration::from_millis(50));
        let app: Router = router(Arc::new(state));
        let (code, v) = call(&app, "POST", "/ask", Some(json!({"question": "ถ้าไม่รักษาจะเป็นอะไรไหม", "lang": "th"})), AUTH).await;
        assert_eq!(code, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(v["error_message"], "model timed out");
    }

    #[tokio::test]
    async fn bad_input_is_a_400_with_a_tool_result() {
        let r = rig();
        for body in [
            json!({"question": "x", "lang": "en"}),
            json!({"lang": "th"}),
            json!({"card_id": "nope", "lang": "th"}),
            json!({"question": "x", "lang": "th", "score_low": 3}),
        ] {
            let (code, v) = post(&r, "/ask", body.clone()).await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(v["status"], "error");
            assert_eq!(v["tool_name"], TOOL_ASK);
        }
    }

    #[tokio::test]
    async fn unloaded_cards_are_a_503() {
        let r = rig();
        let state = Arc::new(Oumoum::new(vec![key_hash()], Err("no dir".into()), r.model.clone(), r.portal.clone(), None));
        let app: Router = router(state);
        let (code, v) = call(&app, "POST", "/ask", Some(json!({"card_id": "osa-treat", "lang": "th"})), AUTH).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["error_message"], "knowledge cards are not loaded");
    }

    // ── recommend ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn recommend_prices_from_the_portal_and_caches_them() {
        let r = rig();
        let body = json!({"score_low": 5, "score_high": 5, "items": items("S1 T1 O0 P1 B0 A1 N0 G1")});
        let (code, v) = post(&r, "/recommend", body.clone()).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["data"]["primary"], "packages");
        assert_eq!(v["data"]["rule_id"], "R3-high");
        assert_eq!(v["data"]["packages"][0]["price_thb"], 200);
        assert_eq!(v["data"]["stale"], false);
        assert!(v["data"]["packages_read_at"].is_string());
        assert!(v["data"].get("missing").is_none());
        post(&r, "/recommend", body).await;
        assert_eq!(r.portal.package_calls.load(Ordering::SeqCst), 1, "second call served from cache");
    }

    #[tokio::test]
    async fn low_risk_does_not_wait_on_the_portal() {
        let r = rig();
        let (code, v) = post(&r, "/recommend", json!({"score_low": 1, "score_high": 1, "items": items("S1 T0 O0 P0 B0 A0 N0 G0")})).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!((v["status"].as_str(), v["data"]["primary"].as_str()), (Some("ok"), Some("knowledge")));
        assert_eq!(r.portal.package_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_portal_that_is_down_gives_partial_not_an_error() {
        let r = rig();
        *r.portal.packages.lock().unwrap() = Err("down".into());
        let (code, v) = post(&r, "/recommend", json!({"score_low": 5, "score_high": 5, "items": items("S1 T1 O0 P1 B0 A1 N0 G1")})).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["status"], "partial");
        assert_eq!(v["data"]["rule_id"], "R3-high", "the advice stands");
        assert_eq!(v["data"]["packages"], json!([]));
        assert!(v["data"]["packages_read_at"].is_null());
    }

    #[tokio::test]
    async fn a_bad_recommend_request_is_a_400() {
        let r = rig();
        let (code, v) = post(&r, "/recommend", json!({"score_low": 3, "score_high": 5, "items": items("S1 T1 O0 P1 B0 A1 N0 G1")})).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(v["error_message"].as_str().unwrap().contains("score"));
    }

    // ── handoff ─────────────────────────────────────────────────────────

    fn handoff_body() -> Value {
        json!({"score_low": 5, "score_high": 5, "items": items("S1 T1 O0 P1 B0 A1 N0 G1"),
               "package_id": recommend::PKG_HOME_TEST_WITH_DOCTOR, "rule_id": "R3-high", "kiosk_id": "kiosk-01",
               "record_id": "ks_1"})
    }

    #[tokio::test]
    async fn a_handoff_the_admin_accepts_returns_its_ref() {
        let r = rig();
        *r.portal.handoff.lock().unwrap() = Ok(HandoffAck {
            reference: "R4nd0mRef12".into(),
            booking_url: "https://booking.example/?ref=R4nd0mRef12".into(),
            expires_at: Some("2026-12-07T10:00:00Z".into()),
        });
        let (code, v) = post(&r, "/handoff", handoff_body()).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["data"]["ref"], "R4nd0mRef12");
        let handed = r.portal.handed.lock().unwrap();
        assert_eq!(handed[0].0, "ks_1");
        assert_eq!(handed[0].1, HandoffBody { rule_id: Some("R3-high".into()), package_id: Some(recommend::PKG_HOME_TEST_WITH_DOCTOR.into()) });
    }

    #[tokio::test]
    async fn without_a_record_nothing_is_sent_and_the_kiosk_gets_the_plain_link() {
        let r = rig();
        let mut body = handoff_body();
        body.as_object_mut().unwrap().remove("record_id");
        let (code, v) = post(&r, "/handoff", body).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["status"], "partial");
        assert!(v["data"]["ref"].is_null());
        assert_eq!(v["data"]["booking_url"], "https://liff.example/booking");
        assert!(r.portal.handed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_admin_that_fails_or_lost_the_record_gives_the_plain_link() {
        for outcome in [unknown(), refused(404)] {
            let r = rig();
            *r.portal.handoff.lock().unwrap() = outcome;
            let (code, v) = post(&r, "/handoff", handoff_body()).await;
            assert_eq!((code, v["status"].as_str()), (StatusCode::OK, Some("partial")));
            assert!(v["data"]["ref"].is_null());
        }
    }

    #[tokio::test]
    async fn no_handoff_and_no_plain_link_is_an_error() {
        let r = rig_with(Ok("osa-danger"), 0, None);
        let (code, v) = post(&r, "/handoff", handoff_body()).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["status"], "error");
    }

    #[tokio::test]
    async fn a_package_the_rules_did_not_give_is_never_handed_over() {
        let r = rig();
        let mut body = handoff_body();
        body["package_id"] = json!("SLEEP CHECK BASIC");
        let (code, _) = post(&r, "/handoff", body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(r.portal.handed.lock().unwrap().is_empty());
    }

    /// Spec v1.5: the QR is for everyone who consented. With no package
    /// recommended the kiosk sends neither rule_id nor package_id.
    fn no_package_body(answers: &str, score: i64) -> Value {
        let mut body = handoff_body();
        let o = body.as_object_mut().unwrap();
        o.remove("package_id");
        o.remove("rule_id");
        body["items"] = items(answers);
        body["score_low"] = json!(score);
        body["score_high"] = json!(score);
        body
    }

    #[tokio::test]
    async fn a_handoff_without_a_package_is_sent_with_neither_field() {
        // High risk with no package shown, low risk, and low risk with both null.
        for (answers, score, nulls) in [("S1 T1 O0 P1 B0 A1 N0 G1", 5, false), ("S1 T0 O0 P0 B0 A0 N0 G0", 1, false), ("S1 T0 O0 P0 B0 A0 N0 G0", 1, true)] {
            let r = rig();
            *r.portal.handoff.lock().unwrap() = Ok(HandoffAck {
                reference: "R4nd0mRef12".into(),
                booking_url: "https://booking.example/?ref=R4nd0mRef12".into(),
                expires_at: Some("2026-12-12T10:00:00Z".into()),
            });
            let mut body = no_package_body(answers, score);
            if nulls {
                body["rule_id"] = Value::Null;
                body["package_id"] = Value::Null;
            }
            let (code, v) = post(&r, "/handoff", body).await;
            assert_eq!(code, StatusCode::OK, "{answers} nulls={nulls}: {v}");
            assert_eq!(v["status"], "ok");
            assert_eq!(v["data"]["ref"], "R4nd0mRef12");
            let handed = r.portal.handed.lock().unwrap();
            assert_eq!(handed.len(), 1);
            assert_eq!(handed[0].0, "ks_1");
            assert_eq!(serde_json::to_value(&handed[0].1).unwrap(), json!({}), "neither field goes to the admin");
        }
    }

    #[tokio::test]
    async fn only_one_of_rule_and_package_is_a_422_and_the_admin_is_not_called() {
        for (field, null) in [("package_id", false), ("rule_id", false), ("package_id", true), ("rule_id", true)] {
            let r = rig();
            let mut body = handoff_body();
            if null {
                body[field] = Value::Null;
            } else {
                body.as_object_mut().unwrap().remove(field);
            }
            let (code, v) = post(&r, "/handoff", body).await;
            assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{field} null={null}: {v}");
            assert_eq!((v["status"].as_str(), v["tool_name"].as_str()), (Some("error"), Some(TOOL_HANDOFF)));
            assert!(v["error_message"].as_str().unwrap_or("").contains("rule_id and package_id"), "{v}");
            assert!(r.portal.handed.lock().unwrap().is_empty(), "nothing is sent");
        }
    }

    /// Until the admin takes a handoff without a package it answers 422. The
    /// kiosk gets that 422 and shows no QR; the plain link is not offered.
    #[tokio::test]
    async fn an_admin_422_to_a_handoff_without_a_package_reaches_the_kiosk_as_422() {
        let r = rig();
        *r.portal.handoff.lock().unwrap() = refused(422);
        let (code, v) = post(&r, "/handoff", no_package_body("S1 T0 O0 P0 B0 A0 N0 G0", 1)).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert_eq!(v["status"], "error");
        assert!(v["data"].get("booking_url").is_none(), "{v}");
        assert_eq!(r.portal.handed.lock().unwrap().len(), 1);
    }

    /// Guard: with a package, an admin 422 still gives the plain link.
    #[tokio::test]
    async fn with_a_package_an_admin_422_still_gives_the_plain_link() {
        let r = rig();
        *r.portal.handoff.lock().unwrap() = refused(422);
        let (code, v) = post(&r, "/handoff", handoff_body()).await;
        assert_eq!((code, v["status"].as_str()), (StatusCode::OK, Some("partial")));
        assert_eq!(v["data"]["booking_url"], "https://liff.example/booking");
    }

    // ── screenings ──────────────────────────────────────────────────────

    fn screening_body() -> Value {
        json!({
            "submission_id": "3f1c2b9e-8d47-4a1b-9c2e-5f6a7b8c9d0e",
            "consent_version": "oumoum-consent-2026-12-06",
            "consented_at": "2026-12-06T15:40:00+07:00",
            "kiosk_id": "neckcheck-kiosk-1",
            "answers": {"S": "yes", "T": "yes", "O": "unsure", "P": "no", "A": "yes", "G": "male"},
            "weight_kg": 82.5, "height_cm": 170.0,
            "score_low": 4, "score_high": 5,
            "items": {"S": 1, "T": 1, "O": null, "P": 0, "B": 0, "A": 1, "N": 0, "G": 1}
        })
    }

    #[tokio::test]
    async fn a_screening_is_passed_on_and_its_code_comes_back() {
        let r = rig();
        let (code, v) = post(&r, "/screenings", screening_body()).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v["tool_name"], TOOL_SCREENING);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["data"], json!({"record_id": "ks_1", "code": "7KQ4", "delete_after": "2027-03-06T15:40:00Z"}));
        let created = r.portal.created.lock().unwrap();
        assert_eq!(created.len(), 1);
        assert_eq!(serde_json::to_value(&created[0]).unwrap(), screening_body(), "sent on unchanged");
    }

    #[tokio::test]
    async fn an_extra_field_never_reaches_the_admin() {
        let r = rig();
        let mut body = screening_body();
        body["phone"] = json!("0812345678");
        let (code, v) = post(&r, "/screenings", body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert_eq!(v["data"]["stored"], false);
        assert!(r.portal.created.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refusals_say_nothing_was_stored_and_are_not_retried() {
        for (status, want) in [(422, StatusCode::BAD_REQUEST), (409, StatusCode::CONFLICT), (410, StatusCode::GONE), (401, StatusCode::SERVICE_UNAVAILABLE)] {
            let r = rig();
            *r.portal.creates.lock().unwrap() = vec![refused(status)];
            let (code, v) = post(&r, "/screenings", screening_body()).await;
            assert_eq!(code, want, "admin {status}");
            assert_eq!(v["status"], "error");
            assert_eq!(v["data"]["stored"], false, "admin {status}");
            assert_eq!(r.portal.created.lock().unwrap().len(), 1, "admin {status}: no retry");
            if status == 410 {
                assert_eq!(v["data"]["deleted"], true);
            }
        }
    }

    #[tokio::test]
    async fn an_unknown_outcome_is_retried_once_then_reported_as_unknown() {
        let r = rig();
        *r.portal.creates.lock().unwrap() = vec![unknown()];
        let (code, v) = post(&r, "/screenings", screening_body()).await;
        assert_eq!(code, StatusCode::GATEWAY_TIMEOUT);
        assert!(v["data"]["stored"].is_null(), "the record may exist: {v}");
        assert_eq!(r.portal.created.lock().unwrap().len(), 2);

        let r = rig();
        *r.portal.creates.lock().unwrap() = vec![unknown(), Ok(receipt())];
        let (code, v) = post(&r, "/screenings", screening_body()).await;
        assert_eq!((code, v["data"]["code"].as_str()), (StatusCode::OK, Some("7KQ4")));
        let created = r.portal.created.lock().unwrap();
        assert_eq!(created[0].submission_id, created[1].submission_id, "the retry is the same submission");
    }

    #[tokio::test]
    async fn delete_passes_on_and_reports_what_happened() {
        let r = rig();
        let (code, v) = call(&r.app, "DELETE", "/screenings/ks_1", None, AUTH).await;
        assert_eq!((code, v["data"]["deleted"].as_bool()), (StatusCode::OK, Some(true)));
        assert_eq!(r.portal.deleted.lock().unwrap().as_slice(), ["ks_1"]);

        *r.portal.deletes.lock().unwrap() = vec![Ok(false)];
        let (_, v) = call(&r.app, "DELETE", "/screenings/ks_1", None, AUTH).await;
        assert_eq!((v["status"].as_str(), v["data"]["deleted"].as_bool()), (Some("ok"), Some(false)), "a repeat is not an error");

        *r.portal.deletes.lock().unwrap() = vec![unknown()];
        let (code, v) = call(&r.app, "DELETE", "/screenings/ks_1", None, AUTH).await;
        assert_eq!((code, v["status"].as_str()), (StatusCode::GATEWAY_TIMEOUT, Some("error")));

        let (code, _) = call(&r.app, "DELETE", "/screenings/a%2Fb", None, AUTH).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn screenings_need_the_kiosk_key() {
        let r = rig();
        let (code, _) = call(&r.app, "POST", "/screenings", Some(screening_body()), &[("x-tenant-id", "megacare")]).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        let (code, _) = call(&r.app, "DELETE", "/screenings/ks_1", None, &[("x-tenant-id", "megacare")]).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        assert!(r.portal.created.lock().unwrap().is_empty() && r.portal.deleted.lock().unwrap().is_empty());
    }

    // ── catalog row ─────────────────────────────────────────────────────

    #[test]
    fn the_catalog_row_says_whether_the_cards_loaded() {
        let dir = data_dir();
        let ok = KbStatus::of(&load_store(&dir.0).map(Arc::new));
        assert_eq!((ok.kb_version.as_deref(), ok.cards, ok.lifecycle()), (Some("fixture-1"), 3, "active"));
        let unset = KbStatus::of(&Err("OUMOUM_DATA_DIR not set".into()));
        assert_eq!(unset.lifecycle(), "pending_data");
        let refused = KbStatus::of(&Err("card x: quote 1: not found".into()));
        assert_eq!((refused.lifecycle(), refused.cards), ("degraded", 0));
    }

    // ── the real admin-backend client ───────────────────────────────────

    /// A stand-in admin backend on a local port: it answers packages only
    /// with the right X-Api-Key, as the admin contract says.
    async fn fake_admin() -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app: Router = Router::new().route(
            "/api/v1/oumoum/packages",
            get(move |headers: HeaderMap| {
                let h = h.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some("k1") {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"detail": "bad key"}))).into_response();
                    }
                    Json(json!([
                        {"id": "SLEEP CHECK PLUS", "label": "SLEEP CHECK PLUS", "type": "Type 3", "price": 111,
                         "price_max": null, "price_note": null, "active": true, "sort_order": 2},
                        {"id": "Doctor Consultation", "label": "ปรึกษาแพทย์", "type": "Telemed", "price": 22,
                         "price_max": null, "price_note": null, "active": true, "sort_order": 6}
                    ]))
                    .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), hits)
    }

    #[tokio::test]
    async fn packages_are_read_with_the_mimir_key() {
        let (base, hits) = fake_admin().await;
        let portal = MegaCarePortal::new(reqwest::Client::new(), Some(format!("{base}/")), Some("k1".into()));
        let list = portal.packages().await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "SLEEP CHECK PLUS");
        assert_eq!(list[1].price, Some(22));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let wrong = MegaCarePortal::new(reqwest::Client::new(), Some(base), Some("nope".into()));
        assert!(wrong.packages().await.is_err(), "401 is an error, not an empty list");
    }

    #[tokio::test]
    async fn without_a_key_or_url_nothing_is_sent() {
        let (base, hits) = fake_admin().await;
        let no_key = MegaCarePortal::new(reqwest::Client::new(), Some(base), None);
        assert!(no_key.packages().await.unwrap_err().to_string().contains("OUMOUM_PORTAL_KEY"));
        let no_url = MegaCarePortal::new(reqwest::Client::new(), None, Some("k1".into()));
        assert!(no_url.packages().await.unwrap_err().to_string().contains("OUMOUM_PORTAL_URL"));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    /// A stand-in admin for the record routes. `consent_version`
    /// picks the answer: force-422 / force-500 / force-503, else 201.
    async fn fake_admin_records() -> String {
        async fn create(headers: HeaderMap, Json(v): Json<Value>) -> Response {
            if headers.get("x-api-key").and_then(|h| h.to_str().ok()) != Some("k1") {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            match v["consent_version"].as_str().unwrap_or("") {
                "force-422" => (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail": "B disagrees"}))).into_response(),
                "force-500" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                "force-503" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                _ => (StatusCode::CREATED, Json(json!({"record_id": "ks_1", "code": "7KQ4", "delete_after": "2027-03-06T15:40:00Z"})))
                    .into_response(),
            }
        }
        async fn remove(UrlPath(id): UrlPath<String>) -> Json<Value> {
            Json(json!({"deleted": id == "ks_1"}))
        }
        async fn remove_submission(headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
            if headers.get("x-api-key").and_then(|h| h.to_str().ok()) != Some("k1") {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            Json(json!({"deleted": id == SUBMISSION})).into_response()
        }
        async fn hand(UrlPath(id): UrlPath<String>, Json(v): Json<Value>) -> Json<Value> {
            Json(json!({"ref": format!("ref-{id}"), "booking_url": format!("https://booking.example/?package={}", v["package_id"].as_str().unwrap_or("")),
                        "expires_at": "2026-12-07T10:00:00Z"}))
        }
        let app: Router = Router::new()
            .route("/api/v1/oumoum/screenings", axum::routing::post(create))
            .route("/api/v1/oumoum/screenings/{id}", delete(remove))
            .route("/api/v1/oumoum/submissions/{id}", delete(remove_submission))
            .route("/api/v1/oumoum/screenings/{id}/handoff", axum::routing::post(hand));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn the_admin_client_maps_answers_to_stored_refused_or_unknown() {
        let base = fake_admin_records().await;
        let portal = MegaCarePortal::new(reqwest::Client::new(), Some(base.clone()), Some("k1".into()));
        let req = |cv: &str| {
            let mut v = screening_body();
            v["consent_version"] = json!(cv);
            serde_json::from_value::<ScreeningRequest>(v).unwrap()
        };
        assert_eq!(portal.create_screening(&req("v1")).await.unwrap().code, "7KQ4");
        assert!(matches!(portal.create_screening(&req("force-422")).await, Err(PortalError::Refused { status: 422, .. })));
        assert!(matches!(portal.create_screening(&req("force-503")).await, Err(PortalError::Refused { status: 503, .. })));
        assert!(matches!(portal.create_screening(&req("force-500")).await, Err(PortalError::Unknown(_))));

        let wrong_key = MegaCarePortal::new(reqwest::Client::new(), Some(base.clone()), Some("nope".into()));
        assert!(matches!(wrong_key.create_screening(&req("v1")).await, Err(PortalError::Refused { status: 401, .. })));

        let nowhere = MegaCarePortal::new(reqwest::Client::new(), Some("http://127.0.0.1:9".into()), Some("k1".into()));
        assert!(matches!(nowhere.create_screening(&req("v1")).await, Err(PortalError::Unknown(_))), "no connection = unknown");

        assert_eq!(portal.delete_screening("ks_1").await, Ok(true));
        assert_eq!(portal.delete_screening("ks_2").await, Ok(false));
        assert_eq!(portal.delete_submission(SUBMISSION).await, Ok(true));
        assert_eq!(portal.delete_submission("0b7e9c1a-2f4d-4e8b-9a6c-1d2e3f4a5b6c").await, Ok(false));
        assert!(matches!(wrong_key.delete_submission(SUBMISSION).await, Err(PortalError::Refused { status: 401, .. })));
        let ack = portal
            .handoff("ks_1", &HandoffBody { rule_id: Some("R3-high".into()), package_id: Some("SLEEP CHECK PLUS".into()) })
            .await
            .unwrap();
        assert_eq!(ack.reference, "ref-ks_1");
        assert!(ack.booking_url.ends_with("SLEEP CHECK PLUS"));
    }

    #[tokio::test]
    async fn the_admin_client_sends_nothing_without_url_or_key() {
        let no_key = MegaCarePortal::new(reqwest::Client::new(), Some("http://127.0.0.1:9".into()), None);
        let req: ScreeningRequest = serde_json::from_value(screening_body()).unwrap();
        assert!(matches!(no_key.create_screening(&req).await, Err(PortalError::Refused { status: 503, .. })));
        assert!(matches!(no_key.delete_screening("ks_1").await, Err(PortalError::Refused { status: 503, .. })));
    }

    /// On the wire, no package = an empty JSON body. An admin that still
    /// wants both fields answers 422, which comes back as `Refused`.
    #[tokio::test]
    async fn the_admin_client_sends_an_empty_body_without_a_package() {
        let seen: Arc<StdMutex<Vec<Value>>> = Arc::new(StdMutex::new(vec![]));
        let log = seen.clone();
        let hand = move |UrlPath(id): UrlPath<String>, Json(v): Json<Value>| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(v.clone());
                let both = v["rule_id"].is_string() && v["package_id"].is_string();
                if id == "ks_old" && !both {
                    return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail": "field required"}))).into_response();
                }
                Json(json!({"ref": format!("ref-{id}"), "booking_url": "https://booking.example/", "expires_at": null})).into_response()
            }
        };
        let app: Router = Router::new().route("/api/v1/oumoum/screenings/{id}/handoff", axum::routing::post(hand));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let portal = MegaCarePortal::new(reqwest::Client::new(), Some(base), Some("k1".into()));

        let req: HandoffRequest = serde_json::from_value(
            json!({"score_low": 1, "score_high": 1, "items": items("S1 T0 O0 P0 B0 A0 N0 G0"), "kiosk_id": "kiosk-01"}),
        )
        .expect("a body without a package parses");
        let plan = handoff::validate(&req).unwrap();
        assert_eq!(portal.handoff("ks_new", &plan.body).await.unwrap().reference, "ref-ks_new");
        assert!(matches!(portal.handoff("ks_old", &plan.body).await, Err(PortalError::Refused { status: 422, .. })));
        assert_eq!(*seen.lock().unwrap(), vec![json!({}), json!({})]);
    }

    // ── data dir ────────────────────────────────────────────────────────

    #[test]
    fn the_fixture_set_loads_and_paths_cannot_escape_the_dir() {
        let dir = data_dir();
        assert!(load_store(&dir.0).is_ok());
        let evil = tempdir::Dir::new(&[(
            "kb.json",
            r#"{"kb_version":"x","sources":[{"id":"s","type":"guideline","title":"t","chunks":"../../etc/passwd"}],"cards":[]}"#,
        )]);
        let e = load_store(&evil.0).unwrap_err();
        assert!(e.contains("inside OUMOUM_DATA_DIR"), "{e}");
    }

    #[test]
    fn the_heimdall_url_works_with_or_without_v1() {
        for base in ["http://host.docker.internal:8080/v1", "http://host.docker.internal:8080/v1/", "http://host.docker.internal:8080"] {
            assert_eq!(chat_url(base), "http://host.docker.internal:8080/v1/chat/completions", "{base}");
        }
    }

    // ── delete by submission (spec v1.4 item 2a) ────────────────────────

    const SUBMISSION: &str = "3f1c2b9e-8d47-4a1b-9c2e-5f6a7b8c9d0e";

    #[tokio::test]
    async fn deleting_by_submission_passes_on_and_reports_what_happened() {
        let r = rig();
        let path = format!("/submissions/{SUBMISSION}");
        let (code, v) = call(&r.app, "DELETE", &path, None, AUTH).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v["tool_name"], TOOL_SCREENING);
        assert_eq!(v["data"], json!({"deleted": true}));
        assert_eq!(r.portal.submissions_deleted.lock().unwrap().as_slice(), [SUBMISSION]);

        // Nothing there, or only a tombstone now: not an error.
        *r.portal.submission_deletes.lock().unwrap() = vec![Ok(false)];
        let (code, v) = call(&r.app, "DELETE", &path, None, AUTH).await;
        assert_eq!((code, v["status"].as_str(), v["data"]["deleted"].as_bool()), (StatusCode::OK, Some("ok"), Some(false)));
    }

    #[tokio::test]
    async fn deleting_by_submission_retries_an_unknown_outcome_once_and_never_a_refusal() {
        let r = rig();
        let path = format!("/submissions/{SUBMISSION}");
        *r.portal.submission_deletes.lock().unwrap() = vec![unknown(), Ok(true)];
        let (code, v) = call(&r.app, "DELETE", &path, None, AUTH).await;
        assert_eq!((code, v["data"]["deleted"].as_bool()), (StatusCode::OK, Some(true)));
        assert_eq!(r.portal.submissions_deleted.lock().unwrap().len(), 2, "retried once");

        let r = rig();
        *r.portal.submission_deletes.lock().unwrap() = vec![unknown()];
        let (code, v) = call(&r.app, "DELETE", &path, None, AUTH).await;
        assert_eq!((code, v["status"].as_str()), (StatusCode::GATEWAY_TIMEOUT, Some("error")));

        let r = rig();
        *r.portal.submission_deletes.lock().unwrap() = vec![refused(401)];
        let (code, _) = call(&r.app, "DELETE", &path, None, AUTH).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(r.portal.submissions_deleted.lock().unwrap().len(), 1, "a refusal is final");
    }

    #[tokio::test]
    async fn deleting_by_submission_needs_a_uuid_and_the_kiosk_key() {
        let r = rig();
        for bad in ["not-a-uuid", "a%2Fb", "3F1C2B9E-8D47-1A1B-9C2E-5F6A7B8C9D0E"] {
            let (code, _) = call(&r.app, "DELETE", &format!("/submissions/{bad}"), None, AUTH).await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (code, _) = call(&r.app, "DELETE", &format!("/submissions/{SUBMISSION}"), None, &[("x-tenant-id", "megacare")]).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        assert!(r.portal.submissions_deleted.lock().unwrap().is_empty());
    }

    // ── warm-up ─────────────────────────────────────────────────────────

    /// Wait (up to 2 s) until the portal saw `n` package reads.
    async fn until_package_calls(r: &Rig, n: usize) {
        for _ in 0..200 {
            if r.portal.package_calls.load(Ordering::SeqCst) >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("portal saw {} package reads, wanted {n}", r.portal.package_calls.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn warm_answers_at_once_and_reads_the_packages_in_the_background() {
        let r = rig();
        *r.portal.packages_delay.lock().unwrap() = Duration::from_millis(300);
        let t0 = Instant::now();
        let (code, v) = call(&r.app, "POST", "/warm", None, AUTH).await;
        assert!(t0.elapsed() < Duration::from_millis(200), "the kiosk never waits on the admin");
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v["tool_name"], TOOL_WARM);
        assert_eq!(v["data"]["state"], "started");
        until_package_calls(&r, 1).await;
        tokio::time::sleep(Duration::from_millis(350)).await;
        // The later /recommend is served from what the warm-up read.
        let body = json!({"score_low": 5, "score_high": 5, "items": items("S1 T1 O0 P1 B0 A1 N0 G1")});
        let (_, v) = post(&r, "/recommend", body).await;
        assert_eq!(v["status"], "ok", "{v}");
        assert_eq!(r.portal.package_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn warm_does_nothing_while_the_packages_are_fresh() {
        let r = rig();
        let body = json!({"score_low": 5, "score_high": 5, "items": items("S1 T1 O0 P1 B0 A1 N0 G1")});
        post(&r, "/recommend", body).await;
        let (code, v) = call(&r.app, "POST", "/warm", None, AUTH).await;
        assert_eq!((code, v["data"]["state"].as_str()), (StatusCode::OK, Some("fresh")));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(r.portal.package_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn warm_runs_one_read_at_a_time() {
        let r = rig();
        *r.portal.packages_delay.lock().unwrap() = Duration::from_millis(300);
        let (_, first) = call(&r.app, "POST", "/warm", None, AUTH).await;
        let (_, second) = call(&r.app, "POST", "/warm", None, AUTH).await;
        assert_eq!(first["data"]["state"], "started");
        assert_eq!(second["data"]["state"], "in_progress");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(r.portal.package_calls.load(Ordering::SeqCst), 1);
        // Once it has finished, the next warm-up after the packages go stale may start again.
        assert!(!r.state.warming.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_failed_warm_up_leaves_no_cache_and_can_run_again() {
        let r = rig();
        *r.portal.packages.lock().unwrap() = Err("admin down".into());
        let (_, v) = call(&r.app, "POST", "/warm", None, AUTH).await;
        assert_eq!(v["data"]["state"], "started");
        until_package_calls(&r, 1).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (_, v) = call(&r.app, "POST", "/warm", None, AUTH).await;
        assert_eq!(v["data"]["state"], "started");
        until_package_calls(&r, 2).await;
    }

    #[tokio::test]
    async fn warm_needs_the_kiosk_key_and_waits_out_a_cold_start() {
        let r = rig();
        let (code, _) = call(&r.app, "POST", "/warm", None, &[("x-tenant-id", "megacare")]).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        assert_eq!(r.portal.package_calls.load(Ordering::SeqCst), 0);
        // Cloud Run cold starts of the admin took ~24 s (dev, 7 Dec 2026).
        assert!(WARM_TIMEOUT >= Duration::from_secs(40) && WARM_TIMEOUT > PORTAL_TIMEOUT);
    }

    // ── against a live admin backend (run by hand) ──────────────────────

    /// Mimir's routes against a real Mega Care admin, e.g. dev:
    ///
    /// ```text
    /// OUMOUM_E2E_PORTAL_URL=… OUMOUM_E2E_PORTAL_KEY=… cargo test -p ro-ai-bridge --lib \
    ///   routes::oumoum::tests::live_admin_round_trip -- --ignored --exact
    /// ```
    ///
    /// It stores two test records (kiosk_id `mimir-e2e-test`) and deletes
    /// both; three more requests are refused by the admin and store
    /// nothing. Prints status codes only, never the key.
    #[tokio::test]
    #[ignore = "needs OUMOUM_E2E_PORTAL_URL and OUMOUM_E2E_PORTAL_KEY; writes to that admin"]
    async fn live_admin_round_trip() {
        let env = |k: &str| {
            std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| panic!("{k} not set"))
        };
        let portal = MegaCarePortal::new(reqwest::Client::new(), Some(env("OUMOUM_E2E_PORTAL_URL")), Some(env("OUMOUM_E2E_PORTAL_KEY")));
        let dir = data_dir();
        let model = Arc::new(FakeModel { reply: Ok("osa-danger".into()), delay: Duration::ZERO, calls: AtomicUsize::new(0) });
        let plain = "https://liff.example/booking";
        let state = Arc::new(Oumoum::new(vec![key_hash()], load_store(&dir.0), model, Arc::new(portal), Some(plain.into())));
        let app: Router = router(state);
        let send = |method: &'static str, path: String, body: Option<Value>| {
            let app = app.clone();
            async move { call(&app, method, &path, body, AUTH).await }
        };

        let mut failures: Vec<String> = Vec::new();
        let mut check = |ok: bool, what: String| {
            println!("{} {what}", if ok { "PASS" } else { "FAIL" });
            if !ok {
                failures.push(what);
            }
        };

        // 1. Every package a rule can pick is listed on this admin.
        for (items_str, low, high, rule) in [
            ("S0 T0 O0 P0 B0 A0 N0 G0", 0, 0, "R1-low"),
            ("S1 T1 O1 P0 B0 A0 N0 G0", 3, 3, "R2-witnessed-apnea"),
            ("S1 T1 O0 P1 B0 A1 N0 G1", 5, 5, "R3-high"),
            ("S1 T1 O0 P1 B0 A0 N0 G0", 3, 3, "R4-mid"),
        ] {
            let body = json!({"score_low": low, "score_high": high, "items": items(items_str)});
            let (code, v) = send("POST", "/recommend".into(), Some(body)).await;
            let priced = v["data"]["packages"].as_array().is_some_and(|ps| ps.iter().all(|p| p["price_thb"].is_i64()));
            check(
                code == StatusCode::OK && v["status"] == "ok" && v["data"]["rule_id"] == rule && priced,
                format!("recommend {rule}: {code} {} packages={}", v["status"], v["data"]["packages"].as_array().map_or(0, Vec::len)),
            );
        }

        // 2. Store a screening; the same submission again gives the same receipt.
        let now = Utc::now().with_timezone(&chrono::FixedOffset::east_opt(7 * 3600).unwrap());
        let screening_at = |submission: &str, consented: chrono::DateTime<chrono::FixedOffset>| {
            let mut b = screening_body();
            b["submission_id"] = json!(submission);
            b["consented_at"] = json!(consented.to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
            b["kiosk_id"] = json!("mimir-e2e-test");
            b["consent_version"] = json!("mimir-e2e-test");
            b
        };
        let submission = uuid::Uuid::new_v4().to_string();
        let body = screening_at(&submission, now);
        let (code, first) = send("POST", "/screenings".into(), Some(body.clone())).await;
        let record_id = first["data"]["record_id"].as_str().map(str::to_string);
        let code_ok = first["data"]["code"]
            .as_str()
            .is_some_and(|c| c.len() == 4 && c.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit()));
        check(
            code == StatusCode::OK
                && first["status"] == "ok"
                && record_id.as_deref().is_some_and(|id| id.starts_with("ks_") && screening::is_path_id(id))
                && code_ok
                && first["data"]["delete_after"].is_string(),
            format!("store: {code} {} record_id={:?} code={}", first["status"], record_id, first["data"]["code"]),
        );
        let Some(record_id) = record_id else {
            panic!("nothing stored, so nothing to clean up; see the FAIL lines above");
        };

        let (code, again) = send("POST", "/screenings".into(), Some(body.clone())).await;
        check(code == StatusCode::OK && again["data"] == first["data"], format!("same submission again: {code} same receipt={}", again["data"] == first["data"]));

        let mut changed = body.clone();
        changed["consent_version"] = json!("mimir-e2e-test-2");
        let (code, v) = send("POST", "/screenings".into(), Some(changed)).await;
        check(code == StatusCode::CONFLICT && v["data"]["stored"] == false, format!("same submission, other body: {code} stored={}", v["data"]["stored"]));

        // 3. Refused by the admin, nothing stored: consent too old, B against the BMI.
        let (code, v) = send("POST", "/screenings".into(), Some(screening_at(&uuid::Uuid::new_v4().to_string(), now - chrono::Duration::hours(25)))).await;
        check(code == StatusCode::BAD_REQUEST && v["data"]["stored"] == false, format!("consent 25 h old: {code} stored={}", v["data"]["stored"]));
        let mut heavy = screening_at(&uuid::Uuid::new_v4().to_string(), now);
        heavy["weight_kg"] = json!(120.0); // BMI 41.5 at 170 cm, so B must be 1
        let (code, v) = send("POST", "/screenings".into(), Some(heavy)).await;
        check(code == StatusCode::BAD_REQUEST && v["data"]["stored"] == false, format!("B=0 at BMI 41.5: {code} stored={}", v["data"]["stored"]));

        // 4. Handoff: a ref and the admin's LIFF link carrying it.
        let handoff = json!({"score_low": 4, "score_high": 5, "items": body["items"], "package_id": recommend::PKG_HOME_TEST_WITH_DOCTOR,
                             "rule_id": "R3-high", "kiosk_id": "mimir-e2e-test", "record_id": record_id});
        let (code, v) = send("POST", "/handoff".into(), Some(handoff.clone())).await;
        let reference = v["data"]["ref"].as_str().unwrap_or("");
        let link = v["data"]["booking_url"].as_str().unwrap_or("");
        check(
            code == StatusCode::OK
                && v["status"] == "ok"
                && !reference.is_empty()
                && link.starts_with("https://")
                && link.contains(reference)
                && v["data"]["expires_at"].is_string(),
            format!("handoff: {code} {} ref={} link has ref={}", v["status"], !reference.is_empty(), link.contains(reference)),
        );

        // 5. Delete (always runs), then everything about the record is gone.
        let (code, v) = send("DELETE", format!("/screenings/{record_id}"), None).await;
        let deleted = code == StatusCode::OK && v["data"]["deleted"] == true;
        check(deleted, format!("delete {record_id}: {code} deleted={}", v["data"]["deleted"]));
        let (code, v) = send("DELETE", format!("/screenings/{record_id}"), None).await;
        check(code == StatusCode::OK && v["data"]["deleted"] == false, format!("delete again: {code} deleted={}", v["data"]["deleted"]));
        let (code, v) = send("POST", "/screenings".into(), Some(body)).await;
        check(
            code == StatusCode::GONE && v["data"]["deleted"] == true && v["data"]["stored"] == false,
            format!("same submission after delete: {code} {}", v["data"]),
        );
        let (code, v) = send("POST", "/handoff".into(), Some(handoff)).await;
        check(
            code == StatusCode::OK && v["status"] == "partial" && v["data"]["booking_url"] == plain,
            format!("handoff after delete: {code} {}", v["status"]),
        );

        // 6. Delete by submission (spec v1.4 item 2a). Before any POST: a
        // tombstone, so the late POST stores nothing.
        let early = uuid::Uuid::new_v4().to_string();
        let (code, v) = send("DELETE", format!("/submissions/{early}"), None).await;
        check(code == StatusCode::OK && v["data"]["deleted"] == false, format!("delete unseen submission first: {code} {}", v["data"]));
        let (code, v) = send("POST", "/screenings".into(), Some(screening_at(&early, now))).await;
        check(
            code == StatusCode::GONE && v["data"]["stored"] == false,
            format!("POST after its submission was deleted: {code} {}", v["data"]),
        );
        // With a live record: it goes, and the record id is gone too.
        let late = uuid::Uuid::new_v4().to_string();
        let (code, v) = send("POST", "/screenings".into(), Some(screening_at(&late, now))).await;
        let second = v["data"]["record_id"].as_str().map(str::to_string);
        check(code == StatusCode::OK && second.is_some(), format!("store second: {code} record_id={second:?}"));
        let (code, v) = send("DELETE", format!("/submissions/{late}"), None).await;
        let by_submission = code == StatusCode::OK && v["data"]["deleted"] == true;
        check(by_submission, format!("delete second by submission: {code} {}", v["data"]));
        if let Some(id) = &second {
            let (code, v) = send("DELETE", format!("/screenings/{id}"), None).await;
            check(
                code == StatusCode::OK && v["data"]["deleted"] == !by_submission,
                format!("second record afterwards (deleted here only if 2a failed): {code} {}", v["data"]),
            );
        }

        assert!(deleted, "record {record_id} may still be on the admin; delete it by hand");
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
