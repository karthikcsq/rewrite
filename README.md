# rewrite

Slow libraries, rewritten to be fast. Each folder is one project with its own README, tests and benchmark.

| Project | Replaces | Speedup |
|---|---|---|
| [pypdfast](pypdfast/README.md) | [pypdf](https://github.com/py-pdf/pypdf)'s stream decoders | 5x to 72x on extracting images from PDFs, none on text |
| [pygfast](pygfast/README.md) | [Pygments](https://github.com/pygments/pygments)'s lexing loop, regexes and HTML output | median 8.5x over 457 languages, 0.8x to 26x; no gain on a Sphinx build |
| [layerfast](layerfast/README.md) | Layer export and unpacking in Docker and containerd | 8x to 12x on the export step of `docker build` (2x to 3x over its zstd setting), 2x to 3x on `docker pull` (7x to 10x on a busy machine); no gain on `RUN` steps |
| [buildkit-gzip](buildkit-gzip/README.md) | Layer compression in Docker's builder, as a patch to BuildKit | 7x on exporting one large layer with 16 threads, 5x with 4; [proposed upstream](https://github.com/moby/buildkit/issues/6841#issuecomment-8266967074) |
| [buildkit-zstd](buildkit-zstd/README.md) | BuildKit's slow path for zstd layers when layerfast is installed, as a patch | 21x on exporting a one-line zstd layer on python:3.12 in that setup; nothing without layerfast |

## Rules for a rewrite

- Check first that nobody has published one.
- Keep the original API, so existing code changes by a line or two.
- Match the original's output and errors, and test both on the same random and damaged input.
- Benchmark whole operations as well as the inner loop, and list what did not get faster.
- Use Rust, so one source builds for x86-64 and ARM on Linux, macOS and Windows. Use assembly only where a benchmark shows it is worth a second copy.

## License

[MIT](LICENSE), except for these, which are under Apache 2.0 like the projects they come from:

- `buildkit-gzip/` and `buildkit-zstd/`, patches to [BuildKit](https://github.com/moby/buildkit)
- `layerfast/proto/`, files from [containerd](https://github.com/containerd/containerd)
