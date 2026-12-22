' Pair by link code. All decisions come from the pure state machine in
' source/lib/LinkFlow.brs; this screen only renders it and runs its effects.
sub init()
    m.code = m.top.findNode("code")
    m.url = m.top.findNode("url")
    m.status = m.top.findNode("status")
    m.buttons = m.top.findNode("buttons")
    m.pollTimer = m.top.findNode("pollTimer")
    m.tick = m.top.findNode("tick")
    m.buttons.buttons = ["Get a new code", "Change server"]
    m.buttons.observeField("buttonSelected", "onButton")
    m.pollTimer.observeField("fire", "onPollDue")
    m.tick.observeField("fire", "onTick")
    m.top.observeField("focusedChild", "onFocus")
    m.top.observeField("active", "onActive")
    m.top.observeField("params", "onParams")
    m.state = EE_LinkInitial(EE_DeviceId())
end sub

sub onParams()
    m.tick.control = "start"
    apply(EE_LinkReduce(m.state, { type: "begin", now: EE_Now() }))
end sub

sub onFocus()
    if m.top.hasFocus() then m.buttons.setFocus(true)
end sub

sub onActive()
    if not m.top.active
        m.pollTimer.control = "stop"
        m.tick.control = "stop"
    end if
end sub

sub apply(state as object)
    m.state = state
    for each effect in state.effects
        if effect.type = "start"
            EE_Send(EE_ReqLinkStart(state.deviceId, EE_DeviceName()), "onStartResult")
        else if effect.type = "poll"
            m.pollTimer.control = "stop"
            m.pollTimer.duration = effect.afterSecs
            m.pollTimer.control = "start"
        else if effect.type = "store"
            EE_RegWrite("token", effect.token)
            if effect.serverId <> "" then EE_RegWrite("serverId", effect.serverId)
        end if
    end for
    render()
    if state.phase = "authorized"
        m.tick.control = "stop"
        m.top.navigate = { screen: "@boot" }
    end if
end sub

sub render()
    s = m.state
    m.code.text = EE_FormatLinkCode(s.code)
    m.url.text = EE_LinkDisplayUrl(s.verifyUrl)
    m.top.ready = true
    if s.phase = "starting"
        m.status.text = "Getting a code ..."
    else if s.phase = "pending"
        left = s.expiresAt - EE_Now()
        if left < 0 then left = 0
        m.status.text = "Waiting for approval. This code expires in " + EE_FormatTime(left) + "."
    else if s.phase = "authorized"
        m.status.text = "Linked. Loading your library ..."
    else if s.phase = "expired"
        m.status.text = "The code expired. Choose Get a new code to try again."
    else if s.phase = "denied"
        m.status.text = "That code can no longer be used. Choose Get a new code."
    else if s.phase = "unavailable"
        m.status.text = "The server can't link devices right now. Check it is online, then get a new code."
    else if s.phase = "error"
        if s.message = "rate_limited"
            m.status.text = "Too many attempts. Wait a minute, then get a new code."
        else
            m.status.text = "Linking failed (" + s.message + "). Choose Get a new code."
        end if
    end if
end sub

sub onStartResult(event as object)
    resp = event.getData()
    apply(EE_LinkReduce(m.state, { type: "start_result", status: resp.status, json: resp.json, now: EE_Now() }))
end sub

sub onPollDue()
    if m.state.phase <> "pending" then return
    EE_Send(EE_ReqLinkPoll(m.state.code, m.state.deviceId), "onPollResult")
end sub

sub onPollResult(event as object)
    resp = event.getData()
    apply(EE_LinkReduce(m.state, { type: "poll_result", status: resp.status, json: resp.json, now: EE_Now() }))
end sub

sub onTick()
    before = m.state.phase
    state = EE_LinkReduce(m.state, { type: "tick", now: EE_Now() })
    if state.phase <> before then apply(state) else render()
end sub

sub onButton()
    if m.buttons.buttonSelected = 0
        m.pollTimer.control = "stop"
        apply(EE_LinkReduce(m.state, { type: "retry", now: EE_Now() }))
    else
        m.top.navigate = { screen: "@forget" }
    end if
end sub
