"""The bench loop: title -> scene -> arm, one encode at a time."""
import hashlib
import hmac
import json
import os
import secrets
import shutil
import time

from . import argvpatch, media, sampler
from .media import StepError


class Stop(Exception):
    """The run must end now (window over, disk full); journaled work is kept."""


def read_titles(path):
    """`path<TAB>class` per line; `#` comments. Class defaults to unclassified."""
    titles = []
    with open(path, encoding="utf-8") as fh:
        for line in fh:
            line = line.rstrip("\n")
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            name, _, klass = line.partition("\t")
            titles.append((name.strip(), klass.strip().lower() or "unclassified"))
    return titles


class PrivateMap:
    """Salted title keys. The file maps key -> path and never leaves the box."""

    def __init__(self, path):
        self.path = path
        self.doc = {"salt": secrets.token_hex(16), "titles": {}}
        if os.path.exists(path):
            with open(path, encoding="utf-8") as fh:
                self.doc = json.load(fh)

    def key_for(self, title_path):
        real = os.path.realpath(title_path)
        digest = hmac.new(bytes.fromhex(self.doc["salt"]), real.encode(), hashlib.sha256)
        return digest.hexdigest()[:12]

    def record(self, key, title_path, klass, scenes):
        self.doc["titles"][key] = {"path": title_path, "class": klass, "scenes": scenes}
        os.makedirs(os.path.dirname(self.path), exist_ok=True)
        tmp = self.path + ".tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(self.doc, fh, indent=1, sort_keys=True)
        os.replace(tmp, self.path)


def dir_bytes(root):
    total = 0
    for base, _, files in os.walk(root):
        for name in files:
            try:
                total += os.path.getsize(os.path.join(base, name))
            except OSError:
                pass
    return total


def plan_tone_maps(plan):
    """Whether the plan turns HDR into SDR, whatever codec it encodes to."""
    video = (plan or {}).get("video")
    if not isinstance(video, dict):
        return False
    return "EncodeDolbyVision" in video or any(
        isinstance(op, dict) and bool(op.get("tone_map")) for op in video.values()
    )


class Bench:
    def __init__(self, cfg, arms, reference_patch, journal, private, gate, log=print):
        self.cfg, self.arms, self.reference_patch = cfg, arms, reference_patch
        self.journal, self.private, self.gate, self.log = journal, private, gate, log
        self.work = None
        self._lossless_x264 = None
        self._titles = {}
        self._refs = {}
        self.preempted = 0

    # ── helpers ────────────────────────────────────────────────────────────
    def _time_left(self):
        if self.cfg["deadline"] is None:
            return self.cfg["step_timeout"]
        return min(self.cfg["step_timeout"], self.cfg["deadline"] - time.time())

    def _checkpoint(self):
        """Before every heavy step: window, disk, then the yield gate."""
        if self.cfg["deadline"] is not None and time.time() >= self.cfg["deadline"]:
            raise Stop("window ended")
        free = shutil.disk_usage(self.work).free // (1 << 20)
        if free < self.cfg["min_free_mb"]:
            raise Stop(f"only {free} MB free under the temp dir")
        if dir_bytes(self.work) > self.cfg["max_tmp_mb"] << 20:
            self._drop_refs()
            if dir_bytes(self.work) > self.cfg["max_tmp_mb"] << 20:
                raise Stop("temp dir over --max-tmp-mb")
        if not self.gate.wait_until_clear(self.cfg["deadline"]):
            raise Stop("window ended while yielding")

    def _drop_refs(self):
        shutil.rmtree(os.path.join(self.work, "ref"), ignore_errors=True)
        self._refs = {}

    def _scrub(self, text, title_path):
        for secret, mask in (
            (title_path, "<input>"),
            (os.path.realpath(title_path), "<input>"),
            (os.path.basename(title_path), "<input-name>"),
            (self.work, "<tmp>"),
        ):
            text = text.replace(secret, mask)
        return text[-1200:]

    def _step(self, what, cmd, title_path, cwd=None, nice=None):
        timeout = self._time_left()
        if timeout <= 0:
            raise Stop("window ended")
        began = time.time()
        rc, _, err = media.run(
            cmd, timeout, cwd=cwd, nice=nice,
            should_abort=lambda: "; ".join(self.gate.preempt_reasons()),
            poll_secs=self.cfg.get("preempt_poll_secs", 3.0),
        )
        if rc is None:
            if self.cfg["deadline"] is not None and time.time() >= self.cfg["deadline"]:
                raise Stop(f"window ended during {what}")
            raise StepError(f"{what} timed out", self._scrub(err, title_path))
        if rc != 0:
            raise StepError(f"{what} failed (exit {rc})", self._scrub(err, title_path))
        return time.time() - began, err

    def _encode(self, argv, out_dir, joined, title_path, what):
        shutil.rmtree(out_dir, ignore_errors=True)
        os.makedirs(out_dir)
        try:
            secs, _ = self._step(
                what, [self.cfg["ffmpeg_encode"], *argv], title_path,
                cwd=out_dir, nice=self.cfg["nice"],
            )
            segments, total = media.concat_segments(out_dir, joined)
        finally:
            shutil.rmtree(out_dir, ignore_errors=True)
        return secs, segments, total

    # ── one arm on one scene ───────────────────────────────────────────────
    def _request(self, arm, facts, start, session_dir):
        req = argvpatch.deep_merge({"file": facts["file"]}, arm["request"])
        req.update(
            start_secs=start,
            session_dir=session_dir,
            encoder=self.cfg["encoder"],
            vaapi_hw_decode=self.cfg["vaapi_hw_decode"],
        )
        return req

    def _reference(self, key, build):
        if key not in self._refs:
            self._checkpoint()
            os.makedirs(os.path.join(self.work, "ref"), exist_ok=True)
            path = os.path.join(self.work, "ref", f"{len(self._refs)}.bin")
            build(path)
            self._refs[key] = path
        return self._refs[key]

    def run_arm(self, arm, facts, title_path, start):
        cfg = self.cfg
        enc_dir = os.path.join(self.work, "enc")
        variables = {
            "fps": facts["fps"],
            "gop": max(1, round(facts["fps"] * cfg["segment_secs"])),
            "encoder": cfg["encoder"],
        }
        answer = media.print_args(cfg["print_args_cmd"], self._request(arm, facts, start, enc_dir))
        if answer.get("ignored_fields"):
            return {"status": "skipped",
                    "reason": f"print-args does not know {answer['ignored_fields']}"}
        if answer.get("direct_play") or not answer.get("reencodes_video"):
            return {"status": "skipped", "reason": "plan does not re-encode video"}
        base_argv = answer["argv"]
        argv = argvpatch.inject_duration(
            argvpatch.apply_patch(base_argv, arm["patch"], variables), cfg["scene_secs"]
        )
        if cfg["dry_run"]:
            self.log(json.dumps({"arm": arm["id"], "argv": argv}))
            return None

        self._checkpoint()
        dist = os.path.join(self.work, "dist.bin")
        enc_secs, segments, total_bytes = self._encode(argv, enc_dir, dist, title_path, "encode")
        stats = media.video_stats(cfg["ffprobe"], dist)

        tone_mapped = plan_tone_maps(answer.get("plan"))
        if tone_mapped:
            ops = self.reference_patch.get(cfg["encoder"])
            if ops is None:
                raise StepError(f"arms file has no reference patch for {cfg['encoder']}")
            # One reference for every codec: the H.264 argv made near-lossless.
            ref_base = base_argv
            if arm["request"].get("reencode_codecs"):
                plain = {k: v for k, v in arm["request"].items() if k != "reencode_codecs"}
                ref_base = media.print_args(
                    cfg["print_args_cmd"],
                    self._request(dict(arm, request=plain), facts, start, enc_dir),
                )["argv"]
            ref_argv = argvpatch.inject_duration(
                argvpatch.apply_patch(ref_base, ops, variables), cfg["scene_secs"]
            )
            key = ("tone-mapped", hashlib.sha256(json.dumps(ref_argv).encode()).hexdigest())

            def build(path):
                self._encode(ref_argv, enc_dir, path, title_path, "tone-mapped reference")
        else:
            key = ("source", stats["width"], stats["height"])

            def build(path):
                if self._lossless_x264 is None:
                    self._lossless_x264 = media.has_encoder(cfg["ffmpeg_vmaf"], "libx264")
                self._step(
                    "source reference",
                    media.source_reference_cmd(
                        cfg["ffmpeg_vmaf"], title_path, start, cfg["scene_secs"],
                        stats["width"], stats["height"], path, cfg["vmaf_threads"],
                        self._lossless_x264,
                    ),
                    title_path, nice=cfg["vmaf_nice"],
                )

        ref = self._reference(key, build)
        ref_stats = media.video_stats(cfg["ffprobe"], ref)
        if (ref_stats["width"], ref_stats["height"]) != (stats["width"], stats["height"]):
            raise StepError("reference and encode differ in size")

        offset = 0
        if cfg["align_check"]:
            best = None
            for cand in (0, 1, -1):
                _, err = self._step(
                    "alignment check", media.psnr_cmd(cfg["ffmpeg_vmaf"], dist, ref, cand),
                    title_path, nice=cfg["vmaf_nice"],
                )
                psnr = media.parse_psnr(err)
                # A shifted pairing must beat the straight one clearly (1 dB).
                if psnr is not None and (best is None or psnr > best + 1.0):
                    best, offset = psnr, cand

        self._checkpoint()
        log_name = "vmaf.json"
        vmaf_secs, _ = self._step(
            "vmaf",
            media.vmaf_cmd(cfg["ffmpeg_vmaf"], dist, ref, offset, log_name,
                           cfg["vmaf_model"], cfg["vmaf_threads"]),
            title_path, cwd=self.work, nice=cfg["vmaf_nice"],
        )
        vmaf = media.vmaf_stats(media.read_vmaf_log(os.path.join(self.work, log_name)))
        os.remove(os.path.join(self.work, log_name))
        os.remove(dist)
        return {
            "status": "ok",
            "codec": stats["codec"],
            "out_width": stats["width"],
            "out_height": stats["height"],
            "pix_fmt": stats["pix_fmt"],
            "frames": stats["frames"],
            "ref_frames": ref_stats["frames"],
            "fps": stats["fps"],
            "segments": segments,
            "video_kbps": stats["video_kbps"],
            "total_kbps": round(total_bytes * 8 / stats["secs"] / 1000, 1),
            "target": argvpatch.flag_value(argv, "-b:v"),
            "video_encoder": argvpatch.flag_value(argv, "-c:v"),
            "vmaf": vmaf,
            "reference": "tone-mapped" if tone_mapped else "source",
            "align_offset": offset,
            "hw_decode": bool(answer.get("hw_decode")),
            "encode_secs": round(enc_secs, 2),
            "encode_speed": round(stats["secs"] / enc_secs, 2) if enc_secs > 0 else None,
            "vmaf_secs": round(vmaf_secs, 2),
        }

    # ── titles ─────────────────────────────────────────────────────────────
    def _prepare(self, title_path, klass):
        """Probe and sample a title once per run; None when it cannot be used."""
        if title_path in self._titles:
            return self._titles[title_path]
        cfg = self.cfg
        key = self.private.key_for(title_path)
        prepared = None
        try:
            facts = media.probe_title(cfg["ffprobe"], title_path)
            scenes = sampler.sample_scenes(
                facts["duration"], cfg["scenes"], cfg["scene_secs"], cfg["seed"],
                lambda t: media.keyframes_near(cfg["ffprobe"], title_path, t),
            )
            self.private.record(key, title_path, klass, scenes)
            if scenes:
                prepared = (key, facts, scenes)
            else:
                self.log(f"[{key}] shorter than one scene, skipping")
        except (StepError, ValueError, OSError) as exc:
            self.log(f"[{key}] cannot probe, skipping: {exc}")
        self._titles[title_path] = prepared
        return prepared

    def _attempt(self, arm, facts, title_path, start, key, index):
        """One arm, retried when a viewer preempts it. None: leave it for later."""
        for _ in range(self.cfg.get("preempt_retries", 3) + 1):
            try:
                return self.run_arm(arm, facts, title_path, start)
            except media.Preempted as why:
                # Whatever was half-written is discarded; nothing is journaled.
                self.preempted += 1
                self.log(f"[{key} s{index}] {arm['id']}: stopped mid-step, yielding ({why})")
                for name in ("enc", "dist.bin", "vmaf.json"):
                    path = os.path.join(self.work, name)
                    shutil.rmtree(path, ignore_errors=True)
                    if os.path.isfile(path):
                        os.remove(path)
                if not self.gate.wait_until_clear(self.cfg["deadline"]):
                    raise Stop("window ended while yielding") from None
        self.log(f"[{key} s{index}] {arm['id']}: preempted repeatedly, left for another run")
        return None

    def run_title(self, title_path, klass, arms=None):
        cfg = self.cfg
        arms = self.arms if arms is None else arms
        prepared = self._prepare(title_path, klass)
        if prepared is None:
            return
        key, facts, scenes = prepared
        src = {
            "codec": facts["file"]["video_codec"],
            "height": facts["file"]["video_height"],
            "hdr": facts["file"]["hdr_format"],
        }
        for index, start in enumerate(scenes):
            todo = [
                a for a in arms
                if cfg["dry_run"]
                or not self.journal.is_done(key, index, a["id"], a["fp"], cfg["retry_failed"])
            ]
            self._refs = {}
            for arm in todo:
                began = time.time()
                try:
                    result = self._attempt(arm, facts, title_path, start, key, index)
                except StepError as exc:
                    result = {"status": "failed", "reason": exc.what,
                              "detail": self._scrub(exc.detail, title_path)}
                except argvpatch.PatchError as exc:
                    result = {"status": "failed", "reason": f"patch: {exc}"}
                if result is None:
                    continue
                record = {
                    "title": key, "class": klass, "scene": index, "arm": arm["id"],
                    "arm_fp": arm["fp"], "family": arm["family"], "group": arm["group"],
                    "baseline": arm["baseline"], "encoder": cfg["encoder"], "src": src,
                    "vmaf_model": cfg["vmaf_model"], "scene_secs": cfg["scene_secs"],
                    "label": cfg["label"], "ts": int(time.time()), **result,
                }
                # A skip costs nothing to re-decide and may change with the
                # binary, so only finished or failed work is terminal.
                if result["status"] != "skipped" or self.journal.get(
                    key, index, arm["id"], arm["fp"]
                ) is None:
                    self.journal.append(record)
                self.log(self._line(key, index, arm, result, time.time() - began))
            self._drop_refs()

    @staticmethod
    def _line(key, index, arm, result, secs):
        head = f"[{key} s{index}] {arm['id']}: "
        if result["status"] != "ok":
            return head + f"{result['status']} ({result.get('reason', '')})"
        v = result["vmaf"]
        return head + (
            f"{result['video_kbps']:.0f} kbps, VMAF {v['mean']:.2f} (p5 {v['p5']:.2f}), "
            f"encode {result['encode_speed']}x, {secs:.0f}s"
        )

    def _wanted(self, arm):
        """False for a fallback arm whose first choice works (or was not tried)."""
        families = arm.get("only_if_failed")
        if not families or self.cfg["dry_run"]:
            return True
        states = {r["status"] for r in self.journal.all() if r.get("family") in families}
        return "failed" in states and "ok" not in states

    def run(self, titles):
        """Returns why it stopped: `done` or the Stop reason."""
        root = self.cfg["tmp_dir"]
        os.makedirs(root, exist_ok=True)
        for stale in os.listdir(root):  # left by a killed run
            if stale.startswith("eb-work-"):
                shutil.rmtree(os.path.join(root, stale), ignore_errors=True)
        self.work = os.path.join(root, f"eb-work-{os.getpid()}")
        os.makedirs(self.work)
        try:
            # Tier by tier across ALL titles (baselines first), so a window
            # that ends early still leaves every title with its tier-0 numbers.
            for tier in sorted({a.get("priority", 0) for a in self.arms}):
                tier_arms = [a for a in self.arms if a.get("priority", 0) == tier
                             and self._wanted(a)]
                for title_path, klass in titles:
                    self.run_title(title_path, klass, tier_arms)
            return "done"
        except Stop as stop:
            self.log(f"stopping: {stop}")
            return str(stop)
        finally:
            shutil.rmtree(self.work, ignore_errors=True)
