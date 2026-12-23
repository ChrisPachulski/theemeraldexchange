sub init()
    m.art = m.top.findNode("art")
    m.slateTitle = m.top.findNode("slateTitle")
    m.track = m.top.findNode("track")
    m.fill = m.top.findNode("fill")
    m.caption = m.top.findNode("caption")
    m.sub = m.top.findNode("sub")
end sub

sub onContent()
    c = m.top.itemContent
    if c = invalid then return
    m.art.uri = c.hdPosterUrl
    m.slateTitle.text = c.title
    m.caption.text = c.title
    m.sub.text = c.shortDescriptionLine2
    progress = c.eeProgress
    shown = progress <> invalid and progress > 0
    m.track.visible = shown
    m.fill.visible = shown
    if shown then m.fill.width = 240 * progress
end sub

sub onLayout()
end sub
