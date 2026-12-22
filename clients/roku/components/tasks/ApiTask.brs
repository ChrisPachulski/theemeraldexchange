' One HTTP request per task instance (roUrlTransfer is not allowed on the
' render thread). The request is a catalog entry from source/lib/Requests.brs.
sub init()
    m.top.functionName = "execute"
end sub

sub execute()
    req = m.top.request
    url = EE_RequestUrl(m.top.baseUrl, req)
    xfer = CreateObject("roUrlTransfer")
    port = CreateObject("roMessagePort")
    xfer.SetMessagePort(port)
    xfer.SetUrl(url)
    if LCase(Left(url, 8)) = "https://"
        xfer.SetCertificatesFile("common:/certs/ca-bundle.crt")
        xfer.InitClientCertificates()
    end if
    xfer.EnableEncodings(true)
    xfer.RetainBodyOnError(true)
    headers = EE_RequestHeaders(req, m.top.token)
    for each name in headers
        xfer.AddHeader(name, headers[name])
    end for

    started = false
    if req.method = "GET"
        started = xfer.AsyncGetToString()
    else if req.method = "POST"
        body = ""
        if req.body <> invalid then body = FormatJson(req.body)
        started = xfer.AsyncPostFromString(body)
    else
        xfer.SetRequest(req.method)
        started = xfer.AsyncGetToString()
    end if

    ' The playback grant waits for the transcoder's first segment server-side.
    timeoutMs = 20000
    if req.id = "media.playback" or req.id = "iptv.live.grant" then timeoutMs = 60000

    result = { ok: false, status: 0, json: invalid, tag: m.top.tag, id: req.id, saved: "" }
    if started
        msg = wait(timeoutMs, port)
        if type(msg) = "roUrlEvent"
            result.status = msg.GetResponseCode()
            text = msg.GetString()
            result.ok = result.status >= 200 and result.status < 300
            if m.top.saveTo <> ""
                if result.ok and text <> ""
                    if m.top.vttShiftSecs > 0 then text = EE_ShiftVtt(text, m.top.vttShiftSecs)
                    if WriteAsciiFile(m.top.saveTo, text) then result.saved = m.top.saveTo
                end if
            else if text <> ""
                result.json = ParseJson(text)
            end if
        else
            xfer.AsyncCancel()
        end if
    end if
    m.top.response = result
end sub
