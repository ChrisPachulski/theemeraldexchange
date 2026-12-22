sub Test_Resume()
    T_Eq("complete: last 30s", EE_IsComplete(3451, 3480), true)
    T_Eq("complete: not before the tail", EE_IsComplete(3000, 3480), false)
    T_Eq("complete: 95%", EE_IsComplete(9700, 10200), true)
    T_Eq("complete: short title uses 10% tail", EE_IsComplete(91, 100), true)
    T_Eq("complete: short title mid", EE_IsComplete(80, 100), false)
    T_Eq("complete: unknown duration", EE_IsComplete(50, invalid), false)
    T_Eq("resume: saved position", EE_ResumeStart({ completed: false, positionSecs: 1200, durationSecs: 3480 }), 1200)
    T_Eq("resume: completed restarts", EE_ResumeStart({ completed: true, positionSecs: 1200, durationSecs: 3480 }), 0)
    T_Eq("resume: barely started restarts", EE_ResumeStart({ completed: false, positionSecs: 3, durationSecs: 3480 }), 0)
    T_Eq("resume: in the tail restarts", EE_ResumeStart({ completed: false, positionSecs: 3470, durationSecs: 3480 }), 0)
    T_Eq("resume: no row", EE_ResumeStart(invalid), 0)

    a = EE_AbsoluteProgress("hls", 3480, 1200, 60, 75)
    T_Eq("hls progress adds the session offset", a.position, 1260)
    T_Eq("hls duration is the grant's", a.dur, 3480)
    b = EE_AbsoluteProgress("progressive", 10200, 1200, 60, 10190)
    T_Eq("progressive ignores the offset", b.position, 60)
    T_Eq("progressive uses the player duration", b.dur, 10190)
    T_Eq("progressive falls back to grant duration", EE_AbsoluteProgress("progressive", 10200, 0, 60, 0).dur, 10200)
    T_Eq("progress completes near the end", EE_AbsoluteProgress("hls", 3480, 3400, 60, 80).completed, true)

    T_Eq("watch body", EE_WatchBody("episode", 31, 120.7, 3480.2, false), { media_kind: "episode", media_id: 31, position_secs: 120, duration_secs: 3480, completed: false })
    T_Eq("watch body without duration", EE_WatchBody("movie", 7, -4, invalid, true), { media_kind: "movie", media_id: 7, position_secs: 0, completed: true })

    T_Eq("seek inside session", EE_PlanSeek(1300, 1200, 400, 3480), { kind: "player", secs: 100 })
    T_Eq("seek before floor regrants", EE_PlanSeek(900, 1200, 400, 3480), { kind: "regrant", secs: 900 })
    T_Eq("seek past produced edge regrants", EE_PlanSeek(2000, 1200, 400, 3480), { kind: "regrant", secs: 2000 })
    T_Eq("seek within edge grace stays", EE_PlanSeek(1604, 1200, 400, 3480), { kind: "player", secs: 404 })
    T_Eq("seek with unknown edge stays", EE_PlanSeek(3000, 1200, invalid, 3480), { kind: "player", secs: 1800 })
    T_Eq("seek clamps below zero", EE_PlanSeek(-50, 0, 400, 3480), { kind: "player", secs: 0 })
    T_Eq("seek clamps to just before the end", EE_PlanSeek(9999, 0, invalid, 3480), { kind: "player", secs: 3478 })
    T_Eq("progressive seek never regrants", EE_PlanSeek(9000, 0, invalid, 10200).kind, "player")
    T_Eq("seek step grows", [EE_SeekStep(0), EE_SeekStep(5), EE_SeekStep(12), EE_SeekStep(30)], [10, 30, 60, 180])

    eps = EE_MapEpisodes(T_Fixture("episodes"))
    T_Eq("next episode in season", EE_NextEpisode(eps, 31).id, 32)
    T_Eq("next episode crosses seasons", EE_NextEpisode(eps, 32).id, 40)
    T_Eq("no next after the last", EE_NextEpisode(eps, 40), invalid)
    T_Eq("a special does not lead into season 1", EE_NextEpisode(eps, 30), invalid)
    T_Eq("unknown current", EE_NextEpisode(eps, 999), invalid)

    T_Eq("time h:mm:ss", EE_FormatTime(3725), "1:02:05")
    T_Eq("time m:ss", EE_FormatTime(65), "1:05")
    T_Eq("time invalid", EE_FormatTime(invalid), "0:00")
    T_Eq("fraction clamps", EE_ProgressFraction(200, 100), 1)
    T_Eq("fraction unknown", EE_ProgressFraction(20, invalid), 0)
end sub

sub Test_Epg()
    T_Eq("iso Z", EE_ParseIso("2026-01-02T03:04:05Z"), 1767323045)
    T_Eq("iso millis + offset", EE_ParseIso("2026-01-02T03:04:05.123+01:00"), 1767319445)
    T_Eq("iso negative offset no colon", EE_ParseIso("2026-01-01T19:04:05-0800"), 1767323045)
    T_Eq("iso space separator, no zone", EE_ParseIso("2026-01-02 03:04:05"), 1767323045)
    T_Eq("iso no seconds", EE_ParseIso("2026-01-02T03:04Z"), 1767323040)
    T_Eq("iso garbage", EE_ParseIso("soon"), invalid)
    T_Eq("iso bad month", EE_ParseIso("2026-13-02T03:04:05Z"), invalid)
    T_Eq("iso round trip", EE_IsoFromSecs(1767323045), "2026-01-02T03:04:05Z")
    T_Eq("iso leap day", EE_IsoFromSecs(951782400), "2000-02-29T00:00:00Z")
    T_Eq("iso epoch", EE_IsoFromSecs(0), "1970-01-01T00:00:00Z")
    T_Eq("iso year end", EE_IsoFromSecs(1798761599), "2026-12-31T23:59:59Z")

    w = EE_GuideWindow(1767323045, 3)
    T_Eq("window floors to the half hour", w.fromIso, "2026-01-02T03:00:00Z")
    T_Eq("window length", w.toIso, "2026-01-02T06:00:00Z")
    T_Eq("window at :45 floors to :30", EE_GuideWindow(1767325500, 1).fromIso, "2026-01-02T03:30:00Z")

    progs = [
        { start_utc: "2026-01-02T04:00:00Z", stop_utc: "2026-01-02T09:00:00Z", title: invalid },
        { start_utc: "2026-01-02T02:30:00Z", stop_utc: "2026-01-02T03:30:00Z", title: "A", description: "d" },
        { start_utc: "2026-01-02T03:15:00Z", stop_utc: "2026-01-02T03:45:00Z", title: "Overlap" },
        { start_utc: "2026-01-02T01:00:00Z", stop_utc: "2026-01-02T02:00:00Z", title: "Before" },
        { start_utc: "bad", stop_utc: "2026-01-02T05:00:00Z", title: "Bad" },
        { start_utc: "2026-01-02T05:00:00Z", stop_utc: "2026-01-02T05:00:00Z", title: "Zero" }
    ]
    c = EE_GuideCells(progs, w.fromSecs, w.toSecs, 1767323045, 8)
    T_Eq("cells: count (A, trimmed overlap, gap, untitled)", c.Count(), 4)
    T_Eq("cells: first is clipped to the window start", [c[0].title, c[0].x, c[0].w], ["A", 0, 240])
    T_Eq("cells: clipped cell keeps full programme times for DVR", c[0].startUtc, "2026-01-02T02:30:00Z")
    T_Eq("cells: overlap is trimmed to start after the previous", [c[1].title, c[1].x, c[1].w], ["Overlap", 240, 120])
    T_Eq("cells: gap filled", [c[2].title, c[2].isGap, c[2].x, c[2].w], ["No information", true, 360, 120])
    T_Eq("cells: null title", c[3].title, "Untitled")
    T_Eq("cells: last is clipped to the window end", c[3].x + c[3].w, 1440)
    T_Eq("cells: now flag", [c[0].isNow, c[1].isNow], [true, false])
    T_Eq("cells: now index", EE_NowCellIndex(c), 0)
    total = 0
    for each cell in c
        total = total + cell.w
    end for
    T_Eq("cells: row spans the whole window", total, 1440)
    empty = EE_GuideCells([], w.fromSecs, w.toSecs, 1767323045, 8)
    T_Eq("cells: no data is one full-width gap", [empty.Count(), empty[0].w, empty[0].isGap], [1, 1440, true])
    T_Eq("cells: invalid programmes", EE_GuideCells(invalid, w.fromSecs, w.toSecs, 1767323045, 8).Count(), 1)

    T_Eq("record: airing programme", EE_CanRecord(c[0], 1767323045), true)
    T_Eq("record: gap", EE_CanRecord(c[2], 1767323045), false)
    T_Eq("record: ended programme", EE_CanRecord(c[0], 1767330000), false)
    T_Eq("record: programme running past the window is judged by its real end", EE_CanRecord(c[3], 1767340000), true)
    T_Eq("dvr body", EE_DvrInput({ streamId: 101, name: "One" }, c[0]), { channel_stream_id: 101, channel_name: "One", title: "A", start_utc: "2026-01-02T02:30:00Z", stop_utc: "2026-01-02T03:30:00Z" })

    T_Eq("clock label", EE_ClockLabel(1767323045, -18000), "10:04 PM")
    T_Eq("clock label midnight", EE_ClockLabel(1767312000, 0), "12:00 AM")
    T_Eq("clock label noon", EE_ClockLabel(1767355200, 0), "12:00 PM")
    ticks = EE_GuideTicks(w.fromSecs, w.toSecs, 0, 8)
    T_Eq("ticks every half hour", ticks.Count(), 6)
    T_Eq("tick positions", [ticks[0].x, ticks[1].x, ticks[1].label], [0, 240, "3:30 AM"])
end sub
