#!/usr/bin/env python3
"""One poll on the monitor host. 'mark' and 'collect' run on the database host."""

import fcntl
import http.client
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request
import uuid
from pathlib import Path


def save(path, obj, mode=0o600):
    # A crash between delivery and saving the acknowledgement retries the same ID.
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as out:
        os.fchmod(out.fileno(), mode)
        json.dump(obj, out)
        out.flush()
        os.fsync(out.fileno())
    os.replace(out.name, path)
    directory = os.open(path.parent, os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def valid_proof(record):
    expected = {"through": "[A-F0-9]{24}", "system": "[0-9]{1,20}", "generation": "[a-f0-9]{32}"}
    return all(isinstance(record.get(k), str) and re.fullmatch(pattern, record[k])
               for k, pattern in expected.items())


def advance(state, job):
    if not valid_proof(job):
        return False
    current = {k: job[k] for k in ("through", "system", "generation", "safe_since")}
    prior = state.get("archive_proof")
    gap = state["active"].get("archive_gap")
    if gap and prior is None:
        # A cold monitor cannot infer a replacement from a successful job.
        floor = state.get("verified_replacement")
        if not floor or any(current[k] != floor[k] for k in ("system", "generation")):
            return False
        if current["through"] <= floor["through"] or current["safe_since"] <= floor["verified_at"]:
            return False
        del state["verified_replacement"]
    elif prior is not None:
        if not valid_proof(prior) or prior["system"] != current["system"]:
            return False
        if gap and prior["generation"] == current["generation"]:
            return False
        if current == prior:
            return not (gap or state["active"].get("archive"))
        if current["through"] <= prior["through"] or current["safe_since"] < prior["safe_since"]:
            return False
    state["archive_proof"] = current
    return True


def mark(path, kind):
    # ExecStopPost gets SERVICE_RESULT even if the program never started.
    if kind in ("check", "backup") and os.environ.get("EXIT_STATUS") == "75":
        save(path, {"ok": False, "standby": True}, 0o640)
        return
    ok = os.environ.get("SERVICE_RESULT") == "success"
    if kind == "nightly":
        ok = ok and bool(os.environ.get("EMBRYO_COPY_TO", "").strip())
    stamp = int(time.time())
    status = {"ok": ok, "time": stamp}
    if kind == "backup":
        # The backup reads the whole history and can find a gap before the next check does.
        status["gap"] = os.environ.get("EXIT_STATUS") == "76"
    if kind == "check":
        # Count completed probes, never repeated polls of the same failed job.
        try:
            prior = json.loads(path.read_text())
        except (OSError, ValueError):
            prior = {}
        if not isinstance(prior, dict):
            prior = {}
        proof = os.environ.get("EMBRYO_CONTINUITY")
        status["gap"] = os.environ.get("EXIT_STATUS") == "76"
        if proof:
            try:
                record = json.loads(Path(proof).read_text())
                if record.get("gap"):
                    status["gap"] = True
                elif valid_proof(record):
                    status.update({k: record[k] for k in ("through", "system", "generation")})
            except (OSError, KeyError, ValueError, TypeError, AttributeError):
                pass  # The monitor rejects success without proof and keeps prior evidence.
        if status["gap"]:
            status["ok"] = False
        try:
            if status["ok"]:
                status["safe_since"] = int(path.with_suffix(".start").read_text())
            else:
                status["safe_since"] = prior.get("safe_since")
        except (OSError, ValueError):
            status["ok"] = False
        failed = prior.get("failures", 0)
        status["failures"] = 0 if status["ok"] else (failed if type(failed) is int else 0) + 1
    save(path, status, 0o640)


def collect(disk, paths):
    usage = shutil.disk_usage(disk)
    jobs = {}
    for name, path in paths.items():
        try:
            jobs[name] = json.loads(Path(path).read_text())
        except (OSError, ValueError, http.client.HTTPException):
            jobs[name] = None
    return {
        "time": int(time.time()),
        "free": usage.free,
        "total": usage.total,
        "jobs": jobs,
    }


def gap_known(jobs, state):
    check, backup = (job if isinstance(job, dict) else {}
                     for job in (jobs.get("check"), jobs.get("backup")))
    if check.get("gap") is True:
        return True
    found = backup.get("time")
    if backup.get("gap") is not True or type(found) is int and found == state.get("backup_gap_over"):
        return False
    # The backup's record stays until the next one, a day later. A good check that began after it
    # knows better. "safe_since" is the start of the last good check, also after a failed one.
    # Judge this once, or the old record would open the alarm again when a later check says less.
    began = check.get("safe_since")
    if type(began) is int and type(found) is int and began > found:
        state["backup_gap_over"] = found
        return False
    return True


class Direct(urllib.request.HTTPRedirectHandler):
    # Do not send the notification or incident ID on to a different address.
    def redirect_request(self, *args):
        return None


def request(url, event=None):
    u = urllib.parse.urlsplit(url)
    if u.scheme != "https" and not (
        u.scheme == "http" and u.hostname in ("127.0.0.1", "::1")
    ):
        raise ValueError("HTTPS required")
    req = urllib.request.Request(url)
    if event is not None:
        req.data = json.dumps(event).encode()
        req.add_header("Content-Type", "application/json")
        req.add_header("Idempotency-Key", event["id"])
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}), Direct)
    with client.open(req, timeout=5) as response:
        return response.status == 200 if event is None else 200 <= response.status < 300


def observations(config, state=None):
    try:
        healthy = request(config["health"])
    except (OSError, ValueError, http.client.HTTPException):
        healthy = False
    result = {"server": "" if healthy else "health check failed"}
    try:
        raw = subprocess.run(
            config["collect"],
            check=True,
            timeout=10,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        report = json.loads(raw.stdout)
        now = time.time()
        if type(report["time"]) is not int or abs(now - report["time"]) > 60:
            raise ValueError("stale report")
        total, free = report["total"], report["free"]
        if (
            type(total) is not int
            or type(free) is not int
            or not 0 <= free <= total
            or not total
        ):
            raise ValueError("invalid capacity")
        if not isinstance(report["jobs"], dict):
            raise TypeError("invalid job report")
    except (OSError, subprocess.SubprocessError, KeyError, ValueError, TypeError):
        # Missing data cannot clear a previous disk or backup incident.
        if healthy:
            result["telemetry"] = "cannot obtain a current report"
        return result

    result["telemetry"] = ""
    result["disk"] = (
        "low free space"
        if free * 100 <= config["min_free_percent"] * total
        or free < config.get("min_free_bytes", 0)
        else ""
    )
    problems = []
    result["archive"] = ""
    for name, limit in config["max_age_seconds"].items():
        job = report["jobs"].get(name)
        if name == "check":
            safe = job.get("safe_since") if isinstance(job, dict) else None
            proof = (state or {}).get("archive_proof")
            gap_open = bool(state and state["active"].get("archive_gap"))
            # A confirmed gap gets its own event even during an open outage.
            if gap_known(report["jobs"], state if state is not None else {}):
                if state is not None:
                    state.pop("verified_replacement", None)
                result["archive_gap"] = "archive gap or unverified history, restore and reconcile a new full backup"
                del result["archive"]
                continue
            if type(safe) is not int or safe > now + 30:
                result["archive"] = "last verified archive boundary unknown"
            elif now - safe <= limit and job.get("ok") is True:
                if advance(state if state is not None else {}, job):
                    result["archive_gap"] = ""
                elif not gap_open:
                    result["archive"] = "missing, stale or mismatched archive proof"
                else:
                    del result["archive"]
            elif now - safe <= limit and job.get("failures") == 1 and (
                gap_open or proof and now - proof["safe_since"] <= limit
            ):
                # Hold any existing incident open while awaiting another probe. Only a recent
                # boundary that this monitor accepted gives that time.
                del result["archive"]
            else:
                # A success that was not accepted as proof says nothing about what is safe.
                result["archive"] = "archive probe failed or late, " + (
                    f"{max(0, now - proof['safe_since']) / 60:.1f} minutes since last verified probe start"
                    if proof
                    else "last verified archive boundary unknown"
                )
            continue
        if not isinstance(job, dict) or job.get("ok") is not True:
            problems.append(name + " failed or missing")
        elif type(job.get("time")) is not int or not -30 <= now - job["time"] <= limit:
            problems.append(name + " late or bad clock")
    result["backup"] = ", ".join(problems)
    return result


def poll(config, path):
    try:
        state = json.loads(path.read_text())
    except FileNotFoundError:
        state = {"active": {}, "pending": []}
    for check, problem in observations(config, state).items():
        if bool(problem) == state["active"].get(check, False):
            continue
        state["active"][check] = bool(problem)
        state["pending"].append(
            {
                "id": uuid.uuid4().hex,
                "site": config["site"],
                "time": int(time.time()),
                "check": check,
                "state": "failure" if problem else "recovery",
                "reason": problem,
            }
        )
    save(path, state)
    while state["pending"]:
        try:
            if not request(config["notify"], state["pending"][0]):
                return 1
        except (OSError, ValueError, http.client.HTTPException):
            return 1
        state["pending"].pop(0)
        save(path, state)
    return 0


def reestablish(path, args):
    # Operator attestation only. Preserve incidents and queued deliveries.
    if len(args) != 4 or args[-1] != "--restored-and-reconciled":
        raise SystemExit("expected SYSTEM GENERATION WAL --restored-and-reconciled")
    state = json.loads(path.read_text())
    if not state["active"].get("archive_gap") or "archive_proof" in state:
        raise SystemExit("requires an open gap without prior proof")
    floor = dict(system=args[0], generation=args[1], through=args[2])
    if not valid_proof(floor):
        raise SystemExit("invalid replacement boundary")
    state["verified_replacement"] = dict(floor, verified_at=int(time.time()))
    save(path, state)
    return 0


def main(args):
    mode, file, *rest = args
    if mode == "start":
        save(Path(file), int(time.time()), 0o640)
        return 0
    if mode == "mark":
        mark(Path(file), rest[0])
        return 0
    config = json.loads(Path(file).read_text())
    if mode == "collect":
        print(json.dumps(collect(config["disk"], config["jobs"])))
        return 0
    if (
        mode not in ("poll", "reestablish")
        or not config["max_age_seconds"]
        or not 0 < config["min_free_percent"] < 100
    ):
        raise ValueError("invalid monitor configuration")
    state = Path(config["state"])
    with open(str(state) + ".lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if mode == "reestablish":
            return reestablish(state, rest)
        return poll(config, state)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
