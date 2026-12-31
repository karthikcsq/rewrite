# Parallel gzip for BuildKit

Patch for [moby/buildkit](https://github.com/moby/buildkit) that compresses image layers on all cores. It brings most of what [layerfast](../layerfast) does for `docker build` into Docker's own builder, with no extra service.

Status: working patch, December 30, 2026. [Proposed on issue 6841](https://github.com/moby/buildkit/issues/6841#issuecomment-8266967074) on December 31. Next: wait for the maintainers' answer before opening a PR.

Applies to commit `7cbc3e4490e7c2af6ec2d98ed549790687fa11fa`:

```sh
git clone https://github.com/moby/buildkit && cd buildkit
git checkout 7cbc3e4490e7c2af6ec2d98ed549790687fa11fa
git apply --index ../parallel-gzip.patch
go test -race ./util/compression
```

## Speed

"Exporting layers" in `buildkitd`, same machine and disk, median of 5 builds in seconds (3 for eight layers). Threads are of a Ryzen AI Max+ 395.

| New layers | Threads | Before | Patch |
|---|---:|---:|---:|
| Python packages, 533 MB | 16 | 9.5 | 1.3 |
| `node_modules`, 518 MB | 16 | 10.1 | 1.4 |
| Eight large layers | 16 | 14.4 | 7.2 |
| Python packages | 4 | 10.3 | 2.1 |
| `node_modules` | 4 | 10.0 | 2.2 |
| Eight large layers | 4 | 24.9 | 16.7 |

This does not include unpacking, which the patch does not change. Layers get 0.8% larger.

Compressing 40 layers at once, without the rest of BuildKit:

| 32 threads | Time | Peak memory |
|---|---:|---:|
| Before | 26.4 s | 45 MB |
| Parallel, one limit per layer | 14.5 s | 6,849 MB |
| Patch, one limit for all layers | 14.1 s | 291 MB |

## Design

`util/compression/parallelgzip.go` cuts the tar into 1 MiB blocks, compresses each with `klauspost/compress/flate` primed with the 32 KiB before it, and writes them in order as one gzip stream. All layers take slots from one process-wide limiter, at most one per CPU and 64 in total. A layer that has nothing in flight and gets no slot compresses in its own goroutine, so layers cannot block each other.

The bytes depend only on the input and the level. They differ from today's, so the patch adds `compatibility-version` 40, and 10 to 30 keep the old writer.

## Checks

- The stored digests for versions 10, 20 and 30 did not change. Uncompressed layers are the same in 30 and 40.
- `TestCompatibilityIntegration` passes on all workers in the test image, as do 260 export, cache and compression integration tests on the oci and containerd workers (15 skipped). The rest of the integration suite was not run.
- `./cache` tests pass as root, unit tests pass with the race detector, and lint reports nothing.
- An image exported with the patch loads and runs in unmodified Docker 29.7.1.

Not tested: ARM, Windows, and the patch inside dockerd.

## Open questions for the maintainers

- A new release of `klauspost/compress` can change the output. The stored digests for version 40 would catch it. BuildKit already takes that risk for zstd.
- Layers in the build cache are not compressed again, so asking for version 30 after building with 40 gives the new digests unless the cache is skipped.
- Whether the version should be called 40, and whether the limiter belongs in `klauspost/pgzip` instead.
- wschoi89 offered in the issue to write a PR. The comment asks about it.
