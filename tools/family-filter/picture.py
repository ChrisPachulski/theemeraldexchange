#!/usr/bin/env python3
"""Picture evidence for v2: CLIP ViT-L/14 prompt matches and a nudity classifier.

Frames are sampled at 2 per second in the shared decode (pipeline.py) and
grouped by shot; this module scores the chosen frames. Wide pictures are cut
into two overlapping, nearly square crops so that the far edges are seen, and
black bars are removed first.

* CLIP ViT-L/14 (OpenAI, MIT), int8 ONNX export: similarity with groups of
  text prompts. fusion.py turns these into violence and sex scores with
  weights fitted on labelled development films.
* Marqo nsfw-image-detection-384 (Apache-2.0), a small vision transformer.
"""
from __future__ import annotations

from typing import Optional, Sequence

import numpy as np

import model_files

CLIP = "clip-vit-l14"
NSFW = "marqo-nsfw-384"
SAMPLE_FPS = 2.0
SOURCE_HEIGHT = 384
MEAN = np.array([0.48145466, 0.4578275, 0.40821073], dtype=np.float32)
STD = np.array([0.26862954, 0.26130258, 0.27577711], dtype=np.float32)

PROMPTS = {
    "fight": ["two men fighting", "a man punching another man in the face", "a fist fight",
              "a person being strangled", "a person being beaten on the ground", "people wrestling violently",
              "a sword fight", "an animated character attacking another"],
    "shooting": ["a man firing a gun", "a man shooting a pistol at someone", "a gunfight",
                 "a soldier firing a rifle", "a robot shooting a weapon", "a person being shot"],
    "threat": ["a man pointing a gun at someone", "a man threatening someone with a knife",
               "a frightened woman being attacked", "a person held at gunpoint", "a hand holding a knife",
               "a police officer with a drawn gun"],
    "war": ["soldiers in combat", "soldiers storming a beach under fire", "a battlefield",
            "a tank firing in battle", "an artillery gun firing", "a warship firing its guns",
            "bombs falling from a plane"],
    "explosion": ["a large explosion", "a building blowing up", "a mushroom cloud", "a building on fire in a war",
                  "an airplane exploding in the air"],
    "gore": ["a bloody wound", "a person covered in blood", "a severed limb", "a gruesome injury",
             "a bloody face", "blood on the ground", "surgery showing an open wound"],
    "corpse": ["a dead body on the ground", "corpses lying in a field", "a pile of dead bodies",
               "a dead soldier", "a body covered with a sheet", "a murder victim", "a skeleton or burned remains"],
    "injured": ["an injured person lying on the ground", "a wounded man being carried on a stretcher",
                "a wounded soldier being bandaged", "an unconscious person after an accident",
                "a man screaming in pain"],
    "crash": ["a car crash", "a wrecked car after an accident", "a car hitting a person", "the wreckage of an airplane"],
    "nude": ["a naked person", "a nude woman", "a nude man", "a topless woman", "bare breasts", "naked buttocks",
             "a woman taking off her clothes", "a topless burlesque dancer"],
    "sex": ["a couple having sex", "a sex scene in bed", "a naked couple embracing", "an erotic scene"],
    "skimpy": ["a woman in lingerie", "a dancer in a skimpy costume", "a striptease dancer on stage",
               "a woman in a bikini", "a couple kissing passionately"],
    "neutral": ["people talking", "a man in a suit talking", "a close-up of a person's face", "a landscape",
                "a city street", "the interior of a room", "people walking", "a car driving on a road",
                "people eating at a table", "a person smiling", "a crowd of people", "a black screen",
                "text on a screen", "movie credits", "a title card", "an animal", "a house", "the sky",
                "a child playing", "a person sleeping in bed", "a doctor with a patient", "a sports game",
                "people dancing in a ballroom", "a cartoon character", "a person cooking", "machinery in a factory",
                "an airplane flying", "soldiers marching in a parade", "a ship at sea", "a map", "a diagram",
                "a man working with tools", "an office", "a person driving a car", "a classroom",
                "a person on the telephone", "a person reading", "people hugging", "a horse and rider",
                "a farm", "trees in a forest", "a close-up of hands", "a dark room", "a parked car",
                "a police officer talking", "a courtroom", "a laboratory", "a hospital room", "a store",
                "a family at home", "a fire in a fireplace", "smoke from a chimney", "a robot", "a spaceship"],
}
GROUPS = tuple(PROMPTS)


def session(path: str, threads: int):
    import onnxruntime as ort
    so = ort.SessionOptions()
    so.intra_op_num_threads = threads
    so.log_severity_level = 3
    return ort.InferenceSession(path, so, providers=["CPUExecutionProvider"])


# ------------------------------------------------------------------- frames

def active_area(frames: Sequence[np.ndarray], limit: float = 20.0) -> tuple[int, int, int, int]:
    """(top, bottom, left, right) of the picture inside black bars, over all `frames`."""
    h, w = frames[0].shape[:2]
    rows, cols = np.zeros(h), np.zeros(w)
    for f in frames:
        g = f.max(axis=2)
        rows = np.maximum(rows, np.percentile(g, 95, axis=1))
        cols = np.maximum(cols, np.percentile(g, 95, axis=0))
    r, c = np.flatnonzero(rows > limit), np.flatnonzero(cols > limit)
    if len(r) < h * 0.4 or len(c) < w * 0.4:
        return 0, h, 0, w
    return int(r[0]), int(r[-1]) + 1, int(c[0]), int(c[-1]) + 1


def crop_boxes(w: int, h: int) -> list[tuple[int, int, int, int]]:
    """(left, top, right, bottom) crops that together cover the picture."""
    a = w / h
    if a <= 1.5:
        return [(0, 0, w, h)]
    size = int(round(max(1.15 * h, w * 0.55)))
    return [(0, 0, size, h), (w - size, 0, w, h)]


def crops(frame: np.ndarray, size: int, area=None) -> np.ndarray:
    from PIL import Image
    if area:
        frame = frame[area[0]:area[1], area[2]:area[3]]
    im = Image.fromarray(frame)
    return np.stack([np.asarray(im.resize((size, size), Image.Resampling.BICUBIC, box=b))
                     for b in crop_boxes(*im.size)])


# ------------------------------------------------------------------- models

class Clip:
    size = 224

    def __init__(self, model_root: Optional[str] = None, threads: int = 2):
        from tokenizers import Tokenizer
        d = model_files.require(CLIP, model_root)
        self._net = session(f"{d}/model_int8.onnx", threads)
        self._tok = Tokenizer.from_file(f"{d}/tokenizer.json")
        names = [o.name for o in self._net.get_outputs()]
        self._img, self._txt = names.index("image_embeds"), names.index("text_embeds")
        self.group_of = np.array([GROUPS.index(g) for g, ps in PROMPTS.items() for _ in ps])
        self.text = self.embed_text([p for ps in PROMPTS.values() for p in ps])

    def embed_text(self, texts: Sequence[str]) -> np.ndarray:
        rows = [self._tok.encode(t).ids for t in texts]
        n = max(map(len, rows))
        ids = np.array([r + [49407] * (n - len(r)) for r in rows], dtype=np.int64)
        mask = np.array([[1] * len(r) + [0] * (n - len(r)) for r in rows], dtype=np.int64)
        out = self._net.run(None, {"input_ids": ids, "attention_mask": mask,
                                   "pixel_values": np.zeros((1, 3, self.size, self.size), np.float32)})
        return _unit(out[self._txt])

    def embed(self, images: np.ndarray, batch: int = 8) -> np.ndarray:
        """(N, 224, 224, 3) uint8 -> (N, 768) unit vectors."""
        out = []
        ids = np.array([[49406, 320, 49407]], dtype=np.int64)
        for i in range(0, len(images), batch):
            x = (images[i:i + batch].astype(np.float32) / 255.0 - MEAN) / STD
            r = self._net.run(None, {"input_ids": ids, "attention_mask": np.ones_like(ids),
                                     "pixel_values": np.ascontiguousarray(x.transpose(0, 3, 1, 2))})
            out.append(_unit(r[self._img]))
        return np.concatenate(out)

    def groups(self, emb: np.ndarray) -> np.ndarray:
        return group_scores(emb, self.text, self.group_of)


def group_scores(emb: np.ndarray, text: np.ndarray, group_of: np.ndarray) -> np.ndarray:
    """(N, 768) -> (N, groups): mean of each group's two best prompt similarities,
    minus the mean of the five best neutral ones, in hundredths."""
    sims = 100.0 * emb @ text.T
    neutral = np.sort(sims[:, group_of == GROUPS.index("neutral")], axis=1)[:, -5:].mean(axis=1)
    out = np.zeros((len(emb), len(GROUPS)), dtype=np.float32)
    for g in range(len(GROUPS)):
        out[:, g] = np.sort(sims[:, group_of == g], axis=1)[:, -2:].mean(axis=1) - neutral
    out[:, GROUPS.index("neutral")] = neutral
    return out


class Nsfw:
    size = 384

    def __init__(self, model_root: Optional[str] = None, threads: int = 2):
        self._net = session(f"{model_files.require(NSFW, model_root)}/model.onnx", threads)

    def score(self, images: np.ndarray) -> np.ndarray:
        """(N, 384, 384, 3) uint8 -> (N,) log-odds of nudity or sexual content."""
        out = []
        for im in images:
            x = ((im.astype(np.float32) / 255.0 - 0.5) / 0.5).transpose(2, 0, 1)[None]
            z = self._net.run(None, {"input": np.ascontiguousarray(x)})[0][0]
            out.append(float(z[0] - z[1]))
        return np.array(out, dtype=np.float32)


def _unit(x: np.ndarray) -> np.ndarray:
    return (x / np.linalg.norm(x, axis=1, keepdims=True)).astype(np.float32)


# ----------------------------------------------------------------- sampling

def pick_samples(shots: Sequence[tuple[int, int]], n_frames: int, fps: float = SAMPLE_FPS,
                 every_s: float = 2.0, most: int = 12) -> list[list[int]]:
    """Sampled-frame indexes for each shot: at least two where the shot has two,
    about one per `every_s`, at most `most`, evenly spread and off the edges."""
    out = []
    for s, e in shots:
        a, b = int(np.ceil(s * fps / 1000)), int(np.ceil(e * fps / 1000)) - 1
        a, b = min(max(a, 0), n_frames - 1), min(b, n_frames - 1)
        if b < a:                       # shorter than a sampling step: nearest frame
            out.append([min(n_frames - 1, int(round((s + e) / 2 * fps / 1000)))])
            continue
        have = b - a + 1
        want = min(have, most, max(2, int(round((e - s) / 1000 / every_s))))
        out.append(sorted({a + int((k + 0.5) * have / want) for k in range(want)}))
    return out
