# Fast zstd layers in BuildKit next to layerfast

Patch for [moby/buildkit](https://github.com/moby/buildkit) that lets zstd, estargz and gzip with a `compression-level` keep BuildKit's fast overlay differ when `BUILDKIT_DEBUG_FORCE_OVERLAY_DIFF=false`. [layerfast](../layerfast) needs that variable to receive gzip layers. Without the patch, the other formats get slower with it, because BuildKit then compares the whole base image for each new layer.

Status: working patch, not posted, December 30, 2026. Only useful if you build your own BuildKit and run layerfast. With [buildkit-gzip](../buildkit-gzip) you do not need the variable, so you do not need this patch.

Applies to commit `7cbc3e4490e7c2af6ec2d98ed549790687fa11fa` and to v0.32.0, the version in Docker 29.7.1:

```sh
git apply --index ../overlay-differ.patch
```

## Speed

Export and unpack of a one-line `RUN` on python:3.12, variable set to `false`, in `buildkitd` with its containerd worker and layerfast. Median of 6 interleaved builds in seconds, with the range:

| Export | Before | Patch |
|---|---:|---:|
| zstd | 1.59 (1.49 to 11.8) | 0.08 (0.06 to 0.15) |
| estargz | 1.57 (1.37 to 14.1) | 0.08 (0.06 to 0.09) |
| gzip, `compression-level=6` | 1.55 (1.35 to 32.9) | 0.06 (0.06 to 0.10) |
| gzip, through layerfast | 0.11 (0.06 to 0.19) | 0.07 (0.07 to 0.09) |

The gzip difference is noise. With the variable left out, zstd takes 0.08 s without the patch. v0.32.0 with the patch took 0.05 s for zstd (5 builds, not compared with an unpatched v0.32.0). The machine was busy with other work, which probably explains the longest times.

## Checks

- A layer with added, changed, deleted, replaced and linked files had the same diff ID and the same blob digest before and after, in all four formats. The patched v0.32.0 gave the same digests.
- Plain gzip layers still went to layerfast in every build.
- `./cache` tests pass as root at both versions, with the variable unset and set to `false`. They do not check which differ ran, and the patch adds no test for it.

Not tested: the patch inside dockerd, other snapshotters, and BuildKit's integration tests.

The variable is a debug switch, and the patch narrows what `false` means: with these formats it no longer turns the overlay differ off. The maintainers may prefer a separate setting.
