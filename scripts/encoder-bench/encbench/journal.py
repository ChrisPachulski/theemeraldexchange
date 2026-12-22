"""Append-only JSONL journal, so a re-run skips work that is already done."""
import json
import os


def result_key(record):
    return "|".join(str(record.get(k, "")) for k in ("title", "scene", "arm", "arm_fp"))


class Journal:
    def __init__(self, path):
        self.path = path
        self.records = {}
        if os.path.exists(path):
            with open(path, encoding="utf-8") as fh:
                for line in fh:
                    try:
                        rec = json.loads(line)
                    except ValueError:
                        continue  # a line cut short by a crash
                    if isinstance(rec, dict) and "arm" in rec:
                        self.records[result_key(rec)] = rec  # last one wins

    def get(self, title, scene, arm, arm_fp):
        return self.records.get(f"{title}|{scene}|{arm}|{arm_fp}")

    def is_done(self, title, scene, arm, arm_fp, retry_failed=False):
        rec = self.get(title, scene, arm, arm_fp)
        if rec is None:
            return False
        return not (retry_failed and rec.get("status") == "failed")

    def append(self, record):
        os.makedirs(os.path.dirname(os.path.abspath(self.path)), exist_ok=True)
        with open(self.path, "ab+") as fh:
            # A crash can leave a half-written last line; start on a fresh one
            # or this record would be glued to it and lost.
            if fh.tell() > 0:
                fh.seek(-1, os.SEEK_END)
                if fh.read(1) != b"\n":
                    fh.write(b"\n")
            fh.write((json.dumps(record, sort_keys=True) + "\n").encode())
            fh.flush()
            os.fsync(fh.fileno())
        self.records[result_key(record)] = record

    def all(self):
        return list(self.records.values())
