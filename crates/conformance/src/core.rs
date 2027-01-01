//! Level Core, check by check. Section numbers are CONTRACT.md's.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::report::{Check, Outcome, Report};
use crate::wire::{As, Call, Miss, Wire, fail};

const MOVIES: &str = "/api/media/movies";
const MOVIE: &str = "/api/media/movies/{id}";
const SHOWS: &str = "/api/media/shows";
const SHOW: &str = "/api/media/shows/{id}";
const SHOW_EPISODES: &str = "/api/media/shows/{id}/episodes";
const EPISODES: &str = "/api/media/episodes";
const EPISODE: &str = "/api/media/episodes/{id}";
const PLAYBACK: &str = "/api/media/playback/{kind}/{id}";
const STREAM: &str = "/api/media/stream/{kind}/{id}";
const HEARTBEAT: &str = "/api/transcode/session/{sid}/heartbeat";
const STOP: &str = "/api/transcode/session/{sid}/stop";
const WATCH: &str = "/api/media/watch";
const WATCH_ONE: &str = "/api/media/watch/{kind}/{id}";

/// The largest whole number every JSON reader keeps exact: no title has it.
const NO_SUCH_ID: i64 = 9_007_199_254_740_991;
/// How many titles to try when a rating cap blocks the first ones.
const TRIES: usize = 5;

type Done = Result<(), Miss>;

/// Run every Core check. One that fails does not stop the others.
pub async fn run(wire: &Wire) -> Report {
    let mut r = Report::default();
    let mut note = |id, section, claim, done: Done| {
        r.checks.push(Check {
            id,
            section,
            claim,
            outcome: match done {
                Ok(()) => Outcome::Pass,
                Err(Miss::Fail(why)) => Outcome::Fail(why),
                Err(Miss::Skip(why)) => Outcome::Skip(why),
                Err(Miss::Absent(why)) => Outcome::Absent(why),
            },
        });
    };
    note(
        "health",
        "5.1",
        "the server says it is up",
        health(wire).await,
    );
    note(
        "version",
        "5.1",
        "it names itself and pairs devices",
        version(wire).await,
    );
    note(
        "limits",
        "5.2",
        "it says what it can do, before sign-in",
        limits(wire).await,
    );
    note(
        "link-code",
        "5.3",
        "a new device gets a code and waits",
        link_code(wire).await,
    );
    note(
        "link-private",
        "5.3",
        "only the device that asked can poll",
        link_private(wire).await,
    );
    note(
        "token",
        "5.3",
        "the device token names its member",
        token(wire).await,
    );
    note(
        "no-token",
        "5.3",
        "no token or a wrong one is refused",
        no_token(wire).await,
    );
    note(
        "devices",
        "5.3",
        "the member can see this device",
        devices(wire).await,
    );
    note(
        "movies",
        "5.4",
        "movies come in pages with a total",
        pages(wire, MOVIES).await,
    );
    note(
        "shows",
        "5.4",
        "shows come in pages with a total",
        pages(wire, SHOWS).await,
    );
    note(
        "episodes",
        "5.4",
        "episodes come in pages with a total",
        pages(wire, EPISODES).await,
    );
    note(
        "search",
        "5.4",
        "a search narrows the list",
        search(wire).await,
    );
    note(
        "movie",
        "5.5",
        "one movie, or 404",
        detail(wire, MOVIES, MOVIE).await,
    );
    note(
        "show",
        "5.5",
        "one show, or 404",
        detail(wire, SHOWS, SHOW).await,
    );
    note(
        "episode",
        "5.5",
        "one episode, or 404",
        detail(wire, EPISODES, EPISODE).await,
    );
    note(
        "show-episodes",
        "5.5",
        "a show's episodes in order",
        show_episodes(wire).await,
    );
    let (granted, grant) = match playable(wire).await {
        Ok(found) => (Ok(()), Some(found)),
        Err(miss) => (Err(miss), None),
    };
    note("grant", "5.6", "a movie can be asked for", granted);
    note(
        "grant-refused",
        "5.6",
        "a grant needs a token and a title",
        no_grant(wire).await,
    );
    let bytes = match &grant {
        Some(g) => bytes(wire, g).await,
        None => Err(Miss::Skip("no movie was granted".into())),
    };
    note("bytes", "5.7", "the grant's URL plays on its own", bytes);
    note(
        "progress",
        "5.8",
        "progress is saved, read and forgotten",
        progress(wire).await,
    );
    note(
        "progress-order",
        "5.8",
        "a late sample changes nothing",
        order(wire).await,
    );
    note(
        "progress-refused",
        "5.8",
        "unknown kinds and titles are refused",
        no_progress(wire).await,
    );
    note(
        "next-up",
        "5.8",
        "the next episodes are listed",
        next_up(wire).await,
    );
    r
}

// --- 5.1, 5.2 ---------------------------------------------------------------

async fn health(w: &Wire) -> Done {
    let body = w.call(Call::get("/api/health").by(As::Nobody), 200).await?;
    if body["ok"] != json!(true) {
        return fail("GET /api/health: status 200 but ok is false");
    }
    Ok(())
}

async fn version(w: &Wire) -> Done {
    let call = || Call::get("/api/version").by(As::Nobody);
    let body = w.call(call(), 200).await?;
    if body["accepting_device_pairs"] != json!(true) {
        return fail("GET /api/version: accepting_device_pairs is false, so no device can sign in");
    }
    if w.call(call(), 200).await?["server_id"] != body["server_id"] {
        return fail("GET /api/version: server_id changed between two requests");
    }
    Ok(())
}

async fn limits(w: &Wire) -> Done {
    let body = w.call(Call::get("/api/limits").by(As::Nobody), 200).await?;
    if body["mediaEnabled"] != json!(true) {
        return fail("GET /api/limits: mediaEnabled is false, and level Core needs the library");
    }
    Ok(())
}

// --- 5.3 --------------------------------------------------------------------

fn unique() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    format!("{:x}", now.map_or(0, |d| d.as_nanos()))
}

/// A code for a device that does not exist. Nobody approves it; it expires.
async fn code(w: &Wire) -> Result<(String, String), Miss> {
    let device = format!("conformance-{}", unique());
    let ask = json!({
        "device_id": device,
        "device_name": "Conformance check",
        "device_platform": "conformance",
    });
    let call = Call::post("/api/auth/device/link/start", ask).by(As::Nobody);
    let body = w.call(call, 200).await?;
    let code = body["code"].as_str().unwrap_or_default();
    Ok((code.to_string(), device))
}

async fn poll(w: &Wire, code: &str, device: &str) -> Result<Value, Miss> {
    let ask = json!({ "code": code, "device_id": device });
    let call = Call::post("/api/auth/device/link/poll", ask).by(As::Nobody);
    w.call(call, 200).await
}

async fn link_code(w: &Wire) -> Done {
    let (code, device) = code(w).await?;
    if poll(w, &code, &device).await?["status"] != "pending" {
        return fail("polling a code nobody approved must answer pending");
    }
    let empty = Call::post("/api/auth/device/link/start", json!({})).by(As::Nobody);
    w.call(empty, 400).await.map(drop)
}

async fn link_private(w: &Wire) -> Done {
    let (code, device) = code(w).await?;
    let other = poll(w, &code, &format!("{device}-other")).await?;
    if (&other["status"], &other["reason"]) != (&json!("denied"), &json!("unknown_code")) {
        return fail("another device polling the code must be denied with unknown_code");
    }
    Ok(())
}

async fn token(w: &Wire) -> Done {
    w.call(Call::get("/api/me"), 200).await.map(drop)
}

async fn no_token(w: &Wire) -> Done {
    for path in ["/api/me", MOVIES, WATCH] {
        for by in [As::Nobody, As::Stranger] {
            w.call(Call::get(path).by(by), 401).await?;
        }
    }
    let body = w.call(Call::get("/api/me").by(As::Nobody), 401).await?;
    if body["error"] != "unauthenticated" {
        return fail("GET /api/me without a token: error must be unauthenticated");
    }
    Ok(())
}

async fn devices(w: &Wire) -> Done {
    let body = w.call(Call::get("/api/devices/self"), 200).await?;
    let current = items(&body["devices"])
        .iter()
        .filter(|d| d["is_current"] == json!(true))
        .count();
    if current != 1 {
        return fail(format!(
            "GET /api/devices/self: {current} devices are marked is_current. Exactly one must \
             be (is --token a device token?)"
        ));
    }
    Ok(())
}

// --- 5.4, 5.5 ---------------------------------------------------------------

fn items(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn total(page: &Value) -> usize {
    page["total"].as_u64().unwrap_or(0) as usize
}

fn empty(path: &str) -> Miss {
    Miss::Skip(format!(
        "GET {path} is empty: the library needs a movie, and a show with an episode"
    ))
}

async fn page(w: &Wire, path: &str, query: &str) -> Result<Value, Miss> {
    w.call(Call::get(path).query(query), 200).await
}

async fn pages(w: &Wire, path: &str) -> Done {
    let all = page(w, path, "limit=200").await?;
    let (have, total) = (items(&all["items"]).len(), total(&all));
    if total == 0 {
        return Err(empty(path));
    }
    if have != total.min(200) {
        return fail(format!("GET {path}?limit=200: {have} items of {total}"));
    }
    if items(&page(w, path, "limit=1").await?["items"]).len() != 1 {
        return fail(format!("GET {path}?limit=1: not one item"));
    }
    // Out of range is brought into range, not refused.
    if items(&page(w, path, "limit=0").await?["items"]).len() != 1 {
        return fail(format!("GET {path}?limit=0: must act as limit=1"));
    }
    let second = page(w, path, "limit=1&offset=1").await?;
    if items(&second["items"]).first().map(|i| &i["id"]) != all["items"].get(1).map(|i| &i["id"]) {
        return fail(format!("GET {path}?limit=1&offset=1: not the second item"));
    }
    let past = page(w, path, &format!("offset={total}")).await?;
    if !items(&past["items"]).is_empty() {
        return fail(format!("GET {path}?offset={total}: items past the end"));
    }
    Ok(())
}

/// Percent-encode everything but letters and digits.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

async fn search(w: &Wire) -> Done {
    let first = page(w, MOVIES, "limit=1").await?;
    let Some(movie) = items(&first["items"]).first() else {
        return Err(empty(MOVIES));
    };
    let title = encode(movie["title"].as_str().unwrap_or_default());
    if total(&page(w, MOVIES, &format!("q={title}")).await?) == 0 {
        return fail(format!(
            "GET {MOVIES}?q=: a movie's own title does not find it"
        ));
    }
    let none = page(w, MOVIES, &format!("q=zzq{}", unique())).await?;
    if total(&none) != 0 || !items(&none["items"]).is_empty() {
        return fail(format!("GET {MOVIES}?q=: a made-up word finds something"));
    }
    Ok(())
}

async fn detail(w: &Wire, list: &str, one: &str) -> Done {
    w.call(Call::get(one).with("id", NO_SUCH_ID), 404).await?;
    let first = page(w, list, "limit=1").await?;
    let Some(listed) = items(&first["items"]).first() else {
        return Err(empty(list));
    };
    let body = w
        .call(Call::get(one).with("id", &listed["id"]), 200)
        .await?;
    if body["id"] != listed["id"] || body["title"] != listed["title"] {
        return fail(format!(
            "GET {one}: not the title the list gave under that id"
        ));
    }
    Ok(())
}

async fn show_episodes(w: &Wire) -> Done {
    let first = page(w, EPISODES, "limit=1").await?;
    let Some(listed) = items(&first["items"]).first() else {
        return Err(empty(EPISODES));
    };
    let show = &listed["show_id"];
    let body = w
        .call(Call::get(SHOW_EPISODES).with("id", show), 200)
        .await?;
    let episodes = items(&body["items"]);
    if !episodes.iter().any(|e| e["id"] == listed["id"]) {
        return fail(format!(
            "GET {SHOW_EPISODES}: an episode of the show is not in it"
        ));
    }
    if episodes.iter().any(|e| &e["show_id"] != show) {
        return fail(format!(
            "GET {SHOW_EPISODES}: an episode of another show is in it"
        ));
    }
    let order = |e: &Value| (e["season"].as_i64(), e["episode"].as_i64());
    if !episodes.is_sorted_by_key(order) {
        return fail(format!("GET {SHOW_EPISODES}: not by season and episode"));
    }
    Ok(())
}

// --- 5.6, 5.7 ---------------------------------------------------------------

struct Granted {
    id: i64,
    grant: Value,
}

/// What a broad player accepts, so that most files play as they are.
fn player() -> Value {
    json!({
        "containers": ["mp4", "mov", "m4v", "mkv", "matroska", "webm"],
        "video_codecs": ["h264", "hevc", "av1", "vp9"],
        "audio_codecs": ["aac", "ac3", "eac3", "mp3", "opus", "flac", "dts", "truehd"],
        "aac_max_channels": 8,
        "max_height": 2160,
        "hdr": true,
        "hls_fmp4_hevc": true,
        "ordered_progress": true,
    })
}

/// A grant for the first of `ids` that the member's rating cap lets through.
async fn grant(w: &Wire, ids: &[i64]) -> Result<Granted, Miss> {
    for id in ids.iter().take(TRIES) {
        let path = PLAYBACK
            .replace("{kind}", "movie")
            .replace("{id}", &id.to_string());
        let reply = w
            .raw("POST", &path, Some(&player()), As::Member, None)
            .await?;
        if reply.status == 403 {
            continue;
        }
        let what = format!("POST {PLAYBACK}");
        let grant = w.hold(&what, "POST", PLAYBACK, &reply, 200)?;
        return Ok(Granted { id: *id, grant });
    }
    Err(Miss::Skip(
        "every movie tried is above this member's rating cap: use a member without one".into(),
    ))
}

async fn movie_ids(w: &Wire) -> Result<Vec<i64>, Miss> {
    let all = page(w, MOVIES, "limit=200").await?;
    let ids: Vec<i64> = items(&all["items"])
        .iter()
        .filter_map(|m| m["id"].as_i64())
        .collect();
    if ids.is_empty() {
        return Err(empty(MOVIES));
    }
    Ok(ids)
}

async fn playable(w: &Wire) -> Result<Granted, Miss> {
    grant(w, &movie_ids(w).await?).await
}

async fn no_grant(w: &Wire) -> Done {
    let ask = |kind: &str, id: i64, by| {
        Call::post(PLAYBACK, json!({}))
            .with("kind", kind)
            .with("id", id)
            .by(by)
    };
    w.call(ask("movie", NO_SUCH_ID, As::Stranger), 401).await?;
    w.call(ask("game", 1, As::Member), 400).await?;
    // Under a rating cap a title nobody can rate is blocked before it is
    // looked up, so both answers are right.
    match w.call(ask("movie", NO_SUCH_ID, As::Member), 404).await {
        Err(Miss::Fail(_)) => w
            .call(ask("movie", NO_SUCH_ID, As::Member), 403)
            .await
            .map(drop),
        other => other.map(drop),
    }
}

/// `url` with its stream token replaced by one the server never made.
fn forged(url: &str) -> Option<String> {
    let (path, query) = url.split_once('?')?;
    let mut seen = false;
    let query: Vec<String> = query
        .split('&')
        .map(|pair| {
            if pair.starts_with("t=") {
                seen = true;
                "t=not-a-token".to_string()
            } else {
                pair.to_string()
            }
        })
        .collect();
    seen.then(|| format!("{path}?{}", query.join("&")))
}

async fn bytes(w: &Wire, granted: &Granted) -> Done {
    let text = |k: &str| granted.grant[k].as_str();
    let url = text("url").unwrap_or_default();
    if text("delivery") == Some("progressive") {
        return progressive(w, url).await;
    }
    let played = hls(w, url, text("heartbeatUrl")).await;
    // Always give the session back, and let the first fault speak.
    let stop = w
        .raw(
            "POST",
            text("stopUrl").unwrap_or_default(),
            None,
            As::Nobody,
            None,
        )
        .await;
    played?;
    w.hold("POST stopUrl", "POST", STOP, &stop?, 200).map(drop)
}

async fn progressive(w: &Wire, url: &str) -> Done {
    const WANT: usize = 1024;
    let reply = w.raw("GET", url, None, As::Nobody, Some(WANT)).await?;
    w.hold("GET url", "GET", STREAM, &reply, 206)?;
    let range = reply.content_range.as_deref().unwrap_or_default();
    let size = range
        .strip_prefix("bytes 0-")
        .and_then(|r| r.split_once('/'))
        .and_then(|(end, size)| Some((end.parse::<usize>().ok()?, size.parse::<usize>().ok()?)));
    let Some((end, size)) = size else {
        return fail("GET url: 206 without a Content-Range that starts at byte 0");
    };
    if end + 1 != WANT.min(size) || reply.bytes.len() != end + 1 {
        return fail(format!(
            "GET url: asked for the first {WANT} bytes of {size}, got {}",
            reply.bytes.len()
        ));
    }
    refuses_forged(w, url).await
}

async fn hls(w: &Wire, url: &str, heartbeat: Option<&str>) -> Done {
    let reply = w.raw("GET", url, None, As::Nobody, None).await?;
    if reply.status != 200 || !reply.bytes.starts_with(b"#EXTM3U") {
        return fail(format!(
            "GET url: status {}, not an HLS playlist",
            reply.status
        ));
    }
    if let Some(beat) = heartbeat {
        let reply = w.raw("POST", beat, None, As::Nobody, None).await?;
        w.hold("POST heartbeatUrl", "POST", HEARTBEAT, &reply, 200)?;
    }
    refuses_forged(w, url).await
}

async fn refuses_forged(w: &Wire, url: &str) -> Done {
    let Some(forged) = forged(url) else {
        return fail("the grant's url carries no t");
    };
    let reply = w.raw("GET", &forged, None, As::Nobody, Some(1)).await?;
    if reply.status != 401 {
        return fail(format!(
            "GET url with a made-up t: status {}, expected 401",
            reply.status
        ));
    }
    Ok(())
}

// --- 5.8 --------------------------------------------------------------------

async fn rows(w: &Wire) -> Result<Vec<Value>, Miss> {
    let body = w.call(Call::get(WATCH), 200).await?;
    Ok(items(&body["items"]).to_vec())
}

fn row(rows: &[Value], id: i64) -> Option<&Value> {
    rows.iter()
        .find(|r| r["media_kind"] == "movie" && r["media_id"] == json!(id))
}

/// Movies the member has no progress on: saving and then forgetting one
/// leaves the history as it was.
async fn unwatched(w: &Wire) -> Result<Vec<i64>, Miss> {
    let (mut ids, seen) = (movie_ids(w).await?, rows(w).await?);
    ids.retain(|id| row(&seen, *id).is_none());
    if ids.is_empty() {
        return Err(Miss::Skip(
            "this member has progress on every movie listed, and the check will not overwrite it"
                .into(),
        ));
    }
    Ok(ids)
}

/// One second in: far below what counts as having watched a title.
fn sample(id: i64) -> Value {
    json!({
        "media_kind": "movie",
        "media_id": id,
        "position_secs": 1,
        "duration_secs": 3600,
        "completed": false,
    })
}

async fn save(w: &Wire, body: Value, expected: u16) -> Done {
    w.call(Call::post(WATCH, body), expected).await.map(drop)
}

async fn forget(w: &Wire, id: i64) -> Done {
    let call = Call::new("DELETE", WATCH_ONE)
        .with("kind", "movie")
        .with("id", id);
    w.call(call, 200).await.map(drop)
}

async fn progress(w: &Wire) -> Done {
    let id = unwatched(w).await?[0];
    let kept = async {
        save(w, sample(id), 200).await?;
        let rows = rows(w).await?;
        let Some(row) = row(&rows, id) else {
            return fail(format!("GET {WATCH}: the saved title is not listed"));
        };
        if (&row["position_secs"], &row["completed"]) != (&json!(1), &json!(0)) {
            return fail(format!("GET {WATCH}: not the position that was saved"));
        }
        Ok(())
    }
    .await;
    // Forget it whatever happened: this is somebody's history.
    let forgotten = forget(w, id).await;
    kept?;
    forgotten?;
    if row(&rows(w).await?, id).is_some() {
        return fail(format!("DELETE {WATCH_ONE}: the title is still listed"));
    }
    // Forgetting nothing is fine.
    forget(w, id).await
}

async fn order(w: &Wire) -> Done {
    let Granted { id, grant } = grant(w, &unwatched(w).await?).await?;
    if let Some(stop) = grant["stopUrl"].as_str() {
        w.raw("POST", stop, None, As::Nobody, None).await?;
    }
    let Some(epoch) = grant.get("watchEpoch") else {
        return Err(Miss::Absent(
            "the grant has no watchEpoch: progress is kept in order of arrival".into(),
        ));
    };
    let at = |sequence: i64, position: i64| {
        let mut body = sample(id);
        body["watch_epoch"] = epoch.clone();
        body["watch_sequence"] = json!(sequence);
        body["position_secs"] = json!(position);
        body
    };
    let kept = async {
        save(w, at(2, 2), 200).await?;
        save(w, at(1, 1), 202).await?;
        let rows = rows(w).await?;
        if row(&rows, id).map(|r| &r["position_secs"]) != Some(&json!(2)) {
            return fail(format!(
                "POST {WATCH}: an older sample replaced a newer one"
            ));
        }
        Ok(())
    }
    .await;
    let forgotten = forget(w, id).await;
    kept?;
    forgotten
}

async fn no_progress(w: &Wire) -> Done {
    save(w, sample(NO_SUCH_ID), 404).await?;
    let mut song = sample(1);
    song["media_kind"] = json!("song");
    save(w, song, 400).await
}

async fn next_up(w: &Wire) -> Done {
    w.call(Call::get("/api/media/watch/next-up"), 200)
        .await
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_stream_token_is_forged() {
        assert_eq!(
            forged("/a/b?start=1&t=secret&ac3=1").unwrap(),
            "/a/b?start=1&t=not-a-token&ac3=1"
        );
        assert_eq!(forged("/a/b?start=1"), None);
        assert_eq!(forged("/a/b"), None);
    }

    #[test]
    fn a_title_survives_a_query() {
        assert_eq!(encode("Tom & Jerry"), "Tom%20%26%20Jerry");
        assert_eq!(encode("Amélie"), "Am%C3%A9lie");
    }
}
