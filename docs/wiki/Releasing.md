# Releasing

semantic-release owns the version. Do not hand-edit `Cargo.toml`'s version and do not push a release tag by hand.

The first release is **[v1.0.0](https://github.com/noetl/catalog/releases/tag/v1.0.0)**, tagged at `e070257` on 2026-12-05 after [PR #28](https://github.com/noetl/catalog/pull/28) landed. Earlier attempts failed with `GH006` because the bot tried to push a CHANGELOG commit to protected `main` (required check `rust` never runs on a `[skip ci]` commit).

The current release is **[v1.0.1](https://github.com/noetl/catalog/releases/tag/v1.0.1)**, tagged at `756f3c6` on 2026-12-05 after [PR #32](https://github.com/noetl/catalog/pull/32) landed. It changes only the release workflow (see [Images](#images)); the crates are the same as v1.0.0.

## What a merge to `main` does

[`.github/workflows/semantic-release.yml`](https://github.com/noetl/catalog/blob/main/.github/workflows/semantic-release.yml) runs on every push to `main`.

* `feat:` and `feat!:` / `fix:` can cut a release. **`chore:` and `docs:` release nothing**, silently. A change that must reach a cluster needs `fix:` or `feat:`, and then an image built on the policy hosts (see [Images](#images)).
* There is **no `@semantic-release/git` plugin**, deliberately. The bot tags and creates a GitHub Release and **never writes to `main`**.
* `Cargo.toml` / `workspace.package.version` is a **floor that lags by design**. At v1.0.1 it is still `0.1.0`. [`ci/stamp-version.sh`](https://github.com/noetl/catalog/blob/v1.0.1/ci/stamp-version.sh) re-stamps the version at image-build time from the tag, which is the authority.
* A run that chose no release is green. The workflow prints `NO release was produced…` so a `chore:`-only merge is not mistaken for a release.

## Images

**No image is built on GitHub.** Per [ADR-4](https://github.com/noetl/catalog/blob/main/design/unified-catalog.md#adr-4-release-images-are-built-on-policy-hosts-merges-are-batched-per-phase) and the 2026-11-27 build-placement policy (noetl/ai-meta `agents/rules/build-placement.md`), release images are built natively on the policy hosts with [`scripts/local-build.sh`](https://github.com/noetl/catalog/blob/main/scripts/local-build.sh):

* `linux/amd64` on the AMD box (MS-A2, `ssh kadyapam@10.50.0.89`);
* `linux/arm64` on the Mac Studio, or on Spark (spark-734e, `ssh kadyapam@10.50.0.181`).

No QEMU and no cross-building: `build` refuses an `--arch` that is not the host's own. On the Mac Studio (macOS) the script runs the image build through the host's capped build queue, `cargo-queue run <engine> build …` (`~/.cargo-queue/README.md`), automatically; it may print `[cargo-queue] … queued` and wait, so do not kill and retry it. Set `CARGO_QUEUE=/path/to/cargo-queue` to override the lookup; if it cannot be found, a real build stops. Known limitation (follow-up): the queue gates the build as a whole, but the `cargo build` inside the podman VM is not capped at `-j 2`. The AMD box and Spark build directly.

`~/.cargo-queue/README.md` also says release images are built off the Mac on Google Cloud Build. That guidance predates ADR-4 and the owner's 2026-12 instruction for this repo, which is the rule here: no Google Cloud build of catalog images without the owner's OK, and no heavy builds on GitHub.

There is no `release.yml` and no GitHub-runner image build of any kind, automatic or dispatchable. (Up to v1.0.1, semantic-release dispatched a `release.yml` that built both arches on GitHub runners; that workflow has been removed.)

semantic-release still tags `v<version>` and creates the GitHub Release, and it still never writes to `main`. It no longer builds or dispatches anything. When a release is published, it prints a `::notice::` and a run-summary block that says no image was built and gives the commands below. **A release therefore has NO image until someone runs the local build.** A green semantic-release run does not mean `ghcr.io/noetl/catalog:<version>` exists.

### Runbook

`scripts/local-build.sh plan --version X.Y.Z` prints this runbook for a given version. Add `--dry-run` to any `build` or `manifest` command to print every command it would run (`DRY-RUN: …`) without building, running or pushing anything.

```sh
# 0. On every host, in your own clone or worktree (on the AMD box, never someone else's checkout):
git fetch --tags origin

# 1. amd64, on the AMD box (MS-A2)
./scripts/local-build.sh build --version X.Y.Z --arch amd64 --push

# 2. arm64, on the Mac Studio or Spark
./scripts/local-build.sh build --version X.Y.Z --arch arm64 --push

# 3. multi-arch manifest, on any host, after 1 and 2 have pushed
./scripts/local-build.sh manifest --version X.Y.Z            # also moves `latest`
./scripts/local-build.sh manifest --version X.Y.Z --no-latest
```

`--version` is the version **without** the leading `v`, exactly as semantic-release reported it. `build` does this, in order:

1. exports a **clean copy** of the tag (`--ref`, default `v<version>`) with `git archive` into a temporary directory, so the working tree is never built from or dirtied;
2. runs `ci/stamp-version.sh <version>` in that copy, because the tag is the version authority and `Cargo.toml` is a lagging floor;
3. runs `<engine> build --platform linux/<arch>` (through `cargo-queue run` on macOS) and tags `ghcr.io/noetl/catalog:<version>-<arch>`;
4. checks the binary in the image: more than 1,000,000 bytes and carrying the `api/catalog` route strings, so an image built only from the Dockerfile's dummy dependency layer fails here;
5. starts the container and runs [`ci/smoke.sh`](https://github.com/noetl/catalog/blob/main/ci/smoke.sh) from the exported tag against it, the same probe PR CI runs (health, a token-guarded write, the reverse-index read, a refused unauthenticated write); a tag older than `ci/smoke.sh` falls back to the checkout's copy with a warning;
6. pushes only if `--push` was given and steps 1–5 passed.

`manifest` creates the manifest list `<version>` (and `latest` unless `--no-latest`) from `<version>-amd64` and `<version>-arm64` (`podman manifest` or `docker buildx imagetools`), pushes it, inspects what the registry serves, and **fails unless both amd64 and arm64 are listed**. A one-arch list publishes fine and then fails only on the cluster whose arch is missing (noetl/server#303). arm64 is not optional: the local kind cluster is arm64. Each per-arch tag must be a plain single-platform image, not an image index carrying attestations (buildx provenance/SBOM), or the list nests an index instead of the image.

The engine is `--engine`, else `$CONTAINER_ENGINE`, else `podman`, else `docker`.

### GHCR login

The script never takes a token as an argument and never prints one. Before `build --push` or `manifest`, log in yourself with `podman login ghcr.io` or `docker login ghcr.io`. Alternatively, export `GHCR_USER` and `GHCR_TOKEN` (a token with `write:packages`); the script then logs in with `--password-stdin`. If podman reports no login and neither variable is set, the script stops before building. With docker and a credential helper the script cannot tell, so it warns and lets the push decide.

## PR CI

[`.github/workflows/ci.yml`](https://github.com/noetl/catalog/blob/main/.github/workflows/ci.yml) runs two lightweight jobs and builds no container image:

* `rust` is the **required** check: fmt, source hygiene, the catalog-model/EHDB edge, tests, `clippy -D warnings`.
* `smoke` is not required. It builds the native `catalog-server` (`cargo build -p catalog-api --bin catalog-server`), starts it against a temporary store, and runs `ci/smoke.sh`. No Docker.

So a broken Dockerfile surfaces at the local build, not in PR CI. To check a Dockerfile change before merging it, run `./scripts/local-build.sh build --version <next> --ref <branch>` (without `--push`) on a policy host.

## What not to do

* Do not add `@semantic-release/git` back in order to commit a CHANGELOG or a Cargo.toml bump to `main`. That is the GH006 failure mode.
* Do not assert that the git tag must equal the version committed on `main`. The committed value is expected to lag.
* Branch deletions, deploys, and further releases still need an explicit owner OK in this bot's chat. Wiki edits do not.
* A release-triggering merge (`feat:` / `fix:`) still needs an explicit owner OK, even though it no longer builds anything on GitHub. So does pushing images to GHCR.
* Do not add an image build back to GitHub Actions (no `docker/build-push-action`, no arm64 runner or matrix build jobs, no dispatch from semantic-release). Heavy builds belong on the policy hosts; changing that is an owner decision.
* Do not build an architecture on a host of the other architecture (no QEMU, no cross-building).
