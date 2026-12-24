' Shared SceneGraph helpers: theme, ContentNode building, request sending.

' DESIGN.md palette (OKLCH tokens converted to sRGB, hue 158 throughout).
function EE_Theme() as object
    return {
        bg: "0x090F0BFF", surface: "0x111814FF", surface2: "0x19221CFF", border: "0x26312AFF",
        text: "0xE7EDE9FF", muted: "0x99A19CFF", subtle: "0x636B66FF",
        emerald: "0x00A55AFF", emeraldDim: "0x006A38FF", emeraldBg: "0x00391DFF", danger: "0xDE4E4BFF",
        scrim: "0x040806B8"
    }
end function

' The signed-in session, shared through m.global.ee.
function EE_Session() as object
    ee = m.global.ee
    if ee = invalid then return { baseUrl: "", token: "", user: {}, limits: {}, policy: {} }
    return ee
end function

' Send a catalog request; `callback` receives the ApiTask response event.
function EE_Send(req as object, callback as string, tag = "" as string) as object
    return EE_SendTo(req, callback, tag, "", 0)
end function

function EE_SendTo(req as object, callback as string, tag as string, saveTo as string, vttShiftSecs as integer) as object
    ee = EE_Session()
    task = CreateObject("roSGNode", "ApiTask")
    task.baseUrl = ee.baseUrl
    task.token = ee.token
    task.request = req
    task.tag = tag
    task.saveTo = saveTo
    task.vttShiftSecs = vttShiftSecs
    if callback <> "" then task.observeField("response", callback)
    ' Hold a reference until it answers, or the task is collected mid-flight.
    if m.eeTasks = invalid then m.eeTasks = []
    live = []
    for each t in m.eeTasks
        if t.response = invalid then live.Push(t)
    end for
    live.Push(task)
    m.eeTasks = live
    task.control = "RUN"
    return task
end function

' True (and the scene is told) when a response says the bearer is dead.
function EE_SignedOut(resp as object) as boolean
    if EE_IsSignedOut(resp.status, resp.json)
        m.global.eeSignedOut = true
        return true
    end if
    return false
end function

function EE_ContentNode(fields as object) as object
    node = CreateObject("roSGNode", "ContentNode")
    node.addFields({ eeKind: "", eeId: "", eeProgress: 0.0, eeWatched: false })
    node.setFields(fields)
    return node
end function

' A row/list ContentNode: root -> one child per field set.
function EE_ContentList(fieldSets as object) as object
    root = CreateObject("roSGNode", "ContentNode")
    for each f in fieldSets
        root.appendChild(EE_ContentNode(f))
    end for
    return root
end function

' Server artwork sits behind the session, so Poster nodes under `node` send the
' bearer. Only screens whose art comes from the member's own server call this;
' the live TV screen shows third-party channel icons and must not.
sub EE_AuthArt(node as object)
    ee = EE_Session()
    if ee.token = "" then return
    agent = CreateObject("roHttpAgent")
    agent.SetCertificatesFile("common:/certs/ca-bundle.crt")
    agent.InitClientCertificates()
    agent.AddHeader("Authorization", "Bearer " + ee.token)
    node.setHttpAgent(agent)
end sub

sub EE_Go(screen as string, params as object)
    m.top.navigate = { screen: screen, params: params }
end sub

function EE_Now() as longinteger
    return CreateObject("roDateTime").AsSeconds()
end function

function EE_TzOffsetSecs() as integer
    return -CreateObject("roDateTime").GetTimeZoneOffset() * 60
end function

' Open a library item, watch row or pick from any shelf or grid.
sub EE_OpenItem(item as object)
    if item.kind = "movie" or item.kind = "show"
        EE_Go("DetailScreen", { kind: item.kind, id: EE_Str(item.id) })
    else if item.kind = "episode"
        EE_Go("PlayerScreen", { kind: "episode", id: EE_Str(item.id) })
    else if item.kind = "pick"
        dialog = CreateObject("roSGNode", "StandardMessageDialog")
        dialog.title = item.title
        dialog.message = ["This title isn't in your library yet. Request it from The Emerald Exchange on the web or your phone, and it will appear here when it's ready."]
        dialog.buttons = ["OK"]
        dialog.observeField("buttonSelected", "EE_CloseDialog")
        m.eeDialog = dialog
        m.top.getScene().dialog = dialog
    end if
end sub

sub EE_CloseDialog()
    if m.eeDialog <> invalid then m.eeDialog.close = true
    m.eeDialog = invalid
end sub

sub EE_Message(title as string, text as string)
    dialog = CreateObject("roSGNode", "StandardMessageDialog")
    dialog.title = title
    dialog.message = [text]
    dialog.buttons = ["OK"]
    dialog.observeField("buttonSelected", "EE_CloseDialog")
    m.eeDialog = dialog
    m.top.getScene().dialog = dialog
end sub

' Fire-and-forget request that must outlive the screen sending it (the final
' progress flush and the session stop on the way out of the player). The task
' is parented to the scene; finished ones are swept on the next call.
sub EE_SendDetached(req as object)
    scene = m.top.getScene()
    ee = EE_Session()
    done = []
    for i = 0 to scene.getChildCount() - 1
        child = scene.getChild(i)
        if child.subtype() = "ApiTask" and child.response <> invalid then done.Push(child)
    end for
    for each child in done
        scene.removeChild(child)
    end for
    task = CreateObject("roSGNode", "ApiTask")
    task.baseUrl = ee.baseUrl
    task.token = ee.token
    task.request = req
    scene.appendChild(task)
    task.control = "RUN"
end sub
