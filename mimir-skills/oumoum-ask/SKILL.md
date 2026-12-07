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
| `speech` | Only when a ready-made clip of exactly this `answer` exists: `{id, file, duration_s, voice}`. Play `file` (from `GET /speech/{file}`) instead of speaking the text. Absent = speak `answer` as before |

`sources`: one entry per quoted chunk, `type: "guideline"` or `"manual"`, with `chunk_id`.

### Speech clips (`GET /api/v1/oumoum/speech`, `GET /api/v1/oumoum/speech/{file}`)
Every line Mimir sends is fixed, so each can be a video of the 3D Oum Oum saying it, made ahead of
time. A clip's `id` is the first 16 hex characters of the sha256 of the exact line, so when a card's
wording changes its old clip stops matching and no `speech` is sent: the kiosk never plays words a
card no longer says.
- `GET /speech` (same kiosk key) → `data: {voice, made_at, kb_version, idle: {file, duration_s} | null,
  clips: [{id, file, duration_s}]}`. Fetch it and every file at start-up and keep them; clip names
  are content hashes, so a cached file never goes stale. No clips configured = `clips: []`.
- `GET /speech/{file}` → the video bytes (`video/mp4` or `video/webm`). Only files the index lists;
  anything else is 404.
- `idle` is a loop of Oum Oum standing and breathing; show it whenever no clip plays.
- `voice` names the voice the clips were made with. `kanya-internal` is for internal demos only
  (the macOS licence does not allow it in public or commercial use): do not show those clips to the
  public.
- The clip list comes from `oumoum_kb lines DIR`; the clips and `index.json` live outside this repo
  in `OUMOUM_SPEECH_DIR`. Mimir checks each clip's id against its text at start-up and drops any that
  do not match.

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
