' EPG maths: ISO-8601 <-> epoch seconds, the guide window, and laying
' programmes out as cells clipped to that window. Pure; no roDateTime, so the
' results are identical on a device and under the test interpreter.

' Days since 1970-01-01 for a proleptic Gregorian date.
function EE_DaysFromCivil(year as integer, mo as integer, d as integer) as integer
    y = year
    if mo <= 2 then y = y - 1
    era = y \ 400
    if y < 0 then era = (y - 399) \ 400
    yoe = y - era * 400
    mp = (mo + 9) mod 12
    doy = (153 * mp + 2) \ 5 + d - 1
    doe = yoe * 365 + yoe \ 4 - yoe \ 100 + doy
    return era * 146097 + doe - 719468
end function

' "2026-01-02T03:04:05Z", "...05.123Z", "...05+01:00", "2026-01-02 03:04:05"
' -> epoch seconds (LongInteger), or invalid when it does not parse.
function EE_ParseIso(value as dynamic) as dynamic
    s = EE_Str(value).Trim()
    re = CreateObject("roRegex", "^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2})(?::(\d{2}))?(?:\.\d+)?(Z|[+-]\d{2}:?\d{2})?$", "i")
    g = re.Match(s)
    if g.Count() < 6 then return invalid
    y = g[1].ToInt()
    mo = g[2].ToInt()
    d = g[3].ToInt()
    h = g[4].ToInt()
    mi = g[5].ToInt()
    sec = 0
    if g.Count() > 6 and g[6] <> "" then sec = g[6].ToInt()
    if mo < 1 or mo > 12 or d < 1 or d > 31 or h > 23 or mi > 59 or sec > 60 then return invalid
    days& = EE_DaysFromCivil(y, mo, d)
    total& = days& * 86400 + h * 3600 + mi * 60 + sec
    if g.Count() > 7 and g[7] <> "" and LCase(g[7]) <> "z"
        tz = g[7].Replace(":", "")
        offset = Mid(tz, 2, 2).ToInt() * 3600 + Mid(tz, 4, 2).ToInt() * 60
        if Left(tz, 1) = "-" then offset = -offset
        total& = total& - offset
    end if
    return total&
end function

function EE_Pad2(value as dynamic) as string
    n = Int(value)
    if n < 10 then return "0" + n.ToStr()
    return n.ToStr()
end function

' Epoch seconds -> "YYYY-MM-DDTHH:MM:SSZ".
function EE_IsoFromSecs(secs as dynamic) as string
    total& = secs
    days& = total& \ 86400
    rem& = total& - days& * 86400
    if rem& < 0
        rem& = rem& + 86400
        days& = days& - 1
    end if
    z& = days& + 719468
    era& = z& \ 146097
    doe& = z& - era& * 146097
    yoe& = (doe& - doe& \ 1460 + doe& \ 36524 - doe& \ 146096) \ 365
    y& = yoe& + era& * 400
    doy& = doe& - (365 * yoe& + yoe& \ 4 - yoe& \ 100)
    mp& = (5 * doy& + 2) \ 153
    d& = doy& - (153 * mp& + 2) \ 5 + 1
    mon& = mp& + 3
    if mp& >= 10 then mon& = mp& - 9
    if mon& <= 2 then y& = y& + 1
    r% = rem&
    return y&.ToStr() + "-" + EE_Pad2(mon&) + "-" + EE_Pad2(d&) + "T" + EE_Pad2(r% \ 3600) + ":" + EE_Pad2((r% mod 3600) \ 60) + ":" + EE_Pad2(r% mod 60) + "Z"
end function

' The guide shows `hours` from the half hour at or before now.
function EE_GuideWindow(nowSecs as dynamic, hours as integer) as object
    n& = nowSecs
    from& = n& - (n& mod 1800)
    to& = from& + hours * 3600
    return { fromSecs: from&, toSecs: to&, fromIso: EE_IsoFromSecs(from&), toIso: EE_IsoFromSecs(to&) }
end function

' Programmes -> cells clipped to [fromSecs, toSecs), sorted, overlaps trimmed,
' gaps filled with a "No information" cell so every row spans the whole
' window. x/w are pixels at pxPerMin. Each cell:
'   { title, description, startSecs, stopSecs, x, w, isNow, isGap, startUtc, stopUtc }
function EE_GuideCells(programmes as dynamic, fromSecs as dynamic, toSecs as dynamic, nowSecs as dynamic, pxPerMin as integer) as object
    f& = fromSecs
    t& = toSecs
    n& = nowSecs
    parsed = []
    if programmes <> invalid
        for each p in programmes
            a = EE_ParseIso(p.start_utc)
            b = EE_ParseIso(p.stop_utc)
            if a <> invalid and b <> invalid
                if b > a and b > f& and a < t&
                    parsed.Push({ a: a, b: b, p: p })
                end if
            end if
        end for
    end if
    parsed.SortBy("a")
    cells = []
    cursor& = f&
    for each item in parsed
        a& = item.a
        b& = item.b
        if a& < cursor& then a& = cursor&
        if b& > t& then b& = t&
        if b& > a&
            if a& > cursor& then cells.Push(EE_GuideCell(invalid, cursor&, a&, f&, n&, pxPerMin))
            cells.Push(EE_GuideCell(item, a&, b&, f&, n&, pxPerMin))
            cursor& = b&
        end if
    end for
    if cursor& < t& then cells.Push(EE_GuideCell(invalid, cursor&, t&, f&, n&, pxPerMin))
    return cells
end function

function EE_GuideCell(item as dynamic, a as dynamic, b as dynamic, fromSecs as dynamic, nowSecs as dynamic, pxPerMin as integer) as object
    a& = a
    b& = b
    f& = fromSecs
    n& = nowSecs
    x% = ((a& - f&) * pxPerMin) \ 60
    w% = ((b& - a&) * pxPerMin) \ 60
    cell = {
        title: "No information", description: "", startSecs: a&, stopSecs: b&,
        x: x%, w: w%, isNow: (a& <= n& and n& < b&), isGap: true, startUtc: "", stopUtc: ""
    }
    if item <> invalid
        cell.isGap = false
        title = EE_Str(item.p.title)
        if title = "" then title = "Untitled"
        cell.title = title
        cell.description = EE_Str(item.p.description)
        ' The un-clipped programme times: what a DVR request must carry.
        cell.startUtc = EE_Str(item.p.start_utc)
        cell.stopUtc = EE_Str(item.p.stop_utc)
        cell.fullStartSecs = item.a
        cell.fullStopSecs = item.b
    end if
    return cell
end function

' Index of the cell on air at nowSecs (0 when none is).
function EE_NowCellIndex(cells as object) as integer
    i = 0
    for each c in cells
        if c.isNow then return i
        i = i + 1
    end for
    return 0
end function

' A programme can be scheduled while it has not ended (the server answers
' already_ended otherwise) and it is real guide data, not a gap.
function EE_CanRecord(cell as dynamic, nowSecs as dynamic) as boolean
    if type(cell) <> "roAssociativeArray" then return false
    if cell.isGap = true then return false
    if cell.startUtc = "" or cell.stopUtc = "" then return false
    n& = nowSecs
    stop& = cell.stopSecs
    if cell.fullStopSecs <> invalid then stop& = cell.fullStopSecs
    return stop& > n&
end function

' POST /api/dvr/recordings body for a guide cell.
function EE_DvrInput(channel as object, cell as object) as object
    return {
        channel_stream_id: channel.streamId,
        channel_name: channel.name,
        title: cell.title,
        start_utc: cell.startUtc,
        stop_utc: cell.stopUtc
    }
end function

' Epoch seconds + the device's UTC offset -> "7:05 PM".
function EE_ClockLabel(secs as dynamic, tzOffsetSecs as integer) as string
    local& = secs
    local& = local& + tzOffsetSecs
    day% = local& mod 86400
    if day% < 0 then day% = day% + 86400
    h = day% \ 3600
    mins = (day% mod 3600) \ 60
    suffix = "AM"
    if h >= 12 then suffix = "PM"
    h12 = h mod 12
    if h12 = 0 then h12 = 12
    return h12.ToStr() + ":" + EE_Pad2(mins) + " " + suffix
end function

' Half-hour column headers for the window: [{ label, x }].
function EE_GuideTicks(fromSecs as dynamic, toSecs as dynamic, tzOffsetSecs as integer, pxPerMin as integer) as object
    ticks = []
    f& = fromSecs
    t& = toSecs
    cur& = f&
    while cur& < t&
        x% = ((cur& - f&) * pxPerMin) \ 60
        ticks.Push({ label: EE_ClockLabel(cur&, tzOffsetSecs), x: x% })
        cur& = cur& + 1800
    end while
    return ticks
end function
