//! Chunk snapshots: the guideline text the cards quote, as Mimir holds it.
//!
//! The text is exported from Qdrant `source_chunks` (tenant megacare) into
//! OUMOUM_DATA_DIR, so the server checks quotes against a fixed file and
//! never needs Qdrant to answer. [`pack`] keeps only the chunks the cards
//! quote, which is what gets deployed.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;

use crate::cards::{Chunk, ChunkFile, KbFile};

/// A snapshot file as written to disk.
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub source_id: String,
    pub collection: String,
    pub tenant: String,
    pub qdrant_source_id: Value,
    pub exported_at: String,
    pub chunks: Vec<SnapshotChunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotChunk {
    pub chunk_id: String,
    pub text: String,
}

/// Chunks from one Qdrant scroll page (`result.points`). Points that are
/// not active, or lack a chunk id or text, are skipped and counted.
pub fn chunks_from_points(points: &[Value]) -> (Vec<SnapshotChunk>, usize) {
    let mut out = Vec::new();
    let mut skipped = 0;
    for p in points {
        let pl = &p["payload"];
        let active = match &pl["is_active"] {
            Value::Bool(b) => *b,
            Value::String(s) => s.eq_ignore_ascii_case("true"),
            Value::Null => true,
            _ => false,
        };
        let id = match &pl["chunk_id"] {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        match (active, id, pl["content"].as_str()) {
            (true, Some(chunk_id), Some(text)) => out.push(SnapshotChunk { chunk_id, text: text.to_string() }),
            _ => skipped += 1,
        }
    }
    (out, skipped)
}

/// Sort by chunk number (then text order for non-numbers) and refuse
/// duplicates, which would make a quote check ambiguous.
pub fn finish(mut chunks: Vec<SnapshotChunk>) -> Result<Vec<SnapshotChunk>, String> {
    chunks.sort_by(|a, b| match (a.chunk_id.parse::<u64>(), b.chunk_id.parse::<u64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        _ => a.chunk_id.cmp(&b.chunk_id),
    });
    for w in chunks.windows(2) {
        if w[0].chunk_id == w[1].chunk_id {
            return Err(format!("chunk {} appears twice", w[0].chunk_id));
        }
    }
    Ok(chunks)
}

/// Chunk ids each source's cards quote.
pub fn referenced(kb: &KbFile) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for c in &kb.cards {
        for e in &c.evidence {
            out.entry(e.source.clone()).or_default().insert(e.chunk_id.clone());
        }
    }
    out
}

/// The chunk file with only the chunks the cards quote.
pub fn pack(kb: &KbFile, file: &ChunkFile) -> Vec<Chunk> {
    let keep = referenced(kb).remove(&file.source_id).unwrap_or_default();
    file.chunks.iter().filter(|c| keep.contains(&c.chunk_id)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn active_points_become_chunks() {
        let points = vec![
            json!({"id": 9, "payload": {"chunk_id": "2", "content": "ข้อสอง", "is_active": true}}),
            json!({"id": 8, "payload": {"chunk_id": 1, "content": "ข้อหนึ่ง", "is_active": "True"}}),
            json!({"id": 7, "payload": {"chunk_id": "3", "content": "ปิดแล้ว", "is_active": false}}),
            json!({"id": 6, "payload": {"chunk_id": "4"}}),
        ];
        let (chunks, skipped) = chunks_from_points(&points);
        assert_eq!(skipped, 2);
        let chunks = finish(chunks).unwrap();
        assert_eq!(chunks.iter().map(|c| c.chunk_id.as_str()).collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!(chunks[0].text, "ข้อหนึ่ง");
    }

    #[test]
    fn numbers_sort_as_numbers_and_duplicates_are_refused() {
        let c = |id: &str| SnapshotChunk { chunk_id: id.into(), text: String::new() };
        let sorted = finish(vec![c("10"), c("9"), c("100")]).unwrap();
        assert_eq!(sorted.iter().map(|c| c.chunk_id.as_str()).collect::<Vec<_>>(), ["9", "10", "100"]);
        assert!(finish(vec![c("1"), c("1")]).is_err());
    }

    #[test]
    fn pack_keeps_only_quoted_chunks() {
        let kb: KbFile = serde_json::from_value(json!({
            "kb_version": "v", "sources": [{"id": "g", "type": "guideline", "title": "t", "chunks": "c.json"}],
            "cards": [{"id": "aa", "topic": "t", "label": "l", "answer": "ค่ะ", "asks": ["q"],
                       "evidence": [{"source": "g", "chunk_id": "2", "quote": "q"}, {"source": "g", "chunk_id": "5", "quote": "q"}]}]
        }))
        .unwrap();
        let file = ChunkFile {
            source_id: "g".into(),
            chunks: ["1", "2", "3", "5"].iter().map(|i| Chunk { chunk_id: i.to_string(), text: i.to_string() }).collect(),
        };
        let kept: Vec<_> = pack(&kb, &file).into_iter().map(|c| c.chunk_id).collect();
        assert_eq!(kept, ["2", "5"]);
        let other = ChunkFile { source_id: "unused".into(), chunks: file.chunks.clone() };
        assert!(pack(&kb, &other).is_empty());
    }
}
