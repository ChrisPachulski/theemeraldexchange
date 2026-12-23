' Subtitle helpers. The server's sidecar WebVTT is timed against the whole
' title, but an HLS transcode session's clock starts at its resume offset, so
' a sidecar used with an offset session is re-timed here first.

' "00:01:02.500" or "01:02.500" -> milliseconds, or -1.
function EE_VttMillis(stamp as string) as integer
    parts = stamp.Trim().Split(":")
    if parts.Count() < 2 or parts.Count() > 3 then return -1
    secPart = parts[parts.Count() - 1].Replace(",", ".")
    dot = Instr(1, secPart, ".")
    ms = 0
    secs = secPart
    if dot > 0
        secs = Left(secPart, dot - 1)
        frac = Left(Mid(secPart, dot + 1) + "000", 3)
        ms = frac.ToInt()
    end if
    total = secs.ToInt() * 1000 + ms + parts[parts.Count() - 2].ToInt() * 60000
    if parts.Count() = 3 then total = total + parts[0].ToInt() * 3600000
    return total
end function

function EE_VttStamp(ms as integer) as string
    h = ms \ 3600000
    mins = (ms mod 3600000) \ 60000
    s = (ms mod 60000) \ 1000
    f = ms mod 1000
    frac = f.ToStr()
    while Len(frac) < 3
        frac = "0" + frac
    end while
    return EE_Pad2(h) + ":" + EE_Pad2(mins) + ":" + EE_Pad2(s) + "." + frac
end function

' Shift every cue by -offsetSecs. Cues that end before the offset are dropped;
' a cue straddling it is clamped to start at 0. Header, notes and cue settings
' pass through.
function EE_ShiftVtt(text as string, offsetSecs as integer) as string
    if offsetSecs <= 0 then return text
    shift = offsetSecs * 1000
    lines = text.Replace(Chr(13), "").Split(Chr(10))
    out = []
    dropping = false
    arrow = " --> "
    for each line in lines
        at = Instr(1, line, arrow)
        if at > 0
            startMs = EE_VttMillis(Left(line, at - 1))
            rest = Mid(line, at + Len(arrow))
            settings = ""
            sp = Instr(1, rest, " ")
            if sp > 0
                settings = Mid(rest, sp)
                rest = Left(rest, sp - 1)
            end if
            endMs = EE_VttMillis(rest)
            if startMs < 0 or endMs < 0 or endMs - shift <= 0
                dropping = true
                ' A cue identifier line directly above belongs to this cue.
                if out.Count() > 0 and out[out.Count() - 1] <> "" and Instr(1, out[out.Count() - 1], "WEBVTT") = 0 then out.Pop()
            else
                dropping = false
                startMs = startMs - shift
                if startMs < 0 then startMs = 0
                out.Push(EE_VttStamp(startMs) + arrow + EE_VttStamp(endMs - shift) + settings)
            end if
        else if line = ""
            if not dropping then out.Push("")
            dropping = false
        else if not dropping
            out.Push(line)
        end if
    end for
    return out.Join(Chr(10))
end function

' Roku matches caption languages on ISO 639-2 codes; the server stores a mix
' of 2- and 3-letter tags.
function EE_Lang3(code as dynamic) as string
    c = LCase(EE_Str(code).Trim())
    if Len(c) = 3 then return c
    table = {
        "en": "eng", "es": "spa", "fr": "fra", "de": "deu", "it": "ita", "pt": "por", "nl": "nld",
        "sv": "swe", "no": "nor", "da": "dan", "fi": "fin", "pl": "pol", "ru": "rus", "ja": "jpn",
        "ko": "kor", "zh": "zho", "ar": "ara", "he": "heb", "hi": "hin", "tr": "tur", "el": "ell",
        "cs": "ces", "hu": "hun", "ro": "ron", "uk": "ukr", "th": "tha", "vi": "vie", "id": "ind"
    }
    if table[c] <> invalid then return table[c]
    return "und"
end function

function EE_LangName(code as dynamic) as string
    c = EE_Lang3(code)
    names = {
        "eng": "English", "spa": "Spanish", "fra": "French", "fre": "French", "deu": "German", "ger": "German",
        "ita": "Italian", "por": "Portuguese", "nld": "Dutch", "dut": "Dutch", "swe": "Swedish", "nor": "Norwegian",
        "dan": "Danish", "fin": "Finnish", "pol": "Polish", "rus": "Russian", "jpn": "Japanese", "kor": "Korean",
        "zho": "Chinese", "chi": "Chinese", "ara": "Arabic", "heb": "Hebrew", "hin": "Hindi", "tur": "Turkish"
    }
    if names[c] <> invalid then return names[c]
    if c = "und" or c = "" then return "Unknown"
    return UCase(c)
end function

' Picker rows for the Video node's availableAudioTracks ([{ Track, Language, Name }]).
function EE_AudioOptions(tracks as dynamic, current as dynamic) as object
    out = []
    if type(tracks) <> "roArray" then return out
    i = 1
    for each t in tracks
        label = EE_Str(t.Name)
        lang = EE_LangName(t.Language)
        if label = "" or LCase(label) = LCase(EE_Str(t.Language)) then label = lang
        if label = "Unknown" then label = "Track " + i.ToStr()
        out.Push({ label: label, value: EE_Str(t.Track), selected: EE_Str(t.Track) = EE_Str(current) })
        i = i + 1
    end for
    return out
end function

' Picker rows for availableSubtitleTracks ([{ TrackName, Language, Description }]),
' led by "Off".
function EE_SubtitleOptions(tracks as dynamic, current as dynamic, captionsOn as boolean) as object
    out = [{ label: "Off", value: "", selected: not captionsOn }]
    if type(tracks) <> "roArray" then return out
    for each t in tracks
        label = EE_Str(t.Description)
        if label = "" then label = EE_LangName(t.Language)
        out.Push({ label: label, value: EE_Str(t.TrackName), selected: captionsOn and EE_Str(t.TrackName) = EE_Str(current) })
    end for
    return out
end function
