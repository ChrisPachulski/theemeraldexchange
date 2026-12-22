' Home: the web Home's shelves, from the same endpoints
' (src/components/home/HomeShelves.tsx): continue watching and next up from
' /api/media/watch[/next-up], recently added from the library, and the
' recommender's picks from /api/suggestions/{movie,tv}.
sub init()
    m.nav = m.top.findNode("nav")
    m.rows = m.top.findNode("rows")
    m.status = m.top.findNode("status")
    m.top.observeField("focusedChild", "onFocus")
    m.top.observeField("params", "onParams")
    m.top.observeField("resumed", "onResumed")
    m.nav.observeField("itemSelected", "onNav")
    m.rows.observeField("rowItemSelected", "onCard")
    m.focusOnRows = true
    m.shelves = []
    m.library = { movie: [], show: [] }
    m.watch = []
    m.nextUp = []
    m.picks = { movie: [], tv: [] }
    EE_AuthArt(m.top)
end sub

sub onParams()
    ee = EE_Session()
    entries = [{ label: "Home", go: "home" }]
    if ee.limits.mediaEnabled <> false
        entries.Push({ label: "Movies", go: "movie" })
        entries.Push({ label: "TV Shows", go: "show" })
    end if
    if liveAllowed() then entries.Push({ label: "Live TV", go: "live" })
    entries.Push({ label: "Search", go: "search" })
    entries.Push({ label: "Settings", go: "settings" })
    m.entries = entries
    content = CreateObject("roSGNode", "ContentNode")
    for each e in entries
        item = content.createChild("ContentNode")
        item.title = e.label
    end for
    m.nav.content = content
    m.status.text = "Loading your library ..."
    load()
end sub

function liveAllowed() as boolean
    ee = EE_Session()
    if ee.limits.iptvEnabled <> true then return false
    sections = ee.policy.allowedSections
    if type(sections) = "roAssociativeArray" and sections.live = false then return false
    return true
end function

sub load()
    EE_Send(EE_ReqWatch(), "onWatch")
    EE_Send(EE_ReqNextUp(), "onNextUp")
    m.library = { movie: [], show: [] }
    EE_Send(EE_ReqMovies("", 200, 0), "onLibraryPage", "movie:0")
    EE_Send(EE_ReqShows("", 200, 0), "onLibraryPage", "show:0")
end sub

' Playback may have moved a title along: refresh the resume shelves.
sub onResumed()
    EE_Send(EE_ReqWatch(), "onWatch")
    EE_Send(EE_ReqNextUp(), "onNextUp")
end sub

sub onWatch(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    if resp.ok then m.watch = EE_MapWatchRows(resp.json)
    if not resp.ok and resp.status <= 0 then m.status.text = EE_ErrorMessage(resp.status, resp.json)
    render()
end sub

sub onNextUp(event as object)
    resp = event.getData()
    if resp.ok then m.nextUp = EE_MapWatchRows(resp.json)
    render()
end sub

' media-core pages at most 200 titles; walk the library (bounded) so
' "recently added" is the newest of everything, not of the first page.
sub onLibraryPage(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    parts = resp.tag.Split(":")
    kind = parts[0]
    page = parts[1].ToInt()
    if not resp.ok
        render()
        return
    end if
    items = EE_MapList(resp.json, kind)
    m.library[kind].Append(items)
    if items.Count() = 200 and page < 24
        nextPage = page + 1
        if kind = "movie"
            EE_Send(EE_ReqMovies("", 200, nextPage * 200), "onLibraryPage", "movie:" + nextPage.ToStr())
        else
            EE_Send(EE_ReqShows("", 200, nextPage * 200), "onLibraryPage", "show:" + nextPage.ToStr())
        end if
        return
    end if
    render()
    ' Picks are matched against the library, and hidden for a rating-capped
    ' profile exactly as the web Home hides them.
    capped = EE_Str(EE_Session().policy.maxContentRating) <> ""
    if not capped
        if kind = "movie" then EE_Send(EE_ReqSuggestions("movie"), "onPicks", "movie")
        if kind = "show" then EE_Send(EE_ReqSuggestions("tv"), "onPicks", "tv")
    end if
end sub

sub onPicks(event as object)
    resp = event.getData()
    if not resp.ok then return
    if resp.tag = "movie"
        m.picks.movie = EE_MapSuggestions(resp.json, m.library.movie)
    else
        m.picks.tv = EE_MapSuggestions(resp.json, m.library.show)
    end if
    render()
end sub

sub render()
    base = EE_Session().baseUrl
    shelves = []
    shelves.Push({ title: "Continue watching", items: EE_ContinueWatching(m.watch, 20) })
    shelves.Push({ title: "Next up", items: m.nextUp })
    shelves.Push({ title: "Recently added movies", items: EE_RecentlyAdded(m.library.movie, 20) })
    shelves.Push({ title: "Recently added shows", items: EE_RecentlyAdded(m.library.show, 20) })
    shelves.Push({ title: "Shows picked for you", items: m.picks.tv })
    shelves.Push({ title: "Movies picked for you", items: m.picks.movie })
    root = CreateObject("roSGNode", "ContentNode")
    m.shelves = []
    for each shelf in shelves
        if shelf.items.Count() > 0
            row = EE_ContentList(EE_CardFieldsList(shelf.items, base))
            row.title = shelf.title
            root.appendChild(row)
            m.shelves.Push(shelf)
        end if
    end for
    focused = m.rows.rowItemFocused
    m.rows.content = root
    if m.shelves.Count() > 0
        m.status.text = ""
        if type(focused) = "roArray" and focused.Count() = 2 and focused[0] < m.shelves.Count() then m.rows.jumpToRowItem = focused
        m.top.ready = true
        if m.focusOnRows and m.top.isInFocusChain() and not m.rows.hasFocus() then m.rows.setFocus(true)
    else if m.library.movie.Count() = 0 and m.library.show.Count() = 0
        if m.status.text = "" or m.status.text = "Loading your library ..." then m.status.text = "Nothing here yet. Titles appear once the server's library has been scanned."
        m.top.ready = true
    end if
end sub

sub onFocus()
    if not m.top.hasFocus() then return
    if m.focusOnRows and m.shelves.Count() > 0
        m.rows.setFocus(true)
    else
        m.nav.setFocus(true)
    end if
end sub

sub onNav()
    entry = m.entries[m.nav.itemSelected]
    if entry.go = "home"
        load()
    else if entry.go = "movie" or entry.go = "show"
        EE_Go("GridScreen", { kind: entry.go })
    else if entry.go = "live"
        EE_Go("LiveScreen", {})
    else if entry.go = "search"
        EE_Go("SearchScreen", {})
    else if entry.go = "settings"
        EE_Go("SettingsScreen", {})
    end if
end sub

sub onCard()
    sel = m.rows.rowItemSelected
    if type(sel) <> "roArray" or sel.Count() < 2 then return
    if sel[0] >= m.shelves.Count() then return
    items = m.shelves[sel[0]].items
    if sel[1] >= items.Count() then return
    EE_OpenItem(items[sel[1]])
end sub

function onKeyEvent(key as string, press as boolean) as boolean
    if not press then return false
    if key = "left" and m.rows.hasFocus()
        m.focusOnRows = false
        m.nav.setFocus(true)
        return true
    end if
    if key = "right" and m.nav.hasFocus() and m.shelves.Count() > 0
        m.focusOnRows = true
        m.rows.setFocus(true)
        return true
    end if
    return false
end function
