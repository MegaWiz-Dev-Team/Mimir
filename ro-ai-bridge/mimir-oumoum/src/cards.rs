//! Knowledge cards for screen O7, and the check that lets a set load.
//!
//! A card is an answer written and checked before it reaches the kiosk: a
//! short spoken answer, the questions it answers, and the passages it rests
//! on, each quoted word for word from a source chunk that Mimir holds (the
//! Thai OSA guideline 2568 in `source_chunks`, tenant megacare). The model
//! never writes an answer; it can only pick a card.
//!
//! [`load`] refuses the whole set if any card breaks a rule, listing every
//! problem at once, so a set with one unchecked quote never goes live.
//!
//! The real set lives outside this public repo (OUMOUM_DATA_DIR); tests and
//! examples use made-up cards.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::envelope::Source;
use crate::safety::squash;

/// Longest spoken answer, in characters a reader voices: Thai vowel and tone
/// marks above or below a consonant are not counted. About 20 seconds of the
/// kiosk's Thai voice; confirm on the kiosk before go-live.
pub const MAX_SPOKEN_CHARS: usize = 160;
pub const MAX_TOPIC_CHARS: usize = 80;
pub const MAX_LABEL_CHARS: usize = 24;
pub const MIN_QUOTE_CHARS: usize = 15;
pub const MAX_NEXT: usize = 3;
pub const MAX_STARTERS: usize = 4;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KbFile {
    pub kb_version: String,
    pub sources: Vec<SourceDef>,
    pub cards: Vec<CardDef>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceDef {
    pub id: String,
    /// `guideline` or `manual`.
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    /// Path of the chunk snapshot, relative to the data dir.
    pub chunks: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardDef {
    pub id: String,
    /// Shown on screen above the answer: what was answered.
    pub topic: String,
    /// Button text when the card is offered as a next question.
    pub label: String,
    /// Spoken and shown. Ends with ค่ะ.
    pub answer: String,
    /// Questions this card answers, as people say them. Shown to the model,
    /// and an exact match skips the model.
    pub asks: Vec<String>,
    pub evidence: Vec<Evidence>,
    #[serde(default)]
    pub next: Vec<String>,
    #[serde(default)]
    pub starter: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub source: String,
    pub chunk_id: String,
    pub quote: String,
}

/// A chunk snapshot file: the text of each chunk as Mimir holds it.
#[derive(Debug, Clone, Deserialize)]
pub struct ChunkFile {
    pub source_id: String,
    pub chunks: Vec<Chunk>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Chunk {
    pub chunk_id: String,
    pub text: String,
}

/// Chunk text by source id, then chunk id.
pub type ChunkTexts = HashMap<String, HashMap<String, String>>;

/// A next question the kiosk can offer as a button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NextRef {
    pub card_id: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct CardStore {
    kb_version: String,
    sources: BTreeMap<String, SourceDef>,
    cards: Vec<CardDef>,
    by_id: HashMap<String, usize>,
}

/// Check every rule and build the store, or list every problem found.
pub fn load(kb: KbFile, chunks: &ChunkTexts) -> Result<CardStore, Vec<String>> {
    let mut errs = Vec::new();
    if kb.kb_version.trim().is_empty() {
        errs.push("kb_version is empty".to_string());
    }

    let mut sources = BTreeMap::new();
    for s in &kb.sources {
        if !matches!(s.kind.as_str(), "guideline" | "manual") {
            errs.push(format!("source {}: type must be guideline or manual, got {}", s.id, s.kind));
        }
        if s.title.trim().is_empty() {
            errs.push(format!("source {}: title is empty", s.id));
        }
        if !chunks.contains_key(&s.id) {
            errs.push(format!("source {}: no chunk snapshot loaded ({})", s.id, s.chunks));
        }
        if sources.insert(s.id.clone(), s.clone()).is_some() {
            errs.push(format!("source {}: duplicate id", s.id));
        }
    }

    let mut by_id = HashMap::new();
    for (i, c) in kb.cards.iter().enumerate() {
        if by_id.insert(c.id.clone(), i).is_some() {
            errs.push(format!("card {}: duplicate id", c.id));
        }
    }

    for c in &kb.cards {
        let mut bad = |m: String| errs.push(format!("card {}: {m}", c.id));
        let id_ok = (2..=40).contains(&c.id.len())
            && c.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !id_ok {
            bad(format!("id {:?} must be 2-40 of a-z 0-9 -", c.id));
        }
        if c.topic.trim().is_empty() || c.topic.chars().count() > MAX_TOPIC_CHARS {
            bad(format!("topic must be 1-{MAX_TOPIC_CHARS} characters"));
        }
        if c.label.trim().is_empty() || c.label.chars().count() > MAX_LABEL_CHARS {
            bad(format!("label must be 1-{MAX_LABEL_CHARS} characters"));
        }
        check_answer(&c.answer, &mut bad);
        if c.asks.is_empty() || c.asks.iter().any(|a| squash(a).is_empty()) {
            bad("asks must hold at least one non-empty question".to_string());
        }
        if c.evidence.is_empty() {
            bad("evidence is empty: every card rests on a quote".to_string());
        }
        for (n, e) in c.evidence.iter().enumerate() {
            let n = n + 1;
            let Some(texts) = chunks.get(&e.source).filter(|_| sources.contains_key(&e.source)) else {
                bad(format!("quote {n}: unknown source {}", e.source));
                continue;
            };
            let Some(text) = texts.get(&e.chunk_id) else {
                bad(format!("quote {n}: {} has no chunk {}", e.source, e.chunk_id));
                continue;
            };
            if e.quote.chars().filter(|ch| !ch.is_whitespace()).count() < MIN_QUOTE_CHARS {
                bad(format!("quote {n}: too short (min {MIN_QUOTE_CHARS} characters)"));
            } else if !quote_found(&e.quote, text) {
                bad(format!("quote {n}: not found word for word in {} chunk {}", e.source, e.chunk_id));
            }
        }
        if c.next.len() > MAX_NEXT {
            bad(format!("next holds more than {MAX_NEXT} cards"));
        }
        for n in &c.next {
            if *n == c.id {
                bad("next points at itself".to_string());
            } else if !by_id.contains_key(n) {
                bad(format!("next names unknown card {n}"));
            }
        }
    }

    let starters = kb.cards.iter().filter(|c| c.starter).count();
    if !(1..=MAX_STARTERS).contains(&starters) {
        errs.push(format!("{starters} starter cards; need 1-{MAX_STARTERS}"));
    }

    if errs.is_empty() {
        Ok(CardStore { kb_version: kb.kb_version, sources, cards: kb.cards, by_id })
    } else {
        Err(errs)
    }
}

fn check_answer(answer: &str, bad: &mut impl FnMut(String)) {
    if !answer.trim_end().ends_with(crate::PARTICLE) {
        bad(format!("answer must end with {}", crate::PARTICLE));
    }
    if answer.contains("ครับ") {
        bad("answer says ครับ, but Oum Oum says ค่ะ".to_string());
    }
    if answer.chars().any(|c| ('๐'..='๙').contains(&c)) {
        bad("answer uses Thai digits (use Arabic digits)".to_string());
    }
    let n = spoken_len(answer);
    if n > MAX_SPOKEN_CHARS {
        bad(format!("answer is {n} spoken characters (max {MAX_SPOKEN_CHARS})"));
    }
}

/// Thai vowel and tone marks written above or below a consonant.
fn is_thai_mark(c: char) -> bool {
    matches!(c, '\u{0E31}' | '\u{0E34}'..='\u{0E3A}' | '\u{0E47}'..='\u{0E4E}')
}

/// Characters a reader voices (Thai marks above/below a consonant skipped).
pub fn spoken_len(text: &str) -> usize {
    text.trim().chars().filter(|c| !is_thai_mark(*c)).count()
}

/// A quote counts as found when the chunk holds it after both lose their
/// whitespace: PDF text breaks lines and words at random places.
pub fn quote_found(quote: &str, chunk: &str) -> bool {
    let strip = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let q = strip(quote);
    !q.is_empty() && strip(chunk).contains(&q)
}

/// Spaces, case, a trailing question mark and polite endings removed.
fn question_key(text: &str) -> String {
    let mut s = squash(text);
    loop {
        let before = s.len();
        for end in ["?", "？", "ครับ", "คะ", "ค่ะ", "ค่า", "จ้า", "นะ"] {
            if let Some(t) = s.strip_suffix(end) {
                s = t.to_string();
            }
        }
        if s.len() == before {
            return s;
        }
    }
}

impl CardStore {
    pub fn kb_version(&self) -> &str {
        &self.kb_version
    }

    pub fn cards(&self) -> &[CardDef] {
        &self.cards
    }

    pub fn get(&self, id: &str) -> Option<&CardDef> {
        self.by_id.get(id).map(|i| &self.cards[*i])
    }

    /// Cards marked as starters, in file order.
    pub fn starters(&self) -> Vec<NextRef> {
        self.cards.iter().filter(|c| c.starter).map(next_ref).collect()
    }

    /// The card's next questions as buttons.
    pub fn next_for(&self, card: &CardDef) -> Vec<NextRef> {
        card.next.iter().filter_map(|id| self.get(id)).map(next_ref).collect()
    }

    /// The sources a card rests on, one entry per (source, chunk).
    pub fn sources_for(&self, card: &CardDef) -> Vec<Source> {
        let mut seen = HashSet::new();
        card.evidence
            .iter()
            .filter(|e| seen.insert((e.source.clone(), e.chunk_id.clone())))
            .filter_map(|e| {
                self.sources.get(&e.source).map(|s| Source {
                    id: s.id.clone(),
                    kind: s.kind.clone(),
                    title: s.title.clone(),
                    chunk_id: Some(e.chunk_id.clone()),
                })
            })
            .collect()
    }

    /// A card whose `asks` holds this question exactly (ignoring spaces,
    /// case, a question mark and a polite ending), so the model is not needed.
    pub fn exact_match(&self, question: &str) -> Option<&CardDef> {
        let key = question_key(question);
        if key.is_empty() {
            return None;
        }
        self.cards.iter().find(|c| c.asks.iter().any(|a| question_key(a) == key))
    }
}

fn next_ref(c: &CardDef) -> NextRef {
    NextRef { card_id: c.id.clone(), label: c.label.clone() }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub const SRC: &str = "test-guideline";
    pub const CHUNK_1: &str = "ภาวะหยุดหายใจขณะหลับ\nจากการอุดกั้น ทำให้ง่วงนอนกลางวัน และเพิ่มความเสี่ยง โรคความดันโลหิตสูง";
    pub const CHUNK_2: &str = "การรักษาหลักคือเครื่องอัดอากาศแรงดันบวก (CPAP) ใช้ทุกคืนขณะนอนหลับ";

    pub fn chunks() -> ChunkTexts {
        let mut m = HashMap::new();
        m.insert("1".to_string(), CHUNK_1.to_string());
        m.insert("2".to_string(), CHUNK_2.to_string());
        let mut all = HashMap::new();
        all.insert(SRC.to_string(), m);
        all
    }

    /// A valid made-up set of three cards.
    pub fn kb_json() -> serde_json::Value {
        json!({
            "kb_version": "test-1",
            "sources": [{"id": SRC, "type": "guideline", "title": "แนวทางทดสอบ", "chunks": "chunks/test.json"}],
            "cards": [
                {
                    "id": "osa-danger",
                    "topic": "หยุดหายใจขณะหลับอันตรายไหม",
                    "label": "อันตรายไหม",
                    "answer": "ถ้าไม่รักษา จะง่วงกลางวันและเสี่ยงความดันสูงขึ้น ข่าวดีคือรักษาได้ค่ะ",
                    "asks": ["หยุดหายใจตอนหลับอันตรายไหม", "อันตรายไหม"],
                    "evidence": [{"source": SRC, "chunk_id": "1", "quote": "ทำให้ง่วงนอนกลางวัน และเพิ่มความเสี่ยง"}],
                    "next": ["osa-treat"],
                    "starter": true
                },
                {
                    "id": "osa-treat",
                    "topic": "รักษาอย่างไร",
                    "label": "รักษาอย่างไร",
                    "answer": "การรักษาหลักคือใส่เครื่อง CPAP ทุกคืนตอนนอนค่ะ",
                    "asks": ["รักษาอย่างไร", "รักษายังไง"],
                    "evidence": [{"source": SRC, "chunk_id": "2", "quote": "การรักษาหลักคือเครื่องอัดอากาศแรงดันบวก (CPAP)"}],
                    "next": ["osa-danger", "cpap-what"],
                    "starter": true
                },
                {
                    "id": "cpap-what",
                    "topic": "CPAP คืออะไร",
                    "label": "CPAP คืออะไร",
                    "answer": "CPAP คือเครื่องเป่าลมผ่านหน้ากาก ช่วยไม่ให้ทางเดินหายใจตีบตอนหลับค่ะ",
                    "asks": ["CPAP คืออะไร"],
                    "evidence": [
                        {"source": SRC, "chunk_id": "2", "quote": "เครื่องอัดอากาศแรงดันบวก (CPAP) ใช้ทุกคืน"},
                        {"source": SRC, "chunk_id": "2", "quote": "ใช้ทุกคืนขณะนอนหลับ ที่"}
                    ]
                }
            ]
        })
    }

    fn kb(v: serde_json::Value) -> KbFile {
        serde_json::from_value(v).expect("kb json shape")
    }

    pub fn store() -> CardStore {
        let mut v = kb_json();
        // cpap-what's second quote is deliberately bad; drop it for a valid store.
        v["cards"][2]["evidence"].as_array_mut().unwrap().pop();
        load(kb(v), &chunks()).expect("valid set")
    }

    fn errors(v: serde_json::Value) -> Vec<String> {
        load(kb(v), &chunks()).expect_err("should be refused")
    }

    #[test]
    fn a_valid_set_loads() {
        let s = store();
        assert_eq!(s.kb_version(), "test-1");
        assert_eq!(s.cards().len(), 3);
        assert_eq!(s.get("osa-treat").unwrap().topic, "รักษาอย่างไร");
        assert!(s.get("nope").is_none());
    }

    #[test]
    fn a_quote_not_in_its_chunk_refuses_the_whole_set() {
        let e = errors(kb_json()); // cpap-what quote 2 is not in chunk 2
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].contains("cpap-what") && e[0].contains("quote 2"), "{e:?}");
    }

    #[test]
    fn quotes_match_across_pdf_line_breaks_but_not_altered_words() {
        assert!(quote_found("ภาวะหยุดหายใจขณะหลับจากการอุดกั้น", CHUNK_1));
        assert!(quote_found("ภาวะหยุดหายใจขณะหลับ จากการอุดกั้น", CHUNK_1));
        assert!(!quote_found("ภาวะหยุดหายใจขณะนอนจากการอุดกั้น", CHUNK_1));
        assert!(!quote_found("ความดันโลหิตสูงมาก", CHUNK_1));
    }

    #[test]
    fn every_problem_is_listed_at_once() {
        let mut v = kb_json();
        v["kb_version"] = json!("");
        let c = &mut v["cards"][0];
        c["answer"] = json!("ไม่มีคำลงท้าย");
        c["next"] = json!(["missing-card"]);
        c["evidence"][0]["chunk_id"] = json!("99");
        let e = errors(v);
        let all = e.join("\n");
        for needle in ["kb_version", "ค่ะ", "missing-card", "chunk 99", "cpap-what"] {
            assert!(all.contains(needle), "expected {needle} in:\n{all}");
        }
    }

    #[test]
    fn answer_rules() {
        let check = |answer: &str| {
            let mut v = kb_json();
            v["cards"][2]["evidence"].as_array_mut().unwrap().pop();
            v["cards"][0]["answer"] = json!(answer);
            load(kb(v), &chunks()).err().map(|e| e.join("\n")).unwrap_or_default()
        };
        assert!(check("ใช้ได้ค่ะ").is_empty());
        assert!(check("ใช้ได้ครับ").contains("ค่ะ"));
        assert!(check("โทร ๑๖๖๙ ค่ะ").contains("Thai digits"));
        let long = format!("{}ค่ะ", "ก".repeat(MAX_SPOKEN_CHARS));
        assert!(check(&long).contains("spoken"));
        // Marks above/below do not count toward the length.
        let marked = format!("{}ค่ะ", "กิ่".repeat(MAX_SPOKEN_CHARS / 2 - 2));
        assert!(check(&marked).is_empty(), "{}", check(&marked));
    }

    #[test]
    fn ids_labels_and_links_are_checked() {
        let mut v = kb_json();
        v["cards"][2]["evidence"].as_array_mut().unwrap().pop();
        v["cards"][1]["id"] = json!("osa-danger"); // duplicate
        v["cards"][2]["id"] = json!("Bad Id");
        v["cards"][0]["label"] = json!("ป้ายยาวเกินไปมากจนขึ้นปุ่มไม่พอดีเลยจริงๆ");
        v["cards"][0]["next"] = json!(["osa-danger"]); // itself
        v["cards"][0]["asks"] = json!([]);
        v["cards"][0]["evidence"] = json!([]);
        let all = errors(v).join("\n");
        for needle in ["duplicate", "Bad Id", "label", "itself", "asks", "evidence"] {
            assert!(all.contains(needle), "expected {needle} in:\n{all}");
        }
    }

    #[test]
    fn a_short_quote_or_unknown_source_is_refused() {
        let mut v = kb_json();
        v["cards"][2]["evidence"].as_array_mut().unwrap().pop();
        v["cards"][0]["evidence"][0]["quote"] = json!("ง่วงนอน");
        v["cards"][1]["evidence"][0]["source"] = json!("nowhere");
        let all = errors(v).join("\n");
        assert!(all.contains("too short"), "{all}");
        assert!(all.contains("nowhere"), "{all}");
    }

    #[test]
    fn starters_must_number_one_to_four() {
        let mut v = kb_json();
        v["cards"][2]["evidence"].as_array_mut().unwrap().pop();
        for c in v["cards"].as_array_mut().unwrap() {
            c["starter"] = json!(false);
        }
        assert!(errors(v).join("\n").contains("starter"));
    }

    #[test]
    fn starters_next_and_sources() {
        let s = store();
        assert_eq!(
            s.starters(),
            vec![
                NextRef { card_id: "osa-danger".into(), label: "อันตรายไหม".into() },
                NextRef { card_id: "osa-treat".into(), label: "รักษาอย่างไร".into() },
            ]
        );
        let treat = s.get("osa-treat").unwrap();
        assert_eq!(s.next_for(treat).iter().map(|n| n.card_id.as_str()).collect::<Vec<_>>(), ["osa-danger", "cpap-what"]);
        let src = s.sources_for(treat);
        assert_eq!(src.len(), 1);
        assert_eq!(src[0].id, SRC);
        assert_eq!(src[0].kind, "guideline");
        assert_eq!(src[0].title, "แนวทางทดสอบ");
        assert_eq!(src[0].chunk_id.as_deref(), Some("2"));
    }

    #[test]
    fn an_exact_question_skips_the_model() {
        let s = store();
        assert_eq!(s.exact_match("หยุดหายใจ ตอนหลับ อันตรายไหมคะ?").unwrap().id, "osa-danger");
        assert_eq!(s.exact_match("cpap คืออะไรครับ").unwrap().id, "cpap-what");
        assert!(s.exact_match("หยุดหายใจตอนหลับอันตรายแค่ไหน").is_none());
        assert!(s.exact_match("").is_none());
    }

    #[test]
    fn spoken_length_skips_marks() {
        assert_eq!(spoken_len("กิ่ง"), 2);
        assert_eq!(spoken_len("ค่ะ"), 2);
        assert_eq!(spoken_len("CPAP คือ"), 7, "the space counts as a pause; ื does not");
    }
}
