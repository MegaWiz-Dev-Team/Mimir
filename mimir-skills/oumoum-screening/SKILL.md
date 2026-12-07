# Skill: oumoum_screening

The NeckCheck kiosk's screening record in Mega Care: everyone who consents at the kiosk gets one,
and can delete it at the kiosk or later by email with a 4-character code.

## Goal
Pass the kiosk's record to the Mega Care admin backend and back, unchanged, and tell the kiosk
plainly whether it was stored, so the person is never told "nothing was kept" when it may have been.

## Data Sources
- Mega Care admin backend, per the admin API contract agreed on 6 Dec 2026 (routed through
  Mimir by the product owner's decision): `POST /api/v1/oumoum/screenings`,
  `DELETE /api/v1/oumoum/screenings/{record_id}`, header `X-Api-Key`
  (`OUMOUM_PORTAL_URL`, `OUMOUM_PORTAL_KEY`).
- Mimir stores nothing. The admin keeps the record 90 days, issues the code, and owns every
  consistency rule (answers vs items, BMI, scores, consent time).
- Code: `ro-ai-bridge/mimir-oumoum/src/screening.rs`, `ro-ai-bridge/src/routes/oumoum.rs`.

## SOP Steps
1. Check the kiosk key and `X-Tenant-Id: megacare` (as in oumoum-ask).
2. Check the shape only: exactly the contract's fields at every level, allowed values,
   `submission_id` a uuid v4. The body is re-serialised from typed fields, so an extra field
   (a name, a phone) cannot pass.
3. Send it with `X-Api-Key`, 4 s per attempt.
4. Outcome unknown (timeout, connection error, 5xx other than 503) → one retry after 300 ms
   with the same `submission_id` (the admin returns the same record).
5. A refusal is final and never retried.
6. Log record id, kiosk id, admin status and latency. **Never the answers, scores or the admin's reason.**

`DELETE /api/v1/oumoum/screenings/{record_id}` follows the same retry rule; `deleted: false` means
it was already gone and is not an error.

`DELETE /api/v1/oumoum/submissions/{submission_id}` (admin spec v1.4 item 2a) deletes by the
kiosk's own uuid, for a screening whose receipt the kiosk never got: after a kiosk restart, or a
person who left before the code was shown. The kiosk keeps only pending submission ids on disk
(no health data). Safe whether or not the POST arrived: with no submission yet the admin leaves a
48 h tombstone, so a late POST gets 410 and stores nothing. Not a uuid v4 → 400, nothing sent.
Same retry rule; `deleted: true` = a live record went, `false` = nothing live was there.

## Input Schema
See `schema.json` (`definitions.SkillInput`).

## Output Schema
- Stored: `status: "ok"`, `data: {record_id, code, delete_after}`. The kiosk shows `code` at the end.
- Not stored: `status: "error"`, `data.stored`:

| `data.stored` | Meaning | Kiosk says |
|---|---|---|
| `false` | Definitely nothing stored | "ไม่มีข้อมูลของคุณถูกเก็บไว้" |
| `null` | Unknown: the record may exist | Send the exact same body again (same `submission_id`) every 10–15 s until a definite answer; the admin keeps one record per submission. See the rule below. |

A record whose code the person never saw must not stay (Mega Care admin spec v1.3, decided by
the product owner):
- Show the code only from an `ok` reply.
- If the receipt arrives after the person has left or the result screen is gone, `DELETE` that
  `record_id` at once. Keep retrying in the background until a definite answer: a receipt means
  delete; 409 or 410, or a 400 that says the admin refused, means no live record to delete.
- Keep the body only until then.

The admin runs on Cloud Run with no warm instance; a cold start took ~24 s on dev (7 Dec 2026),
longer than one call here. So the kiosk calls `POST /api/v1/oumoum/warm` when a person consents
(see oumoum-recommend): by the time the 8 questions are answered the admin is awake. The retry
above covers what the warm-up misses (a slow network, a kiosk that skipped it).

## Error Handling

| Case | HTTP | `data` |
|---|---|---|
| Bad shape (Mimir) | 400 | `{stored: false}` |
| Admin 422 (inconsistent record; reason in `error_message`) | 400 | `{stored: false}` |
| Admin 409 (same submission_id, different body) | 409 | `{stored: false}` |
| Admin 410 (that submission was deleted) | 410 | `{stored: false, deleted: true}` |
| Admin 401/403/503, or Mimir has no URL/key | 503 | `{stored: false}` |
| No answer after the retry | 504 | `{stored: null}` |

## Examples
`examples/` (placeholder values). Checked by `cargo test -p mimir-oumoum --test skill_examples`.
