' Live TV: categories (left) and the programme guide (TimeGrid). OK on a
' programme offers Watch, and Record when the server has DVR and the member is
' an admin (POST /api/dvr/recordings is admin-only). The guide window and the
' cells come from source/lib/Epg.brs.
'
' Channel icons are third-party URLs, so this screen deliberately has no
' authenticated HttpAgent: the bearer never leaves for another host.
sub init()
    m.categories = m.top.findNode("categories")
    m.guide = m.top.findNode("guide")
    m.detail = m.top.findNode("detail")
    m.status = m.top.findNode("status")
    m.top.observeField("focusedChild", "onFocus")
    m.top.observeField("params", "onParams")
    m.categories.observeField("itemSelected", "onCategory")
    m.guide.observeField("programSelected", "onProgram")
    m.guide.observeField("programFocused", "onProgramFocused")
    m.guide.observeField("channelFocused", "onProgramFocused")
    m.cats = []
    m.channels = []
    m.cells = []
    m.onGuide = false
    m.categoryId = invalid
end sub

sub onParams()
    m.status.text = "Loading the guide ..."
    EE_Send(EE_ReqIptvCategories(), "onCategories")
    loadGuide()
    m.top.ready = true
end sub

sub loadGuide()
    m.window = EE_GuideWindow(EE_Now(), 3)
    m.requested = EE_Str(m.categoryId)
    EE_Send(EE_ReqEpgGrid(m.window.fromIso, m.window.toIso, m.categoryId, 200), "onGrid", m.requested)
end sub

sub onCategories(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    m.cats = [{ id: invalid, name: "All channels" }]
    if resp.ok then m.cats.Append(EE_MapCategories(resp.json))
    content = CreateObject("roSGNode", "ContentNode")
    for each c in m.cats
        item = content.createChild("ContentNode")
        item.title = c.name
    end for
    m.categories.content = content
end sub

sub onGrid(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    if resp.tag <> m.requested then return
    if not resp.ok
        m.status.text = EE_ErrorMessage(resp.status, resp.json)
        return
    end if
    m.channels = EE_MapChannels(resp.json)
    now = EE_Now()
    root = CreateObject("roSGNode", "ContentNode")
    m.cells = []
    for each ch in m.channels
        row = root.createChild("ContentNode")
        row.title = EE_ChannelFields(ch).title
        row.id = EE_Str(ch.streamId)
        if ch.icon <> "" then row.hdSmallIconUrl = ch.icon
        ' 1 px per minute is only a unit here; TimeGrid lays cells out itself.
        cells = EE_GuideCells(ch.programmes, m.window.fromSecs, m.window.toSecs, now, 1)
        for each cell in cells
            prog = row.createChild("ContentNode")
            prog.title = cell.title
            prog.description = cell.description
            prog.playStart = cell.startSecs
            prog.playDuration = cell.stopSecs - cell.startSecs
        end for
        m.cells.Push(cells)
    end for
    m.guide.contentStartTime = m.window.fromSecs
    m.guide.maxDays = 1
    m.guide.content = root
    if m.channels.Count() = 0
        m.status.text = "No channels in this category."
    else
        m.status.text = ""
        if m.onGuide and m.top.isInFocusChain() then m.guide.setFocus(true)
    end if
end sub

sub onCategory()
    i = m.categories.itemSelected
    if i < 0 or i >= m.cats.Count() then return
    m.categoryId = m.cats[i].id
    m.status.text = "Loading the guide ..."
    loadGuide()
    m.onGuide = true
end sub

function focusedCell() as dynamic
    c = m.guide.channelFocused
    p = m.guide.programFocused
    if c < 0 or c >= m.cells.Count() then return invalid
    if p < 0 or p >= m.cells[c].Count() then return invalid
    return { channel: m.channels[c], cell: m.cells[c][p] }
end function

sub onProgramFocused()
    f = focusedCell()
    if f = invalid then return
    tz = EE_TzOffsetSecs()
    line = EE_ClockLabel(f.cell.startSecs, tz) + " - " + EE_ClockLabel(f.cell.stopSecs, tz) + "   " + f.cell.title
    if f.cell.description <> "" then line = line + Chr(10) + f.cell.description
    m.detail.text = line
end sub

sub onProgram()
    f = focusedCell()
    if f = invalid then return
    m.chosen = f
    ee = EE_Session()
    buttons = ["Watch " + f.channel.name]
    m.canRecord = ee.limits.dvrEnabled = true and EE_Str(ee.user.role) = "admin" and EE_CanRecord(f.cell, EE_Now())
    if m.canRecord then buttons.Push("Record this programme")
    buttons.Push("Cancel")
    dialog = CreateObject("roSGNode", "StandardMessageDialog")
    dialog.title = f.cell.title
    dialog.message = [f.channel.name]
    dialog.buttons = buttons
    dialog.observeField("buttonSelected", "onProgramChoice")
    m.dialog = dialog
    m.top.getScene().dialog = dialog
end sub

sub onProgramChoice()
    if m.dialog = invalid then return
    index = m.dialog.buttonSelected
    m.dialog.close = true
    m.dialog = invalid
    f = m.chosen
    if index = 0
        EE_Go("PlayerScreen", { kind: "live", id: EE_Str(f.channel.streamId), title: f.channel.name })
    else if index = 1 and m.canRecord
        EE_Send(EE_ReqDvrSchedule(EE_DvrInput(f.channel, f.cell)), "onScheduled")
    end if
end sub

sub onScheduled(event as object)
    resp = event.getData()
    if EE_SignedOut(resp) then return
    if resp.ok
        m.global.eeToast = "Recording scheduled."
    else if resp.status = 403
        EE_Message("Can't record", "Only a household admin can schedule recordings.")
    else if resp.status = 404
        EE_Message("Can't record", "DVR is not enabled on this server.")
    else
        EE_Message("Can't record", EE_ErrorMessage(resp.status, resp.json))
    end if
end sub

sub onFocus()
    if not m.top.hasFocus() then return
    if m.onGuide and m.channels.Count() > 0 then m.guide.setFocus(true) else m.categories.setFocus(true)
end sub

function onKeyEvent(key as string, press as boolean) as boolean
    if not press then return false
    if key = "right" and m.categories.hasFocus() and m.channels.Count() > 0
        m.onGuide = true
        m.guide.setFocus(true)
        return true
    end if
    if key = "left" and m.guide.isInFocusChain()
        m.onGuide = false
        m.categories.setFocus(true)
        return true
    end if
    return false
end function
