"""Arms as data: expand an arms file and patch a transcoder argv per arm.

An arm is the transcoder's own argv (from `transcoder print-args`) plus a list
of patch operations, so a new rate, quality or codec point is a line of JSON,
never a code change. The baseline arm has no operations at all.
"""
import copy
import hashlib
import itertools
import json
import re

_WHOLE = re.compile(r"^\{([A-Za-z_][A-Za-z0-9_]*)\}$")
_PART = re.compile(r"\{([A-Za-z_][A-Za-z0-9_]*)\}")


class PatchError(ValueError):
    pass


def render(value, variables):
    """Fill `{name}` placeholders in strings, recursively.

    A string that is exactly one placeholder takes the variable's own type
    (so `"{height}"` can become the number 720); otherwise it is substituted
    as text. Unknown names are left alone for a later pass.
    """
    if isinstance(value, str):
        whole = _WHOLE.match(value)
        if whole and whole.group(1) in variables:
            return variables[whole.group(1)]
        return _PART.sub(
            lambda m: str(variables[m.group(1)]) if m.group(1) in variables else m.group(0),
            value,
        )
    if isinstance(value, list):
        return [render(v, variables) for v in value]
    if isinstance(value, dict):
        return {k: render(v, variables) for k, v in value.items()}
    return value


def deep_merge(base, over):
    """`over` on top of `base`; dicts merge, everything else replaces."""
    out = copy.deepcopy(base)
    for key, val in (over or {}).items():
        if isinstance(val, dict) and isinstance(out.get(key), dict):
            out[key] = deep_merge(out[key], val)
        else:
            out[key] = copy.deepcopy(val)
    return out


def _fingerprint(arm):
    blob = json.dumps(
        {k: arm[k] for k in ("family", "group", "request", "patch")}, sort_keys=True
    )
    return hashlib.sha256(blob.encode()).hexdigest()[:10]


def expand_arms(doc, encoder):
    """Concrete arms for one encoder family.

    Each entry of `doc["arms"]` may carry a `matrix` of lists; it expands to
    one arm per combination with the matrix values available as `{name}`.
    `points` is a list of such value sets instead, one arm each.
    `only_if_failed` names families: the arm is a fallback, run only when they
    were tried and none of their encodes worked.
    Arms with `"enabled": false`, or whose `encoders` list leaves out this
    family, are dropped. Exactly one arm per group may be `baseline`.
    """
    arms, seen = [], set()
    defaults = doc.get("request", {})
    for spec in doc.get("arms", []):
        if not spec.get("enabled", True):
            continue
        if "encoders" in spec and encoder not in spec["encoders"]:
            continue
        matrix = spec.get("matrix", {})
        names = sorted(matrix)
        combos = [dict(zip(names, c)) for c in itertools.product(*(matrix[n] for n in names))]
        for combo in spec.get("points", combos):
            variables = dict(doc.get("vars", {}), **combo)
            arm = {
                "id": str(render(spec["id"], variables)),
                "family": str(render(spec.get("family", "misc"), variables)),
                "group": str(render(spec.get("group", "default"), variables)),
                "baseline": bool(spec.get("baseline", False)),
                "priority": int(spec.get("priority", 0 if spec.get("baseline") else 1)),
                "request": render(deep_merge(defaults, spec.get("request", {})), variables),
                "patch": render(spec.get("patch", []), variables),
            }
            if arm["id"] in seen:
                raise PatchError(f"duplicate arm id {arm['id']}")
            seen.add(arm["id"])
            arm["fp"] = _fingerprint(arm)
            arm["only_if_failed"] = list(spec.get("only_if_failed", []))
            arms.append(arm)
    for group in {a["group"] for a in arms}:
        if sum(a["baseline"] for a in arms if a["group"] == group) > 1:
            raise PatchError(f"more than one baseline arm in group {group}")
    return arms


def _find(argv, flag):
    for i, arg in enumerate(argv[:-1]):
        if arg == flag and (i == 0 or argv[i - 1] != "-i"):
            return i
    return None


def _number(text):
    m = re.match(r"^(\d+(?:\.\d+)?)([kKmM]?)$", str(text))
    if not m:
        raise PatchError(f"not a number: {text}")
    return float(m.group(1)), m.group(2)


def apply_patch(argv, ops, variables=None):
    """Return a patched copy of `argv`. Operations, in order:

    set     {"flag", "value", "missing": "error"|"skip"|"insert", "before"}
            replace the value after `flag`; `insert` adds the pair in front
            of `before` (default `-f`, the start of the muxer options).
    remove  {"flag", "values": 1} drop `flag` and its values, if present.
    insert  {"args": [...], "before": "-f"} add arguments in front of a flag.
    scale   {"flag", "from", "factor"} set `flag` to `factor` times the
            numeric value of `from`, keeping its unit suffix (`3000k`).
    sub     {"flag", "pattern", "repl", "require": true} regex-replace inside
            the value after `flag`.
    """
    out = list(argv)
    variables = variables or {}
    for raw in ops:
        op = render(raw, variables)
        kind = op.get("op")
        if kind == "insert":
            at = _find(out, op.get("before", "-f"))
            if at is None:
                raise PatchError(f"insert: {op.get('before', '-f')} not in argv")
            out[at:at] = [str(a) for a in op["args"]]
            continue
        flag = op.get("flag")
        at = _find(out, flag)
        if kind == "remove":
            if at is not None:
                del out[at : at + 1 + int(op.get("values", 1))]
            continue
        if kind == "set":
            if at is not None:
                out[at + 1] = str(op["value"])
            elif op.get("missing", "error") == "insert":
                before = _find(out, op.get("before", "-f"))
                if before is None:
                    raise PatchError(f"set: {op.get('before', '-f')} not in argv")
                out[before:before] = [flag, str(op["value"])]
            elif op.get("missing", "error") != "skip":
                raise PatchError(f"set: {flag} not in argv")
            continue
        if at is None:
            if op.get("missing") == "skip":
                continue
            raise PatchError(f"{kind}: {flag} not in argv")
        if kind == "scale":
            src = _find(out, op["from"])
            if src is None:
                raise PatchError(f"scale: {op['from']} not in argv")
            num, unit = _number(out[src + 1])
            out[at + 1] = f"{round(num * float(op['factor']))}{unit}"
        elif kind == "sub":
            new, hits = re.subn(op["pattern"], op["repl"], out[at + 1])
            if hits == 0 and op.get("require", True):
                raise PatchError(f"sub: {op['pattern']} did not match {flag}")
            out[at + 1] = new
        else:
            raise PatchError(f"unknown op {kind}")
    return out


def inject_duration(argv, seconds):
    """Bound the encode: `-t seconds` as an output option, right after `-i X`."""
    out = list(argv)
    at = out.index("-i")
    out[at + 2 : at + 2] = ["-t", f"{seconds:g}"]
    return out


def flag_value(argv, flag):
    at = _find(argv, flag)
    return None if at is None else argv[at + 1]
