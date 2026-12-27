# Where each fixture's shape comes from

These invented responses model the fields the channel uses. Some omit fields
present on the wire. The [mock server](../mock-server.mjs) maps routes to
fixtures. The [contract tests](../contract.test.mjs) check method and path
against the [gateway policy](../../../../crates/gateway/tests/security_matrix/policy.json)
and replay requests locally. They do not compare live response bodies.

| Fixture | Source of the shape |
|---|---|
| `version.json` | `crates/gateway/src/app.rs` `version` (`Version`, `SchemaState::Level`) |
| `limits.json` | `crates/gateway/src/app.rs` `limits` (`Limits`, camelCase) |
| `link-start.json`, `link-poll-*.json` | `crates/auth/src/device_link.rs` (`Started`, `Authorized`, `Denied`, pending `json!`) |
| `me.json` | `crates/auth/src/lib.rs` `me`; user shape as in `tests/e2e/helpers/mockApi.ts` |
| `policy.json` | `crates/gateway/src/stores.rs` `Policy` (camelCase) |
| `devices-self.json`, `device-revoked.json` | `crates/auth/src/devices.rs` (`View`, `revoked`) |
| `movies.json`, `movie.json`, `shows.json`, `show.json` | `crates/media-core/src/models.rs` (`MovieRow`, `ShowRow`), `routes/library.rs` |
| `episodes.json` | `crates/media-core/src/routes/library.rs` `EpisodeDetail` + nested `file_info` |
| `episode.json`, `episodes-search.json` | `crates/media-core/src/models.rs` `EpisodeRow` |
| `watch.json`, `next-up.json` | `crates/media-core/src/routes/watch.rs` `get_watch`, `get_next_up` |
| `ok.json` | Minimal success reply reused by `mock-server.mjs` for watch saves, transcoder heartbeat and stop, and IPTV session deletion. The real `post_watch` also returns `watched_at` or `ignored`. |
| `suggestions.json` | `crates/gateway/src/suggestions.rs` (`Item`, `ok`) |
| `playback-hls.json`, `playback-direct.json` | `crates/gateway/src/proxy/media.rs` `playback` |
| `subtitles.json` | `crates/media-core/src/routes/subtitles.rs` `list_subtitles` |
| `categories.json`, `live.json`, `epg-grid.json` | `src/lib/api/iptv.ts` DTOs, `crates/iptv/src/api.rs` |
| `live-grant.json` | `crates/iptv/src/streams.rs` `live_grant` |
| `dvr-list.json`, `dvr-scheduled.json` | `crates/iptv/src/dvr.rs`, `src/lib/api/dvr.ts` `DvrRecording` |
