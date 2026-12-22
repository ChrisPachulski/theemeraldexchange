' Search the library: movies, shows and episodes by title (the server's FTS
' via ?q=). Text comes from the Roku keyboard dialog, which also takes voice
' dictation from the remote's microphone button.
sub init()
    m.buttons = m.top.findNode("buttons")
    m.rows = m.top.findNode("rows")
    m.status = m.top.findNode("status")
    m.top.observeField("focusedChild", "onFocus")
    m.top.observeField("params", "onParams")
    m.buttons.buttons = ["New search"]
    m.buttons.observeField("buttonSelected", "openKeyboard")
    m.rows.observeField("rowItemSelected", "onCard")
    m.query = ""
    m.results = { movie: [], show: [], episode: [] }
    m.shelves = []
    m.pending = 0
    EE_AuthArt(m.top)
end sub

sub onParams()
    m.top.ready = true
    openKeyboard()
end sub

sub openKeyboard()
    dialog = CreateObject("roSGNode", "StandardKeyboardDialog")
    dialog.title = "Search your library"
    dialog.buttons = ["Search", "Cancel"]
    dialog.text = m.query
    if dialog.textEditBox <> invalid then dialog.textEditBox.voiceEnabled = true
    dialog.observeField("buttonSelected", "onDialogButton")
    dialog.observeField("wasClosed", "onDialogClosed")
    m.dialog = dialog
    m.top.getScene().dialog = dialog
end sub

sub onDialogButton()
    if m.dialog = invalid then return
    index = m.dialog.buttonSelected
    text = m.dialog.text.Trim()
    m.dialog.close = true
    if index = 0 and text <> "" then search(text)
end sub

sub onDialogClosed()
    m.dialog = invalid
    onFocus()
end sub

sub search(text as string)
    m.query = text
    m.results = { movie: [], show: [], episode: [] }
    m.pending = 3
    m.status.text = "Searching for " + Chr(34) + text + Chr(34) + " ..."
    EE_Send(EE_ReqMovies(text, 50, 0), "onResults", "movie|" + text)
    EE_Send(EE_ReqShows(text, 50, 0), "onResults", "show|" + text)
    EE_Send(EE_ReqSearchEpisodes(text, 30), "onResults", "episode|" + text)
end sub

sub onResults(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    parts = resp.tag.Split("|")
    ' An answer to a superseded query is dropped.
    if parts.Count() < 2 or parts[1] <> m.query then return
    m.pending = m.pending - 1
    kind = parts[0]
    if resp.ok
        if kind = "episode"
            eps = EE_MapEpisodes(resp.json)
            for each e in eps
                e.year = invalid
                e.overview = ""
                e.posterPath = ""
                e.title = EE_EpisodeLabel(e.season, e.episode) + "  " + e.title
            end for
            m.results.episode = eps
        else
            m.results[kind] = EE_MapList(resp.json, kind)
        end if
    else if resp.status <= 0
        m.status.text = EE_ErrorMessage(resp.status, resp.json)
    end if
    render()
end sub

sub render()
    base = EE_Session().baseUrl
    root = CreateObject("roSGNode", "ContentNode")
    m.shelves = []
    for each shelf in [{ title: "Movies", items: m.results.movie }, { title: "TV Shows", items: m.results.show }, { title: "Episodes", items: m.results.episode }]
        if shelf.items.Count() > 0
            row = EE_ContentList(EE_CardFieldsList(shelf.items, base))
            row.title = shelf.title
            root.appendChild(row)
            m.shelves.Push(shelf)
        end if
    end for
    m.rows.content = root
    if m.shelves.Count() > 0
        m.status.text = ""
        if m.dialog = invalid and m.top.isInFocusChain() then m.rows.setFocus(true)
    else if m.pending <= 0
        m.status.text = "Nothing in your library matches " + Chr(34) + m.query + Chr(34) + "."
    end if
end sub

sub onCard()
    sel = m.rows.rowItemSelected
    if type(sel) <> "roArray" or sel.Count() < 2 or sel[0] >= m.shelves.Count() then return
    items = m.shelves[sel[0]].items
    if sel[1] < items.Count() then EE_OpenItem(items[sel[1]])
end sub

sub onFocus()
    if not m.top.hasFocus() then return
    if m.shelves.Count() > 0 then m.rows.setFocus(true) else m.buttons.setFocus(true)
end sub

function onKeyEvent(key as string, press as boolean) as boolean
    if not press then return false
    if key = "up" and m.rows.hasFocus()
        m.buttons.setFocus(true)
        return true
    end if
    if key = "down" and m.buttons.hasFocus() and m.shelves.Count() > 0
        m.rows.setFocus(true)
        return true
    end if
    return false
end function
