"""Aggregate the journal into summary.json / summary.md.

Nothing here knows a title's name or path: titles are salted keys, and the
sealed-set grade keeps only per-class numbers.
"""
import statistics
import time

from . import bdrate


def _mean(values):
    values = [v for v in values if v is not None]
    return round(sum(values) / len(values), 3) if values else None


def _arm_points(records):
    """{(title, group): {"scenes": [...], "arms": {arm_id: aggregate}}}.

    Only scenes on which every arm that has any result for that title and
    group succeeded are used, so every arm of a curve is averaged over the
    same pictures even when a run stopped part-way through a title.
    """
    ok = [r for r in records if r.get("status") == "ok"]
    by = {}
    for r in ok:
        by.setdefault((r["title"], r["group"]), {}).setdefault(r["arm"], {})[r["scene"]] = r
    out = {}
    for tg, arms in by.items():
        common = set.intersection(*(set(scenes) for scenes in arms.values()))
        if not common:
            continue
        agg = {}
        for arm_id, scenes in arms.items():
            rows = [scenes[s] for s in sorted(common)]
            first = rows[0]
            agg[arm_id] = {
                "family": first["family"],
                "baseline": bool(first.get("baseline")),
                "video_encoder": first.get("video_encoder"),
                "target": first.get("target"),
                "out_height": first.get("out_height"),
                "reference": first.get("reference"),
                "kbps": _mean([r["video_kbps"] for r in rows]),
                "vmaf_mean": _mean([r["vmaf"]["mean"] for r in rows]),
                "vmaf_harmonic_mean": _mean([r["vmaf"]["harmonic_mean"] for r in rows]),
                "vmaf_p5": _mean([r["vmaf"]["p5"] for r in rows]),
                "vmaf_p1": _mean([r["vmaf"]["p1"] for r in rows]),
                "vmaf_min": min(r["vmaf"]["min"] for r in rows),
                "encode_speed": _mean([r.get("encode_speed") for r in rows]),
                "misaligned_scenes": sum(1 for r in rows if r.get("align_offset")),
            }
        out[tg] = {"scenes": sorted(common), "arms": agg}
    return out


def _baseline_full(records):
    """{(title, group): the baseline arm over EVERY scene it finished}.

    Curves compare arms on the scenes they share, which can be few early in a
    run; the baseline's own headline numbers should not shrink with them.
    """
    rows = {}
    for r in records:
        if r.get("status") == "ok" and r.get("baseline"):
            rows.setdefault((r["title"], r["group"]), []).append(r)
    return {
        tg: {
            "scenes": len(rs),
            "kbps": _mean([r["video_kbps"] for r in rs]),
            "vmaf_mean": _mean([r["vmaf"]["mean"] for r in rs]),
            "vmaf_p5": _mean([r["vmaf"]["p5"] for r in rs]),
            "vmaf_min": min(r["vmaf"]["min"] for r in rs),
        }
        for tg, rs in rows.items()
    }


def _families(arms):
    fams = {}
    for arm in arms.values():
        fams.setdefault(arm["family"], []).append(arm)
    return fams


def analyse_group(arms, anchor_family, targets):
    """RD comparisons for one title and group."""
    fams = _families(arms)
    baseline = next((a for a in arms.values() if a["baseline"]), None)
    anchor = fams.get(anchor_family, [])
    # The baseline is a point on the anchor curve (today's encoder at today's rate).
    anchor_pts = [(a["kbps"], a["vmaf_mean"]) for a in anchor + ([baseline] if baseline else [])]
    anchor_p5 = [(a["kbps"], a["vmaf_p5"]) for a in anchor + ([baseline] if baseline else [])]
    out = {"baseline": baseline, "bd_rate": {}, "bits_at": {}}
    curves = {anchor_family: anchor_pts}
    for fam, members in fams.items():
        if fam == anchor_family or len(members) < 2:
            continue
        pts = [(a["kbps"], a["vmaf_mean"]) for a in members]
        curves[fam] = pts
        res = bdrate.bd_rate(anchor_pts, pts)
        res["bd_rate_p5_pct"] = bdrate.bd_rate(
            anchor_p5, [(a["kbps"], a["vmaf_p5"]) for a in members]
        )["bd_rate_pct"]
        out["bd_rate"][fam] = res
    wanted = {f"vmaf_{t:g}": t for t in targets}
    if baseline:
        wanted["baseline_vmaf"] = baseline["vmaf_mean"]
    for name, quality in wanted.items():
        row = {"vmaf": quality, "kbps": {}}
        for fam, pts in curves.items():
            kbps, reason = bdrate.rate_at_quality(pts, quality)
            row["kbps"][fam] = kbps if kbps is not None else reason
        if name == "baseline_vmaf":
            row["baseline_kbps"] = baseline["kbps"]
            row["saving_pct"] = {
                fam: round((1 - k / baseline["kbps"]) * 100, 1)
                for fam, k in row["kbps"].items()
                if isinstance(k, float) and fam != anchor_family
            }
        out["bits_at"][name] = row
    return out


def _class_rollup(per_title, classes):
    """Per content class (and `all`): means across titles, never per title."""
    out = {}
    for klass in sorted(set(classes.values())) + ["all"]:
        groups = {}
        for (title, group), g in per_title.items():
            if klass != "all" and classes.get(title) != klass:
                continue
            slot = groups.setdefault(group, {"titles": 0, "base": [], "bd": {}, "bits": {}})
            slot["titles"] += 1
            if g.get("baseline_full") or g["baseline"]:
                slot["base"].append(g.get("baseline_full") or g["baseline"])
            for fam, res in g["bd_rate"].items():
                if res["bd_rate_pct"] is not None:
                    slot["bd"].setdefault(fam, []).append(res["bd_rate_pct"])
            for name, row in g["bits_at"].items():
                for fam, kbps in row["kbps"].items():
                    if isinstance(kbps, float):
                        slot["bits"].setdefault(name, {}).setdefault(fam, []).append(kbps)
                if "baseline_kbps" in row:
                    for fam, pct in row["saving_pct"].items():
                        slot["bits"].setdefault("saving_pct_at_baseline_vmaf", {}).setdefault(
                            fam, []
                        ).append(pct)
        out[klass] = {
            group: {
                "titles": s["titles"],
                "baseline": {
                    "titles": len(s["base"]),
                    "kbps": _mean([b["kbps"] for b in s["base"]]),
                    "vmaf_mean": _mean([b["vmaf_mean"] for b in s["base"]]),
                    "vmaf_p5": _mean([b["vmaf_p5"] for b in s["base"]]),
                    "vmaf_min": min((b["vmaf_min"] for b in s["base"]), default=None),
                },
                "bd_rate_pct": {
                    fam: {"mean": _mean(v), "median": round(statistics.median(v), 3),
                          "titles": len(v)}
                    for fam, v in sorted(s["bd"].items())
                },
                "bits": {
                    name: {fam: {"mean": _mean(v), "titles": len(v)}
                           for fam, v in sorted(fams.items())}
                    for name, fams in sorted(s["bits"].items())
                },
            }
            for group, s in sorted(groups.items())
        }
    return out


def summarise(records, anchor_family="h264", targets=(93.0,), include_titles=True):
    points = _arm_points(records)
    classes = {r["title"]: r.get("class", "unclassified") for r in records}
    full = _baseline_full(records)
    per_title = {
        tg: dict(analyse_group(g["arms"], anchor_family, targets), scenes=g["scenes"],
                 arms=g["arms"], baseline_full=full.get(tg))
        for tg, g in points.items()
    }
    ok = [r for r in records if r.get("status") == "ok"]
    summary = {
        "generated": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "labels": sorted({r.get("label") or "" for r in records} - {""}),
        "encoders": sorted({r.get("encoder") or "" for r in records} - {""}),
        "vmaf_models": sorted({r.get("vmaf_model") or "" for r in ok} - {""}),
        "anchor_family": anchor_family,
        "counts": {
            "titles": len({r["title"] for r in ok}),
            "ok": len(ok),
            "failed": sum(1 for r in records if r.get("status") == "failed"),
            "skipped": sum(1 for r in records if r.get("status") == "skipped"),
            "tone_mapped_reference": sum(1 for r in ok if r.get("reference") == "tone-mapped"),
            "misaligned": sum(1 for r in ok if r.get("align_offset")),
        },
        "failures": sorted({
            f"{r['arm']}: {r.get('reason', '')}" for r in records if r.get("status") == "failed"
        }),
        "classes": _class_rollup(per_title, classes),
    }
    if include_titles:
        titles = {}
        for (title, group), g in sorted(per_title.items()):
            entry = titles.setdefault(title, {"class": classes.get(title), "groups": {}})
            src = next((r["src"] for r in ok if r["title"] == title), None)
            entry["src"] = src
            entry["groups"][group] = {
                "scenes": g["scenes"], "arms": g["arms"], "baseline_all_scenes": g["baseline_full"],
                "bd_rate": g["bd_rate"], "bits_at": g["bits_at"],
            }
        summary["titles"] = titles
    return summary


def _fmt(value, digits=1):
    if value is None:
        return "-"
    if isinstance(value, str):
        return value
    return f"{value:.{digits}f}"


def markdown(summary, title="Encoder bench summary"):
    lines = [f"# {title}", ""]
    for label in summary["labels"]:
        lines.append(f"**{label}**")
        lines.append("")
    c = summary["counts"]
    lines += [
        f"Generated {summary['generated']}. Encoder family: "
        f"{', '.join(summary['encoders']) or '-'}. VMAF model: "
        f"{', '.join(summary['vmaf_models']) or '-'}.",
        f"{c['titles']} titles, {c['ok']} scored encodes, {c['failed']} failed, "
        f"{c['skipped']} skipped. {c['tone_mapped_reference']} scored against a "
        f"tone-mapped reference. {c['misaligned']} needed a frame-offset correction.",
        "",
        "BD-rate is the bitrate change at equal VMAF against the "
        f"`{summary['anchor_family']}` curve (today's encoder settings with only the "
        "rate changed; the baseline arm is one of its points). Negative means fewer bits.",
        "",
    ]
    if summary["failures"]:
        lines += ["Failures:", ""] + [f"- {f}" for f in summary["failures"]] + [""]

    lines += ["## By content class", ""]
    for klass, groups in summary["classes"].items():
        for group, g in groups.items():
            b = g["baseline"]
            lines.append(
                f"### {klass} / {group} ({g['titles']} titles)"
            )
            lines.append("")
            lines.append(
                f"Baseline: {_fmt(b['kbps'], 0)} kbps, VMAF mean {_fmt(b['vmaf_mean'], 2)}, "
                f"p5 {_fmt(b['vmaf_p5'], 2)}, min {_fmt(b['vmaf_min'], 2)}."
            )
            lines.append("")
            if g["bd_rate_pct"]:
                lines += ["| family | BD-rate mean % | median % | titles |", "|---|---|---|---|"]
                for fam, v in g["bd_rate_pct"].items():
                    lines.append(
                        f"| {fam} | {_fmt(v['mean'])} | {_fmt(v['median'])} | {v['titles']} |"
                    )
                lines.append("")
            if g["bits"]:
                lines += ["| at | family | mean (kbps, or %) | titles |", "|---|---|---|---|"]
                for name, fams in g["bits"].items():
                    for fam, v in fams.items():
                        lines.append(f"| {name} | {fam} | {_fmt(v['mean'])} | {v['titles']} |")
                lines.append("")

    for key, t in summary.get("titles", {}).items():
        src = t.get("src") or {}
        lines += [
            f"## Title {key} ({t['class']}; source {src.get('codec')} "
            f"{src.get('height')}p {src.get('hdr') or 'SDR'})", "",
        ]
        for group, g in t["groups"].items():
            lines += [
                f"### group {group}, {len(g['scenes'])} scenes", "",
                "| arm | encoder | target | kbps | VMAF mean | hmean | p5 | p1 | min | speed x |"
                " ref |",
                "|---|---|---|---|---|---|---|---|---|---|---|",
            ]
            ordered = sorted(
                g["arms"].items(),
                key=lambda kv: (not kv[1]["baseline"], kv[1]["family"], kv[1]["kbps"]),
            )
            for arm_id, a in ordered:
                lines.append(
                    f"| {arm_id} | {a['video_encoder']} | {a['target'] or '-'} | "
                    f"{_fmt(a['kbps'], 0)} | {_fmt(a['vmaf_mean'], 2)} | "
                    f"{_fmt(a['vmaf_harmonic_mean'], 2)} | {_fmt(a['vmaf_p5'], 2)} | "
                    f"{_fmt(a['vmaf_p1'], 2)} | {_fmt(a['vmaf_min'], 2)} | "
                    f"{_fmt(a['encode_speed'], 2)} | {a['reference']} |"
                )
            lines.append("")
            for fam, res in g["bd_rate"].items():
                if res["bd_rate_pct"] is None:
                    lines.append(f"- BD-rate {fam}: not computed ({res.get('reason')})")
                else:
                    lines.append(
                        f"- BD-rate {fam}: {res['bd_rate_pct']:+.1f}% (p5: "
                        f"{_fmt(res['bd_rate_p5_pct'])}%), VMAF "
                        f"{res['quality_lo']}-{res['quality_hi']}"
                    )
            for name, row in g["bits_at"].items():
                cells = ", ".join(f"{fam} {_fmt(k, 0)}" for fam, k in row["kbps"].items())
                extra = ""
                if "baseline_kbps" in row:
                    extra = f" (baseline spends {_fmt(row['baseline_kbps'], 0)})"
                lines.append(f"- kbps for {name} = {_fmt(row['vmaf'], 2)}: {cells}{extra}")
            lines.append("")
    return "\n".join(lines).rstrip() + "\n"
