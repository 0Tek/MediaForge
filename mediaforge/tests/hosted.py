#!/usr/bin/env python3
"""Checks the protections used when the app is online, and measures memory with
the small-server settings from render.yaml.

    cargo build --release && python3 tests/hosted.py      (Linux only)
"""

import os, subprocess, tempfile, threading, time
import requests

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.join(ROOT, "target", "release", "mediaforge")
PORT = 18766
URL = f"http://127.0.0.1:{PORT}"
TMP = tempfile.mkdtemp(prefix="mf-hosted-")
AUTH = ("me", "correct horse")
failures, passes = [], 0

SMALL = dict(BIND="0.0.0.0", ALLOW_ANY_HOST="1", PORT=str(PORT), APP_PASSWORD=AUTH[1],
             MAX_VIDEO_PIXELS="921600", MAX_UPLOAD_MB="200", KEEP_MINUTES="30",
             MAX_JOBS="1", FFMPEG_THREADS="1", RAYON_NUM_THREADS="1")


def check(name, ok, detail=""):
    global passes
    if ok:
        passes += 1
    else:
        failures.append(name)
        print("FAIL", name, detail, flush=True)


class Server:
    def __init__(self, **extra):
        self.env = {**os.environ, **SMALL, **extra}

    def __enter__(self):
        self.p = subprocess.Popen([BIN], env=self.env, stdout=subprocess.DEVNULL)
        for _ in range(100):
            try:
                requests.get(URL + "/healthz", timeout=1)
                break
            except requests.ConnectionError:
                time.sleep(0.1)
        return self

    def __exit__(self, *a):
        self.p.send_signal(2)
        self.p.wait(timeout=10)


def tree_rss(root):
    """Resident memory of a process and all its children, in MB."""
    parents, rss = {}, {}
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            status = open(f"/proc/{pid}/status").read()
        except OSError:
            continue
        fields = dict(l.split(":", 1) for l in status.splitlines() if ":" in l)
        parents[int(pid)] = int(fields["PPid"])
        rss[int(pid)] = int(fields.get("VmRSS", "0 kB").split()[0])
    family = {root}
    while True:
        more = {p for p, pp in parents.items() if pp in family} - family
        if not more:
            return sum(rss.get(p, 0) for p in family) / 1024
        family |= more


def upload(path):
    with open(path, "rb") as f:
        return requests.post(URL + "/api/files", auth=AUTH, files={"file": (os.path.basename(path), f)})


def run_job(file_id, options):
    jid = requests.post(URL + "/api/jobs", auth=AUTH, json={"file_id": file_id, "options": options}).json()["id"]
    while True:
        s = requests.get(f"{URL}/api/jobs/{jid}", auth=AUTH).json()
        if s["status"] not in ("queued", "running"):
            return jid, s
        time.sleep(0.2)


def clip(name, size, seconds):
    path = os.path.join(TMP, name)
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "lavfi", "-i", f"testsrc2=s={size}:r=30:d={seconds}",
                    "-f", "lavfi", "-i", f"sine=d={seconds}", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-shortest", path], check=True)
    return path


def main():
    hd, full_hd = clip("hd.mp4", "1280x720", 10), clip("fullhd.mp4", "1920x1080", 4)

    # Refuses to go online unprotected.
    env = {**os.environ, **SMALL, "APP_PASSWORD": ""}
    try:
        r = subprocess.run([BIN], env=env, capture_output=True, text=True, timeout=5)
        check("no password, no start", r.returncode != 0 and "APP_PASSWORD" in r.stderr, r.stderr)
    except subprocess.TimeoutExpired:
        check("no password, no start", False, "it started")

    with Server() as server:
        check("health check is open", requests.get(URL + "/healthz").status_code == 200)
        for path in ("/", "/app.js", "/api/formats"):
            check(f"{path} needs sign-in", requests.get(URL + path).status_code == 401)
            check(f"{path} opens with password", requests.get(URL + path, auth=AUTH).status_code == 200)
        check("wrong password", requests.get(URL, auth=("me", "nope")).status_code == 401)
        check("upload needs sign-in", requests.post(URL + "/api/jobs", json={}).status_code == 401)

        public = "https://mediaforge.example"
        r = requests.post(URL + "/api/jobs", auth=AUTH, json={"file_id": "x"},
                          headers={"Origin": public, "Sec-Fetch-Site": "same-origin"})
        check("behind a proxy, own page allowed", r.status_code == 404, r.status_code)
        r = requests.post(URL + "/api/jobs", auth=AUTH, json={"file_id": "x"},
                          headers={"Origin": "https://evil.example", "Sec-Fetch-Site": "cross-site"})
        check("other sites refused", r.status_code == 403, r.status_code)

        a, b = upload(hd).json(), upload(full_hd).json()
        _, s = run_job(b["id"], {"output": "mp4"})
        check("1080p refused with advice", s["status"] == "error" and "Resize" in s["error"], s)
        _, s = run_job(b["id"], {"output": "mp4", "resize": {"width": 1280, "height": 720, "mode": "fit"}})
        check("1080p works after resize", s["status"] == "done", s)

        # ---- memory and time with the small-server settings ----
        key = {"color": "#00ff00", "tolerance": 30}
        jobs = [
            ("720p 10s to mp4", a, {"output": "mp4"}),
            ("720p 10s chroma key to webm", a, {"output": "webm", "chroma": key}),
            ("720p 10s to gif", a, {"output": "gif"}),
            ("720p 10s datamosh + glitch", a, {"output": "mp4", "corrupt": {"datamosh": True, "signal": True}}),
            ("1080p 4s resized to 720p", b, {"output": "mp4", "resize": {"percent": 66}}),
        ]
        for name, f, options in jobs:
            peak, done = [tree_rss(server.p.pid)], threading.Event()

            def watch():
                while not done.is_set():
                    peak.append(tree_rss(server.p.pid))
                    time.sleep(0.03)

            t = threading.Thread(target=watch)
            t.start()
            start = time.time()
            _, s = run_job(f["id"], options)
            took = time.time() - start
            done.set()
            t.join()
            check(name, s["status"] == "done", s)
            check(f"{name} under 450 MB", max(peak) < 450, f"{max(peak):.0f} MB")
            print(f"  {name:32s} peak {max(peak):4.0f} MB   {took:5.1f} s")

    with Server(MAX_UPLOAD_MB="0.05") as server:
        r = upload(hd)
        check("size limit", r.status_code == 413 and "limit" in r.text, r.status_code)

    with Server(KEEP_MINUTES="0.05") as server:
        f = upload(hd).json()
        jid, s = run_job(f["id"], {"output": "mp3"})
        check("job before expiry", s["status"] == "done", s)
        time.sleep(8)
        r = requests.get(f"{URL}/api/jobs/{jid}", auth=AUTH)
        check("result deleted after expiry", r.status_code == 404, r.status_code)
        r = requests.post(f"{URL}/api/files/{f['id']}/preview", auth=AUTH, json={})
        check("upload deleted after expiry", r.status_code == 404, r.status_code)


if __name__ == "__main__":
    main()
    print(f"\n{passes} checks passed, {len(failures)} failed.")
    raise SystemExit(1 if failures else 0)
