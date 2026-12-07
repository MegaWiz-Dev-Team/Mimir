//! Kiosk screening records: everyone who consents at the kiosk gets one in
//! the Mega Care admin backend (admin API contract agreed 6 Dec 2026; the
//! product owner chose to route it through Mimir).
//!
//! Mimir checks the **shape** only: the exact fields, the allowed values,
//! nothing else. Whether the answers, items, scores, BMI and consent time
//! agree is the admin backend's rule; checking it here too would make two
//! rule sets that can disagree. A record the admin refuses comes back to
//! the kiosk with the admin's reason.
//!
//! The request is re-serialised from these types before it is sent, so a
//! field the kiosk added by mistake (a name, a phone) can never pass.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::recommend::ITEMS;
use crate::InputError;

pub const ANSWER_KEYS: [&str; 6] = ["S", "T", "O", "P", "A", "G"];

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScreeningRequest {
    pub submission_id: String,
    pub consent_version: String,
    pub consented_at: String,
    pub kiosk_id: String,
    pub answers: BTreeMap<String, String>,
    pub weight_kg: Option<f64>,
    pub height_cm: Option<f64>,
    pub score_low: i64,
    pub score_high: i64,
    pub items: BTreeMap<String, Option<i64>>,
}

/// What the admin backend returns for a stored record.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ScreeningReceipt {
    pub record_id: String,
    pub code: String,
    pub delete_after: String,
}

/// A uuid v4 in its 36-character form.
pub fn is_uuid_v4(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            14 => *c == b'4',
            _ => c.is_ascii_hexdigit(),
        })
}

/// An id that is safe in a URL path: 1–80 of `A-Z a-z 0-9 - _`.
pub fn is_path_id(s: &str) -> bool {
    (1..=80).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn validate(req: &ScreeningRequest) -> Result<(), InputError> {
    let bad = |m: String| Err(InputError(m));
    if !is_uuid_v4(&req.submission_id) {
        return bad("submission_id must be a uuid v4".into());
    }
    if !(1..=64).contains(&req.consent_version.chars().count()) {
        return bad("consent_version must be 1-64 characters".into());
    }
    if req.consented_at.trim().is_empty() || req.consented_at.len() > 40 {
        return bad("consented_at must be an ISO 8601 time with offset".into());
    }
    let k = &req.kiosk_id;
    if !((1..=40).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')) {
        return bad("kiosk_id must be 1-40 of A-Z a-z 0-9 - _".into());
    }
    if req.answers.len() != ANSWER_KEYS.len() {
        return bad(format!("answers must have exactly the keys {}", ANSWER_KEYS.join(",")));
    }
    for key in ANSWER_KEYS {
        let allowed: &[&str] = match key {
            "A" => &["yes", "no"],
            "G" => &["male", "female"],
            _ => &["yes", "no", "unsure"],
        };
        match req.answers.get(key) {
            None => return bad(format!("answers.{key} is missing")),
            Some(v) if !allowed.contains(&v.as_str()) => {
                return bad(format!("answers.{key} must be one of {}", allowed.join("|")))
            }
            Some(_) => {}
        }
    }
    if req.items.len() != ITEMS.len() {
        return bad(format!("items must have exactly the keys {}", ITEMS.join(",")));
    }
    for key in ITEMS {
        match req.items.get(key) {
            None => return bad(format!("items.{key} is missing")),
            Some(Some(v)) if *v != 0 && *v != 1 => return bad(format!("items.{key} must be 0, 1 or null")),
            Some(_) => {}
        }
    }
    if !(0..=8).contains(&req.score_low) || !(0..=8).contains(&req.score_high) {
        return bad("scores must be 0-8".into());
    }
    for (name, v) in [("weight_kg", req.weight_kg), ("height_cm", req.height_cm)] {
        if v.is_some_and(|x| !x.is_finite()) {
            return bad(format!("{name} must be a number or null"));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{json, Value};

    pub fn body() -> Value {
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

    fn parse(v: Value) -> Result<ScreeningRequest, String> {
        let r: ScreeningRequest = serde_json::from_value(v).map_err(|e| e.to_string())?;
        validate(&r).map_err(|e| e.0)?;
        Ok(r)
    }

    #[test]
    fn a_well_formed_record_passes_and_round_trips() {
        let r = parse(body()).unwrap();
        let back = serde_json::to_value(&r).unwrap();
        assert_eq!(back, body(), "what is sent on equals what the kiosk sent");
        // A whole number from the kiosk is forwarded as the same number.
        let mut v = body();
        v["height_cm"] = json!(170);
        assert_eq!(parse(v).unwrap().height_cm, Some(170.0));
    }

    #[test]
    fn no_extra_field_can_pass_at_any_level() {
        for path in [vec!["name"], vec!["answers", "phone"], vec!["items", "X"]] {
            let mut v = body();
            let mut at = &mut v;
            for p in &path[..path.len() - 1] {
                at = &mut at[*p];
            }
            at[path[path.len() - 1]] = json!("0812345678");
            assert!(parse(v).is_err(), "{path:?}");
        }
    }

    #[test]
    fn missing_keys_and_odd_values_are_refused() {
        let cases: Vec<(&str, Value)> = vec![
            ("answers.A=unsure", json!({"answers": {"S":"yes","T":"yes","O":"unsure","P":"no","A":"unsure","G":"male"}})),
            ("answers.G=other", json!({"answers": {"S":"yes","T":"yes","O":"unsure","P":"no","A":"yes","G":"x"}})),
            ("answers missing P", json!({"answers": {"S":"yes","T":"yes","O":"unsure","A":"yes","G":"male"}})),
            ("items.B=2", json!({"items": {"S":1,"T":1,"O":null,"P":0,"B":2,"A":1,"N":0,"G":1}})),
            ("items missing N", json!({"items": {"S":1,"T":1,"O":null,"P":0,"B":0,"A":1,"G":1}})),
            ("submission_id", json!({"submission_id": "not-a-uuid"})),
            ("submission_id v1", json!({"submission_id": "3f1c2b9e-8d47-1a1b-9c2e-5f6a7b8c9d0e"})),
            ("kiosk_id", json!({"kiosk_id": "ตู้ 1"})),
            ("consent_version", json!({"consent_version": ""})),
            ("score", json!({"score_high": 9})),
        ];
        for (name, patch) in cases {
            let mut v = body();
            for (k, val) in patch.as_object().unwrap() {
                v[k] = val.clone();
            }
            assert!(parse(v).is_err(), "{name}");
        }
    }

    #[test]
    fn weight_and_height_may_be_null() {
        let mut v = body();
        v["weight_kg"] = Value::Null;
        v["height_cm"] = Value::Null;
        v["items"]["B"] = Value::Null;
        v["score_high"] = json!(6);
        assert!(parse(v).is_ok());
    }

    #[test]
    fn consistency_is_left_to_the_admin_backend() {
        // B disagrees with the BMI and the scores with the items: the admin
        // answers 422 for these; Mimir does not keep a second rule set.
        let mut v = body();
        v["items"]["B"] = json!(1);
        v["score_low"] = json!(0);
        assert!(parse(v).is_ok());
    }

    #[test]
    fn path_ids_are_safe() {
        assert!(is_path_id("ks_9f2A-x"));
        for bad in ["", "a/b", "a b", "../x", &"a".repeat(81)] {
            assert!(!is_path_id(bad), "{bad:?}");
        }
    }
}
