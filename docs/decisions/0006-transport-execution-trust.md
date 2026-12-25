# 0006. Execution trust for connected Git workflows

Status: experimental G2 transport contract. [PWR-323](https://linear.app/pwrdrvr/issue/PWR-323) implements the transport vertical slice for [PWR-176](https://linear.app/pwrdrvr/issue/PWR-176).

## Trust boundary

The operator supplies the remote and any credentials. Repository configuration,
the worktree, the remote, network responses and fetched object data may be
hostile. A transport may resolve the approved endpoint, open a socket, perform
the requested Git service, and read or publish the objects and refs required by
that service. Transport approval grants no local execution capability.

The HTTP peer can read or modify any unencrypted request and response. HTTP
supports anonymous transport only. The same holds for the `git://` daemon
transport ([PWR-482](https://linear.app/pwrdrvr/issue/PWR-482)), which has no
authentication at all: it is read-only, rejects explicit credentials and is
refused for push before any connection is opened. HTTPS verifies certificate chains and host
names through the OS trust store. The platform verifier uses Security.framework
on macOS, CryptoAPI on Windows, and the system CA bundle on Linux. Explicit
DER trust anchors supplied through the API replace the platform roots for
that client. Bearer and Basic credentials require an operator-specified HTTPS
origin that matches the final URL. SSH authenticates the server against
`known_hosts` before key authentication. Unknown, mismatching and revoked keys
fail. The client requests the selected Git service on the authenticated peer
under the SSH command policy in ADR-0007. No local
shell, server-supplied command, SSH agent, forwarding, prompt or external
helper participates.

The default HTTPS agent is shared across the process and configured lazily
after cancellation has been checked on the first default HTTPS request. Its
first TLS connection initializes the verifier once, including under concurrent
use. Setup failure is retained for the lifetime of that agent and returned to
later callers. Linux snapshots the selected CA bundle at initialization and
honors the process's `SSL_CERT_FILE` and `SSL_CERT_DIR` overrides.
Plain HTTP, explicit trust anchors, local commands and SSH bypass the default
HTTPS agent.

## Policy before effects

1. Read repository-local configuration and any enabled worktree configuration.
   Refuse includes, credential helpers, filter drivers including LFS, hooks
   configuration, untrusted SSH or Git service overrides, active fsmonitor,
   signing commands and disabled TLS verification. For push, refuse a local
   `pre-push` hook. System/global Git and SSH configuration are outside the
   configuration boundary. The transport explicitly refuses the ambient Git
   execution and verification overrides listed in the compatibility contract.
2. Apply at most one longest-prefix URL rewrite. For a push without an
   explicit push URL, prefer matching `pushInsteadOf` rules. Otherwise use
   `insteadOf`. Validate the result through the same allowlist as direct
   input. Helper spellings such as `ext::` and `fd::` are refused, including
   when they originate in a rewrite. Approved endpoints are `http://`,
   `https://`, `ssh://`, read-only `git://`, a native path, or a local
   `file://` URL. Before any effect the endpoint class must also pass
   `GIT_ALLOW_PROTOCOL`, `protocol.<name>.allow` and `protocol.allow`, with
   Git's defaults (`always` for the network schemes, `user` for `file`). Local
   endpoints open the exact repository and retain its anchors. Repository
   pointer files and worktrees with a separate common directory are refused.
   A transport that a submodule operation starts is not a user request. It
   then applies Git's `protocol.allow` and `protocol.<scheme>.allow`
   policy from protected configuration, or `GIT_ALLOW_PROTOCOL`; `user`
   denies, and `file` is denied unless explicitly allowed.
3. A Smart HTTP discovery redirect can move the discovery path within the
   same scheme and authority. The client validates each Location and caps
   the chain at four. It refuses protocol-relative, cross-origin and
   push/fetch POST redirects. No proxy or cookie state is imported.
4. Read service advertisements with a bounded pkt-line decoder. SSH, Smart
   HTTP(S) and the daemon may return a v0/v1 advertisement when v2 was
   requested. For complete history, send wants, flush, at most 32 haves and
   `done`. Accept `NAK` or acknowledgments for offered IDs and receive a
   side-band-64k or raw pack under the same byte and quarantine limits.
   Refuse shallow, filtered and server-option requests on v0/v1. TCP
   connects and every read and write carry timeouts. Push requires receive-pack's
   `report-status` protocol with explicit old/new IDs. Negotiate one object
   hash. Git v2 shallow requests carry existing cuts and a requested depth.
   Local fetch computes the same cut by counting commit edges from wanted tips.
   Unexpected response sections are refused. Local push compares its expected
   destination under the receiver’s ref locks.

## Publication and interruption

Protocol v2 fetch may request `thin-pack` when sending haves. After the
original pack checksum is verified, unresolved reference deltas may use
hash-checked bases from the destination's local object database. A private
replacement streams the records with an updated count, appends each
missing full base once, and writes a new checksum and complete index.
The received body is checked again during copying. The replacement is
synced and independently inspected before installation. A complete
incremental fetch or local push reads each referenced common tip and ends
the prior-history walk there. A common tip is a commit the destination
already published under a ref the transfer keeps in place. The transfer
trusts that published closure as C Git's connectivity check does: a tree
entry with the same name, kind and object ID as the tip's tree at the same
path is accepted without reading the object again (PWR-919). Every other
object the new refs name is read and hash-checked from the pack or the
destination before publication. Damage inside an unchanged published
snapshot is therefore reported by `fsck`, not by the next transfer.
Shallow or filtered operations retain their separate connectivity rules.

Sideband data streams to a unique directory under the anchored object store.
Before an index becomes visible, rgit verifies the pack trailer, decodes object and
delta data with size/depth bounds, computes object IDs and record CRCs, checks
that object links and advertised tips have the expected types and targets, and
constructs the v2 index. Gitlinks refer to external repositories and are not
part of this connectivity walk.

An existing repository ref transaction checks every expected value with the
destination locks held. For files refs it also holds `packed-refs.lock`. For
reftable the stack holds `tables.list.lock`. Cancellation and ref conflict
before publication discard private files. The complete pack file goes into
place and is synced first. New shallow boundaries become visible before
the pack index, while previous boundaries remain in place until the newly
available parent closure is indexed. A boundary file may briefly include an
unreferenced object ID that has yet to become visible. A retry advertises only
boundaries whose objects are available. References are published after the
pack and shallow metadata. A newly cloned repository
is assembled privately and renamed into place as one directory.

An unfiltered, complete local clone may copy a single pack and its index
from anchored handles. Its private pack passes the same digest, object
identity, connectivity and advertised-ref checks before the index and
references publish. For `file://`, the verified pack must match the selected
object closure. The clone directory rename remains the first visibility of
the copied repository at its destination.

| Interruption | State visible to another process |
| --- | --- |
| Validation fails, prepublication cancellation, ref CAS fails, or a lock is held | Previous objects and refs. Handled failures remove their private files and owned locks. |
| Process terminates before index publication | Ref values remain old. A private directory, an unindexed pack, added boundaries for unreferenced objects, or owned locks can remain. |
| Process terminates after index publication | The complete pack is available. Each files ref is wholly old or new. A reftable batch becomes visible through one list rename. |
| Failure after publication begins | The error can accompany a complete unreferenced pack or a partially published files-ref batch. The operation leaves previously published files in place. |

Objects precede ref visibility, as in [ADR-0003](0003-local-write-lifecycle.md). The files-ref backend uses one
rename per ref. Abrupt termination cannot clean up files or locks left by its
process. Recovery follows the existing lock ownership rules in ADR-0003 and
[ADR-0004](0004-anchored-filesystem-access.md). Cancellation is checked during
reads, validation and before the first public effect. A cancelled push whose
request reached the server may already have changed remote state. The client
requires one status for each transmitted update before applying any local
tracking changes. An incomplete report is a protocol failure even if it ends
with a flush. A complete report can mix accepted and rejected updates. Only
acknowledged local tracking updates are eligible for publication.

## Verification scope

The standalone Lean model specifies the dial, packet length, publication,
shallow cutover, lease and delta base preconditions. The selected Anneal unit targets the scalar ASCII hex digit
and URL-byte classifiers over every byte value. Rust enforces the remaining
parsing and protocol state transitions, and C Git loopback tests exercise the
observable protocol and storage boundary. These proofs do not model TLS,
SSH cryptography, the host filesystem or network I/O.
