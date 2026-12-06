//! Screen O7: one question in, one checked answer out.
//!
//! Order, first match wins:
//! 1. a tapped card button → that card (no model);
//! 2. emergency words → the emergency line ([`crate::safety`]);
//! 3. a plain drug or diagnosis request → the refusal;
//! 4. the question is one of a card's `asks` → that card (no model);
//! 5. the model picks a card, NONE, REFUSE or EMERGENCY ([`crate::matcher`]).
//!
//! Every spoken word comes from a card or a fixed line in this crate.

use serde::{Deserialize, Serialize};

use crate::cards::{CardDef, CardStore, NextRef};
use crate::envelope::Source;
use crate::matcher::{self, Message, Pick};
use crate::safety::{self, Emergency, Refusal};
use crate::InputError;

pub const MAX_QUESTION_CHARS: usize = 300;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskRequest {
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub card_id: Option<String>,
    pub lang: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskInput {
    Question(String),
    Card(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Answer,
    NotInKb,
    Refuse,
    Emergency,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AskData {
    pub kind: Kind,
    pub answer: String,
    pub card_id: Option<String>,
    pub topic: Option<String>,
    pub next: Vec<NextRef>,
    pub kb_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub data: AskData,
    pub sources: Vec<Source>,
    /// How the answer was reached, for the log (never the question itself).
    pub via: Via,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    Button,
    EmergencyRule,
    RefusalRule,
    ExactMatch,
    Model,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Done(Reply),
    /// Send these messages to the model, then call [`finish`] with its reply.
    NeedModel(Vec<Message>),
}

/// Exactly one of `question` / `card_id`; Thai only; a question of
/// 1–300 characters.
pub fn validate(req: &AskRequest) -> Result<AskInput, InputError> {
    let bad = |m: &str| Err(InputError(m.to_string()));
    if req.lang != "th" {
        return bad("lang must be \"th\"");
    }
    match (&req.question, &req.card_id) {
        (Some(q), None) => {
            let q = q.split_whitespace().collect::<Vec<_>>().join(" ");
            let n = q.chars().count();
            if n == 0 {
                bad("question is empty")
            } else if n > MAX_QUESTION_CHARS {
                bad("question is longer than 300 characters")
            } else {
                Ok(AskInput::Question(q))
            }
        }
        (None, Some(id)) => Ok(AskInput::Card(id.trim().to_string())),
        _ => bad("send exactly one of question or card_id"),
    }
}

/// Everything that can be answered without the model.
pub fn start(store: &CardStore, input: &AskInput) -> Result<Step, InputError> {
    let q = match input {
        AskInput::Card(id) => {
            let card = store.get(id).ok_or_else(|| InputError(format!("unknown card_id {id}")))?;
            return Ok(Step::Done(card_reply(store, card, Via::Button)));
        }
        AskInput::Question(q) => q,
    };
    if let Some(e) = safety::emergency(q) {
        return Ok(Step::Done(emergency_reply(store, e, Via::EmergencyRule)));
    }
    if let Some(Refusal::Drug | Refusal::Diagnosis) = safety::refusal(q) {
        return Ok(Step::Done(fixed_reply(store, Kind::Refuse, safety::REFUSE, Via::RefusalRule)));
    }
    if let Some(card) = store.exact_match(q) {
        return Ok(Step::Done(card_reply(store, card, Via::ExactMatch)));
    }
    Ok(Step::NeedModel(matcher::prompt(store, q)))
}

/// Turn the model's reply into an answer. `None` = the reply was unusable;
/// the route answers `status: "error"` and the kiosk sends the person to
/// staff.
pub fn finish(store: &CardStore, model_reply: &str) -> Option<Reply> {
    Some(match matcher::parse(model_reply, store)? {
        Pick::Card(id) => card_reply(store, store.get(&id)?, Via::Model),
        Pick::NotInKb => fixed_reply(store, Kind::NotInKb, safety::NOT_IN_KB, Via::Model),
        Pick::Refuse => fixed_reply(store, Kind::Refuse, safety::REFUSE, Via::Model),
        Pick::Emergency => emergency_reply(store, Emergency::Body, Via::Model),
    })
}

fn card_reply(store: &CardStore, card: &CardDef, via: Via) -> Reply {
    Reply {
        data: AskData {
            kind: Kind::Answer,
            answer: card.answer.clone(),
            card_id: Some(card.id.clone()),
            topic: Some(card.topic.clone()),
            next: store.next_for(card),
            kb_version: store.kb_version().to_string(),
        },
        sources: store.sources_for(card),
        via,
    }
}

/// NOT_IN_KB or REFUSE: a fixed line, and the starters to try instead.
fn fixed_reply(store: &CardStore, kind: Kind, line: &str, via: Via) -> Reply {
    Reply {
        data: AskData {
            kind,
            answer: line.to_string(),
            card_id: None,
            topic: None,
            next: store.starters(),
            kb_version: store.kb_version().to_string(),
        },
        sources: Vec::new(),
        via,
    }
}

/// The emergency line alone: no buttons to pull attention from getting help.
fn emergency_reply(store: &CardStore, e: Emergency, via: Via) -> Reply {
    Reply {
        data: AskData {
            kind: Kind::Emergency,
            answer: e.answer().to_string(),
            card_id: None,
            topic: None,
            next: Vec::new(),
            kb_version: store.kb_version().to_string(),
        },
        sources: Vec::new(),
        via,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cards::tests::store;

    fn req(question: Option<&str>, card_id: Option<&str>, lang: &str) -> AskRequest {
        AskRequest {
            question: question.map(str::to_string),
            card_id: card_id.map(str::to_string),
            lang: lang.to_string(),
        }
    }

    fn done(step: Step) -> Reply {
        match step {
            Step::Done(r) => r,
            Step::NeedModel(_) => panic!("expected an answer without the model"),
        }
    }

    // ── validate ────────────────────────────────────────────────────────

    #[test]
    fn exactly_one_of_question_or_card() {
        assert_eq!(validate(&req(Some("อันตรายไหม"), None, "th")), Ok(AskInput::Question("อันตรายไหม".into())));
        assert_eq!(validate(&req(None, Some("osa-treat"), "th")), Ok(AskInput::Card("osa-treat".into())));
        assert!(validate(&req(None, None, "th")).is_err());
        assert!(validate(&req(Some("x"), Some("osa-treat"), "th")).is_err());
    }

    #[test]
    fn thai_only_and_a_sane_length() {
        assert!(validate(&req(Some("x"), None, "en")).is_err());
        assert!(validate(&req(Some("   "), None, "th")).is_err());
        let long = "ก".repeat(MAX_QUESTION_CHARS + 1);
        assert!(validate(&req(Some(&long), None, "th")).is_err());
        assert_eq!(
            validate(&req(Some("  อันตราย  ไหม "), None, "th")),
            Ok(AskInput::Question("อันตราย ไหม".into())),
            "trimmed and tidied"
        );
    }

    #[test]
    fn the_request_rejects_unknown_fields() {
        let bad = r#"{"question":"x","lang":"th","score_low":3}"#;
        assert!(serde_json::from_str::<AskRequest>(bad).is_err(), "no score goes to ask");
    }

    // ── without the model ───────────────────────────────────────────────

    #[test]
    fn a_button_answers_its_card_with_sources_and_next() {
        let s = store();
        let r = done(start(&s, &AskInput::Card("osa-treat".into())).unwrap());
        assert_eq!(r.via, Via::Button);
        assert_eq!(r.data.kind, Kind::Answer);
        assert_eq!(r.data.card_id.as_deref(), Some("osa-treat"));
        assert_eq!(r.data.topic.as_deref(), Some("รักษาอย่างไร"));
        assert_eq!(r.data.answer, s.get("osa-treat").unwrap().answer);
        assert_eq!(r.data.next.len(), 2);
        assert_eq!(r.data.kb_version, "test-1");
        assert_eq!(r.sources.len(), 1);
    }

    #[test]
    fn an_unknown_button_is_an_input_error() {
        assert!(start(&store(), &AskInput::Card("nope".into())).is_err());
    }

    #[test]
    fn emergency_words_win_over_everything() {
        let s = store();
        // Also an exact card question and a drug word: the emergency still wins.
        let r = done(start(&s, &AskInput::Question("เจ็บหน้าอก กินยาอะไร อันตรายไหม".into())).unwrap());
        assert_eq!(r.via, Via::EmergencyRule);
        assert_eq!(r.data.kind, Kind::Emergency);
        assert_eq!(r.data.answer, Emergency::Body.answer());
        assert!(r.data.card_id.is_none() && r.data.topic.is_none());
        assert!(r.data.next.is_empty(), "no distraction after an emergency");
        assert!(r.sources.is_empty());
    }

    #[test]
    fn a_plain_drug_question_is_refused_without_the_model() {
        let s = store();
        let r = done(start(&s, &AskInput::Question("ควรกินยาอะไรดี".into())).unwrap());
        assert_eq!(r.via, Via::RefusalRule);
        assert_eq!(r.data.kind, Kind::Refuse);
        assert_eq!(r.data.answer, safety::REFUSE);
        assert_eq!(r.data.next, s.starters(), "offer the starters instead");
    }

    #[test]
    fn an_exact_card_question_skips_the_model() {
        let s = store();
        let r = done(start(&s, &AskInput::Question("CPAP คืออะไรคะ".into())).unwrap());
        assert_eq!(r.via, Via::ExactMatch);
        assert_eq!(r.data.card_id.as_deref(), Some("cpap-what"));
    }

    #[test]
    fn other_questions_go_to_the_model() {
        let s = store();
        match start(&s, &AskInput::Question("ถ้าไม่รักษาจะเป็นอะไรไหม".into())).unwrap() {
            Step::NeedModel(m) => assert!(m[1].content.contains("ถ้าไม่รักษาจะเป็นอะไรไหม")),
            Step::Done(r) => panic!("answered without the model: {r:?}"),
        }
    }

    // ── after the model ─────────────────────────────────────────────────

    #[test]
    fn a_picked_card_is_answered() {
        let s = store();
        let r = finish(&s, "osa-danger").unwrap();
        assert_eq!(r.via, Via::Model);
        assert_eq!(r.data.kind, Kind::Answer);
        assert_eq!(r.data.card_id.as_deref(), Some("osa-danger"));
        assert_eq!(r.sources[0].chunk_id.as_deref(), Some("1"));
    }

    #[test]
    fn none_refuse_and_emergency_from_the_model_use_fixed_lines() {
        let s = store();
        let r = finish(&s, "NONE").unwrap();
        assert_eq!((r.data.kind, r.data.answer.as_str()), (Kind::NotInKb, safety::NOT_IN_KB));
        assert_eq!(r.data.next, s.starters());
        assert!(r.sources.is_empty());
        let r = finish(&s, "REFUSE").unwrap();
        assert_eq!((r.data.kind, r.data.answer.as_str()), (Kind::Refuse, safety::REFUSE));
        let r = finish(&s, "EMERGENCY").unwrap();
        assert_eq!((r.data.kind, r.data.answer.as_str()), (Kind::Emergency, Emergency::Body.answer()));
        assert!(r.data.next.is_empty());
    }

    #[test]
    fn an_unusable_model_reply_gives_no_answer() {
        let s = store();
        assert!(finish(&s, "").is_none());
        assert!(finish(&s, "หยุดหายใจขณะหลับรักษาได้ค่ะ").is_none(), "the model may not answer itself");
        assert!(finish(&s, "made-up-card").is_none());
    }

    #[test]
    fn the_reply_serialises_to_the_contract() {
        let s = store();
        let r = finish(&s, "NONE").unwrap();
        let v = serde_json::to_value(&r.data).unwrap();
        assert_eq!(v["kind"], "not_in_kb");
        assert!(v["card_id"].is_null() && v["topic"].is_null());
        assert_eq!(v["kb_version"], "test-1");
        assert!(v["next"].is_array());
    }

    #[test]
    fn refusal_kinds_share_one_line() {
        // Both plain refusals say the same thing; the kind is enough.
        let _ = (Refusal::Drug, Refusal::Diagnosis);
        let s = store();
        let r = done(start(&s, &AskInput::Question("ผมเป็นโรคนี้ไหม".into())).unwrap());
        assert_eq!(r.data.answer, safety::REFUSE);
    }
}
