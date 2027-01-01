# Installing Black-Box C Git Oracles on Ubuntu 24.04 (`noble`)

Differential tests, corpus audits, and head-to-head benchmarks compare `rgit`
against real C Git binaries as a **black-box oracle**.

> **Clean-room rule:** Never read, browse, search, or copy C Git source files
> (GPL-2.0) during or after a source build. Download, compile, install, verify
> `git --version`, and delete `/tmp/git-build` immediately so no C Git source
> tree remains on disk.

## Why versions differ on Ubuntu 24.04 (`noble`)

| Version | Source on Ubuntu 24.04 | Notes |
| --- | --- | --- |
| `git 2.43.0` | Default Ubuntu `apt` (`noble`) | Stock package; too old for current parity/perf suites (refused by `rgit-corpus-audit` and `scripts/bench_upstream_perf_matrix.py`). |
| `git 2.56.1` | `ppa:git-core/ppa` | Fast `apt` install (~35 s); default oracle used by `rgit-corpus-audit` and `scripts/bench_upstream_perf_matrix.py`. |
| `git 2.98.0` | Official `kernel.org` release tarball (fallback: GitHub tag `v2.98.0.tar.gz`) | Not packaged in Ubuntu 24.04 `apt` or `ppa:git-core/ppa`; must be built as a black box into `/opt/git-2.98.0`. |

## Installing `git 2.56.1` via `ppa:git-core/ppa`

Run as `root` (e.g., AWS SSM) or prefix each command with `sudo` (Boat):

```sh
apt-get update
apt-get install -y software-properties-common
add-apt-repository -y ppa:git-core/ppa && apt-get update && apt-get install -y git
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
variables explicitly before running `make`:

- **PwrSuiteLab AWS EC2 (`SSM`, running as `root` with `ubuntu`'s Rust toolchain):**

  ```sh
  export PATH="/home/ubuntu/.cargo/bin:$PATH"
  export RUSTUP_HOME=/home/ubuntu/.rustup
  export CARGO_HOME=/home/ubuntu/.cargo
  ```

- **Boat sandbox (running as the sandbox user):**

  ```sh
  export PATH="$HOME/.cargo/bin:$PATH"
  ```

  (Include `/usr/local/cargo/bin` if the Boat image preinstalls rustup there.)
  If installing into `/opt/git-2.98.0` as a non-root user on Boat, pre-create
  and chown `/opt/git-2.98.0` (`sudo mkdir -p /opt/git-2.98.0 && sudo chown
  "$(id -u):$(id -g)" /opt/git-2.98.0`) instead of running `sudo make install`,
  because `sudo`'s `secure_path` strips `cargo` from `PATH`.

Confirm `cargo --version` succeeds before starting `make`.

### 3. Black-box build, install, and immediate cleanup

```bash
set -euo pipefail

# Choose the matching Cargo environment from Section 2:
# EC2 (SSM as root):
#   export PATH="/home/ubuntu/.cargo/bin:$PATH"
#   export RUSTUP_HOME=/home/ubuntu/.rustup
#   export CARGO_HOME=/home/ubuntu/.cargo
# Boat (sandbox user):
#   export PATH="$HOME/.cargo/bin:$PATH"

command -v cargo >/dev/null

rm -rf /tmp/git-build
mkdir -p /tmp/git-build/src
trap 'cd / 2>/dev/null || true; rm -rf /tmp/git-build' EXIT

cd /tmp/git-build
if curl -fsSL https://mirrors.edge.kernel.org/pub/software/scm/git/git-2.98.0.tar.xz -o git-2.98.0.tar.xz; then
  tar -xf git-2.98.0.tar.xz --strip-components=1 -C /tmp/git-build/src
else
  curl -fsSL https://github.com/git/git/archive/refs/tags/v2.98.0.tar.gz -o v2.98.0.tar.gz
  tar -xzf v2.98.0.tar.gz --strip-components=1 -C /tmp/git-build/src
fi

cd /tmp/git-build/src
make -j"$(nproc)" prefix=/opt/git-2.98.0 NO_TCLTK=1 NO_GETTEXT=1 install

cd /
rm -rf /tmp/git-build

/opt/git-2.98.0/bin/git --version
```

Invoke the built oracle via `/opt/git-2.98.0/bin/git` (for example,
`--git /opt/git-2.98.0/bin/git --allow-any-git` in
`scripts/bench_upstream_perf_matrix.py`) or prepend `/opt/git-2.98.0/bin` to
`PATH` for the specific command.

## Environment-specific notes

### Boat sandboxes

- **Always disable the default exec timeout:** Pass `--timeout 0 --stream`
  (`boat exec --timeout 0 --stream ...`). Boat's default 30-second
  timeout kills `apt` upgrades and `git 2.98.0` builds mid-flight.
- **Reuse golden snapshots:** Check `boat snapshots` first and fork from an
  existing base snapshot that already has the required Git oracle instead of
  rebuilding from scratch on every sandbox.

### PwrSuiteLab AWS EC2 (`SSM`) hosts

- **Set a long SSM timeout:** Pass `--timeout-seconds 3600` to
  `aws ssm send-command` so package installation and compilation do not time out.
- **Export `ubuntu`'s Rust environment:** SSM commands run as `root` with a
  minimal `PATH`; always export `PATH="/home/ubuntu/.cargo/bin:$PATH"`,
  `RUSTUP_HOME=/home/ubuntu/.rustup`, and `CARGO_HOME=/home/ubuntu/.cargo`
  before `make`.
- **Clean-room cleanup:** Delete `/tmp/git-build` (`rm -rf /tmp/git-build`)
  immediately after `make install` (and keep the `EXIT` trap) so no C Git
  source files stay behind on shared EC2 hosts.
