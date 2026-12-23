' Link-code pairing as a pure state machine: (state, event) -> state with an
' `effects` list the screen carries out. No timers, no network in here.
'
' phases  idle -> starting -> pending -> authorized
'                                    \-> expired   (auto-restarts, capped)
'                                    \-> denied    (code unknown / consumed)
'                                    \-> unavailable (server cannot pair)
'                                    \-> error     (bad request; manual retry)
' events  { type: "begin", now }
'         { type: "start_result", status, json, now }
'         { type: "poll_result",  status, json, now }
'         { type: "tick", now }
'         { type: "retry", now }
' effects { type: "start" }                       issue POST link/start
'         { type: "poll", afterSecs }             issue POST link/poll later
'         { type: "store", token, serverId, user } persist the device bearer

function EE_LinkInitial(deviceId as string) as object
    return {
        phase: "idle", deviceId: deviceId, code: "", verifyUrl: "", expiresAt: 0,
        interval: 2, restarts: 0, failures: 0, message: "", effects: []
    }
end function

function EE_LinkMaxAutoRestarts() as integer
    return 3
end function

function EE_LinkReduce(state as object, event as object) as object
    s = {}
    s.Append(state)
    s.effects = []
    t = event.type

    if t = "begin" or t = "retry"
        s.phase = "starting"
        s.code = ""
        s.verifyUrl = ""
        s.message = ""
        s.failures = 0
        if t = "retry" then s.restarts = 0
        s.effects = [{ type: "start" }]
        return s
    end if

    if t = "start_result"
        if s.phase <> "starting" then return s
        j = event.json
        if event.status = 200 and type(j) = "roAssociativeArray" and EE_Str(j.code) <> ""
            s.phase = "pending"
            s.code = EE_Str(j.code)
            s.verifyUrl = EE_Str(j.verify_url)
            ttl = EE_Num(j.expires_in, 600)
            s.interval = EE_Clamp(EE_Num(j.interval, 2), 1, 30)
            s.expiresAt = event.now + ttl
            s.failures = 0
            s.effects = [{ type: "poll", afterSecs: s.interval }]
            return s
        end if
        if event.status = 429
            s.phase = "error"
            s.message = "rate_limited"
            return s
        end if
        if event.status >= 400 and event.status < 500
            s.phase = "error"
            s.message = EE_ErrorCode(j, "start_rejected")
            return s
        end if
        ' 5xx on start: the server has no device-token secret (it cannot pair)
        ' or is down; either way there is no code to show.
        s.phase = "unavailable"
        s.message = "server_unavailable"
        return s
    end if

    if t = "tick"
        if s.phase = "pending" and event.now >= s.expiresAt then return EE_LinkExpire(s)
        return s
    end if

    if t = "poll_result"
        if s.phase <> "pending" then return s
        if event.now >= s.expiresAt then return EE_LinkExpire(s)
        j = event.json
        if event.status = 200 and type(j) = "roAssociativeArray"
            st = EE_Str(j.status)
            if st = "authorized" and EE_Str(j.token) <> ""
                s.phase = "authorized"
                s.effects = [{ type: "store", token: EE_Str(j.token), serverId: EE_Str(j.server_id), user: j.user }]
                return s
            end if
            if st = "denied"
                if EE_Str(j.reason) = "expired" then return EE_LinkExpire(s)
                s.phase = "denied"
                s.message = EE_Str(j.reason)
                return s
            end if
            ' "pending" (or an unknown status, treated the same): keep polling.
            s.failures = 0
            s.effects = [{ type: "poll", afterSecs: s.interval }]
            return s
        end if
        if event.status = 400
            s.phase = "error"
            s.message = EE_ErrorCode(j, "invalid_request")
            return s
        end if
        ' 429, 5xx, or no response: back off, keep the same code until it expires.
        s.failures = s.failures + 1
        s.effects = [{ type: "poll", afterSecs: EE_LinkBackoff(s.interval, s.failures) }]
        return s
    end if

    return s
end function

function EE_LinkExpire(s as object) as object
    if s.restarts < EE_LinkMaxAutoRestarts()
        s.restarts = s.restarts + 1
        s.phase = "starting"
        s.code = ""
        s.verifyUrl = ""
        s.effects = [{ type: "start" }]
        return s
    end if
    s.phase = "expired"
    s.code = ""
    s.effects = []
    return s
end function

function EE_LinkBackoff(interval as integer, failures as integer) as integer
    wait = interval
    i = 0
    while i < failures and wait < 30
        wait = wait * 2
        i = i + 1
    end while
    return EE_Clamp(wait, interval, 30)
end function

' "ABCDEFGH" -> "ABCD-EFGH" (the claim route strips the dash).
function EE_FormatLinkCode(code as string) as string
    if Len(code) <> 8 then return code
    return Left(code, 4) + "-" + Mid(code, 5)
end function

' "https://host/#/link/CODE" -> "host/#/link" for the big on-screen prompt.
function EE_LinkDisplayUrl(verifyUrl as string) as string
    u = verifyUrl
    scheme = Instr(1, u, "://")
    if scheme > 0 then u = Mid(u, scheme + 3)
    tail = Instr(1, u, "/#/link/")
    if tail > 0 then u = Left(u, tail + 6)
    return u
end function

function EE_ErrorCode(json as dynamic, fallback as string) as string
    if type(json) = "roAssociativeArray"
        if EE_Str(json.reason) <> "" then return EE_Str(json.reason)
        if EE_Str(json.error) <> "" then return EE_Str(json.error)
    end if
    return fallback
end function

function EE_Num(value as dynamic, fallback as integer) as integer
    t = type(value)
    if t = "Integer" or t = "roInt" or t = "roInteger" or t = "LongInteger" or t = "roLongInteger" then return value
    if t = "Float" or t = "roFloat" or t = "Double" or t = "roDouble" then return Int(value)
    return fallback
end function

function EE_Clamp(v as integer, lo as integer, hi as integer) as integer
    if v < lo then return lo
    if v > hi then return hi
    return v
end function
