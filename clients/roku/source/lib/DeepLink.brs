' Deep links (launch params and roInput): contentId + mediaType.
' contentId is "<kind>:<id>" with kind movie | episode | show | live, or a bare
' numeric id whose kind comes from mediaType. Returns
' { valid, kind, id, play } - play=false opens the detail/episode list.
function EE_ParseDeepLink(args as dynamic) as object
    none = { valid: false, kind: "", id: "", play: false }
    if type(args) <> "roAssociativeArray" then return none
    contentId = args.contentId
    if contentId = invalid then contentId = args.contentid
    mediaType = args.mediaType
    if mediaType = invalid then mediaType = args.mediatype
    if contentId = invalid then return none
    contentId = EE_Str(contentId).Trim()
    mt = LCase(EE_Str(mediaType).Trim())
    if contentId = "" then return none
    kind = ""
    id = contentId
    colon = Instr(1, contentId, ":")
    if colon > 0
        kind = LCase(Left(contentId, colon - 1))
        id = Mid(contentId, colon + 1)
    else if mt = "movie" or mt = "shortformvideo" or mt = "tvspecial"
        kind = "movie"
    else if mt = "episode"
        kind = "episode"
    else if mt = "series" or mt = "season"
        kind = "show"
    else if mt = "live"
        kind = "live"
    end if
    digits = CreateObject("roRegex", "^[0-9]{1,12}$", "")
    if not digits.IsMatch(id) then return none
    if kind <> "movie" and kind <> "episode" and kind <> "show" and kind <> "live" then return none
    ' A mediaType that contradicts the id's kind is not guessed at.
    if mt <> ""
        ok = false
        if kind = "movie" then ok = (mt = "movie" or mt = "shortformvideo" or mt = "tvspecial")
        if kind = "episode" then ok = (mt = "episode")
        if kind = "show" then ok = (mt = "series" or mt = "season")
        if kind = "live" then ok = (mt = "live")
        if not ok then return none
    end if
    return { valid: true, kind: kind, id: id, play: kind <> "show" }
end function
