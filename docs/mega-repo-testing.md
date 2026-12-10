# Mega-repo testing

Large worktrees expose costs that small fixtures hide. The cost of
`rgit status` grows with the number of tracked files, the number of
directories and the size of the index. [PWR-471](https://linear.app/pwrdrvr/issue/PWR-471)
uses one public repository as its murder test case.

## Murder test case: `winget-pkgs`

[`microsoft/winget-pkgs`](https://github.com/microsoft/winget-pkgs) is a
manifest repository with very many small files in deep, wide directories.

| Property | Value |
| --- | ---: |
| Tracked files | 824,191 |
| Directories | 235,693 |
| Index (v2, with `TREE`) | 124 MB |
| Pack | 282 MB |

The root `.gitattributes` assigns `text eol=crlf` rules. The checkout below
lives on a case-insensitive APFS volume, where `core.ignorecase=true`.

### Prepare the checkout

```sh
git clone --depth 1 https://github.com/microsoft/winget-pkgs.git ~/github/winget-pkgs
cd ~/github/winget-pkgs
git write-tree >/dev/null   # ensure a TREE extension (a fresh clone has one)
git status >/dev/null       # refresh stat data once, outside the measurement
```

Measure with isolated configuration. `GIT_CONFIG_GLOBAL=/dev/null`
disables a personal global configuration. An empty `XDG_CONFIG_HOME`
disables a personal excludes file. rgit never reads a global excludes
file, and C Git's untracked cache records whether it consulted one. The
harness sets both, along with `GIT_OPTIONAL_LOCKS=0`, so that no measured
run rewrites the index.

### Configurations

1. **Stock.** No filesystem monitor and no untracked cache. rgit verifies
   tracked content by default.
2. **Stat trust.** `git config rgit.trustStatCache true` opts rgit in to
   C Git's stat-cache trade-off ([ADR-0008](decisions/0008-opt-in-status-stat-trust.md)).
   This setting does not affect C Git.
3. **Monitor and untracked cache.** Enable C Git's builtin daemon and the
   untracked cache, then let C Git refresh the index so that it records the
   `FSMN` token and `UNTR` data.

   ```sh
   git config core.untrackedCache true
   git config core.fsmonitor true
   git fsmonitor--daemon start
   git status >/dev/null; git status >/dev/null
   ```

   rgit queries the same daemon and reads, but never rewrites, the
   recorded extensions.

### Run

Build a release binary under a local CPU checkout
([local CPU checkout](local-cpu-checkout.md)) and run the harness in place.
It does not clone the repository.

```sh
CARGO_BUILD_JOBS=4 cargo build --release --locked -p rgit-cli
python3 scripts/bench_rgit_vs_git.py --existing-repo ~/github/winget-pkgs --status-only \
  --samples 5 --require-same-output --json .local/benchmarks/winget-status.json
```

`--status-variants` selects `status`, `status-uno` or
`status-v2-branch`. Each sample is a fresh process measured with `wait4`.
CPU time is user plus system time from the child's resource usage. Peak RSS
is the child's maximum resident set. `--require-same-output` fails when
rgit and C Git print different bytes.

Results are in [the benchmark log](benchmarks.md#mega-repo-murder-test-case-winget-pkgs).
