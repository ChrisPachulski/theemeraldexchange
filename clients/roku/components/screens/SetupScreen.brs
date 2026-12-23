' First run: ask for the server address on the Roku keyboard, check it answers
' as an Emerald Exchange server that accepts device pairing, store it.
sub init()
    m.status = m.top.findNode("status")
    m.buttons = m.top.findNode("buttons")
    m.buttons.buttons = ["Enter server address"]
    m.buttons.observeField("buttonSelected", "onButton")
    m.top.observeField("focusedChild", "onFocus")
    m.top.ready = true
    m.candidate = ""
end sub

sub onFocus()
    if m.top.hasFocus() then m.buttons.setFocus(true)
end sub

sub onButton()
    dialog = CreateObject("roSGNode", "StandardKeyboardDialog")
    dialog.title = "Server address"
    dialog.message = ["The address you use for The Emerald Exchange in a browser."]
    dialog.buttons = ["Connect", "Cancel"]
    dialog.text = m.candidate
    dialog.observeField("buttonSelected", "onDialogButton")
    dialog.observeField("wasClosed", "onDialogClosed")
    m.dialog = dialog
    m.top.getScene().dialog = dialog
end sub

sub onDialogButton()
    if m.dialog = invalid then return
    index = m.dialog.buttonSelected
    text = m.dialog.text
    m.dialog.close = true
    if index <> 0 then return
    parsed = EE_NormalizeServerUrl(text)
    m.candidate = text
    if not parsed.ok
        m.status.text = "That doesn't look like a server address. Try something like media.example.com."
        return
    end if
    m.candidate = parsed.url
    m.status.color = EE_Theme().muted
    m.status.text = "Contacting " + parsed.url + " ..."
    task = CreateObject("roSGNode", "ApiTask")
    task.baseUrl = parsed.url
    task.request = EE_ReqVersion()
    task.observeField("response", "onVersion")
    m.versionTask = task
    task.control = "RUN"
end sub

sub onDialogClosed()
    m.dialog = invalid
    m.buttons.setFocus(true)
end sub

sub onVersion(event as object)
    resp = event.getData()
    m.status.color = EE_Theme().danger
    if not resp.ok or type(resp.json) <> "roAssociativeArray" or EE_Str(resp.json.server_id) = ""
        if resp.status <= 0
            m.status.text = "Couldn't reach " + m.candidate + ". Check the address and that this Roku is online."
        else
            m.status.text = m.candidate + " answered, but not as an Emerald Exchange server."
        end if
        return
    end if
    if resp.json.accepting_device_pairs <> true
        m.status.text = "This server isn't set up to link devices yet. Ask the owner to enable device pairing."
        return
    end if
    EE_RegWrite("serverUrl", m.candidate)
    EE_RegWrite("serverId", EE_Str(resp.json.server_id))
    m.top.navigate = { screen: "@boot" }
end sub
