# Skill: oumoum_handoff

Screen O6 of the NeckCheck kiosk, button "สนใจตรวจ": hand the screening result to Mega Care
so staff can follow up, and give the kiosk the link for the QR code.

## Goal
When the person taps the button, ask Mega Care for a short-lived ref on their screening record
(already stored, see oumoum-screening) and return the link for the QR code. No name, phone,
face or voice leaves the kiosk: the person names themself later on their own phone, by
logging in to LINE from the QR code.

## Data Sources
- Rules (`mimir-oumoum::recommend`): the rule and package the kiosk sends must be what the
  rules give for these answers.
- Mega Care admin backend:
  `POST /api/v1/oumoum/screenings/{record_id}/handoff {rule_id, package_id}` with `X-Api-Key`.
  It returns a 24 h ref (never past the record's delete date) and a booking link carrying it,
  where the person sees the kiosk answers on their own phone, consents there and books.
- `OUMOUM_BOOKING_URL`: the plain booking link used when nothing can be handed over.

## SOP Steps
1. Check the kiosk key and `X-Tenant-Id: megacare` (as in oumoum-ask).
2. Validate the answers and scores as in oumoum-recommend; `rule_id` must be the rule these
   answers give and `package_id` one of its packages; `kiosk_id` is 1–40 of `A-Z a-z 0-9 - _`.
3. No `record_id` (the person used the kiosk without storing data) → send nothing; `partial`
   with the plain booking link.
4. With `record_id`: send only `{rule_id, package_id}` to the admin (2.5 s timeout).
   Admin accepts → `ok` with its `ref`, `booking_url` and `expires_at`.
5. Admin fails, times out or no longer has the record → `partial` with the plain booking link,
   or `error` if none is set.
6. Log rule id, package id, record id and outcome; never the answers.

## Input Schema
See `schema.json`. Unknown fields (a phone number, a name) are refused. `record_id` comes from
oumoum-screening and is optional.

## Output Schema
`data`: `ref` (null when not handed over), `booking_url` (for the QR code), `expires_at`.

## Error Handling

| Case | HTTP | Behavior |
|---|---|---|
| Invalid input, rule or package not what the answers give | 400 | `status: "error"`, nothing sent |
| No `record_id`, admin down or record gone, plain link set | 200 | `status: "partial"`, `ref: null`, plain `booking_url` |
| The same, and no plain link set | 503 | `status: "error"`; the kiosk says to ask staff |

## Examples
`examples/` (links and refs are placeholders). Checked by
`cargo test -p mimir-oumoum --test skill_examples`.
