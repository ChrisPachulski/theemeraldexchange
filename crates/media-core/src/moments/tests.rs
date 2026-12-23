//! The pass and the answer, over a real folder, an in-memory library and a
//! fake transcoder.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};

use super::*;

const PACING: Pacing = Pacing {
    rest: Duration::ZERO,
    poll: Duration::from_millis(5),
};

/// Answers handed out in turn, the last one again and again.
type Script = Arc<Mutex<Vec<(StatusCode, Value)>>>;

struct T {
    dir: tempfile::TempDir,
    state: AppState,
    store: Store,
    /// What the transcoder was asked.
    asked: Arc<Mutex<Vec<SubtextRequest>>>,
    script: Script,
}

async fn setup() -> T {
    let dir = tempfile::tempdir().unwrap();
    let asked: Arc<Mutex<Vec<SubtextRequest>>> = Arc::default();
    let script: Script = Arc::new(Mutex::new(vec![(StatusCode::OK, json!({ "texts": [] }))]));
    let (a, s) = (asked.clone(), script.clone());
    let app = Router::new().route(
        "/api/transcode/subtext",
        post(async move |Json(req): Json<SubtextRequest>| {
            a.lock().unwrap().push(req);
            let mut script = s.lock().unwrap();
            let next = if script.len() > 1 {
                script.remove(0)
            } else {
                script[0].clone()
            };
            (next.0, Json(next.1)).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut state = crate::routes::testsupport::test_state().await;
    let mut config = (*state.config).clone();
    config.transcoder_url = Some(url);
    config.subtitles_dir = dir.path().join("saved");
    std::fs::create_dir_all(&config.subtitles_dir).unwrap();
    state.config = Arc::new(config);
    let store = Store::open_memory().await.unwrap();
    state.moments = Some(store.clone());
    T {
        dir,
        state,
        store,
        asked,
        script,
    }
}

impl T {
    /// A video in the library: file and movie share an id.
    async fn film(&self, id: i64, tracks: Value) {
        let folder = self.dir.path().join(format!("Film {id}"));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("Film {id}.mkv"));
        std::fs::write(&path, b"video").unwrap();
        sqlx::query(
            "INSERT INTO media_files (id, path, size_bytes, mtime, duration_secs, \
             audio_tracks_json, subtitle_tracks_json, scanned_at) VALUES (?, ?, 5, 'm1', 60, '[]', ?, '')",
        )
        .bind(id)
        .bind(path.to_string_lossy())
        .bind(tracks.to_string())
        .execute(&self.state.db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO movies (id, title, year, added_at, file_id) VALUES (?, ?, 2001, '', ?)",
        )
        .bind(id)
        .bind(format!("Film {id}"))
        .bind(id)
        .execute(&self.state.db.pool)
        .await
        .unwrap();
    }

    fn beside(&self, id: i64, name: &str, line: &str) {
        let path = self.dir.path().join(format!("Film {id}/Film {id}.{name}"));
        std::fs::write(path, srt(line)).unwrap();
    }

    fn answers(&self, script: &[(StatusCode, Value)]) {
        *self.script.lock().unwrap() = script.to_vec();
    }

    async fn pass(&self) -> PassReport {
        run_pass(&self.state, &self.store, PACING).await
    }

    async fn find(&self, q: &str) -> Vec<Moment> {
        super::find(&self.state, &self.store, q, 5).await.unwrap()
    }

    async fn exec(&self, sql: &'static str) {
        sqlx::query(sql).execute(&self.state.db.pool).await.unwrap();
    }
}

fn srt(line: &str) -> String {
    format!("1\n00:01:00,500 --> 00:01:02,000\n{line}\n")
}

fn text_track() -> Value {
    json!([{ "index": 2, "codec": "subrip", "language": "eng" }])
}

#[tokio::test]
async fn a_file_beside_the_film_is_indexed_without_the_transcoder() {
    let t = setup().await;
    t.film(1, text_track()).await;
    t.beside(1, "en.srt", "Never tell me the odds!");
    let report = t.pass().await;
    assert_eq!((report.indexed, report.stopped), (1, None));
    assert!(t.asked.lock().unwrap().is_empty());
    let found = t.find("never tell me the odds").await;
    assert_eq!(
        serde_json::to_value(&found).unwrap(),
        json!([{ "kind": "movie", "id": 1, "title": "Film 1", "year": 2001, "season": null,
                 "episode": null, "episode_title": null, "line": "Never tell me the odds!",
                 "start_secs": 58, "fidelity": "exact" }])
    );
    // Nothing changed: the next pass has nothing to do.
    assert_eq!(t.pass().await, PassReport::default());
}

#[tokio::test]
async fn embedded_text_is_asked_for_and_bitmaps_count_as_no_text() {
    let t = setup().await;
    t.film(
        1,
        json!([{ "index": 3, "codec": "hdmv_pgs_subtitle", "language": "eng" }]),
    )
    .await;
    t.film(
        2,
        json!([{ "index": 2, "codec": "subrip", "language": "eng", "forced": true },
                     { "index": 4, "codec": "ass", "language": "eng" }]),
    )
    .await;
    t.answers(&[(
        StatusCode::OK,
        json!({ "texts": [srt("Hold the door, please."), srt("only a sign")] }),
    )]);
    let report = t.pass().await;
    assert_eq!((report.indexed, report.no_text), (1, 1));
    let asked: Vec<Vec<i64>> = {
        let asked = t.asked.lock().unwrap();
        asked.iter().map(|r| r.streams.clone()).collect()
    };
    assert_eq!(asked, [[4, 2]], "one read of the file, best first");
    assert_eq!(t.find("hold the door please").await.len(), 1);
    assert_eq!(
        status(&t.state, &t.store).await.unwrap(),
        json!({ "files": 2, "pending": 0, "by_status": {
            "no_text": { "files": 1, "lines": 0 }, "ok": { "files": 1, "lines": 1 } } })
    );
}

#[tokio::test]
async fn a_thin_track_gives_way_to_a_fuller_one() {
    let t = setup().await;
    t.film(1, json!([])).await;
    t.exec("UPDATE media_files SET duration_secs = 360").await;
    t.beside(1, "en.srt", "FORTY YEARS LATER");
    let full: String = (1..=5)
        .map(|i| format!("{i}\n00:0{i}:00,000 --> 00:0{i}:01,000\nspoken line number {i}\n\n"))
        .collect();
    std::fs::write(t.dir.path().join("Film 1/Film 1.fr.srt"), full).unwrap();
    t.pass().await;
    assert_eq!(t.find("forty years later").await, []);
    assert_eq!(t.find("spoken line number three").await[0].start_secs, 178);
}

#[tokio::test]
async fn a_changed_film_or_subtitle_file_is_read_again_and_a_gone_title_forgotten() {
    let t = setup().await;
    t.film(1, json!([])).await;
    assert_eq!(t.pass().await.no_text, 1);

    // A subtitle file turns up.
    t.beside(1, "srt", "First version of it");
    assert_eq!(t.pass().await.indexed, 1);
    assert_eq!(t.find("first version of it").await.len(), 1);

    // The film is replaced.
    t.beside(1, "srt", "Quite another sentence");
    t.exec("UPDATE media_files SET mtime = 'm2'").await;
    assert_eq!(t.pass().await.indexed, 1);
    assert_eq!(t.find("first version of it").await, []);
    assert_eq!(t.find("quite another sentence").await.len(), 1);

    // One downloaded for this film counts like one beside it.
    let saved = t.dir.path().join("saved/movie_1_en_opensubtitles.vtt");
    std::fs::write(
        saved,
        format!(
            "WEBVTT\n\n{}",
            srt("Downloaded words here").replace(',', ".")
        ),
    )
    .unwrap();
    assert_eq!(t.pass().await.indexed, 1);
    assert_eq!(t.find("downloaded words here").await.len(), 1);

    // The title goes: hidden at once, its lines gone with the next pass.
    t.exec("DELETE FROM movies").await;
    assert_eq!(t.find("downloaded words here").await, []);
    assert_eq!(t.pass().await.removed, 1);
    assert!(t.store.counts().await.unwrap().is_empty());
}

#[tokio::test]
async fn it_waits_its_turn_and_stops_when_the_transcoder_is_away() {
    let t = setup().await;
    t.film(1, text_track()).await;
    let busy = |why: &str| (StatusCode::SERVICE_UNAVAILABLE, json!({ "error": why }));
    t.answers(&[
        busy("transcoding"),
        busy("box_busy"),
        (
            StatusCode::OK,
            json!({ "texts": [srt("Worth the long wait")] }),
        ),
    ]);
    assert_eq!(t.pass().await.indexed, 1);
    assert_eq!(t.asked.lock().unwrap().len(), 3);

    t.film(2, text_track()).await;
    t.answers(&[busy("no such thing")]);
    let report = t.pass().await;
    assert!(report.stopped.is_some());
    // Nothing is held against the file: it is tried again.
    t.answers(&[(
        StatusCode::OK,
        json!({ "texts": [srt("Second time lucky then")] }),
    )]);
    assert_eq!(t.pass().await.indexed, 1);
}

#[tokio::test]
async fn a_scan_or_a_film_being_streamed_holds_it_back() {
    let t = setup().await;
    t.film(1, text_track()).await;
    t.answers(&[(
        StatusCode::OK,
        json!({ "texts": [srt("Patience is a virtue")] }),
    )]);
    let permit = t
        .state
        .stream_semaphore
        .clone()
        .acquire_owned()
        .await
        .unwrap();
    t.state.scanning.store(true, Ordering::SeqCst);
    let (state, store) = (t.state.clone(), t.store.clone());
    let pass = tokio::spawn(async move { run_pass(&state, &store, PACING).await });
    tokio::time::sleep(Duration::from_millis(60)).await;
    t.state.scanning.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(t.asked.lock().unwrap().is_empty());
    drop(permit);
    assert_eq!(pass.await.unwrap().indexed, 1);
}

#[tokio::test]
async fn an_episode_answers_with_its_show_season_and_number() {
    let t = setup().await;
    t.film(1, json!([])).await;
    t.beside(1, "srt", "Previously, on this show");
    t.exec("DELETE FROM movies").await;
    t.exec("INSERT INTO shows (id, title, year, added_at, norm_title) VALUES (5, 'The Show', 1999, '', 'the show')")
        .await;
    t.exec(
        "INSERT INTO episodes (id, show_id, season, episode, title, file_id) \
         VALUES (31, 5, 2, 4, 'Part Two', 1), (30, 5, 2, 3, 'Part One', 1)",
    )
    .await;
    t.pass().await;
    let m = &t.find("previously on this show").await[0];
    assert_eq!(
        (m.kind, m.id, m.title.as_str()),
        ("episode", 30, "The Show")
    );
    assert_eq!(
        (m.season, m.episode, m.episode_title.as_deref()),
        (Some(2), Some(3), Some("Part One"))
    );
}
