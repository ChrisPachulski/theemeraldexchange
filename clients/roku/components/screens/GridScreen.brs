' Browse Movies or TV: the whole library as a poster grid, title order (the
' order /api/media/movies and /shows return), loaded 200 at a time.
sub init()
    m.grid = m.top.findNode("grid")
    m.title = m.top.findNode("title")
    m.count = m.top.findNode("count")
    m.status = m.top.findNode("status")
    m.top.observeField("focusedChild", "onFocus")
    m.top.observeField("params", "onParams")
    m.grid.observeField("itemSelected", "onSelect")
    m.items = []
    EE_AuthArt(m.top)
end sub

sub onParams()
    m.kind = m.top.params.kind
    if m.kind = "show" then m.title.text = "TV Shows" else m.title.text = "Movies"
    m.status.text = "Loading ..."
    m.grid.content = CreateObject("roSGNode", "ContentNode")
    requestPage(0)
end sub

sub requestPage(page as integer)
    if m.kind = "show"
        EE_Send(EE_ReqShows("", 200, page * 200), "onPage", page.ToStr())
    else
        EE_Send(EE_ReqMovies("", 200, page * 200), "onPage", page.ToStr())
    end if
end sub

sub onPage(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    if not resp.ok
        if m.items.Count() = 0 then m.status.text = EE_ErrorMessage(resp.status, resp.json)
        return
    end if
    items = EE_MapList(resp.json, m.kind)
    base = EE_Session().baseUrl
    content = m.grid.content
    for each item in items
        content.appendChild(EE_ContentNode(EE_CardFields(item, base)))
    end for
    m.items.Append(items)
    total = m.items.Count()
    if type(resp.json) = "roAssociativeArray" and resp.json.total <> invalid then total = resp.json.total
    m.count.text = EE_Str(total) + " titles"
    if m.items.Count() = 0
        m.status.text = "Nothing in the library yet."
    else
        m.status.text = ""
        if m.top.isInFocusChain() and not m.grid.hasFocus() then m.grid.setFocus(true)
    end if
    page = resp.tag.ToInt()
    if items.Count() = 200 and page < 49 then requestPage(page + 1)
end sub

sub onFocus()
    if m.top.hasFocus() then m.grid.setFocus(true)
end sub

sub onSelect()
    i = m.grid.itemSelected
    if i >= 0 and i < m.items.Count() then EE_OpenItem(m.items[i])
end sub
