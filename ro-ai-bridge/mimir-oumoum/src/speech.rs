//! Speech clips: the 3D Oum Oum saying one line, made ahead of time.
//!
//! Every word the kiosk speaks for Mimir is fixed: a card's answer, a line
//! in [`crate::safety`] or a rule's `say` in [`crate::recommend`]. So each
//! line can be rendered once as a video of Oum Oum speaking it, and the
//! kiosk plays the video instead of speaking the text itself.
//!
//! A clip is found by its line's [`speech_id`], a hash of the exact text.
//! When a card's wording changes, the old clip no longer matches, so no
//! speech is offered and the kiosk speaks the new text with its own voice.
//! It never plays words the card no longer says.
//!
//! The clips and their `index.json` are made outside this repo (the render
//! pipeline reads [`spoken_lines`] through `oumoum_kb lines`). This module
//! only checks the index; reading files is the caller's job.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cards::CardStore;
use crate::recommend::RULES;
use crate::safety::{self, Emergency};

/// Hex characters kept from the sha256 of a line: 64 bits, plenty for a few
/// hundred lines.
pub const ID_LEN: usize = 16;

/// The id of one spoken line: the first [`ID_LEN`] hex characters of the
/// sha256 of its exact UTF-8 text (no trimming, no normalising).
pub fn speech_id(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex.truncate(ID_LEN);
    hex
}

/// One line Mimir can send the kiosk to speak.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpokenLine {
    pub id: String,
    /// Where the line comes from: `card:<id>`, `safety:<name>` or `rule:<id>`.
    pub source: String,
    pub text: String,
}

/// Every line Mimir can send the kiosk to speak, once each: the cards' answers
/// in kb.json order, then the fixed safety lines, then the rules' lines.
pub fn spoken_lines(store: &CardStore) -> Vec<SpokenLine> {
    let mut all: Vec<(String, &str)> = Vec::new();
    for c in store.cards() {
        all.push((format!("card:{}", c.id), c.answer.as_str()));
    }
    all.push(("safety:not_in_kb".into(), safety::NOT_IN_KB));
    all.push(("safety:refuse".into(), safety::REFUSE));
    all.push(("safety:emergency_body".into(), Emergency::Body.answer()));
    all.push((
        "safety:emergency_self_harm".into(),
        Emergency::SelfHarm.answer(),
    ));
    for r in RULES.iter() {
        all.push((format!("rule:{}", r.id), r.say));
    }
    let mut seen = std::collections::HashSet::new();
    all.into_iter()
        .filter(|(_, text)| seen.insert(*text))
        .map(|(source, text)| SpokenLine {
            id: speech_id(text),
            source,
            text: text.to_string(),
        })
        .collect()
}

// ── the clip index ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexFile {
    voice: String,
    #[serde(default)]
    made_at: Option<String>,
    /// The card set the lines were read from (information only: each clip is
    /// matched by its own text).
    #[serde(default)]
    kb_version: Option<String>,
    #[serde(default)]
    idle: Option<FileEntry>,
    clips: Vec<ClipEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub file: String,
    pub duration_s: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClipEntry {
    id: String,
    text: String,
    file: String,
    duration_s: f64,
}

/// What a reply carries when a clip of its line exists. The kiosk fetches
/// `file` from `GET /api/v1/oumoum/speech/{file}`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpeechRef {
    pub id: String,
    pub file: String,
    pub duration_s: f64,
    pub voice: String,
}

/// The clips that passed every check.
#[derive(Debug, Clone)]
pub struct ClipIndex {
    voice: String,
    made_at: Option<String>,
    kb_version: Option<String>,
    idle: Option<FileEntry>,
    by_id: HashMap<String, FileEntry>,
}

/// A clip file name: letters, digits, `.`, `_`, `-`; no leading dot; ends in
/// `.mp4` or `.webm`. Nothing that could leave the clip folder.
pub fn plain_clip_name(name: &str) -> bool {
    let ok_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    let ok_ext = name.ends_with(".mp4") || name.ends_with(".webm");
    ok_chars && ok_ext && !name.starts_with('.') && name.len() <= 80
}

fn duration_ok(d: f64) -> bool {
    d.is_finite() && d > 0.0 && d <= 120.0
}

impl ClipIndex {
    /// Parse `index.json`. `has_file` says whether a file of that name is in
    /// the clip folder. A clip whose id is not [`speech_id`] of its text,
    /// whose file name is not plain, whose file is missing or whose duration
    /// is not 0–120 s is dropped, and the reason is returned with the index.
    /// A broken file or an empty `voice` is an error.
    pub fn from_json(
        json: &str,
        has_file: impl Fn(&str) -> bool,
    ) -> Result<(ClipIndex, Vec<String>), String> {
        let f: IndexFile = serde_json::from_str(json).map_err(|e| format!("index.json: {e}"))?;
        if f.voice.trim().is_empty() {
            return Err("index.json: voice is empty".into());
        }
        let mut dropped = Vec::new();
        let file_problem = |file: &str, d: f64| -> Option<String> {
            if !plain_clip_name(file) {
                Some(format!("{file}: not a plain clip file name"))
            } else if !duration_ok(d) {
                Some(format!("{file}: duration_s {d} is not 0–120"))
            } else if !has_file(file) {
                Some(format!("{file}: missing"))
            } else {
                None
            }
        };
        let idle = match f.idle {
            Some(e) => match file_problem(&e.file, e.duration_s) {
                Some(why) => {
                    dropped.push(format!("idle {why}"));
                    None
                }
                None => Some(e),
            },
            None => None,
        };
        let mut by_id = HashMap::new();
        for c in f.clips {
            let want = speech_id(&c.text);
            let why = if c.id != want {
                Some(format!(
                    "{}: id is not the hash of its text (want {want})",
                    c.id
                ))
            } else if by_id.contains_key(&c.id) {
                Some(format!("{}: listed twice", c.id))
            } else {
                file_problem(&c.file, c.duration_s).map(|w| format!("{}: {w}", c.id))
            };
            match why {
                Some(w) => dropped.push(w),
                None => {
                    by_id.insert(
                        c.id,
                        FileEntry {
                            file: c.file,
                            duration_s: c.duration_s,
                        },
                    );
                }
            }
        }
        Ok((
            ClipIndex {
                voice: f.voice,
                made_at: f.made_at,
                kb_version: f.kb_version,
                idle,
                by_id,
            },
            dropped,
        ))
    }

    /// The clip of exactly this text, if there is one.
    pub fn for_text(&self, text: &str) -> Option<SpeechRef> {
        let id = speech_id(text);
        self.by_id.get(&id).map(|e| SpeechRef {
            id,
            file: e.file.clone(),
            duration_s: e.duration_s,
            voice: self.voice.clone(),
        })
    }

    /// Whether `file` is a clip or the idle loop in this index. Only these
    /// files are ever served.
    pub fn lists_file(&self, file: &str) -> bool {
        self.idle.as_ref().is_some_and(|e| e.file == file)
            || self.by_id.values().any(|e| e.file == file)
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    pub fn voice(&self) -> &str {
        &self.voice
    }

    /// What the kiosk needs to fetch everything ahead of time.
    pub fn summary(&self) -> serde_json::Value {
        let mut clips: Vec<_> = self
            .by_id
            .iter()
            .map(
                |(id, e)| serde_json::json!({"id": id, "file": e.file, "duration_s": e.duration_s}),
            )
            .collect();
        clips.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        serde_json::json!({
            "voice": self.voice,
            "made_at": self.made_at,
            "kb_version": self.kb_version,
            "idle": self.idle,
            "clips": clips,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cards::tests::store;
    use serde_json::json;

    #[test]
    fn the_id_is_the_start_of_the_sha256_of_the_exact_text() {
        // python3 -c "import hashlib;print(hashlib.sha256('ข้อนี้ถามแพทย์ดีกว่าค่ะ'.encode()).hexdigest()[:16])"
        assert_eq!(speech_id("ข้อนี้ถามแพทย์ดีกว่าค่ะ"), "84386abc4ca39919");
        assert_eq!(speech_id("ค่ะ"), "b624a96cd8d9219d");
        assert_ne!(
            speech_id("ค่ะ "),
            speech_id("ค่ะ"),
            "no trimming: a changed line is a new line"
        );
        assert_eq!(speech_id("x").len(), ID_LEN);
    }

    #[test]
    fn every_line_mimir_can_send_is_listed_once() {
        let s = store();
        let lines = spoken_lines(&s);
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        for c in s.cards() {
            assert!(texts.contains(&c.answer.as_str()), "card {}", c.id);
        }
        for fixed in [
            safety::NOT_IN_KB,
            safety::REFUSE,
            Emergency::Body.answer(),
            Emergency::SelfHarm.answer(),
        ] {
            assert!(texts.contains(&fixed), "{fixed}");
        }
        for r in RULES.iter() {
            assert!(texts.contains(&r.say), "rule {}", r.id);
        }
        let mut ids: Vec<&str> = lines.iter().map(|l| l.id.as_str()).collect();
        let n = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), n, "ids are unique");
        for l in &lines {
            assert_eq!(l.id, speech_id(&l.text), "{}", l.source);
        }
        assert_eq!(lines[0].source, format!("card:{}", s.cards()[0].id));
    }

    fn index(clips: serde_json::Value) -> String {
        json!({"voice": "test-voice", "made_at": "2026-12-07T15:00:00+07:00",
               "idle": {"file": "idle-1.mp4", "duration_s": 6.0}, "clips": clips})
        .to_string()
    }

    fn clip(text: &str, file: &str) -> serde_json::Value {
        json!({"id": speech_id(text), "text": text, "file": file, "duration_s": 3.5})
    }

    #[test]
    fn a_clip_is_found_by_its_exact_text() {
        let (ix, dropped) =
            ClipIndex::from_json(&index(json!([clip(safety::NOT_IN_KB, "a.mp4")])), |_| true)
                .unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        let r = ix.for_text(safety::NOT_IN_KB).expect("clip");
        assert_eq!(
            r,
            SpeechRef {
                id: "84386abc4ca39919".into(),
                file: "a.mp4".into(),
                duration_s: 3.5,
                voice: "test-voice".into()
            }
        );
        assert!(
            ix.for_text("ข้อนี้ถามแพทย์ดีกว่าค่ะ!").is_none(),
            "one character more = no clip"
        );
        assert!(ix.lists_file("a.mp4") && ix.lists_file("idle-1.mp4"));
        assert!(!ix.lists_file("b.mp4"));
        assert_eq!(ix.len(), 1);
    }

    #[test]
    fn a_clip_with_the_wrong_id_a_bad_name_or_no_file_is_dropped() {
        let mut wrong_id = clip("ค่ะ", "w.mp4");
        wrong_id["id"] = json!(speech_id("อื่น"));
        let mut too_long = clip("ยาวไปค่ะ", "long.mp4");
        too_long["duration_s"] = json!(600.0);
        let clips = json!([
            wrong_id,
            clip("หนึ่งค่ะ", "../x.mp4"),
            clip("สองค่ะ", "a/b.mp4"),
            clip("สามค่ะ", ".hidden.mp4"),
            clip("สี่ค่ะ", "x.exe"),
            clip("ห้าค่ะ", "gone.mp4"),
            too_long,
            clip("หกค่ะ", "ok.mp4"),
            clip("หกค่ะ", "ok2.mp4"),
        ]);
        let (ix, dropped) = ClipIndex::from_json(&index(clips), |f| f != "gone.mp4").unwrap();
        assert_eq!(ix.len(), 1, "{dropped:?}");
        assert!(ix.for_text("หกค่ะ").is_some());
        assert_eq!(dropped.len(), 8, "{dropped:?}");
        assert!(dropped.iter().any(|d| d.contains("not the hash")));
        assert!(dropped.iter().any(|d| d.contains("missing")));
        assert!(dropped.iter().any(|d| d.contains("listed twice")));
        assert!(!ix.lists_file("../x.mp4"));
    }

    #[test]
    fn a_missing_idle_file_is_dropped_but_the_clips_stay() {
        let (ix, dropped) =
            ClipIndex::from_json(&index(json!([clip("ค่ะ", "a.mp4")])), |f| {
                f != "idle-1.mp4"
            })
            .unwrap();
        assert_eq!(ix.len(), 1);
        assert!(!ix.lists_file("idle-1.mp4"));
        assert_eq!(ix.summary()["idle"], serde_json::Value::Null);
        assert!(dropped[0].starts_with("idle"), "{dropped:?}");
    }

    #[test]
    fn a_broken_index_or_no_voice_is_an_error() {
        assert!(ClipIndex::from_json("{", |_| true).is_err());
        assert!(ClipIndex::from_json(r#"{"voice": " ", "clips": []}"#, |_| true).is_err());
        assert!(
            ClipIndex::from_json(r#"{"voice": "v", "clips": [], "extra": 1}"#, |_| true).is_err()
        );
    }

    #[test]
    fn the_summary_lists_what_to_fetch() {
        let (ix, _) = ClipIndex::from_json(&index(json!([clip("ค่ะ", "a.mp4")])), |_| true).unwrap();
        let s = ix.summary();
        assert_eq!(s["voice"], "test-voice");
        assert_eq!(s["idle"]["file"], "idle-1.mp4");
        assert_eq!(
            s["clips"][0],
            json!({"id": "b624a96cd8d9219d", "file": "a.mp4", "duration_s": 3.5})
        );
        assert!(
            s["clips"][0].get("text").is_none(),
            "the kiosk already has the text"
        );
    }
}
