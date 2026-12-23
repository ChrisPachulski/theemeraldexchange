"""Yield gate: the bench runs only while the box is otherwise quiet.

Before every heavy step the runner asks the gate. If anything else wants the
machine (a real transcode session, load, a named process) the bench sleeps and
asks again. It never stops or kills anything but its own work, and it stops
for good when the window ends.
"""
import datetime
import json
import os
import time
import urllib.request


def parse_until(text, now=None, max_hours=8.0):
    """Epoch seconds of the next HH:MM (local time) after `now`.

    A time already past today means tomorrow. A window longer than
    `max_hours` is refused: it is far more likely a typo or a clock in
    another timezone than an intended all-day run.
    """
    now = now or datetime.datetime.now()
    hour, minute = (int(p) for p in text.strip().split(":"))
    end = now.replace(hour=hour, minute=minute, second=0, microsecond=0)
    if end <= now:
        end += datetime.timedelta(days=1)
    hours = (end - now).total_seconds() / 3600
    if hours > max_hours:
        raise ValueError(
            f"--until {text} is {hours:.1f} h from now ({now:%H:%M} on this clock); "
            f"more than --max-window-hours {max_hours:g}"
        )
    return end.timestamp()


def read_loadavg():
    return os.getloadavg()[0]


def read_cpu_times():
    """(busy, total) jiffies for the whole machine, or None off Linux."""
    try:
        with open("/proc/stat", encoding="ascii") as fh:
            fields = [int(x) for x in fh.readline().split()[1:]]
    except (OSError, ValueError):
        return None
    idle = fields[3] + (fields[4] if len(fields) > 4 else 0)
    return sum(fields) - idle, sum(fields)


def fetch_active_sessions(url, timeout=3.0):
    """`active` from the transcoder's /health; raises when it cannot be read."""
    with urllib.request.urlopen(url, timeout=timeout) as resp:  # noqa: S310 (operator-set URL)
        return int(json.loads(resp.read().decode())["active"])


def fetch_plex_sessions(url, token, timeout=3.0):
    """Number of active Plex sessions (transcode, direct stream AND direct play).

    Plex's own `/status/sessions`; it needs the server's token, which is sent
    as a header and never logged. Raises when it cannot be read.
    """
    req = urllib.request.Request(  # noqa: S310 (operator-set URL)
        url.rstrip("/") + "/status/sessions",
        headers={"X-Plex-Token": token, "Accept": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:  # noqa: S310
        return int(json.loads(resp.read().decode())["MediaContainer"].get("size", 0))


def process_running(name, proc="/proc"):
    """True when a program called `name` is running.

    The program itself, not its arguments: the bench's own `docker run ...
    --yield-on-process NAME` is a visible process too, and matching it made
    the bench yield to itself for a whole rehearsal.
    """
    for pid in os.listdir(proc):
        if not pid.isdigit() or int(pid) == os.getpid():
            continue
        try:
            with open(f"{proc}/{pid}/cmdline", "rb") as fh:
                program = fh.read().split(b"\0", 1)[0]
            if os.path.basename(program) == name.encode():
                return True
        except OSError:
            continue
    return False


class YieldGate:
    def __init__(
        self,
        health_url="",
        max_active=0,
        max_load=None,
        max_cpu_busy=None,
        process_names=(),
        plex_url="",
        plex_token="",
        retry_secs=30.0,
        cpu_sample_secs=1.0,
        *,
        sleep=time.sleep,
        clock=time.time,
        loadavg=read_loadavg,
        cpu_times=read_cpu_times,
        active_sessions=fetch_active_sessions,
        process_check=process_running,
        plex_sessions=fetch_plex_sessions,
        log=lambda msg: None,
    ):
        self.plex_url, self.plex_token, self._plex = plex_url, plex_token, plex_sessions
        self.health_url = health_url
        self.max_active = max_active
        self.max_load = max_load
        self.max_cpu_busy = max_cpu_busy
        self.process_names = tuple(process_names)
        self.retry_secs = retry_secs
        self.cpu_sample_secs = cpu_sample_secs
        self._sleep, self._clock = sleep, clock
        self._loadavg, self._cpu_times = loadavg, cpu_times
        self._active, self._process = active_sessions, process_check
        self._log = log
        self.waited_secs = 0.0

    def preempt_reasons(self):
        """Someone is watching something right now: the cheap checks only.

        Asked every couple of seconds WHILE a bench step runs, so it leaves
        out load and CPU (the bench's own work drives those). Any reason
        here stops the running step.
        """
        reasons = []
        if self.plex_url and self.plex_token:
            try:
                count = self._plex(self.plex_url, self.plex_token)
                if count > 0:
                    reasons.append(f"Plex has {count} active session(s)")
            except Exception as exc:  # fail closed
                reasons.append(f"Plex sessions unreadable ({type(exc).__name__})")
        for name in self.process_names:
            if self._process(name):
                reasons.append(f"process running: {name}")
        if self.health_url:
            try:
                active = self._active(self.health_url)
                if active > self.max_active:
                    reasons.append(f"transcoder has {active} active session(s)")
            except Exception as exc:  # unreachable or malformed: fail closed
                reasons.append(f"transcoder health unreadable ({type(exc).__name__})")
        return reasons

    def busy_reasons(self):
        """Why the bench must not start a step right now (empty = go)."""
        reasons = self.preempt_reasons()
        if self.max_load is not None:
            load = self._loadavg()
            if load > self.max_load:
                reasons.append(f"load {load:.2f} > {self.max_load:g}")
        if self.max_cpu_busy is not None and not reasons:
            first = self._cpu_times()
            if first is not None:
                self._sleep(self.cpu_sample_secs)
                second = self._cpu_times()
                total = second[1] - first[1]
                busy = (second[0] - first[0]) / total if total > 0 else 0.0
                if busy > self.max_cpu_busy:
                    reasons.append(f"cpu {busy:.0%} busy > {self.max_cpu_busy:.0%}")
        return reasons

    def wait_until_clear(self, deadline=None):
        """Block until the box is quiet. False when the window ended first."""
        while True:
            if deadline is not None and self._clock() >= deadline:
                return False
            reasons = self.busy_reasons()
            if not reasons:
                return True
            nap = self.retry_secs
            if deadline is not None:
                nap = min(nap, max(0.0, deadline - self._clock()))
            self._log(f"yielding {nap:.0f}s: {'; '.join(reasons)}")
            self._sleep(nap)
            self.waited_secs += nap
