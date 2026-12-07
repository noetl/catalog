# Releasing

semantic-release owns the version. Do not hand-edit `Cargo.toml`'s version and do not push a release tag by hand.

The first release is **[v1.0.0](https://github.com/noetl/catalog/releases/tag/v1.0.0)**, tagged at `e070257` on 2026-12-05 after [PR #28](https://github.com/noetl/catalog/pull/28) landed. Earlier attempts failed with `GH006` because the bot tried to push a CHANGELOG commit to protected `main` (required check `rust` never runs on a `[skip ci]` commit).

The current release is **[v1.0.1](https://github.com/noetl/catalog/releases/tag/v1.0.1)**, tagged at `756f3c6` on 2026-12-05 after [PR #32](https://github.com/noetl/catalog/pull/32) landed. It changes only the release workflow (see [Images](#images)); the crates are the same as v1.0.0.

## What a merge to `main` does

[`.github/workflows/semantic-release.yml`](https://github.com/noetl/catalog/blob/v1.0.1/.github/workflows/semantic-release.yml) runs on every push to `main`.

* `feat:` and `feat!:` / `fix:` can cut a release. **`chore:` and `docs:` release nothing**, silently. A change that must reach a cluster needs `fix:` or `feat:`.
* There is **no `@semantic-release/git` plugin**, deliberately. The bot tags and creates a GitHub Release and **never writes to `main`**.
* `Cargo.toml` / `workspace.package.version` is a **floor that lags by design**. At v1.0.1 it is still `0.1.0`. [`ci/stamp-version.sh`](https://github.com/noetl/catalog/blob/v1.0.1/ci/stamp-version.sh) re-stamps the version at image-build time from the tag, which is the authority.
* A run that chose no release is green. The workflow prints `NO release was produced…` so a `chore:`-only merge is not mistaken for a release.

## Images

A tag created with `GITHUB_TOKEN` does **not** trigger `on: push: tags` workflows (GitHub blocks that recursion). After a new version is published, the semantic-release job therefore **dispatches** [`release.yml`](https://github.com/noetl/catalog/blob/v1.0.1/.github/workflows/release.yml) (`release-catalog`) with `version` from semantic-release, never from `Cargo.toml`. It dispatches with `--ref v<version>`, so the image is built from the tagged commit, not from whatever `main` has moved to since. (That is the v1.0.1 / [PR #32](https://github.com/noetl/catalog/pull/32) behavior; the v1.0.0 workflow dispatched with `--ref main`.)

`release-catalog` builds natively on `ubuntu-latest` (amd64) and `ubuntu-24.04-arm` (arm64) — no QEMU — pushes `ghcr.io/noetl/catalog:<version>-amd64` and `…-arm64`, then publishes a multi-arch manifest list tagged `<version>` and `latest`. The job asserts the manifest contains at least two architectures.

PR CI builds the image with `push: false`, starts `catalog-server`, and probes `/api/catalog/health` plus a token-guarded write and reverse-index read. That job is amd64-only; the release builds both arches.

## What not to do

* Do not add `@semantic-release/git` back in order to commit a CHANGELOG or a Cargo.toml bump to `main`. That is the GH006 failure mode.
* Do not assert that the git tag must equal the version committed on `main`. The committed value is expected to lag.
* Branch deletions, deploys, and further releases still need an explicit owner OK in this bot's chat. Wiki edits do not.
