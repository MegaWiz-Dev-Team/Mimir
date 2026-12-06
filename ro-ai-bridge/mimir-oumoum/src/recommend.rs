//! Screen O6: which sleep-test packages to show, by fixed rules.
//!
//! No LLM touches this. The rules name packages by their id in Mega Care's
//! package list (the id a booking uses); names, prices and
//! whether a package is on sale come from the admin portal at request time,
//! so a price change there never needs a change here.
//!
//! Risk bands follow Chung F, Abdullah HR, Liao P. "STOP-Bang Questionnaire:
//! A Practical Approach to Screen for Obstructive Sleep Apnea." Chest
//! 2016;149:631-638 (PMID 26378880, doi 10.1378/chest.15-0903; metadata from
//! Europe PMC). Its abstract, word for word:
//! - "Patients with a STOP-Bang score of 0 to 2 can be classified as low risk
//!   for moderate to severe OSA whereas those with a score of 5 to 8 can be
//!   classified as high risk for moderate to severe OSA."
//! - "In patients whose STOP-Bang scores are in the midrange (3 or 4), further
//!   criteria are required for classification. For example, a STOP-Bang score
//!   of ≥ 2 plus a BMI > 35 kg/m(2) would classify that patient as having a
//!   high risk for moderate to severe OSA."
//! The paper's other midrange criteria (male sex, neck size) are only in the
//! full text, which we cannot read, so they are not used.
//!
//! Decisions that are ours, not the paper's (approved by the product owner, 6 Dec 2026):
//! - When an "unsure" answer makes the score a range, the rules use the top of
//!   the range: a screen should rather miss no one.
//! - Below 3 the main button is knowledge, not a package (no selling to people
//!   at low risk), even when someone saw them stop breathing.
//! - A witnessed apnea (O) at 3 or more means "test first".

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::InputError;

/// STOP-BANG items in questionnaire order.
pub const ITEMS: [&str; 8] = ["S", "T", "O", "P", "B", "A", "N", "G"];

/// Home sleep test (Type 3) with an online visit to a sleep doctor about the
/// result. The kiosk's first sleep test for people who have not seen a doctor.
pub const PKG_HOME_TEST_WITH_DOCTOR: &str = "SLEEP CHECK PLUS";
/// Online visit to a sleep doctor on its own.
pub const PKG_DOCTOR: &str = "Doctor Consultation";

/// What the kiosk sends.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecommendRequest {
    pub score_low: i64,
    pub score_high: i64,
    pub items: BTreeMap<String, Option<i64>>,
}

/// A validated request: each item is yes, no or not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answers {
    pub score_low: u8,
    pub score_high: u8,
    items: [Option<bool>; 8],
}

impl Answers {
    /// The answer to one item (`"S"`, `"T"`, …); `None` = not known.
    pub fn item(&self, key: &str) -> Option<bool> {
        let i = ITEMS.iter().position(|k| *k == key)?;
        self.items[i]
    }
}

/// Check the request and that its scores agree with its items: the low end
/// counts the yes answers, the high end adds the ones not known.
pub fn validate(req: &RecommendRequest) -> Result<Answers, InputError> {
    let bad = |m: String| Err(InputError(m));
    if req.items.len() != ITEMS.len() {
        return bad(format!("items must have exactly the keys {}", ITEMS.join(",")));
    }
    let mut items = [None; 8];
    for (i, key) in ITEMS.iter().enumerate() {
        items[i] = match req.items.get(*key) {
            None => return bad(format!("items.{key} is missing")),
            Some(None) => None,
            Some(Some(0)) => Some(false),
            Some(Some(1)) => Some(true),
            Some(Some(v)) => return bad(format!("items.{key} must be 0, 1 or null, got {v}")),
        };
    }
    let (low, high) = (req.score_low, req.score_high);
    if !(0..=8).contains(&low) || !(0..=8).contains(&high) || low > high {
        return bad(format!("score must be 0 <= score_low <= score_high <= 8, got {low}-{high}"));
    }
    let yes = items.iter().filter(|v| **v == Some(true)).count() as i64;
    let unknown = items.iter().filter(|v| v.is_none()).count() as i64;
    if low != yes || high != yes + unknown {
        return bad(format!(
            "score {low}-{high} does not match items ({yes} yes, {unknown} not known = {yes}-{})",
            yes + unknown
        ));
    }
    Ok(Answers { score_low: low as u8, score_high: high as u8, items })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Primary {
    Packages,
    Knowledge,
}

/// One rule: when it applies is decided in [`rule_for`]; this is what it says.
#[derive(Debug, PartialEq, Eq)]
pub struct Rule {
    pub id: &'static str,
    pub primary: Primary,
    /// Spoken by the kiosk; ends with ค่ะ.
    pub say: &'static str,
    /// Packages in the order to show them, each with the line shown under it.
    pub picks: &'static [(&'static str, &'static str)],
}

/// A package as the admin backend lists it.
#[derive(Debug, Clone, Deserialize)]
pub struct Package {
    pub id: String,
    pub label: String,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub price: Option<i64>,
    #[serde(default)]
    pub price_max: Option<i64>,
    #[serde(default)]
    pub price_note: Option<String>,
    #[serde(default = "yes")]
    pub active: bool,
}

fn yes() -> bool {
    true
}

/// A package as the kiosk shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub id: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub price_thb: Option<i64>,
    pub price_max_thb: Option<i64>,
    pub price_note: Option<String>,
    pub why: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Recommendation {
    pub primary: Primary,
    pub rule_id: &'static str,
    pub say: &'static str,
    pub packages: Vec<Offer>,
    /// Packages the rule wanted that the portal does not list as active.
    /// Not part of the reply; the route turns any into `status: "partial"`.
    #[serde(skip)]
    pub missing: Vec<&'static str>,
}

/// The first rule that applies.
pub fn rule_for(a: &Answers) -> &'static Rule {
    let by_id = |id: &str| RULES.iter().find(|r| r.id == id).expect("rule exists");
    let high = a.score_high;
    if high <= 2 {
        by_id("R1-low")
    } else if a.item("O") == Some(true) {
        by_id("R2-witnessed-apnea")
    } else if high >= 5 || a.item("B") == Some(true) {
        // ≥3 already includes "≥ 2 plus a BMI > 35".
        by_id("R3-high")
    } else {
        by_id("R4-mid")
    }
}

/// The rule's packages, priced from what the portal lists.
pub fn recommend(a: &Answers, listed: &[Package]) -> Recommendation {
    let rule = rule_for(a);
    let mut packages = Vec::new();
    let mut missing = Vec::new();
    for (id, why) in rule.picks {
        match listed.iter().find(|p| p.id == *id && p.active) {
            Some(p) => packages.push(Offer {
                id: p.id.clone(),
                label: p.label.clone(),
                kind: p.kind.clone(),
                price_thb: p.price,
                price_max_thb: p.price_max,
                price_note: p.price_note.clone(),
                why,
            }),
            None => missing.push(*id),
        }
    }
    Recommendation { primary: rule.primary, rule_id: rule.id, say: rule.say, packages, missing }
}

pub static RULES: [Rule; 4] = [
    Rule {
        id: "R1-low",
        primary: Primary::Knowledge,
        say: "คะแนนของคุณอยู่ในกลุ่มเสี่ยงต่ำ ถ้ายังกรนดังหรือง่วงกลางวันบ่อย ถามอุ้มอุ้มเรื่องโรคนี้ได้เลยค่ะ",
        picks: &[],
    },
    Rule {
        id: "R2-witnessed-apnea",
        primary: Primary::Packages,
        say: "มีคนเห็นว่าคุณหยุดหายใจตอนหลับ อุ้มอุ้มแนะนำตรวจการนอนที่บ้านก่อนค่ะ",
        picks: &[
            (PKG_HOME_TEST_WITH_DOCTOR, "มีคนเห็นว่าหยุดหายใจตอนหลับ ตรวจที่บ้าน 1 คืนเพื่อดูว่าเป็นจริงไหม แล้วคุยกับแพทย์เรื่องผลตรวจ"),
            (PKG_DOCTOR, "ถ้าอยากคุยกับแพทย์ด้านการนอนก่อน แล้วค่อยเลือกวิธีตรวจ"),
        ],
    },
    Rule {
        id: "R3-high",
        primary: Primary::Packages,
        say: "จากคะแนนของคุณ อุ้มอุ้มแนะนำตรวจการนอนที่บ้านค่ะ",
        picks: &[
            (PKG_HOME_TEST_WITH_DOCTOR, "คะแนนอยู่ในกลุ่มเสี่ยงสูง ตรวจที่บ้าน 1 คืน แล้วคุยกับแพทย์เรื่องผลตรวจ"),
            (PKG_DOCTOR, "ถ้าอยากคุยกับแพทย์ด้านการนอนก่อน แล้วค่อยเลือกวิธีตรวจ"),
        ],
    },
    Rule {
        id: "R4-mid",
        primary: Primary::Packages,
        say: "จากคะแนนของคุณ อุ้มอุ้มแนะนำปรึกษาแพทย์ด้านการนอนก่อนค่ะ",
        picks: &[
            (PKG_DOCTOR, "คะแนนอยู่ช่วงกลาง คุยกับแพทย์ด้านการนอนก่อน แล้วค่อยเลือกวิธีตรวจที่เหมาะกับคุณ"),
            (PKG_HOME_TEST_WITH_DOCTOR, "ถ้าอยากตรวจเลย ตรวจที่บ้าน 1 คืน แล้วคุยกับแพทย์เรื่องผลตรวจ"),
        ],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a request from a compact string like "S1 T1 O? P0 B0 A1 N? G1".
    fn req(low: i64, high: i64, items: &str) -> RecommendRequest {
        let mut m = BTreeMap::new();
        for tok in items.split_whitespace() {
            let (k, v) = tok.split_at(1);
            let v = match v {
                "1" => Some(1),
                "0" => Some(0),
                "?" => None,
                other => Some(other.parse().unwrap()),
            };
            m.insert(k.to_string(), v);
        }
        RecommendRequest { score_low: low, score_high: high, items: m }
    }

    fn answers(low: i64, high: i64, items: &str) -> Answers {
        validate(&req(low, high, items)).expect("valid")
    }

    fn pkg(id: &str, price: i64) -> Package {
        Package {
            id: id.into(),
            label: id.into(),
            kind: Some("Type 3".into()),
            price: Some(price),
            price_max: None,
            price_note: None,
            active: true,
        }
    }

    fn portal() -> Vec<Package> {
        vec![
            pkg("SLEEP CHECK BASIC", 100),
            pkg(PKG_HOME_TEST_WITH_DOCTOR, 200),
            pkg(PKG_DOCTOR, 50),
        ]
    }

    // ── validate ────────────────────────────────────────────────────────

    #[test]
    fn a_consistent_request_is_accepted() {
        let a = answers(4, 5, "S1 T1 O? P0 B0 A1 N0 G1");
        assert_eq!((a.score_low, a.score_high), (4, 5));
        assert_eq!(a.item("O"), None);
        assert_eq!(a.item("S"), Some(true));
        assert_eq!(a.item("P"), Some(false));
    }

    #[test]
    fn scores_that_disagree_with_the_items_are_refused() {
        // 4 yes + 1 unknown = 4–5; the kiosk said 3–5.
        let e = validate(&req(3, 5, "S1 T1 O? P0 B0 A1 N0 G1")).unwrap_err();
        assert!(e.0.contains("score"), "{e}");
        let e = validate(&req(4, 4, "S1 T1 O? P0 B0 A1 N0 G1")).unwrap_err();
        assert!(e.0.contains("score"), "{e}");
    }

    #[test]
    fn a_missing_extra_or_odd_item_is_refused() {
        assert!(validate(&req(3, 3, "S1 T1 O1 P0 B0 A0 N0")).is_err(), "G missing");
        assert!(validate(&req(3, 3, "S1 T1 O1 P0 B0 A0 N0 G0 X0")).is_err(), "X extra");
        assert!(validate(&req(3, 3, "S1 T1 O1 P0 B0 A0 N0 g0")).is_err(), "lowercase g");
        assert!(validate(&req(3, 3, "S1 T1 O2 P0 B0 A0 N0 G0")).is_err(), "value 2");
        assert!(validate(&req(3, 3, "S1 T1 O-1 P0 B0 A0 N0 G0")).is_err(), "value -1");
    }

    #[test]
    fn scores_out_of_range_or_reversed_are_refused() {
        assert!(validate(&req(5, 4, "S1 T1 O1 P1 B? A0 N0 G1")).is_err());
        assert!(validate(&req(-1, 0, "S0 T0 O0 P0 B0 A0 N0 G0")).is_err());
        assert!(validate(&req(8, 9, "S1 T1 O1 P1 B1 A1 N1 G1")).is_err());
    }

    #[test]
    fn the_request_rejects_unknown_fields() {
        let bad = r#"{"score_low":0,"score_high":0,"items":{},"name":"x"}"#;
        assert!(serde_json::from_str::<RecommendRequest>(bad).is_err());
    }

    // ── rules ───────────────────────────────────────────────────────────

    #[test]
    fn up_to_two_is_low_risk_and_leads_with_knowledge() {
        for (l, h, items) in [
            (0, 0, "S0 T0 O0 P0 B0 A0 N0 G0"),
            (2, 2, "S1 T0 O0 P0 B0 A0 N0 G1"),
            (1, 2, "S1 T0 O? P0 B0 A0 N0 G0"),
        ] {
            let r = recommend(&answers(l, h, items), &portal());
            assert_eq!(r.rule_id, "R1-low", "{items}");
            assert_eq!(r.primary, Primary::Knowledge);
            assert!(r.packages.is_empty(), "no package for low risk");
        }
    }

    #[test]
    fn a_witnessed_apnea_at_low_risk_still_leads_with_knowledge() {
        let r = recommend(&answers(2, 2, "S0 T0 O1 P0 B0 A0 N0 G1"), &portal());
        assert_eq!(r.rule_id, "R1-low");
    }

    #[test]
    fn a_witnessed_apnea_at_three_or_more_means_test_first() {
        let r = recommend(&answers(3, 3, "S1 T0 O1 P0 B0 A0 N0 G1"), &portal());
        assert_eq!(r.rule_id, "R2-witnessed-apnea");
        assert_eq!(r.primary, Primary::Packages);
        assert_eq!(r.packages[0].id, PKG_HOME_TEST_WITH_DOCTOR);
    }

    #[test]
    fn five_or_more_is_high_risk() {
        let r = recommend(&answers(5, 5, "S1 T1 O0 P1 B0 A1 N0 G1"), &portal());
        assert_eq!(r.rule_id, "R3-high");
        assert_eq!(r.packages[0].id, PKG_HOME_TEST_WITH_DOCTOR);
    }

    #[test]
    fn a_range_that_reaches_five_counts_as_high() {
        let r = recommend(&answers(4, 5, "S1 T1 O0 P? B0 A1 N0 G1"), &portal());
        assert_eq!(r.rule_id, "R3-high");
    }

    #[test]
    fn midrange_with_bmi_over_35_is_high() {
        let r = recommend(&answers(3, 3, "S1 T0 O0 P0 B1 A0 N0 G1"), &portal());
        assert_eq!(r.rule_id, "R3-high");
    }

    #[test]
    fn midrange_without_bmi_sees_a_doctor_first() {
        for (l, h, items) in [
            (3, 3, "S1 T1 O0 P0 B0 A0 N0 G1"),
            (4, 4, "S1 T1 O0 P1 B0 A0 N0 G1"),
            (2, 3, "S1 T0 O0 P0 B? A0 N0 G1"),
        ] {
            let r = recommend(&answers(l, h, items), &portal());
            assert_eq!(r.rule_id, "R4-mid", "{items}");
            assert_eq!(r.primary, Primary::Packages);
            assert_eq!(r.packages[0].id, PKG_DOCTOR);
            assert_eq!(r.packages[1].id, PKG_HOME_TEST_WITH_DOCTOR);
        }
    }

    #[test]
    fn an_unknown_bmi_in_midrange_does_not_count_as_over_35() {
        // B unknown: the top of the range is 3, but BMI > 35 is not known.
        let r = recommend(&answers(2, 3, "S1 T0 O0 P0 B? A0 N0 G1"), &portal());
        assert_eq!(r.rule_id, "R4-mid");
    }

    // ── packages from the portal ────────────────────────────────────────

    #[test]
    fn names_and_prices_come_from_the_portal() {
        let mut listed = portal();
        listed[1].label = "ชื่อจากพอร์ทัล".into();
        listed[1].price_max = Some(300);
        listed[1].price_note = Some("ตามโซน".into());
        let r = recommend(&answers(5, 5, "S1 T1 O0 P1 B0 A1 N0 G1"), &listed);
        let o = &r.packages[0];
        assert_eq!(o.label, "ชื่อจากพอร์ทัล");
        assert_eq!(o.price_thb, Some(200));
        assert_eq!(o.price_max_thb, Some(300));
        assert_eq!(o.price_note.as_deref(), Some("ตามโซน"));
        assert_eq!(o.kind.as_deref(), Some("Type 3"));
        assert!(!o.why.is_empty());
        assert!(r.missing.is_empty());
    }

    #[test]
    fn an_inactive_or_unlisted_package_is_left_out_and_reported() {
        let mut listed = portal();
        listed[1].active = false; // the home test
        let r = recommend(&answers(5, 5, "S1 T1 O0 P1 B0 A1 N0 G1"), &listed);
        assert_eq!(r.packages.len(), 1);
        assert_eq!(r.packages[0].id, PKG_DOCTOR);
        assert_eq!(r.missing, vec![PKG_HOME_TEST_WITH_DOCTOR]);

        let r = recommend(&answers(5, 5, "S1 T1 O0 P1 B0 A1 N0 G1"), &[]);
        assert!(r.packages.is_empty());
        assert_eq!(r.missing.len(), 2);
        assert_eq!(r.primary, Primary::Packages, "the advice stands without a price list");
    }

    #[test]
    fn at_most_two_packages_and_none_the_rules_did_not_pick() {
        for rule in &RULES {
            assert!(rule.picks.len() <= 2, "{}", rule.id);
        }
        let r = recommend(&answers(5, 5, "S1 T1 O0 P1 B0 A1 N0 G1"), &portal());
        assert!(r.packages.iter().all(|o| o.id != "SLEEP CHECK BASIC"));
    }

    // ── wording ─────────────────────────────────────────────────────────

    #[test]
    fn every_spoken_line_ends_with_ka_and_no_text_uses_thai_digits() {
        let thai_digit = |s: &str| s.chars().any(|c| ('๐'..='๙').contains(&c));
        for rule in &RULES {
            assert!(rule.say.ends_with(crate::PARTICLE), "{}", rule.id);
            assert!(!rule.say.contains("ครับ"));
            assert!(!thai_digit(rule.say), "{}", rule.id);
            for (_, why) in rule.picks {
                assert!(!thai_digit(why), "{}", rule.id);
                assert!(!why.contains('฿') && !why.contains("บาท"), "no price in a why: {why}");
            }
        }
    }

    #[test]
    fn rule_ids_are_unique() {
        let mut ids: Vec<_> = RULES.iter().map(|r| r.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), RULES.len());
    }
}
