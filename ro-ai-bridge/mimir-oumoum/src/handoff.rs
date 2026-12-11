//! Screen O6: hand the screening over to Mega Care.
//!
//! The person's record is already in the admin backend (see
//! [`crate::screening`]); the handoff asks the admin for a short-lived ref on
//! that record and gets back the LIFF link for the QR code (Mega Care
//! admin API contract). The person names themself later, on their
//! own phone, by logging in to LINE.
//!
//! Since spec v1.5 (item 11) the kiosk hands over everyone who consented.
//! `rule_id` and `package_id` come as a pair, only when a package was
//! recommended; exactly one of them is refused.
//!
//! The kiosk still sends the answers and scores, because Mimir checks that
//! the rule and package it was shown are what the rules give for these
//! answers. The admin gets only `{rule_id, package_id}`, or `{}` without a
//! package. Without a `record_id` (the person used the kiosk without storing
//! data) nothing is sent and the kiosk shows the plain booking link.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::recommend::{self, RecommendRequest};
use crate::screening::is_path_id;
use crate::InputError;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffRequest {
    pub score_low: i64,
    pub score_high: i64,
    pub items: BTreeMap<String, Option<i64>>,
    /// With `rule_id` when a package was recommended; both absent (or both
    /// null) otherwise.
    #[serde(default)]
    pub package_id: Option<String>,
    #[serde(default)]
    pub rule_id: Option<String>,
    pub kiosk_id: String,
    /// The admin record from `POST /screenings`; absent = nothing stored.
    #[serde(default)]
    pub record_id: Option<String>,
}

/// A checked handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffPlan {
    pub record_id: Option<String>,
    pub kiosk_id: String,
    pub body: HandoffBody,
}

/// What the admin backend receives on `POST /screenings/{record_id}/handoff`:
/// both fields, or neither (left out of the JSON) when no package was
/// recommended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HandoffBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_id: Option<String>,
}

/// `rule_id` and `package_id` come together or not at all. The route
/// answers 422 when only one came, and sends nothing.
pub fn check_package_pair(req: &HandoffRequest) -> Result<(), InputError> {
    match (&req.rule_id, &req.package_id) {
        (Some(_), None) | (None, Some(_)) => Err(InputError(
            "rule_id and package_id go together: send both, or neither when no package was recommended".into(),
        )),
        _ => Ok(()),
    }
}

pub fn validate(req: &HandoffRequest) -> Result<HandoffPlan, InputError> {
    check_package_pair(req)?;
    let answers = recommend::validate(&RecommendRequest {
        score_low: req.score_low,
        score_high: req.score_high,
        items: req.items.clone(),
    })?;
    let rule = recommend::rule_for(&answers);
    let body = match (&req.rule_id, &req.package_id) {
        (Some(rule_id), Some(package_id)) => {
            if rule.id != rule_id {
                return Err(InputError(format!(
                    "rule_id {rule_id} does not match these answers (the rules give {})",
                    rule.id
                )));
            }
            if !rule.picks.iter().any(|(id, _)| id == package_id) {
                return Err(InputError(format!("package {package_id} is not one {} recommends", rule.id)));
            }
            HandoffBody { rule_id: Some(rule.id.to_string()), package_id: Some(package_id.clone()) }
        }
        // No package recommended: the answers are checked above; nothing to match.
        _ => HandoffBody { rule_id: None, package_id: None },
    };
    let k = &req.kiosk_id;
    let kiosk_ok = (1..=40).contains(&k.len())
        && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !kiosk_ok {
        return Err(InputError("kiosk_id must be 1-40 of A-Z a-z 0-9 - _".into()));
    }
    if let Some(id) = &req.record_id {
        if !is_path_id(id) {
            return Err(InputError("record_id must be 1-80 of A-Z a-z 0-9 - _".into()));
        }
    }
    Ok(HandoffPlan {
        record_id: req.record_id.clone(),
        kiosk_id: k.clone(),
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recommend::ITEMS;

    fn req(rule: &str, package: &str, kiosk: &str) -> HandoffRequest {
        let items = [("S", Some(1)), ("T", Some(1)), ("O", Some(0)), ("P", Some(1)), ("B", Some(0)), ("A", Some(1)), ("N", None), ("G", Some(1))]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        HandoffRequest {
            score_low: 5,
            score_high: 6,
            items,
            package_id: Some(package.into()),
            rule_id: Some(rule.into()),
            kiosk_id: kiosk.into(),
            record_id: Some("ks_abc123".into()),
        }
    }

    #[test]
    fn a_package_the_rules_gave_is_handed_over() {
        let p = validate(&req("R3-high", recommend::PKG_HOME_TEST_WITH_DOCTOR, "kiosk-01")).unwrap();
        assert_eq!(p.record_id.as_deref(), Some("ks_abc123"));
        assert_eq!(p.body, HandoffBody { rule_id: Some("R3-high".into()), package_id: Some(recommend::PKG_HOME_TEST_WITH_DOCTOR.into()) });
        // The second pick of the same rule is fine too.
        assert!(validate(&req("R3-high", recommend::PKG_DOCTOR, "kiosk-01")).is_ok());
    }

    #[test]
    fn the_admin_gets_only_rule_and_package() {
        let p = validate(&req("R3-high", recommend::PKG_DOCTOR, "kiosk-01")).unwrap();
        let v = serde_json::to_value(&p.body).unwrap();
        let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["package_id", "rule_id"]);
    }

    #[test]
    fn no_record_id_is_allowed_and_means_nothing_stored() {
        let mut r = req("R3-high", recommend::PKG_DOCTOR, "kiosk-01");
        r.record_id = None;
        assert_eq!(validate(&r).unwrap().record_id, None);
    }

    #[test]
    fn a_record_id_unsafe_in_a_path_is_refused() {
        for bad in ["../x", "a/b", "", "a b"] {
            let mut r = req("R3-high", recommend::PKG_DOCTOR, "kiosk-01");
            r.record_id = Some(bad.into());
            assert!(validate(&r).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_rule_or_package_the_answers_did_not_give_is_refused() {
        assert!(validate(&req("R4-mid", recommend::PKG_DOCTOR, "kiosk-01")).is_err(), "wrong rule");
        assert!(validate(&req("R3-high", "SLEEP CHECK BASIC", "kiosk-01")).is_err(), "not picked");
    }

    #[test]
    fn low_risk_has_nothing_to_hand_over() {
        let mut r = req("R1-low", recommend::PKG_DOCTOR, "kiosk-01");
        r.items = ITEMS.iter().map(|k| (k.to_string(), Some(0))).collect();
        r.score_low = 0;
        r.score_high = 0;
        assert!(validate(&r).is_err());
    }

    #[test]
    fn bad_scores_or_kiosk_ids_are_refused() {
        let mut r = req("R3-high", recommend::PKG_DOCTOR, "kiosk-01");
        r.score_low = 4;
        assert!(validate(&r).is_err(), "score disagrees with items");
        for kiosk in ["", "kiosk 01", "ตู้1", &"k".repeat(41)] {
            assert!(validate(&req("R3-high", recommend::PKG_DOCTOR, kiosk)).is_err(), "{kiosk:?}");
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        let bad = r#"{"score_low":0,"score_high":0,"items":{},"package_id":"x","rule_id":"x","kiosk_id":"k","phone":"0812345678"}"#;
        assert!(serde_json::from_str::<HandoffRequest>(bad).is_err());
    }

    const HIGH: &str = r#"{"S":1,"T":1,"O":0,"P":1,"B":0,"A":1,"N":0,"G":1}"#;
    const LOW: &str = r#"{"S":1,"T":0,"O":0,"P":0,"B":0,"A":0,"N":0,"G":0}"#;

    /// A kiosk body with these answers plus `extra` (rule_id / package_id).
    fn body(score: i64, items: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut v = serde_json::json!({"score_low": score, "score_high": score, "items": serde_json::from_str::<serde_json::Value>(items).unwrap(),
                                       "kiosk_id": "kiosk-01", "record_id": "ks_abc123"});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }

    #[test]
    fn without_a_package_the_answers_are_checked_and_the_admin_gets_neither_field() {
        // High risk with no package shown (none could be listed) and low risk
        // (no package to show): both handed over, fields absent or both null.
        for (score, items) in [(5, HIGH), (1, LOW)] {
            for extra in [serde_json::json!({}), serde_json::json!({"rule_id": null, "package_id": null})] {
                let r: HandoffRequest = serde_json::from_value(body(score, items, extra.clone())).expect("a body without a package parses");
                let p = validate(&r).unwrap();
                assert_eq!(p.record_id.as_deref(), Some("ks_abc123"));
                assert_eq!(serde_json::to_value(&p.body).unwrap(), serde_json::json!({}), "score {score}, {extra}");
            }
        }
        let r: HandoffRequest = serde_json::from_value(body(4, HIGH, serde_json::json!({}))).expect("parses");
        assert!(validate(&r).is_err(), "the score must still match the items");
    }

    #[test]
    fn only_one_of_rule_and_package_is_refused() {
        for extra in [
            serde_json::json!({"rule_id": "R3-high"}),
            serde_json::json!({"package_id": recommend::PKG_DOCTOR}),
            serde_json::json!({"rule_id": "R3-high", "package_id": null}),
            serde_json::json!({"rule_id": null, "package_id": recommend::PKG_DOCTOR}),
        ] {
            let r: HandoffRequest = serde_json::from_value(body(5, HIGH, extra.clone())).expect("parses");
            let e = validate(&r).unwrap_err();
            assert!(e.0.contains("rule_id and package_id go together"), "{extra}: {e}");
        }
    }
}
