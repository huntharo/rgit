# Installing Black-Box C Git Oracles on Ubuntu 24.04 (`noble`)

Differential tests, corpus audits, and head-to-head benchmarks compare `rgit`
against real C Git binaries as a **black-box oracle**.

> **Clean-room rule:** Never read, browse, search, or copy C Git source files
> (GPL-2.0) during or after a source build. Download, compile, install, verify
> `git --version`, and delete the temporary build directory immediately so no
> C Git source tree remains on disk.

## Why versions differ on Ubuntu 24.04 (`noble`)

| Version | Source on Ubuntu 24.04 | Notes |
| --- | --- | --- |
| `git 2.43.0` | Default Ubuntu `apt` (`noble`) | Stock package; too old for current parity/perf suites (refused by `rgit-corpus-audit` and `scripts/bench_upstream_perf_matrix.py`). |
| `git 2.56.1` | `ppa:git-core/ppa` | Fast `apt` install (~35 s); default pinned oracle used by `rgit-corpus-audit` and `scripts/bench_upstream_perf_matrix.py`. |
| `git 2.98.0` | Official `kernel.org` release tarball (fallback: GitHub tag `v2.98.0.tar.gz`) | Not packaged in Ubuntu 24.04 `apt` or `ppa:git-core/ppa`; must be built as a black box into `/opt/git-2.98.0`. |

## Installing `git 2.56.1` via `ppa:git-core/ppa`

Run as `root` (e.g., AWS SSM) or prefix each command with `sudo` (Boat).

On a fresh Ubuntu 24.04 host where `2.56.1` is the current PPA candidate:

```sh
apt-get update
apt-get install -y software-properties-common
add-apt-repository -y ppa:git-core/ppa && apt-get update && apt-get install -y git
git --version
```

To avoid installing or retaining a newer Git candidate if `ppa:git-core/ppa`
advances past `2.56.1` (which `rgit-corpus-audit` and
`scripts/bench_upstream_perf_matrix.py` refuse at startup), resolve the exact
`2.56.1` package version before installing both `git` and `git-man`:

```sh
apt-get update
apt-get install -y software-properties-common
add-apt-repository -y ppa:git-core/ppa && apt-get update
GIT_VER="$(apt-cache madison git | awk -F'|' '{gsub(/^ +| +$/, "", $2); if ($2 ~ /^(1:)?2\.56\.1([-.~]|$)/) { print $2; exit }}')"
if [ -z "$GIT_VER" ]; then
  echo "git 2.56.1 is not available in apt; reuse a pinned golden Boat snapshot" >&2
  exit 1
fi
apt-get install -y --allow-downgrades "git=$GIT_VER" "git-man=$GIT_VER"
git --version
```

Verify that `git --version` prints `git version 2.56.1`.

## Building `git 2.98.0` into `/opt/git-2.98.0`

Install into `/opt/git-2.98.0` rather than `/usr` so `/usr/bin/git` (`2.56.1`)
can coexist on the same host.

### 1. Required `apt` build dependencies

```sh
sudo apt-get update
sudo apt-get install -y \
  build-essential pkg-config libcurl4-openssl-dev libexpat1-dev \
  gettext zlib1g-dev libssl-dev perl curl xz-utils
```

Prefer **`libcurl4-openssl-dev`** over `libcurl4-gnutls-dev` so libcurl links
against OpenSSL alongside `libssl-dev`.

### 2. Critical `git 2.98.0` Rust/Cargo `PATH` gotcha

`git 2.98.0`'s `Makefile` builds `target/release/libgitcore.a` using `cargo`.
Under AWS SSM (which runs as `root` with a minimal environment) and fresh Boat
sandboxes, `cargo` is **not** on `root`'s default `PATH`. Export the toolchain
variables explicitly and run `cargo` as the toolchain owner before calling
`make`:

- **PwrSuiteLab AWS EC2 (`SSM`, running as `root` with `ubuntu`'s Rust toolchain):**

  Pre-create `/opt/git-2.98.0` owned by `ubuntu` and run the build script as
  `ubuntu` (`install -d -o ubuntu -g ubuntu /opt/git-2.98.0` followed by
  `su -s /bin/sh ubuntu -c ...`) with `ubuntu`'s toolchain exported explicitly:

  ```sh
  export PATH="/home/ubuntu/.cargo/bin:$PATH"
  export RUSTUP_HOME=/home/ubuntu/.rustup
  export CARGO_HOME=/home/ubuntu/.cargo
  ```

  Running as `ubuntu` prevents `root` from writing root-owned registry/cache
  entries into `/home/ubuntu/.cargo` that break subsequent `ubuntu` builds. If
  you must invoke `make` directly as `root` under SSM, keep
  `PATH="/home/ubuntu/.cargo/bin:$PATH"` and `RUSTUP_HOME=/home/ubuntu/.rustup`,
  but point `CARGO_HOME` to a separate root-owned or per-build temporary
  directory (for example, `CARGO_HOME="$BUILD_DIR/cargo-home"`) instead of
  `/home/ubuntu/.cargo`.

- **Boat sandbox (running as the sandbox user):**

  Pre-create `/opt/git-2.98.0` owned by the sandbox user
  (`sudo install -d -o "$(id -u)" -g "$(id -g)" /opt/git-2.98.0`) instead of
  running `sudo make install` (since `sudo`'s `secure_path` strips `cargo` from
  `PATH`), and export:

  ```sh
  export PATH="$HOME/.cargo/bin:$PATH"
  ```

  (Include `/usr/local/cargo/bin` if the Boat image preinstalls rustup there.)

Confirm `cargo --version` succeeds before starting `make`.

### 3. Black-box build, install, and immediate cleanup

The recipe below uses POSIX `set -eu` (no `pipefail` or other Bash extensions)
so it runs cleanly under both `AWS-RunShellScript`'s default `/bin/sh` (`dash`)
on Ubuntu 24.04 and `bash`, and isolates each build in its own `mktemp -d`
directory so concurrent builds on shared hosts never clobber one another:

```sh
set -eu

# Choose the matching Cargo environment from Section 2:
# EC2 (SSM, running the build block as ubuntu):
#   export PATH="/home/ubuntu/.cargo/bin:$PATH"
#   export RUSTUP_HOME=/home/ubuntu/.rustup
#   export CARGO_HOME=/home/ubuntu/.cargo
# Boat (sandbox user):
#   export PATH="$HOME/.cargo/bin:$PATH"

command -v cargo >/dev/null

BUILD_DIR="$(mktemp -d /tmp/git-build.XXXXXX)"
mkdir -p "$BUILD_DIR/src"
trap 'cd / 2>/dev/null || true; rm -rf "$BUILD_DIR"' EXIT

cd "$BUILD_DIR"
if curl -fsSL https://mirrors.edge.kernel.org/pub/software/scm/git/git-2.98.0.tar.xz -o git-2.98.0.tar.xz; then
  tar -xf git-2.98.0.tar.xz --strip-components=1 -C "$BUILD_DIR/src"
else
  curl -fsSL https://github.com/git/git/archive/refs/tags/v2.98.0.tar.gz -o v2.98.0.tar.gz
  tar -xzf v2.98.0.tar.gz --strip-components=1 -C "$BUILD_DIR/src"
fi

cd "$BUILD_DIR/src"
make -j"$(nproc)" prefix=/opt/git-2.98.0 NO_TCLTK=1 NO_GETTEXT=1 install

cd /
rm -rf "$BUILD_DIR"

/opt/git-2.98.0/bin/git --version
```

Keep regular pinned Boat runs (`rgit-corpus-audit` and
`scripts/bench_upstream_perf_matrix.py`) on `/usr/bin/git` (`2.56.1`) — do not
prepend `/opt/git-2.98.0/bin` to `PATH` for those runs, because their startup
checks reject non-`2.56.1` oracles. For exploratory or ad-hoc comparisons
against `git 2.98.0`, invoke `/opt/git-2.98.0/bin/git` explicitly (for example,
`--git /opt/git-2.98.0/bin/git --allow-any-git` in exploratory
`scripts/bench_upstream_perf_matrix.py` runs).

## Environment-specific notes

### Boat sandboxes

- **Always disable the default exec timeout:** Pass `--timeout 0 --stream`
  (`boat exec --timeout 0 --stream ...`). Boat's default 30-second
  timeout kills `apt` upgrades and `git 2.98.0` builds mid-flight.
- **Reuse golden snapshots:** Check `boat snapshots` first and fork from an
  existing base snapshot that already has the required Git oracle instead of
  rebuilding from scratch on every sandbox.

### PwrSuiteLab AWS EC2 (`SSM`) hosts

- **Set both SSM timeouts:** Pass `--timeout-seconds 3600` to
  `aws ssm send-command` (delivery/start wait) **and** set
  `executionTimeout=["3600"]` in the `AWS-RunShellScript` `--parameters`
  (actual shell execution limit) so package installation and compilation do not
  time out.
- **Run under POSIX `sh` or invoke `bash` explicitly:** `AWS-RunShellScript`
  executes under `/bin/sh` (`dash` on Ubuntu 24.04), which rejects
  `set -euo pipefail`. Keep SSM snippets POSIX `set -eu` or wrap Bash-specific
  scripts in `bash -euo pipefail -c '...'`.
- **Keep `ubuntu`'s Cargo cache clean:** SSM commands start as `root` with a
  minimal `PATH`. Pre-create `/opt/git-2.98.0` owned by `ubuntu` and run the
  build as `ubuntu` with `PATH="/home/ubuntu/.cargo/bin:$PATH"`,
  `RUSTUP_HOME=/home/ubuntu/.rustup`, and `CARGO_HOME=/home/ubuntu/.cargo`
  exported (or use a separate `CARGO_HOME` if running as `root`).
- **Clean-room cleanup:** Use a per-build `mktemp -d /tmp/git-build.XXXXXX`
  directory and remove it immediately after `make install` (or `rm -rf
  /tmp/git-build` if using a manual scratch path) with an `EXIT` trap so no
  C Git source files remain on shared EC2 hosts.
