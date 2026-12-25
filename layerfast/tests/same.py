"""Compares layerfast with Docker's own code on random layers.

    python3 tests/same.py LAYERFAST REFERENCE WORKDIR [ROUNDS] [SEED]
    python3 tests/same.py LAYERFAST REFERENCE WORKDIR BLOBS

The second form unpacks every gzip layer in the directory BLOBS instead.

Needs root, for overlay mounts and device files. REFERENCE is tests/reference.
A tar must match byte for byte. An unpacked tree must match in every attribute,
or layerfast must refuse and leave the directory empty, which hands the layer to
containerd.
"""
import collections, gzip, hashlib, io, os, random, shutil, stat, subprocess, sys, tarfile, time

FAST, REF, WORK = sys.argv[1:4]
BLOBS = sys.argv[4] if len(sys.argv) > 4 and os.path.isdir(sys.argv[4]) else None
ROUNDS = 0 if BLOBS else int(sys.argv[4]) if len(sys.argv) > 4 else 300
SEED = int(sys.argv[5]) if len(sys.argv) > 5 else 1
NAMES = ["a", "b", "c", "etc", "lib", "x.y", "a-b", "a b", "é", "日本", "n" * 90, "m" * 120, "é" * 60, ".hidden", "bin", "z" * 255]
CAPABILITY = bytes.fromhex("0100000200040000000000000000000000000000")
count = collections.Counter()


def run(*cmd, data=None):
    p = subprocess.run(cmd, input=data, capture_output=True)
    return p.returncode, p.stdout, p.stderr.decode(errors="replace").strip()


def content(r):
    n = r.choice([0, 1, 511, 512, 513, 4000, 70000] + ([1 << 20, (1 << 20) + 1, 3_333_333] if r.random() < 0.1 else []))
    return r.randbytes(n) if r.random() < 0.5 else (b"some text\n" * (n // 10 + 1))[:n]


def when(r):
    t = r.choice([0, 1, 10**9, 1_700_000_000, 2**33 + 5, -5, -1])
    return t * 10**9 + r.choice([0, 0, 1, 999_999_999, 123_456_789])


def walk(root):
    for d, dirs, files in os.walk(root):
        for n in dirs + files:
            yield os.path.join(d, n)


def decorate(r, p):
    s = os.lstat(p)
    if r.random() < 0.2:
        os.lchown(p, r.choice([0, 1000, 65534, 3_000_000]), r.choice([0, 5, 2_500_000]))
    if not stat.S_ISLNK(s.st_mode):
        if r.random() < 0.3:
            os.chmod(p, r.choice([0o644, 0o4755, 0o2755, 0o1777, 0o000, 0o600]))
        if stat.S_ISREG(s.st_mode) and r.random() < 0.1:
            os.setxattr(p, "security.capability", CAPABILITY)
        if stat.S_ISREG(s.st_mode) and r.random() < 0.05:
            os.setxattr(p, "user.note", b"not kept")
    if r.random() < 0.7:
        os.utime(p, ns=(when(r), when(r)), follow_symlinks=False)


def change(r, root):
    """One random edit to a mounted tree."""
    every = [root] + [p for p in walk(root)]
    dirs = [p for p in every if os.path.isdir(p) and not os.path.islink(p)]
    files = [p for p in every[1:] if os.path.isfile(p) and not os.path.islink(p)]
    new = os.path.join(r.choice(dirs), r.choice(NAMES))
    op = r.random()
    if len(new) > 3000:
        return
    if op < 0.5 and not os.path.lexists(new):
        k = r.random()
        if k < 0.4:
            with open(new, "wb") as f:
                f.write(content(r))
        elif k < 0.7:
            os.mkdir(new)
        elif k < 0.8:
            os.symlink(r.choice(["a", "../b", "/etc/x", "é", "l" * 150]), new)
        elif k < 0.92 and files:
            os.link(r.choice(files), new)
        elif k < 0.95:
            os.mkfifo(new)
        elif k < 0.98:
            os.mknod(new, r.choice([stat.S_IFCHR, stat.S_IFBLK]) | 0o600, os.makedev(r.choice([1, 8, 300]), r.choice([3, 70000])))
        else:
            import socket
            old = os.getcwd()
            os.chdir(os.path.dirname(new))
            try:
                socket.socket(socket.AF_UNIX).bind("sock")
            except OSError:
                pass
            os.chdir(old)
            return
        if os.path.lexists(new):
            decorate(r, new)
    elif op < 0.62 and len(every) > 1:
        p = r.choice(every[1:])
        shutil.rmtree(p) if os.path.isdir(p) and not os.path.islink(p) else os.unlink(p)
    elif op < 0.74 and len(dirs) > 1:
        # Remove a directory and make it again, with some of the same files.
        p = r.choice(dirs[1:])
        kept = [(os.path.relpath(f, p), open(f, "rb").read(), os.lstat(f)) for f in files if f.startswith(p + "/")]
        shutil.rmtree(p)
        os.mkdir(p)
        for rel, data, s in kept:
            if r.random() < 0.6:
                os.makedirs(os.path.dirname(os.path.join(p, rel)), exist_ok=True)
                with open(os.path.join(p, rel), "wb") as f:
                    f.write(data)
                os.chown(f.name, s.st_uid, s.st_gid)
                os.chmod(f.name, s.st_mode & 0o7777)
                if r.random() < 0.8:
                    os.utime(f.name, ns=(s.st_atime_ns, s.st_mtime_ns))
    elif op < 0.86 and files:
        with open(r.choice(files), "ab") as f:
            f.write(b"more")
    elif len(every) > 1:
        decorate(r, r.choice(every[1:]))


def describe(root):
    """Everything about a tree. Times come first, since reading changes them.
    A whiteout has no time of its own, and following a link changes its access time."""
    out, first = {}, {}
    stats, todo = [], [root]
    while todo:
        d = todo.pop()
        for n in os.listdir(d):
            p = os.path.join(d, n)
            stats.append((p, os.lstat(p)))
            if stat.S_ISDIR(stats[-1][1].st_mode):
                todo.append(p)
    stats.sort(key=lambda s: os.fsencode(s[0]))
    for p, s in stats:
        rel = os.path.relpath(p, root)
        x = sorted((k, os.getxattr(p, k, follow_symlinks=False)) for k in os.listxattr(p, follow_symlinks=False))
        body = None
        if stat.S_ISREG(s.st_mode):
            with open(p, "rb") as f:
                body = hashlib.sha256(f.read()).digest()
        elif stat.S_ISLNK(s.st_mode):
            body = os.readlink(p)
        out[rel] = (s.st_mode, s.st_uid, s.st_gid, s.st_rdev, 0 if stat.S_ISDIR(s.st_mode) else (s.st_size, s.st_nlink),
                    0 if s.st_mode == stat.S_IFCHR else (s.st_mtime_ns, 0 if stat.S_ISLNK(s.st_mode) else s.st_atime_ns), x, body, first.setdefault(s.st_ino, rel))
    x = sorted((k, os.getxattr(root, k)) for k in os.listxattr(root))
    out["."] = x
    return out


def fail(what, r, detail=""):
    print(f"DIFFERENT: {what} (seed {r})\n{detail}")
    print(f"files are in {WORK}")
    sys.exit(1)


def fresh(*names):
    for n in names:
        shutil.rmtree(f"{WORK}/{n}", ignore_errors=True)
        os.makedirs(f"{WORK}/{n}")


def compare_apply(blob, lowers, seed, what):
    fresh("got", "want")
    start = time.time_ns() - 10**9
    rc, _, err = run(FAST, "apply", f"{WORK}/got", *lowers, data=blob)
    rrc, _, rerr = run(REF, "apply", f"{WORK}/want", *lowers, data=blob)
    if rc:
        if os.listdir(f"{WORK}/got") or os.listxattr(f"{WORK}/got"):
            fail(f"{what}: refused but left files", seed, err)
        count[f"{what}: left to containerd"] += 1
        return err
    if rrc:
        fail(f"{what}: containerd refuses this", seed, rerr)
    a, b = describe(f"{WORK}/got"), describe(f"{WORK}/want")
    for p in set(a) & set(b) - {"."}:
        # Directories the tar did not list get the current time.
        if stat.S_ISDIR(a[p][0]) and a[p][5] and b[p][5] and min(a[p][5] + b[p][5]) > start and max(a[p][5] + b[p][5]) < time.time_ns():
            for d in (a, b):
                d[p] = d[p][:5] + (0,) + d[p][6:]
    if a != b:
        lines = [f"{k!r}\n  layerfast  {a.get(k)}\n  containerd {b.get(k)}" for k in sorted(set(a) | set(b)) if a.get(k) != b.get(k)]
        fail(what, seed, "\n".join(lines[:5]))
    count[f"{what}: same"] += 1


def layers(seed):
    r = random.Random(seed)
    shutil.rmtree(f"{WORK}/l", ignore_errors=True)
    depth = r.randint(1, 4)
    lowers = []
    for i in range(depth):
        upper, work, at = (f"{WORK}/l/{i}{k}" for k in ("u", "w", "m"))
        for d in (upper, work, at):
            os.makedirs(d)
        if lowers:
            subprocess.run(["mount", "-t", "overlay", "overlay", "-o",
                            f"index=off,lowerdir={':'.join(lowers)},upperdir={upper},workdir={work}", at], check=True)
        root = at if lowers else upper
        try:
            for _ in range(r.randint(0, 40)):
                try:
                    change(r, root)
                except OSError:  # the kernel guards files in sticky directories
                    pass
        finally:
            if lowers:
                subprocess.run(["umount", at], check=True)
        rc, want, err = run(REF, "diff", upper, *lowers)
        frc, got, ferr = run(FAST, "diff", upper, *lowers)
        if frc:
            count["tar: left to containerd"] += 1
            print("  refused:", ferr)
        elif rc:
            fail("tar: BuildKit refuses this", seed, err)
        elif got != want:
            open(f"{WORK}/got.tar", "wb").write(got)
            open(f"{WORK}/want.tar", "wb").write(want)
            fail(f"tar of layer {i}", seed, str(lowers))
        else:
            count["tar: same"] += 1
            if "sha256:" + hashlib.sha256(want).hexdigest() != ferr:
                fail("digest", seed)
            _, packed, _ = run(FAST, "diff", upper, *lowers, "--gzip")
            if gzip.decompress(packed) != want:
                fail("gzip", seed)
            for blob in (want, packed, gzip.compress(want, 1)):
                compare_apply(blob, lowers, seed, "unpack")
        # Unpacked copies have whole-second times, which changes later comparisons.
        if not rc and r.random() < 0.7:
            again = f"{WORK}/l/{i}t"
            os.makedirs(again)
            run(REF, "apply", again, *lowers, data=want)
            upper = again
        lowers.insert(0, upper)


def odd_tar(seed):
    """Tars that other tools might write, including broken and hostile ones."""
    r = random.Random(seed)
    buf = io.BytesIO()
    form = r.choice([tarfile.USTAR_FORMAT, tarfile.GNU_FORMAT, tarfile.PAX_FORMAT])
    t = tarfile.open(fileobj=buf, mode="w", format=form)
    odd = r.random() < 0.5
    made = []
    pick = ["a", "b", "c", "a/b", "a/c", "b/a", "a/b/c", "d/e/f", "d", "lib/x", "lib"]
    if odd:
        pick += ["../out", "/abs", "./dot", "a//b", "a/../b", ".wh.a", "a/.wh.b", ".wh..wh..opq", "a/.wh..wh..opq", ".wh..", "é/x"] + (["k" * 130] if form != tarfile.USTAR_FORMAT else [])
    for _ in range(r.randint(1, 14)):
        name = r.choice(pick)
        if not odd and name in made:
            continue
        made.append(name)
        i = tarfile.TarInfo(name)
        i.mode, i.uid, i.gid = r.choice([0o644, 0o755, 0o4711, 0]), r.choice([0, 1000]), r.choice([0, 7])
        i.mtime = r.choice([0, 5, 1_700_000_000] + ([1.5, 1_700_000_000.123456] if form == tarfile.PAX_FORMAT else []))
        i.type = r.choices([tarfile.REGTYPE, tarfile.DIRTYPE, tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.FIFOTYPE, tarfile.CHRTYPE],
                           [8, 5, 2 if odd else 0, 2, 0.5, 0.5])[0]
        if ".wh." in name:
            i.type = tarfile.REGTYPE
        if i.type in (tarfile.SYMTYPE, tarfile.LNKTYPE):
            i.linkname = r.choice(made + (["../../../etc", "/a", "."] if odd else []))
        if form == tarfile.PAX_FORMAT and r.random() < 0.3:
            i.pax_headers = r.choice([{"SCHILY.xattr.user.k": "v"}, {"SCHILY.xattr.trusted.k": "v"}, {"comment": "x"}, {"atime": "1800000000.5"}])
        data = content(r) if i.type == tarfile.REGTYPE else b""
        i.size = len(data)
        t.addfile(i, io.BytesIO(data))
    t.close()
    blob = bytearray(buf.getvalue())
    damage = r.random()
    if damage < 0.1:
        for _ in range(3):
            blob[r.randrange(min(len(blob), 4096))] = r.randrange(256)
    elif damage < 0.15:
        del blob[r.randrange(len(blob)):]
    blob = bytes(blob)
    if r.random() < 0.3:
        blob = gzip.compress(blob, 1)
    fresh("low")
    lowers = []
    if r.random() < 0.5:
        os.makedirs(f"{WORK}/low/d/e")
        os.chmod(f"{WORK}/low/d", 0o711)
        os.chown(f"{WORK}/low/d", 12, 13)
        os.setxattr(f"{WORK}/low/d", "user.kept", b"1")
        lowers = [f"{WORK}/low"]
    why = compare_apply(blob, lowers, seed, "odd tar")
    if why:
        reasons[why.split("Custom { kind: Unsupported, error: ")[-1]] += 1


reasons = collections.Counter()
os.umask(0o022)
os.makedirs(f"{WORK}/tmp", exist_ok=True)
# BuildKit mounts an empty directory from here. It keeps hard links in replaced
# directories only if that is on the filesystem the layers are on.
os.environ["TMPDIR"] = f"{WORK}/tmp"
for i in range(ROUNDS):
    layers(SEED * 1_000_000 + i)
    for k in range(5):
        odd_tar(SEED * 1_000_000 + i * 5 + k)
for name in sorted(os.listdir(BLOBS)) if BLOBS else []:
    with open(f"{BLOBS}/{name}", "rb") as f:
        blob = f.read()
    if blob[:2] == b"\x1f\x8b" and hashlib.sha256(blob).hexdigest() == name:
        why = compare_apply(blob, [], name, "real layer")
        if why:
            print(name, why)
for k, n in sorted(count.items()):
    print(f"{n:6} {k}")
print("reasons for leaving odd tars to containerd:")
for k, n in reasons.most_common(25):
    print(f"{n:6} {k}")
