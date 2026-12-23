# studio-mover

Brings a seller over from Vimeo OTT (formerly VHX) to Emerald Studio: takes
their export, produces an `ImportPlan` (videos, collections, products and
plans, members, subscriptions, purchases) and a `MoveReport` that accounts
for every row.

The one rule everything else follows from, for videos, members and renewal
dates: **either the value in the plan is exactly what the export says, or the
thing is flagged for a person, with the reason. Nothing is guessed, nothing is
dropped without a report line.** A flagged subscription carries `null` where
it is unsure, never a best guess.

What the export looks like, which parts of that are confirmed and which are
assumed, and whether members and renewal dates can be exported at all:
[`docs/vimeo-ott-export-shape.md`](docs/vimeo-ott-export-shape.md). Read its
"KEY QUESTION" section first. The shape has **not** been checked against a
real export.

## Command line

```
studio-mover plan <bundle-dir> --tenant <slug> [options]
studio-mover diff <old-plan.json> <new-plan.json>

  --out <dir>                    where to write the three files (default <bundle-dir>/out)
  --dry-run                      print the summary, write nothing
  --previous <import-plan.json>  plan of an earlier pass; apply-ops.json then says
                                 create / update / unchanged per entity
  --customers-naive-tz <zone>    IANA zone for times that carry no zone, customers files
  --transactions-naive-tz <zone> same for transactions files
  --as-of <RFC 3339 time>        when the export was taken
```

`plan` prints the reconciliation and the report counts, then writes
`import-plan.json`, `move-report.json` and `apply-ops.json`. Exit status 0
means done (flagged rows are normal), 2 means the reconciliation does not
balance (a bug: stop), 1 is a usage or I/O error.

```
cargo run --release -p studio-mover --bin studio-mover -- \
    plan crates/studio-mover/tests/fixtures/01_clean --tenant demo --dry-run
```

### The bundle directory

Files are recognised by content first, by name second. Sub-directories are
searched.

| File | Recognised by |
|---|---|
| Customers CSV, one or more | a header row with an email column and at least one other known column; or a name containing `customer`, `subscriber`, `member`, `user` |
| Transactions CSV, optional | a header with user, product and `renews_at` columns; or a name containing `transaction`, `subscription`, `payment` |
| Products, videos, collections pages | JSON with `_embedded.products` / `.videos` / `.collections` (or a bare array in a file named after the kind). Any number of page files, any names |
| Items of one collection | JSON with `_embedded.items`; the collection id comes from `_links.self.href` (`/collections/<id>/items`) or from the name (`collection_<id>_items...json`) |
| `manifest.json`, optional | `{"exported_at": "...", "customers_naive_tz": "America/New_York", "transactions_naive_tz": "..."}`. Command-line options win |

Anything else is listed in the report as ignored. A JSON dump of the customer
list is ignored on purpose: the customers CSV carries status and dates, the
API customer object does not.

## ImportPlan (schema version 1)

Written as `import-plan.json`. The Rust types in `src/model.rs` are the
schema; every field is documented there. Instants are RFC 3339 UTC strings
(`2027-03-04T15:30:00Z`). Lists are sorted, so the same input gives the same
bytes.

| Entity | Fields |
|---|---|
| top level | `schema_version`, `tenant`, `source` (`vimeo_ott`), `complete` (false when pages or referenced videos are missing) |
| `videos[]` | `id`, `source_id`, `title`, `description`, `duration_seconds`, `source_file {url, quality, format, size_bytes}`, `files_api_url`, `thumbnail_url`, `series_name`, `season_number`, `episode_number`, `tags[]`, `access` (`free`/`paid`), `access_basis` (`export`/`defaulted`), `publish_state` (`published`/`scheduled`/`unpublished`/`processing`), `scheduled_at`, `source_created_at`, `needs_human[]` |
| `collections[]` | `id`, `source_id`, `name`, `kind` (`series`/`season`/`movie`/`playlist`/`category`/`unknown`), `description`, `season_number`, `items[] {position, kind, id, source_id, present}`, `needs_human[]` |
| `products[]` | `id`, `source_id`, `name`, `description`, `active`, `needs_human[]` |
| `plans[]` | `id`, `product_id`, `interval` (`month`/`year`/`purchase`/`rental`), `price_cents` (integer minor units), `currency`, `trial_days`, `needs_human[]` |
| `members[]` | `id`, `id_basis` (`customer_id`/`email`), `source_customer_ids[]`, `email` (normalised), `first_name`, `last_name`, `full_name`, `created_at`, `created_on`, `marketing_opt_in`, `status` (`subscribed`/`canceled`/`lapsed`/`buyer`/`registered`/`unknown`), `needs_human[]` |
| `subscriptions[]` | `id`, `member_id`, `member_email`, `plan_id`, `product_id`, `source_product_id`, `status` (`active`/`trialing`/`canceled`/`expired`/`paused`/`comped`/`refunded`/`past_due`/`unknown`), `interval`, `next_renewal_at`, `access_until`, `date_hint`, `billing_platform` (`stripe`/`apple`/`google`/`roku`/`amazon`/`unknown`), `source_platform`, `billing_movable`, `provider_customer_id`, `coupon`, `needs_human[]` |
| `purchases[]` | `id`, `member_id`, `member_email`, `product_id`, `source_product_id`, `kind` (`purchase`/`rental`), `expires_at`, `date_hint`, `coupon`, `needs_human[]` |

`next_renewal_at` is set only for `active`, `trialing` and `past_due`
subscriptions with no flag at all. `access_until` is the end of the period
already granted: a `canceled` subscription keeps access until then and never
renews. Whether that moment has passed is for Emerald Studio to decide at run
time; the plan does not depend on the clock.

`needs_human` empty means clean. Not empty means: do not make this live
without a person looking; the uncertain fields are `null`.

## MoveReport (schema version 1)

Written as `move-report.json` (`src/report.rs`).

- `reconciliation`: for videos, collections, products and members,
  `input == planned + merged + not_moved`; for entitlements,
  `input_rows == subscriptions_planned + purchases_planned + rows_merged +
  rows_without_entitlement + not_moved`. `all_balanced` must be true.
- `entries[]`: one per repair, merge, flag, refusal or file-wide decision,
  each with `entity`, `outcome` (`repaired`/`merged`/`needs_human`/
  `not_moved`/`note`), `code`, `reason`, `file`, `line`, `source_ref`,
  `detail`, and three sentences: `problem`, `action`, `why`.
- `by_code`, `by_outcome`: counts. `files[]`: encoding, delimiter, lines,
  rows and the day/month decision per file.

Things that apply to a whole file (encoding, delimiter, day/month order, a
zone given by the operator, padding) are reported once per file, not once per
row. Whitespace trimming and removal of wrapping quotes around a cell are
part of reading a cell and are not reported.

## The rules

1. **Email.** Trim whitespace and invisible characters, strip wrapping quotes
   (straight or curly), angle brackets and `mailto:`, lower-case. Nothing
   else. `Ann@Example.com ` and `ann@example.com` are one member;
   `ann+news@example.com` and `a.nn@example.com` are other people. A row with
   no email or an invalid one is not moved and is reported; addresses are
   never corrected.
2. **Member identity and ids.** Ids are `<prefix>_<24 hex>` from SHA-256 of
   namespace, tenant, kind and source key, so they are the same on every run
   and machine. A member's id comes from the Vimeo customer id; if that is
   missing, in scientific notation (`1.23457E+11`: digits are gone, it is
   never expanded) or shared with another address, it comes from the
   normalised email, and `id_basis` says which. Numeric ids are compared
   without leading zeros and without a trailing `.0`.
3. **Several rows, one member.** Same email with other customer ids: merged,
   reported. Same member and product twice with the same content: merged.
   With different status, interval or date: one subscription, dates empty,
   flagged `conflicting_rows`. Same customer id with different emails: both
   members kept and flagged.
4. **Dates become instants only when exact.** A value needs a full date, a
   time to the second and a zone. Otherwise the field stays `null` and the
   subscription is flagged with the reason: `date_date_only` (`3/4/25`),
   `date_no_seconds` (`2025-03-04 00:00`), `date_no_time_zone`,
   `date_ambiguous_day_month`, `date_dst_ambiguous`, `date_dst_gap`,
   `date_unparseable`, `date_excel_serial`, `date_sub_second`,
   `date_invalid_date`, `date_missing`. When the calendar date is certain it
   is kept as `date_hint`. Two-digit years 00-69 are 20xx, 70-99 are 19xx.
5. **Day or month first** (`3/4/2025 ...`) is decided once per file from all
   of its dates, never per row: if some date can only be day-first (`25/12`)
   and none can only be month-first, the file is day-first, and the other
   way round. The evidence is taken from exactly the rows the mover goes on
   to read (padded and rejoined rows included). The decision and the counts
   behind it are in the report. If the file has both kinds, or neither, only
   dates that read the same both ways (`7/7`) or can only be read one way are
   accepted; the rest are flagged. When one file writes such dates in more
   than one notation (`4/3/2025` next to `04.03.2025`, or with and without
   leading zeros), each notation is decided on its own evidence: dates
   written differently were not written by the same hand.
6. **Time zones are never assumed.** `Z`, `UTC`, `GMT`, numeric offsets,
   `EST`/`EDT`/`PST`/`PDT`/`MDT`/`CDT`, `ET`/`PT` are understood. A time with
   no zone is flagged unless the operator names the zone for that file; then
   times in a repeated or skipped clock hour are still flagged.
7. **Transactions file as a second opinion.** If the customers date is
   exact and the latest `renews_at` for the same member and product differs:
   flagged. If the customers date is unusable and the transactions date is
   exact and does not contradict what can still be read of the customers
   date: the transactions date is used and reported. Refunded charges are
   ignored. Charges are matched by email and product, or by customer id and
   product when the charges under that id do not name a different email.
8. **Status.** `enabled`/`active` -> active (renews at the exported date);
   `free_trial` -> trialing (first charge at the date); `canceled` ->
   canceled (access until the date, no renewal); `disabled`/`expired` ->
   expired; `paused` -> paused (no renewal); frequency `custom`, or an action
   type of `gift`/`free` -> comped (no renewal); `refunded` -> refunded.
   Anything else: status `unknown`, no renewal, flagged. A renewal date in
   the past is kept exactly and, when the export time is known, pointed out.
9. **What a row grants.** Monthly/yearly frequency: a subscription. No
   frequency: `rental` or `purchase` if the action says so, nothing for a
   follower, otherwise flagged. Rentals carry their expiry; with a known
   export time, rentals already over are left out and reported.
10. **Billing.** `web` -> Stripe; `ios`/`tvos` -> Apple; `android` -> Google;
    `roku`; `fire_tv` -> Amazon; anything else unknown. `billing_movable` is
    true only for Stripe with a valid `cus_...` id. Store-billed members keep
    access until their date and have to subscribe again on the web.
11. **Damaged rows.** Encoding: BOM, UTF-16 with BOM, and per field UTF-8 or,
    failing that, Windows-1252 (reported per row). Delimiter: comma,
    semicolon, tab or pipe, whichever makes the header recognisable; Excel's
    `sep=` line is honoured. Line ends: LF, CRLF, lone CR, mixed. Then:
    - a quoted field may span lines, but a quote that does not close cleanly,
      or whose span would contain a complete row, is treated as a stray
      character: the row is flagged and the following rows are read normally;
    - a row with too many fields is read every way it could be put back
      (some of the extra fields as empty padding at the end, the rest as
      unquoted delimiters inside one field, at each position). A reading with an impossible value
      (letters in an id, no date in a date column, no email) is out; a
      reading with one status or frequency word the mover does not know
      stays in, because a real row may hold one. A field written in quotes
      is never part of a split field, and a split field has no piece that is
      empty, a date, an email or a word such as `true` or `enabled`. The row
      is repaired only if all remaining readings agree on email, ids,
      product, status, interval, dates, platform, coupon and consent; if
      they differ only in the name, the name is left empty and the member
      flagged; if they agree only on the email, the member is kept by email
      and everything else from the row is flagged; otherwise the row is not
      moved;
    - whatever its field count, a row in which two or more typed columns
      hold values that cannot be theirs has slipped sideways
      (`row_possibly_misaligned`): the member is kept by email, the rest is
      flagged. A typed column counts for this only when nearly all of its
      cells in the file validate, so a file with its own status words is
      not mistaken for a file of slipped rows;
    - a row split over two lines by an unquoted line break is rejoined when
      the two halves fit the header exactly and validate;
    - empty padding fields are removed when at least a third of the file's
      rows (and at least three) carry the same padding; a padded row in which several typed
      columns then hold values that cannot be theirs is flagged
      `row_possibly_misaligned`;
    - a short row, a row with a stray quote, a last row not ended by a line
      break (unless it ends in a complete `true`/`false`), and a row whose
      two copies of a column disagree are damaged: the member is kept by
      email only, whatever the row grants is flagged with empty dates, and a
      member seen only in damaged rows is flagged.
12. **Columns.** Found by name through a list of synonyms, in any order.
    Missing columns are reported; a missing date column flags every
    subscription, a missing status or frequency column likewise. Unknown
    columns are ignored and listed. A file with no recognisable header moves
    nothing.
13. **Prices** are integer minor units. `cents` is used when present (number
    or digits in a string) and must agree with the display text if both can
    be read. Without `cents`, `$9.99`, `9,99 €`, `£12.50` are
    read; a bare `999` is not (units or cents?), `1,234` is not (thousands or
    decimals?), and a currency sign that contradicts the currency code flags
    the plan. A product without a price is moved without plans and flagged.
14. **Videos and collections.** A video needs an id; without title, duration
    or any file reference it is moved and flagged. Free/paid comes from
    `is_free` or `plans`; if the export is silent the video is paid and
    `access_basis` says `defaulted`. Repeated pages are merged; the same id
    with different content is flagged. Missing pages (gaps in page numbers, a
    `next` link with no next page, fewer objects than `total`) make the plan
    `complete: false`. A collection keeps the position of a video that is not
    in the export, marked `present: false`, and that video is reported by id.

## Second pass before cut-over

Run the mover again on a newer export with `--previous` pointing at the
first plan. Ids are stable, so `apply-ops.json` holds one upsert per entity
marked `create`, `update` or `unchanged`, plus the list of entities that
were in the first plan and are not in the second (`absent`; the mover never
deletes). Each op carries a content hash; a target that implements
`apply::ApplyTarget` writes only when the hash differs, so applying twice
changes nothing. `hold_for_review` is true for anything flagged.

Emerald Studio itself does not exist in this crate yet: there is the
contract (`src/apply.rs`), an in-memory target and tests, no database writer.

## Checks

Everything, from the repository root (set your own target directory):

```
cargo fmt -p studio-mover -- --check
cargo clippy -p studio-mover --all-targets
cargo test --release -p studio-mover
cargo run --release -p studio-mover --bin mover-check -- --bundles 2000 --seed 1
cargo run --release -p studio-mover --bin mover-check -- --big 1000000 /tmp/studio-mover-big
```

- `cargo test`: unit tests; `tests/fixtures.rs`, one hand-written bundle per
  kind of damage under `tests/fixtures/`; `tests/properties.rs`, property
  tests (the reader on arbitrary bytes never panics and accounts for every
  physical line; well-formed tables round-trip in every dialect; the mover on
  arbitrary and on mutated exports always balances; small generated bundles
  have nothing silently wrong); `tests/idempotency.rs`, stable ids, second
  pass, and a test that the scorer catches deliberately wrong plans;
  `tests/cli.rs`, the command line.
- `mover-check --bundles N --seed S [--max-members M]`: the main check. For each bundle it
  invents a customer with known truth, renders a clean export, applies a
  random stack of damage (the classes are listed in its output), runs the
  mover and scores the plan. Sizes run from 10 to 50,000 members; with
  `--max-members M` every bundle has 1 to M members instead (small bundles
  are where odd combinations show up, and they are cheap). It prints a
  table and exits non-zero if anything is silently wrong. `--per-class`
  prints a table per damage class; `--one <bundle-seed> <members> [dir]`
  replays one bundle and can write it to a directory.
- `mover-check --big N <dir>`: writes an N-member export straight to disk,
  moves it from disk, and checks every member and renewal by recomputation.

How the scorer counts: `exact` is in the plan, unflagged, every value right.
`must-flag` is something the damage made unrecoverable (a date-only renewal,
an unknown status, a video on a missing page) that the mover flagged or
reported. `may-flag` is a row damaged in a way that is sometimes repairable;
flagged. `overflag` is recoverable but flagged. `WRONG` is everything else:
an unflagged wrong value, a wrong value under a flag, something missing with
no report, something in the plan that does not exist. `WRONG` must be 0.

### Measured

On code commit `de9d5b4` (4 cores), generated data only, no real export:

`mover-check --bundles 2000 --seed 1`: 2,600,072 customer rows, 175 s, PASS.

| | total | exact | must-flag | may-flag | overflag | WRONG | exact % of recoverable |
|---|---|---|---|---|---|---|---|
| videos | 101,513 | 89,406 | 12,107 | 0 | 0 | 0 | 100.000 |
| collections | 5,003 | 4,856 | 147 | 0 | 0 | 0 | 100.000 |
| prices | 7,462 | 6,434 | 1,028 | 0 | 0 | 0 | 100.000 |
| members | 2,260,555 | 2,156,212 | 69,449 | 34,894 | 0 | 0 | 98.407 |
| renewals | 2,083,333 | 1,267,000 | 776,625 | 39,705 | 3 | 0 | 96.961 |
| purchases | 176,299 | 154,734 | 18,818 | 2,747 | 0 | 0 | 98.256 |

Flagged entities without a report entry: 0. Unbalanced reconciliations: 0.
Of the rows damaged in a way that is only sometimes repairable, 15,435 of
50,329 members and 15,361 of 55,066 renewals were repaired exactly; the rest
were flagged. The large must-flag share of renewals is by construction: whole
bundles are generated with date-only dates, times without a zone, a missing
date, status or frequency column, where no renewal can be recovered.

`mover-check --bundles 20000 --max-members 40`, seeds 201 to 205 (100,000
small bundles): PASS, WRONG 0 (members 2,046,661 total, 1,932,684 exact, 10
over-flagged; renewals 1,889,815 total, 1,261,303 exact, 7 over-flagged).

`mover-check --big 1000000`: 193 MB file, 31 s, peak memory 2.1 GB, 999,980
members planned, 999,949 renewals exact, 31 flagged as expected, 0 wrong.

`cargo test --release`: 62 tests pass.

These numbers were reached after the self-check found real faults in the
mover, each fixed: a stray quote swallowing following rows; padded rows left
out of the day/month evidence (an ambiguous date read the wrong way with no
flag); charges matched by a customer id that belonged to someone else; rows
slipped sideways with the header's field count; a wrong reading of a damaged
row standing alone because the true one held an unknown status word. Small
bundles found most of them. Earlier runs of the same campaign on earlier
commits failed at roughly one bundle in 20,000 to 40,000 until the last of
these was fixed, so a further rare combination is likely to exist.

## Known limits

- **The export shape is partly assumed** (see the shape document). Column
  names are matched through synonyms, but the real text format and time zone
  of Vimeo's date columns have not been seen. If Vimeo writes
  `expiration_date` without a zone, every renewal is flagged until the
  operator names the zone; if it writes dates only, every renewal is flagged
  and stays flagged: there is deliberately no "assume midnight" switch.
- **The self-check knows only the damage it was taught.** Its generator and
  the mover were written by the same hand; the scorer compares against
  independent truth, but a kind of damage nobody thought of is not in it.
- **Both day/month orders in one file, written the same way.** If a file
  mixes month-first and day-first rows in one notation and only one of the
  two orders happens to contain a date with a day above 12, every ambiguous
  date in it is read in that order, and the rows written the other way are
  wrong without a flag. No reader can see this from the file. It is what
  "decide from the file as a whole" costs; the report states the decision and
  its evidence counts for exactly this reason. `dates::tests::
  known_limit_both_orders_in_one_notation` pins the behaviour. The
  self-check does not generate this case (its truth is neither recoverable
  nor detectable); it does generate both orders in two notations.
- A spreadsheet silently changing a value into another valid value (a coupon
  `00123` saved as `123`, a long numeric id rounded but not shown in
  scientific notation) cannot be detected by anyone.
- In a file whose rows are padded with empty fields, a row that is *not*
  padded, has exactly as many unquoted delimiters in a text field as the
  padding is wide, ends in that many empty real columns, and has only text
  columns after the split, is read as padded: its text columns (a name) are
  then wrong. Its email, ids, status and dates cannot be affected, because
  any shift of a typed column is caught.
- A field that is partly UTF-8 and partly not is read whole as Windows-1252
  and reported per row; accented letters in it may come out wrong.
- Members and subscriptions are held in memory while the plan is built (the
  input file is streamed, never loaded). One million members take about
  2 GB.
- `created_at` of a member is kept only when exact, otherwise the calendar
  date (`created_on`) or nothing; that is reported once per file.
- Nothing is downloaded. `source_file.url` is what the export lists.
- Stripe card data cannot be moved by this tool. `provider_customer_id` is
  carried so that cards can be re-attached after Vimeo and Stripe copy the
  customer data between accounts.
