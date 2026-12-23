//! Codes to plain sentences.

use crate::db::{ListedItem, MoveKind};
use serde_json::{Value, json};
use studio_mover::report::Code;

/// The day/month decision of a file, as the mover describes it.
pub fn date_order(raw: &str) -> Value {
    let (says, sure) = match raw.split([' ', ',']).next().unwrap_or("") {
        "day_first" => ("Dates are read day first: 3/4 is 3 April.", true),
        "month_first" => ("Dates are read month first: 3/4 is March 4.", true),
        "conflict" => (
            "Some dates only make sense day first and others only month first. Dates that could be either are held for you.",
            false,
        ),
        "unresolved" => (
            "Nothing in the file shows whether the day or the month comes first. Those dates are held for you.",
            false,
        ),
        _ => (
            "The file writes dates in several ways; each way was decided on its own.",
            false,
        ),
    };
    json!({"says": says, "sure": sure, "detail": raw})
}

/// Why something waits for a person.
pub fn reason(code: &str) -> String {
    let own = match code {
        "no_name" | "no_title" => "It has no name in the export.",
        "price_unknown" => "Its price is not usable in the export.",
        "currency_not_billed" => "Its currency cannot be charged here.",
        "another_currency" => {
            "It is priced in another currency than the rest. One studio charges in one currency."
        }
        "rental_length_unknown" => "The export has a rental price but not how long a rental lasts.",
        "titles_unknown" => "The export does not say which films this product covers.",
        "title_held" => "A film it covers is itself waiting for you.",
        "several_titles_one_price" => {
            "One price covers several films; here every film has its own price."
        }
        "plan_held" => "The plan it belongs to is itself waiting for you.",
        "plan_unknown" => "The export does not say which plan it is.",
        "product_held" => "The product it belongs to is itself waiting for you.",
        "member_held" => "The member is itself waiting for you.",
        "address_not_accepted" => "The email address cannot be used for signing in.",
        "address_of_another_member" => {
            "Another member in the export already uses this email address here."
        }
        "date_missing" => "It has no usable date.",
        "date_unusable" => "Its date cannot be turned into an exact moment.",
        "platform_unknown" => {
            "The export does not say who bills this member, so charging them here could charge them twice."
        }
        "renewal_date_has_passed" => {
            "Its renewal date has already passed. The old platform may have charged it since."
        }
        "coupon_value_unknown" => {
            "It has a coupon code, and the export does not say what the coupon is worth."
        }
        "paused" => {
            "It was paused. The member keeps access to the date already paid for and is not charged."
        }
        "payment_was_failing" => "The last payment was failing on the old platform.",
        "status_unknown" => "Its status is not known.",
        "second_subscription" => {
            "The member has another subscription that renews here. This one gives access to its date and is not charged."
        }
        "already_subscribed_here" => {
            "The member already has a subscription here. This one gives access to its date and is not charged."
        }
        "absent_from_newer_export" => {
            "It was in an earlier export and is not in the newest. It gives access to its date and is not charged."
        }
        "price_differs_here" => {
            "The member pays another price on the old platform than the plan costs here."
        }
        // The mover's finer reasons.
        "date_empty" => "It has no date in the export.",
        "date_unparseable" => "Its date is not readable.",
        "date_ambiguous_day_month" => "In its date, day and month cannot be told apart.",
        "date_invalid_date" => "Its date does not exist in the calendar.",
        "date_date_only" => "The export gives the day but not the time of day.",
        "date_no_seconds" => "The export gives the time without the seconds.",
        "date_no_time_zone" => {
            "Its time has no time zone. Choosing a time zone for the file settles this for everybody."
        }
        "date_dst_ambiguous" => "Its time happened twice, on the night the clocks went back.",
        "date_dst_gap" => {
            "Its time never happened: it falls in the hour skipped when the clocks went forward."
        }
        "date_sub_second" => "Its time has fractions of a second.",
        "date_excel_serial" => "A spreadsheet turned its date into a day number.",
        "price_disagrees" => "The export gives two different prices for it.",
        "currency_unknown" => "The export does not say in which currency its price is.",
        "price_units_or_cents" => "Its price could be in whole units or in cents.",
        "price_separator_ambiguous" => {
            "In its price, the decimal sign cannot be told from the thousands sign."
        }
        "price_unreadable" => "Its price is not readable.",
        "price_missing" => "It has no price in the export.",
        "product_not_in_export" => "Members refer to it, but it is not in the export itself.",
        "only_seen_in_damaged_rows" => "Every row of this member in the export is damaged.",
        "name_unreadable" => "The first and last name of this member cannot be told apart.",
        "schedule_unreadable" => "It was scheduled, and the date it goes live is not readable.",
        "product_conflict" | "collection_conflict" => {
            "It appears twice in the export with different content."
        }
        _ => "",
    };
    if !own.is_empty() {
        return own.to_string();
    }
    if let Some(why) = code.strip_prefix("refused: ") {
        return format!("Billing refused it: {why}");
    }
    let slug = code.split(':').next().unwrap_or(code);
    match Code::all().iter().find(|c| c.slug() == slug) {
        Some(c) => c.problem().to_string(),
        None => code.replace('_', " "),
    }
}

/// Counts by code as sentences, the most frequent first.
pub fn because(by_code: &Value) -> Value {
    let mut n: Vec<(u64, String)> = Vec::new();
    for (code, count) in by_code.as_object().into_iter().flatten() {
        let (says, count) = (reason(code), count.as_u64().unwrap_or(0));
        match n.iter_mut().find(|(_, s)| *s == says) {
            Some(x) => x.0 += count,
            None => n.push((count, says)),
        }
    }
    n.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    n.into_iter()
        .map(|(count, says)| json!({"count": count, "says": says}))
        .collect()
}

/// Which decisions make sense for a held thing.
fn choices(i: &ListedItem) -> Vec<&'static str> {
    let has = |c: &str| i.why.iter().any(|w| w == c);
    let mut v = Vec::new();
    match i.kind {
        MoveKind::Subscription => {
            if !has("member_held") {
                v.push("access");
                if !has("second_subscription") && !has("already_subscribed_here") {
                    v.push("renew");
                }
            }
        }
        MoveKind::Purchase => {
            if !has("member_held") && !has("title_held") && !has("titles_unknown") {
                v.push(if i.doc["kind"] == "purchase" {
                    "accept"
                } else {
                    "access"
                });
            }
        }
        // Prices are answered as questions, for everybody at once.
        MoveKind::Plan => {}
        MoveKind::Member => {
            if !has("address_not_accepted") && !has("address_of_another_member") {
                v.push("accept");
            }
        }
        MoveKind::Product | MoveKind::Video | MoveKind::Collection => v.push("accept"),
    }
    v.push("dismiss");
    v
}

/// A held thing as the list shows it.
pub fn held(i: &ListedItem) -> Value {
    let d = &i.doc;
    let name = ["title", "name", "email", "member_email"]
        .iter()
        .find_map(|k| d[*k].as_str())
        .unwrap_or("");
    let facts: serde_json::Map<String, Value> = [
        "source_id",
        "status",
        "interval",
        "kind",
        "source_product_id",
        "next_renewal_at",
        "access_until",
        "expires_at",
        "date_hint",
        "billing_platform",
        "coupon",
        "price_cents",
        "currency",
    ]
    .iter()
    .filter(|k| !d[**k].is_null())
    .map(|k| (k.to_string(), d[*k].clone()))
    .collect();
    json!({
        "kind": i.kind, "id": i.id, "name": name, "facts": facts,
        "why": i.why.iter().map(|w| json!({"code": w, "says": reason(w)})).collect::<Vec<_>>(),
        "absent": i.absent, "choices": choices(i),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mover_code_has_a_sentence() {
        for c in Code::all() {
            assert!(reason(c.slug()).ends_with('.'), "{}", c.slug());
        }
        assert_eq!(
            reason("date_unusable:no_time_zone"),
            Code::DateUnusable.problem()
        );
    }
}
