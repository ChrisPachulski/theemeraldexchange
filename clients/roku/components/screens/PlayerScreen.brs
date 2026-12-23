' Playback through Roku's Video node.
' params: { kind: "movie" | "episode" | "live", id, startSecs, title }
'   startSecs  -1 or absent = resume from the server's saved position, 0 = from
'              the beginning, n = at n seconds.
'
' Library titles: POST /api/media/playback/{kind}/{id} with this device's caps
' (source/lib/Caps.brs). The server answers either a direct-play URL (MP4) or
' an HLS transcode session whose clock starts at the requested offset, so:
'   title position = session offset + player position      (Resume.brs)
'   a seek outside what the session holds = a new grant    (EE_PlanSeek)
' exactly as the web player does. Transport is drawn here (enableUI=false)
' because the Video node's own bar would show session time, not title time.
'
' Live: POST /api/iptv/stream/live/{id}/grant?client=avplayer -> HLS remux.
sub init()
    m.video = m.top.findNode("video")
    m.spinner = m.top.findNode("spinner")
    m.overlay = m.top.findNode("overlay")
    m.menu = m.top.findNode("menu")
    m.menuList = m.top.findNode("menuList")
    m.beat = m.top.findNode("beat")
    m.ui = m.top.findNode("ui")
    m.subWait = m.top.findNode("subWait")
    m.liveWait = m.top.findNode("liveWait")
    m.fill = m.top.findNode("fill")
    m.knob = m.top.findNode("knob")

    m.top.observeField("params", "onParams")
    m.top.observeField("active", "onActive")
    m.top.observeField("focusedChild", "onFocus")
    m.video.observeField("state", "onVideoState")
    m.video.observeField("position", "onPosition")
    m.beat.observeField("fire", "onBeat")
    m.ui.observeField("fire", "onUiTick")
    m.subWait.observeField("fire", "startVideo")
    m.liveWait.observeField("fire", "lookIntoChannel")
    m.menuList.observeField("itemSelected", "onMenuSelect")

    m.kind = ""
    m.id = ""
    m.grant = invalid
    m.offset = 0
    m.duration = invalid
    m.started = false
    m.episodes = []
    m.storedSubs = []
    m.subTracks = []
    m.subPending = 0
    m.altAudio = EE_RegRead("altAudio") <> "off"
    m.retriedPlain = false
    m.scrubbing = false
    m.scrubTarget = 0
    m.scrubRepeat = 0
    m.scrubIdle = 0
    m.overlayTtl = 0
    m.menuMode = ""
    m.menuItems = []
    m.closed = false
    m.liveSession = ""
    m.liveTries = 0
    m.liveSteady = 0
    m.captionsOn = false
    m.wantSubtitle = invalid
    m.firstFrame = false
    m.pendingStart = 0
    m.grantSeq = 0
end sub

sub onFocus()
    if m.top.hasFocus() and m.menu.visible then m.menuList.setFocus(true)
end sub

' ---- start -----------------------------------------------------------------

sub onParams()
    p = m.top.params
    m.kind = p.kind
    m.id = EE_Str(p.id)
    m.top.findNode("title").text = EE_Str(p.title)
    m.spinner.text = "Preparing ..."
    m.ui.control = "start"
    if m.kind = "live"
        m.top.findNode("hint").text = "OK  pause      Back  stop"
        m.grantSeq = m.grantSeq + 1
        EE_Send(EE_ReqLiveGrant(m.id), "onLiveGrant", m.grantSeq.ToStr())
        return
    end if
    m.top.findNode("hint").text = "OK  play / pause      Left / Right  seek      Down  audio, subtitles and more"
    loadTitle()
    start = p.startSecs
    if start = invalid then start = -1
    if start < 0
        EE_Send(EE_ReqWatch(), "onWatchForResume")
    else
        requestGrant(start)
    end if
end sub

sub loadTitle()
    EE_Send(EE_ReqSubtitles(m.kind, m.id), "onStoredSubs", m.id)
    if m.kind = "movie"
        EE_Send(EE_ReqMovie(m.id), "onMovie", m.id)
    else
        EE_Send(EE_ReqEpisode(m.id), "onEpisode", m.id)
    end if
end sub

sub onMovie(event as object)
    resp = event.getData()
    if resp.ok and resp.tag = m.id and type(resp.json) = "roAssociativeArray" then m.top.findNode("title").text = EE_Str(resp.json.title)
end sub

sub onEpisode(event as object)
    resp = event.getData()
    if not resp.ok or resp.tag <> m.id or type(resp.json) <> "roAssociativeArray" then return
    e = EE_MapEpisode(resp.json)
    showEpisode(e)
    if m.episodes.Count() = 0 then EE_Send(EE_ReqEpisodes(e.showId), "onEpisodeList")
end sub

sub onEpisodeList(event as object)
    resp = event.getData()
    if resp.ok then m.episodes = EE_MapEpisodes(resp.json)
end sub

sub showEpisode(e as object)
    m.top.findNode("title").text = e.title
    m.top.findNode("subtitle").text = EE_EpisodeLabel(e.season, e.episode)
end sub

sub onStoredSubs(event as object)
    resp = event.getData()
    if resp.ok and resp.tag = m.id then m.storedSubs = EE_MapSubtitleList(resp.json)
end sub

sub onWatchForResume(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    start = 0
    if resp.ok then start = EE_ResumeStart(EE_FindWatch(EE_MapWatchRows(resp.json), m.kind, m.id))
    requestGrant(start)
end sub

sub requestGrant(startSecs as integer)
    m.started = false
    m.pendingStart = startSecs
    m.spinner.text = "Preparing ..."
    facts = EE_DeviceFacts()
    facts.altAudio = m.altAudio
    m.grantSeq = m.grantSeq + 1
    EE_Send(EE_ReqPlayback(m.kind, m.id, EE_BuildCaps(facts), startSecs, false), "onGrant", m.grantSeq.ToStr())
end sub

sub onGrant(event as object)
    resp = event.getData()
    if m.closed or resp.tag <> m.grantSeq.ToStr() then return
    if EE_SignedOut(resp) then return
    grant = invalid
    if resp.ok then grant = EE_MapGrant(resp.json, EE_Session().baseUrl)
    if grant = invalid
        fail(EE_ErrorMessage(resp.status, resp.json))
        return
    end if
    m.grant = grant
    m.duration = grant.durationSecs
    m.offset = 0
    if grant.delivery = "hls" then m.offset = m.pendingStart
    prepareSubtitles()
end sub

sub onLiveGrant(event as object)
    resp = event.getData()
    if m.closed then return
    if EE_SignedOut(resp) then return
    grant = invalid
    if resp.ok then grant = EE_MapLiveGrant(resp.json, EE_Session().baseUrl)
    if grant = invalid
        fail(EE_ErrorMessage(resp.status, resp.json))
        return
    end if
    m.grant = grant
    m.liveSession = grant.sessionId
    m.subTracks = []
    startVideo()
end sub

' ---- subtitles -------------------------------------------------------------
' The session's own sidecar plays straight from its token URL when the session
' starts at 0. Anything else (an offset session, whose clock is not the
' title's; or a stored sidecar, which needs the bearer) is downloaded,
' re-timed by the offset, and handed to the Video node as a tmp:/ file. Play
' waits at most 3 s for those downloads.

sub prepareSubtitles()
    m.subTracks = []
    m.subPending = 0
    g = m.grant
    n = 0
    if g.subtitle <> invalid
        if m.offset = 0
            m.subTracks.Push({ TrackName: g.subtitle.url, Language: EE_Lang3(g.subtitle.language), Description: EE_LangName(g.subtitle.language) })
        else
            fetchSubtitle(EE_ReqNodeFetch("node.hls.subtitle", "task", "stream", g.subtitle.url), n, g.subtitle.language, "")
            n = n + 1
        end if
    end if
    for each s in m.storedSubs
        if n < 6
            fetchSubtitle(EE_ReqSubtitleFile(s.url), n, s.language, " (downloaded)")
            n = n + 1
        end if
    end for
    if m.subPending = 0
        startVideo()
    else
        m.subWait.control = "start"
    end if
end sub

sub fetchSubtitle(req as object, n as integer, language as string, suffix as string)
    m.subPending = m.subPending + 1
    path = "tmp:/ee_sub_" + m.grantSeq.ToStr() + "_" + n.ToStr() + ".vtt"
    tag = m.grantSeq.ToStr() + "|" + EE_Lang3(language) + "|" + EE_LangName(language) + suffix
    EE_SendTo(req, "onSubtitleFile", tag, path, m.offset)
end sub

sub onSubtitleFile(event as object)
    resp = event.getData()
    parts = resp.tag.Split("|")
    if parts.Count() < 3 or parts[0] <> m.grantSeq.ToStr() or m.started then return
    if resp.saved <> "" then m.subTracks.Push({ TrackName: resp.saved, Language: parts[1], Description: parts[2] })
    m.subPending = m.subPending - 1
    if m.subPending = 0
        m.subWait.control = "stop"
        startVideo()
    end if
end sub

' ---- video -----------------------------------------------------------------

sub startVideo()
    if m.closed or m.grant = invalid or m.started then return
    m.started = true
    m.firstFrame = false
    g = m.grant
    content = CreateObject("roSGNode", "ContentNode")
    content.url = g.url
    content.title = m.top.findNode("title").text
    if g.delivery = "hls"
        content.streamFormat = "hls"
    else
        content.streamFormat = "mp4"
        if m.pendingStart > 0 then content.playStart = m.pendingStart
    end if
    if m.kind = "live" then content.live = true
    if m.subTracks.Count() > 0 then content.subtitleTracks = m.subTracks
    m.video.content = content
    m.video.control = "play"
    m.beat.control = "start"
    m.top.ready = true
end sub

sub onVideoState()
    state = m.video.state
    if state = "playing"
        m.spinner.text = ""
        if not m.firstFrame
            m.firstFrame = true
            ' A transcode session's playlist grows while it plays. If the
            ' player treated it as live and joined at the edge, go back to
            ' the start of the session, which is where the member asked to be.
            if m.kind <> "live" and m.grant.delivery = "hls" and m.video.position > 30 then m.video.seek = 0
            showOverlay(4)
        end if
        if m.captionsOn and m.wantSubtitle <> invalid then m.video.subtitleTrack = m.wantSubtitle
    else if state = "buffering"
        if not m.overlay.visible then m.spinner.text = "Buffering ..."
    else if state = "paused"
        report(false)
        showOverlay(0)
    else if state = "finished"
        onFinished()
    else if state = "error"
        onVideoError()
    end if
    renderOverlay()
end sub

' ---- a channel that fails --------------------------------------------------

' The channel gave no video, or stopped. Ask for its playlist: the answer says
' whether it is off the air, still opening, or there to be played again.
sub lookIntoChannel()
    if m.closed or m.grant = invalid then return
    m.spinner.text = "Looking for the channel ..."
    EE_Send(EE_ReqNodeFetch("node.live.manifest", "task", "stream", m.grant.url), "onChannelAnswer", m.grantSeq.ToStr())
end sub

sub onChannelAnswer(event as object)
    resp = event.getData()
    if m.closed or m.grant = invalid or resp.tag <> m.grantSeq.ToStr() then return
    verdict = EE_LiveVerdict(resp.status, resp.json, m.liveTries)
    m.liveTries = m.liveTries + 1
    if verdict.go = "fail"
        fail(verdict.message)
    else if verdict.go = "wait"
        m.liveWait.control = "start"
    else
        m.started = false
        startVideo()
    end if
end sub

sub onVideoError()
    if m.kind = "live"
        lookIntoChannel()
        return
    end if
    ' Alternate-audio masters are the newest thing asked of the player. If a
    ' title fails before its first frame with them on, try once without.
    if not m.firstFrame and m.altAudio and not m.retriedPlain
        m.retriedPlain = true
        m.altAudio = false
        restartAt(m.pendingStart)
        return
    end if
    fail("Playback stopped: " + EE_Str(m.video.errorMsg))
end sub

sub onFinished()
    if m.kind = "live"
        lookIntoChannel()
        return
    end if
    progress = titleProgress()
    EE_SendDetached(EE_ReqSaveWatch(EE_WatchBody(m.kind, m.id.ToInt(), progress.dur, progress.dur, true)))
    nextEp = invalid
    if m.kind = "episode" then nextEp = EE_NextEpisode(m.episodes, m.id)
    if nextEp = invalid
        closeSelf()
        return
    end if
    playEpisode(nextEp)
end sub

sub playEpisode(e as object)
    releaseSession()
    m.id = EE_Str(e.id)
    m.storedSubs = []
    showEpisode(e)
    m.global.eeToast = "Next: " + EE_EpisodeLabel(e.season, e.episode) + "  " + e.title
    EE_Send(EE_ReqSubtitles(m.kind, m.id), "onStoredSubs", m.id)
    requestGrant(0)
end sub

' { position, dur, completed } in title time.
function titleProgress() as object
    if m.grant = invalid then return { position: 0, dur: m.duration, completed: false }
    return EE_AbsoluteProgress(m.grant.delivery, m.duration, m.offset, m.video.position, m.video.duration)
end function

sub onPosition()
    if m.overlay.visible then renderOverlay()
end sub

' ---- progress + keepalive --------------------------------------------------

sub onBeat()
    if m.closed or m.grant = invalid then return
    if m.kind = "live" then return
    if m.grant.heartbeatUrl <> "" then EE_Send(EE_ReqHeartbeat(m.grant.heartbeatUrl), "onHeartbeat", m.grantSeq.ToStr())
    if m.video.state = "playing" then report(false)
end sub

' 404: the transcoder reaped the session (a long pause). Start a new one where
' the member is, rather than leaving a dead stream on screen.
sub onHeartbeat(event as object)
    resp = event.getData()
    if m.closed or resp.tag <> m.grantSeq.ToStr() then return
    if resp.status = 404 and m.firstFrame then restartAt(Int(titleProgress().position))
end sub

sub report(final as boolean)
    if m.kind = "live" or m.grant = invalid or not m.firstFrame then return
    p = titleProgress()
    if p.position < 1 then return
    req = EE_ReqSaveWatch(EE_WatchBody(m.kind, m.id.ToInt(), p.position, p.dur, p.completed))
    if final then EE_SendDetached(req) else EE_Send(req, "onReported")
end sub

sub onReported(event as object)
    EE_SignedOut(event.getData())
end sub

' ---- seek ------------------------------------------------------------------

sub seekTo(target as dynamic)
    if m.kind = "live" or m.grant = invalid then return
    edge = invalid
    if m.grant.delivery = "hls" and m.video.duration > 0 then edge = m.video.duration
    plan = EE_PlanSeek(target, m.offset, edge, m.duration)
    if plan.kind = "player"
        m.video.seek = plan.secs
        if m.video.state = "paused" then m.video.control = "resume"
    else
        restartAt(plan.secs)
    end if
end sub

sub restartAt(secs as integer)
    releaseSession()
    requestGrant(secs)
end sub

sub scrub(direction as integer)
    if m.kind = "live" or m.grant = invalid or not m.firstFrame then return
    if not m.scrubbing
        m.scrubbing = true
        m.scrubRepeat = 0
        m.scrubTarget = titleProgress().position
    end if
    m.scrubRepeat = m.scrubRepeat + 1
    m.scrubIdle = 0
    m.scrubTarget = m.scrubTarget + direction * EE_SeekStep(m.scrubRepeat)
    if m.scrubTarget < 0 then m.scrubTarget = 0
    if m.duration <> invalid and m.duration > 0 and m.scrubTarget > m.duration then m.scrubTarget = m.duration
    showOverlay(0)
end sub

sub commitScrub()
    if not m.scrubbing then return
    m.scrubbing = false
    seekTo(m.scrubTarget)
    showOverlay(4)
end sub

' ---- overlay ---------------------------------------------------------------

sub showOverlay(ttl as integer)
    m.overlay.visible = true
    m.overlayTtl = ttl
    renderOverlay()
end sub

sub renderOverlay()
    if not m.overlay.visible then return
    stateLabel = ""
    if m.video.state = "paused" then stateLabel = "Paused"
    if m.video.state = "buffering" then stateLabel = "Buffering"
    if m.kind = "live"
        m.top.findNode("elapsed").text = "LIVE"
        m.top.findNode("remaining").text = ""
        m.top.findNode("state").text = stateLabel
        m.fill.width = 1728
        return
    end if
    p = titleProgress()
    shown = p.position
    if m.scrubbing
        shown = m.scrubTarget
        stateLabel = "Seek to " + EE_FormatTime(shown) + "   ·   OK to go"
    end if
    frac = EE_ProgressFraction(shown, p.dur)
    m.fill.width = 1728 * frac
    m.knob.visible = m.scrubbing
    m.knob.translation = [96 + 1728 * frac - 3, 928]
    m.top.findNode("elapsed").text = EE_FormatTime(shown)
    m.top.findNode("state").text = stateLabel
    if p.dur <> invalid and p.dur > 0
        m.top.findNode("remaining").text = "-" + EE_FormatTime(p.dur - shown)
    else
        m.top.findNode("remaining").text = ""
    end if
end sub

sub onUiTick()
    if m.kind = "live"
        ' A minute of playing well forgives earlier trouble.
        if m.video.state = "playing" then m.liveSteady = m.liveSteady + 1 else m.liveSteady = 0
        if m.liveSteady >= 60 then m.liveTries = 0
    end if
    if m.scrubbing
        ' Two quiet seconds after the last press commits the scrub.
        m.scrubIdle = m.scrubIdle + 1
        if m.scrubIdle >= 2 then commitScrub()
        return
    end if
    if m.overlay.visible and m.overlayTtl > 0 and m.video.state = "playing"
        m.overlayTtl = m.overlayTtl - 1
        if m.overlayTtl = 0 then m.overlay.visible = false
    end if
end sub

' ---- options menu ----------------------------------------------------------

sub openMenu(mode as string)
    m.menuMode = mode
    items = []
    title = "Options"
    if mode = "root"
        items.Push({ label: "Audio", go: "audio" })
        items.Push({ label: "Subtitles", go: "subs" })
        if m.kind = "episode" and EE_NextEpisode(m.episodes, m.id) <> invalid then items.Push({ label: "Next episode", go: "next" })
        items.Push({ label: "Play from the beginning", go: "restart" })
    else if mode = "audio"
        title = "Audio"
        for each o in EE_AudioOptions(m.video.availableAudioTracks, m.video.audioTrack)
            items.Push({ label: mark(o), go: "setAudio", value: o.value })
        end for
        if items.Count() = 0 then items.Push({ label: "This title has one audio track", go: "none" })
    else if mode = "subs"
        title = "Subtitles"
        for each o in EE_SubtitleOptions(m.video.availableSubtitleTracks, m.video.subtitleTrack, m.captionsOn)
            items.Push({ label: mark(o), go: "setSubs", value: o.value })
        end for
        if items.Count() = 1 then items.Push({ label: "No subtitles for this title", go: "none" })
    end if
    m.menuItems = items
    content = CreateObject("roSGNode", "ContentNode")
    for each it in items
        row = content.createChild("ContentNode")
        row.title = it.label
    end for
    m.top.findNode("menuTitle").text = title
    m.menuList.content = content
    m.menu.visible = true
    m.menuList.setFocus(true)
end sub

function mark(option as object) as string
    if option.selected then return "> " + option.label
    return "   " + option.label
end function

sub closeMenu()
    m.menu.visible = false
    m.menuMode = ""
    m.top.setFocus(true)
end sub

sub onMenuSelect()
    i = m.menuList.itemSelected
    if i < 0 or i >= m.menuItems.Count() then return
    it = m.menuItems[i]
    if it.go = "audio" or it.go = "subs"
        openMenu(it.go)
    else if it.go = "setAudio"
        m.video.audioTrack = it.value
        closeMenu()
    else if it.go = "setSubs"
        if it.value = ""
            m.captionsOn = false
            m.video.globalCaptionMode = "Off"
        else
            m.captionsOn = true
            m.wantSubtitle = it.value
            m.video.subtitleTrack = it.value
            m.video.globalCaptionMode = "On"
        end if
        closeMenu()
    else if it.go = "next"
        closeMenu()
        report(true)
        playEpisode(EE_NextEpisode(m.episodes, m.id))
    else if it.go = "restart"
        closeMenu()
        seekTo(0)
    end if
end sub

' ---- keys ------------------------------------------------------------------

function onKeyEvent(key as string, press as boolean) as boolean
    if not press then return false
    if m.menu.visible
        if key = "back" or key = "left"
            if m.menuMode = "root" then closeMenu() else openMenu("root")
            return true
        end if
        return false
    end if
    if key = "back"
        if m.scrubbing
            m.scrubbing = false
            showOverlay(4)
            return true
        end if
        return false
    end if
    if key = "OK" or key = "play"
        if m.scrubbing
            commitScrub()
        else if m.video.state = "playing"
            m.video.control = "pause"
        else if m.video.state = "paused"
            m.video.control = "resume"
            showOverlay(4)
        end if
        return true
    end if
    if key = "left" or key = "rewind"
        scrub(-1)
        return true
    end if
    if key = "right" or key = "fastforward"
        scrub(1)
        return true
    end if
    if key = "replay"
        if m.kind <> "live" and m.firstFrame then seekTo(titleProgress().position - 10)
        showOverlay(4)
        return true
    end if
    if key = "down" or key = "options"
        if m.kind <> "live" and m.firstFrame then openMenu("root") else showOverlay(4)
        return true
    end if
    if key = "up"
        showOverlay(4)
        return true
    end if
    return false
end function

' ---- teardown --------------------------------------------------------------

' Stop the stream and free the server-side session (transcoder slot, or the
' live tuner). Safe to call more than once.
sub releaseSession()
    m.beat.control = "stop"
    m.subWait.control = "stop"
    m.liveWait.control = "stop"
    m.video.control = "stop"
    if m.grant <> invalid
        if m.kind = "live"
            if m.liveSession <> "" then EE_SendDetached(EE_ReqReleaseLive(m.liveSession))
            m.liveSession = ""
        else if m.grant.stopUrl <> ""
            EE_SendDetached(EE_ReqStop(m.grant.stopUrl))
        end if
    end if
    m.grant = invalid
    m.started = false
    m.firstFrame = false
end sub

sub onActive()
    if m.top.active or m.closed then return
    m.closed = true
    m.ui.control = "stop"
    report(true)
    releaseSession()
end sub

sub closeSelf()
    m.top.close = true
end sub

sub fail(message as string)
    m.spinner.text = ""
    releaseSession()
    m.global.eeToast = message
    closeSelf()
end sub
