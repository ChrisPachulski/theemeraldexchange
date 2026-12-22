' Dumps every request the channel can issue, with the URL, headers and body
' exactly as ApiTask would send them (same builder functions).
sub main()
    base = "http://mock.invalid"
    out = []
    for each req in EE_AllRequests()
        token = "test-device-token"
        headers = EE_RequestHeaders(req, token)
        ' Poster fetches get the bearer from the screen's HttpAgent (EE_AuthArt);
        ' Video fetches rely on the ?t= token in the URL and send no credential.
        if req.issuer = "poster" then headers = { "Authorization": "Bearer " + token }
        if req.issuer = "video" then headers = {}
        ' The body goes out as an object (the off-device interpreter's FormatJson
        ' does not escape a JSON string nested in a string); the Node side
        ' serialises it, as ApiTask's FormatJson(req.body) does on a device.
        queryKeys = []
        for each pair in req.query
            if pair[1] <> invalid and EE_Str(pair[1]) <> "" then queryKeys.Push(pair[0])
        end for
        entry = {
            "id": req.id, "method": req.method, "path": req.path, "auth": req.auth, "issuer": req.issuer,
            "url": Mid(EE_RequestUrl(base, req), Len(base) + 1), "headers": headers, "queryKeys": queryKeys
        }
        if req.body <> invalid then entry["body"] = req.body
        out.Push(entry)
    end for
    print "REQUESTS_JSON:" + FormatJson(out)
end sub
