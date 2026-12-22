# Where each fixture's shape comes from

Values are invented test data; field names, nesting and types are copied from
the code that produces the real response.

| Fixture | Rust source of the shape |
|---|---|
| `version.json` | `crates/gateway/src/app.rs` `version` (`Version`, `SchemaState::Level`) |
| `limits.json` | `crates/gateway/src/app.rs` `limits` (`Limits`, camelCase) |
| `link-start.json`, `link-poll-*.json` | `crates/auth/src/device_link.rs` (`Started`, `Authorized`, `Denied`, pending `json!`) |
| `me.json` | `crates/auth/src/lib.rs` `me`; user shape as in `tests/e2e/helpers/mockApi.ts` |
| `policy.json` | `crates/gateway/src/stores.rs` `Policy` (camelCase) |
| `devices-self.json`, `device-revoked.json` | `crates/auth/src/devices.rs` (`View`, `revoked`) |
| `movies.json`, `movie.json`, `shows.json`, `show.json` | `crates/media-core/src/models.rs` (`MovieRow`, `ShowRow`), `routes/library.rs` |
| `episodes.json` | `routes/library.rs` `EpisodeDetail` + nested `file_info` |
| `episode.json`, `episodes-search.json` | `models.rs` `EpisodeRow` |
| `watch.json`, `next-up.json` | `crates/media-core/src/routes/watch.rs` `get_watch`, `get_next_up` |
| `suggestions.json` | `crates/gateway/src/suggestions.rs` (`Item`, `ok`) |
| `playback-hls.json`, `playback-direct.json` | `crates/gateway/src/proxy/media.rs` `playback` |
| `subtitles.json` | `crates/media-core/src/routes/subtitles.rs` `list_subtitles` |
| `categories.json`, `live.json`, `epg-grid.json` | `src/lib/api/iptv.ts` DTOs, `crates/iptv/src/api.rs` |
| `live-grant.json` | `crates/iptv/src/streams.rs` `live_grant` |
| `dvr-list.json`, `dvr-scheduled.json` | `crates/iptv/src/dvr.rs`, `src/lib/api/dvr.ts` `DvrRecording` |
