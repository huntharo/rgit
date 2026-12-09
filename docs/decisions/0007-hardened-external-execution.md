# 0007. External SSH transport and repository ownership

Status: experimental. [PWR-404](https://linear.app/pwrdrvr/issue/PWR-404) extends the SSH execution boundary in [ADR-0006](0006-transport-execution-trust.md).

## Execution boundary

The CLI uses an external SSH client by default. OpenSSH can apply the
operator's SSH configuration, host verification policy, agent, keys, and
jump hosts. The operator can select another client or wrapper. The CLI
launches it directly with an argument vector in
`crates/rgit-cli/src/external_ssh.rs`. The workspace policy permits process
creation at that call site and requires the audited executable check there.
The check rejects Git and shell program names. An operator-selected wrapper
has the operator's execution privileges.

`rgit-core` is subprocess-free. It takes a `SshRunner` in
`transport::Options` and uses a bidirectional `SshSession` to exchange Git
packets. The adapter closes the session, checks the child exit status before
local publication, and reaps the process on error or cancellation. The
publication and interruption rules in ADR-0006 still apply, including
uncertain remote outcomes after a push request. The SSH client handles
timeouts and interactive authentication. The CLI never uses C Git as a
fallback.

Library callers can provide their own runner or use explicit
`SshCredential` with the in-process client. The CLI also selects the
in-process adapter when `RGIT_SSH_KEY` is set, with
`RGIT_SSH_KNOWN_HOSTS` or the user's `.ssh/known_hosts`. Submodule writes
continue to use the in-process transport policy.

## Settings and trust

Executable precedence, highest first

1. `RGIT_SSH`, the name or path of one executable.
2. `GIT_SSH_COMMAND`, a command expressed as literal arguments.
3. `core.sshCommand`. Protected `-c` and `GIT_CONFIG_COUNT` overrides take
   precedence over trusted repository configuration, followed by global
   configuration.
4. `GIT_SSH`, the name or path of one executable.
5. `ssh` from absolute directories in the operator's `PATH`.

Git's `GIT_SSH_COMMAND` and `core.sshCommand` normally use a local shell.
rgit accepts POSIX single and double quotes and backslash escapes for
literal arguments. It refuses shell expansion, command separators, pipes,
and redirections. Relative explicit executable paths are interpreted from
the caller's current directory. On Windows the launcher requires an
`.exe` so that batch files cannot introduce an implicit shell.

The SSH adapter reads `core.sshCommand`, `ssh.variant` and
`safe.directory` directly from the XDG and home Git config files, or from
`GIT_CONFIG_GLOBAL` when present. Inline protected settings can be supplied
through `GIT_CONFIG_COUNT` with its numbered keys and values, or a top-level `-c` before the subcommand.
System config, global includes, `GIT_CONFIG_PARAMETERS` and Git's runtime
prefix interpolation are outside this SSH configuration surface.

The repository and worktree can supply `core.sshCommand` or `ssh.variant` only if their
held Git directory and worktree roots belong to the current effective user,
or a protected `safe.directory` entry allows the repository. Unix compares
the effective UID on macOS or filesystem UID on Linux with anchored directory
metadata. An unnamed local socket supplies that UID through the kernel,
without reading identity from the environment. Windows compares the process
token user SID to the directory owner SID. Other platforms and repositories
using a `.git` pointer need a protected allowance to supply executable
configuration.

Protected allowances use the canonical worktree root, or the bare Git
directory. An empty value clears earlier entries. `~` followed by a slash
expands from the operator's home. A trailing `/*` permits descendants and
`*` permits every repository. A repository's own `safe.directory` entries
grant no execution authority. The ownership gate applies to local SSH
launcher configuration. Other repository-local execution and network
overrides remain subject to ADR-0006.

## Destination and wire protocol

SSH URLs and SCP-style `[user@]host:path` use the same validator after URL
rewrites. A user or hostname atom accepts ASCII letters, digits, hyphen,
dot, and underscore, with hyphen disallowed at the start. Bracketed IPv6
authorities must parse as IPv6. Paths are nonempty and reject leading
hyphen, ASCII control bytes and DEL. URL paths decode percent escapes and
SCP paths preserve bytes literally. The remote command contains the fixed
Git service followed by one POSIX single-quoted path. An apostrophe in the
path becomes `'\''`. Remote helper spellings such as `ext::` and `fd::`
are refused, including after URL rewriting.

`GIT_SSH_VARIANT` overrides `ssh.variant`. Auto mode recognizes `ssh`,
`riser`, `plink`, `tortoiseplink`, and `putty` by executable basename.
Unknown clients get `simple` without a probe. OpenSSH and riser receive
`-o SendEnv=GIT_PROTOCOL` for upload, optional `-p <port>`, `-T --`, the
destination, and the remote command as one argument. Upload sets
`GIT_PROTOCOL=version=2`. Receive-pack clears it. Plink-compatible clients
use `-P` for a port, and TortoisePlink also receives `-batch`. The simple
variant refuses an explicit port.

Upload-pack requires Git protocol v2. The SSH server must accept
`GIT_PROTOCOL`, or its upload service must otherwise provide v2. A client
that accepts the flags but does not forward the environment variable can
fail upload negotiation. The referenced riser CLI source accepts the
requested argv, but does not yet pass its parsed SendEnv patterns to the
transport client.

## Evidence

The Anneal Profile v2 roots cover the four scalar SSH byte predicates.
Deterministic Rust tests exercise complete targets, variant resolution, and
remote POSIX word quoting. The Unix process-level oracle uses two SSH shim
basenames and C Git's upload and receive services. It compares refs and
objects across SHA-1, SHA-256, files refs, and reftable, checks the exact
argv and environment, and checks ref visibility and connectivity after a
fetch interruption.
