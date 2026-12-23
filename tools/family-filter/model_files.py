#!/usr/bin/env python3
"""Model files for the v2 detectors: pinned downloads, checked by SHA-256.

    model_files.py --download [speech sound picture]     # default: all, about 1.6 GB

Nothing here is in the repository. Files go to $FAMILY_FILTER_MODELS or
~/.cache/family-filter, one directory per model. Licences are listed in
README.md. (The v1 picture detector keeps its own downloader, clip_zs.py.)
"""
from __future__ import annotations

import argparse
import hashlib
import os
import sys
import urllib.request
from typing import Optional

ENV_DIR = "FAMILY_FILTER_MODELS"

# name -> (used for, repository, revision, {remote file: sha256})
MODELS = {
    "whisper-small.en": ("speech", "Systran/faster-whisper-small.en",
                         "d1d751a5f8271d482d14ca55d9e2deeebbae577f", {
        "model.bin": "62b2a45b05ee59acb4a5341b33ee35e041395d378d418a18acfe4c9e768ee37a",
        "config.json": "666a9605530ac1f61fa8177f3702b4dacec9966749e42610839fcc32661d5fae",
        "tokenizer.json": "929c5252409436dce1b38a75d1abbcb5e132d170d8e324e4e04ed915fa2d22df",
        "vocabulary.txt": "ff77588746d3a2595d32ab5b69ffd7b95ce2441ac57533cb66fc3eb575a115cf"}),
    "ced-tiny": ("sound", "k2-fsa/sherpa-onnx-ced-tiny-audio-tagging-2024-04-19",
                 "efe3a5cfad74e56598d855d055006903adc00e38", {
        "model.onnx": "afe72c1243ec84157d12231e4ea15152a7b438273f6eb06d260fac3e4dd2a4df"}),
    "clip-vit-l14": ("picture", "onnx-community/clip-vit-large-patch14-ONNX",
                     "80593872b9eb981779c11a798e679e1941915ab7", {
        "onnx/model_int8.onnx": "a37f0e104da19c7b5aeba701bb4acf60270651a7bdd6d2f162b070fdd04d777f",
        "tokenizer.json": "43d4281659ce30b6aca2c7485944b3d73925bb7f87c7234daf3b6b094a6d618c"}),
    "marqo-nsfw-384": ("picture", "KanariKanaru/nsfw-image-detection-384-onnx",
                       "8edc47eedf74b30fd379673bc202fe3b754b1538", {
        "model.onnx": "e9350e576608afe4b57a089ffeb0ebafa1389cdcea4882dd61df28c45f1c24d2"}),
    "transnetv2": ("picture", "edgetools/transnetv2", "4b2cef0e4f246904228785e9f0a693a2363e0a6b", {
        "transnetv2.onnx": "c4d54a682bace32f25136ef83ca2c9d403e8f8193775efeb995172a0d95a8e0c"}),
}


def root_dir() -> str:
    return os.environ.get(ENV_DIR) or os.path.join(
        os.environ.get("XDG_CACHE_HOME") or os.path.join(os.path.expanduser("~"), ".cache"),
        "family-filter")


def path(model: str, root: Optional[str] = None) -> str:
    return os.path.join(root or root_dir(), model)


def present(model: str, root: Optional[str] = None) -> bool:
    d = path(model, root)
    return all(os.path.isfile(os.path.join(d, os.path.basename(f))) for f in MODELS[model][3])


def require(model: str, root: Optional[str] = None) -> str:
    if not present(model, root):
        raise FileNotFoundError(f"model files for {model} not found in {path(model, root)}. "
                                f"Run: python3 model_files.py --download {MODELS[model][0]}")
    return path(model, root)


def sha256(file: str) -> str:
    h = hashlib.sha256()
    with open(file, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def download(purposes=None, root: Optional[str] = None, log=print) -> None:
    for model, (purpose, repo, rev, files) in MODELS.items():
        if purposes and purpose not in purposes:
            continue
        d = path(model, root)
        os.makedirs(d, exist_ok=True)
        for remote, digest in files.items():
            dest = os.path.join(d, os.path.basename(remote))
            if os.path.isfile(dest) and sha256(dest) == digest:
                continue
            log(f"fetching {model}/{os.path.basename(remote)}")
            tmp = dest + ".part"
            with urllib.request.urlopen(f"https://huggingface.co/{repo}/resolve/{rev}/{remote}",
                                        timeout=120) as r, open(tmp, "wb") as f:
                for block in iter(lambda: r.read(1 << 20), b""):
                    f.write(block)
            if sha256(tmp) != digest:
                os.remove(tmp)
                raise RuntimeError(f"{model}/{remote}: checksum mismatch, download discarded")
            os.replace(tmp, dest)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="Fetch or check the v2 model files.")
    ap.add_argument("purposes", nargs="*", help="speech, sound, picture (default: all)")
    ap.add_argument("--download", action="store_true")
    args = ap.parse_args(argv)
    known = {m[0] for m in MODELS.values()}
    if set(args.purposes) - known:
        ap.error(f"choose from {', '.join(sorted(known))}")
    if args.download:
        download(args.purposes)
    ok = True
    for model, (purpose, *_rest) in MODELS.items():
        if not args.purposes or purpose in args.purposes:
            here = present(model)
            ok &= here
            print(f"{model} ({purpose}): {'ready' if here else 'missing'}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
