# Skill: oumoum_ask (+ oumoum_starters)

Oum Oum (อุ้มอุ้ม) is Mega Care's nurse agent on the NeckCheck kiosk. This skill is screen O7:
a person asks about obstructive sleep apnea and hears a short, checked answer.

## Goal
Answer a question about OSA **only** with a knowledge card that was written and checked
beforehand, and say where it comes from. If no card answers it, say "ข้อนี้ถามแพทย์ดีกว่าค่ะ".
Never diagnose, never recommend a drug, and send emergencies to staff or 1669 at once.

## Data Sources
- Knowledge cards: `kb.json` in `OUMOUM_DATA_DIR` (outside this public repo).
- Chunk snapshots the cards quote from, exported from Qdrant `source_chunks`
  (tenant `megacare`): the Thai OSA guideline
  "แนวทางการพัฒนาการวินิจฉัยและรักษานอนกรนและโรคหยุดหายใจขณะหลับจากการอุดกั้นในประเทศไทย สำหรับผู้ใหญ่ พ.ศ. 2568".
- Model: `gemma-4-26b` through Heimdall (`HEIMDALL_API_URL`). Local only; no cloud LLM.
- Code: `ro-ai-bridge/mimir-oumoum` (logic), `ro-ai-bridge/src/routes/oumoum.rs` (HTTP).

## SOP Steps
1. Check the kiosk key (`Authorization: Bearer …`, sha256 in `OUMOUM_API_KEY_SHA256`) and
   `X-Tenant-Id: megacare`.
2. Validate: `lang` is `th`; exactly one of `question` (1–300 characters) or `card_id`.
3. Answer without the model when possible, first match wins:
   1. `card_id` (a tapped button) → that card;
   2. emergency words (chest pain, cannot breathe, fainting, stroke signs, self-harm) →
      the fixed emergency line (1669; self-harm also 1323);
   3. a plain drug or "do I have it" question → the fixed refusal;
   4. the question equals one of a card's `asks` → that card.
4. Otherwise send the card list (id, topic, asks; never the answers) and the fenced question
   to the model. It must reply with one card id or `NONE` / `REFUSE` / `EMERGENCY`.
5. Anything else from the model, a timeout (7.5 s) or an error → `status: "error"`.
   No answer is ever guessed; the kiosk sends the person to staff.
6. Log kind, route taken, card id and latency. **Never log or store the question.**

A card set loads only if every card passes: each quote is found word for word in its chunk,
the answer ends with ค่ะ, uses Arabic digits and is at most 160 spoken characters (~20 s).

## Input Schema
See `schema.json`.

| Field | Type | Required | Description |
|---|---|---|---|
| `question` | string | one of | What the person said or typed, 1–300 characters |
| `card_id` | string | one of | A card offered as a button (`next` or starters) |
| `lang` | string | ✅ | `"th"` only |

`GET /api/v1/oumoum/starters` takes no body and returns `data.next` (the first buttons) and
`data.kb_version`.

## Output Schema
`data`:

| Field | Description |
|---|---|
| `kind` | `answer` · `not_in_kb` · `refuse` · `emergency` |
| `answer` | The line to speak and show. From a card or a fixed line in code |
| `card_id`, `topic` | The card answered (null unless `answer`). Show `topic` so the person sees what was answered |
| `next` | Buttons: `[{card_id, label}]`. Starters after `not_in_kb`/`refuse`; empty after `emergency` |
| `kb_version` | Version of the loaded card set |

`sources`: one entry per quoted chunk, `type: "guideline"` or `"manual"`, with `chunk_id`.

## Error Handling

| Error | HTTP | Behavior |
|---|---|---|
| No kiosk key configured | 503 | `status: "error"`, every request refused |
| Wrong tenant / key | 403 / 401 | `status: "error"` |
| Invalid input, unknown `card_id` | 400 | `status: "error"` with the reason |
| Cards not loaded | 503 | `status: "error"` |
| Model down / unusable reply / timeout | 503 / 502 / 504 | `status: "error"`, no answer |

Every reply body is a ToolResult; read `status`, not only the HTTP code.

## Examples
`examples/` uses the made-up fixture set in `ro-ai-bridge/mimir-oumoum/tests/fixtures/`.
`model_reply` is what the model returned in that example. The examples are checked by
`cargo test -p mimir-oumoum --test skill_examples`.
