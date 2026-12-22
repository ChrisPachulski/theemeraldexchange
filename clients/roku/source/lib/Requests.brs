' The request catalog: every HTTP request this channel can issue is built here
' and nowhere else. Components never write an "/api/..." literal; the contract
' test (contract/contract.test.mjs) checks that, and checks every builder's
' method + path against the routes declared in the Rust routers.
'
' A request is { id, method, path, query, auth, body, issuer }:
'   auth   "none"    public route, no credential sent
'          "bearer"  Authorization: Bearer <device token>
'          "stream"  the URL the server handed out already carries ?t=<token>
'   issuer "task"    sent by ApiTask (roUrlTransfer)
'          "video"   fetched by the Video node
'          "poster"  fetched by a Poster node (bearer via the node's HttpAgent)

function EE_Req(id as string, method as string, path as string, auth as string) as object
    return { id: id, method: method, path: path, query: [], auth: auth, body: invalid, issuer: "task" }
end function

' ---- bootstrap / auth ------------------------------------------------------

function EE_ReqVersion() as object
    return EE_Req("version", "GET", "/api/version", "none")
end function

function EE_ReqLimits() as object
    return EE_Req("limits", "GET", "/api/limits", "none")
end function

function EE_ReqLinkStart(deviceId as string, deviceName as string) as object
    r = EE_Req("link.start", "POST", "/api/auth/device/link/start", "none")
    r.body = { device_id: deviceId, device_name: deviceName, device_platform: "roku" }
    return r
end function

function EE_ReqLinkPoll(code as string, deviceId as string) as object
    r = EE_Req("link.poll", "POST", "/api/auth/device/link/poll", "none")
    r.body = { code: code, device_id: deviceId }
    return r
end function

function EE_ReqMe() as object
    return EE_Req("me", "GET", "/api/me", "bearer")
end function

function EE_ReqPolicy() as object
    return EE_Req("policy", "GET", "/api/policy", "bearer")
end function

function EE_ReqDevicesSelf() as object
    return EE_Req("devices.self", "GET", "/api/devices/self", "bearer")
end function

function EE_ReqRevokeDevice(jti as string) as object
    return EE_Req("devices.revoke", "DELETE", "/api/devices/self/" + EE_Encode(jti), "bearer")
end function

' ---- library ---------------------------------------------------------------

function EE_ReqList(id as string, path as string, q as dynamic, limit as integer, offset as integer) as object
    r = EE_Req(id, "GET", path, "bearer")
    r.query = [["q", q], ["limit", limit], ["offset", offset]]
    return r
end function

function EE_ReqMovies(q as dynamic, limit as integer, offset as integer) as object
    return EE_ReqList("media.movies", "/api/media/movies", q, limit, offset)
end function

function EE_ReqShows(q as dynamic, limit as integer, offset as integer) as object
    return EE_ReqList("media.shows", "/api/media/shows", q, limit, offset)
end function

function EE_ReqMovie(id as dynamic) as object
    return EE_Req("media.movie", "GET", "/api/media/movies/" + EE_Encode(id), "bearer")
end function

function EE_ReqShow(id as dynamic) as object
    return EE_Req("media.show", "GET", "/api/media/shows/" + EE_Encode(id), "bearer")
end function

function EE_ReqEpisodes(showId as dynamic) as object
    return EE_Req("media.episodes", "GET", "/api/media/shows/" + EE_Encode(showId) + "/episodes", "bearer")
end function

function EE_ReqEpisode(id as dynamic) as object
    return EE_Req("media.episode", "GET", "/api/media/episodes/" + EE_Encode(id), "bearer")
end function

function EE_ReqSearchEpisodes(q as string, limit as integer) as object
    r = EE_Req("media.episodes.search", "GET", "/api/media/episodes", "bearer")
    r.query = [["q", q], ["limit", limit]]
    return r
end function

function EE_ReqWatch() as object
    return EE_Req("media.watch", "GET", "/api/media/watch", "bearer")
end function

function EE_ReqNextUp() as object
    return EE_Req("media.nextup", "GET", "/api/media/watch/next-up", "bearer")
end function

function EE_ReqSaveWatch(body as object) as object
    r = EE_Req("media.watch.save", "POST", "/api/media/watch", "bearer")
    r.body = body
    return r
end function

function EE_ReqSuggestions(kind as string) as object
    k = "movie"
    if kind = "tv" then k = "tv"
    return EE_Req("suggestions", "GET", "/api/suggestions/" + k, "bearer")
end function

' ---- playback --------------------------------------------------------------

' kind: "movie" | "episode". caps: EE_BuildCaps(). startSecs > 0 bakes a resume
' offset into the transcode session; forceHls demands buffered delivery.
function EE_ReqPlayback(kind as string, id as dynamic, caps as object, startSecs as integer, forceHls as boolean) as object
    r = EE_Req("media.playback", "POST", "/api/media/playback/" + EE_Encode(kind) + "/" + EE_Encode(id), "bearer")
    body = {}
    body.Append(caps)
    if startSecs > 0 then body.start_secs = startSecs
    if forceHls then body.force_hls = true
    r.body = body
    return r
end function

function EE_ReqSubtitles(kind as string, id as dynamic) as object
    return EE_Req("media.subtitles", "GET", "/api/media/subtitles/" + EE_Encode(kind) + "/" + EE_Encode(id), "bearer")
end function

' A stored sidecar from the list above; its `url` is root-relative and already
' carries ?language=&source=. Downloaded by ApiTask (bearer) to tmp:/.
function EE_ReqSubtitleFile(url as string) as object
    r = EE_Req("media.subtitles.file", "GET", EE_PathOf(url), "bearer")
    r.rawQuery = EE_RawQueryOf(url)
    return r
end function

' Transcode-session keepalive / stop: absolute token-bearing URLs from the grant.
function EE_ReqHeartbeat(url as string) as object
    r = EE_Req("transcode.heartbeat", "POST", EE_PathOf(url), "stream")
    r.rawQuery = EE_RawQueryOf(url)
    return r
end function

function EE_ReqStop(url as string) as object
    r = EE_Req("transcode.stop", "POST", EE_PathOf(url), "stream")
    r.rawQuery = EE_RawQueryOf(url)
    return r
end function

' ---- live TV / DVR ---------------------------------------------------------

function EE_ReqIptvCategories() as object
    r = EE_Req("iptv.categories", "GET", "/api/iptv/categories", "bearer")
    r.query = [["kind", "live"]]
    return r
end function

function EE_ReqIptvLive(categoryId as dynamic, q as dynamic, limit as integer, offset as integer) as object
    r = EE_Req("iptv.live", "GET", "/api/iptv/live", "bearer")
    r.query = [["categoryId", categoryId], ["q", q], ["limit", limit], ["offset", offset]]
    return r
end function

function EE_ReqEpgGrid(fromIso as string, toIso as string, categoryId as dynamic, limit as integer) as object
    r = EE_Req("iptv.epg.grid", "GET", "/api/iptv/epg/grid", "bearer")
    r.query = [["from", fromIso], ["to", toIso], ["categoryId", categoryId], ["limit", limit]]
    return r
end function

' client=avplayer asks for the HLS remux (Roku cannot play a raw endless
' MPEG-TS byte stream; it can play HLS with TS segments).
function EE_ReqLiveGrant(streamId as dynamic) as object
    r = EE_Req("iptv.live.grant", "POST", "/api/iptv/stream/live/" + EE_Encode(streamId) + "/grant", "bearer")
    r.query = [["client", "avplayer"]]
    return r
end function

function EE_ReqReleaseLive(sessionId as string) as object
    return EE_Req("iptv.session.release", "DELETE", "/api/iptv/sessions/" + EE_Encode(sessionId), "bearer")
end function

function EE_ReqDvrList() as object
    return EE_Req("dvr.list", "GET", "/api/dvr/recordings", "bearer")
end function

' input: { channel_stream_id, channel_name, title, start_utc, stop_utc }
function EE_ReqDvrSchedule(input as object) as object
    r = EE_Req("dvr.schedule", "POST", "/api/dvr/recordings", "bearer")
    r.body = input
    return r
end function

' ---- URLs fetched by SceneGraph nodes (not ApiTask) -------------------------

function EE_ReqNodeFetch(id as string, issuer as string, auth as string, url as string) as object
    r = EE_Req(id, "GET", EE_PathOf(url), auth)
    r.rawQuery = EE_RawQueryOf(url)
    r.issuer = issuer
    return r
end function

' ---- plumbing --------------------------------------------------------------

function EE_RawQueryOf(url as string) as string
    q = Instr(1, url, "?")
    if q = 0 then return ""
    return Mid(url, q)
end function

' Full URL for a request against the configured origin.
function EE_RequestUrl(base as string, req as object) as string
    if req.rawQuery <> invalid and req.rawQuery <> "" then return base + req.path + req.rawQuery
    return base + req.path + EE_Query(req.query)
end function

' Headers ApiTask sends. A bearer request carries the token and nothing a
' browser would (no Cookie, no Origin): the server's CSRF gate treats a
' cookie-less Bearer call, and a cookie-less/origin-less link bootstrap, as
' native. "none" and "stream" requests carry no credential header at all.
function EE_RequestHeaders(req as object, token as string) as object
    h = { "Accept": "application/json" }
    if req.auth = "bearer" and token <> "" then h["Authorization"] = "Bearer " + token
    if req.body <> invalid then h["Content-Type"] = "application/json"
    return h
end function

' One sample of every request, for requests.json and the contract test.
function EE_AllRequests() as object
    base = "https://server.invalid"
    facts = { hevc: false, ac3: false, eac3: false, uhd: false, altAudio: true }
    grant = "/api/transcode/session/s9"
    return [
        EE_ReqVersion(),
        EE_ReqLimits(),
        EE_ReqLinkStart("roku-device-id", "Living Room Roku"),
        EE_ReqLinkPoll("ABCDEFGH", "roku-device-id"),
        EE_ReqMe(),
        EE_ReqPolicy(),
        EE_ReqDevicesSelf(),
        EE_ReqRevokeDevice("jti-1"),
        EE_ReqMovies("", 200, 0),
        EE_ReqMovies("heat", 50, 0),
        EE_ReqShows("", 200, 0),
        EE_ReqMovie(7),
        EE_ReqShow(3),
        EE_ReqEpisodes(3),
        EE_ReqEpisode(31),
        EE_ReqSearchEpisodes("pilot", 30),
        EE_ReqWatch(),
        EE_ReqNextUp(),
        EE_ReqSaveWatch(EE_WatchBody("episode", 31, 120, 1500, false)),
        EE_ReqSuggestions("movie"),
        EE_ReqSuggestions("tv"),
        EE_ReqPlayback("movie", 7, EE_BuildCaps(facts), 0, false),
        EE_ReqPlayback("episode", 31, EE_BuildCaps(facts), 120, true),
        EE_ReqSubtitles("movie", 7),
        EE_ReqSubtitleFile("/api/media/subtitles/movie/7/file?language=en&source=opensubtitles"),
        EE_ReqHeartbeat(base + grant + "/heartbeat?t=tok"),
        EE_ReqStop(base + grant + "/stop?t=tok"),
        EE_ReqIptvCategories(),
        EE_ReqIptvLive(invalid, "", 200, 0),
        EE_ReqEpgGrid("2026-01-01T00:00:00Z", "2026-01-01T03:00:00Z", 5, 60),
        EE_ReqLiveGrant(101),
        EE_ReqReleaseLive("live:101:plex:1:uuid"),
        EE_ReqDvrList(),
        EE_ReqDvrSchedule({ channel_stream_id: 101, channel_name: "One", title: "News", start_utc: "2026-01-01T01:00:00Z", stop_utc: "2026-01-01T02:00:00Z" }),
        EE_ReqNodeFetch("node.hls.manifest", "video", "stream", base + grant + "/index.m3u8?t=tok"),
        EE_ReqNodeFetch("node.hls.audio_master", "video", "stream", base + grant + "/master.m3u8?t=tok"),
        EE_ReqNodeFetch("node.hls.segment", "video", "stream", base + grant + "/seg_00001.ts?t=tok"),
        EE_ReqNodeFetch("node.hls.subtitle", "video", "stream", base + grant + "/subtitles.vtt?t=tok"),
        EE_ReqNodeFetch("node.direct", "video", "stream", base + "/api/media/stream/movie/7?t=tok"),
        EE_ReqNodeFetch("node.live.manifest", "video", "stream", base + "/api/iptv/stream/live/101/remux/index.m3u8?t=tok"),
        EE_ReqNodeFetch("node.live.segment", "video", "stream", base + "/api/iptv/stream/live/101/remux/seg?t=tok&n=1"),
        EE_ReqNodeFetch("node.poster", "poster", "bearer", base + EE_TmdbImagePath("/abc123.jpg", 342))
    ]
end function
