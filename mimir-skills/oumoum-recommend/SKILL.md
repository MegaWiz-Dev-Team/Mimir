# Skill: oumoum_recommend

Screen O6 of the NeckCheck kiosk: after the STOP-BANG screen, which sleep-test packages
Oum Oum (อุ้มอุ้ม) shows, and which button leads.

## Goal
Pick packages by **fixed rules** from the STOP-BANG answers. No LLM ever picks a package.
Below 3 the main button is knowledge, not a package.

## Data Sources
- Rules: `ro-ai-bridge/mimir-oumoum/src/recommend.rs` (`RULES`). Packages are named by their
  id in Mega Care's package list (the id a booking uses); no prices in this repo.
- Names, prices and which packages are on sale: the Mega Care admin backend at request time,
  `GET {OUMOUM_PORTAL_URL}/api/v1/oumoum/packages` with `X-Api-Key: OUMOUM_PORTAL_KEY`
  (the admin API contract), cached 5 minutes. A price change there needs no change here.
- Warm-up: `POST /api/v1/oumoum/warm` (kiosk key, no body) answers at once with
  `data.state`: `started` (a background read of the packages began, waiting up to 45 s for an
  admin cold start), `in_progress` (one is already running) or `fresh` (packages read in the
  last 5 minutes, so the admin is awake). The kiosk calls it at consent; the read fills the
  cache this skill uses, and wakes the admin for oumoum-screening.
- Risk bands: Chung F, Abdullah HR, Liao P. Chest 2016;149:631-638 (PMID 26378880),
  quoted from its abstract in `recommend.rs`.

## SOP Steps
1. Check the kiosk key and `X-Tenant-Id: megacare` (as in oumoum-ask).
2. Validate: all 8 items `S T O P B A N G` present as `0`, `1` or `null` (not known);
   `score_low` = number of 1s; `score_high` = 1s + nulls; `0 ≤ low ≤ high ≤ 8`.
3. First rule that applies (an "unsure" answer makes a range; the rules use its top):

   | Rule | When | Main button | Packages, in order |
   |---|---|---|---|
   | `R1-low` | top ≤ 2 | knowledge | none |
   | `R2-witnessed-apnea` | someone saw them stop breathing (O = 1) | packages | SLEEP CHECK PLUS, Doctor Consultation |
   | `R3-high` | top ≥ 5, or BMI > 35 (B = 1) | packages | SLEEP CHECK PLUS, Doctor Consultation |
   | `R4-mid` | otherwise (3–4) | packages | Doctor Consultation, SLEEP CHECK PLUS |

4. Low risk returns at once without calling the portal. Otherwise price each pick from the
   portal list; a pick the portal does not list as active is left out.
5. Log rule id, status and latency.

## Input Schema
See `schema.json`.

| Field | Type | Required | Description |
|---|---|---|---|
| `score_low` | integer 0–8 | ✅ | Yes answers |
| `score_high` | integer 0–8 | ✅ | Yes + not known |
| `items` | object | ✅ | Exactly `S T O P B A N G`, each `0`, `1` or `null` |

## Output Schema
`data`: `primary` (`packages` · `knowledge`), `rule_id`, `say` (spoken, ends with ค่ะ),
`packages` (≤ 2: `id, label, type, price_thb, price_max_thb, price_note, why`),
`packages_read_at` (when the portal list was read; null if not needed or unavailable),
`stale` (true = an older copy was used because the portal did not answer),
`speech` (only when a clip of exactly `say` exists; see oumoum-ask "Speech clips").

## Error Handling

| Case | HTTP | Behavior |
|---|---|---|
| Invalid input / scores disagree with items | 400 | `status: "error"` with the reason |
| Portal down, stale copy used | 200 | `status: "partial"`, `stale: true` |
| Portal down, no copy | 200 | `status: "partial"`, `packages: []`, advice (`say`, `rule_id`) still given |
| A picked package not on sale | 200 | `status: "partial"`, that package left out |

## Examples
`examples/` (prices there are placeholders). Checked by
`cargo test -p mimir-oumoum --test skill_examples`.
