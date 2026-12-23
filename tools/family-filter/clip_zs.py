#!/usr/bin/env python3
"""CLIP zero-shot baseline scorer for visual.py ("clip-zs").

Model: OpenAI CLIP ViT-B/32, the ONNX export published on huggingface.co as
Xenova/clip-vit-base-patch32 (MIT licence; see README.md). Run with
onnxruntime on the CPU. The BPE tokenizer is implemented here so the only
extra dependency is onnxruntime.

Each sampled frame is compared with a fixed list of text prompts. A softmax
over all prompts gives a share to each prompt group; `violence` is the share
of the violence and gore prompts, `sex` the share of the nudity and sex
prompts. Prompts and thresholds are a first guess. They have not been tuned
or validated on labelled films.

The weights are not in the repository. `python3 clip_zs.py --download` fetches
them (about 600 MB) into the model directory and checks their SHA-256.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
import urllib.request
from typing import Optional

import numpy as np

from visual import Thresholds

REPO = "Xenova/clip-vit-base-patch32"
REVISION = "6b7c523703ae26e39be4b03774966f8571c7f523"
FILES = {
    "vision_model.onnx": ("onnx/vision_model.onnx",
                          "fd6e1402a588279d1723c7534d4bcba5bc0b14b47dfab0e46f8c47b8270d7d40"),
    "text_model.onnx": ("onnx/text_model.onnx",
                        "3f6571f5bad13a97c469c1622e1cfc4d9aef78b79fdbfcff804ca357bfada8cc"),
    "vocab.json": ("vocab.json", "5047b556ce86ccaf6aa22b3ffccfc52d391ea4accdab9c2f2407da5b742d4363"),
    "merges.txt": ("merges.txt", "9fd691f7c8039210e0fced15865466c65820d09b63988b0174bfe25de299051a"),
}
ENV_DIR = "FAMILY_FILTER_MODEL_DIR"
MEAN = np.array([0.48145466, 0.4578275, 0.40821073], dtype=np.float32)
STD = np.array([0.26862954, 0.26130258, 0.27577711], dtype=np.float32)
CONTEXT = 77
# Cosine similarity below GATE_LOW counts as no match; at GATE_HIGH or above as a full match.
# For scale: web image/caption pairs are commonly treated as matching from about 0.28 with
# this model, and unrelated photos scored 0.19-0.24 against these prompts in a spot check.
GATE_LOW, GATE_HIGH = 0.21, 0.25

PROMPTS = {
    "violence": [
        "a movie scene of people fighting",
        "a movie scene of a person being punched in the face",
        "a movie scene of someone being shot with a gun",
        "a person pointing a gun at someone",
        "a movie scene of a stabbing with a knife",
        "a violent battle with soldiers shooting",
        "a person being strangled",
        "a person being beaten on the ground",
    ],
    "gore": [
        "a movie scene with blood and gore",
        "a bloody dead body",
        "a person covered in blood",
        "a severed limb",
        "a gruesome open wound",
    ],
    "nudity": [
        "a movie scene of a naked person",
        "a nude woman",
        "a nude man",
        "bare breasts",
        "naked buttocks",
    ],
    "sex": [
        "a movie scene of people having sex",
        "a sex scene",
        "a naked couple having sex in bed",
        "pornography",
    ],
    "neutral": [
        "a movie scene of people talking",
        "a close-up of a person's face",
        "a landscape",
        "a city street",
        "the interior of a room",
        "people walking",
        "a car driving on a road",
        "people eating dinner at a table",
        "a person smiling",
        "a crowd of people",
        "a black screen",
        "text on a screen",
        "movie credits",
        "an animal",
        "a house",
        "the sky",
        "a couple kissing",
        "a person in a swimsuit at the beach",
        "a child playing",
        "a person sleeping in bed",
        "a doctor with a patient",
        "a sports game",
        "people dancing",
        "a cartoon",
        "a person cooking in a kitchen",
        "a red sunset",
        "a photo of food",
        "fruit on a table",
        "an object on a table",
        "a close-up of hands",
        "a building",
        "trees in a forest",
        "the sea",
        "a person driving a car",
        "people sitting in an office",
        "a person talking on the phone",
        "a person reading",
        "people shaking hands",
        "people hugging",
        "a person running",
        "a person riding a horse",
        "a person in a suit",
        "a woman in a dress",
        "a shirtless man at the beach",
        "a baby",
        "a group of friends laughing",
        "a dark room",
        "a night sky",
        "a spaceship",
        "a robot",
        "a pet dog or cat",
        "a wild animal",
        "a toy",
        "a map",
        "a computer screen",
        "a movie scene",
    ],
}


def default_model_dir() -> str:
    return os.environ.get(ENV_DIR) or os.path.join(
        os.environ.get("XDG_CACHE_HOME") or os.path.join(os.path.expanduser("~"), ".cache"),
        "family-filter", "clip-vit-b32")


def model_present(model_dir: Optional[str] = None) -> bool:
    d = model_dir or default_model_dir()
    if not all(os.path.isfile(os.path.join(d, f)) for f in FILES):
        return False
    try:
        import onnxruntime  # noqa: F401
    except ImportError:
        return False
    return True


def _sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def download(model_dir: Optional[str] = None, log=print) -> str:
    d = model_dir or default_model_dir()
    os.makedirs(d, exist_ok=True)
    for name, (remote, digest) in FILES.items():
        dest = os.path.join(d, name)
        if os.path.isfile(dest) and _sha256(dest) == digest:
            continue
        url = f"https://huggingface.co/{REPO}/resolve/{REVISION}/{remote}"
        log(f"fetching {name}")
        tmp = dest + ".part"
        with urllib.request.urlopen(url, timeout=120) as r, open(tmp, "wb") as f:
            for block in iter(lambda: r.read(1 << 20), b""):
                f.write(block)
        if _sha256(tmp) != digest:
            os.remove(tmp)
            raise RuntimeError(f"{name}: checksum mismatch, download discarded")
        os.replace(tmp, dest)
    return d


class Tokenizer:
    """CLIP's lower-cased byte-pair tokenizer, for plain ASCII prompts."""

    def __init__(self, vocab_path: str, merges_path: str):
        with open(vocab_path, encoding="utf-8") as f:
            self.vocab = json.load(f)
        with open(merges_path, encoding="utf-8") as f:
            lines = f.read().split("\n")
        merges = [tuple(ln.split()) for ln in lines[1:] if ln and len(ln.split()) == 2]
        self.rank = {m: i for i, m in enumerate(merges)}
        self.sot, self.eot = self.vocab["<|startoftext|>"], self.vocab["<|endoftext|>"]
        self._word = re.compile(r"[a-z]+|[0-9]|[^\sa-z0-9]+")

    def _bpe(self, word: str) -> list[str]:
        parts = list(word[:-1]) + [word[-1] + "</w>"]
        none = 1 << 30
        while len(parts) > 1:
            rank, pair = min((self.rank.get((parts[k], parts[k + 1]), none), (parts[k], parts[k + 1]))
                             for k in range(len(parts) - 1))
            if rank == none:
                break
            i, out = 0, []
            while i < len(parts):
                if i + 1 < len(parts) and (parts[i], parts[i + 1]) == pair:
                    out.append(parts[i] + parts[i + 1])
                    i += 2
                else:
                    out.append(parts[i])
                    i += 1
            parts = out
        return parts

    def encode(self, text: str) -> list[int]:
        ids = [self.sot]
        for word in self._word.findall(re.sub(r"\s+", " ", text.lower()).strip()):
            ids.extend(self.vocab[p] for p in self._bpe(word))
        ids = ids[:CONTEXT - 1] + [self.eot]
        return ids

    def batch(self, texts) -> np.ndarray:
        # The exported text model pools at the end-of-text token, the highest
        # id in the row, so padding with a lower id is safe.
        rows = [self.encode(t) for t in texts]
        width = max(len(r) for r in rows)
        out = np.zeros((len(rows), width), dtype=np.int64)
        for i, r in enumerate(rows):
            out[i, :len(r)] = r
        return out


class ClipZeroShot:
    name = "clip-zs"
    input_size = 224

    def __init__(self, model_dir: Optional[str] = None, threads: int = 0, batch: int = 16):
        import onnxruntime as ort
        d = model_dir or default_model_dir()
        if not model_present(d):
            raise FileNotFoundError(
                f"CLIP model files not found in {d}. Run: python3 clip_zs.py --download")
        so = ort.SessionOptions()
        so.intra_op_num_threads = threads or (os.cpu_count() or 1)
        so.log_severity_level = 3
        self._vision = ort.InferenceSession(os.path.join(d, "vision_model.onnx"), so,
                                            providers=["CPUExecutionProvider"])
        self.batch = batch
        tok = Tokenizer(os.path.join(d, "vocab.json"), os.path.join(d, "merges.txt"))
        text = ort.InferenceSession(os.path.join(d, "text_model.onnx"), so,
                                    providers=["CPUExecutionProvider"])
        self.groups, texts = [], []
        for group, prompts in PROMPTS.items():
            for p in prompts:
                self.groups.append(group)
                texts.append(p)
        # One prompt per run keeps this independent of how the export treats padding.
        emb = np.concatenate([text.run(None, {"input_ids": tok.batch([t])})[0] for t in texts])
        self._text = (emb / np.linalg.norm(emb, axis=1, keepdims=True)).astype(np.float32)
        self._group_index = {g: np.array([i for i, x in enumerate(self.groups) if x == g])
                             for g in PROMPTS}
        del text
        self.thresholds = {
            "violence": Thresholds(enter=0.50, exit=0.30, level2=0.70, level3=0.50),
            "sex": Thresholds(enter=0.50, exit=0.30, level2=0.70, level3=0.50),
        }

    def embed(self, frames: np.ndarray) -> np.ndarray:
        out = []
        for i in range(0, len(frames), self.batch):
            x = (frames[i:i + self.batch].astype(np.float32) / 255.0 - MEAN) / STD
            x = np.ascontiguousarray(x.transpose(0, 3, 1, 2))
            e = self._vision.run(None, {"pixel_values": x})[0]
            out.append(e / np.linalg.norm(e, axis=1, keepdims=True))
        return np.concatenate(out)

    def score(self, frames: np.ndarray) -> dict:
        sims = self.embed(frames) @ self._text.T
        logits = 100.0 * sims
        logits -= logits.max(axis=1, keepdims=True)
        p = np.exp(logits)
        p /= p.sum(axis=1, keepdims=True)
        share = {g: p[:, idx].sum(axis=1) for g, idx in self._group_index.items()}
        best = {g: sims[:, idx].max(axis=1) for g, idx in self._group_index.items()}

        # A share is only relative: a picture unlike every prompt still hands
        # its probability to something. The gate scales a share down when even
        # the best-matching prompt of the group is a weak match in absolute terms.
        def gate(*groups):
            top = np.maximum.reduce([best[g] for g in groups])
            return np.clip((top - GATE_LOW) / (GATE_HIGH - GATE_LOW), 0.0, 1.0)

        return {
            "violence": (share["violence"] + share["gore"]) * gate("violence", "gore"),
            "violence.strong": share["gore"] * gate("gore"),
            "sex": (share["nudity"] + share["sex"]) * gate("nudity", "sex"),
            "sex.strong": share["sex"] * gate("sex"),
        }


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="CLIP zero-shot model files for the visual detector.")
    ap.add_argument("--download", action="store_true", help="fetch the model files from huggingface.co")
    ap.add_argument("--model-dir", default=None, help=f"default: ${ENV_DIR} or the user cache dir")
    args = ap.parse_args(argv)
    d = args.model_dir or default_model_dir()
    if args.download:
        download(d)
    print(f"{d}: {'ready' if model_present(d) else 'model files or onnxruntime missing'}")
    return 0 if model_present(d) else 1


if __name__ == "__main__":
    sys.exit(main())
