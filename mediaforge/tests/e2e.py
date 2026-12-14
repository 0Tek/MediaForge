#!/usr/bin/env python3
"""End-to-end test: starts the built server and drives every feature over HTTP.

    cargo build --release && python3 tests/e2e.py      (needs `requests`, ffmpeg)
"""

import io, json, os, subprocess, sys, tempfile, time, zipfile
import requests

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.join(ROOT, "target", "release", "mediaforge")
PORT = 18765
URL = f"http://localhost:{PORT}"
TMP = tempfile.mkdtemp(prefix="mf-test-")
failures, passes = [], 0


def check(name, ok, detail=""):
    global passes
    if ok:
        passes += 1
    else:
        failures.append(f"{name}: {detail}")
        print("FAIL", name, detail, flush=True)


def ff(*args):
    subprocess.run(["ffmpeg", "-v", "error", "-y", *args], check=True)


def path(name):
    return os.path.join(TMP, name)


def probe(p):
    out = subprocess.run(["ffprobe", "-v", "error", "-count_frames", "-show_streams", "-show_format", "-of", "json", p],
                         capture_output=True, text=True)
    return json.loads(out.stdout or "{}")


def vstream(p):
    return next((s for s in probe(p).get("streams", []) if s["codec_type"] == "video"), None)


def has_audio(p):
    return any(s["codec_type"] == "audio" for s in probe(p).get("streams", []))


def decodes_cleanly(p):
    r = subprocess.run(["ffmpeg", "-v", "error", "-xerror", "-i", p, "-f", "null", "-"], capture_output=True, text=True)
    return r.returncode == 0 and not r.stderr.strip(), r.stderr[-300:]


def pixel(p, x, y, at=0.0, decoder=()):
    """RGBA of one pixel, decoded the way a BT.709-aware player would."""
    v = vstream(p)
    matrix = "bt709" if v.get("color_space") == "bt709" else "bt601"
    r = subprocess.run(["ffmpeg", "-v", "error", *decoder, "-ss", str(at), "-i", p, "-vf",
                        f"scale=in_color_matrix={matrix},format=rgba,crop=1:1:{x}:{y}",
                        "-frames:v", "1", "-f", "rawvideo", "-"], capture_output=True)
    return tuple(r.stdout[:4])


def frames_raw(p, w=160, h=90):
    r = subprocess.run(["ffmpeg", "-v", "error", "-i", p, "-vf", f"scale={w}:{h},format=gray", "-f", "rawvideo", "-"],
                       capture_output=True, check=True)
    n = w * h
    return [r.stdout[i:i + n] for i in range(0, len(r.stdout), n)]


def difference(a, b):
    fa, fb = frames_raw(a), frames_raw(b)
    n = min(len(fa), len(fb))
    return sum(sum(abs(x - y) for x, y in zip(fa[i], fb[i])) / len(fa[i]) for i in range(n)) / max(n, 1)


def near(got, want, tol=8):
    return len(got) >= len(want) and all(abs(g - w) <= tol for g, w in zip(got, want))


def upload(p, name=None):
    with open(p, "rb") as f:
        r = requests.post(f"{URL}/api/files", files={"file": (name or os.path.basename(p), f)})
    if r.status_code != 200:
        raise RuntimeError(f"upload {p}: {r.text}")
    return r.json()


def export(file, label, expect_error=None, **options):
    r = requests.post(f"{URL}/api/jobs", json={"file_id": file["id"], "options": options})
    if r.status_code != 200:
        if expect_error:
            check(label, expect_error in r.json().get("error", ""), r.text)
        else:
            check(label, False, r.text)
        return None
    jid = r.json()["id"]
    for _ in range(1500):
        s = requests.get(f"{URL}/api/jobs/{jid}").json()
        if s["status"] in ("done", "error", "cancelled"):
            break
        time.sleep(0.1)
    if expect_error:
        check(label, s["status"] == "error" and expect_error in s["error"], str(s))
        return None
    if s["status"] != "done":
        check(label, False, s.get("error") or s["status"])
        return None
    out = path(f"{jid[:8]}_{s['name']}".replace(" ", "_"))
    open(out, "wb").write(requests.get(f"{URL}/api/jobs/{jid}/result?download=1").content)
    check(label, os.path.getsize(out) > 0, "empty result")
    return out, s, jid


def main():
    # ---- test media ----
    ff("-f", "lavfi", "-i", "testsrc2=s=640x360:r=30:d=4", "-f", "lavfi", "-i", "sine=f=440:d=4",
       "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest", path("clip.mp4"))
    # green screen with a red box and a white box
    ff("-f", "lavfi", "-i", "color=c=0x00ff00:s=320x240:r=25:d=2", "-vf",
       "format=rgb24,drawbox=x=100:y=70:w=80:h=80:color=0xff0000:t=fill,drawbox=x=220:y=20:w=60:h=40:color=white:t=fill",
       "-frames:v", "1", path("green.png"))
    ff("-loop", "1", "-i", path("green.png"), "-t", "2", "-r", "25", "-vf", "scale=out_color_matrix=bt709,format=yuv420p",
       "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-c:v", "libx264", path("green.mp4"))
    ff("-f", "lavfi", "-i", "testsrc2=s=800x600:d=1", "-frames:v", "1", path("photo.png"))
    ff("-f", "lavfi", "-i", "sine=f=300:d=5", "-ac", "2", path("tone.wav"))
    ff("-f", "lavfi", "-i", "testsrc=s=200x150:r=10:d=1", path("anim.gif"))
    ff("-f", "lavfi", "-i", "color=c=0x2060c0:s=200x100", "-frames:v", "1", path("blue.png"))
    ff("-f", "lavfi", "-i", "color=c=0xc04020:s=1280x720:r=24:d=1", "-c:v", "libx264", "-pix_fmt", "yuv420p", path("hd.mp4"))

    clip, green_i, green_v = upload(path("clip.mp4")), upload(path("green.png")), upload(path("green.mp4"))
    photo, tone, anim, hd = upload(path("photo.png")), upload(path("tone.wav")), upload(path("anim.gif")), upload(path("hd.mp4"))
    check("probe video", clip["kind"] == "video" and clip["width"] == 640 and clip["has_audio"], str(clip))
    check("probe image", photo["kind"] == "image" and photo["width"] == 800, str(photo))
    check("probe audio", tone["kind"] == "audio", str(tone))
    check("probe gif", anim["kind"] == "video", str(anim))

    # ---- every output format ----
    fm = requests.get(f"{URL}/api/formats").json()
    for ext in fm["video"]:
        if (r := export(clip, f"video->{ext}", output=ext)):
            ok, why = decodes_cleanly(r[0])
            check(f"video->{ext} decodes", ok, why)
            check(f"video->{ext} has both streams", vstream(r[0]) is not None and has_audio(r[0]))
    for ext in fm["animation"]:
        if (r := export(clip, f"video->{ext}", output=ext, trim={"start": 0, "end": 1})):
            check(f"video->{ext} decodes", *decodes_cleanly(r[0]))
    for ext in fm["image"]:
        for src, label in ((photo, "image"), (clip, "video")):
            if ext == "webp" and label == "video":
                continue
            if (r := export(src, f"{label}->{ext}", output=ext)):
                if ext == "jxl" or ext == "qoi":
                    check(f"{label}->{ext} decodes", *decodes_cleanly(r[0]))
                else:
                    check(f"{label}->{ext} decodes", vstream(r[0]) is not None and decodes_cleanly(r[0])[0], decodes_cleanly(r[0])[1])
    if (r := export(clip, "video->animated webp", output="webp", trim={"start": 0, "end": 1})):
        data = open(r[0], "rb").read()
        check("animated webp has frames", data.count(b"ANMF") > 10, data.count(b"ANMF"))
    for ext in fm["audio"]:
        for src, label in ((tone, "audio"), (clip, "video")):
            if (r := export(src, f"{label}->{ext}", output=ext)):
                check(f"{label}->{ext} decodes", has_audio(r[0]) and decodes_cleanly(r[0])[0], decodes_cleanly(r[0])[1])
    for ext in ("mp4", "gif", "mov"):
        if (r := export(anim, f"gif->{ext}", output=ext)):
            check(f"gif->{ext} decodes", *decodes_cleanly(r[0]))
    for src, label in ((photo, "image"),):
        if (r := export(src, "image->mp4", output="mp4")):
            d = float(probe(r[0])["format"]["duration"])
            check("image->mp4 holds 3s", 2.8 < d < 3.2, d)
        if (r := export(src, "image->gif", output="gif")):
            check("image->gif one frame", int(vstream(r[0])["nb_read_frames"]) == 1)
    if (r := export(tone, "audio->mp4 waveform", output="mp4")):
        check("waveform video", vstream(r[0])["width"] == 1280 and has_audio(r[0]))
    if (r := export(tone, "audio->png waveform", output="png")):
        check("waveform picture", vstream(r[0])["width"] == 1600)
    if (r := export(clip, "custom extension mxf->", output="nut")):
        check("custom extension decodes", *decodes_cleanly(r[0]))
    export(photo, "image->mp3 refused", output="mp3", expect_error="no audio")

    # ---- resize ----
    for label, rs, want in [
        ("percent", {"percent": 50}, (320, 180)), ("width only", {"width": 200}, (200, 112)),
        ("fit", {"width": 300, "height": 300, "mode": "fit"}, (300, 168)),
        ("crop", {"width": 300, "height": 300, "mode": "crop"}, (300, 300)),
        ("pad", {"width": 300, "height": 300, "mode": "pad"}, (300, 300)),
        ("stretch", {"width": 300, "height": 500, "mode": "stretch"}, (300, 500)),
    ]:
        if (r := export(clip, f"resize {label}", output="mp4", resize=rs)):
            v = vstream(r[0])
            check(f"resize {label} dims", abs(v["width"] - want[0]) <= 1 and abs(v["height"] - want[1]) <= 1, (v["width"], v["height"]))
    if (r := export(photo, "resize image", output="same", resize={"width": 123})):
        check("resize image dims", vstream(r[0])["width"] == 123)

    # ---- compression ----
    big = export(clip, "compress q90", output="mp4", compress={"quality": 90})
    small = export(clip, "compress q20", output="mp4", compress={"quality": 20})
    if big and small:
        check("lower quality is smaller", small[1]["size"] < big[1]["size"] * 0.5, (small[1]["size"], big[1]["size"]))
    for ext, mb in (("mp4", 0.25), ("webm", 0.25), ("mp3", 0.04)):
        if (r := export(clip, f"target {mb}MB {ext}", output=ext, compress={"target_mb": mb})):
            check(f"target {ext} fits", mb * 0.5e6 < r[1]["size"] <= mb * 1.03e6, r[1]["size"])
    for ext in ("jpg", "webp", "avif"):
        if (r := export(photo, f"target 15KB {ext}", output=ext, compress={"target_mb": 0.015})):
            check(f"target {ext} fits", r[1]["size"] <= 15000, r[1]["size"])
    a = export(photo, "png lossless", output="png")
    b = export(photo, "png lossy", output="png", compress={"quality": 20})
    if a and b:
        check("lossy png smaller", b[1]["size"] < a[1]["size"], (b[1]["size"], a[1]["size"]))

    # ---- chroma key ----
    key = {"color": "#00ff00", "tolerance": 30, "softness": 10, "despill": 50, "background": "transparent"}
    if (r := export(green_i, "key image png", output="png", chroma=key)):
        check("key: green gone", pixel(r[0], 10, 10)[3] == 0, pixel(r[0], 10, 10))
        check("key: red kept", near(pixel(r[0], 140, 110), (255, 0, 0, 255)), pixel(r[0], 140, 110))
        check("key: white kept", near(pixel(r[0], 250, 40), (255, 255, 255, 255)), pixel(r[0], 250, 40))
    for ext, dec in (("webm", ("-c:v", "libvpx-vp9")), ("mov", ()), ("mkv", ("-c:v", "libvpx-vp9")), ("gif", ()), ("apng", ()), ("webp", None)):
        if (r := export(green_v, f"key video {ext}", output=ext, chroma=key)) and dec is not None:
            check(f"key {ext} transparent", pixel(r[0], 10, 10, decoder=dec)[3] < 10, pixel(r[0], 10, 10, decoder=dec))
            px = pixel(r[0], 140, 110, decoder=dec)
            check(f"key {ext} subject", near(px, (255, 0, 0, 255), 14), px)
            if ext == "webm":
                again = upload(r[0])
                check("alpha webm re-read", again["has_alpha"], again)
                if (r2 := export(again, "alpha webm -> png", output="png", time=0.5)):
                    check("alpha survives a second pass", pixel(r2[0], 10, 10)[3] < 10, pixel(r2[0], 10, 10))
    if (r := export(green_v, "key video mp4 colour fill", output="mp4", chroma={**key, "background": "color", "bg_color": "#2040a0"})):
        check("key: fill colour", near(pixel(r[0], 10, 10), (32, 64, 160), 6), pixel(r[0], 10, 10))
    if (r := export(green_v, "key mp4 flattened note", output="mp4", chroma=key)):
        check("flatten note", "cannot store transparency" in (r[1]["note"] or ""), r[1]["note"])
    with open(path("blue.png"), "rb") as f:
        requests.post(f"{URL}/api/files/{green_i['id']}/background", files={"file": ("blue.png", f)}).raise_for_status()
    if (r := export(green_i, "key image background", output="png", chroma={**key, "background": "image"})):
        check("key: image behind", near(pixel(r[0], 10, 10), (32, 96, 192), 6), pixel(r[0], 10, 10))
    if (r := export(green_i, "key white", output="png", chroma={**key, "color": "#ffffff", "tolerance": 15})):
        check("key any colour (white)", pixel(r[0], 250, 40)[3] == 0 and pixel(r[0], 10, 10)[3] == 255)

    # ---- colour operations ----
    base = {"tolerance": 30, "softness": 10, "keep_shading": True}
    cases = [
        ("invert", {"mode": "invert"}, (0, 255, 255), (255, 0, 255)),
        ("invert_only", {"mode": "invert_only", "from": "#ff0000"}, (0, 255, 255), (0, 255, 0)),
        ("replace", {"mode": "replace", "from": "#ff0000", "to": "#0000ff"}, (0, 0, 255), (0, 255, 0)),
        ("swap", {"mode": "swap", "from": "#ff0000", "to": "#00ff00"}, (0, 255, 0), (255, 0, 0)),
        ("duotone", {"mode": "duotone", "from": "#000000", "to": "#ffffff"}, (76, 76, 76), (150, 150, 150)),
    ]
    for name, op, box, bg in cases:
        if (r := export(green_i, f"colour {name}", output="png", color={**base, **op})):
            check(f"colour {name} box", near(pixel(r[0], 140, 110), box), pixel(r[0], 140, 110))
            check(f"colour {name} background", near(pixel(r[0], 10, 10), bg), pixel(r[0], 10, 10))
    if (r := export(green_v, "colour replace on video", output="mp4", color={**base, "mode": "replace", "from": "#00ff00", "to": "#ff00ff"})):
        check("video replace", near(pixel(r[0], 10, 10), (255, 0, 255), 10), pixel(r[0], 10, 10))

    # ---- colour fidelity ----
    src_px = pixel(path("hd.mp4"), 100, 100)
    ref = subprocess.run(["ffmpeg", "-v", "error", "-i", path("hd.mp4"), "-vf", "scale=in_color_matrix=bt709,format=rgba,crop=1:1:100:100",
                          "-frames:v", "1", "-f", "rawvideo", "-"], capture_output=True).stdout
    if (r := export(hd, "hd fx roundtrip", output="mp4", color={**base, "mode": "invert_only", "from": "#00ff00"})):
        check("HD colour unchanged by fx pipeline", near(pixel(r[0], 100, 100), tuple(ref[:3]), 4), (pixel(r[0], 100, 100), tuple(ref[:3]), src_px))

    # ---- corruption ----
    clean = export(clip, "clean baseline", output="mp4")
    for mode in ("datamosh", "bitstream", "signal", "pixelsort"):
        r = export(clip, f"corrupt {mode}", output="mp4", corrupt={mode: True, "intensity": 70, "seed": 5})
        if r and clean:
            check(f"corrupt {mode} plays", *decodes_cleanly(r[0]))
            n = int(vstream(r[0])["nb_read_frames"])
            check(f"corrupt {mode} keeps length", abs(n - 120) <= 3, n)
            d = difference(r[0], clean[0])
            check(f"corrupt {mode} is visible", d > 3, f"mean difference {d:.2f}")
            print(f"  {mode}: frames={n} difference={d:.1f}")
    if (r := export(clip, "corrupt everything strength 100", output="webm",
                    corrupt={"datamosh": True, "bitstream": True, "signal": True, "pixelsort": True, "audio": True, "intensity": 100})):
        check("max corruption plays", *decodes_cleanly(r[0]))
    for seed in (1, 2, 3):
        if (r := export(photo, f"corrupt image seed {seed}", output="png", corrupt={"bitstream": True, "intensity": 80, "seed": seed})):
            check("corrupt image opens", *decodes_cleanly(r[0]))
            check("corrupt image visible", difference(r[0], path("photo.png")) > 1, difference(r[0], path("photo.png")))
    if (r := export(anim, "corrupt gif", output="gif", corrupt={"datamosh": True, "bitstream": True, "intensity": 60})):
        check("corrupt gif plays", *decodes_cleanly(r[0]))
    a = export(tone, "clean wav", output="wav")
    b = export(tone, "glitched wav", output="wav", corrupt={"audio": True, "intensity": 80})
    if a and b:
        check("audio glitch changes sound, keeps length",
              open(a[0], "rb").read() != open(b[0], "rb").read() and abs(a[1]["size"] - b[1]["size"]) < 100)

    # ---- frames, trim, fps, mute, single frame ----
    if (r := export(clip, "frames zip", output="frames", trim={"start": 0, "end": 1}, fps=10)):
        names = zipfile.ZipFile(r[0]).namelist()
        check("frames count", len(names) == 10, len(names))
    if (r := export(green_v, "keyed frames zip", output="frames", chroma=key, fps=5)):
        z = zipfile.ZipFile(r[0])
        z.extract(z.namelist()[0], path("kf"))
        check("keyed frames keep alpha", pixel(os.path.join(path("kf"), z.namelist()[0]), 10, 10)[3] == 0)
    if (r := export(clip, "trim/fps/mute", output="mp4", trim={"start": 1, "end": 3}, fps=15, mute=True)):
        v = vstream(r[0])
        check("trim+fps", int(v["nb_read_frames"]) == 30 and not has_audio(r[0]), (v["nb_read_frames"], has_audio(r[0])))

    # ---- preview, reuse, cancel ----
    for f, label in ((clip, "video"), (photo, "image"), (anim, "gif")):
        r = requests.post(f"{URL}/api/files/{f['id']}/preview", json={"time": 0.5, "options": {"chroma": key, "corrupt": {"signal": True, "bitstream": True}}})
        check(f"preview {label}", r.status_code == 200 and r.content[:4] == b"\x89PNG", r.text[:200])
    if clean:
        r = requests.post(f"{URL}/api/jobs/{clean[2]}/reuse")
        check("reuse result", r.status_code == 200 and r.json()["kind"] == "video", r.text)
        r = requests.get(f"{URL}/api/jobs/{clean[2]}/result", headers={"Range": "bytes=0-99"})
        check("range request", r.status_code == 206 and len(r.content) == 100, r.status_code)
    jid = requests.post(f"{URL}/api/jobs", json={"file_id": clip["id"], "options": {"output": "webm", "resize": {"percent": 400}}}).json()["id"]
    time.sleep(0.8)
    requests.delete(f"{URL}/api/jobs/{jid}")
    for _ in range(100):
        s = requests.get(f"{URL}/api/jobs/{jid}").json()
        if s["status"] != "running":
            break
        time.sleep(0.1)
    check("cancel", s["status"] == "cancelled", s)

    # ---- guard rails ----
    r = requests.get(URL + "/", headers={"Host": "evil.example"})
    check("foreign host refused", r.status_code == 403, r.status_code)
    r = requests.post(URL + "/api/jobs", json={}, headers={"Origin": "https://evil.example"})
    check("foreign origin refused", r.status_code == 403, r.status_code)
    export(photo, "bad extension refused", output="../x", expect_error="extension")
    export(photo, "bad colour refused", output="png", chroma={"color": "red,movie=/etc/passwd"}, expect_error="not a colour")
    open(path("list.mp4"), "w").write("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nfile:///etc/passwd\n#EXT-X-ENDLIST\n")
    with open(path("list.mp4"), "rb") as f:
        r = requests.post(f"{URL}/api/files", files={"file": ("list.mp4", f)})
    check("playlist refused", r.status_code == 400, r.text)
    r = requests.post(f"{URL}/api/files", files={"file": ("junk.mp4", io.BytesIO(os.urandom(2000)))})
    check("junk refused", r.status_code == 400 and "could not be read" in r.text, r.text)
    for asset in ("/", "/app.js", "/style.css", "/font.woff2"):
        check(f"serves {asset}", requests.get(URL + asset).status_code == 200)


if __name__ == "__main__":
    server = subprocess.Popen([BIN], env={**os.environ, "PORT": str(PORT)}, stdout=subprocess.DEVNULL)
    try:
        for _ in range(50):
            try:
                requests.get(URL, timeout=1)
                break
            except requests.ConnectionError:
                time.sleep(0.1)
        main()
    finally:
        server.send_signal(2)
        server.wait(timeout=10)
    print(f"\n{passes} checks passed, {len(failures)} failed. Outputs in {TMP}")
    sys.exit(1 if failures else 0)
