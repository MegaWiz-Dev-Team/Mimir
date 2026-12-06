//! The examples in mimir-skills/oumoum-*/examples are what the code does:
//! each one runs through the crate and must give its expected output. Fields
//! only the HTTP route sets (latency, packages_read_at, stale, the handoff
//! reply from Mega Care) are not compared here.

use std::collections::HashMap;
use std::path::PathBuf;

use mimir_oumoum::ask::{self, AskRequest, Step};
use mimir_oumoum::cards::{self, CardStore, ChunkFile, ChunkTexts, KbFile};
use mimir_oumoum::handoff::{self, HandoffRequest};
use mimir_oumoum::recommend::{self, Package, RecommendRequest};
use mimir_oumoum::screening::{self, ScreeningRequest};
use serde_json::{json, Value};

fn here(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

fn read(path: PathBuf) -> Value {
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn examples(skill: &str) -> Vec<(String, Value)> {
    let dir = here(&format!("../../mimir-skills/{skill}/examples"));
    let mut out: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), read(p)))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(out.len() >= 3, "{skill}: the README asks for at least 3 examples");
    out
}

fn fixture_store() -> CardStore {
    let kb: KbFile = serde_json::from_value(read(here("tests/fixtures/kb.json"))).unwrap();
    let mut chunks = ChunkTexts::new();
    for s in &kb.sources {
        let f: ChunkFile = serde_json::from_value(read(here(&format!("tests/fixtures/{}", s.chunks)))).unwrap();
        let texts: HashMap<_, _> = f.chunks.into_iter().map(|c| (c.chunk_id, c.text)).collect();
        chunks.insert(s.id.clone(), texts);
    }
    cards::load(kb, &chunks).expect("fixture set loads")
}

#[test]
fn ask_examples_match_the_code() {
    let store = fixture_store();
    for (name, ex) in examples("oumoum-ask") {
        let want = &ex["expected_output"];
        assert_eq!(want["tool_name"], "oumoum_ask", "{name}");
        let req: AskRequest = serde_json::from_value(ex["input"].clone()).unwrap();
        let input = ask::validate(&req).unwrap_or_else(|e| panic!("{name}: {e}"));
        let reply = match ask::start(&store, &input).unwrap() {
            Step::Done(r) => {
                assert!(ex.get("model_reply").is_none(), "{name}: has a model_reply but never reaches the model");
                Some(r)
            }
            Step::NeedModel(_) => {
                let raw = ex["model_reply"].as_str().unwrap_or_else(|| panic!("{name}: reaches the model; give model_reply"));
                ask::finish(&store, raw)
            }
        };
        match reply {
            Some(r) => {
                assert_eq!(want["status"], "ok", "{name}");
                assert_eq!(serde_json::to_value(&r.data).unwrap(), want["data"], "{name}: data");
                assert_eq!(serde_json::to_value(&r.sources).unwrap(), want["sources"], "{name}: sources");
            }
            None => {
                assert_eq!(want["status"], "error", "{name}");
                assert_eq!(want["error_message"], "model reply unusable", "{name}");
                assert_eq!(want["data"], json!({}), "{name}");
            }
        }
    }
}

#[test]
fn recommend_examples_match_the_code() {
    for (name, ex) in examples("oumoum-recommend") {
        let want = &ex["expected_output"];
        let req: RecommendRequest = serde_json::from_value(ex["input"].clone()).unwrap();
        let answers = recommend::validate(&req).unwrap_or_else(|e| panic!("{name}: {e}"));
        let listed: Vec<Package> = serde_json::from_value(ex["portal_packages"].clone()).unwrap();
        let rec = recommend::recommend(&answers, &listed);
        let status = if rec.missing.is_empty() { "ok" } else { "partial" };
        assert_eq!(want["status"], status, "{name}");
        let mut got = serde_json::to_value(&rec).unwrap();
        let mut want_data = want["data"].clone();
        for route_only in ["packages_read_at", "stale"] {
            want_data.as_object_mut().unwrap().remove(route_only);
            got.as_object_mut().unwrap().remove(route_only);
        }
        assert_eq!(got, want_data, "{name}");
    }
}

#[test]
fn handoff_examples_match_the_code() {
    for (name, ex) in examples("oumoum-handoff") {
        let want = &ex["expected_output"];
        let req: HandoffRequest = serde_json::from_value(ex["input"].clone()).unwrap();
        match handoff::validate(&req) {
            Ok(plan) => {
                assert_ne!(want["status"], "error", "{name}");
                let sent = match plan.record_id {
                    Some(_) => serde_json::to_value(&plan.body).unwrap(),
                    None => Value::Null, // nothing goes to Mega Care
                };
                assert_eq!(sent, ex["sent_to_mega_care"], "{name}");
            }
            Err(e) => {
                assert_eq!(want["status"], "error", "{name}");
                assert_eq!(want["error_message"], e.0, "{name}");
            }
        }
    }
}

#[test]
fn screening_examples_match_the_code() {
    for (name, ex) in examples("oumoum-screening") {
        let want = &ex["expected_output"];
        assert_eq!(want["tool_name"], "oumoum_screening", "{name}");
        let parsed = serde_json::from_value::<ScreeningRequest>(ex["input"].clone())
            .map_err(|e| e.to_string())
            .and_then(|r| screening::validate(&r).map(|_| r).map_err(|e| e.0));
        assert_eq!(parsed.is_ok(), ex["shape_ok"].as_bool().unwrap(), "{name}: {parsed:?}");
        if parsed.is_err() {
            assert_eq!(want["data"], json!({"stored": false}), "{name}: a shape error stores nothing");
        }
        if let Ok(r) = parsed {
            assert_eq!(serde_json::to_value(&r).unwrap(), ex["input"], "{name}: sent on unchanged");
        }
    }
}
