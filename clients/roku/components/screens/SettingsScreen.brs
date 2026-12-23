' Account + playback settings, sign-out and change-server.
sub init()
    m.list = m.top.findNode("list")
    m.hint = m.top.findNode("hint")
    m.top.observeField("focusedChild", "onFocus")
    m.top.observeField("params", "onParams")
    m.list.observeField("itemSelected", "onSelect")
    m.list.observeField("itemFocused", "onItemFocused")
end sub

sub onParams()
    ee = EE_Session()
    name = EE_Str(ee.user.username)
    if name = "" then name = "this household"
    m.top.findNode("who").text = "Linked to " + name
    m.top.findNode("where").text = "Server  " + ee.baseUrl
    render()
    m.top.ready = true
end sub

sub render()
    alt = "On"
    if EE_RegRead("altAudio") = "off" then alt = "Off"
    m.rowsText = ["Audio track switching: " + alt, "Sign out of this Roku", "Change server"]
    content = CreateObject("roSGNode", "ContentNode")
    for each t in m.rowsText
        item = content.createChild("ContentNode")
        item.title = t
    end for
    focused = m.list.itemFocused
    m.list.content = content
    if focused > 0 then m.list.jumpToItem = focused
end sub

sub onItemFocused()
    i = m.list.itemFocused
    if i = 0
        m.hint.text = "On: titles with several audio tracks offer them in the player's Audio menu. Turn this off if a title plays without sound."
    else if i = 1
        m.hint.text = "Removes this Roku from your account's devices. You will need a new link code to use it again."
    else
        m.hint.text = "Signs out and asks for a server address again."
    end if
end sub

sub onFocus()
    if m.top.hasFocus() then m.list.setFocus(true)
end sub

sub onSelect()
    i = m.list.itemSelected
    if i = 0
        if EE_RegRead("altAudio") = "off" then EE_RegWrite("altAudio", "") else EE_RegWrite("altAudio", "off")
        render()
    else
        m.pendingAction = "@signout"
        title = "Sign out of this Roku?"
        if i = 2
            m.pendingAction = "@forget"
            title = "Change server?"
        end if
        dialog = CreateObject("roSGNode", "StandardMessageDialog")
        dialog.title = title
        dialog.message = ["This Roku will need to be linked again."]
        dialog.buttons = ["Cancel", "Continue"]
        dialog.observeField("buttonSelected", "onConfirm")
        m.dialog = dialog
        m.top.getScene().dialog = dialog
    end if
end sub

sub onConfirm()
    if m.dialog = invalid then return
    index = m.dialog.buttonSelected
    m.dialog.close = true
    m.dialog = invalid
    if index = 1
        if m.pendingAction = "@forget"
            ' Revoke on the server first, then drop the address.
            EE_Send(EE_ReqDevicesSelf(), "onDevicesForForget")
        else
            m.top.navigate = { screen: "@signout" }
        end if
    end if
end sub

sub onDevicesForForget(event as object)
    resp = event.getData()
    if resp.ok and type(resp.json) = "roAssociativeArray" and type(resp.json.devices) = "roArray"
        for each d in resp.json.devices
            if d.is_current = true then EE_Send(EE_ReqRevokeDevice(EE_Str(d.jti)), "onForgetRevoked")
        end for
        if m.eeTasks.Count() > 0 and m.eeTasks[m.eeTasks.Count() - 1].request.id = "devices.revoke" then return
    end if
    m.top.navigate = { screen: "@forget" }
end sub

sub onForgetRevoked(event as object)
    m.top.navigate = { screen: "@forget" }
end sub
