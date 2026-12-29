"""Run by test-remote inside its private audio server: DIR SPEECH.wav"""
import array, fcntl, json, math, os, re, shutil, signal, socket, subprocess, sys, threading, time, urllib.request, wave

D, WAV = sys.argv[1], sys.argv[2]
HERE = os.path.dirname(os.path.abspath(__file__))
MIC, SPK = "telepresence_microphone", "telepresence_speaker"
failed, procs = [], []


def check(name, ok, detail=""):
    print(f"{'PASS' if ok else 'FAIL'}  {name}" + (f"  ({detail})" if detail else ""), flush=True)
    if not ok:
        failed.append(name)


def sh(*cmd):
    return subprocess.run(cmd, capture_output=True, text=True).stdout


def start(cmd, **kw):
    p = subprocess.Popen(cmd, start_new_session=True, **kw)
    procs.append(p)
    return p


def wait_for(what, seconds, step=0.2):
    end = time.time() + seconds
    while time.time() < end:
        v = what()
        if v:
            return v
        time.sleep(step)
    return None


def http(port, path, body=None, timeout=60):
    r = urllib.request.Request(f"http://127.0.0.1:{port}{path}", None if body is None else json.dumps(body).encode(),
                               {"content-type": "application/json"})
    with urllib.request.urlopen(r, timeout=timeout) as a:
        return a.read()


def up(port):
    try:
        return http(port, "/status", timeout=2)
    except OSError:
        return None


class Capture:
    """What arrives at a loudspeaker, as 16 kHz samples."""

    def __init__(self, sink):
        self.x = bytearray()
        p = start(["parec", "-d", sink + ".monitor", "--format=s16le", "--rate=16000", "--channels=1",
                   "--latency-msec=50"], stdout=subprocess.PIPE)

        def read():
            while c := p.stdout.read(1600):
                self.x += c
        threading.Thread(target=read, daemon=True).start()

    def level(self, since):
        a = array.array("h", bytes(self.x[since:len(self.x) // 2 * 2]))
        return math.sqrt(sum(v * v for v in a) / max(len(a), 1))


def say_into_microphone(path):
    """A recording into the virtual microphone, as telepresence does it: an explicit link, no automatic one."""
    p = start(["gst-launch-1.0", "-q", "filesrc", f"location={path}", "!", "wavparse", "!", "audioconvert", "!",
               "audioresample", "!", "audio/x-raw,rate=48000,channels=1", "!", "pipewiresink",
               'stream-properties=p,node.autoconnect=false,node.name=feed'], stderr=subprocess.DEVNULL)
    wait_for(lambda: subprocess.run(["pw-link", "feed:output_MONO", f"{MIC}:input_MONO"],
                                    capture_output=True).returncode == 0, 5, 0.05)
    return p


def linked_to(source):
    """Is a recording program listening to this microphone?"""
    out, at = sh("pw-link", "-l"), False
    for line in out.splitlines():
        if not line.startswith(" "):
            at = line.startswith(source + ":")
        elif at and "|->" in line and ("aplay" in line or "arecord" in line):
            return True
    return False


# silence before and after, so that nothing is lost while the link is made and the last words can settle
with wave.open(WAV) as w:
    params, frames = w.getparams(), w.readframes(w.getnframes())
quiet = bytes(params.framerate * params.sampwidth * params.nchannels)
with wave.open(f"{D}/say.wav", "wb") as w:
    w.setparams(params)
    w.writeframes(quiet + frames + quiet * 2)

def launcher():
    """The `ikuri` command itself, with stand-ins for sudo, systemctl, curl, telepresence and chatus."""
    b, r = f"{D}/stubs", f"{D}/calls"   # apart: what is cleared between runs must never be a stand-in
    os.makedirs(b, exist_ok=True), os.makedirs(r, exist_ok=True)
    stubs = {"sudo": 'echo "$*" >> $R/sudo; case "$*" in *" start "*) : > $R/active;; *" stop "*) rm -f $R/active;; esac',
             "systemctl": '[ -e $R/active ]',
             "curl": """[ -e $R/silent ] && exit 7; [ -e $R/listening ] && l=true || l=false; echo "{\\"listening\\":$l}\"""",
             "chatus": 'echo "$*" > $R/chatus; printf %s "$IKURI_GREET_WAIT" > $R/wait',
             "telepresence": '[ -e $R/phone ] || exit 1; printf \'{ "state": "%s" }\\n\' "$(cat $R/phone)"'}
    for name, body in stubs.items():
        with open(f"{b}/{name}", "w") as f:
            f.write(f"#!/bin/sh\nR={r}\n{body}\n")
        os.chmod(f"{b}/{name}", 0o755)
    env = dict(os.environ, PATH=f"{b}:{os.environ['PATH']}", IKURI_LOGS=f"{r}/log", IKURI_CHATUS=f"{b}/chatus",
               IKURI_DIR=r)
    read = lambda n: open(f"{r}/{n}").read().strip() if os.path.exists(f"{r}/{n}") else ""
    put = lambda n, t: open(f"{r}/{n}", "w").write(t)

    def run(*args, phone="connected", active=False, listening=False, other=False, leave=None):
        for n in ("sudo", "chatus", "wait", "phone", "active", "listening", "silent"):
            if os.path.exists(f"{r}/{n}"):
                os.remove(f"{r}/{n}")
        if phone:
            put("phone", phone)
        if active:
            put("active", "")
        if listening:
            put("listening", "")
        if leave:
            put("silent", "")   # the service never gets ready: the launcher is still waiting for it
        # the real sudo would start the real service
        for n in stubs:
            if shutil.which(n, path=env["PATH"]) != f"{b}/{n}":
                raise SystemExit(f"stand-in for {n} is not in place")
        held = None
        if other:   # another ikuri is running
            os.makedirs(f"{r}/log", exist_ok=True)
            held = open(f"{r}/log/users", "a")
            fcntl.flock(held, fcntl.LOCK_SH)
        p = subprocess.Popen([f"{HERE}/ikuri", *args], env=env, stdout=subprocess.PIPE, text=True,
                             start_new_session=True)
        if leave:
            time.sleep(2)
            p.stdout.close() if leave == "pipe" else os.killpg(p.pid, leave)
            p.wait(timeout=20)
            if held:
                held.close()
            return p.returncode, ""
        out = p.communicate(timeout=20)[0]
        if held:
            held.close()
        return p.returncode, out

    rc, _ = run("remote", "--continue")
    check("`ikuri remote` chooses the phone", rc == 0 and read("log/where") == "remote"
          and "start ikuri-speech" in read("sudo") and read("chatus") == "--yolo --continue", read("chatus"))
    rc, _ = run("--continue")
    check("`ikuri` chooses the room", rc == 0 and read("log/where") == "room" and read("chatus") == "--yolo --continue")
    rc, out = run("remote", active=True, other=True)
    check("refuses the phone while ikuri is in the room", rc == 1 and "already running for the room" in out
          and not read("chatus") and not read("sudo") and read("log/where") == "room")
    rc, out = run("remote", active=True, listening=True)
    check("refuses while somebody is listened to", rc == 1 and not read("sudo") and read("log/where") == "room")
    rc, out = run(active=True, other=True)
    check("joins an ikuri in the same place, and leaves the service to it",
          rc == 0 and read("chatus") == "--yolo" and "stop" not in read("sudo"), read("sudo"))
    rc, out = run("remote", active=True)
    check("starts a left-behind service anew, for the phone", rc == 0 and "starting it anew" in out
          and read("log/where") == "remote" and [l.split()[1] for l in read("sudo").splitlines()] == ["stop", "start", "stop"],
          read("sudo"))
    for name, how in [("Ctrl-C", signal.SIGINT), ("a closed terminal", signal.SIGHUP), ("a closed pipe", "pipe")]:
        run(leave=how)
        check(f"{name} while it loads stops the service", read("sudo").endswith("stop ikuri-speech"), read("sudo"))
    rc, out = run("remote", phone=None)
    check("refuses without telepresence", rc == 1 and "not running" in out and not read("sudo"))
    check("with a phone there, nothing to wait for", run("remote")[0] == 0 and not read("wait"), read("wait"))
    rc, out = run("remote", phone="idle")
    check("starts without waiting for the phone", rc == 0 and "no phone yet" in out and read("log/where") == "remote"
          and "start ikuri-speech" in read("sudo") and read("chatus") == "--yolo")
    hold = read("wait")
    w = subprocess.Popen(["sh", "-c", hold], env=env)
    time.sleep(1.5)
    check("the greeting's wait goes on without a phone", bool(hold) and w.poll() is None)
    put("phone", "connected")
    check("and ends when it connects", w.wait(timeout=5) == 0)


launcher()

module = {}
for name, extra in [("room_mic", ["media.class=Audio/Source/Virtual"]), ("room_out", []),
                    (MIC, ["media.class=Audio/Source/Virtual"]), (SPK, [])]:
    module[name] = sh("pactl", "load-module", "module-null-sink", f"sink_name={name}", "channels=1",
                      "channel_map=mono", *extra).strip()
sh("pactl", "set-default-source", "room_mic")
sh("pactl", "set-default-sink", "room_out")

try:
    camera = os.path.exists("/dev/video10")
    if camera:
        # our own camera worker: no faces are looked for, nothing goes into ikuri's logs
        start(["/nvme/yolo/.venv/bin/python", "/nvme/ikuri/bin/vision.py", "--port", "8101", "--dev", "/dev/video10",
               "--format", "YU12", "--no-face", "--events", f"{D}/log/events.jsonl",
               "--sidecar-log", f"{D}/log/sidecar.jsonl", "--tmp", f"{D}/frame.raw"],
              stdout=open(f"{D}/vision.log", "w"), stderr=subprocess.STDOUT)
        check("camera worker starts on the virtual camera", wait_for(lambda: up(8101), 30) is not None)
        ok = wait_for(lambda: json.loads(up(8101) or b"{}").get("frames", 0) > 0, 20)
        s = json.loads(up(8101) or b"{}")
        check("camera frames are read", bool(ok) and s.get("last_error") is None, f"dev {s.get('dev')}, {s.get('last_error')}")
        jpg = http(8101, "/frame")
        check("/frame is a JPEG", jpg[:2] == b"\xff\xd8", f"{len(jpg)} bytes")
    else:
        print("----  no /dev/video10: the camera is left out")

    env = dict(os.environ, IKURI_WHERE="remote", IKURI_LOGS=f"{D}/log", HF_HUB_OFFLINE="1", TRANSFORMERS_OFFLINE="1")
    # as the service may have them for the room: remote mode must not take them
    env.update(IKURI_MIC="plughw:CARD=room", IKURI_OUT="plughw:CARD=room")
    if not camera:
        env["IKURI_REMOTE_CAM"] = "/dev/null"
    service = start([f"{HERE}/speech"], env=env)
    log = lambda: open(f"{D}/log/speech.log").read() if os.path.exists(f"{D}/log/speech.log") else ""
    ready = wait_for(lambda: up(8097) and up(8096), 180, 1)
    check("speech service starts in remote mode", ready is not None, "" if ready else log()[-600:])
    if not ready:
        raise SystemExit(1)

    events = []

    def listen():
        s = socket.create_connection(("127.0.0.1", 8097))
        s.sendall(b"GET /events HTTP/1.1\r\n\r\n")
        for line in s.makefile("rb"):
            if line.startswith(b"{"):
                events.append((time.time(), json.loads(line)))
    threading.Thread(target=listen, daemon=True).start()

    def words(since):
        return " ".join(e.get("text", "") for t, e in events if t >= since and e["ev"] in ("phrase", "open"))

    args = []
    for pid in sh("pgrep", "-f", "voxrs-live live").split():
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            args += f.read().decode().split("\0")
    check("takes the phone's devices, whatever is set for the room",
          {f"mic=pulse:{MIC}", f"out=pulse:{SPK}", "echo=far"} <= set(args), " ".join(a for a in args if a[:4] in ("mic=", "out=", "echo")))
    check("listens to the virtual microphone", wait_for(lambda: linked_to(MIC), 15) is not None)
    check("not to the room's", not linked_to("room_mic"))
    speaker, room = Capture(SPK), Capture("room_out")
    time.sleep(3)

    t = time.time()
    say_into_microphone(f"{D}/say.wav")
    wait_for(lambda: any(e["ev"] == "turn" for u, e in events if u >= t), 30)
    heard = words(t)
    # words that are really in the recording: long ones, without the speaker tags
    def content(text):
        return {w.lower() for w in re.findall(r"\w{5,}", re.sub(r"\[[^\]]*\]", " ", text))}
    expected = content(" ".join(e.get("text", "") for u, e in events if u >= t and e["ev"] == "phrase"))
    check("hears what is said into the phone", bool(expected), heard[-120:])

    time.sleep(2)
    at, rat = len(speaker.x), len(room.x)
    long = ("Here is a rather long answer, so that there is time to speak over it. " * 3).strip()
    def speak():
        try:
            http(8097, "/speak", {"text": long, "wait": True})
        except OSError:
            pass   # the service stopped under it
    threading.Thread(target=speak, daemon=True).start()
    spoke = wait_for(lambda: speaker.level(at) > 300, 30)
    check("speaks into the phone", spoke is not None, f"level {speaker.level(at):.0f}")
    time.sleep(2)   # well inside the 12 s for which a loudspeaker in a room would keep people unheard
    t = time.time()
    say_into_microphone(f"{D}/say.wav")
    wait_for(lambda: content(words(t)) & expected, 15)
    over = words(t)
    if not content(over) & expected or os.environ.get("VERBOSE"):
        for u, e in events:
            if u >= t - 3 and (e["ev"] != "tick" or os.environ.get("TICKS")):
                print(f"      {u - t:+6.1f} s  {e}")
    if os.environ.get("VERBOSE"):
        print("\n".join(l for l in log().splitlines() if "own voice" in l or "left out" in l))
    check("hears the caller while it speaks", bool(content(over) & expected), over[-120:])
    check("nothing comes out in the room", room.level(rat) < 5, f"level {room.level(rat):.0f}")

    time.sleep(3)
    sh("pactl", "unload-module", module[MIC])
    gone = wait_for(lambda: service.poll() is not None, 10, 0.1)
    check("stops when the virtual microphone disappears", gone is not None)
    time.sleep(1)
    check("and has not moved to the room's", not linked_to("room_mic"))
    check("says why", "is gone" in log())
    check("leaves no voice server behind", wait_for(lambda: not up(8096), 10) is not None)

    # the room as before: a recording in place of microphone and loudspeaker, the telepresence devices not needed
    with wave.open(f"{D}/say.wav") as w:
        x = array.array("h", w.readframes(w.getnframes()))[:: w.getframerate() // 16000 * w.getnchannels()]
    open(f"{D}/say.raw", "wb").write(x.tobytes())
    sh("pactl", "unload-module", module[SPK])
    here = start([f"{HERE}/speech"], env=dict(env, IKURI_WHERE="room", IKURI_PLAY=f"{D}/say.raw"))
    ok = wait_for(lambda: up(8097) and up(8096), 180, 1)
    events.clear()
    threading.Thread(target=listen, daemon=True).start()
    wait_for(lambda: any(e["ev"] == "phrase" for _, e in events), 40)
    check("the room mode still hears", ok is not None and bool(content(words(0)) & expected), words(0)[-80:])
    check("and needs no telepresence devices", here.poll() is None and "is gone" not in log())
    os.killpg(here.pid, signal.SIGTERM)
    wait_for(lambda: not up(8097) and not up(8096), 15)

    again = start([f"{HERE}/speech"], env=env)
    check("does not start without the virtual devices", wait_for(lambda: again.poll() is not None, 15) is not None
          and again.returncode != 0 and "no virtual microphone" in log())
finally:
    for p in procs:
        try:
            os.killpg(p.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass

print(f"\n{'all passed' if not failed else str(len(failed)) + ' failed: ' + ', '.join(failed)}")
sys.exit(1 if failed else 0)
