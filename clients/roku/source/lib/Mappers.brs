' Server JSON -> plain item records, and item records -> ContentNode field
' sets. Pure associative arrays in and out; the screens turn the field sets
' into ContentNodes (EE_ContentNode in components/lib/SG.brs).
'
' Field names on the wire are exactly what the Rust handlers emit:
'   media-core rows are snake_case (crates/media-core/src/models.rs),
'   the playback grant is camelCase (crates/gateway/src/proxy/media.rs),
'   IPTV rows are snake_case (crates/iptv), suggestions are camelCase.

function EE_Items(json as dynamic) as object
    if type(json) = "roAssociativeArray" and type(json.items) = "roArray" then return json.items
    if type(json) = "roArray" then return json
    return []
end function

function EE_MapMovie(r as object) as object
    return {
        kind: "movie", id: r.id, title: EE_Str(r.title), year: r.year, overview: EE_Str(r.overview),
        posterPath: EE_Str(r.poster_path), rating: EE_Str(r.content_rating),
        addedAt: EE_Str(r.added_at), tmdbId: r.tmdb_id
    }
end function

function EE_MapShow(r as object) as object
    item = EE_MapMovie(r)
    item.kind = "show"
    return item
end function

function EE_MapList(json as dynamic, kind as string) as object
    out = []
    for each r in EE_Items(json)
        if type(r) = "roAssociativeArray" and r.id <> invalid
            if kind = "show" then out.Push(EE_MapShow(r)) else out.Push(EE_MapMovie(r))
        end if
    end for
    return out
end function

' GET /shows/{id}/episodes item: the episode row plus a nested file_info.
function EE_MapEpisode(r as object) as object
    e = {
        kind: "episode", id: r.id, showId: r.show_id, season: EE_Num(r.season, 0), episode: EE_Num(r.episode, 0),
        title: EE_Str(r.title), airDate: EE_Str(r.air_date), durationSecs: invalid, audio: [], subtitles: [], videoHeight: invalid
    }
    if e.title = "" then e.title = "Episode " + e.episode.ToStr()
    fi = r.file_info
    if type(fi) = "roAssociativeArray"
        e.durationSecs = fi.duration_secs
        e.videoHeight = fi.video_height
        if type(fi.audio) = "roArray" then e.audio = fi.audio
        if type(fi.subtitles) = "roArray" then e.subtitles = fi.subtitles
    end if
    return e
end function

function EE_MapEpisodes(json as dynamic) as object
    out = []
    for each r in EE_Items(json)
        if type(r) = "roAssociativeArray" and r.id <> invalid then out.Push(EE_MapEpisode(r))
    end for
    return out
end function

' Episodes -> [{ season, label, episodes }] in season order, specials last.
function EE_Seasons(episodes as object) as object
    bySeason = {}
    order = []
    for each e in episodes
        key = e.season.ToStr()
        if bySeason[key] = invalid
            bySeason[key] = []
            order.Push(e.season)
        end if
        bySeason[key].Push(e)
    end for
    order.Sort()
    out = []
    specials = invalid
    for each n in order
        label = "Season " + n.ToStr()
        if n = 0 then label = "Specials"
        eps = bySeason[n.ToStr()]
        eps.SortBy("episode")
        entry = { season: n, label: label, episodes: eps }
        if n = 0 then specials = entry else out.Push(entry)
    end for
    if specials <> invalid then out.Push(specials)
    return out
end function

' GET /watch and /watch/next-up rows.
function EE_MapWatchRow(r as object) as object
    completed = false
    if r.completed <> invalid
        if type(r.completed) = "Boolean" or type(r.completed) = "roBoolean" then completed = r.completed else completed = (r.completed <> 0)
    end if
    return {
        kind: EE_Str(r.media_kind), id: r.media_id, positionSecs: EE_Num(r.position_secs, 0),
        durationSecs: r.duration_secs, watchedAt: EE_Str(r.watched_at), completed: completed,
        title: EE_Str(r.title), showTitle: EE_Str(r.show_title), showId: r.show_id,
        posterPath: EE_Str(r.poster_path), season: r.season, episode: r.episode
    }
end function

function EE_MapWatchRows(json as dynamic) as object
    out = []
    for each r in EE_Items(json)
        if type(r) = "roAssociativeArray" and r.media_id <> invalid then out.Push(EE_MapWatchRow(r))
    end for
    return out
end function

' In-progress movies/episodes, newest first, one card per show, capped.
' Same rule as the web Home (src/components/home/shelves.ts continueWatching).
function EE_ContinueWatching(rows as object, cap as integer) as object
    eligible = []
    for each r in rows
        if (r.kind = "movie" or r.kind = "episode") and not r.completed and r.positionSecs > 0 then eligible.Push(r)
    end for
    eligible = EE_TopDesc(eligible, "watchedAt", 500)
    seen = {}
    out = []
    for each r in eligible
        keep = true
        if r.kind = "episode" and r.showId <> invalid
            key = EE_Str(r.showId)
            if seen[key] <> invalid then keep = false
            seen[key] = true
        end if
        if keep and out.Count() < cap then out.Push(r)
    end for
    return out
end function

' The `cap` largest items by a string field, largest first; ties keep their
' incoming order. Bounded insertion, so a whole library costs O(n * cap).
function EE_TopDesc(items as object, field as string, cap as integer) as object
    out = []
    for each item in items
        key = EE_Str(item[field])
        i = out.Count()
        while i > 0 and EE_Str(out[i - 1][field]) < key
            i = i - 1
        end while
        if i < cap
            tail = []
            while out.Count() > i
                tail.Unshift(out.Pop())
            end while
            out.Push(item)
            out.Append(tail)
            if out.Count() > cap then out.Pop()
        end if
    end for
    return out
end function

' The saved row for one title, or invalid.
function EE_FindWatch(rows as dynamic, kind as string, id as dynamic) as dynamic
    if rows = invalid then return invalid
    for each r in rows
        if r.kind = kind and EE_Str(r.id) = EE_Str(id) then return r
    end for
    return invalid
end function

' The episode Play should start for a show: the newest in-progress episode,
' else the first unfinished regular episode, else the first regular episode.
function EE_ContinueEpisode(episodes as object, rows as dynamic) as dynamic
    if episodes.Count() = 0 then return invalid
    best = invalid
    bestAt = ""
    firstUnfinished = invalid
    firstRegular = invalid
    for each e in episodes
        w = EE_FindWatch(rows, "episode", e.id)
        if e.season > 0
            if firstRegular = invalid then firstRegular = e
            done = false
            if w <> invalid then done = w.completed
            if firstUnfinished = invalid and not done then firstUnfinished = e
        end if
        if w <> invalid
            if not w.completed and w.positionSecs > 0 and w.watchedAt > bestAt
                best = e
                bestAt = w.watchedAt
            end if
        end if
    end for
    if best <> invalid then return best
    if firstUnfinished <> invalid then return firstUnfinished
    if firstRegular <> invalid then return firstRegular
    return episodes[0]
end function

' Library items newest first by added_at (ISO strings sort lexically).
function EE_RecentlyAdded(items as object, cap as integer) as object
    return EE_TopDesc(items, "addedAt", cap)
end function

' GET /api/suggestions/{kind}: { source, items: [{ id (TMDB), title, posterPath, overview, year }] }.
' The server recommends titles the household does not have yet. A pick that
' is in the library (matched by TMDB id) becomes that playable item; the rest
' are kind "pick": shown, never played, with a note to request it on the web.
function EE_MapSuggestions(json as dynamic, library as object) as object
    byTmdb = {}
    for each item in library
        if item.tmdbId <> invalid then byTmdb[EE_Str(item.tmdbId)] = item
    end for
    out = []
    for each s in EE_Items(json)
        if type(s) = "roAssociativeArray" and s.id <> invalid
            hit = byTmdb[EE_Str(s.id)]
            if hit <> invalid
                out.Push(hit)
            else
                out.Push({ kind: "pick", id: s.id, title: EE_Str(s.title), year: s.year, overview: EE_Str(s.overview), posterPath: EE_Str(s.posterPath) })
            end if
        end if
    end for
    return out
end function

' POST /api/media/playback grant -> absolute URLs.
function EE_MapGrant(json as dynamic, base as string) as dynamic
    if type(json) <> "roAssociativeArray" then return invalid
    delivery = EE_Str(json.delivery)
    url = EE_Absolutize(base, json.url)
    if url = "" or (delivery <> "hls" and delivery <> "progressive") then return invalid
    g = {
        delivery: delivery, url: url, durationSecs: json.durationSecs,
        heartbeatUrl: EE_Absolutize(base, json.heartbeatUrl), stopUrl: EE_Absolutize(base, json.stopUrl),
        sessionId: EE_Str(json.sessionId), subtitle: invalid
    }
    sub_ = json.subtitle
    if type(sub_) = "roAssociativeArray" and EE_Str(sub_.url) <> ""
        g.subtitle = { url: EE_Absolutize(base, sub_.url), language: EE_Str(sub_.language), forced: sub_.forced = true }
    end if
    return g
end function

' POST /api/iptv/stream/live/{id}/grant?client=avplayer -> { url, delivery, sessionId }.
function EE_MapLiveGrant(json as dynamic, base as string) as dynamic
    if type(json) <> "roAssociativeArray" then return invalid
    url = EE_Absolutize(base, json.url)
    if url = "" or EE_Str(json.delivery) <> "hls" then return invalid
    return { delivery: "hls", url: url, sessionId: EE_Str(json.sessionId) }
end function

' GET /subtitles/{kind}/{id}: { items: [{ language, source, url }], can_download }.
function EE_MapSubtitleList(json as dynamic) as object
    out = []
    for each s in EE_Items(json)
        if type(s) = "roAssociativeArray" and EE_Str(s.url) <> ""
            out.Push({ language: EE_Str(s.language), source: EE_Str(s.source), url: EE_Str(s.url) })
        end if
    end for
    return out
end function

function EE_MapChannel(r as object) as object
    return {
        kind: "live", streamId: r.stream_id, num: EE_Num(r.num, 0), name: EE_Str(r.name),
        icon: EE_Str(r.stream_icon), categoryId: r.category_id, programmes: r.programmes
    }
end function

' GET /api/iptv/live is paged ({ items, total, limit, offset }); /epg/grid is a bare array.
function EE_MapChannels(json as dynamic) as object
    out = []
    for each r in EE_Items(json)
        if type(r) = "roAssociativeArray" and r.stream_id <> invalid then out.Push(EE_MapChannel(r))
    end for
    return out
end function

function EE_MapCategories(json as dynamic) as object
    out = []
    for each r in EE_Items(json)
        if type(r) = "roAssociativeArray" and r.category_id <> invalid then out.Push({ id: r.category_id, name: EE_Str(r.name) })
    end for
    return out
end function

' ---- item -> ContentNode fields ---------------------------------------------

function EE_EpisodeLabel(season as dynamic, episode as dynamic) as string
    if season = invalid or episode = invalid then return ""
    return "S" + EE_Str(season) + " · E" + EE_Str(episode)
end function

' Poster-card fields for a library item or a watch row. `eeKind`/`eeId` carry
' the routing identity; everything else is a stock ContentNode field.
function EE_CardFields(item as object, base as string) as object
    title = item.title
    line2 = ""
    id = item.id
    kind = item.kind
    if kind = "episode" and item.showTitle <> invalid
        if item.showTitle <> "" then title = item.showTitle
        line2 = EE_EpisodeLabel(item.season, item.episode)
    else if item.year <> invalid
        line2 = EE_Str(item.year)
    end if
    if title = "" then title = "Untitled"
    fields = {
        title: title, shortDescriptionLine1: title, shortDescriptionLine2: line2,
        description: EE_Str(item.overview), hdPosterUrl: EE_PosterUrl(base, item.posterPath, 342),
        id: kind + ":" + EE_Str(id), eeKind: kind, eeId: EE_Str(id), eeProgress: 0.0
    }
    if item.positionSecs <> invalid then fields.eeProgress = EE_ProgressFraction(item.positionSecs, item.durationSecs)
    if item.rating <> invalid and item.rating <> "" then fields.rating = item.rating
    return fields
end function

function EE_CardFieldsList(items as object, base as string) as object
    out = []
    for each item in items
        out.Push(EE_CardFields(item, base))
    end for
    return out
end function

function EE_EpisodeFields(e as object, watch as dynamic) as object
    line2 = EE_EpisodeLabel(e.season, e.episode)
    if e.durationSecs <> invalid then line2 = line2 + "  ·  " + (Int(e.durationSecs / 60)).ToStr() + " min"
    fields = {
        title: e.title, shortDescriptionLine1: e.title, shortDescriptionLine2: line2,
        id: "episode:" + EE_Str(e.id), eeKind: "episode", eeId: EE_Str(e.id), eeProgress: 0.0, eeWatched: false
    }
    if type(watch) = "roAssociativeArray"
        fields.eeWatched = watch.completed
        if not watch.completed then fields.eeProgress = EE_ProgressFraction(watch.positionSecs, watch.durationSecs)
    end if
    return fields
end function

function EE_ChannelFields(c as object) as object
    title = c.name
    if c.num > 0 then title = c.num.ToStr() + "  " + c.name
    return { title: title, id: "live:" + EE_Str(c.streamId), eeKind: "live", eeId: EE_Str(c.streamId), hdPosterUrl: c.icon }
end function

' A member-readable line for a failed call.
function EE_ErrorMessage(status as integer, json as dynamic) as string
    code = EE_ErrorCode(json, "")
    if status <= 0 then return "Can't reach the server. Check the network and try again."
    if code = "rating_blocked" then return "Your profile's rating limit blocks this title."
    if code = "iptv_concurrency_limit" then return "All live streams are in use. Stop one and try again."
    if code = "source_unavailable" then return "Live TV is unavailable right now."
    if code = "channel_offline_upstream" then return "Channel offline. Try another channel."
    if code = "transcoder_unavailable" then return "The server is busy preparing other streams. Try again in a moment."
    if code = "channel_overlap" then return "The recorder reported a scheduling conflict."
    if code = "already_ended" then return "This programme has already ended."
    if status = 401 then return "This device was signed out. Link it again."
    if status = 403 then return "Your account doesn't have access to this."
    if status = 404 then return "That isn't on the server any more."
    if status = 429 then return "Too many requests. Wait a moment and try again."
    return "The server couldn't do that (" + status.ToStr() + "). Try again."
end function

' What to do when a channel's video fails. The Video node keeps no response
' body, so the player asks for the playlist itself and this reads the answer:
'   "fail"  show message and leave
'   "wait"  the server is still opening the channel: ask again shortly
'   "play"  the playlist is there: start the video again
' tries counts the times this failure was already looked into.
function EE_LiveVerdict(status as integer, json as dynamic, tries as integer) as object
    code = EE_ErrorCode(json, "")
    refused = code = "channel_offline_upstream" or (status >= 400 and status < 500)
    if refused then return { go: "fail", message: EE_ErrorMessage(status, json) }
    if tries >= 5 then return { go: "fail", message: "The channel stopped sending video." }
    if status >= 200 and status < 300 then return { go: "play", message: "" }
    return { go: "wait", message: "" }
end function

' 401 with the bearer rejected: the device token is revoked or expired.
function EE_IsSignedOut(status as integer, json as dynamic) as boolean
    return status = 401
end function
