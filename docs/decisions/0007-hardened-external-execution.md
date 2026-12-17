# 0007. External Git processes and repository ownership

Status: experimental. [PWR-404](https://linear.app/pwrdrvr/issue/PWR-404) extends the SSH execution boundary in [ADR-0006](0006-transport-execution-trust.md).
[PWR-405](https://linear.app/pwrdrvr/issue/PWR-405) extends the CLI boundary to Git extensions.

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
redirections, ASCII control bytes, and DEL; an unquoted tab remains an
argument separator. Relative explicit executable paths are interpreted from
the caller's current directory. On Windows the launcher requires an
`.exe` so that batch files cannot introduce an implicit shell.

The CLI loads system, XDG and home config, then the repository and enabled
worktree configs, followed by command settings. Numbered environment
entries precede the quoted parameter environment and explicit `-c` values.
Config includes retain the originating scope. Expansion is bounded to ten
nested includes and a total work and byte budget. `hasconfig` uses a
lookahead over remote URLs and rejects URL definitions inside any included
subtree selected by that condition.

The repository and worktree can supply `core.sshCommand` or `ssh.variant` only if their
held Git directory and worktree roots belong to the current effective user,
or a protected `safe.directory` entry allows the repository. Unix compares
the effective UID on macOS or filesystem UID on Linux with anchored directory
metadata. An unnamed local socket supplies that UID through the kernel,
without reading identity from the environment. Windows reads the owner SID
from the held directory handle and accepts a match with the process token's
user SID or default owner SID. The latter can be the Administrators group
for an elevated process. Other platforms and repositories
using a `.git` pointer need a protected allowance to supply executable
configuration.

Protected allowances use the canonical worktree root, or the bare Git
directory. An empty value clears earlier entries. `~` followed by a slash
expands from the operator's home. A trailing `/*` permits descendants and
`*` permits every repository. A repository's own `safe.directory` entries
grant no execution authority. The launcher uses the ownership gate before running repository hooks and
repository-controlled aliases, SSH settings, or credential helpers. A
conditional include chosen by repository state cannot provide an ownership
exception. Fsmonitor execution remains disabled. Other network overrides
remain subject to ADR-0006.

## Git extensions

The CLI dispatches unknown commands through `[alias]` before looking for
`rgit-<name>` and then `git-<name>` in the operator's `GIT_EXEC_PATH` and
`PATH`. Aliases written as argument lists are expanded in-process with a
cycle and depth limit. An explicit `!` selects a shell for the alias. The
launcher passes trailing arguments positionally. Plugins get the requested
Git repository context and exit status is propagated.

The launcher for these extensions is
`crates/rgit-cli/src/external_git.rs`. A single checked constructor is
allowlisted by the workspace policy. It rejects the direct C Git executable
and paths resolving to its program name. Plugins, scripts and wrappers
explicitly selected by the operator run with the operator's privileges.
C Git is never used as a runtime fallback.
Protected aliases and operator-selected plugins therefore do not require a
repository trust grant; an alias originating in repository or worktree config
still passes the ownership gate before it expands or executes.

Core operations receive typed hook calls or credential frames through
traits. Core owns message-file publication, ref ordering, push update
framing, and HTTP authentication. A commit hook may edit the message
before publication. A rejected pre-applypatch leaves a staged patch and the
original HEAD for mailbox recovery. Post-commit, post-merge, and
post-rewrite results cannot undo publication. Post-checkout returns its
status to the caller after the checkout succeeds.

A clean automatic merge with message hooks stages its index and writes its
merge markers before running the hooks, without moving HEAD. A rejection or
an interruption at that boundary leaves the merge available to continue or
abort. Hook edits to MERGE_MSG and the staged index feed the existing merge
publication checks. Successful automatic merges and fast-forwards run
post-merge. Manually completing a stopped merge follows the commit hook
sequence instead. The journal retains the notification kind across an
interruption before the manually resolved merge is published.

The rebase journal records rewrite results together with completed replay
steps. Fixups and squashes map their original commits to the final folded
commit. The `integration.rewrite-recorded` failpoint stops after the
updated journal is durable. On completion, the engine clears the journal
and releases its repository guard before sending the rewrite list to the
hook. Post hooks are best effort: a process interruption after journal
retirement can miss the notification, and recovery does not repeat a
notification after retirement. Older journals have no historical rewrite
list.

Credential helpers run only after a Smart HTTP 401. The request is sent
over stdin and the response is bounded to 64 KiB. Helper-produced Basic
credentials stay on the origin selected by the transport. With plain HTTP
the server receives those credentials without TLS. The explicit environment
credential feature continues to require an exact HTTPS origin. Authenticated
discovery can notify helpers to store credentials, and repeated 401 rejects
them with erase.


## Clean and smudge filters

[PWR-406](https://linear.app/pwrdrvr/issue/PWR-406) adds filter clients to the
same checked CLI launcher. Core resolves attributes and the driver settings
from the config hierarchy. It uses the ownership boundary before launching a
selected program, including when a protected setting supplies the command.
The program runs from the repository root and can read repository settings.
An unconfigured name is an identity conversion. Repo-local `safe.directory`
entries grant no execution authority.

Filter programs run with literal argument vectors. Bare names are resolved
from absolute `PATH` directories. The checked launcher refuses C Git and
direct shells. On Windows it accepts `.exe` programs. The launcher expands
`%f` in single-shot arguments after parsing quotes and escapes, so filename
bytes cannot add arguments or shell syntax. It refuses control bytes in the
substituted pathname. Trusted wrappers retain the operator's privileges.

Core negotiates version 2 over injected streams and bounds packet payloads,
header lists, pathname replies and output. The client offers clean, smudge
and delay capabilities. Clean and smudge share a session for a given
repository and driver. Unexpected frames and I/O failures cancel and reap
the child. A subsequent file may start a new session. An abort stops the
child and retires that driver for the command. Commands close stdin at
scope exit and reap the child. The CLI bounds the grace period for a child
that ignores EOF.

The clean result is staged only after successful preparation. If a canonical
blob still needs to be installed, core reconfirms the raw worktree content
before writing the prepared conversion bytes. Checkout validates clean
comparisons against the indexed bytes and rechecks raw worktree digests
during publication. It finishes delayed smudges before publishing any path.
The checkout journal retains exact smudged images and raw preimages in its
private file, so replay can authenticate and install the same bytes after a
crash without re-executing the filter or storing those worktree images as
reachable or loose Git blobs.

The process protocol uses Git's public [gitattributes specification](https://git-scm.com/docs/gitattributes#_long_running_filter_process).
Per-filter output is capped at 512 MiB. Checkout drains delayed replies in
bounded batches and saves physical images to disk (PWR-887). The journal
metadata limit applies independently of these images. Staged conversion
retains its own command preparation budget. Programs must exchange protocol sections
in order. Filter configuration and network activity inside a selected
program follow that program's policies. This decision leaves transport
execution policy, other attribute conversions, external merge drivers and
diff textconv outside filter support.

## Interactive editors, rebase commands, pager and signatures

[PWR-447](https://linear.app/pwrdrvr/issue/PWR-447) uses the same checked CLI
launcher. The sequence editor uses `GIT_SEQUENCE_EDITOR` then
`sequence.editor`, with the normal editor as fallback. The normal editor
selects `GIT_EDITOR`, `core.editor`, terminal `VISUAL`, then `EDITOR`.
The launcher gives the editor a private scratch file. Core checks the
returned todo against the selected history and publishes the active
journal through the anchored Git directory.

Editor, pager and `exec` commands use literal argument vectors. The GnuPG
settings name one executable. The literal launcher resolves bare names from
absolute `PATH` directories and refuses direct shells, C Git and control
bytes in executable names. Repository settings that choose an executable
pass the ownership or protected `safe.directory` gate. An `exec` needs
repository trust even when the sequence editor came from a protected
setting. Core validates the command before recording the edited todo and
rechecks the runner before dispatch.

Core records the next cursor before an `exec` hands control to the child.
`integration.interactive-before-exec` exercises this boundary. If the
process dies there or the command fails, recovery continues from the
successor, since replaying an external effect would risk duplication. This
means an interrupted command can run zero or one time. A `break` or `edit`
persists its pause in the same journal as the completed cursor. Interactive
patch staging uses the existing apply publication and recovery boundaries.

The signing adapter takes an exact detached payload and returns bounded
stdout and stderr. Core requires `SIG_CREATED` and the matching armor
for signing. Verification requires concordant `GOODSIG` and `VALIDSIG`
records, a sufficient trust level, and successful process exit. Positive trust
records must report a zero error token. Revoked,
expired, malformed and conflicting results fail verification. Verification
passes the signature in a private temporary file and the payload on stdin.
Supported protocol shapes follow [GnuPG's status protocol](https://github.com/gpg/gnupg/blob/master/doc/DETAILS)
and [Git's object signature format](https://git-scm.com/docs/gitformat-signature).

## Destination and wire protocol

SSH URLs and SCP-style `[user@]host:path` use the same validator after URL
rewrites. A user or hostname atom accepts ASCII letters, digits, hyphen,
dot, and underscore, with hyphen disallowed at the start. Bracketed IPv6
authorities must parse as IPv6. Paths are nonempty and reject leading
hyphen, ASCII control bytes and DEL. URL paths decode percent escapes and
SCP paths preserve bytes literally. The remote command contains the selected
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

If the server drops `GIT_PROTOCOL`, the client accepts a v0/v1
advertisement under ADR-0006. The same parser handles external and
in-process SSH.

An explicit upload or receive service flag overrides the corresponding
`remote.<name>.uploadpack` or `remote.<name>.receivepack` value for the
selected SSH peer. Apply the repository ownership or protected
`safe.directory` gate to unprotected values. The program uses a restricted
ASCII path alphabet. Quote absolute directories containing spaces as part
of one executable word. Only `git` or `rgit` can take the fixed matching
`upload-pack` or `receive-pack` subcommand. Quote the repository path as
a separate word. The service never selects a local executable.

## Evidence

The Anneal Profile v2 roots cover the four scalar SSH byte predicates.
Deterministic Rust tests exercise complete targets, variant resolution, and
remote POSIX word quoting. The Unix process-level oracle uses two SSH shim
basenames and C Git's upload and receive services. It compares refs and
objects across SHA-1, SHA-256, files refs, and reftable, checks the exact
argv and environment, and checks ref visibility and connectivity after a
fetch interruption.

## Notes editor and filesystem monitor hooks

[PWR-452](https://linear.app/pwrdrvr/issue/PWR-452) uses the checked editor
for notes. The ownership gate applies even when the editor comes from the
environment. The write compares the notes ref with the value read before
opening the editor.

For `core.fsmonitor` hook paths, core accepts a launcher supplied by the
caller. It checks repository ownership or protected `safe.directory` before
passing a version and token as literal arguments. The CLI bounds the
elapsed run time and the bytes read from stdout. A failed monitor query
lets worktree inspection proceed with the ordinary anchored scan. Built-in
IPC mode uses the same trust gate and connects to a running local daemon.

## Receive and credential services

The CLI uses the same checked launcher for the pre-receive, update and
post-receive hooks. It runs those hooks in the Git directory after
checking repository ownership or protected safe-directory allowances.
Their output goes to stderr so it cannot corrupt a packet exchange.
Pre-receive and update can examine the staged object pack through the
quarantine object directory and the repository’s existing objects through
the alternate. Post-receive receives only published updates. The core
service sees a typed hook interface and never invokes a process.

The standalone credential command uses the same configuration scope
and trust rules. The literal helper names `store` and `cache` select
built-in helpers. On Unix the launcher can start the current rgit
executable in credential-cache daemon mode. Requests, passwords and
responses pass through pipes and the private socket. The daemon receives
only the socket path on its command line.

For controlled HTTPS fixtures an operator can set `RGIT_HTTP_CA_DER` to
one DER trust root. It replaces the platform roots for that invocation
and retains certificate and hostname verification. The benchmark uses
it with the loopback fixture CA. [Benchmark harness](../benchmarks.md)

## Bisect test programs

`bisect run` uses the checked literal launcher in `external_git.rs` and
requires repository ownership or a protected `safe.directory` allowance
before constructing the command. The program runs from the worktree root
with literal arguments. It inherits the operator's privileges and streams.
The existing launcher restrictions on Git, shells and Windows executable
formats apply.

Core passes the candidate to the runner through a trait and interprets its
exit status. The runner holds no repository mutation locks during the test.
Before marking, core rechecks the detached HEAD, expected revision, terms
and bisect refs. Each accepted result uses the existing checkout journal.
Reftable publishes the expected-revision ref in the same batch as HEAD and
the bisect refs. Files refs and state files retain their journaled publication
order. Interrupted transitions replay without rerunning the test.
