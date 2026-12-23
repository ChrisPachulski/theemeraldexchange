//! Products, videos and collections from JSON dumps of the API lists.

use crate::dates::{self, OrderDecision};
use crate::ids::{SourceId, canon_id, stable_id};
use crate::model::*;
use crate::money::{self, MoneyProblem};
use crate::report::{Code, Entity, MoveReport, Tally};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// What a JSON file holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageKind {
    /// A page of videos.
    Videos,
    /// A page of products.
    Products,
    /// A page of collections.
    Collections,
    /// A page of one collection's items.
    Items(Option<String>),
    /// A page of customers (not used: the customers CSV is the source).
    Customers,
    /// Not recognised.
    Unknown,
}

impl PageKind {
    /// Name used in the report.
    pub fn name(&self) -> &'static str {
        match self {
            PageKind::Videos => "videos",
            PageKind::Products => "products",
            PageKind::Collections => "collections",
            PageKind::Items(_) => "collection_items",
            PageKind::Customers => "customers_json",
            PageKind::Unknown => "ignored",
        }
    }
}

fn href<'a>(v: &'a Value, rel: &str) -> Option<&'a str> {
    v.get("_links")?.get(rel)?.get("href")?.as_str()
}

fn digits_after<'a>(s: &'a str, marker: &str) -> Option<&'a str> {
    let pos = s.find(marker)? + marker.len();
    let rest = &s[pos..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 { None } else { Some(&rest[..end]) }
}

fn page_no(link: &str) -> Option<u64> {
    let q = link.split_once('?')?.1;
    for kv in q.split('&') {
        if let Some(v) = kv.strip_prefix("page=") {
            return v.parse().ok();
        }
    }
    None
}

/// Decide what a JSON document is and pull out its list.
pub fn classify(name: &str, root: &Value) -> (PageKind, Vec<Value>) {
    let lname = name.to_ascii_lowercase();
    let base = lname.rsplit('/').next().unwrap_or(&lname);
    // collection_123_items_page_2.json, items-123.json, collection_items_123.json:
    // the first number in the name that is not a page number.
    let coll_from_name = || {
        let tokens: Vec<&str> = base
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        tokens
            .iter()
            .enumerate()
            .find(|(i, t)| {
                t.bytes().all(|b| b.is_ascii_digit())
                    && !(*i > 0 && matches!(tokens[i - 1], "page" | "p" | "part"))
            })
            .map(|(_, t)| t.to_string())
    };
    let coll_from_link = |v: &Value| {
        href(v, "self")
            .and_then(|h| digits_after(h, "/collections/"))
            .map(str::to_string)
    };
    let by_name = |list: Vec<Value>| {
        let kind = if base.contains("item") {
            PageKind::Items(coll_from_name())
        } else if base.contains("video") {
            PageKind::Videos
        } else if base.contains("product") {
            PageKind::Products
        } else if base.contains("collection") {
            PageKind::Collections
        } else if base.contains("customer") {
            PageKind::Customers
        } else {
            PageKind::Unknown
        };
        (kind, list)
    };
    match root {
        Value::Array(a) => by_name(a.clone()),
        Value::Object(o) => {
            let emb = o.get("_embedded").and_then(Value::as_object).unwrap_or(o);
            for (key, kind) in [
                ("videos", PageKind::Videos),
                ("products", PageKind::Products),
                ("collections", PageKind::Collections),
                ("customers", PageKind::Customers),
            ] {
                if let Some(Value::Array(a)) = emb.get(key) {
                    return (kind, a.clone());
                }
            }
            if let Some(Value::Array(a)) = emb.get("items") {
                let id = coll_from_link(root).or_else(coll_from_name);
                return (PageKind::Items(id), a.clone());
            }
            if let Some(Value::Array(a)) = o.get("data") {
                return by_name(a.clone());
            }
            (PageKind::Unknown, Vec::new())
        }
        _ => (PageKind::Unknown, Vec::new()),
    }
}

#[derive(Default)]
struct Paging {
    seen: BTreeMap<u64, u32>,
    last: Option<u64>,
    next_from: BTreeSet<u64>,
    total: Option<u64>,
    any_numbered: bool,
}

impl Paging {
    fn note(&mut self, root: &Value) {
        let me = href(root, "self").map(|h| page_no(h).unwrap_or(1));
        if let Some(p) = me {
            self.any_numbered = true;
            *self.seen.entry(p).or_insert(0) += 1;
            if href(root, "next").is_some() {
                self.next_from.insert(p);
            }
        }
        if let Some(l) = href(root, "last").and_then(page_no) {
            self.last = Some(self.last.map_or(l, |x| x.max(l)));
        }
        if let Some(t) = root.get("total").and_then(Value::as_u64) {
            self.total = Some(self.total.map_or(t, |x| x.max(t)));
        }
    }

    /// Report gaps. Returns true when something is known to be missing.
    fn check(&self, what: &str, distinct: u64, rep: &mut MoveReport) -> bool {
        let mut missing = false;
        let mut gaps: BTreeSet<u64> = BTreeSet::new();
        if self.any_numbered {
            let top = self
                .last
                .unwrap_or(0)
                .max(self.seen.keys().next_back().copied().unwrap_or(0));
            // Cap the scan: a damaged "last" link must not make this loop huge.
            for p in 1..=top.min(1_000_000) {
                if !self.seen.contains_key(&p) {
                    gaps.insert(p);
                }
            }
            for p in &self.next_from {
                if !self.seen.contains_key(&p.saturating_add(1)) {
                    gaps.insert(p.saturating_add(1));
                }
            }
        }
        for p in &gaps {
            missing = true;
            rep.add(
                Entity::File,
                Code::JsonPageMissing,
                None,
                None,
                None,
                Some(what),
                format!("{what} page {p} is not in the bundle"),
            );
        }
        for (p, n) in &self.seen {
            if *n > 1 {
                rep.add(
                    Entity::File,
                    Code::JsonPageDuplicate,
                    None,
                    None,
                    None,
                    Some(what),
                    format!("{what} page {p} appears {n} times"),
                );
            }
        }
        if let Some(t) = self.total
            && distinct < t
        {
            missing = true;
            rep.add(
                Entity::File,
                Code::JsonTotalMismatch,
                None,
                None,
                None,
                Some(what),
                format!("{what}: list says total {t}, export holds {distinct}"),
            );
        }
        missing
    }
}

fn json_id(v: &Value) -> SourceId {
    match v {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                SourceId::Ok(u.to_string())
            } else if let Some(f) = n.as_f64() {
                if f >= 0.0 && f.fract() == 0.0 && f < 9.0e15 {
                    SourceId::Ok(format!("{}", f as u64))
                } else {
                    SourceId::Invalid
                }
            } else {
                SourceId::Invalid
            }
        }
        Value::String(s) => canon_id(s),
        Value::Null => SourceId::Empty,
        _ => SourceId::Invalid,
    }
}

fn text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn int(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

struct Slot<T> {
    item: T,
    raw: Value,
    updated: Option<i64>,
}

/// Accumulates catalogue pages.
#[derive(Default)]
pub struct Catalog {
    tenant: String,
    videos: BTreeMap<String, Slot<PlanVideo>>,
    products: BTreeMap<String, Slot<PlanProduct>>,
    plans: BTreeMap<(String, String), PlanPlan>,
    collections: BTreeMap<String, Slot<PlanCollection>>,
    /// collection id -> (file name, page number, items)
    items: BTreeMap<String, Vec<(u64, String, Vec<Value>)>>,
    inline_items: BTreeMap<String, Vec<Value>>,
    items_count: BTreeMap<String, u64>,
    paging: HashMap<String, Paging>,
    /// Tallies.
    pub t_videos: Tally,
    /// Tallies.
    pub t_products: Tally,
    /// Tallies.
    pub t_collections: Tally,
    /// Whether any products page was read.
    pub has_products: bool,
    name_index: HashMap<String, Vec<String>>,
}

fn quality_rank(q: &str) -> u32 {
    let l = q.to_ascii_lowercase();
    match l.as_str() {
        "source" | "original" => 10_000,
        "4k" | "uhd" => 2160,
        "adaptive" | "auto" => 1,
        _ => l.trim_end_matches('p').parse().unwrap_or(0),
    }
}

impl Catalog {
    /// New, for a tenant.
    pub fn new(tenant: &str) -> Self {
        Catalog {
            tenant: tenant.to_string(),
            ..Default::default()
        }
    }

    /// Feed one page.
    pub fn add_page(
        &mut self,
        file: &str,
        root: &Value,
        kind: &PageKind,
        list: Vec<Value>,
        rep: &mut MoveReport,
    ) {
        match kind {
            PageKind::Videos => {
                self.paging.entry("videos".into()).or_default().note(root);
                for (i, v) in list.into_iter().enumerate() {
                    self.add_video(file, i as u64 + 1, v, rep);
                }
            }
            PageKind::Products => {
                self.has_products = true;
                self.paging.entry("products".into()).or_default().note(root);
                for (i, v) in list.into_iter().enumerate() {
                    self.add_product(file, i as u64 + 1, v, rep);
                }
            }
            PageKind::Collections => {
                self.paging
                    .entry("collections".into())
                    .or_default()
                    .note(root);
                for (i, v) in list.into_iter().enumerate() {
                    self.add_collection(file, i as u64 + 1, v, rep);
                }
            }
            PageKind::Items(Some(cid)) => {
                let cid = match canon_id(cid) {
                    SourceId::Ok(c) => c,
                    _ => cid.clone(),
                };
                self.paging
                    .entry(format!("collection {cid} items"))
                    .or_default()
                    .note(root);
                let page = href(root, "self").and_then(page_no).unwrap_or(1);
                self.items
                    .entry(cid)
                    .or_default()
                    .push((page, file.to_string(), list));
            }
            PageKind::Items(None) => {
                rep.add(
                    Entity::File,
                    Code::FileUnreadable,
                    None,
                    Some(file),
                    None,
                    None,
                    "collection items page does not say which collection it belongs to",
                );
            }
            PageKind::Customers | PageKind::Unknown => {}
        }
    }

    fn add_video(&mut self, file: &str, idx: u64, v: Value, rep: &mut MoveReport) {
        self.t_videos.input += 1;
        if !v.is_object() {
            self.t_videos.not_moved += 1;
            rep.add(
                Entity::Video,
                Code::JsonNullEntry,
                None,
                Some(file),
                Some(idx),
                None,
                "",
            );
            return;
        }
        let id = match json_id(v.get("id").unwrap_or(&Value::Null)) {
            SourceId::Ok(id) => id,
            _ => {
                self.t_videos.not_moved += 1;
                let t = text(v.get("title")).unwrap_or_default();
                rep.add(
                    Entity::Video,
                    Code::VideoNoId,
                    None,
                    Some(file),
                    Some(idx),
                    None,
                    t,
                );
                return;
            }
        };
        let updated = text(v.get("updated_at")).and_then(|s| dates::parse_utc(&s));
        if let Some(prev) = self.videos.get(&id) {
            self.t_videos.merged += 1;
            if prev.raw == v {
                rep.add(
                    Entity::Video,
                    Code::VideoDuplicate,
                    None,
                    Some(file),
                    Some(idx),
                    Some(&id),
                    "",
                );
                return;
            }
            rep.add(
                Entity::Video,
                Code::VideoConflict,
                None,
                Some(file),
                Some(idx),
                Some(&id),
                "",
            );
            let newer = matches!((prev.updated, updated), (Some(a), Some(b)) if b > a);
            if !newer {
                if let Some(p) = self.videos.get_mut(&id)
                    && !p.item.needs_human.iter().any(|x| x == "video_conflict")
                {
                    p.item.needs_human.push("video_conflict".into());
                }
                return;
            }
        }
        let was_dup = self.videos.contains_key(&id);
        let mut pv = self.build_video(&id, &v, file, idx, rep);
        if was_dup {
            pv.needs_human.push("video_conflict".into());
        }
        self.videos.insert(
            id,
            Slot {
                item: pv,
                raw: v,
                updated,
            },
        );
    }

    fn build_video(
        &self,
        id: &str,
        v: &Value,
        file: &str,
        idx: u64,
        rep: &mut MoveReport,
    ) -> PlanVideo {
        let mut pv = PlanVideo {
            id: stable_id("vid", &self.tenant, "video", id),
            source_id: id.to_string(),
            title: text(v.get("title")).or_else(|| text(v.get("name"))),
            description: text(v.get("description")),
            ..Default::default()
        };
        if pv.title.is_none() {
            pv.needs_human.push("video_no_title".into());
            rep.add(
                Entity::Video,
                Code::VideoNoTitle,
                None,
                Some(file),
                Some(idx),
                Some(id),
                "",
            );
        }
        // Duration.
        let dur = v.get("duration");
        let secs = match dur {
            Some(Value::Object(o)) => int(o.get("seconds")).or_else(|| {
                text(o.get("formatted")).and_then(|f| {
                    let parts: Vec<&str> = f.split(':').collect();
                    if parts.is_empty() || parts.len() > 3 {
                        return None;
                    }
                    let mut total = 0i64;
                    for p in &parts {
                        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                            return None;
                        }
                        total = total.checked_mul(60)?.checked_add(p.parse::<i64>().ok()?)?;
                    }
                    Some(total)
                })
            }),
            other => int(other),
        };
        match secs {
            Some(s) if s >= 0 => pv.duration_seconds = Some(s as u64),
            _ => {
                pv.needs_human.push("video_no_duration".into());
                rep.add(
                    Entity::Video,
                    Code::VideoNoDuration,
                    None,
                    Some(file),
                    Some(idx),
                    Some(id),
                    "",
                );
            }
        }
        // Thumbnail.
        pv.thumbnail_url = match v.get("thumbnail") {
            Some(Value::Object(o)) => ["source", "large", "medium", "small"]
                .iter()
                .find_map(|k| text(o.get(*k))),
            other => text(other),
        };
        // Files.
        pv.files_api_url = href(v, "files").map(str::to_string);
        let mut best: Option<(u32, u32, SourceFile)> = None;
        if let Some(Value::Array(files)) = v.get("_embedded").and_then(|e| e.get("files")) {
            for f in files {
                let url = href(f, "source")
                    .or_else(|| href(f, "self"))
                    .map(str::to_string)
                    .or_else(|| text(f.get("url")))
                    .or_else(|| text(f.get("href")));
                let Some(url) = url else { continue };
                let format = text(f.get("format"));
                let quality = text(f.get("quality"));
                let fmt_rank = match format.as_deref().map(str::to_ascii_lowercase).as_deref() {
                    Some("mp4") | Some("mov") => 2,
                    Some("m3u8") | Some("mpd") => 0,
                    _ => 1,
                };
                let q = quality.as_deref().map(quality_rank).unwrap_or(0);
                let sf = SourceFile {
                    url,
                    quality,
                    format,
                    size_bytes: f
                        .get("size")
                        .and_then(|s| s.get("bytes"))
                        .and_then(Value::as_u64),
                };
                let better = match &best {
                    None => true,
                    Some((bf, bq, b)) => (fmt_rank, q, &b.url) > (*bf, *bq, &sf.url),
                };
                if better {
                    best = Some((fmt_rank, q, sf));
                }
            }
        }
        pv.source_file = best.map(|b| b.2).or_else(|| {
            // Some dumps put the file address on the video itself.
            ["source_url", "download_url", "file_url"]
                .iter()
                .find_map(|k| text(v.get(*k)))
                .map(|url| SourceFile {
                    url,
                    ..Default::default()
                })
        });
        if pv.source_file.is_none() && pv.files_api_url.is_none() {
            pv.needs_human.push("video_no_source".into());
            rep.add(
                Entity::Video,
                Code::VideoNoSource,
                None,
                Some(file),
                Some(idx),
                Some(id),
                "",
            );
        }
        // Metadata.
        if let Some(m) = v.get("metadata") {
            pv.series_name = text(m.get("series_name"));
            pv.season_number = int(m.get("season_number"));
            pv.episode_number = int(m.get("episode_number"));
        }
        if let Some(Value::Array(tags)) = v.get("tags") {
            pv.tags = tags.iter().filter_map(|t| text(Some(t))).collect();
        }
        // Free or paid.
        let plans: Vec<String> = match v.get("plans") {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|p| p.as_str().map(str::to_ascii_lowercase))
                .collect(),
            _ => Vec::new(),
        };
        let (access, basis) = match v.get("is_free") {
            Some(Value::Bool(b)) => (if *b { "free" } else { "paid" }, "export"),
            _ if !plans.is_empty() => (
                if plans.iter().any(|p| p == "public" || p == "free") {
                    "free"
                } else {
                    "paid"
                },
                "export",
            ),
            _ => {
                rep.add(
                    Entity::Video,
                    Code::VideoAccessDefaulted,
                    None,
                    Some(file),
                    Some(idx),
                    Some(id),
                    "",
                );
                ("paid", "defaulted")
            }
        };
        pv.access = access.into();
        pv.access_basis = basis.into();
        // Publish state.
        let status = text(v.get("status")).map(|s| s.to_ascii_lowercase());
        let mut state = match status.as_deref() {
            Some("uploaded" | "ready" | "available" | "published" | "live" | "complete") => {
                "published"
            }
            Some("processing" | "pending" | "uploading" | "queued" | "transcoding") => "processing",
            _ => "unpublished",
        };
        if plans.iter().any(|p| p == "unavailable") {
            state = "unpublished";
        }
        if let Some(s) = text(v.get("scheduled_at")) {
            match dates::resolve(&s, OrderDecision::NotNeeded, None).exact() {
                Some(t) => {
                    state = "scheduled";
                    pv.scheduled_at = Some(dates::fmt_utc(t));
                }
                None => {
                    state = "unpublished";
                    pv.needs_human.push("schedule_unreadable".into());
                    rep.add(
                        Entity::Video,
                        Code::DateUnusable,
                        Some("schedule"),
                        Some(file),
                        Some(idx),
                        Some(id),
                        s,
                    );
                }
            }
        }
        pv.publish_state = state.into();
        pv.source_created_at = text(v.get("created_at"))
            .and_then(|s| dates::parse_utc(&s))
            .map(dates::fmt_utc);
        pv
    }

    fn add_product(&mut self, file: &str, idx: u64, v: Value, rep: &mut MoveReport) {
        self.t_products.input += 1;
        if !v.is_object() {
            self.t_products.not_moved += 1;
            rep.add(
                Entity::Product,
                Code::JsonNullEntry,
                None,
                Some(file),
                Some(idx),
                None,
                "",
            );
            return;
        }
        let id = match json_id(v.get("id").unwrap_or(&Value::Null)) {
            SourceId::Ok(id) => id,
            _ => {
                self.t_products.not_moved += 1;
                let t = text(v.get("name")).unwrap_or_default();
                rep.add(
                    Entity::Product,
                    Code::ProductNoId,
                    None,
                    Some(file),
                    Some(idx),
                    None,
                    t,
                );
                return;
            }
        };
        if let Some(prev) = self.products.get_mut(&id) {
            self.t_products.merged += 1;
            if prev.raw != v
                && !prev
                    .item
                    .needs_human
                    .iter()
                    .any(|x| x == "product_conflict")
            {
                prev.item.needs_human.push("product_conflict".into());
            }
            rep.add(
                Entity::Product,
                Code::ProductDuplicate,
                None,
                Some(file),
                Some(idx),
                Some(&id),
                "",
            );
            return;
        }
        let pid = stable_id("prd", &self.tenant, "product", &id);
        let mut pp = PlanProduct {
            id: pid.clone(),
            source_id: id.clone(),
            name: text(v.get("name")),
            description: text(v.get("description")),
            active: v.get("is_active").and_then(Value::as_bool),
            needs_human: Vec::new(),
        };
        let trial_of = |o: &Value| {
            ["trial_period_days", "free_trial_days", "trial_days"]
                .iter()
                .find_map(|k| int(o.get(*k)))
                .filter(|d| (0..=3650).contains(d))
                .map(|d| d as u32)
        };
        let product_trial = trial_of(&v);
        let mut n_plans = 0;
        if let Some(Value::Object(price)) = v.get("price") {
            for (key, entry) in price {
                let interval = match key.to_ascii_lowercase().as_str() {
                    "monthly" | "month" => "month",
                    "yearly" | "annual" | "year" => "year",
                    "purchase" | "buy" => "purchase",
                    "rental" | "rent" => "rental",
                    _ => continue,
                };
                if entry.is_null() {
                    continue;
                }
                n_plans += 1;
                let mut plan = PlanPlan {
                    id: stable_id("pln", &self.tenant, "plan", &format!("{id}/{interval}")),
                    product_id: pid.clone(),
                    interval: interval.into(),
                    trial_days: trial_of(entry).or(product_trial),
                    ..Default::default()
                };
                let sref = format!("{id}/{interval}");
                read_price(entry, &mut plan, file, idx, &sref, rep);
                self.plans.insert((id.clone(), interval.to_string()), plan);
            }
        }
        if n_plans == 0 {
            pp.needs_human.push("product_no_price".into());
            rep.add(
                Entity::Product,
                Code::ProductNoPrice,
                None,
                Some(file),
                Some(idx),
                Some(&id),
                "",
            );
        }
        if let Some(n) = &pp.name {
            self.name_index
                .entry(n.trim().to_lowercase())
                .or_default()
                .push(id.clone());
        }
        self.products.insert(
            id,
            Slot {
                item: pp,
                raw: v,
                updated: None,
            },
        );
    }

    fn add_collection(&mut self, file: &str, idx: u64, v: Value, rep: &mut MoveReport) {
        self.t_collections.input += 1;
        if !v.is_object() {
            self.t_collections.not_moved += 1;
            rep.add(
                Entity::Collection,
                Code::JsonNullEntry,
                None,
                Some(file),
                Some(idx),
                None,
                "",
            );
            return;
        }
        let id = match json_id(v.get("id").unwrap_or(&Value::Null)) {
            SourceId::Ok(id) => id,
            _ => {
                self.t_collections.not_moved += 1;
                let t = text(v.get("name")).unwrap_or_default();
                rep.add(
                    Entity::Collection,
                    Code::CollectionNoId,
                    None,
                    Some(file),
                    Some(idx),
                    None,
                    t,
                );
                return;
            }
        };
        if let Some(prev) = self.collections.get_mut(&id) {
            self.t_collections.merged += 1;
            if prev.raw != v
                && !prev
                    .item
                    .needs_human
                    .iter()
                    .any(|x| x == "collection_conflict")
            {
                prev.item.needs_human.push("collection_conflict".into());
            }
            rep.add(
                Entity::Collection,
                Code::CollectionDuplicate,
                None,
                Some(file),
                Some(idx),
                Some(&id),
                "",
            );
            return;
        }
        let kind = text(v.get("type")).map(|s| s.to_ascii_lowercase());
        let kind = match kind.as_deref() {
            Some(k @ ("series" | "season" | "movie" | "playlist" | "category")) => k.to_string(),
            _ => "unknown".to_string(),
        };
        let pc = PlanCollection {
            id: stable_id("col", &self.tenant, "collection", &id),
            source_id: id.clone(),
            name: text(v.get("name")).or_else(|| text(v.get("title"))),
            kind,
            description: text(v.get("description")),
            season_number: int(v.get("season_number"))
                .or_else(|| v.get("metadata").and_then(|m| int(m.get("season_number")))),
            items: Vec::new(),
            needs_human: Vec::new(),
        };
        if let Some(c) = v.get("items_count").and_then(Value::as_u64) {
            self.items_count.insert(id.clone(), c);
        }
        if let Some(Value::Array(a)) = v.get("_embedded").and_then(|e| e.get("items")) {
            self.inline_items.insert(id.clone(), a.clone());
        }
        self.collections.insert(
            id,
            Slot {
                item: pc,
                raw: v,
                updated: None,
            },
        );
    }

    /// Product source id for a product name, when exactly one product has it.
    pub fn product_by_name(&self, name: &str) -> Option<&str> {
        match self.name_index.get(&name.trim().to_lowercase()) {
            Some(v) if v.len() == 1 => Some(&v[0]),
            _ => None,
        }
    }

    /// Whether the product id is known.
    pub fn has_product(&self, id: &str) -> bool {
        self.products.contains_key(id)
    }

    /// Make sure a product exists (a stub if the export did not list it).
    pub fn ensure_product(&mut self, id: &str, name: Option<&str>, rep: &mut MoveReport) -> String {
        if let Some(p) = self.products.get(id) {
            return p.item.id.clone();
        }
        let pid = stable_id("prd", &self.tenant, "product", id);
        rep.add(
            Entity::Product,
            Code::ProductUnknown,
            None,
            None,
            None,
            Some(id),
            name.unwrap_or_default(),
        );
        self.products.insert(
            id.to_string(),
            Slot {
                item: PlanProduct {
                    id: pid.clone(),
                    source_id: id.to_string(),
                    name: name.map(str::to_string),
                    description: None,
                    active: None,
                    needs_human: vec!["product_not_in_export".into()],
                },
                raw: Value::Null,
                updated: None,
            },
        );
        pid
    }

    /// Make sure a plan exists for product and interval; a stub has no price.
    pub fn ensure_plan(&mut self, product: &str, interval: &str) -> String {
        let key = (product.to_string(), interval.to_string());
        if let Some(p) = self.plans.get(&key) {
            return p.id.clone();
        }
        let plan = PlanPlan {
            id: stable_id(
                "pln",
                &self.tenant,
                "plan",
                &format!("{product}/{interval}"),
            ),
            product_id: stable_id("prd", &self.tenant, "product", product),
            interval: interval.into(),
            needs_human: vec!["price_unknown".into()],
            ..Default::default()
        };
        let id = plan.id.clone();
        self.plans.insert(key, plan);
        id
    }

    /// Finish: resolve collection items, check paging, fill the plan.
    /// Returns `false` when the catalogue is known to be incomplete.
    pub fn finish(mut self, plan: &mut ImportPlan, rep: &mut MoveReport) -> (bool, [Tally; 3]) {
        let mut complete = true;
        let paging = std::mem::take(&mut self.paging);
        let mut keys: Vec<&String> = paging.keys().collect();
        keys.sort();
        for k in keys {
            let distinct = match k.as_str() {
                "videos" => self.t_videos.input - self.t_videos.merged,
                "products" => self.t_products.input - self.t_products.merged,
                "collections" => self.t_collections.input - self.t_collections.merged,
                _ => u64::MAX,
            };
            // Item lists are checked against items_count below; here only pages.
            if paging[k].check(k, distinct, rep) {
                complete = false;
            }
        }
        // Collection items.
        let mut reported_missing: BTreeSet<String> = BTreeSet::new();
        let coll_ids: BTreeSet<String> = self.collections.keys().cloned().collect();
        let mut item_pages = std::mem::take(&mut self.items);
        for (cid, slot) in self.collections.iter_mut() {
            let mut raw_items: Vec<Value> = Vec::new();
            let mut listed = false;
            if let Some(mut pages) = item_pages.remove(cid) {
                listed = true;
                pages.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
                for (_, _, l) in pages {
                    raw_items.extend(l);
                }
            } else if let Some(l) = self.inline_items.remove(cid) {
                listed = true;
                raw_items = l;
            }
            let mut seen: BTreeSet<(bool, String)> = BTreeSet::new();
            for it in raw_items {
                let self_href = href(&it, "self").unwrap_or("");
                let ty = text(it.get("entity_type"))
                    .or_else(|| text(it.get("type")))
                    .map(|s| s.to_ascii_lowercase());
                let is_video = if self_href.contains("/videos/") {
                    Some(true)
                } else if self_href.contains("/collections/") {
                    Some(false)
                } else {
                    match ty.as_deref() {
                        Some("video") => Some(true),
                        Some(
                            "collection" | "series" | "season" | "movie" | "playlist" | "category",
                        ) => Some(false),
                        _ if it.get("duration").is_some() => Some(true),
                        _ if it.get("items_count").is_some() => Some(false),
                        _ => None,
                    }
                };
                let iid = json_id(it.get("id").unwrap_or(&Value::Null));
                let (Some(is_video), SourceId::Ok(iid)) = (is_video, iid) else {
                    if !slot
                        .item
                        .needs_human
                        .iter()
                        .any(|x| x == "collection_item_unknown")
                    {
                        slot.item.needs_human.push("collection_item_unknown".into());
                    }
                    rep.add(
                        Entity::Collection,
                        Code::CollectionItemUnknown,
                        None,
                        None,
                        None,
                        Some(cid),
                        "",
                    );
                    continue;
                };
                if !seen.insert((is_video, iid.clone())) {
                    continue;
                }
                let present = if is_video {
                    self.videos.contains_key(&iid)
                } else {
                    coll_ids.contains(&iid)
                };
                if !present && is_video && reported_missing.insert(iid.clone()) {
                    rep.add(
                        Entity::Video,
                        Code::VideoMissing,
                        None,
                        None,
                        None,
                        Some(&iid),
                        format!("referenced by collection {cid}"),
                    );
                }
                let position = slot.item.items.len() as u32 + 1;
                slot.item.items.push(CollectionItem {
                    position,
                    kind: if is_video { "video" } else { "collection" }.into(),
                    id: if is_video {
                        stable_id("vid", &self.tenant, "video", &iid)
                    } else {
                        stable_id("col", &self.tenant, "collection", &iid)
                    },
                    source_id: iid,
                    present,
                });
            }
            let expected = self.items_count.get(cid).copied();
            let have = slot.item.items.len() as u64;
            let short = match expected {
                Some(e) => have < e,
                None => !listed,
            };
            if short {
                slot.item
                    .needs_human
                    .push("collection_items_missing".into());
                rep.add(
                    Entity::Collection,
                    Code::CollectionItemsMissing,
                    None,
                    None,
                    None,
                    Some(cid),
                    format!(
                        "listed {have}, expected {}",
                        expected.map_or("unknown".to_string(), |e| e.to_string())
                    ),
                );
            }
        }
        for (cid, pages) in item_pages {
            for (_, file, _) in pages {
                rep.add(
                    Entity::File,
                    Code::FileIgnored,
                    None,
                    Some(&file),
                    None,
                    Some(&cid),
                    "items of a collection that is not in the export",
                );
            }
        }
        if !reported_missing.is_empty() {
            complete = false;
        }
        let tally = |t: &mut Tally, planned: u64, flagged: u64| {
            t.planned = planned;
            t.planned_needing_human = flagged;
            t.check();
            *t
        };
        plan.videos = self.videos.into_values().map(|s| s.item).collect();
        plan.products = self.products.into_values().map(|s| s.item).collect();
        plan.plans = self.plans.into_values().collect();
        plan.collections = self.collections.into_values().map(|s| s.item).collect();
        let num = |s: &str| (s.len(), s.to_string());
        plan.videos.sort_by_key(|v| num(&v.source_id));
        plan.products.sort_by_key(|v| num(&v.source_id));
        plan.collections.sort_by_key(|v| num(&v.source_id));
        plan.plans.sort_by(|a, b| a.id.cmp(&b.id));
        let stubs = plan
            .products
            .iter()
            .filter(|p| p.needs_human.iter().any(|x| x == "product_not_in_export"))
            .count() as u64;
        let tv = tally(
            &mut self.t_videos,
            plan.videos.len() as u64,
            plan.videos
                .iter()
                .filter(|v| !v.needs_human.is_empty())
                .count() as u64,
        );
        let tp = tally(
            &mut self.t_products,
            plan.products.len() as u64 - stubs,
            plan.products
                .iter()
                .filter(|v| !v.needs_human.is_empty())
                .count() as u64
                - stubs,
        );
        let tc = tally(
            &mut self.t_collections,
            plan.collections.len() as u64,
            plan.collections
                .iter()
                .filter(|v| !v.needs_human.is_empty())
                .count() as u64,
        );
        (complete, [tv, tp, tc])
    }
}

fn read_price(
    entry: &Value,
    plan: &mut PlanPlan,
    file: &str,
    idx: u64,
    sref: &str,
    rep: &mut MoveReport,
) {
    let flag =
        |plan: &mut PlanPlan, code: Code, why: &str, detail: String, rep: &mut MoveReport| {
            plan.price_cents = None;
            plan.needs_human.push(why.to_string());
            rep.add(
                Entity::Plan,
                code,
                None,
                Some(file),
                Some(idx),
                Some(sref),
                detail,
            );
        };
    let (cents_v, cur_v, fmt_v) = match entry {
        Value::Object(o) => (o.get("cents"), o.get("currency"), o.get("formatted")),
        // A bare number or string in place of the price object.
        other => (None, None, Some(other)),
    };
    let stated_cur = cur_v
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic()));
    let cents: Option<i64> = match cents_v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
        Some(Value::String(s)) => {
            let t = s.trim();
            if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                t.parse().ok()
            } else {
                None
            }
        }
        _ => None,
    };
    let fmt_text = match fmt_v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let parsed = fmt_text
        .as_deref()
        .map(|t| money::parse_price(t, stated_cur.as_deref()));
    // Currency agreement between code and display text.
    if let (Some(cur), Some(Ok(m))) = (&stated_cur, &parsed) {
        let clash = match &m.currency {
            Some(c) => c != cur,
            None => m.dollar_sign && !money::dollar_family(cur),
        };
        if clash {
            flag(
                plan,
                Code::PriceCurrencyMismatch,
                "price_currency_mismatch",
                format!("{cur} vs {}", fmt_text.clone().unwrap_or_default()),
                rep,
            );
            plan.currency = None;
            return;
        }
    }
    let currency = stated_cur.clone().or_else(|| match &parsed {
        Some(Ok(m)) => m.currency.clone(),
        _ => None,
    });
    match (cents, &parsed) {
        (Some(c), Some(Ok(m))) if c != m.minor => {
            flag(
                plan,
                Code::PriceUnusable,
                "price_disagrees",
                format!("cents {c} vs text {}", fmt_text.unwrap_or_default()),
                rep,
            );
            plan.currency = currency;
        }
        (Some(c), _) if c >= 0 => {
            plan.price_cents = Some(c);
            plan.currency = currency;
            if plan.currency.is_none() {
                flag(
                    plan,
                    Code::PriceUnusable,
                    "currency_unknown",
                    format!("cents {c}, no currency"),
                    rep,
                );
            }
        }
        (_, Some(Ok(m))) => {
            if currency.is_none() {
                flag(
                    plan,
                    Code::PriceUnusable,
                    "currency_unknown",
                    fmt_text.unwrap_or_default(),
                    rep,
                );
            } else {
                plan.price_cents = Some(m.minor);
                plan.currency = currency;
                rep.add(
                    Entity::Plan,
                    Code::PriceRepaired,
                    None,
                    Some(file),
                    Some(idx),
                    Some(sref),
                    fmt_text.unwrap_or_default(),
                );
            }
        }
        (_, Some(Err(e))) => {
            let why = match e {
                MoneyProblem::BareInteger => "price_units_or_cents",
                MoneyProblem::AmbiguousSeparator => "price_separator_ambiguous",
                _ => "price_unreadable",
            };
            flag(
                plan,
                Code::PriceUnusable,
                why,
                fmt_text.unwrap_or_default(),
                rep,
            );
            plan.currency = currency;
        }
        _ => {
            flag(
                plan,
                Code::PriceUnusable,
                "price_missing",
                String::new(),
                rep,
            );
            plan.currency = currency;
        }
    }
}
