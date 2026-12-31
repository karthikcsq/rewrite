# layerfast

Rust service that packs and unpacks image layers for [containerd](https://github.com/containerd/containerd) and Docker. It takes over the "exporting layers" and "unpacking" steps of `docker build`, and the extraction in `docker pull`. Docker and containerd stay as they are.

Status: working prototype, December 2026. Linux only. Tested in throwaway Docker daemons, and installed on one Ubuntu machine since December 26, 2026. Start with `src/service.rs`, and `src/front.rs` for what happens when it fails.

## Speed

Docker 29.7.1 with containerd image store, overlayfs on ext4, Ryzen AI Max+ 395 (16 cores). Medians in seconds. Each build adds one large layer: Python packages (772 MB, 31,000 entries) or a Next.js `node_modules` (598 MB, 72,000 entries). "zstd setting" is Docker without layerfast, with `--output type=image,name=...,compression=zstd`.

| Export and unpack | Docker | zstd setting | layerfast |
|---|---:|---:|---:|
| Python layer | 16.6 | 4.6 | 1.4 |
| `node_modules` layer | 15.2 | 4.9 | 2.0 |
| Python layer, 4 cores | 15.7 | 3.5 | 2.6 |
| `node_modules` layer, 4 cores | 14.2 | 4.4 | 2.9 |

**If you want most of this without installing anything, use the zstd setting.** Its layers are also 4% smaller than gzip. layerfast keeps gzip and adds 0.1% to the size.

**Do not combine the zstd setting with `--builds`.** A one-line zstd layer on python:3.12 then takes 1.2 s to export instead of 0.07 s. See [zstd and other settings](#zstd-and-other-compression-settings).

Whole pulls from a registry on the same machine, five runs each. Times varied by up to 4x between runs, because the disk was still writing the image before:

| `docker pull` | Docker | layerfast |
|---|---:|---:|
| python:3.12 | 3.5 | 1.1 |
| node:22 | 5.1 | 2.3 |
| Python packages image | 7.7 | 3.3 |
| `node_modules` image | 10.8 | 5.9 |

With 4 cores pulls were 1.6x to 2.1x faster. A 6 GB PyTorch layer unpacks in 3.5 s.

`docker commit` of a container with a one-line change went from 1.40 s to 0.06 s on python:3.12, and from 7.6 s to 0.05 s on a base with 200,000 more files. containerd compares the whole image with the container, while layerfast reads only what changed. With 40,000 changed files it was 7.8x faster, and 3.2x with 2 cores. On alpine there was no difference. Medians of five runs.

What does not get faster: the `RUN` steps themselves, layers of a few files, downloads slower than about 100 MB/s, and starting containers. Exports with `compression=zstd`, `compression=estargz` or a `compression-level` never reach layerfast, and `--builds` makes them slower. zstd layers unpack on one thread. Docker installs that still use the older `overlay2` store do not compress layers on export, so they have no such delay.

It used up to 1 GB of memory while unpacking the PyTorch layer. Idle after work it held 10 to 50 MB in tests with 4 and 32 threads.

### On a busy machine

Run on December 31, 2026 with all changes up to #10, while other work kept the load near 55 on 32 threads. Both sides ran in throwaway Docker daemons, taking turns. Medians of five runs in seconds. Builds count export and unpack only, and pulls come from a registry on the same machine.

| | Docker | layerfast | Speedup |
|---|---:|---:|---:|
| Build, `node_modules` layer | 27.9 | 2.1 | 13.3x |
| Build, Python layer | 25.6 | 2.4 | 10.7x |
| Build, model weights | 32.7 | 3.8 | 8.6x |
| Build, one line | 0.4 | 0.4 | none |
| Pull, golang:1.25 | 22.7 | 2.2 | 10.5x |
| Pull, node:22 | 27.9 | 2.8 | 10x |
| Pull, Python packages image | 16.8 | 2.1 | 8.1x |
| Pull, `node_modules` image | 11.0 | 1.6 | 7x |
| `docker commit`, one line on golang:1.25 | 2.5 | 1.3 | 1.9x |

Pull times varied widely: node:22 took Docker between 6 and 37 s. The idle-machine numbers above are the better guide for a quiet server. Layer IDs of the three large builds and files of the four pulled images were the same on both sides. The version from before #1 to #10 scored about the same, since those changes were mostly about memory, CPU use and cancelled builds.

`bench/builds.py` repeats the build comparison with a slightly smaller Python layer.

## Install

It needs systemd and containerd 2.x, and for Docker the containerd image store. The `docker` job of the [layerfast workflow](../.github/workflows/layerfast.yml) builds a package for x86-64 and ARM, or build it here:

```sh
cargo build --release
sudo install/install.sh --restart            # pulls, docker commit, ctr and Kubernetes
sudo install/install.sh --restart --builds   # the same and docker build
```

**Leave `--builds` out if you set `compression=zstd`, `compression=estargz` or `compression-level`.** It installs `docker.conf`, which makes those exports slower.

`--restart` restarts containerd and Docker, and **running containers stop unless live restore is on**. To keep them, set `"live-restore": true` in `/etc/docker/daemon.json` and run `systemctl reload docker` first. To turn it off again, set it to `false` and reload. Removing the line does not turn it off until Docker restarts. On the first install 23 containers kept running this way.

The script adds `/etc/containerd/conf.d/layerfast.toml`, checks that containerd accepts it, and takes it back if not. If you already set the diff or transfer service yourself, it stops and asks you to merge `install/containerd.toml` by hand. Run it again with a new binary to update. That restarts only layerfast. `install.sh --uninstall --restart` removes everything.

`journalctl -u layerfast` shows a line per layer.

`docker.conf` sets `BUILDKIT_DEBUG_FORCE_OVERLAY_DIFF=false`. BuildKit normally writes layers itself, and this debug variable makes it ask containerd. A later release could drop it. Pulls and `docker commit` do not need it.

### When something breaks

Containerd talks to a small front process, and a second process does the layers. If that worker crashes, is killed or runs out of memory, the front empties the half-written directory and tells containerd to do the layer itself. The build or pull then takes longer, but works.

systemd holds the socket, so requests wait while the front restarts. On a planned restart it finishes its requests first and leaves new ones to containerd. When a build or pull is cancelled, layerfast stops at once and removes its unfinished upload.

`tests/docker.py` kills the worker during loads, builds and commits, restarts the service during loads, and limits its memory to 40 MB. Nothing failed, and files and layer IDs stayed the same.

A build or pull still fails if the front process itself is killed while it works on a layer. If the socket unit is stopped by hand, pulls fail and builds wait until it is back. A worker that hangs without ending is not noticed.

### ctr and Kubernetes

These use containerd's transfer service, which ignores the setting that Docker's pulls follow. The installer sends it to layerfast too. The transfer service has no second choice when a differ declines, so it must not name layerfast directly: containerd asks its own diff service, which has one. Kubernetes was not run.

`ctr images pull` from a registry on the same machine, containerd 2.2.6, load 31 to 42 on 32 threads. Medians of six runs in seconds:

| `ctr images pull` | containerd | layerfast |
|---|---:|---:|
| python:3.12 | 6.5 | 2.1 |
| node:22 | 7.5 | 1.7 |
| wordpress | 7.4 | 1.6 |

In the same runs, `docker pull` and `docker commit` were as fast as before the front process was added.

With `max_concurrent_unpacks` above 1 in containerd, layerfast unpacks several layers at once. It is not set by default, because containerd itself then gives a directory that a layer does not list the mode 0755.

### zstd and other compression settings

BuildKit never asks containerd for zstd, estargz or gzip with a `compression-level`. With `--builds` it makes those layers itself, but by comparing the whole base image with the new one, for every new layer. The variable covers all formats at once, so choose by what you export. Export and unpack, medians in seconds:

| New layer | Plain Docker | layerfast with `--builds` | layerfast without |
|---|---:|---:|---:|
| 40,000 files (159 MB), gzip | 6.9 | **1.4** | 6.2 |
| 40,000 files (159 MB), zstd | 2.0 | 6.3 | **1.5** |
| One line on python:3.12, zstd | 0.07 | 1.18 | not run |
| One line on a base with 200,000 more files, zstd | 0.07 | 6.7 | not run |

- **You export zstd, estargz or a set level:** leave out `--builds`. Pulls, unpacking and `docker commit` stay fast, and exports run at BuildKit's own speed.
- **You export plain gzip:** use `--builds`. Without it these exports lose their gain.
- **You do both:** leave out `--builds` and use zstd for the large layers, or keep it and accept the slow zstd exports. [buildkit-zstd](../buildkit-zstd) is a small BuildKit patch that removes the choice.

## Same results

The tar inside a new layer is byte for byte what BuildKit writes, so layer diff IDs are the same. The gzip around it differs, so blob digests are not. Unpacked trees match containerd's in contents, owners, modes, times, extended attributes and hard links.

Anything unusual is declined, the target directory is emptied, and containerd does the work: sparse files, `..` in paths, files replaced by directories, damaged archives, encrypted layers, unknown mount options.

`tests/same.py` runs against `tests/reference`, a small Go program that calls the BuildKit and containerd packages Docker 29.7.1 uses:

- 8,970 tars of random overlayfs layers were identical, and so were the 26,910 trees unpacked from them.
- Of 18,000 odd, hostile or damaged tars, 3,712 unpacked identically and the rest were declined with nothing left behind.
- 189 layers from public images and test builds unpacked identically. None was declined.
- The parallel gzip decoder is compared with zlib on random streams, whole and damaged. Outside the unit tests it gave the same answer on 220,000 of them, and on 1,008 gzip layers of public images.

An image built with it was pushed, pulled and run by an unmodified Docker.

```sh
cargo test --release
cd tests/reference && go build -o ../../target/reference . && cd ../..
sudo python3 tests/same.py target/release/layerfast target/reference /path/on/disk 300
```

## How it works

Docker compresses each new layer with Go's gzip on one thread, then decompresses the result to unpack it again.

- `src/changes.rs` lists what a layer changed from its overlayfs directory, and `src/pack.rs` lays out the tar first, so threads can read, hash and compress separate 1 MiB pieces.
- `src/dense.rs` finds 1 MiB pieces without repeats, such as model weights, archives and wheels, and does not let deflate search them. Such layers take 3x to 7x less CPU time to pack and grow by up to 0.2%. A file made to fool the check can grow several times, but not past its uncompressed size.
- `src/gzip.rs` writes one normal gzip stream whose pieces do not refer to each other, and an index in an empty second member that other tools skip. With the index the layer unpacks in parallel.
- `src/inflate.rs` unpacks other people's gzip in parallel. Each thread searches for a block start, decodes with markers for the 32 KiB it cannot see, and the markers are filled in once the piece before is done. Pieces that grow past 2 MiB are finished in order, so a layer that shrinks 100 times does not fill the memory. The method is from [pugz](https://github.com/Piezoid/pugz) and [rapidgzip](https://github.com/mxmlnkn/rapidgzip).
- `src/unpack.rs` reads the tar on one thread and writes files on up to 16.

One SHA-256 per layer has to run in order, and that sets the limit. Layers of only already compressed files are slower than with Docker, because there is little to decompress: 200 MB unpack in 0.15 s on 4 cores, against 0.07 s with Docker's code.

## Related work

[SOCI](https://github.com/awslabs/soci-snapshotter) and [Bounded-Memory Parallel Image Pulling](https://arxiv.org/pdf/2607.05596) speed up pulls. containerd 2.2 can unpack several layers at once. I found nothing for `docker build` export.

The files in `proto/` are from containerd (Apache 2.0). The rules for changes, headers and unpacking follow containerd, BuildKit and Go's `archive/tar`.
