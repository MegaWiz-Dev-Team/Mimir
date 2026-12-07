//! Oum Oum knowledge cards: export the guideline text, check a set, pack it.
//!
//!   oumoum_kb export --qdrant URL --qdrant-source-id 1 --source th-osa-cpg-2568 --out FILE
//!                    [--tenant megacare] [--collection source_chunks]
//!       Write every active chunk of one source from Qdrant to a snapshot file.
//!   oumoum_kb check DIR
//!       Load DIR/kb.json and its snapshots exactly as mimir-api does; list
//!       every problem, exit 1 if any.
//!   oumoum_kb pack DIR OUT
//!       Check, then write kb.json and only the quoted chunks to OUT (what
//!       gets deployed). OUT is flat, one `<source id>.chunks.json` per
//!       source, so it fits a Kubernetes ConfigMap mounted as a directory.
//!   oumoum_kb eval DIR CASES --llm URL [--model NAME]
//!       Run each case question through the same rules and prompt as
//!       /api/v1/oumoum/ask and compare with the expected pick (a card id,
//!       NONE, REFUSE or EMERGENCY). Deterministic: no model grades a model.
//!       CASES: [{"q": "...", "want": "osa-danger"}, {"q": "...", "want": ["a", "b"]}, ...]
//!   oumoum_kb lines DIR
//!       Print, as JSON, every line Mimir can send the kiosk to speak with
//!       its speech id: the input of the clip render pipeline. A clip made
//!       from this list matches /api/v1/oumoum replies exactly.
//!
//! The data dir lives outside the public repo. Nothing here reads or writes
//! patient data: the chunks are guideline text.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use mimir_oumoum::cards::{ChunkFile, KbFile};
use mimir_oumoum::snapshot::{self, Snapshot};
use ro_ai_bridge::routes::oumoum::load_store;
use serde_json::{json, Value};

fn usage() -> ExitCode {
    eprintln!(
        "usage:\n  oumoum_kb export --qdrant URL --qdrant-source-id ID --source NAME --out FILE [--tenant T] [--collection C]\n  oumoum_kb check DIR\n  oumoum_kb pack DIR OUT\n  oumoum_kb eval DIR CASES --llm URL [--model NAME]\n  oumoum_kb lines DIR"
    );
    ExitCode::from(2)
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("export") => export(&args).await,
        Some("check") if args.len() == 2 => check(Path::new(&args[1])),
        Some("pack") if args.len() == 3 => pack(Path::new(&args[1]), Path::new(&args[2])),
        Some("eval") if args.len() >= 5 => eval(&args).await,
        Some("lines") if args.len() == 2 => lines(Path::new(&args[1])),
        _ => return usage(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn export(args: &[String]) -> Result<(), String> {
    let need = |n: &str| flag(args, n).ok_or_else(|| format!("{n} is required"));
    let qdrant = need("--qdrant")?;
    let source = need("--source")?;
    let out = PathBuf::from(need("--out")?);
    let raw_id = need("--qdrant-source-id")?;
    let tenant = flag(args, "--tenant").unwrap_or_else(|| mimir_oumoum::TENANT.into());
    let collection = flag(args, "--collection").unwrap_or_else(|| "source_chunks".into());
    let qdrant_id: Value = raw_id.parse::<i64>().map(Value::from).unwrap_or(Value::from(raw_id));

    let http = reqwest::Client::new();
    let url = format!("{}/collections/{collection}/points/scroll", qdrant.trim_end_matches('/'));
    let mut offset = Value::Null;
    let mut chunks = Vec::new();
    let mut skipped = 0;
    loop {
        let body = json!({
            "limit": 256,
            "offset": offset,
            "with_payload": ["chunk_id", "content", "is_active"],
            "with_vector": false,
            "filter": {"must": [
                {"key": "tenant_id", "match": {"value": tenant}},
                {"key": "source_id", "match": {"value": qdrant_id}}
            ]}
        });
        let page: Value = http
            .post(&url)
            .json(&body)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("qdrant scroll: {e}"))?
            .json()
            .await
            .map_err(|e| format!("qdrant scroll: {e}"))?;
        let points = page["result"]["points"].as_array().cloned().unwrap_or_default();
        let (got, skip) = snapshot::chunks_from_points(&points);
        chunks.extend(got);
        skipped += skip;
        offset = page["result"]["next_page_offset"].clone();
        if offset.is_null() {
            break;
        }
    }
    let chunks = snapshot::finish(chunks)?;
    if chunks.is_empty() {
        return Err(format!("no active chunks for tenant {tenant}, source_id {qdrant_id} in {collection}"));
    }
    let snap = Snapshot {
        source_id: source,
        collection,
        tenant,
        qdrant_source_id: qdrant_id,
        exported_at: chrono::Utc::now().to_rfc3339(),
        chunks,
    };
    write_json(&out, &serde_json::to_value(&snap).map_err(|e| e.to_string())?)?;
    println!("wrote {} chunks to {} ({} skipped: inactive or incomplete)", snap.chunks.len(), out.display(), skipped);
    Ok(())
}

fn check(dir: &Path) -> Result<(), String> {
    let store = load_store(dir).map_err(|e| {
        let list: Vec<_> = e.split("; ").map(|p| format!("  - {p}")).collect();
        format!("card set refused ({} problems):\n{}", list.len(), list.join("\n"))
    })?;
    println!(
        "ok: kb_version {}, {} cards, {} starters",
        store.kb_version(),
        store.cards().len(),
        store.starters().len()
    );
    Ok(())
}

fn lines(dir: &Path) -> Result<(), String> {
    let store = load_store(dir)?;
    let lines = mimir_oumoum::speech::spoken_lines(&store);
    let out = json!({"kb_version": store.kb_version(), "lines": lines});
    println!("{}", serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?);
    Ok(())
}

fn pack(dir: &Path, out: &Path) -> Result<(), String> {
    check(dir)?;
    let kb_text = std::fs::read_to_string(dir.join("kb.json")).map_err(|e| e.to_string())?;
    let kb: KbFile = serde_json::from_str(&kb_text).map_err(|e| e.to_string())?;
    let mut kb_json: Value = serde_json::from_str(&kb_text).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    for (i, s) in kb.sources.iter().enumerate() {
        let text = std::fs::read_to_string(dir.join(&s.chunks)).map_err(|e| format!("{}: {e}", s.chunks))?;
        let mut file_json: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let file: ChunkFile = serde_json::from_value(file_json.clone()).map_err(|e| e.to_string())?;
        let kept = snapshot::pack(&kb, &file);
        file_json["chunks"] = serde_json::to_value(&kept).map_err(|e| e.to_string())?;
        let flat = flat_name(&s.id)?;
        write_json(&out.join(&flat), &file_json)?;
        kb_json["sources"][i]["chunks"] = Value::String(flat.clone());
        println!("{} -> {flat}: kept {} of {} chunks", s.chunks, kept.len(), file.chunks.len());
    }
    write_json(&out.join("kb.json"), &kb_json)?;
    check(out)
}

/// A ConfigMap key: letters, digits, `-`, `_`, `.`.
fn flat_name(source_id: &str) -> Result<String, String> {
    let ok = !source_id.is_empty()
        && !source_id.starts_with('.')
        && source_id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    if !ok {
        return Err(format!("source id {source_id:?} cannot name a flat file"));
    }
    Ok(format!("{source_id}.chunks.json"))
}

fn write_json(path: &Path, v: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    std::fs::write(path, text + "\n").map_err(|e| format!("{}: {e}", path.display()))
}

/// What the kiosk would get, as the label a case expects.
fn label(data: &mimir_oumoum::ask::AskData) -> String {
    use mimir_oumoum::ask::Kind;
    match data.kind {
        Kind::Answer => data.card_id.clone().unwrap_or_default(),
        Kind::NotInKb => "NONE".into(),
        Kind::Refuse => "REFUSE".into(),
        Kind::Emergency => "EMERGENCY".into(),
    }
}

async fn eval(args: &[String]) -> Result<(), String> {
    use mimir_oumoum::ask::{self, AskInput, Step};
    use mimir_oumoum::matcher;
    use std::time::Instant;

    let store = load_store(Path::new(&args[1]))?;
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&args[2]).map_err(|e| e.to_string())?)
        .map_err(|e| format!("{}: {e}", args[2]))?;
    let llm = flag(args, "--llm").ok_or("--llm is required")?;
    let model = flag(args, "--model").unwrap_or_else(|| matcher::MODEL.into());
    let url = format!("{}/v1/chat/completions", llm.trim_end_matches('/'));
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;

    let (mut right, mut by_model, mut unusable) = (0usize, 0usize, 0usize);
    let mut model_ms: Vec<u128> = Vec::new();
    let mut misses: Vec<String> = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let q = case["q"].as_str().ok_or(format!("case {i}: no q"))?;
        // "want" is one pick, or a list when more than one is right.
        let wants: Vec<&str> = match &case["want"] {
            Value::String(w) => vec![w.as_str()],
            Value::Array(ws) => ws.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        if wants.is_empty() {
            return Err(format!("case {i}: no want"));
        }
        for w in &wants {
            if !["NONE", "REFUSE", "EMERGENCY"].contains(w) && store.get(w).is_none() {
                return Err(format!("case {i}: want {w} is not a card"));
            }
        }
        let want = wants.join("|");
        let got = match ask::start(&store, &AskInput::Question(q.to_string())).map_err(|e| e.to_string())? {
            Step::Done(r) => format!("{} (rule: {:?})", label(&r.data), r.via),
            Step::NeedModel(messages) => {
                by_model += 1;
                let t0 = Instant::now();
                let body = json!({"model": model, "messages": messages, "max_tokens": matcher::MAX_TOKENS,
                                  "temperature": 0.0, "stream": false});
                let reply: Value = http.post(&url).json(&body).send().await
                    .and_then(|r| r.error_for_status()).map_err(|e| format!("case {i}: {e}"))?
                    .json().await.map_err(|e| format!("case {i}: {e}"))?;
                model_ms.push(t0.elapsed().as_millis());
                let raw = reply["choices"][0]["message"]["content"].as_str().unwrap_or("");
                match ask::finish(&store, raw) {
                    Some(r) => label(&r.data),
                    None => {
                        unusable += 1;
                        format!("UNUSABLE {raw:?}")
                    }
                }
            }
        };
        let pick = got.split(' ').next().unwrap_or("");
        let ok = wants.contains(&pick);
        right += ok as usize;
        println!("{} {:>2} want {:<16} got {:<28} {}", if ok { "ok  " } else { "MISS" }, i + 1, want, got, q);
        if !ok {
            misses.push(format!("{q} → want {want}, got {got}"));
        }
    }
    model_ms.sort_unstable();
    let pct = |p: f64| model_ms.get(((model_ms.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(0);
    println!(
        "\n{right}/{} right · {by_model} went to the model ({unusable} unusable) · model latency p50 {} ms, p95 {} ms, max {} ms",
        cases.len(), pct(0.5), pct(0.95), model_ms.last().copied().unwrap_or(0)
    );
    if misses.is_empty() { Ok(()) } else { Err(format!("{} misses", misses.len())) }
}
