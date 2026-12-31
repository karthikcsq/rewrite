"""Breaks an installed layerfast in the middle of Docker's work. Nothing may fail.

    sudo python3 tests/docker.py [ROUNDS]

For a machine that can be thrown away: it needs systemd, Docker with the containerd
image store, and install.sh --builds --restart. It kills layerfast's processes,
limits their memory and makes and removes images named layerfast-test.
"""
import hashlib, io, os, random, re, subprocess, sys, tarfile, tempfile, threading, time

ROUNDS = int(sys.argv[1]) if len(sys.argv) > 1 else 10
IMAGE = "layerfast-test"
WORK = tempfile.mkdtemp(prefix="layerfast-", dir="/var/tmp")
LIST = "cd / && find p -print0 | sort -z | xargs -0 stat -c '%n %f %u %g %h %Y %s' && find p -type f -print0 | sort -z | xargs -0 sha256sum"


def run(*a, ok=True, **k):
    p = subprocess.run(a, capture_output=True, text=True, **k)
    if ok and p.returncode:
        sys.exit(f"FAIL {' '.join(a)[:200]}\n{p.stdout[-1500:]}{p.stderr[-1500:]}")
    return p.stdout


def docker(*a, **k):
    return run("docker", *a, **k)


def log(since, what):
    return len(re.findall(what, run("journalctl", "-u", "layerfast", "--since", f"@{since}", "-o", "cat")))


def pids(name):
    return [int(p) for p in run("pgrep", "-x", name, ok=False).split()]


def worker():
    return pids("layerfast-work")


def tree(image):
    return docker("run", "--rm", image, "sh", "-c", LIST)


def digest(image):
    return docker("image", "inspect", "-f", "{{.RootFS.Layers}}", image).strip()


def meanwhile(act, work):
    """Runs `work` while `act` runs again and again."""
    stop = threading.Event()

    def loop():
        while not stop.is_set():
            act()
            time.sleep(0.01)
    t = threading.Thread(target=loop)
    t.start()
    try:
        return work()
    finally:
        stop.set()
        t.join()


def restart():
    time.sleep(random.uniform(0.3, 0.9))
    run("systemctl", "restart", "layerfast")


limits = {}


def kill_worker():
    """Kills a worker once it has worked for a while. An idle one uses no CPU."""
    for p in worker():
        try:
            with open(f"/proc/{p}/stat") as f:
                ticks = sum(map(int, f.read().rsplit(")", 1)[1].split()[11:13]))
            if ticks > limits.setdefault(p, random.randint(3, 25)):
                os.kill(p, 9)
        except (ProcessLookupError, FileNotFoundError):
            pass


def passed(name, info=""):
    print("PASS", name, info, flush=True)


r = random.Random(1)
words = [r.randbytes(6).hex().encode() for _ in range(3000)]
with tarfile.open(f"{WORK}/p.tar", "w") as t:
    for d in ["p"] + [f"p/{i}" for i in range(200)]:
        e = tarfile.TarInfo(d)
        e.type, e.mode, e.mtime = tarfile.DIRTYPE, 0o755, 1_700_000_000
        t.addfile(e)
    for i in range(20000):
        n = r.choice([0, 300, 5000, 20000])
        data = r.randbytes(n) if i % 4 == 0 else b" ".join(r.choices(words, k=n // 13))
        e = tarfile.TarInfo(f"p/{i % 200}/f{i}")
        e.size, e.mode, e.uid, e.mtime = len(data), r.choice([0o644, 0o755, 0o4755]), r.choice([0, 1000]), 1_700_000_000 + i
        t.addfile(e, io.BytesIO(data))
    big = b"".join(b" ".join(r.choices(words, k=80000)) for _ in range(150))
    e = tarfile.TarInfo("p/big")
    e.size, e.mtime = len(big), 1_700_000_000
    t.addfile(e, io.BytesIO(big))
FILE = "FROM alpine:3.22\nARG N\nRUN echo $N > /n\nADD p.tar /\n"


def build(tag=IMAGE):
    docker("build", "-q", "--build-arg", f"N={time.time()}", "-t", tag, "-f", "-", WORK, input=FILE)


def load():
    docker("load", "-qi", f"{WORK}/image.tar")


def forget():
    docker("rmi", "-f", IMAGE)


start = time.time()
build()
want, layer = tree(IMAGE), digest(IMAGE).split()[-1]
assert log(start, "packed .* entries"), "the build did not go through layerfast"
assert want.count("\n") > 40000, want[-500:]
passed("build")

docker("save", "-o", f"{WORK}/image.tar", IMAGE)
forget()
docker("builder", "prune", "-af")
start = time.time()
load()
assert tree(IMAGE) == want and log(start, "unpacked"), "the load did not go through layerfast"
passed("load")

start = time.time()
for _ in range(ROUNDS):
    forget()
    meanwhile(kill_worker, load)
    assert tree(IMAGE) == want, "a load with a killed worker gave other files"
n = log(start, "unpacking left to containerd: the worker ended")
assert n, "no kill hit a load"
passed("worker killed during loads", f"{n} layers taken over by containerd")

start = time.time()
for _ in range(ROUNDS):
    meanwhile(kill_worker, build)
    assert tree(IMAGE) == want, "a build with a killed worker gave other files"
    assert digest(IMAGE).split()[-1] == layer, "a build with a killed worker gave another layer"
n = log(start, "left to containerd: the worker ended")
assert n, "no kill hit a build"
passed("worker killed during builds", f"{n} layers taken over by containerd")

start = time.time()
for _ in range(ROUNDS):
    forget()
    meanwhile(restart, load)
    assert tree(IMAGE) == want
passed("service restarted during loads", f"{log(start, 'listening on')} restarts")

for _ in range(ROUNDS):
    forget()
    for p in pids("layerfast"):
        os.kill(p, 9)
    load()
    assert tree(IMAGE) == want
passed("service killed just before loads")

time.sleep(2)
forget()
start = time.time()
run("systemctl", "set-property", "--runtime", "layerfast", "MemoryMax=40M", "MemorySwapMax=0")
load()
assert tree(IMAGE) == want
n = log(start, "unpacking left to containerd: the worker ended")
run("systemctl", "set-property", "--runtime", "layerfast", "MemoryMax=infinity", "MemorySwapMax=infinity")
assert n, "the limit did not end the worker"
passed("out of memory", f"{n} layers taken over by containerd")

time.sleep(2)
box = docker("run", "-d", IMAGE, "sleep", "600").strip()
docker("exec", box, "sh", "-c", "echo hi > /p/new")
start = time.time()
docker("commit", box, IMAGE + ":commit")
assert "p/new" in tree(IMAGE + ":commit") and log(start, "packed"), "the commit did not go through layerfast"
meanwhile(kill_worker, lambda: [docker("commit", box, IMAGE + ":commit") for _ in range(ROUNDS)])
assert "p/new" in tree(IMAGE + ":commit")
docker("rm", "-f", box)
passed("commit, also with the worker killed")

time.sleep(2)
start = time.time()
name = "docker.io/library/python:3.12-alpine"
run("ctr", "-n", "layerfast-test", "images", "pull", name)
n = log(start, "unpacked")
assert n >= 3, "ctr did not use layerfast"
run("ctr", "-n", "layerfast-test", "images", "rm", "--sync", name)
passed("ctr images pull", f"{n} layers")
docker("rmi", "-f", IMAGE, IMAGE + ":commit")
run("rm", "-rf", WORK)
