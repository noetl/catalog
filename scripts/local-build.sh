#!/usr/bin/env bash
# Build, verify and publish ghcr.io/noetl/catalog release images on the POLICY HOSTS.
#
# ⚠ WHY THIS EXISTS (ADR-4, design/unified-catalog.md §8; build-placement policy of
# 2026-11-27, noetl/ai-meta `agents/rules/build-placement.md`): heavy and multi-arch
# builds do not run on GitHub runners. Each architecture is built NATIVELY on its own
# host — amd64 on the AMD box (MS-A2), arm64 on the Mac Studio or Spark — and a
# multi-arch manifest list is published from the two per-arch tags. No QEMU, no
# cross-building: `build` refuses an --arch that is not the host's own. On macOS (the
# Mac Studio) the image build runs through `cargo-queue run <engine> build ...`, the
# host's capped build queue (~/.cargo-queue/README.md; override with CARGO_QUEUE=path).
#
# semantic-release still creates the tag and the GitHub Release; NOTHING builds an image
# until someone runs this script. Run `scripts/local-build.sh plan --version X.Y.Z` for
# the exact runbook.
#
# Subcommands:
#   build    --version X.Y.Z [--arch amd64|arm64|auto] [--push] [--engine podman|docker]
#            [--registry REG] [--ref REF] [--dry-run]
#   manifest --version X.Y.Z [--registry REG] [--engine podman|docker]
#            [--latest|--no-latest] [--dry-run]
#   plan     --version X.Y.Z
#   help
#
# Registry auth: this script never takes a token argument and never prints one. Either
# log in yourself (`podman login ghcr.io` / `docker login ghcr.io`), or export GHCR_USER
# and GHCR_TOKEN and the script logs in with --password-stdin.
set -euo pipefail

PROG="scripts/local-build.sh"
DEFAULT_REGISTRY="ghcr.io/noetl/catalog"
SMOKE_TOKEN="local-smoke-token"   # not a secret: only guards a throwaway container
AMD_HOST="kadyapam@10.50.0.89"    # AMD box, MS-A2 (amd64)
SPARK_HOST="kadyapam@10.50.0.181" # spark-734e (arm64)

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

CMD=""
VERSION=""
ARCH="auto"
PUSH=0
ENGINE="${CONTAINER_ENGINE:-}"
REGISTRY="$DEFAULT_REGISTRY"
REF=""
DRY_RUN=0
LATEST=1

usage() {
  cat <<EOF
usage:
  $PROG build    --version X.Y.Z [--arch amd64|arm64|auto] [--push]
                 [--engine podman|docker] [--registry REG] [--ref REF] [--dry-run]
  $PROG manifest --version X.Y.Z [--registry REG] [--engine podman|docker]
                 [--latest|--no-latest] [--dry-run]
  $PROG plan     --version X.Y.Z
  $PROG help

  --version   release version WITHOUT the leading v (e.g. 1.2.3)
  --arch      architecture to build; must match this host (no emulation). Default: auto
  --push      push <registry>:<version>-<arch> after the image passes its checks
  --engine    container engine. Default: \$CONTAINER_ENGINE, else podman, else docker
  --registry  image repository. Default: $DEFAULT_REGISTRY
  --ref       git ref to build from a clean export. Default: v<version>
  --latest    also move the 'latest' tag in 'manifest' (default)
  --no-latest do not touch 'latest'
  --dry-run   print every command (prefixed DRY-RUN:) and run none of them

Registry auth: run '<engine> login ghcr.io' yourself, or export GHCR_USER and
GHCR_TOKEN (used via --password-stdin, never printed). Tokens are never arguments.
EOF
}

die() {
  echo "$PROG: error: $*" >&2
  exit 1
}

warn() {
  echo "$PROG: warning: $*" >&2
}

info() {
  echo "==> $*"
}

# Print a command, shell-quoted, exactly as it would run.
show() {
  local out="" a
  for a in "$@"; do
    out+=" $(printf '%q' "$a")"
  done
  printf '%s\n' "${out# }"
}

# Run a command, or only print it under --dry-run.
run() {
  if [ "$DRY_RUN" -eq 1 ]; then
    printf 'DRY-RUN: %s\n' "$(show "$@")"
  else
    printf '+ %s\n' "$(show "$@")"
    "$@"
  fi
}

# ------------------------------------------------------------------ argument parsing

parse_args() {
  [ "$#" -gt 0 ] || { usage >&2; exit 2; }
  CMD="$1"
  shift
  case "$CMD" in
    build|manifest|plan) ;;
    help|-h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown subcommand: '$CMD'" ;;
  esac

  while [ "$#" -gt 0 ]; do
    case "$1" in
      --version)
        [ "$#" -ge 2 ] || die "--version needs a value"
        VERSION="$2"; shift 2 ;;
      --version=*) VERSION="${1#*=}"; shift ;;
      --arch)
        [ "$#" -ge 2 ] || die "--arch needs a value"
        ARCH="$2"; shift 2 ;;
      --arch=*) ARCH="${1#*=}"; shift ;;
      --engine)
        [ "$#" -ge 2 ] || die "--engine needs a value"
        ENGINE="$2"; shift 2 ;;
      --engine=*) ENGINE="${1#*=}"; shift ;;
      --registry)
        [ "$#" -ge 2 ] || die "--registry needs a value"
        REGISTRY="$2"; shift 2 ;;
      --registry=*) REGISTRY="${1#*=}"; shift ;;
      --ref)
        [ "$#" -ge 2 ] || die "--ref needs a value"
        REF="$2"; shift 2 ;;
      --ref=*) REF="${1#*=}"; shift ;;
      --push) PUSH=1; shift ;;
      --latest) LATEST=1; shift ;;
      --no-latest) LATEST=0; shift ;;
      --dry-run) DRY_RUN=1; shift ;;
      -h|--help) usage; exit 0 ;;
      *) usage >&2; die "unknown argument: '$1'" ;;
    esac
  done

  validate_version
  [ -n "$REGISTRY" ] || die "--registry must not be empty"
  case "$REGISTRY" in
    *[[:space:]]*|*@*|*/) die "invalid --registry: '$REGISTRY'" ;;
  esac
  case "${REGISTRY##*/}" in
    *:*) die "--registry is a repository without a tag (got '$REGISTRY')" ;;
  esac
  [ -n "$REF" ] || REF="v$VERSION"

  if [ "$CMD" != "build" ]; then
    [ "$PUSH" -eq 0 ] || die "--push applies only to 'build' ('manifest' always pushes)"
  fi
}

validate_version() {
  [ -n "$VERSION" ] || die "--version is required (e.g. --version 1.2.3, without the v)"
  case "$VERSION" in
    v*|V*) die "pass the version WITHOUT the leading v (got '$VERSION')" ;;
  esac
  if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$ ]]; then
    die "not a release version: '$VERSION' (expected X.Y.Z or X.Y.Z-pre)"
  fi
  # semver build metadata is valid, but '+' is not allowed in an image tag.
  case "$VERSION" in
    *+*) die "'$VERSION' has build metadata ('+'), which cannot be an image tag" ;;
  esac
}

# ------------------------------------------------------------------ host detection

host_arch() {
  local m
  m="$(uname -m)"
  case "$m" in
    x86_64|amd64) echo amd64 ;;
    arm64|aarch64) echo arm64 ;;
    *) die "unsupported host architecture: '$m'" ;;
  esac
}

resolve_arch() {
  local host
  host="$(host_arch)"
  case "$ARCH" in
    auto) ARCH="$host" ;;
    amd64|arm64)
      if [ "$ARCH" != "$host" ]; then
        die "--arch $ARCH does not match this host ($host). No emulation or cross-builds: build $ARCH on its own policy host (run '$PROG plan --version $VERSION')."
      fi
      ;;
    *) die "invalid --arch: '$ARCH' (amd64, arm64 or auto)" ;;
  esac
}

resolve_engine() {
  if [ -n "$ENGINE" ]; then
    case "$ENGINE" in
      podman|docker) ;;
      *) die "invalid engine: '$ENGINE' (podman or docker)" ;;
    esac
    if ! command -v "$ENGINE" >/dev/null 2>&1; then
      if [ "$DRY_RUN" -eq 1 ]; then
        warn "'$ENGINE' is not installed on this host (dry-run continues)"
      else
        die "'$ENGINE' is not installed on this host"
      fi
    fi
    return
  fi
  if command -v podman >/dev/null 2>&1; then
    ENGINE=podman
  elif command -v docker >/dev/null 2>&1; then
    ENGINE=docker
  elif [ "$DRY_RUN" -eq 1 ]; then
    ENGINE=podman
    warn "neither podman nor docker is installed; showing podman commands (dry-run)"
  else
    die "neither podman nor docker is installed (or set CONTAINER_ENGINE)"
  fi
}

# On the Mac Studio (Darwin) the image build compiles Rust, so it must take a slot in the
# host-wide capped build queue, exactly like `cargo-queue run podman build ...` in
# ~/.cargo-queue/README.md. Other hosts (AMD box, Spark) build directly.
# Sets QUEUE to the cargo-queue path, or "" when no queue applies.
QUEUE=""
resolve_queue() {
  QUEUE=""
  [ "$(uname -s)" = "Darwin" ] || return 0
  local q="${CARGO_QUEUE:-}"
  if [ -n "$q" ]; then
    if [ -x "$q" ] || command -v "$q" >/dev/null 2>&1; then
      QUEUE="$q"
      return 0
    fi
    [ "$DRY_RUN" -eq 1 ] || die "CARGO_QUEUE='$q' is not an executable cargo-queue"
    warn "CARGO_QUEUE='$q' is not an executable cargo-queue (dry-run continues)"
    QUEUE="$q"
    return 0
  fi
  if q="$(command -v cargo-queue 2>/dev/null)"; then
    QUEUE="$q"
  elif [ -x "$HOME/.cargo-queue/bin/cargo-queue" ]; then
    QUEUE="$HOME/.cargo-queue/bin/cargo-queue"
  elif [ "$DRY_RUN" -eq 1 ]; then
    QUEUE="$HOME/.cargo-queue/bin/cargo-queue"
    warn "cargo-queue not found on this Mac; a real run would stop here (dry-run continues)"
  else
    die "on macOS the image build must run through cargo-queue (~/.cargo-queue/README.md), but it was not found. Install it, or set CARGO_QUEUE=/path/to/cargo-queue."
  fi
}

registry_host() {
  echo "${REGISTRY%%/*}"
}

# ------------------------------------------------------------------ registry auth

# Returns 0 = logged in, 1 = definitely not logged in, 2 = unknown.
login_state() {
  local host cfg
  host="$(registry_host)"
  if [ "$ENGINE" = "podman" ]; then
    command -v podman >/dev/null 2>&1 || return 2
    if podman login --get-login "$host" >/dev/null 2>&1; then
      return 0
    fi
    return 1
  fi
  # docker has no read-only "am I logged in" query; inspect its config instead.
  cfg="${DOCKER_CONFIG:-$HOME/.docker}/config.json"
  [ -f "$cfg" ] || return 1
  # Only a key inside "auths" counts as logged in (a "credHelpers" entry does not).
  # Whitespace is stripped so pretty-printed and compact configs match alike; auths
  # entries are flat objects ({"auth":"..."} or {}), so [^{}]* covers them. Only a hint.
  local flat hre
  flat="$(tr -d '[:space:]' < "$cfg")"
  hre="$(printf '%s' "$host" | sed 's/[.]/\\./g')"
  if printf '%s' "$flat" | grep -Eo '"auths":\{("[^"]*":\{[^{}]*\},?)*\}' \
      | grep -Eq "\"(https?://)?$hre(/[^\"]*)?\":\{"; then
    return 0
  fi
  if printf '%s' "$flat" | grep -q '"credsStore"' \
      || printf '%s' "$flat" | grep -Eq "\"credHelpers\":\{[^}]*\"$hre\":"; then
    return 2  # a credential helper may hold it; cannot tell without asking it
  fi
  return 1
}

ensure_login() {
  local host state=0
  host="$(registry_host)"
  login_state || state=$?
  case "$state" in
    0) info "$ENGINE is logged in to $host" ; return ;;
    2) warn "cannot tell whether $ENGINE is logged in to $host; the push will fail if it is not" ; return ;;
  esac
  if [ -n "${GHCR_TOKEN:-}" ] && [ -n "${GHCR_USER:-}" ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
      printf 'DRY-RUN: %s  # password from GHCR_TOKEN on stdin, not shown\n' \
        "$(show "$ENGINE" login "$host" --username "$GHCR_USER" --password-stdin)"
      return
    fi
    info "logging in to $host as \$GHCR_USER with --password-stdin"
    printf '%s' "$GHCR_TOKEN" | "$ENGINE" login "$host" --username "$GHCR_USER" --password-stdin \
      || die "$ENGINE login $host failed"
    return
  fi
  local msg="$ENGINE is not logged in to $host. Run '$ENGINE login $host' yourself, or export GHCR_USER and GHCR_TOKEN (a token with write:packages) and re-run."
  if [ "$DRY_RUN" -eq 1 ]; then
    warn "$msg"
  else
    die "$msg"
  fi
}

# ------------------------------------------------------------------ build

EXPORT_DIR=""
SMOKE_NAME=""

cleanup_build() {
  set +e
  if [ -n "$SMOKE_NAME" ]; then
    "$ENGINE" rm -f -v "$SMOKE_NAME" >/dev/null 2>&1
  fi
  if [ -n "$EXPORT_DIR" ] && [ -d "$EXPORT_DIR" ]; then
    rm -rf "$EXPORT_DIR"
  fi
}

cmd_build() {
  resolve_arch
  resolve_engine
  resolve_queue
  local image="$REGISTRY:$VERSION-$ARCH"
  info "build $image natively on $(uname -n) ($ARCH) with $ENGINE from $REF"
  [ -z "$QUEUE" ] || info "macOS host: the image build runs through the capped build queue ($QUEUE)"
  [ "$DRY_RUN" -eq 1 ] && info "dry-run: nothing will be built, run or pushed"

  # Fail before a long build, not after it.
  if [ "$PUSH" -eq 1 ]; then
    ensure_login
  fi

  # A CLEAN export of the ref: the working tree is never built from and never dirtied
  # (stamp-version.sh rewrites Cargo.toml). The tag is the authority, not the checkout.
  local commit=""
  if commit="$(git -C "$REPO_ROOT" rev-parse --verify --quiet "$REF^{commit}")"; then
    info "$REF = $commit"
  elif [ "$DRY_RUN" -eq 1 ]; then
    warn "git ref '$REF' does not exist here (run 'git fetch --tags'); dry-run continues"
  else
    die "git ref '$REF' does not exist here. Run 'git fetch --tags origin' (or pass --ref)."
  fi

  if [ "$DRY_RUN" -eq 1 ]; then
    EXPORT_DIR="${TMPDIR:-/tmp}/catalog-build.XXXXXX"
    printf 'DRY-RUN: mktemp -d  # -> %s, removed on exit\n' "$EXPORT_DIR"
    printf 'DRY-RUN: git -C %q archive --format=tar %q | tar -x -C %s\n' "$REPO_ROOT" "$REF" "$EXPORT_DIR"
    printf 'DRY-RUN: (cd %s && ./ci/stamp-version.sh %q)\n' "$EXPORT_DIR" "$VERSION"
  else
    trap cleanup_build EXIT
    EXPORT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/catalog-build.XXXXXX")"
    info "exporting $REF to $EXPORT_DIR"
    git -C "$REPO_ROOT" archive --format=tar "$commit" | tar -x -C "$EXPORT_DIR"
    [ -f "$EXPORT_DIR/Dockerfile" ] || die "$REF has no Dockerfile"
    [ -x "$EXPORT_DIR/ci/stamp-version.sh" ] || die "$REF has no executable ci/stamp-version.sh"
    (cd "$EXPORT_DIR" && ./ci/stamp-version.sh "$VERSION")
  fi

  local -a build_cmd=("$ENGINE" build --platform "linux/$ARCH" -f "$EXPORT_DIR/Dockerfile" -t "$image" "$EXPORT_DIR")
  if [ -n "$QUEUE" ]; then
    # Known limitation: the queue gates the build as a whole; the cargo build inside the
    # podman VM is not capped at -j 2 by the host's cargo config.
    build_cmd=("$QUEUE" run "${build_cmd[@]}")
  fi
  run "${build_cmd[@]}"

  # The binary in the image must be real. The Dockerfile's dependency layer builds dummy
  # sources; if the real build were skipped the image would start and serve nothing, so
  # assert the artifact's size and that it carries the route strings. The runtime image
  # is alpine (busybox `stat -c`); `strings` is used when present, `grep -a` otherwise.
  local probe_size='stat -c %s /app/catalog-server'
  local probe_routes='if command -v strings >/dev/null 2>&1; then strings /app/catalog-server | grep -q "api/catalog"; else grep -aq "api/catalog" /app/catalog-server; fi'
  if [ "$DRY_RUN" -eq 1 ]; then
    run "$ENGINE" run --rm --platform "linux/$ARCH" --entrypoint /bin/sh "$image" -c "$probe_size"
    printf 'DRY-RUN: (assert the size above is > 1000000)\n'
    run "$ENGINE" run --rm --platform "linux/$ARCH" --entrypoint /bin/sh "$image" -c "$probe_routes"
  else
    local size
    size="$("$ENGINE" run --rm --platform "linux/$ARCH" --entrypoint /bin/sh "$image" -c "$probe_size")"
    echo "binary bytes: $size"
    [[ "$size" =~ ^[0-9]+$ ]] || die "could not read the binary size in $image (got '$size')"
    [ "$size" -gt 1000000 ] || die "/app/catalog-server in $image is only $size bytes: the real build was skipped"
    "$ENGINE" run --rm --platform "linux/$ARCH" --entrypoint /bin/sh "$image" -c "$probe_routes" \
      || die "/app/catalog-server in $image does not carry 'api/catalog'"
    echo "binary carries api/catalog routes"
  fi

  # The container must actually SERVE /api/catalog/*: same probe as PR CI (ci/smoke.sh).
  SMOKE_NAME="catalog-smoke-$VERSION-$ARCH-$$"
  SMOKE_NAME="${SMOKE_NAME//+/_}"
  run "$ENGINE" run -d --name "$SMOKE_NAME" --platform "linux/$ARCH" \
    -p 127.0.0.1::8091 -e "NOETL_INTERNAL_API_TOKEN=$SMOKE_TOKEN" "$image"
  # Use the smoke probe from the exported tag, so the probe matches the code under test.
  # Tags older than ci/smoke.sh do not have it: fall back to this checkout's copy.
  local base smoke="$EXPORT_DIR/ci/smoke.sh"
  if [ "$DRY_RUN" -eq 1 ]; then
    run "$ENGINE" port "$SMOKE_NAME" 8091/tcp
    base="http://127.0.0.1:<port>"
    printf 'DRY-RUN: bash %s %s %s  # falls back to %s if %s has no ci/smoke.sh\n' \
      "$smoke" "$base" "$SMOKE_TOKEN" "$REPO_ROOT/ci/smoke.sh" "$REF"
    run "$ENGINE" rm -f -v "$SMOKE_NAME"
    SMOKE_NAME=""
  else
    local mapped port
    mapped="$("$ENGINE" port "$SMOKE_NAME" 8091/tcp | head -n 1)"
    port="${mapped##*:}"
    [[ "$port" =~ ^[0-9]+$ ]] || die "could not read the published port of $SMOKE_NAME (got '$mapped')"
    base="http://127.0.0.1:$port"
    if [ ! -f "$smoke" ]; then
      smoke="$REPO_ROOT/ci/smoke.sh"
      warn "$REF has no ci/smoke.sh; using this checkout's copy ($smoke)"
      [ -f "$smoke" ] || die "no ci/smoke.sh in $REF or in $REPO_ROOT"
    fi
    if ! bash "$smoke" "$base" "$SMOKE_TOKEN"; then
      "$ENGINE" logs "$SMOKE_NAME" 2>&1 | tail -20 >&2
      die "smoke test failed against $image; NOT pushing"
    fi
    "$ENGINE" logs "$SMOKE_NAME" 2>&1 | tail -5
    "$ENGINE" rm -f -v "$SMOKE_NAME" >/dev/null
    SMOKE_NAME=""
  fi

  if [ "$PUSH" -eq 1 ]; then
    run "$ENGINE" push "$image"
  fi
  if [ "$DRY_RUN" -eq 1 ]; then
    info "dry-run complete: nothing was built, run or pushed"
  elif [ "$PUSH" -eq 1 ]; then
    info "pushed $image"
  else
    info "built and verified $image (not pushed; add --push to publish)"
  fi
}

# ------------------------------------------------------------------ manifest

cmd_manifest() {
  resolve_engine
  local list="$REGISTRY:$VERSION"
  local amd="$REGISTRY:$VERSION-amd64"
  local arm="$REGISTRY:$VERSION-arm64"
  local -a targets=("$list")
  [ "$LATEST" -eq 1 ] && targets+=("$REGISTRY:latest")
  info "publish multi-arch manifest ${targets[*]} from $amd + $arm with $ENGINE"
  [ "$DRY_RUN" -eq 1 ] && info "dry-run: nothing will be created or pushed"
  ensure_login

  local t
  if [ "$ENGINE" = "podman" ]; then
    # A local manifest list of the same name would otherwise be appended to.
    if [ "$DRY_RUN" -eq 1 ]; then
      printf 'DRY-RUN: %s  # only if it exists\n' "$(show podman manifest rm "$list")"
    elif podman manifest exists "$list" 2>/dev/null; then
      run podman manifest rm "$list"
    fi
    run podman manifest create "$list" "docker://$amd" "docker://$arm"
    for t in "${targets[@]}"; do
      run podman manifest push --all "$list" "docker://$t"
    done
    # Drop the local list so the check below reads what the REGISTRY serves, not the
    # local copy (which lists both arches even if a push went wrong).
    run podman manifest rm "$list"
  else
    local -a tagargs=()
    for t in "${targets[@]}"; do
      tagargs+=(-t "$t")
    done
    run docker buildx imagetools create "${tagargs[@]}" "$amd" "$arm"
  fi

  # ⚠ Assert BOTH architectures are in the published list. A manifest list with one arch
  # publishes successfully and then fails only on the cluster whose arch is missing —
  # which is exactly how noetl/server#303 was found, late.
  local -a inspect_raw
  if [ "$ENGINE" = "podman" ]; then
    inspect_raw=(skopeo inspect --raw "docker://$list")
    command -v skopeo >/dev/null 2>&1 || inspect_raw=(podman manifest inspect "$list")
  else
    inspect_raw=(docker buildx imagetools inspect --raw "$list")
  fi
  if [ "$DRY_RUN" -eq 1 ]; then
    run "${inspect_raw[@]}"
    printf 'DRY-RUN: (assert >= 2 architectures, including amd64 and arm64)\n'
    info "dry-run complete: nothing was created or pushed"
    return
  fi
  local raw n
  raw="$("${inspect_raw[@]}")" || die "could not inspect $list"
  echo "=== manifest list $list ==="
  echo "$raw"
  n="$(printf '%s\n' "$raw" | grep -c '"architecture"' || true)"
  echo "architectures in the manifest list: $n"
  [ "$n" -ge 2 ] || die "$list lists $n architecture(s); expected amd64 AND arm64"
  printf '%s\n' "$raw" | grep -Eq '"architecture"[[:space:]]*:[[:space:]]*"amd64"' \
    || die "$list has no amd64 entry"
  printf '%s\n' "$raw" | grep -Eq '"architecture"[[:space:]]*:[[:space:]]*"arm64"' \
    || die "$list has no arm64 entry"
  info "published ${targets[*]} (amd64 + arm64)"
}

# ------------------------------------------------------------------ plan

cmd_plan() {
  local v="$VERSION" reg="$REGISTRY"
  local regflag=""
  [ "$reg" = "$DEFAULT_REGISTRY" ] || regflag=" --registry $reg"
  cat <<EOF
Release runbook for v$v  ($reg)

semantic-release has created tag v$v and its GitHub Release. NO image exists until
these steps run. Each arch is built natively on its own policy host; no emulation.
Prerequisite on every host: '<engine> login ghcr.io' (or export GHCR_USER + GHCR_TOKEN).
In each checkout:  git fetch --tags origin
Add --dry-run to any command first to see exactly what it will do.

1. amd64 on the AMD box (MS-A2), in your own clone or worktree:
     ssh $AMD_HOST
     cd <your catalog clone> && git fetch --tags origin
     ./scripts/local-build.sh build --version $v --arch amd64 --push$regflag

2. arm64 on the Mac Studio (local), or on Spark (spark-734e):
     ssh $SPARK_HOST        # Spark; on the Mac Studio just open a shell
     cd <your catalog clone> && git fetch --tags origin
     ./scripts/local-build.sh build --version $v --arch arm64 --push$regflag
   On the Mac Studio the script runs the image build through the capped build queue
   automatically ('cargo-queue run <engine> build ...', ~/.cargo-queue/README.md);
   it may print '[cargo-queue] ... queued' and wait. Do not kill and retry it.

3. Multi-arch manifest (any host, after steps 1 AND 2 pushed):
     ./scripts/local-build.sh manifest --version $v$regflag
   Publishes $reg:$v and $reg:latest (add --no-latest to leave 'latest' alone)
   and fails unless both amd64 and arm64 are in the list.

Each build step exports a clean copy of tag v$v, stamps $v into Cargo.toml there,
builds, checks the binary in the image, runs ci/smoke.sh against the container, and
pushes only if all of that passed.
EOF
}

main() {
  parse_args "$@"
  case "$CMD" in
    build) cmd_build ;;
    manifest) cmd_manifest ;;
    plan) cmd_plan ;;
  esac
}

main "$@"
