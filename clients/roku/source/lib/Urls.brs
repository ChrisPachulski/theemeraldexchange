' URL helpers. Pure BrightScript: no SceneGraph, no network, so the same file
' runs on a device and under the off-device interpreter used by the unit tests.

' Normalise what the member typed on the first-run keyboard into an origin
' ("https://host[:port]"). No scheme means https. Returns { ok, url, error }.
function EE_NormalizeServerUrl(raw as dynamic) as object
    if type(raw) <> "String" and type(raw) <> "roString" then return { ok: false, url: "", error: "empty" }
    s = raw.Trim()
    if s = "" then return { ok: false, url: "", error: "empty" }
    lower = LCase(s)
    if Left(lower, 7) <> "http://" and Left(lower, 8) <> "https://"
        if Instr(1, s, "://") > 0 then return { ok: false, url: "", error: "scheme" }
        s = "https://" + s
        lower = LCase(s)
    end if
    schemeLen = 8
    if Left(lower, 7) = "http://" then schemeLen = 7
    rest = Mid(s, schemeLen + 1)
    ' Drop any path, query or fragment (a pasted "/#/link/CODE" page URL).
    for each stopper in ["/", "?", "#"]
        cut = Instr(1, rest, stopper)
        if cut > 0 then rest = Left(rest, cut - 1)
    end for
    if rest = "" then return { ok: false, url: "", error: "host" }
    hostRe = CreateObject("roRegex", "^[A-Za-z0-9.\-]+(:[0-9]{1,5})?$", "")
    if not hostRe.IsMatch(rest) then return { ok: false, url: "", error: "host" }
    return { ok: true, url: Left(lower, schemeLen) + LCase(rest), error: "" }
end function

' Percent-encode one path segment or query value.
function EE_Encode(value as dynamic) as string
    return EE_Str(value).EncodeUriComponent()
end function

' Anything -> string, without BrightScript's leading-space number formatting.
function EE_Str(value as dynamic) as string
    t = type(value)
    if t = "String" or t = "roString" then return value
    if t = "Integer" or t = "roInt" or t = "roInteger" or t = "LongInteger" or t = "roLongInteger" then return value.ToStr()
    if t = "Float" or t = "roFloat" or t = "Double" or t = "roDouble"
        if value = Int(value) then return Int(value).ToStr()
        return Str(value).Trim()
    end if
    if t = "Boolean" or t = "roBoolean"
        if value then return "true"
        return "false"
    end if
    return ""
end function

' [[k, v], ...] -> "?k=v&k2=v2" (empty string for no pairs). Pairs whose value
' is invalid or "" are dropped, as the web client's cleanParams does.
function EE_Query(pairs as dynamic) as string
    if pairs = invalid then return ""
    out = ""
    for each pair in pairs
        v = pair[1]
        if v <> invalid and EE_Str(v) <> ""
            if out = "" then out = "?" else out = out + "&"
            out = out + EE_Encode(pair[0]) + "=" + EE_Encode(v)
        end if
    end for
    return out
end function

' The server hands out root-relative URLs (grants, subtitle files); resolve
' them against the configured origin. Absolute URLs pass through.
function EE_Absolutize(base as string, url as dynamic) as string
    if url = invalid then return ""
    u = EE_Str(url)
    if u = "" then return ""
    if Left(u, 1) = "/" and Left(u, 2) <> "//" then return base + u
    return u
end function

' Path (no origin, no query) of a URL the server gave us: used to key the
' request catalog for stream-token URLs.
function EE_PathOf(url as string) as string
    u = url
    scheme = Instr(1, u, "://")
    if scheme > 0
        slash = Instr(scheme + 3, u, "/")
        if slash = 0 then return "/"
        u = Mid(u, slash)
    end if
    q = Instr(1, u, "?")
    if q > 0 then u = Left(u, q - 1)
    return u
end function

function EE_SameOrigin(base as string, url as string) as boolean
    return Left(url, Len(base) + 1) = base + "/" or url = base
end function

' TMDB artwork goes through the member's own server (never straight to the
' CDN): a bare "/abc.jpg" poster_path or a TMDB CDN URL -> the server image
' route at width w. Anything else -> "". Mirrors src/lib/api/images.ts.
function EE_TmdbImagePath(pathOrUrl as dynamic, w as integer) as string
    if pathOrUrl = invalid then return ""
    p = EE_Str(pathOrUrl)
    name = ""
    prefix = "https://image.tmdb.org/t/p/"
    if Left(p, Len(prefix)) = prefix
        tail = Mid(p, Len(prefix) + 1)
        slash = Instr(1, tail, "/")
        if slash > 0 then name = Mid(tail, slash + 1)
    else if Left(p, 1) = "/" and Left(p, 2) <> "//"
        name = Mid(p, 2)
    end if
    nameRe = CreateObject("roRegex", "^[A-Za-z0-9]{1,64}\.(jpg|png)$", "")
    if name = "" or not nameRe.IsMatch(name) then return ""
    return "/api/media/images/tmdb/" + name + "?w=" + w.ToStr()
end function

function EE_PosterUrl(base as string, pathOrUrl as dynamic, w as integer) as string
    path = EE_TmdbImagePath(pathOrUrl, w)
    if path = "" then return ""
    return base + path
end function
