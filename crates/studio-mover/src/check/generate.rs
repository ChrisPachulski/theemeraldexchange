//! Seeded generator: a true customer, a clean export, then damage.

use super::{Expect, Rng, TCollection, TMember, TPrice, TSub, TVideo, Truth};
use crate::bundle::MemBundle;
use crate::csv::{encode_cp1252, write_field};
use crate::dates::{self, OrderDecision, OrderEvidence, Resolved, fmt_utc};
use crate::mover::Options;
use chrono::TimeZone;
use chrono_tz::Tz;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// What to generate.
#[derive(Debug, Clone)]
pub struct GenConfig {
    /// Seed: the same seed gives the same bundle.
    pub seed: u64,
    /// Number of members.
    pub members: usize,
    /// When false, no damage is applied (clean export).
    pub corrupt: bool,
}

/// A generated bundle and what is true about it.
pub struct Generated {
    /// The export files.
    pub bundle: MemBundle,
    /// The truth.
    pub truth: Truth,
    /// Names of the damage classes applied.
    pub classes: Vec<&'static str>,
    /// Options to run the mover with.
    pub options: Options,
}

/// 2026-12-22T12:00:00Z, the pretend export time.
pub const AS_OF: i64 = 1_798_027_200;

const C_ID: usize = 0;
const C_EMAIL: usize = 1;
const C_FIRST: usize = 2;
const C_LAST: usize = 3;
const C_CITY: usize = 4;
const C_PID: usize = 7;
const C_PNAME: usize = 8;
const C_ACTION: usize = 9;
const C_ATYPE: usize = 10;
const C_STATUS: usize = 11;
const C_FREQ: usize = 12;
const C_PLATFORM: usize = 13;
const C_COUPON: usize = 14;
const C_PROMO: usize = 17;
const C_REFERRER: usize = 19;
const C_EVENT: usize = 20;
const C_CREATED: usize = 21;
const C_EXP: usize = 22;
const C_OPTIN: usize = 23;
const C_CONVERTED: usize = 24;
const C_STRIPE: usize = 25;

const HEADERS: [&str; 26] = [
    "customer_id",
    "email",
    "first_name",
    "last_name",
    "city",
    "state",
    "country",
    "product_id",
    "product_name",
    "action",
    "action_type",
    "status",
    "frequency",
    "platform",
    "coupon_code",
    "coupon_code_id",
    "promotion_id",
    "promotion_code",
    "campaign",
    "referrer",
    "event_created_at",
    "customer_created_at",
    "expiration_date",
    "marketing_opt_in",
    "converted_to_paid",
    "stripe_customer_id",
];

const FIRST: [&str; 22] = [
    "Ann",
    "Bob",
    "Zo\u{eb}",
    "Jos\u{e9}",
    "Ren\u{e9}e",
    "\u{141}ukasz",
    "J\u{fc}rgen",
    "\u{674e}",
    "\u{645}\u{62d}\u{645}\u{62f}",
    "\u{5d3}\u{5d5}\u{5d3}",
    "Emma \u{1F600}",
    "Anne-Marie",
    "D\"Angelo",
    "Mary Jo",
    "S\u{f8}ren",
    "Chlo\u{e9}",
    "Nguy\u{1ec5}n",
    "Olu",
    "Priya",
    "Fran\u{e7}ois",
    "Bj\u{f6}rk",
    "Sam",
];

const LAST: [&str; 18] = [
    "Smith",
    "O'Brien",
    "Garc\u{ed}a",
    "M\u{fc}ller",
    "Smith, Jr.",
    "Lee; PhD",
    "\u{738b}",
    "\u{627}\u{644}\u{62d}\u{633}\u{646}",
    "\u{5db}\u{5d4}\u{5df}",
    "van der Berg",
    "N\u{fa}\u{f1}ez",
    "D'Souza \u{1F3AC}",
    "Okafor",
    "Kowalski",
    "\u{c5}str\u{f6}m",
    "Tan\tTab",
    "Bell",
    "Quinn",
];

#[derive(Clone)]
struct Row {
    cells: Vec<String>,
    member: usize,
    sub: Option<usize>,
    /// 0 none, 1 unquoted delimiter, 2 unquoted newline, 3 stray quote,
    /// 4 two copies of a column disagree.
    exp_raw: String,
    structural: u8,
    email_dead: bool,
    must: bool,
    tail_damage: bool,
}

struct Product {
    id: u64,
    name: String,
    tvod: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum DateStyle {
    IsoZ,
    SpaceUtc,
    Offset,
    Mixed,
    Naive,
    SlashMdy,
    SlashDmy,
    SlashBoth,
    ExcelDateOnly,
    ExcelMinute,
}

fn render_ts(r: &mut Rng, t: i64, style: DateStyle, tz: Tz) -> String {
    let utc = chrono::DateTime::from_timestamp(t, 0).unwrap_or_default();
    match style {
        DateStyle::IsoZ => fmt_utc(t),
        DateStyle::SpaceUtc => utc.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        DateStyle::Offset => {
            let offs = [
                -8 * 3600,
                -5 * 3600,
                0,
                3600,
                2 * 3600,
                5 * 3600 + 1800,
                9 * 3600,
            ];
            let off = *r.pick(&offs);
            let fo = chrono::FixedOffset::east_opt(off)
                .unwrap_or_else(|| chrono::FixedOffset::east_opt(0).expect("zero offset"));
            let local = utc.with_timezone(&fo);
            if r.chance(50) {
                local.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
            } else {
                local.format("%Y-%m-%d %H:%M:%S %z").to_string()
            }
        }
        DateStyle::Mixed => match r.below(5) {
            0 => fmt_utc(t),
            1 => utc.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
            2 => render_ts(r, t, DateStyle::Offset, tz),
            3 => utc.format("%b %-d, %Y %-I:%M:%S %p UTC").to_string(),
            _ => utc.format("%d-%b-%Y %H:%M:%S +00:00").to_string(),
        },
        DateStyle::Naive => utc
            .with_timezone(&tz)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        DateStyle::SlashMdy => utc.format("%-m/%-d/%Y %H:%M:%S UTC").to_string(),
        DateStyle::SlashDmy => utc.format("%-d/%-m/%Y %H:%M:%S UTC").to_string(),
        // Two hands in one file, each with its own notation: month-first
        // with slashes, day-first with dots. (Both orders in one and the
        // same notation cannot be told apart by anyone when only one of
        // them happens to show a day above 12; that case is a documented
        // limit of the whole-file rule, see `dates::tests`, and is not
        // generated because its truth is neither recoverable nor
        // detectable.)
        DateStyle::SlashBoth => {
            if r.chance(50) {
                utc.format("%-m/%-d/%Y %H:%M:%S UTC").to_string()
            } else {
                utc.format("%d.%m.%Y %H:%M:%S UTC").to_string()
            }
        }
        DateStyle::ExcelDateOnly => utc.format("%-m/%-d/%y").to_string(),
        DateStyle::ExcelMinute => utc.format("%Y-%m-%d %H:%M").to_string(),
    }
}

fn pages(kind: &str, base: &str, items: Vec<Value>, per_page: usize) -> Vec<(u64, Value)> {
    let total = items.len();
    let n_pages = total.div_ceil(per_page).max(1);
    let mut out = Vec::new();
    let mut it = items.into_iter();
    for p in 1..=n_pages {
        let chunk: Vec<Value> = it.by_ref().take(per_page).collect();
        let next = if p < n_pages {
            json!(format!("{base}?page={}", p + 1))
        } else {
            Value::Null
        };
        let prev = if p > 1 {
            json!(format!("{base}?page={}", p - 1))
        } else {
            Value::Null
        };
        let mut emb = serde_json::Map::new();
        let count = chunk.len();
        emb.insert(kind.to_string(), Value::Array(chunk));
        out.push((
            p as u64,
            json!({
                "_links": {
                    "self": {"href": format!("{base}?page={p}")},
                    "first": {"href": base},
                    "prev": {"href": prev},
                    "next": {"href": next},
                    "last": {"href": format!("{base}?page={n_pages}")}
                },
                "count": count,
                "total": total,
                "_embedded": Value::Object(emb)
            }),
        ));
    }
    out
}

fn uniq_id(r: &mut Rng, used: &mut BTreeSet<u64>, lo: i64, hi: i64) -> u64 {
    loop {
        let v = r.range(lo, hi) as u64;
        if used.insert(v) {
            return v;
        }
    }
}

fn to_bytes(v: &Value, r: &mut Rng) -> Vec<u8> {
    let mut b = if r.chance(50) {
        serde_json::to_vec_pretty(v)
    } else {
        serde_json::to_vec(v)
    }
    .unwrap_or_default();
    if r.chance(10) {
        let mut with = vec![0xEF, 0xBB, 0xBF];
        with.append(&mut b);
        b = with;
    }
    b
}

#[allow(clippy::too_many_lines)]
fn gen_catalog(
    r: &mut Rng,
    cfg: &GenConfig,
    truth: &mut Truth,
    files: &mut BTreeMap<String, Vec<u8>>,
    classes: &mut Vec<&'static str>,
) -> (Vec<Product>, bool) {
    let c = cfg.corrupt;
    let mut used = BTreeSet::new();
    // Products.
    let n_sub_products = r.range(1, 3) as usize;
    let mut products: Vec<Product> = Vec::new();
    let mut pjson: Vec<Value> = Vec::new();
    let has_products_json = !(c && r.chance(8));
    if !has_products_json {
        classes.push("no_products_json");
    }
    for i in 0..=n_sub_products {
        let tvod = i == n_sub_products;
        let id = uniq_id(r, &mut used, 1000, 999_999);
        let name = if tvod {
            "Film Shop".to_string()
        } else {
            format!(
                "{} Pass {}",
                r.pick(&["Studio", "Yoga", "Cin\u{e9}ma", "Dojo"]),
                i + 1
            )
        };
        let currency = *r.pick(&["USD", "EUR", "GBP"]);
        let monthly = r.range(3, 39) * 100 + *r.pick(&[0, 99, 50, 49]);
        let disp = |cents: i64| -> String {
            let (u, f) = (cents / 100, cents % 100);
            match currency {
                "USD" => {
                    if f == 0 {
                        format!("${u}")
                    } else {
                        format!("${u}.{f:02}")
                    }
                }
                "EUR" => format!("{u},{f:02} \u{20ac}"),
                _ => format!("\u{a3}{u}.{f:02}"),
            }
        };
        let mut price = serde_json::Map::new();
        let no_price = c && r.chance(5);
        if no_price {
            classes.push("product_no_price");
        }
        let keys: [(&str, &'static str, i64); 2] = if tvod {
            [
                ("purchase", "purchase", monthly * 2),
                ("rental", "rental", monthly),
            ]
        } else {
            [
                ("monthly", "month", monthly),
                ("yearly", "year", monthly * 10),
            ]
        };
        for (key, interval, cents) in keys {
            let form = if c { r.below(14) } else { 0 };
            let (entry, expect) = match form {
                1 => {
                    classes.push("price_cents_as_string");
                    (
                        json!({"cents": cents.to_string(), "currency": currency, "formatted": disp(cents)}),
                        Expect::Exact,
                    )
                }
                2 => {
                    classes.push("price_text_only");
                    (
                        json!({"cents": null, "currency": currency, "formatted": disp(cents)}),
                        Expect::Exact,
                    )
                }
                3 => {
                    classes.push("price_bare_number");
                    (
                        json!({"cents": null, "currency": currency, "formatted": cents.to_string()}),
                        Expect::MustFlag,
                    )
                }
                4 if currency == "USD" => {
                    classes.push("price_currency_mismatch");
                    (
                        json!({"cents": cents, "currency": "USD", "formatted": format!("{},{:02} \u{20ac}", cents / 100, cents % 100)}),
                        Expect::MustFlag,
                    )
                }
                _ => (
                    json!({"cents": cents, "currency": currency, "formatted": disp(cents)}),
                    Expect::Exact,
                ),
            };
            if !no_price {
                price.insert(key.to_string(), entry);
            }
            if has_products_json && !tvod {
                truth.prices.push(TPrice {
                    product: id,
                    interval,
                    cents,
                    currency,
                    expect: if no_price { Expect::MustFlag } else { expect },
                });
            }
        }
        pjson.push(json!({
            "_links": {"self": {"href": format!("https://api.vhx.tv/products/{id}")}},
            "_embedded": {},
            "id": id,
            "name": name,
            "description": "A product",
            "price": if no_price { Value::Null } else { Value::Object(price) },
            "is_active": true,
            "created_at": "2019-02-25T20:19:30Z",
            "updated_at": "2024-02-25T20:19:30Z"
        }));
        products.push(Product { id, name, tvod });
    }
    if has_products_json {
        for (p, v) in pages("products", "https://api.vhx.tv/products", pjson, 100) {
            files.insert(format!("products_page_{p}.json"), to_bytes(&v, r));
        }
    }
    // Videos.
    let nv = (cfg.members / 15).clamp(4, 240) + r.below(6) as usize;
    let mut vjson: Vec<Value> = Vec::new();
    let mut extra_objects: Vec<Value> = Vec::new();
    for i in 0..nv {
        let id = uniq_id(r, &mut used, 100_000, 9_999_999);
        let title = format!(
            "{} {} #{i}",
            r.pick(&[
                "Morning Flow",
                "Le\u{e7}on",
                "Kata",
                "Behind the Scenes \u{1F3A5}",
                "\u{62f}\u{631}\u{633}",
                "Deep Stretch, Part"
            ]),
            r.pick(&["One", "II", "\"Reprise\"", "(Live)"])
        );
        let mut description = Some(format!("Line one\nLine two for {id}"));
        let dur = r.range(30, 9000) as u64;
        let free = r.chance(20);
        let src = format!("https://cdn.example.com/v/{id}/1080p.mp4");
        let mut v = json!({
            "_links": {
                "self": {"href": format!("https://api.vhx.tv/videos/{id}")},
                "files": {"href": format!("https://api.vhx.tv/videos/{id}/files")}
            },
            "_embedded": {"files": [
                {"_links": {"self": {"href": format!("https://api.vhx.tv/videos/{id}/files?quality=adaptive&format=m3u8")}},
                 "quality": "adaptive", "format": "m3u8", "method": "hls", "size": {"bytes": 1000, "formatted": "1 KB"}, "mime_type": "application/x-mpegURL"},
                {"_links": {"source": {"href": format!("https://cdn.example.com/v/{id}/720p.mp4")}},
                 "quality": "720p", "format": "mp4", "method": "progressive", "size": {"bytes": 500_000_000u64, "formatted": "500 MB"}, "mime_type": "video/mp4"},
                {"_links": {"source": {"href": src}},
                 "quality": "1080p", "format": "mp4", "method": "progressive", "size": {"bytes": 1_073_741_824u64, "formatted": "1 GB"}, "mime_type": "video/mp4"}
            ]},
            "id": id,
            "title": title,
            "description": description,
            "status": "uploaded",
            "duration": {"seconds": dur, "formatted": format!("{:02}:{:02}:{:02}", dur / 3600, dur % 3600 / 60, dur % 60)},
            "thumbnail": {"small": format!("https://cdn.example.com/t/{id}-s.jpg"), "medium": format!("https://cdn.example.com/t/{id}-m.jpg"), "large": format!("https://cdn.example.com/t/{id}-l.jpg"), "source": format!("https://cdn.example.com/t/{id}.jpg")},
            "tracks": {"subtitles": []},
            "metadata": {"series_name": "Series", "season_name": "Season 1", "season_number": 1, "episode_number": i + 1, "advertising_keywords": []},
            "plans": if free { json!(["public"]) } else { json!(["standard"]) },
            "files_count": 3,
            "created_at": "2020-02-25T20:19:30Z",
            "updated_at": "2024-02-25T20:19:30Z"
        });
        let mut tv = TVideo {
            id,
            title: Some(title),
            description: None,
            duration: Some(dur),
            free,
            source_url: Some(src),
            expect: Expect::Exact,
        };
        if c {
            match r.below(40) {
                0 => {
                    classes.push("video_title_null");
                    v["title"] = Value::Null;
                    tv.title = None;
                    tv.expect = Expect::MustFlag;
                }
                1 => {
                    classes.push("video_description_null");
                    v["description"] = Value::Null;
                    description = None;
                }
                2 => {
                    classes.push("video_duration_null");
                    v["duration"] = Value::Null;
                    tv.duration = None;
                    tv.expect = Expect::MustFlag;
                }
                3 => {
                    classes.push("video_duration_text_only");
                    if let Some(d) = v["duration"].as_object_mut() {
                        d.remove("seconds");
                    }
                }
                4 => {
                    classes.push("video_id_as_string");
                    v["id"] = json!(format!("{id}"));
                }
                5 => {
                    classes.push("video_id_as_float");
                    v["id"] = json!(id as f64);
                }
                6 => {
                    classes.push("video_files_not_embedded");
                    v["_embedded"] = json!({});
                    tv.source_url = None;
                }
                7 => {
                    classes.push("video_no_source_at_all");
                    v["_embedded"] = Value::Null;
                    if let Some(l) = v["_links"].as_object_mut() {
                        l.remove("files");
                    }
                    tv.source_url = None;
                    tv.expect = Expect::MustFlag;
                }
                8 => {
                    classes.push("json_null_entry");
                    extra_objects.push(Value::Null);
                }
                9 => {
                    classes.push("video_without_id");
                    extra_objects.push(json!({"title": "No id", "duration": {"seconds": 5}}));
                }
                10 => {
                    classes.push("video_duplicate_conflicting");
                    let mut dup = v.clone();
                    dup["title"] = json!("A different title");
                    extra_objects.push(dup);
                    tv.expect = Expect::MustFlag;
                }
                _ => {}
            }
        }
        tv.description = description;
        truth.videos.push(tv);
        vjson.push(v);
    }
    // Collections (built before pages are damaged so they can refer to any video).
    let nc = if nv >= 2 { r.range(1, 4) as usize } else { 0 };
    let coll_ids: Vec<u64> = (0..nc)
        .map(|_| uniq_id(r, &mut used, 10_000, 99_999))
        .collect();
    let mut cjson: Vec<Value> = Vec::new();
    let mut referenced: BTreeSet<u64> = BTreeSet::new();
    for (ci, &cid) in coll_ids.iter().enumerate() {
        let mut vids: Vec<u64> = truth.videos.iter().map(|v| v.id).collect();
        r.shuffle(&mut vids);
        vids.truncate(r.range(1, (nv as i64).min(40)) as usize);
        let mut items: Vec<(bool, u64)> = vids.iter().map(|v| (true, *v)).collect();
        if ci + 1 < nc && r.chance(40) {
            let pos = r.below(items.len() as u64 + 1) as usize;
            items.insert(pos, (false, coll_ids[ci + 1]));
        }
        for (is_v, id) in &items {
            if *is_v {
                referenced.insert(*id);
            }
        }
        let item_json: Vec<Value> = items
            .iter()
            .map(|(is_v, id)| {
                if *is_v {
                    if r.chance(80) {
                        json!({"_links": {"self": {"href": format!("https://api.vhx.tv/videos/{id}")}}, "id": id, "title": "x", "duration": {"seconds": 1}})
                    } else {
                        json!({"id": id, "entity_type": "video", "title": "x"})
                    }
                } else {
                    json!({"_links": {"self": {"href": format!("https://api.vhx.tv/collections/{id}")}}, "id": id, "name": "nested", "type": "season", "items_count": 1})
                }
            })
            .collect();
        let mut expect = Expect::Exact;
        let mut obj = json!({
            "_links": {"self": {"href": format!("https://api.vhx.tv/collections/{cid}")}, "items": {"href": format!("https://api.vhx.tv/collections/{cid}/items")}},
            "_embedded": {},
            "id": cid,
            "name": format!("Collection {ci}"),
            "slug": format!("collection-{ci}"),
            "type": *r.pick(&["series", "season", "playlist", "category", "movie"]),
            "description": null,
            "items_count": items.len(),
            "created_at": "2020-02-25T20:19:30Z",
            "updated_at": "2024-02-25T20:19:30Z"
        });
        if r.chance(50) {
            obj["_embedded"] = json!({"items": item_json});
        } else {
            let per = *r.pick(&[3usize, 10, 50]);
            let mut ps = pages(
                "items",
                &format!("https://api.vhx.tv/collections/{cid}/items"),
                item_json,
                per,
            );
            if c && ps.len() >= 2 && r.chance(15) {
                classes.push("collection_items_page_missing");
                let k = r.below(ps.len() as u64) as usize;
                ps.remove(k);
                expect = Expect::MustFlag;
            }
            if c && r.chance(15) {
                classes.push("collection_items_page_duplicated");
                let k = r.below(ps.len() as u64) as usize;
                files.insert(
                    format!("collection_{cid}_items_copy.json"),
                    to_bytes(&ps[k].1.clone(), r),
                );
            }
            for (p, v) in ps {
                files.insert(
                    format!("collection_{cid}_items_page_{p}.json"),
                    to_bytes(&v, r),
                );
            }
        }
        cjson.push(obj);
        truth.collections.push(TCollection {
            id: cid,
            items,
            expect,
        });
    }
    for (p, v) in pages("collections", "https://api.vhx.tv/collections", cjson, 100) {
        files.insert(format!("collections_page_{p}.json"), to_bytes(&v, r));
    }
    // A video that a collection refers to but that is not exported.
    if c && r.chance(12) && !referenced.is_empty() {
        let pick: Vec<u64> = referenced.iter().copied().collect();
        let gone = *r.pick(&pick);
        let before = vjson.len();
        vjson.retain(|v| super::score::value_id(&v["id"]) != Some(gone));
        extra_objects.retain(|v| super::score::value_id(&v["id"]) != Some(gone));
        if vjson.len() < before {
            classes.push("video_referenced_but_absent");
            for tv in truth.videos.iter_mut().filter(|v| v.id == gone) {
                tv.expect = Expect::MustFlag;
                tv.title = None;
            }
            truth.incomplete = true;
        }
    }
    // Insert the extra objects at random places.
    for e in extra_objects {
        let pos = r.below(vjson.len() as u64 + 1) as usize;
        vjson.insert(pos, e);
    }
    let per = *r.pick(&[5usize, 10, 25, 100]);
    let mut vp = pages("videos", "https://api.vhx.tv/videos", vjson, per);
    if c && vp.len() >= 2 && r.chance(12) {
        classes.push("json_page_missing");
        let k = r.below(vp.len() as u64) as usize;
        let (_, gone) = vp.remove(k);
        let ids: BTreeSet<u64> = gone["_embedded"]["videos"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| super::score::value_id(&v["id"]))
                    .collect()
            })
            .unwrap_or_default();
        // A video whose only copy was on that page is gone; one that also has
        // a conflicting duplicate elsewhere is still there (and flagged).
        let still: BTreeSet<u64> = vp
            .iter()
            .flat_map(|(_, p)| {
                p["_embedded"]["videos"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|v| super::score::value_id(&v["id"]))
            .collect();
        let _ = still;
        let remaining: Vec<Value> = vp
            .iter()
            .flat_map(|(_, p)| {
                p["_embedded"]["videos"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .collect();
        for tv in truth.videos.iter_mut() {
            if ids.contains(&tv.id) {
                let copies: Vec<&Value> = remaining
                    .iter()
                    .filter(|v| super::score::value_id(&v["id"]) == Some(tv.id))
                    .collect();
                match copies.len() {
                    0 => {
                        tv.expect = Expect::MustFlag;
                        tv.title = None;
                    }
                    1 => {
                        // One copy survives: what it says is all the export says.
                        tv.title = copies[0]["title"].as_str().map(str::to_string);
                        if tv.expect == Expect::MustFlag
                            && tv.title.is_some()
                            && tv.duration.is_some()
                            && (tv.source_url.is_some() || copies[0]["_links"]["files"].is_object())
                        {
                            tv.expect = Expect::Exact;
                        }
                    }
                    _ => {}
                }
            }
        }
        truth.incomplete = true;
    } else if c && r.chance(10) {
        classes.push("json_envelope_nulls");
        for (_, p) in vp.iter_mut() {
            p["_links"] = Value::Null;
            p["total"] = Value::Null;
        }
    }
    if c && r.chance(15) {
        classes.push("json_page_duplicated");
        let k = r.below(vp.len() as u64) as usize;
        files.insert(
            "videos_page_again.json".to_string(),
            to_bytes(&vp[k].1.clone(), r),
        );
    }
    for (p, v) in vp {
        files.insert(format!("videos_page_{p}.json"), to_bytes(&v, r));
    }
    (products, has_products_json)
}

struct Dialect {
    delim: char,
    quote_all: bool,
    eol: u8,
    bom: bool,
    /// 0 utf-8, 1 windows-1252 where possible, 2 utf-16le.
    encoding: u8,
    sep_hint: bool,
    final_newline: bool,
    truncate: bool,
    trailing: bool,
    blank_lines: bool,
    repeat_header: bool,
}

/// Generate one bundle.
#[allow(clippy::too_many_lines)]
pub fn generate(cfg: &GenConfig) -> Generated {
    let mut r = Rng(cfg.seed.wrapping_mul(0x2545_F491_4F6C_DD1D) ^ 0x5EED);
    let r = &mut r;
    let c = cfg.corrupt;
    let mut classes: Vec<&'static str> = Vec::new();
    let mut truth = Truth::default();
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let (products, has_products_json) = gen_catalog(r, cfg, &mut truth, &mut files, &mut classes);
    let sub_products: Vec<&Product> = products.iter().filter(|p| !p.tvod).collect();
    let tvod = products.iter().find(|p| p.tvod);

    // ---- file-level choices ----
    let style = if !c {
        DateStyle::IsoZ
    } else {
        *r.pick(&[
            DateStyle::IsoZ,
            DateStyle::IsoZ,
            DateStyle::SpaceUtc,
            DateStyle::SpaceUtc,
            DateStyle::Offset,
            DateStyle::Mixed,
            DateStyle::Naive,
            DateStyle::Naive,
            DateStyle::SlashMdy,
            DateStyle::SlashDmy,
            DateStyle::SlashBoth,
            DateStyle::ExcelDateOnly,
            DateStyle::ExcelMinute,
        ])
    };
    classes.push(match style {
        DateStyle::IsoZ => "dates_iso_utc",
        DateStyle::SpaceUtc => "dates_space_utc",
        DateStyle::Offset => "dates_mixed_offsets",
        DateStyle::Mixed => "dates_mixed_formats",
        DateStyle::Naive => "dates_no_zone",
        DateStyle::SlashMdy => "dates_slash_month_first",
        DateStyle::SlashDmy => "dates_slash_day_first",
        DateStyle::SlashBoth => "dates_both_orders_two_notations",
        DateStyle::ExcelDateOnly => "dates_excel_date_only",
        DateStyle::ExcelMinute => "dates_excel_no_seconds",
    });
    let naive_zone: Tz = *r.pick(&[
        chrono_tz::America::New_York,
        chrono_tz::Europe::Berlin,
        chrono_tz::America::Los_Angeles,
    ]);
    let zone_given = style == DateStyle::Naive && r.chance(65);
    if style == DateStyle::Naive {
        classes.push(if zone_given {
            "dates_no_zone_but_operator_gave_zone"
        } else {
            "dates_no_zone_and_none_given"
        });
    }
    let stripe_col = r.chance(60);
    let pick_class = |r: &mut Rng, pct: u64| c && r.chance(pct);

    // ---- members and subscriptions ----
    let mut rows: Vec<Row> = Vec::new();
    let mut used_ids = BTreeSet::new();
    let id_base = r.range(100_000, 900_000_000) as u64;
    let mut m = 0usize;
    while truth.members.len() < cfg.members {
        let local = format!(
            "{}.{}{}",
            r.pick(&["ann", "bob", "zoe", "jose", "li", "sam", "olu", "priya"]),
            r.pick(&["smith", "garcia", "wang", "cohen", "okafor", "bell"]),
            m
        );
        let domain = *r.pick(&["example.com", "example.org", "mail.example.net"]);
        let plus_sibling = r.chance(3);
        let variants: Vec<String> = if plus_sibling {
            vec![
                format!("{local}@{domain}"),
                format!("{local}+news@{domain}"),
            ]
        } else {
            vec![format!("{local}@{domain}")]
        };
        m += 1;
        for email in variants {
            let mi = truth.members.len();
            let cid = id_base + (mi as u64) * (1 + r.below(3));
            let cid = if used_ids.insert(cid) {
                cid
            } else {
                uniq_id(r, &mut used_ids, 1_000_000_000, 2_000_000_000)
            };
            let first = r.pick(&FIRST).to_string();
            let last = r.pick(&LAST).to_string();
            let opt_in = r.chance(50);
            let created = AS_OF - r.range(86_400, 8 * 365 * 86_400);
            truth.members.push(TMember {
                email: email.clone(),
                first: first.clone(),
                last: last.clone(),
                opt_in,
                expect: Expect::Exact,
            });
            let mut base = vec![String::new(); 26];
            base[C_ID] = cid.to_string();
            base[C_EMAIL] = email.clone();
            base[C_FIRST] = first;
            base[C_LAST] = last;
            base[C_CITY] = r
                .pick(&["Springfield", "K\u{f8}benhavn", "S\u{e3}o Paulo", ""])
                .to_string();
            base[5] = r.pick(&["IL", "", "Bavaria"]).to_string();
            base[6] = r.pick(&["US", "DE", "BR", "JP"]).to_string();
            base[C_REFERRER] = r
                .pick(&["", "https://example.com/?a=1,b=2", "newsletter"])
                .to_string();
            base[C_CREATED] = created.to_string();
            base[C_OPTIN] = if opt_in { "true" } else { "false" }.to_string();
            // What does this member hold?
            let roll = r.below(100);
            let n_subs = if roll < 68 {
                1
            } else if roll < 78 {
                2
            } else {
                0
            };
            let extra_tvod = (78..90).contains(&roll) || (n_subs == 2 && sub_products.len() < 2);
            let mut prods: Vec<&Product> = sub_products.clone();
            r.shuffle(&mut prods);
            let n_real = n_subs.min(prods.len());
            for p in prods.iter().take(n_real) {
                let mut cells = base.clone();
                let sroll = r.below(100);
                let freq = if r.chance(70) {
                    ("monthly", "month")
                } else {
                    ("yearly", "year")
                };
                let future = AS_OF + r.range(3600, 365 * 86_400);
                let past = AS_OF - r.range(3600, 3 * 365 * 86_400);
                let (csv_status, status, csv_freq, interval, date, atype): (
                    &str,
                    &'static str,
                    &str,
                    &'static str,
                    Option<i64>,
                    &str,
                ) = if sroll < 50 {
                    (
                        "enabled",
                        "active",
                        freq.0,
                        freq.1,
                        Some(if r.chance(4) { past } else { future }),
                        "paid",
                    )
                } else if sroll < 58 {
                    (
                        "free_trial",
                        "trialing",
                        freq.0,
                        freq.1,
                        Some(AS_OF + r.range(60, 14 * 86_400)),
                        "paid",
                    )
                } else if sroll < 70 {
                    ("canceled", "canceled", freq.0, freq.1, Some(future), "paid")
                } else if sroll < 76 {
                    ("canceled", "canceled", freq.0, freq.1, Some(past), "paid")
                } else if sroll < 85 {
                    ("disabled", "expired", freq.0, freq.1, Some(past), "paid")
                } else if sroll < 88 {
                    ("paused", "paused", freq.0, freq.1, Some(future), "paid")
                } else if sroll < 94 {
                    (
                        "enabled",
                        "comped",
                        "custom",
                        "none",
                        if r.chance(50) { None } else { Some(future) },
                        "free",
                    )
                } else if sroll < 96 {
                    ("refunded", "refunded", freq.0, freq.1, Some(past), "paid")
                } else {
                    ("enabled", "comped", freq.0, freq.1, Some(future), "gift")
                };
                let platform = *r.pick(&[
                    "web", "web", "web", "web", "web", "web", "ios", "tvos", "android", "android",
                    "roku", "fire_tv",
                ]);
                let billing = match platform {
                    "web" => "stripe",
                    "ios" | "tvos" => "apple",
                    "android" => "google",
                    "roku" => "roku",
                    _ => "amazon",
                };
                let provider = if platform == "web" && stripe_col && r.chance(85) {
                    Some(format!("cus_{:014X}", r.next_u64() & 0xFF_FFFF_FFFF_FFFF))
                } else {
                    None
                };
                let coupon = if r.chance(15) {
                    Some(format!("WELCOME{}X", r.below(90) + 10))
                } else {
                    None
                };
                cells[C_PID] = p.id.to_string();
                cells[C_PNAME] = p.name.clone();
                cells[C_ACTION] = "subscription".into();
                cells[C_ATYPE] = atype.into();
                cells[C_STATUS] = csv_status.into();
                cells[C_FREQ] = csv_freq.into();
                cells[C_PLATFORM] = platform.into();
                cells[C_PROMO] = coupon.clone().unwrap_or_default();
                cells[C_EVENT] = (created + 60).to_string();
                cells[C_EXP] = date.map(|d| d.to_string()).unwrap_or_default();
                cells[C_CONVERTED] = "true".into();
                cells[C_STRIPE] = provider.clone().unwrap_or_default();
                truth.subs.push(TSub {
                    email: email.clone(),
                    product: p.id,
                    kind: "subscription",
                    status,
                    interval,
                    date,
                    billing,
                    provider,
                    coupon,
                    expect: Expect::Exact,
                });
                rows.push(Row {
                    cells,
                    member: mi,
                    sub: Some(truth.subs.len() - 1),
                    structural: 0,
                    exp_raw: String::new(),
                    email_dead: false,
                    must: false,
                    tail_damage: false,
                });
            }
            if extra_tvod && let Some(tp) = tvod {
                let mut cells = base.clone();
                let rental = r.chance(50);
                let date = if rental {
                    Some(AS_OF + r.range(-5 * 86_400, 5 * 86_400))
                } else {
                    None
                };
                let coupon = if r.chance(15) {
                    Some(format!("FILM{}Z", r.below(90) + 10))
                } else {
                    None
                };
                cells[C_PID] = tp.id.to_string();
                cells[C_PNAME] = tp.name.clone();
                cells[C_ACTION] = if rental { "rental" } else { "purchase" }.into();
                cells[C_ATYPE] = "paid".into();
                cells[C_STATUS] = "enabled".into();
                cells[C_PLATFORM] = "web".into();
                cells[C_COUPON] = coupon.clone().unwrap_or_default();
                cells[C_EVENT] = (created + 120).to_string();
                cells[C_EXP] = date.map(|d| d.to_string()).unwrap_or_default();
                truth.subs.push(TSub {
                    email: email.clone(),
                    product: tp.id,
                    kind: if rental { "rental" } else { "purchase" },
                    status: "active",
                    interval: "none",
                    date,
                    billing: "stripe",
                    provider: None,
                    coupon,
                    expect: Expect::Exact,
                });
                rows.push(Row {
                    cells,
                    member: mi,
                    sub: Some(truth.subs.len() - 1),
                    structural: 0,
                    exp_raw: String::new(),
                    email_dead: false,
                    must: false,
                    tail_damage: false,
                });
            } else if n_real == 0 {
                let mut cells = base.clone();
                cells[C_ACTION] = "follow".into();
                rows.push(Row {
                    cells,
                    member: mi,
                    sub: None,
                    structural: 0,
                    exp_raw: String::new(),
                    email_dead: false,
                    must: false,
                    tail_damage: false,
                });
            }
        }
    }
    r.shuffle(&mut rows);

    // ---- transactions (a second opinion on renewal dates) ----
    let has_tx = r.chance(35);
    let tx_naive = has_tx && c && r.chance(40);
    let tx_zone_given = tx_naive && r.chance(60);
    let mut tx_good: Vec<bool> = vec![false; truth.subs.len()];
    if has_tx {
        classes.push(if !tx_naive {
            "transactions_file_with_zone"
        } else if tx_zone_given {
            "transactions_file_no_zone_operator_gave_zone"
        } else {
            "transactions_file_no_zone_none_given"
        });
        let mut out = String::from(
            "id,product_id,site_id,site_title,user_id,user_email,amount,amount_currency,purchase_type,status,created_at,refunded_at,renews_at\n",
        );
        let mut txid = 5_000_000u64;
        let mut sub_cust: Vec<String> = vec![String::new(); truth.subs.len()];
        for w in &rows {
            if let Some(si) = w.sub {
                sub_cust[si] = w.cells[C_ID].clone();
            }
        }
        let ny = chrono_tz::America::New_York;
        let tz_opt = if tx_naive {
            if tx_zone_given { Some(ny) } else { None }
        } else {
            None
        };
        for (si, s) in truth.subs.iter().enumerate() {
            let Some(date) = s.date else { continue };
            if s.kind != "subscription" || s.interval == "none" || r.chance(10) {
                continue;
            }
            let cust = sub_cust.get(si).cloned().unwrap_or_default();
            let n = r.range(1, 3);
            let mut all_ok = true;
            for k in (0..n).rev() {
                let renews = date - k * 30 * 86_400;
                let cell = if tx_naive {
                    render_ts(r, renews, DateStyle::Naive, ny)
                } else {
                    fmt_utc(renews)
                };
                if dates::resolve(&cell, OrderDecision::NotNeeded, tz_opt)
                    != Resolved::Exact(renews)
                {
                    all_ok = false;
                }
                txid += 1;
                out.push_str(&format!(
                    "{txid},{},77,Site,{cust},{},9.99,USD,subscription,paid,{},,{cell}\n",
                    s.product,
                    s.email,
                    fmt_utc(renews - 30 * 86_400)
                ));
            }
            if r.chance(5) {
                // A refunded charge whose renews_at must be ignored.
                txid += 1;
                out.push_str(&format!(
                    "{txid},{},77,Site,{cust},{},9.99,USD,subscription,refunded,{},{},{}\n",
                    s.product,
                    s.email,
                    fmt_utc(date),
                    fmt_utc(date + 60),
                    fmt_utc(date + 30 * 86_400)
                ));
            }
            tx_good[si] = all_ok;
        }
        files.insert("transactions.csv".into(), out.into_bytes());
    }

    // ---- cell-level damage ----
    let n_rows = rows.len();
    let some_rows = |r: &mut Rng, n: usize| -> Vec<usize> {
        let k = (n as u64 * (5 + r.below(20)) / 100).max(1) as usize;
        (0..k).map(|_| r.below(n as u64) as usize).collect()
    };
    let mut id_pairs: Vec<(usize, usize, String)> = Vec::new();
    // Customer id collisions: two members exported with the same id.
    if pick_class(r, 8) && truth.members.len() >= 2 {
        classes.push("customer_id_shared_by_two_members");
        let a = r.below(n_rows as u64) as usize;
        let b = r.below(n_rows as u64) as usize;
        if rows[a].member != rows[b].member {
            let id = rows[a].cells[C_ID].clone();
            let (ma, mb) = (rows[a].member, rows[b].member);
            for w in rows.iter_mut().filter(|w| w.member == mb) {
                w.cells[C_ID] = id.clone();
            }
            let id = match crate::ids::canon_id(&id) {
                crate::ids::SourceId::Ok(x) => x,
                _ => id,
            };
            id_pairs.push((ma, mb, id));
        }
    }
    if pick_class(r, 25) {
        classes.push("email_case_and_whitespace");
        for i in some_rows(r, n_rows) {
            let e = rows[i].cells[C_EMAIL].clone();
            let mixed: String = e
                .chars()
                .map(|ch| {
                    if r.chance(40) {
                        ch.to_ascii_uppercase()
                    } else {
                        ch
                    }
                })
                .collect();
            rows[i].cells[C_EMAIL] = match r.below(4) {
                0 => format!("  {mixed} "),
                1 => format!("{mixed}\u{a0}"),
                2 => format!("\t{mixed}"),
                _ => mixed,
            };
        }
    }
    if pick_class(r, 20) {
        classes.push("customer_id_scientific_notation");
        for i in some_rows(r, n_rows) {
            let v: f64 = rows[i].cells[C_ID].parse().unwrap_or(1.0);
            let s = format!("{v:.5E}");
            rows[i].cells[C_ID] = s.replace('E', "E+");
        }
    }
    if pick_class(r, 12) {
        classes.push("product_id_scientific_notation");
        for i in some_rows(r, n_rows) {
            if rows[i].sub.is_some() {
                let v: f64 = rows[i].cells[C_PID].parse().unwrap_or(1.0);
                rows[i].cells[C_PID] = format!("{v:.2E}").replace('E', "E+");
                rows[i].cells.push("pid_sci".into());
            }
        }
    }
    if pick_class(r, 20) {
        classes.push("ids_with_leading_zeros");
        for i in some_rows(r, n_rows) {
            let id = rows[i].cells[C_ID].clone();
            if id.bytes().all(|b| b.is_ascii_digit()) {
                rows[i].cells[C_ID] = if r.chance(50) {
                    format!("000{id}")
                } else {
                    format!("{id}.0")
                };
            }
        }
    }
    if pick_class(r, 15) {
        classes.push("curly_quotes_around_cells");
        for i in some_rows(r, n_rows) {
            let col = *r.pick(&[C_FIRST, C_LAST, C_STATUS, C_EMAIL]);
            let v = rows[i].cells[col].clone();
            if !v.is_empty() {
                rows[i].cells[col] = format!("\u{201c}{v}\u{201d}");
            }
        }
    }
    if pick_class(r, 20) {
        classes.push("excel_uppercase_booleans_and_status");
        for w in rows.iter_mut() {
            w.cells[C_OPTIN] = w.cells[C_OPTIN].to_uppercase();
            if r.chance(30) {
                w.cells[C_STATUS] = match w.cells[C_STATUS].as_str() {
                    "canceled" => "Cancelled".to_string(),
                    other => other.to_uppercase(),
                };
            }
        }
    }
    if pick_class(r, 12) {
        classes.push("email_missing");
        for i in some_rows(r, n_rows) {
            rows[i].cells[C_EMAIL] = String::new();
            rows[i].email_dead = true;
        }
    }
    if pick_class(r, 12) {
        classes.push("email_invalid");
        for i in some_rows(r, n_rows) {
            let e = rows[i].cells[C_EMAIL].trim().to_string();
            rows[i].cells[C_EMAIL] = match r.below(3) {
                0 => e.replace('@', " at "),
                1 => e.replace('@', "@@"),
                _ => e.split('@').next().unwrap_or("x").to_string(),
            };
            rows[i].email_dead = true;
        }
    }
    if pick_class(r, 12) {
        classes.push("renewal_date_missing");
        for i in some_rows(r, n_rows) {
            if let Some(si) = rows[i].sub
                && matches!(truth.subs[si].status, "active" | "trialing" | "canceled")
                && truth.subs[si].kind == "subscription"
            {
                rows[i].cells[C_EXP] = String::new();
                rows[i].cells.push("date_blank".into());
            }
        }
    }
    if pick_class(r, 10) {
        classes.push("status_unknown_word");
        for i in some_rows(r, n_rows) {
            if rows[i].sub.is_some() {
                rows[i].cells[C_STATUS] = "grandfathered".into();
                rows[i].must = true;
            }
        }
    }
    // Duplicates.
    if pick_class(r, 20) {
        classes.push("duplicate_rows_identical");
        for i in some_rows(r, n_rows) {
            let d = rows[i].clone();
            let pos = r.below(rows.len() as u64 + 1) as usize;
            rows.insert(pos, d);
        }
    }
    if pick_class(r, 15) {
        classes.push("duplicate_member_other_id_and_spelling");
        for i in some_rows(r, n_rows.min(rows.len())) {
            let mut d = rows[i].clone();
            if d.email_dead {
                continue;
            }
            d.cells[C_ID] = uniq_id(r, &mut used_ids, 3_000_000_000, 4_000_000_000).to_string();
            d.cells[C_EMAIL] = format!(" {}", truth.members[d.member].email.to_uppercase());
            let pos = r.below(rows.len() as u64 + 1) as usize;
            rows.insert(pos, d);
        }
    }
    // Subscriptions whose rows disagree on the date: their truth is "must be
    // flagged" only while the rows stay readable, so they get no further
    // row damage.
    let mut conflict_subs: BTreeSet<usize> = BTreeSet::new();
    if !has_tx && pick_class(r, 12) {
        classes.push("duplicate_rows_conflicting_dates");
        for i in some_rows(r, n_rows.min(rows.len())) {
            let mut d = rows[i].clone();
            if let Some(si) = d.sub
                && let Some(date) = truth.subs[si].date
                && !d.email_dead
            {
                d.cells[C_EXP] = (date + 86_400 * 31).to_string();
                conflict_subs.insert(si);
                d.cells.retain(|x| x != "date_blank");
                let pos = r.below(rows.len() as u64 + 1) as usize;
                rows.insert(pos, d);
            }
        }
    }
    // DST: a renewal in the hour that happens twice.
    if style == DateStyle::Naive && naive_zone == chrono_tz::America::New_York && pick_class(r, 50)
    {
        classes.push("dates_in_repeated_clock_hour");
        let amb = chrono_tz::America::New_York
            .with_ymd_and_hms(2027, 11, 7, 1, 30, 0)
            .earliest()
            .map(|d| d.timestamp())
            .unwrap_or(AS_OF);
        let mut per_sub = vec![0u32; truth.subs.len()];
        for w in &rows {
            if let Some(si) = w.sub {
                per_sub[si] += 1;
            }
        }
        for i in some_rows(r, rows.len()) {
            if let Some(si) = rows[i].sub
                && truth.subs[si].date.is_some()
                && rows[i].cells.get(C_EXP).is_some_and(|x| !x.is_empty())
                && per_sub[si] == 1
                && !tx_good[si]
                && !files.contains_key("transactions.csv")
            {
                truth.subs[si].date = Some(amb);
                rows[i].cells[C_EXP] = amb.to_string();
            }
        }
    }
    // Structural damage on individual rows.
    for (pct, kind, name) in [
        (15u64, 1u8, "unquoted_delimiter_in_a_field"),
        (12, 2, "unquoted_line_break_in_a_field"),
        (12, 3, "stray_quote"),
    ] {
        if pick_class(r, pct) {
            classes.push(name);
            let n = rows.len();
            for i in some_rows(r, n).into_iter().take(1 + n / 20) {
                if rows[i].structural == 0
                    && !rows[i].sub.is_some_and(|si| conflict_subs.contains(&si))
                {
                    rows[i].structural = kind;
                }
            }
        }
    }

    // ---- columns ----
    // Each output column: (header text, source cell index or None for an extra column).
    let mut cols: Vec<(String, Option<usize>)> = HEADERS
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != C_STRIPE || stripe_col)
        .map(|(i, h)| (h.to_string(), Some(i)))
        .collect();
    let mut dropped: BTreeSet<usize> = BTreeSet::new();
    if !stripe_col {
        dropped.insert(C_STRIPE);
    }
    if pick_class(r, 30) {
        classes.push("columns_renamed");
        for (h, src) in cols.iter_mut() {
            let alt = match src {
                Some(C_ID) => *r.pick(&["Customer ID", "id", "user_id"]),
                Some(C_EMAIL) => *r.pick(&["Email", "E-mail", "Email Address"]),
                Some(C_EXP) => *r.pick(&[
                    "Expiration Date",
                    "next_charge_date",
                    "Renewal Date",
                    "expires_at",
                ]),
                Some(C_FIRST) => "First Name",
                Some(C_LAST) => "Last Name",
                Some(C_OPTIN) => "Marketing Opt-In",
                Some(C_FREQ) => "Subscription Frequency",
                Some(C_STATUS) => "Status",
                Some(C_STRIPE) => "Stripe ID",
                _ => continue,
            };
            if r.chance(60) {
                *h = alt.to_string();
            }
        }
    }
    if pick_class(r, 30) {
        classes.push("columns_reordered");
        r.shuffle(&mut cols);
    }
    if pick_class(r, 25) {
        classes.push("columns_extra_unknown");
        let pos = r.below(cols.len() as u64 + 1) as usize;
        cols.insert(pos, ("internal_note".into(), None));
    }
    for (pct, col, name) in [
        (8u64, C_ID, "column_customer_id_missing"),
        (6, C_EXP, "column_expiration_date_missing"),
        (5, C_STATUS, "column_status_missing"),
        (6, C_PID, "column_product_id_missing"),
        (5, C_FREQ, "column_frequency_missing"),
        (8, C_PLATFORM, "column_platform_missing"),
        (8, C_OPTIN, "column_marketing_opt_in_missing"),
        (15, C_CITY, "column_unimportant_missing"),
        (5, C_PNAME, "column_product_name_missing"),
    ] {
        if pick_class(r, pct) {
            classes.push(name);
            cols.retain(|(_, s)| *s != Some(col));
            dropped.insert(col);
        }
    }
    if pick_class(r, 10) && !dropped.contains(&C_EXP) {
        classes.push("column_duplicated_identical");
        let pos = r.below(cols.len() as u64 + 1) as usize;
        cols.insert(pos, ("expiration_date".into(), Some(C_EXP)));
    } else if pick_class(r, 6) && !dropped.contains(&C_STATUS) {
        classes.push("column_duplicated_disagreeing");
        cols.push(("status".into(), Some(100)));
    }

    // ---- dialect ----
    let mut d = Dialect {
        delim: ',',
        quote_all: false,
        eol: 0,
        bom: false,
        encoding: 0,
        sep_hint: false,
        final_newline: true,
        truncate: false,
        trailing: false,
        blank_lines: false,
        repeat_header: false,
    };
    if c {
        d.delim = *r.pick(&[',', ',', ',', ';', ';', '\t', '|']);
        d.quote_all = r.chance(20);
        d.eol = *r.pick(&[0u8, 0, 1, 1, 2, 3]);
        d.encoding = *r.pick(&[0u8, 0, 0, 1, 1, 2]);
        d.bom = d.encoding == 0 && r.chance(30);
        d.sep_hint = d.delim != ',' && r.chance(25);
        // Padding is a habit of a file; it needs a few rows to show.
        d.trailing = r.chance(12) && rows.len() >= 8;
        d.blank_lines = r.chance(15);
        d.repeat_header = r.chance(10);
        match r.below(12) {
            0 => d.truncate = true,
            1 => d.final_newline = false,
            _ => {}
        }
        if d.encoding == 2 {
            d.delim = '\t';
        }
        classes.push(match d.delim {
            ',' => "delimiter_comma",
            ';' => "delimiter_semicolon",
            '\t' => "delimiter_tab",
            _ => "delimiter_pipe",
        });
        classes.push(match d.eol {
            0 => "newlines_lf",
            1 => "newlines_crlf",
            2 => "newlines_mixed",
            _ => "newlines_cr_only",
        });
        classes.push(match d.encoding {
            0 => {
                if d.bom {
                    "encoding_utf8_bom"
                } else {
                    "encoding_utf8"
                }
            }
            1 => "encoding_windows_1252_rows",
            _ => "encoding_utf16",
        });
        for (on, name) in [
            (d.quote_all, "every_field_quoted"),
            (d.sep_hint, "excel_sep_hint_line"),
            (d.trailing, "trailing_empty_delimiters"),
            (d.blank_lines, "blank_lines"),
            (d.repeat_header, "header_repeated"),
            (d.truncate, "last_line_truncated"),
            (!d.final_newline, "no_final_newline"),
        ] {
            if on {
                classes.push(name);
            }
        }
    }

    // ---- render date cells ----
    for w in rows.iter_mut() {
        w.exp_raw = if dropped.contains(&C_EXP) {
            String::new()
        } else {
            w.cells[C_EXP].clone()
        };
        for col in [C_EVENT, C_CREATED, C_EXP] {
            if let Ok(t) = w.cells[col].parse::<i64>() {
                w.cells[col] = render_ts(r, t, style, naive_zone);
            }
        }
    }
    // ---- render rows ----
    let delim_s = d.delim.to_string();
    let present = |col: usize| cols.iter().any(|(_, s)| *s == Some(col));
    let mut lines: Vec<String> = Vec::new();
    let header: String = {
        let mut s = String::new();
        for (i, (h, _)) in cols.iter().enumerate() {
            if i > 0 {
                s.push(d.delim);
            }
            write_field(&mut s, h, d.delim, d.quote_all);
        }
        s
    };
    // A field that will be written without its quotes really does contain
    // the delimiter or line break: that is the member's true value, in every
    // row of that member.
    let target_of = |structural: u8| match structural {
        1 => [C_LAST, C_FIRST, C_CITY]
            .into_iter()
            .find(|col| present(*col)),
        2 => [C_CITY, C_REFERRER, C_FIRST]
            .into_iter()
            .find(|col| present(*col)),
        3 => [C_FIRST, C_LAST].into_iter().find(|col| present(*col)),
        _ => None,
    };
    let mut renames: BTreeMap<(usize, usize), String> = BTreeMap::new();
    for w in rows.iter() {
        if matches!(w.structural, 1 | 2)
            && let Some(t) = target_of(w.structural)
        {
            let base = &w.cells[t];
            let new = if w.structural == 1 {
                format!("{base}{delim_s} Esq")
            } else {
                format!("{}\nAnnex", base.replace(['"', d.delim, '\n'], ""))
            };
            renames.entry((w.member, t)).or_insert(new);
        }
    }
    for w in rows.iter_mut() {
        for col in [C_LAST, C_FIRST, C_CITY, C_REFERRER] {
            if let Some(new) = renames.get(&(w.member, col)) {
                w.cells[col] = new.clone();
            }
        }
    }
    for ((mi, col), new) in &renames {
        let cleaned = dates::clean_cell(new).to_string();
        match *col {
            C_FIRST => truth.members[*mi].first = cleaned,
            C_LAST => truth.members[*mi].last = cleaned,
            _ => {}
        }
    }
    let mut line_row: Vec<Option<usize>> = Vec::new();
    lines.push(header.clone());
    line_row.push(None);
    let n = rows.len();
    for (ri, w) in rows.iter_mut().enumerate() {
        let target = if w.structural == 4 {
            None
        } else {
            target_of(w.structural)
        };
        if target.is_none() && w.structural != 4 {
            w.structural = 0;
        }
        let mut s = String::new();
        for (i, (_, src)) in cols.iter().enumerate() {
            if i > 0 {
                s.push(d.delim);
            }
            let cell: String = match src {
                Some(100) => {
                    // The disagreeing copy of the status column.
                    if w.sub.is_some_and(|si| !conflict_subs.contains(&si))
                        && ri % 7 == 3
                        && w.structural == 0
                    {
                        w.structural = 4;
                    }
                    if w.structural == 4 {
                        if w.cells[C_STATUS].eq_ignore_ascii_case("disabled") {
                            "enabled".to_string()
                        } else {
                            "disabled".to_string()
                        }
                    } else {
                        w.cells[C_STATUS].clone()
                    }
                }
                Some(k) => w.cells[*k].clone(),
                None => "n/a".to_string(),
            };
            if *src == target && target.is_some() {
                match w.structural {
                    1 | 2 => s.push_str(&cell),
                    _ => s.push_str(&format!("\"{}", cell.replace(['"', d.delim, '\n'], ""))),
                }
                // Only the first copy of a duplicated column is damaged.
            } else {
                write_field(&mut s, &cell, d.delim, d.quote_all);
            }
        }
        // A spreadsheet pads every row to the same width, damaged or not.
        if d.trailing && (ri % 3 != 0 || w.structural != 0) {
            s.push(d.delim);
            s.push(d.delim);
        }
        lines.push(s);
        line_row.push(Some(ri));
        if d.blank_lines && ri % 11 == 5 {
            lines.push(String::new());
            line_row.push(None);
        }
        if d.repeat_header && ri == n / 2 && n > 2 {
            lines.push(header.clone());
            line_row.push(None);
        }
    }
    // Tail damage.
    let last_row = line_row.iter().rev().find_map(|x| *x);
    let last_is_row = line_row.last().is_some_and(|x| x.is_some());
    if d.sep_hint {
        lines.insert(0, format!("sep={}", d.delim));
    }
    let n_lines = lines.len();
    if d.truncate
        && last_is_row
        && let Some(lr) = last_row
    {
        let len = lines[n_lines - 1].chars().count().max(2) as u64;
        let cut = 1 + r.below(len - 1) as usize;
        for _ in 0..cut {
            lines[n_lines - 1].pop();
        }
        rows[lr].tail_damage = true;
    } else if !d.final_newline
        && last_is_row
        && let Some(lr) = last_row
    {
        rows[lr].tail_damage = true;
    }
    let final_terminator = d.final_newline && !(d.truncate && last_is_row);
    // Encoding, one logical line at a time, then the row terminator.
    let mut bytes: Vec<u8> = match d.encoding {
        2 => vec![0xFF, 0xFE],
        0 if d.bom => vec![0xEF, 0xBB, 0xBF],
        _ => Vec::new(),
    };
    for (i, l) in lines.iter().enumerate() {
        let term = if i + 1 < n_lines || final_terminator {
            match d.eol {
                0 => "\n",
                1 => "\r\n",
                2 => {
                    if i % 3 == 0 {
                        "\r\n"
                    } else {
                        "\n"
                    }
                }
                _ => "\r",
            }
        } else {
            ""
        };
        match d.encoding {
            2 => {
                for u in l.encode_utf16().chain(term.encode_utf16()) {
                    bytes.extend_from_slice(&u.to_le_bytes());
                }
            }
            1 => {
                // Windows-1252 when every field survives the round trip
                // unambiguously, otherwise the line stays UTF-8.
                let ok = encode_cp1252(l).filter(|enc| {
                    l.is_ascii()
                        || enc
                            .split(|x| *x == d.delim as u8 || *x == b'\n')
                            .all(|f| f.is_ascii() || std::str::from_utf8(f).is_err())
                });
                match ok {
                    Some(enc) => bytes.extend_from_slice(&enc),
                    None => bytes.extend_from_slice(l.as_bytes()),
                }
                bytes.extend_from_slice(term.as_bytes());
            }
            _ => {
                bytes.extend_from_slice(l.as_bytes());
                bytes.extend_from_slice(term.as_bytes());
            }
        }
    }
    files.insert("customers.csv".into(), bytes);

    // ---- manifest / options ----
    let mut options = Options {
        tenant: "check-tenant".into(),
        ..Default::default()
    };
    let cust_tz = if zone_given { Some(naive_zone) } else { None };
    let tx_tz = if tx_zone_given {
        Some(chrono_tz::America::New_York)
    } else {
        None
    };
    if r.chance(50) {
        let mut man = serde_json::Map::new();
        if let Some(z) = cust_tz {
            man.insert("customers_naive_tz".into(), json!(z.name()));
        }
        if let Some(z) = tx_tz {
            man.insert("transactions_naive_tz".into(), json!(z.name()));
        }
        files.insert(
            "manifest.json".into(),
            serde_json::to_vec(&Value::Object(man)).unwrap_or_default(),
        );
    } else {
        options.customers_naive_tz = cust_tz;
        options.transactions_naive_tz = tx_tz;
    }

    // ---- derive expectations ----
    // Day/month order as the file as a whole settles it.
    // The mover takes its evidence from every row it accepts. Rows with a
    // stray quote or disagreeing column copies are always read; rows split
    // by an unquoted delimiter or line break are read when they can be put
    // back together. So there are two possible decisions: without and with
    // the rows of the second kind.
    let mut ev = OrderEvidence::default();
    let mut ev_all = OrderEvidence::default();
    for w in rows.iter().filter(|w| !w.tail_damage) {
        for col in [C_EVENT, C_CREATED, C_EXP] {
            if !dropped.contains(&col)
                && let Ok(p) = dates::parse_ts(&w.cells[col])
            {
                if !matches!(w.structural, 1 | 2) {
                    ev.add(&p);
                }
                ev_all.add(&p);
            }
        }
    }
    let products_by_name_ok = has_products_json && !dropped.contains(&C_PNAME);
    let is_clean = |w: &Row| !w.email_dead && w.structural == 0 && !w.tail_damage;
    let mut sub_rows: Vec<Vec<usize>> = vec![Vec::new(); truth.subs.len()];
    let mut member_clean: Vec<u32> = vec![0; truth.members.len()];
    let mut sub_damaged: Vec<bool> = vec![false; truth.subs.len()];
    let mut sub_alive: Vec<bool> = vec![false; truth.subs.len()];
    let mut member_alive: Vec<bool> = vec![false; truth.members.len()];
    for (i, w) in rows.iter().enumerate() {
        if !w.email_dead {
            member_alive[w.member] = true;
            if let Some(si) = w.sub {
                sub_alive[si] = true;
            }
        }
        if !is_clean(w)
            && !w.email_dead
            && let Some(si) = w.sub
        {
            sub_damaged[si] = true;
        }
        if is_clean(w) {
            member_clean[w.member] += 1;
            if let Some(si) = w.sub {
                sub_rows[si].push(i);
            }
        }
    }
    for (si, s) in truth.subs.iter_mut().enumerate() {
        let clean: Vec<&Row> = sub_rows[si].iter().map(|i| &rows[*i]).collect();
        if dropped.contains(&C_PLATFORM) {
            s.billing = "unknown";
        }
        if dropped.contains(&C_STRIPE) {
            s.provider = None;
        }
        if clean.is_empty() {
            // No row with a usable email: it cannot be moved, only reported.
            // A damaged row with an email: sometimes repairable.
            s.expect = if sub_alive[si] {
                Expect::Either
            } else {
                Expect::MustFlag
            };
            continue;
        }
        let mut date_uncertain = false;
        let mut must =
            clean.iter().any(|w| w.must) || clean.iter().any(|w| w.exp_raw != clean[0].exp_raw);
        if dropped.contains(&C_STATUS) {
            must = true;
        }
        if dropped.contains(&C_FREQ) {
            // Without a frequency a subscription row cannot be told from a
            // purchase with certainty; purchases and rentals still say so.
            if s.kind == "subscription" {
                must = true;
            }
        }
        let pid_bad = dropped.contains(&C_PID)
            || clean.iter().any(|w| w.cells.iter().any(|x| x == "pid_sci"));
        if pid_bad && !products_by_name_ok {
            must = true;
        }
        if dropped.contains(&C_PLATFORM) {
            s.billing = "unknown";
        }
        if dropped.contains(&C_STRIPE) {
            s.provider = None;
        }
        if s.kind != "purchase" {
            let w = clean[0];
            let cell = if dropped.contains(&C_EXP) {
                ""
            } else {
                w.cells[C_EXP].as_str()
            };
            let usable_under = |o: &OrderEvidence| {
                if dropped.contains(&C_EXP) {
                    false
                } else if cell.is_empty() {
                    s.date.is_none()
                } else {
                    matches!(dates::resolve_in(cell, o, cust_tz), Resolved::Exact(_))
                }
            };
            let (u1, u2) = (usable_under(&ev), usable_under(&ev_all));
            if !(u1 && u2) {
                if s.kind == "subscription" && tx_good[si] && !must {
                    // recoverable from the transactions file
                } else if u1 != u2 {
                    date_uncertain = true;
                } else {
                    must = true;
                }
            }
        }
        // When every readable row agrees, that is what the export says.
        if clean.iter().all(|w| w.exp_raw == clean[0].exp_raw)
            && let Ok(t) = clean[0].exp_raw.parse::<i64>()
        {
            s.date = Some(t);
        }
        s.expect = if must {
            Expect::MustFlag
        } else if sub_damaged[si] || date_uncertain {
            // A second, unreadable row for the same member and product; or
            // a date whose reading depends on whether a damaged row elsewhere
            // in the file could be repaired.
            Expect::Either
        } else {
            Expect::Exact
        };
    }
    // A customer id shared by two members is only visible when a readable
    // row of each still carries it.
    for (ma, mb, id) in &id_pairs {
        let carries = |mi: usize, only_clean: bool| {
            !dropped.contains(&C_ID)
                && rows.iter().any(|w| {
                    w.member == mi
                        && !w.email_dead
                        && (!only_clean || is_clean(w))
                        && crate::ids::canon_id(&w.cells[C_ID])
                            == crate::ids::SourceId::Ok(id.clone())
                })
        };
        let expect = if carries(*ma, true) && carries(*mb, true) {
            Expect::MustFlag
        } else if carries(*ma, false) && carries(*mb, false) {
            // One of the rows that shows the clash is damaged: it may or may
            // not be readable enough to show it.
            Expect::Either
        } else {
            Expect::Exact
        };
        for mi in [*ma, *mb] {
            truth.members[mi].expect = expect;
        }
    }
    for (mi, m) in truth.members.iter_mut().enumerate() {
        if member_clean[mi] == 0 {
            m.expect = if member_alive[mi] {
                Expect::Either
            } else {
                Expect::MustFlag
            };
        }
        if dropped.contains(&C_OPTIN) {
            m.opt_in = false;
        }
    }
    Generated {
        bundle: MemBundle(files),
        truth,
        classes,
        options,
    }
}
