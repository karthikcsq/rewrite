I have a working branch for this, with the shared limit you described. @wschoi89, you offered a PR in July. Are you working on one? I don't want to duplicate it.

All gzip writers take 1 MiB block slots from one process-wide limiter (GOMAXPROCS, at most 64), so memory no longer grows with cores × layers. A layer that can't get a slot compresses in its own goroutine, so one stalled layer can't block the others.

Compressing 40 layers of about 525 MB at once on 32 threads:

| | time | peak RSS |
|---|---|---|
| current | 26.4s | 45 MB |
| parallel, limit per layer | 14.5s | 6,849 MB |
| parallel, shared limit | 14.1s | 291 MB |

"exporting layers" for one 533 MB layer goes from 9.5s to 1.3s on 16 threads, and from 10.3s to 2.1s on 4. Layers are 0.8% larger.

[The patch](https://github.com/karthikcsq/rewrite/tree/0ac7e74ecee1a322343ae8ba91ffecab9fe597b7/buildkit-gzip) is about 270 lines on top of the already vendored `klauspost/compress/flate`, behind a new compatibility version. Goldens for 10, 20 and 30 are unchanged.

Two questions before I open a PR:

- Is it OK to have this in BuildKit, or would you rather have the limiter in `klauspost/pgzip`?
- Output can change when `klauspost/compress` is updated. Are the compatibility goldens enough to catch that, or should the encoder be frozen like `go126flate`?

Created with: Claude Code, which wrote the code, the tests and the first draft of this comment. I have reviewed them.
