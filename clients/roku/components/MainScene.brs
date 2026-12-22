' Root scene: owns the session (server URL + device bearer), the screen stack,
' deep links, back-button behaviour and the launch beacons.
sub init()
    m.stack = m.top.findNode("stack")
    m.toast = m.top.findNode("toast")
    m.toastTimer = m.top.findNode("toastTimer")
    m.toastTimer.observeField("fire", "onToastDone")
    m.screens = []
    m.pendingLink = invalid
    m.launched = false
    m.dialogBeacon = false
    m.booted = false

    m.global.addFields({
        ee: { baseUrl: EE_RegRead("serverUrl"), token: EE_RegRead("token"), user: {}, limits: {}, policy: {} },
        eeSignedOut: false,
        eeToast: ""
    })
    m.global.observeField("eeSignedOut", "onSignedOut")
    m.global.observeField("eeToast", "onToast")
end sub

' ---- boot ------------------------------------------------------------------

sub onLaunchArgs()
    link = EE_ParseDeepLink(m.top.launchArgs)
    if link.valid then m.pendingLink = link
    if not m.booted
        m.booted = true
        boot()
    end if
end sub

sub onInputArgs()
    link = EE_ParseDeepLink(m.top.inputArgs)
    if not link.valid then return
    m.pendingLink = link
    if EE_Session().token <> "" and m.screens.Count() > 0 and m.screens[0].subtype() = "HomeScreen"
        ' Already running and signed in: drop back to Home, then open the link.
        while m.screens.Count() > 1
            popScreen()
        end while
        openPendingLink()
    end if
end sub

sub boot()
    ee = EE_Session()
    if ee.baseUrl = ""
        beginDialog()
        resetTo("SetupScreen", {})
    else if ee.token = ""
        beginDialog()
        resetTo("LinkScreen", {})
    else
        EE_Send(EE_ReqMe(), "onMe")
    end if
end sub

' The stored bearer is checked once at launch: 401 means revoked or expired
' (180 days unused); anything else (offline, 5xx) still opens Home, whose own
' calls report the problem.
sub onMe(event as object)
    resp = event.getData()
    if resp.status = 401
        signOutLocal()
        return
    end if
    if resp.ok and type(resp.json) = "roAssociativeArray" and type(resp.json.user) = "roAssociativeArray"
        setSession({ user: resp.json.user })
    end if
    EE_Send(EE_ReqLimits(), "onLimits")
end sub

sub onLimits(event as object)
    resp = event.getData()
    if resp.ok and type(resp.json) = "roAssociativeArray" then setSession({ limits: resp.json })
    EE_Send(EE_ReqPolicy(), "onPolicy")
end sub

sub onPolicy(event as object)
    resp = event.getData()
    if resp.ok and type(resp.json) = "roAssociativeArray" then setSession({ policy: resp.json })
    endDialog()
    resetTo("HomeScreen", {})
    openPendingLink()
end sub

sub setSession(patch as object)
    ee = EE_Session()
    ee.Append(patch)
    m.global.ee = ee
end sub

' ---- beacons ---------------------------------------------------------------
' First-run setup and pairing happen before Home, so they are bracketed with
' AppDialogInitiate / AppDialogComplete; AppLaunchComplete fires when the first
' usable screen is on screen (Home's shelves, or the setup screen itself).

sub beginDialog()
    if not m.launched and not m.dialogBeacon
        m.dialogBeacon = true
        m.top.signalBeacon("AppDialogInitiate")
    end if
end sub

sub endDialog()
    if m.dialogBeacon
        m.dialogBeacon = false
        m.top.signalBeacon("AppDialogComplete")
    end if
end sub

sub onScreenReady()
    ' Not while the first-run dialog is open: the order Roku measures is
    ' AppDialogInitiate, AppDialogComplete, then AppLaunchComplete at Home.
    if not m.launched and not m.dialogBeacon
        m.launched = true
        m.top.signalBeacon("AppLaunchComplete")
    end if
end sub

' ---- navigation ------------------------------------------------------------

sub pushScreen(name as string, params as object)
    screen = CreateObject("roSGNode", name)
    if screen = invalid then return
    if m.screens.Count() > 0 then m.screens[m.screens.Count() - 1].visible = false
    screen.observeField("navigate", "onNavigate")
    screen.observeField("close", "onClose")
    screen.observeField("ready", "onScreenReady")
    m.stack.appendChild(screen)
    m.screens.Push(screen)
    screen.params = params
    screen.setFocus(true)
    if screen.ready then onScreenReady()
end sub

sub popScreen()
    if m.screens.Count() = 0 then return
    screen = m.screens.Pop()
    screen.active = false
    m.stack.removeChild(screen)
    if m.screens.Count() > 0
        top = m.screens[m.screens.Count() - 1]
        top.visible = true
        top.setFocus(true)
        top.resumed = true
    end if
end sub

sub resetTo(name as string, params as object)
    while m.screens.Count() > 0
        screen = m.screens.Pop()
        screen.active = false
        m.stack.removeChild(screen)
    end while
    pushScreen(name, params)
end sub

sub onNavigate(event as object)
    nav = event.getData()
    if type(nav) <> "roAssociativeArray" or nav.screen = invalid then return
    params = nav.params
    if params = invalid then params = {}
    if nav.screen = "@boot"
        ' Setup or pairing finished: reload the session from the registry.
        setSession({ baseUrl: EE_RegRead("serverUrl"), token: EE_RegRead("token") })
        boot()
    else if nav.screen = "@signout"
        signOut()
    else if nav.screen = "@forget"
        signOutLocal()
        EE_RegWrite("serverUrl", "")
        setSession({ baseUrl: "" })
        boot()
    else if nav.reset = true
        resetTo(nav.screen, params)
    else
        pushScreen(nav.screen, params)
    end if
end sub

sub onClose(event as object)
    if event.getData() = true then popScreen()
end sub

sub openPendingLink()
    link = m.pendingLink
    m.pendingLink = invalid
    if link = invalid then return
    if link.kind = "movie"
        pushScreen("DetailScreen", { kind: "movie", id: link.id })
        pushScreen("PlayerScreen", { kind: "movie", id: link.id })
    else if link.kind = "episode"
        pushScreen("PlayerScreen", { kind: "episode", id: link.id })
    else if link.kind = "show"
        pushScreen("DetailScreen", { kind: "show", id: link.id })
    else if link.kind = "live"
        if EE_Session().limits.iptvEnabled = true then pushScreen("PlayerScreen", { kind: "live", id: link.id })
    end if
end sub

' Back: pop to the previous screen; on the root screen let the OS exit the
' channel (returning false), which is what certification expects from Home.
function onKeyEvent(key as string, press as boolean) as boolean
    if not press then return false
    if key = "back" and m.screens.Count() > 1
        popScreen()
        return true
    end if
    return false
end function

' ---- sign-out --------------------------------------------------------------

' Member-initiated: revoke this device's token on the server, then forget it.
sub signOut()
    EE_Send(EE_ReqDevicesSelf(), "onDevicesForSignOut")
end sub

sub onDevicesForSignOut(event as object)
    resp = event.getData()
    jti = ""
    if resp.ok and type(resp.json) = "roAssociativeArray" and type(resp.json.devices) = "roArray"
        for each d in resp.json.devices
            if d.is_current = true then jti = EE_Str(d.jti)
        end for
    end if
    if jti <> ""
        EE_Send(EE_ReqRevokeDevice(jti), "onRevoked")
    else
        ' Offline or already revoked: the local token is dropped regardless.
        signOutLocal()
    end if
end sub

sub onRevoked(event as object)
    signOutLocal()
end sub

' The server rejected the bearer mid-session.
sub onSignedOut()
    if m.global.eeSignedOut = true
        m.global.eeSignedOut = false
        if EE_Session().token <> ""
            showToast("This device was signed out. Link it again.")
            signOutLocal()
        end if
    end if
end sub

sub signOutLocal()
    EE_RegWrite("token", "")
    setSession({ token: "", user: {} })
    resetTo("LinkScreen", {})
end sub

' ---- toast -----------------------------------------------------------------

sub onToast()
    text = m.global.eeToast
    if text <> "" then showToast(text)
end sub

sub showToast(text as string)
    m.toast.text = text
    m.toast.visible = true
    m.toastTimer.control = "stop"
    m.toastTimer.control = "start"
end sub

sub onToastDone()
    m.toast.visible = false
    m.global.eeToast = ""
end sub
