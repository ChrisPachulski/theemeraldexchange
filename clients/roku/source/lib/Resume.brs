' Resume, progress and seek maths. Mirrors the web player
' (src/components/media/playbackSession.ts, MediaControls.tsx) so a title
' started on one client resumes identically on the other.

function EE_CompleteTailSecs() as integer
    return 30
end function

' Finished = inside the last 30 s (or last 10% of a short title), or >= 95%.
function EE_IsComplete(position as dynamic, dur as dynamic) as boolean
    if position = invalid or dur = invalid then return false
    if dur <= 0 then return false
    tail = EE_CompleteTailSecs()
    if dur * 0.1 < tail then tail = dur * 0.1
    return position >= dur - tail or position / dur >= 0.95
end function

' Where Play starts for a title with this watch row (or invalid): the saved
' position, or 0 when there is none, it is finished, or it is barely started.
function EE_ResumeStart(row as dynamic) as integer
    if type(row) <> "roAssociativeArray" then return 0
    if row.completed = true then return 0
    position = EE_Num(row.positionSecs, 0)
    if position < 5 then return 0
    if EE_IsComplete(position, row.durationSecs) then return 0
    return position
end function

' An HLS transcode session's clock starts at its baked resume offset, so the
' title position is offset + player position and the title duration is the
' grant's, not the (growing) playlist's. Progressive files are 1:1.
function EE_AbsoluteProgress(delivery as string, grantDuration as dynamic, offsetSecs as integer, playerPos as dynamic, playerDur as dynamic) as object
    isHls = (delivery = "hls")
    offset = 0
    if isHls then offset = offsetSecs
    p = 0
    if playerPos <> invalid then p = playerPos
    position = offset + p
    dur = grantDuration
    if not isHls
        dur = playerDur
        if dur = invalid or dur <= 0 then dur = grantDuration
    end if
    return { position: position, dur: dur, completed: EE_IsComplete(position, dur) }
end function

' POST /api/media/watch body.
function EE_WatchBody(kind as string, id as dynamic, position as dynamic, dur as dynamic, completed as boolean) as object
    p = 0
    if position <> invalid and position > 0 then p = Int(position)
    body = { media_kind: kind, media_id: id, position_secs: p, completed: completed }
    if dur <> invalid and dur > 0 then body.duration_secs = Int(dur)
    return body
end function

' A seek to `target` (title seconds). Inside what this session holds -> a
' player seek in session time; before the session's floor, or past what the
' transcoder has produced so far (+5 s grace) -> a fresh grant at the target.
' edgeSecs: session-relative end of the produced playlist, or invalid.
function EE_PlanSeek(target as dynamic, offsetSecs as integer, edgeSecs as dynamic, duration as dynamic) as object
    t = target
    if t < 0 then t = 0
    if duration <> invalid and duration > 0 and t > duration - 2 then t = duration - 2
    if t < 0 then t = 0
    if t < offsetSecs then return { kind: "regrant", secs: Int(t) }
    sessionSecs = t - offsetSecs
    if edgeSecs <> invalid and sessionSecs > edgeSecs + 5 then return { kind: "regrant", secs: Int(t) }
    return { kind: "player", secs: sessionSecs }
end function

' Remote scrubbing: step size grows while left/right is held or repeated.
function EE_SeekStep(repeatCount as integer) as integer
    if repeatCount < 4 then return 10
    if repeatCount < 10 then return 30
    if repeatCount < 20 then return 60
    return 180
end function

' The episode after `currentId` in season/episode order. Specials (season 0)
' are only followed by specials; a regular run never falls into them.
function EE_NextEpisode(episodes as dynamic, currentId as dynamic) as dynamic
    if episodes = invalid then return invalid
    current = invalid
    for each e in episodes
        if EE_Str(e.id) = EE_Str(currentId) then current = e
    end for
    if current = invalid then return invalid
    best = invalid
    for each e in episodes
        after = e.season > current.season or (e.season = current.season and e.episode > current.episode)
        sameRun = (e.season = 0) = (current.season = 0)
        if after and sameRun
            if best = invalid
                best = e
            else if e.season < best.season or (e.season = best.season and e.episode < best.episode)
                best = e
            end if
        end if
    end for
    return best
end function

' 3725 -> "1:02:05"; 65 -> "1:05".
function EE_FormatTime(secs as dynamic) as string
    if secs = invalid or secs < 0 then return "0:00"
    total = Int(secs)
    h = total \ 3600
    mins = (total mod 3600) \ 60
    s = total mod 60
    ss = s.ToStr()
    if s < 10 then ss = "0" + ss
    if h > 0
        mm = mins.ToStr()
        if mins < 10 then mm = "0" + mm
        return h.ToStr() + ":" + mm + ":" + ss
    end if
    return mins.ToStr() + ":" + ss
end function

' 0..1 for a progress bar.
function EE_ProgressFraction(position as dynamic, dur as dynamic) as float
    if position = invalid or dur = invalid or dur <= 0 then return 0.0
    f = position / dur
    if f < 0 then return 0.0
    if f > 1 then return 1.0
    return f
end function
