"""Times image export with and without layerfast, in two throwaway Docker daemons.

    python3 bench/builds.py LAYERFAST WORKDIR [ROUNDS]

LAYERFAST must be a static binary, since the daemons run on Alpine:
cargo build --release --target x86_64-unknown-linux-musl. WORKDIR should be on
the disk to test. The files left in it belong to root.
"""
import os, re, statistics, subprocess, sys, time

FAST, WORK = map(os.path.abspath, sys.argv[1:3])
ROUNDS = int(sys.argv[3]) if len(sys.argv) > 3 else 5
HERE = os.path.dirname(os.path.abspath(__file__))
START = """
mount --make-rshared /
mkdir -p /run/containerd
if [ "$0" = layerfast ]; then
  /layerfast serve 2>/var/log/layerfast.log &
  export BUILDKIT_DEBUG_FORCE_OVERLAY_DIFF=false
  containerd --config /install/containerd.toml >/var/log/containerd.log 2>&1 &
else
  containerd >/var/log/containerd.log 2>&1 &
fi
sleep 2
exec dockerd --containerd /run/containerd/containerd.sock >/var/log/dockerd.log 2>&1
"""
# The copy makes a new layer each round without installing again.
BUILD = """
FROM python:3.12 AS packages
RUN pip install -q --no-cache-dir --root-user-action=ignore --target /p numpy scipy pandas scikit-learn matplotlib sympy
FROM python:3.12
ARG N
RUN echo $N > /n
COPY --from=packages /p /p
"""


def docker(*a, **k):
    p = subprocess.run(["docker", *a], capture_output=True, text=True, **k)
    if p.returncode:
        sys.exit(p.stderr[-2000:])
    return p.stdout + p.stderr


times = {}
names = {"docker": "layerfast-bench-docker", "layerfast": "layerfast-bench-layerfast"}
try:
    for kind, name in names.items():
        docker("run", "-d", "--privileged", "--name", name, "-v", f"{FAST}:/layerfast:ro", "-v", f"{HERE}/../install:/install:ro",
               "-v", f"{WORK}/{kind}/c:/var/lib/containerd", "-v", f"{WORK}/{kind}/d:/var/lib/docker",
               "--entrypoint", "sh", "docker:29.7.1-dind", "-c", START, kind)
    time.sleep(8)
    for r in range(ROUNDS + 1):  # the first round installs and is not counted
        for label, extra in (("docker", ""), ("docker, zstd", ",compression=zstd"), ("layerfast", ""), ("layerfast, zstd", ",compression=zstd")):
            name = names[label.split(",")[0]]
            docker("exec", name, "sync")
            log = docker("exec", "-i", name, "docker", "build", "--progress=plain", "--build-arg", f"N={time.time()}",
                         "--output", "type=image,name=out" + extra, "-", input=BUILD)
            if r:
                times.setdefault(label, []).append(float(re.findall(r"#\d+ DONE ([\d.]+)s", log)[-1]))
    for label, t in times.items():
        print(f"{label:15} export and unpack: median {statistics.median(t):.1f} s ({min(t):.1f} to {max(t):.1f})")
    print(docker("exec", names["layerfast"], "sh", "-c", "grep -c packed /var/log/layerfast.log; grep 'left to' /var/log/layerfast.log || true"))
finally:
    subprocess.run(["docker", "rm", "-f", *names.values()], capture_output=True)
