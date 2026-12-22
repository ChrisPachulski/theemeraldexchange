#!/usr/bin/env python3
"""Voice every line and record how long each clip really is.

Writes audio/<id>.wav beside the script and sets `audio` and `audio_ms` on
each line, so `describer check` judges the measured clip, not an estimate.
A line whose text has not changed since its clip was made is not re-voiced.

Usage: voice.py SCRIPT.json VOICE.onnx [--length-scale 1.0]
Needs: `pip install piper-tts`. The voice file decides the licence: use one
you are allowed to sell with.
"""
import hashlib
import json
import os
import sys
import wave


def main() -> int:
    a = sys.argv[1:]
    if len(a) < 2:
        sys.exit(__doc__)
    scale = float(a[a.index("--length-scale") + 1]) if "--length-scale" in a else 1.0
    try:
        from piper_tts import PiperVoice, SynthesisConfig
    except ImportError:
        from piper import PiperVoice, SynthesisConfig

    voice = PiperVoice.load(a[1])
    script = json.load(open(a[0]))
    base = os.path.dirname(os.path.abspath(a[0]))
    os.makedirs(os.path.join(base, "audio"), exist_ok=True)
    for line in script["lines"]:
        rel = f"audio/{line['id']:04d}.wav"
        path = os.path.join(base, rel)
        key = hashlib.sha256(f"{scale}|{line['text']}".encode()).hexdigest()[:16]
        if not (line.get("voiced_key") == key and os.path.exists(path)):
            with wave.open(path, "wb") as w:
                voice.synthesize_wav(line["text"], w, syn_config=SynthesisConfig(length_scale=scale))
            line["voiced_key"] = key
        with wave.open(path, "rb") as w:
            line["audio_ms"] = -(-w.getnframes() * 1000 // w.getframerate())
        line["audio"] = rel
    json.dump(script, open(a[0], "w"), indent=1)
    total = sum(l["audio_ms"] for l in script["lines"])
    print(f"{len(script['lines'])} lines voiced, {total / 1000:.1f} s", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
