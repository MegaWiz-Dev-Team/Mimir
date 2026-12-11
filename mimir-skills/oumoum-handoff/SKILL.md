# Skill: oumoum_handoff

Screen O6 of the NeckCheck kiosk: hand the screening result to Mega Care so the person gets it
in LINE and staff can follow up, and give the kiosk the link for the QR code. Since spec v1.5
the kiosk calls this for everyone who consented, not only after the button "สนใจตรวจ".

## Goal
Ask Mega Care for a short-lived ref on the person's screening record (already stored, see
oumoum-screening) and return the link for the QR code. No name, phone, face or voice leaves
the kiosk: the person names themself later on their own phone, by logging in to LINE from
the QR code.

## Data Sources
- Rules (`mimir-oumoum::recommend`): when the kiosk sends a rule and package, they must be
  what the rules give for these answers.
- Mega Care admin backend:
  `POST /api/v1/oumoum/screenings/{record_id}/handoff` with `X-Api-Key`. Body
  `{rule_id, package_id}` when a package was recommended, else `{}`.
  It returns a 24 h ref (never past the record's delete date) and a link carrying it,
  where the person sees the kiosk result on their own phone, consents there and books.
- `OUMOUM_BOOKING_URL`: the plain booking link used when nothing can be handed over.

## SOP Steps
1. Check the kiosk key and `X-Tenant-Id: megacare` (as in oumoum-ask).
2. `rule_id` and `package_id` come together or not at all. Exactly one of them (the other
   absent or null) → 422, nothing sent.
3. Validate the answers and scores as in oumoum-recommend; `kiosk_id` is 1–40 of
   `A-Z a-z 0-9 - _`. With a package: `rule_id` must be the rule these answers give and
   `package_id` one of its packages. Without one: any rule, including one with no packages
   (low risk) or a package list that could not be read.
4. No `record_id` (the person used the kiosk without storing data) → send nothing; `partial`
   with the plain booking link.
5. With `record_id`: send only `{rule_id, package_id}`, or `{}` without a package, to the
   admin (2.5 s timeout). Admin accepts → `ok` with its `ref`, `booking_url` and `expires_at`.
6. Without a package, an admin that answers 422 (one that does not yet take a handoff without
   a package) → 422 to the kiosk, `status: "error"`, no link: the kiosk shows no QR.
7. Otherwise, admin fails, times out or no longer has the record → `partial` with the plain
   booking link, or `error` if none is set.
8. Log rule id, package id (`-` when none), record id and outcome; never the answers.

## Input Schema
See `schema.json`. Unknown fields (a phone number, a name) are refused. `record_id` comes from
oumoum-screening and is optional. `rule_id` and `package_id` are optional as a pair.

## Output Schema
`data`: `ref` (null when not handed over), `booking_url` (for the QR code), `expires_at`.

## Error Handling

| Case | HTTP | Behavior |
|---|---|---|
| Invalid input, rule or package not what the answers give | 400 | `status: "error"`, nothing sent |
| Only one of `rule_id` and `package_id` | 422 | `status: "error"`, nothing sent |
| No package, and the admin answers 422 | 422 | `status: "error"`, no link; the kiosk shows no QR |
| No `record_id`, admin down or record gone, plain link set | 200 | `status: "partial"`, `ref: null`, plain `booking_url` |
| The same, and no plain link set | 503 | `status: "error"`; the kiosk says to ask staff |

## Examples
`examples/` (links and refs are placeholders). Checked by
`cargo test -p mimir-oumoum --test skill_examples`.
