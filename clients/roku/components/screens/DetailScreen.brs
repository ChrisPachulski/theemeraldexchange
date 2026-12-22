' Movie or show detail. params: { kind: "movie" | "show", id }.
sub init()
    m.poster = m.top.findNode("poster")
    m.title = m.top.findNode("title")
    m.meta = m.top.findNode("meta")
    m.overview = m.top.findNode("overview")
    m.buttons = m.top.findNode("buttons")
    m.status = m.top.findNode("status")
    m.top.observeField("focusedChild", "onFocus")
    m.top.observeField("params", "onParams")
    m.top.observeField("resumed", "onResumed")
    m.buttons.observeField("buttonSelected", "onButton")
    m.item = invalid
    m.episodes = []
    m.watch = []
    m.actions = []
    EE_AuthArt(m.top)
end sub

sub onParams()
    p = m.top.params
    m.kind = p.kind
    m.id = p.id
    m.status.text = "Loading ..."
    if m.kind = "show"
        EE_Send(EE_ReqShow(m.id), "onItem")
        EE_Send(EE_ReqEpisodes(m.id), "onEpisodes")
    else
        EE_Send(EE_ReqMovie(m.id), "onItem")
    end if
    EE_Send(EE_ReqWatch(), "onWatch")
end sub

sub onResumed()
    EE_Send(EE_ReqWatch(), "onWatch")
end sub

sub onItem(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    if not resp.ok or type(resp.json) <> "roAssociativeArray"
        m.status.text = EE_ErrorMessage(resp.status, resp.json)
        return
    end if
    if m.kind = "show" then m.item = EE_MapShow(resp.json) else m.item = EE_MapMovie(resp.json)
    render()
end sub

sub onEpisodes(event as object)
    resp = event.getData()
    if resp.ok then m.episodes = EE_MapEpisodes(resp.json)
    render()
end sub

sub onWatch(event as object)
    resp = event.getData()
    if resp.ok then m.watch = EE_MapWatchRows(resp.json)
    render()
end sub

sub render()
    item = m.item
    if item = invalid then return
    m.status.text = ""
    m.title.text = item.title
    parts = []
    if item.year <> invalid then parts.Push(EE_Str(item.year))
    if item.rating <> "" then parts.Push(item.rating)
    if m.kind = "show" and m.episodes.Count() > 0 then parts.Push(m.episodes.Count().ToStr() + " episodes")
    m.meta.text = parts.Join("   ·   ")
    m.overview.text = item.overview
    m.poster.uri = EE_PosterUrl(EE_Session().baseUrl, item.posterPath, 500)

    actions = []
    if m.kind = "movie"
        start = EE_ResumeStart(EE_FindWatch(m.watch, "movie", m.id))
        if start > 0
            actions.Push({ label: "Resume from " + EE_FormatTime(start), go: "play", id: m.id, kind: "movie", startSecs: -1 })
            actions.Push({ label: "Play from the beginning", go: "play", id: m.id, kind: "movie", startSecs: 0 })
        else
            actions.Push({ label: "Play", go: "play", id: m.id, kind: "movie", startSecs: 0 })
        end if
    else if m.episodes.Count() > 0
        ep = EE_ContinueEpisode(m.episodes, m.watch)
        start = EE_ResumeStart(EE_FindWatch(m.watch, "episode", ep.id))
        verb = "Play "
        if start > 0 then verb = "Resume "
        actions.Push({ label: verb + EE_EpisodeLabel(ep.season, ep.episode), go: "play", id: EE_Str(ep.id), kind: "episode", startSecs: -1 })
        actions.Push({ label: "Seasons and episodes", go: "episodes" })
    end if
    labels = []
    for each a in actions
        labels.Push(a.label)
    end for
    focused = m.buttons.buttonFocused
    m.actions = actions
    m.buttons.buttons = labels
    if focused > 0 and focused < labels.Count() then m.buttons.focusButton = focused
    m.top.ready = true
    if m.top.isInFocusChain() then m.buttons.setFocus(true)
end sub

sub onFocus()
    if m.top.hasFocus() then m.buttons.setFocus(true)
end sub

sub onButton()
    i = m.buttons.buttonSelected
    if i < 0 or i >= m.actions.Count() then return
    a = m.actions[i]
    if a.go = "play"
        EE_Go("PlayerScreen", { kind: a.kind, id: a.id, startSecs: a.startSecs })
    else if a.go = "episodes"
        EE_Go("EpisodesScreen", { showId: m.id, title: m.item.title })
    end if
end sub
