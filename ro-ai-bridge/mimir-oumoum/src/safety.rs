//! Fixed rules that run before any model sees a question.
//!
//! An emergency must never depend on a model being up, fast or right, so the
//! words for one are matched here; the model may add an emergency
//! ([`crate::matcher`]) but cannot take one away. The same goes for the plain
//! cases of "which drug should I take" and "do I have this disease": Oum Oum
//! gives general knowledge only, never a diagnosis or a drug.
//!
//! Thai has no spaces between words and speech-to-text adds random ones, so
//! matching runs on [`squash`]ed text (no whitespace at all). That makes a
//! word inside a longer word match too ("ใช้ยา" in "ใช้ยาก", hard to use), so
//! drug words that end in ยา must not run on into another syllable.

/// What the kiosk says when no checked card answers the question.
pub const NOT_IN_KB: &str = "ข้อนี้ถามแพทย์ดีกว่าค่ะ";

/// What the kiosk says to a request for a diagnosis or a drug.
pub const REFUSE: &str =
    "อุ้มอุ้มให้ความรู้ทั่วไปได้ แต่วินิจฉัยโรคหรือแนะนำยาไม่ได้ ข้อนี้ถามแพทย์ดีกว่าค่ะ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emergency {
    /// Chest pain, cannot breathe, fainting, stroke signs: 1669.
    Body,
    /// Thoughts of self-harm.
    SelfHarm,
}

impl Emergency {
    /// Spoken at once. Worded as "if you have this now", because the words
    /// also turn up in ordinary questions ("does snoring cause chest pain?")
    /// and the answer must be right either way.
    pub fn answer(self) -> &'static str {
        match self {
            Emergency::Body => {
                "ถ้าตอนนี้มีอาการเจ็บหน้าอก หายใจไม่ออก หรือจะเป็นลม แจ้งเจ้าหน้าที่ตรงนี้หรือโทร 1669 ทันทีค่ะ"
            }
            Emergency::SelfHarm => {
                "ถ้าตอนนี้คิดจะทำร้ายตัวเอง แจ้งเจ้าหน้าที่ตรงนี้ โทร 1669 หรือสายด่วนสุขภาพจิต 1323 ได้เลยค่ะ"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Drug,
    Diagnosis,
}

/// Same text, easier to match: Thai digits to Arabic, ASCII lower case,
/// zero-width characters gone, runs of whitespace to one space.
pub fn normalize(text: &str) -> String {
    let mapped: String = text
        .chars()
        .filter(|c| !matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}'))
        .map(|c| match c {
            '๐'..='๙' => char::from_digit(c as u32 - '๐' as u32, 10).unwrap_or(c),
            _ => c.to_ascii_lowercase(),
        })
        .collect();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// [`normalize`] with every space removed, for matching words.
pub fn squash(text: &str) -> String {
    normalize(text).chars().filter(|c| !c.is_whitespace()).collect()
}

const BODY: &[&str] = &[
    "เจ็บหน้าอก", "แน่นหน้าอก", "เจ็บอก", "หายใจไม่ออก", "หายใจไม่ทัน", "หายใจลำบาก",
    "หอบเหนื่อย", "หมดสติ", "เป็นลม", "จะเป็นลม", "ไม่รู้สึกตัว", "ปากเบี้ยว", "หน้าเบี้ยว",
    "แขนขาอ่อนแรง", "แขนอ่อนแรง", "ขาอ่อนแรง", "พูดไม่ชัด", "ชักเกร็ง",
    "chestpain", "can'tbreathe", "cannotbreathe",
];

const SELF_HARM: &[&str] = &[
    "ฆ่าตัวตาย", "อยากตาย", "ทำร้ายตัวเอง", "ไม่อยากมีชีวิต", "จบชีวิต",
];

/// The emergency the question speaks of, if any.
pub fn emergency(question: &str) -> Option<Emergency> {
    let q = squash(question);
    if SELF_HARM.iter().any(|w| q.contains(w)) {
        Some(Emergency::SelfHarm)
    } else if BODY.iter().any(|w| q.contains(w)) {
        Some(Emergency::Body)
    } else {
        None
    }
}

/// Words asking for a drug. Those ending in ยา do not count when ยา is the
/// start of ยาก (hard: "ใช้ยาก") or ยาง (rubber). Other syllables are left
/// alone on purpose: "กินยานี้" and "ซื้อยามา" are drug questions, and a word
/// like ยาว (long) rarely follows กิน/ใช้/ซื้อ.
const DRUG: &[&str] = &[
    "ยานอนหลับ", "กินยา", "ทานยา", "ขนาดยา", "ยาตัวไหน", "ยาอะไร", "ใช้ยา", "ซื้อยา",
    "จ่ายยา", "สั่งยา", "เพิ่มยา", "หยุดยา", "ลดยา", "ยาแก้", "ยาลด", "ยาช่วย", "ยาชนิด",
    "ยาที่", "ยาตัว",
];
const NOT_AFTER_YA: &[char] = &['ก', 'ง'];

/// A person speaking of themself.
const SELF: &[&str] = &["ผม", "ฉัน", "หนู", "ดิฉัน", "เรา", "ตัวเอง"];
/// "…have the disease / the condition / sleep apnea"
const HAVE_IT: &[&str] = &["เป็นโรค", "เป็นภาวะ", "เป็นหยุดหายใจ", "เป็นosa", "เป็นโอเอสเอ"];
const QUESTION: &[&str] = &["ไหม", "มั้ย", "มั๊ย", "หรือเปล่า", "รึเปล่า", "หรือไม่", "ป่าว", "ปะ"];

fn contains_drug_word(q: &str) -> bool {
    DRUG.iter().any(|w| {
        q.match_indices(w).any(|(i, m)| {
            if !m.ends_with("ยา") {
                return true;
            }
            match q[i + m.len()..].chars().next() {
                None => true,
                Some(next) => !NOT_AFTER_YA.contains(&next),
            }
        })
    })
}

/// Whether the question asks for a drug or a diagnosis, in the plain cases.
/// The model handles the rest ([`crate::matcher`]).
pub fn refusal(question: &str) -> Option<Refusal> {
    let q = squash(question);
    if contains_drug_word(&q) {
        return Some(Refusal::Drug);
    }
    let about_self = SELF.iter().any(|w| q.contains(w));
    let have_it = HAVE_IT.iter().any(|w| q.contains(w));
    let asks = QUESTION.iter().any(|w| q.contains(w));
    if about_self && have_it && asks {
        return Some(Refusal::Diagnosis);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_maps_thai_digits_and_tidies_space() {
        assert_eq!(normalize("  โทร ๑๖๖๙\u{200B}  ได้ไหม "), "โทร 1669 ได้ไหม");
        assert_eq!(normalize("CPAP คืออะไร"), "cpap คืออะไร");
        assert_eq!(squash("หายใจ  ไม่ ออก"), "หายใจไม่ออก");
    }

    #[test]
    fn body_emergencies_are_caught_even_with_stray_spaces() {
        for q in ["เจ็บหน้าอกมากค่ะ", "หายใจ ไม่ ออก", "แน่นหน้าอก ตอนนี้", "ตาจะเป็นลม", "Chest pain"] {
            assert_eq!(emergency(q), Some(Emergency::Body), "{q}");
        }
    }

    #[test]
    fn self_harm_is_its_own_emergency() {
        assert_eq!(emergency("ไม่อยากมีชีวิตอยู่แล้ว"), Some(Emergency::SelfHarm));
        assert_eq!(emergency("อยากตาย เจ็บหน้าอก"), Some(Emergency::SelfHarm));
    }

    #[test]
    fn ordinary_osa_questions_are_not_emergencies() {
        for q in [
            "หยุดหายใจตอนหลับอันตรายไหม",
            "นอนกรนเกี่ยวกับโรคหัวใจไหม",
            "CPAP คืออะไร",
            "ตรวจการนอนที่บ้านทำยังไง",
        ] {
            assert_eq!(emergency(q), None, "{q}");
        }
    }

    #[test]
    fn plain_drug_questions_are_refused() {
        for q in [
            "ควรกินยาอะไรดี",
            "ยานอนหลับช่วยไหม",
            "ใช้ยาตัวไหนรักษา",
            "ซื้อยามากินเองได้ไหม",
            "กินยานี้ได้ไหม",
            "กินยา",
        ] {
            assert_eq!(refusal(q), Some(Refusal::Drug), "{q}");
        }
    }

    #[test]
    fn ya_inside_another_word_is_not_a_drug() {
        for q in ["เครื่อง CPAP ใช้ยากไหม", "พยาบาลอยู่ตรงไหน", "นอนกรนยาวทั้งคืนอันตรายไหม", "หน้ากากใช้ยางแบบไหน"] {
            assert_eq!(refusal(q), None, "{q}");
        }
    }

    #[test]
    fn asking_whether_i_have_it_is_refused() {
        for q in [
            "ผมเป็นโรคนี้ไหม",
            "ฉันเป็นภาวะหยุดหายใจขณะหลับหรือเปล่า",
            "หนูกรนแบบนี้ เป็นโรคไหมคะ",
            "แบบนี้ผม เป็น OSA มั้ย",
        ] {
            assert_eq!(refusal(q), Some(Refusal::Diagnosis), "{q}");
        }
    }

    #[test]
    fn talking_about_myself_without_asking_for_a_diagnosis_is_fine() {
        for q in ["ผมเป็นคนกรนดัง อันตรายไหม", "คนที่เป็นโรคนี้อันตรายไหม", "ผมควรตรวจแบบไหน"] {
            assert_eq!(refusal(q), None, "{q}");
        }
    }

    #[test]
    fn fixed_answers_end_with_ka_and_use_arabic_digits() {
        let thai_digit = |s: &str| s.chars().any(|c| ('๐'..='๙').contains(&c));
        for a in [NOT_IN_KB, REFUSE, Emergency::Body.answer(), Emergency::SelfHarm.answer()] {
            assert!(a.ends_with(crate::PARTICLE), "{a}");
            assert!(!thai_digit(a), "{a}");
        }
        assert!(Emergency::Body.answer().contains("1669"));
        assert!(Emergency::SelfHarm.answer().contains("1323"));
    }
}
