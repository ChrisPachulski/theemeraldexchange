' Seasons (left) and the focused season's episodes (right).
' params: { showId, title }.
sub init()
    m.title = m.top.findNode("title")
    m.seasonList = m.top.findNode("seasons")
    m.episodeList = m.top.findNode("episodes")
    m.status = m.top.findNode("status")
    m.top.observeField("focusedChild", "onFocus")
    m.top.observeField("params", "onParams")
    m.top.observeField("resumed", "onResumed")
    m.seasonList.observeField("itemFocused", "onSeasonFocused")
    m.seasonList.observeField("itemSelected", "onSeasonSelected")
    m.episodeList.observeField("itemSelected", "onEpisodeSelected")
    m.seasons = []
    m.watch = []
    m.shown = -1
    m.onEpisodes = false
end sub

sub onParams()
    p = m.top.params
    m.title.text = EE_Str(p.title)
    m.status.text = "Loading ..."
    EE_Send(EE_ReqEpisodes(p.showId), "onEpisodes")
    EE_Send(EE_ReqWatch(), "onWatch")
end sub

sub onResumed()
    EE_Send(EE_ReqWatch(), "onWatch")
end sub

sub onEpisodes(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    if not resp.ok
        m.status.text = EE_ErrorMessage(resp.status, resp.json)
        return
    end if
    m.seasons = EE_Seasons(EE_MapEpisodes(resp.json))
    content = CreateObject("roSGNode", "ContentNode")
    for each s in m.seasons
        item = content.createChild("ContentNode")
        item.title = s.label
    end for
    m.seasonList.content = content
    if m.seasons.Count() = 0
        m.status.text = "No episodes on the server yet."
    else
        m.status.text = ""
        showSeason(0)
    end if
    m.top.ready = true
    if m.top.isInFocusChain() then onFocus()
end sub

sub onWatch(event as object)
    resp = event.getData()
    if resp.ok then m.watch = EE_MapWatchRows(resp.json)
    if m.shown >= 0 then showSeason(m.shown)
end sub

sub showSeason(index as integer)
    if index < 0 or index >= m.seasons.Count() then return
    m.shown = index
    keep = m.episodeList.itemFocused
    content = CreateObject("roSGNode", "ContentNode")
    for each e in m.seasons[index].episodes
        f = EE_EpisodeFields(e, EE_FindWatch(m.watch, "episode", e.id))
        line = "E" + e.episode.ToStr() + "   " + e.title
        if f.eeWatched
            line = line + "   ·   watched"
        else if f.eeProgress > 0
            line = line + "   ·   " + Int(f.eeProgress * 100).ToStr() + "%"
        end if
        item = content.createChild("ContentNode")
        item.title = line
    end for
    m.episodeList.content = content
    if keep > 0 and keep < m.seasons[index].episodes.Count() then m.episodeList.jumpToItem = keep
end sub

sub onSeasonFocused()
    if m.seasonList.itemFocused <> m.shown then showSeason(m.seasonList.itemFocused)
end sub

sub onSeasonSelected()
    m.onEpisodes = true
    m.episodeList.setFocus(true)
end sub

sub onEpisodeSelected()
    if m.shown < 0 then return
    eps = m.seasons[m.shown].episodes
    i = m.episodeList.itemSelected
    if i >= 0 and i < eps.Count() then EE_Go("PlayerScreen", { kind: "episode", id: EE_Str(eps[i].id), startSecs: -1 })
end sub

sub onFocus()
    if not m.top.hasFocus() then return
    if m.onEpisodes and m.shown >= 0 then m.episodeList.setFocus(true) else m.seasonList.setFocus(true)
end sub

function onKeyEvent(key as string, press as boolean) as boolean
    if not press then return false
    if key = "right" and m.seasonList.hasFocus() and m.shown >= 0
        m.onEpisodes = true
        m.episodeList.setFocus(true)
        return true
    end if
    if key = "left" and m.episodeList.hasFocus()
        m.onEpisodes = false
        m.seasonList.setFocus(true)
        return true
    end if
    return false
end function
