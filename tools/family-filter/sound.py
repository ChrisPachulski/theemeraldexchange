#!/usr/bin/env python3
"""Sounds that go with violence: gunfire, explosions, screams, blows.

CED-tiny (Dinkel et al., 2023; Apache-2.0), an AudioSet tagger, runs over
2-second windows of the soundtrack once a second. The result is evidence for
fusion.py, one probability per sound group and second. It decides nothing on
its own: many films are silent, or carry music from end to end.
"""
from __future__ import annotations

from typing import Optional

import numpy as np

import model_files

MODEL = "ced-tiny"
RATE = 16000
WINDOW_S, STEP_S = 2.0, 1.0
N_FFT, HOP, N_MELS = 512, 160, 64

# AudioSet class indices (class_labels_indices.csv in the model's repository).
GROUPS = {
    "gun": (427, 428, 429, 430, 431),           # gunshot, machine gun, fusillade, artillery, cap gun
    "explosion": (426, 436),                    # explosion, boom
    "scream": (14, 12, 25, 38),                 # screaming, battle cry, wail or moan, groan
    "shout": (8, 11),                           # shout, yell
    "impact": (460, 466, 467, 468, 469, 443),   # thud, bang, slap, whack, smash, shatter
    "crying": (22,),
    "speech": (0,),
    "music": (137,),
}
KEYS = tuple(GROUPS)


def _mel_filters() -> np.ndarray:
    """HTK triangular filters, 0-8000 Hz, unnormalised (torchaudio's defaults)."""
    def hz(m):
        return 700.0 * (10.0 ** (m / 2595.0) - 1.0)
    top = 2595.0 * np.log10(1.0 + (RATE / 2) / 700.0)
    pts = hz(np.linspace(0.0, top, N_MELS + 2))
    f = np.linspace(0, RATE / 2, N_FFT // 2 + 1)[:, None]
    up = (f - pts[:-2]) / (pts[1:-1] - pts[:-2])
    down = (pts[2:] - f) / (pts[2:] - pts[1:-1])
    return np.maximum(0.0, np.minimum(up, down)).astype(np.float32)


_MEL = _mel_filters()
_HANN = (0.5 - 0.5 * np.cos(2 * np.pi * np.arange(N_FFT) / N_FFT)).astype(np.float32)


def log_mel(x: np.ndarray) -> np.ndarray:
    """(samples,) float32 -> (64, frames) in dB, floored 120 dB below the peak."""
    x = np.pad(x, N_FFT // 2, mode="reflect")
    frames = np.lib.stride_tricks.sliding_window_view(x, N_FFT)[::HOP]
    p = np.abs(np.fft.rfft(frames * _HANN, axis=1)).astype(np.float32) ** 2
    db = 10.0 * np.log10(np.maximum(p @ _MEL, 1e-10))
    return np.maximum(db, db.max() - 120.0).T


class SoundTagger:
    def __init__(self, model_root: Optional[str] = None, threads: int = 2):
        import onnxruntime as ort
        so = ort.SessionOptions()
        so.intra_op_num_threads = threads
        so.log_severity_level = 3
        self._net = ort.InferenceSession(f"{model_files.require(MODEL, model_root)}/model.onnx", so,
                                         providers=["CPUExecutionProvider"])

    def tag(self, clips: np.ndarray) -> np.ndarray:
        """(N, samples) float32 -> (N, 527) probabilities."""
        return self._net.run(None, {"feats": np.stack([log_mel(c) for c in clips])})[0]

    def scan(self, audio: np.ndarray, batch: int = 16) -> np.ndarray:
        """int16 soundtrack -> (seconds, len(KEYS)). Row i is centred on second i + 0.5."""
        seconds = max(1, int(np.ceil(len(audio) / RATE)))
        side = int((WINDOW_S - STEP_S) / 2 * RATE)
        padded = np.pad(audio, (side, side + seconds * RATE - len(audio)))
        size = int(WINDOW_S * RATE)
        out = np.zeros((seconds, len(KEYS)), dtype=np.float32)
        starts = np.arange(seconds) * int(STEP_S * RATE)
        loud = [i for i, s in enumerate(starts) if np.abs(padded[s:s + size].astype(np.int32)).max() > 60]
        for k in range(0, len(loud), batch):
            idx = loud[k:k + batch]
            p = self.tag(np.stack([padded[starts[i]:starts[i] + size] for i in idx]).astype(np.float32) / 32768)
            for col, group in enumerate(GROUPS.values()):
                out[idx, col] = p[:, list(group)].max(axis=1)
        return out
