# rgit-kernel MIR verification

The selected unit uses Anneal MIR Profile v2 on `x86_64-unknown-linux-gnu`.
The 78 roots comprise 60 byte functions and eighteen arithmetic routines over unrestricted u64 inputs.
Each call returns the specified value with caller memory unchanged.

| Root | Return property |
| --- | --- |
| `bundle::capability_delimiter` | Equals is the capability key/value separator. |
| `bundle::capability_key_byte` | Capability keys admit lowercase ASCII letters and hyphen. |
| `bundle::capability_value_byte` | Capability values admit visible ASCII bytes. |
| `commit_graph::checked_chunk_span` | Return the width of a contiguous, bounded chunk, including zero for an empty chunk. All ones denotes failure. |
| `commit_graph::checked_corrected_date` | Return the earliest date satisfying the commit timestamp and strict parent ordering, or zero on overflow. |
| `commit_graph::checked_layer_end` | Return the global layer end below the no-parent sentinel, or zero on overflow. |
| `commit_graph::clamp_level` | Clamp a topological level to the supplied saturation value. |
| `commit_graph::direct_parent` | Direct parent positions start below byte 0x70. |
| `commit_graph::index_high` | Clear the flag in the high byte of a 31-bit index. |
| `commit_graph::last_edge` | Bytes at or above 128 terminate a commit's extra-parent list. |
| `commit_graph::select_offset` | Select the inline offset below 2³¹, otherwise the 64-bit overflow value. |
| `commit_graph::time_high` | The low two bits of the generation word supply the high bits of the timestamp. |
| `config::key_first_byte` | Config variable names start with an ASCII letter. |
| `config::key_name_byte` | Config variable names admit ASCII alphanumerics and hyphen. |
| `config::section_name_byte` | Section header names admit ASCII alphanumerics, hyphen and the legacy subsection dot. |
| `dag::covered` | Bit 2 marks ancestors covered by a nearer common ancestor. |
| `dag::reached_from_both` | Exactly the bytes with residue three modulo four mark reachability from both tips. |
| `index::assume_valid_flag` | Bit 7 of the high entry flags byte marks assume-valid. |
| `index::checked_entry_span` | Return the first multiple of eight strictly above the fixed and path lengths combined, or zero on overflow. |
| `index::extended_flag` | Bit 6 of the high flags byte announces extended flags. |
| `index::optional_extension` | An optional extension signature starts with an ASCII uppercase letter. |
| `index::stage_from_flags` | Bits 5 and 4 of the high flags byte encode the stage. |
| `merge::binary_byte` | NUL is the only byte that marks a blob prefix as binary. |
| `merge::select_entry` | The three equality bits select ours, theirs, or divergent-entry processing. |
| `merge::space_byte` | Whitespace is space or a byte from tab through carriage return, including vertical tab. |
| `object::header_size_digit` | Loose object headers declare their size with ASCII decimal digits. |
| `object::identity_forbidden_byte` | NUL, line feed and angle brackets cannot appear in an identity name or email. |
| `object::reflog_message_byte` | Reflog messages keep every byte except NUL and the four collapsed whitespace bytes. |
| `oid::checked_decimal_step` | Append a decimal size digit, returning zero for an invalid digit or overflow. |
| `oid::hex_byte` | The byte's base-16 digits select its two lowercase ASCII characters. |
| `oid::hex_digit` | Decimal digits and lowercase a–f decode to 0–15. Other bytes return 255. |
| `pack::checked_delta_base` | Given two u64 inputs, return the earlier position whose sum with the positive distance equals the current offset and which lies at or after byte 12. Return zero if none exists. |
| `pack::checked_offset_digit` | Return the incremented prefix times 128 plus the low seven bits, or zero if the mathematical result exceeds u64. |
| `pack::checked_size_digit` | Return the exact shifted seven-bit contribution, or all ones for an invalid shift or loss of high bits. |
| `pack::delta::checked_copy_span` | Return a copy size if it fits in the already checked base suffix; zero rejects a nonempty copy. |
| `pack::delta::insert_opcode` | Admit exactly literal opcodes 1 through 127. |
| `pack::plan::checked_commit_savings` | Return full minus delta length when profitable, otherwise zero, without underflow. |
| `pack::plan::checked_cross_path_slack` | Return parent depth plus subtree height plus one if it fits in a byte, otherwise zero. |
| `pack::plan::checked_window_bound` | Return the lesser of the window and n - 1; the caller first checks n > 1. |
| `pack::plan::emit_kind_slot` | Map Blob/Tree/Commit/Tag discriminants to slots 3/2/0/1; every byte maps below four. |
| `pack::plan::is_valid_version_char` | Admit ASCII alphanumerics and dot, hyphen, underscore and plus. |
| `pack::entry_type` | Bits 4–6 give the packed object type. |
| `pack::size_nibble` | The low four bits give the first packed size digit. |
| `pack::valid_size_shift` | Only shifts below 64 can place a digit in a 64-bit size. |
| `pack::varint_continues` | The high bit marks another size or offset byte. |
| `pack::varint_digit` | Each size or OFS_DELTA offset byte contributes its low seven bits. |
| `pktline::checked_length` | Assemble four decoded digits in wire order. Preserve control codes and data lengths through 65520. Return 3 for invalid lengths and all ones for invalid digits. |
| `pktline::hex_digit` | ASCII hexadecimal digits decode to their numerical value. All other bytes return the invalid sentinel. |
| `sshsig::double_padding_bits` | A sextet before two base64 padding characters has four zero low bits. |
| `sshsig::padding_bits` | A sextet before one base64 padding character has its two low bits clear. |
| `sshsig::version_byte` | Only one is accepted as the last byte of the version field. |
| `ssh_argv::name_byte` | Host and user atoms admit only ASCII alphanumerics, hyphen, dot and underscore. |
| `ssh_argv::first_byte_allowed` | Only hyphen is forbidden at the start. |
| `ssh_argv::path_byte` | Repository paths exclude ASCII control bytes and DEL. |
| `ssh_argv::quote_byte` | Only apostrophes need escaping in a single-quoted POSIX shell word. |
| `transport::capability_key_byte` | Capability names admit ASCII letters, digits, hyphen and underscore. |
| `transport::push_scheme` | Only HTTP, HTTPS and SSH scheme tags permit pushes. |
| `transport::server_option_byte` | NUL and line feed are excluded from opaque option values. |
| `transport::shallow_revision_byte` | ASCII space, controls and DEL are excluded from exclusion tokens. |
| `transport::url_byte_allowed` | Visible ASCII other than backslash is allowed. |
| `path::fold_ascii` | ASCII capitals become lowercase. All other bytes are preserved. |
| `path::forbidden_component_byte` | NUL, slash, colon and backslash are forbidden anywhere in a component. |
| `refname::forbidden_byte` | The result identifies exactly ASCII controls, space, and the punctuation forbidden anywhere in a Git ref. |
| `refname::leading_dot` | A dot at the start of a ref component is forbidden. |
| `reftable::checked_continuation` | Add a seven-bit digit to the accumulator, increment and multiply by 128. Return zero for an invalid digit or overflow. |
| `reftable::checked_restart_bytes` | A nonzero u16 restart count needs three bytes per offset and two count bytes. Return the trailer width only if space remains for a record, otherwise zero. |
| `reftable::value_tag` | The low three bits of the encoded key suffix carry the record value tag. |
| `reftable::varint_continues` | The upper half of the byte alphabet carries the continuation flag. |
| `reftable::varint_digit` | Each byte contributes its residue modulo 128 to the decoded digit. |
| `resolve_undo::field_terminator` | NUL terminates each path or mode field. |
| `resolve_undo::mode_digit` | Only ASCII octal digits occur in a mode. |
| `tree::checked_entry_len` | Add the fixed fields, name, space and NUL, or return zero on overflow. |
| `tree::mode_separator` | ASCII space separates the mode from the name. |
| `tree::name_terminator` | NUL separates the name from the binary object ID. |
| `tree::sort_suffix` | Directory names sort with a trailing slash, all other names with NUL. |
| `tree::user_executable` | The low bit of the ASCII owner permission digit selects executable files. |
| `write_plan::needs_head_lock` | Either the reflog or required HEAD-target match option requires the HEAD lock for a named ref. |
| `write_plan::requires_head_match` | Bit 1 requires a HEAD target match independently of reflog bit 0. |

The specification admits every valid input without additional caller
preconditions. The proof runs Anneal's symbolic executor over the captured
bodies. Lean kernel reduction checks its return and value obligations at each
byte, and the bundled soundness theorem establishes the corresponding MIR
behavior.

For `pack::checked_delta_base`, `checkDeltaTree` follows the captured
branches for all 18 combinations of three facts. The distance is zero or
positive, its comparison with the offset has three outcomes, and the
mathematical difference compares with byte 12 in three ways. Some combinations
are unreachable. `checkDeltaTree_sound` maps every u64 pair to one of these
regions and proves that acceptance implies the concrete `checkTree` result
for the unbounded specification. It checks each value obligation along the
path, including temporary copies, and requires a non-underflowing subtraction
for both `Sub` and `SubUnchecked`. Comparison operands can be reversed and
all six integer comparisons are supported on the three pairs.

The eighteen arithmetic proofs use `checkRegion` to follow the symbolic
tree for each combination of comparison outcomes. Each `WordModel`
identifies intermediate words, comparison ranks and the expected return.
`Models` requires a proof that these agree with concrete evaluation,
including width bounds. `checkRegion_sound` accepts an argument list.
`wordFunction` and `fourWordFunction` connect the checks to the same
return and memory claim as the byte proofs. The digit and field models
share `readArithmetic`, which checks symbolic operands recursively.

For `pack::checked_offset_digit` (REQ-ANNEAL-701), `checkOffsetTree`
compares the prefix with 2^57 − 1. All 128 payloads fit below this
threshold. Even a zero payload overflows at or above it. Zero is outside
the range of successful results, which starts at 128.

For `pack::checked_size_digit` (REQ-ANNEAL-700), `checkSizeTree` covers
nine combinations of the shift comparison with 64 and the payload
comparison with the shifted maximum. The machine masks shift counts.
The proof requires rejection at 64 and above, including for a zero
payload. Below 64 it proves the comparison equivalent to the mathematical
product fitting in a word. A shifted seven-bit digit cannot equal the
all-ones sentinel. Both digit proofs quantify over two unrestricted u64
inputs and derive the payload by reduction modulo 128.

For `pktline::checked_length` (REQ-ANNEAL-710), the bitwise union of
four digits is below 16 exactly when every digit is below 16. Only in
that case can a weighted sum represent a packet. The proof relates this
sum to repeated base-16 accumulation, including the reserved code 3.
Nine regions cover the digit and frame bounds. The existing `hex_digit`
proof covers ASCII conversion. Rust oracles check the composition,
including invalid hex precedence and conversion to typed controls.

For `reftable::checked_restart_bytes` (REQ-ANNEAL-711), 27 regions
cover count positivity, count width and remaining space. A valid count
keeps the multiplication and addition exact. The available region starts
after the optional file header and the four-byte block header. Rust tests
cover the caller's slicing, record decoding and restart positions.

For `index::checked_entry_span` (REQ-ANNEAL-720) and
`reftable::checked_continuation` (REQ-ANNEAL-721), `checkSumTree` covers
nine combinations of two comparisons. The first bounds one operand
before subtraction. The second checks that the other operand fits
in the remaining space. The shared proof handles both subtraction
forms and either comparison direction.

An index entry needs a NUL even when the path ends on an eight-byte
boundary. The largest unpadded size is 2^64 − 9. The proof equates
rounding down and adding eight with rounding up after adding the NUL.
Rust tests supply the fixed widths for each hash and flags layout.

A reftable continuation accepts digits through 127 and sums through
2^57 − 2. The bias and multiplication then leave seven zero bits for
the next digit. Rust tests cover the terminal byte, consumed length
and overflow before truncation.

For REQ-DAG-886, `checkLayerEndTree` proves the base and remaining-space
guards before adding the split-layer length. `checkClampLevelTree` compares
the level with its supplied ceiling. `checkSelectOffsetTree` splits on
2³¹ to select the inline word or the supplied GDO2 value. The latter
assumes no bound on either input. Chunk indexing remains a reader check.
Each arithmetic root has three independent negative mutations. Exhaustive
byte certificates cover the direct parent cutoff and the index mask.

For `commit_graph::checked_chunk_span` (REQ-ANNEAL-730), 27 regions
compare the offset with the cursor, the next offset and the body limit
in sequence. The proof admits subtraction only on nondecreasing offsets
and shows that the width reconstructs the next offset exactly. All ones
is reserved because actual chunks start after the table.

For `commit_graph::checked_corrected_date` (REQ-ANNEAL-731), nine regions
cover parent successor overflow and the timestamp floor. The proof
relates the machine successor to the unbounded maximum. A virtual
parent date of zero makes the earliest root date one. Both the kernel
decoder and the core split-chain reader use these checks.

For `oid::checked_decimal_step` (REQ-ANNEAL-740), 27 regions compare
the digit with 9 and 5 and the prefix with ⌊(2^64 − 1) / 10⌋. Only
the last prefix needs the tighter digit bound. The parser checks ASCII
and leading zeros, so zero is valid only for the first digit of an
empty payload. It checks native size after each step.

For `tree::checked_entry_len` (REQ-ANNEAL-741), `checkSumTree` reserves
two bytes for the space and NUL. The nine regions prove the remaining
mode, ID and name lengths fit before either addition. The encoder supplies
the mode and ID widths and checks the running total separately.

The scalar Rust routines use expression branches to avoid intermediate unit
assignments and enum discriminants. The pinned V2 symbolic executor rejects
`Rvalue.discriminant`, so the typed adapters remain separate Rust test
obligations. These include the OR with the prior size accumulator and the
translation of each sentinel to its pack error. The existing byte shift
predicate cross-checks accepted shifts in debug builds. Unsupported
expressions, calls and cuts cannot produce a passing certificate.
The fourteen arithmetic soundness theorems use only `propext` and
`Quot.sound`. Split negated conjunctions with explicit decidability
before invoking `omega` to keep `Classical.choice` out of these proofs.

The full validators, codecs, DAG traversal, write planner and I/O
lifecycle are outside this selected unit. The scheme and tree mode inputs
are Rust discriminants. Kernel tests also exercise the typed callers to
check the mapping to those bytes. Merge's entry-mode reconciliation,
line alignment, conflict rendering, and filesystem recovery are exercised
by model theorems, kernel tests and native C Git oracles. Cargo tests cover the kernel modules
and compare the format and ref behavior with C Git's public commands.

On Ubuntu 24.04 x86-64, run the same sequence as the workflow.

```sh
rustup toolchain install 1.100.1 --profile minimal
cargo +1.100.1 install --locked --version '=0.2.0-alpha.16' cargo-anneal
cargo anneal setup --clear-old
mkdir -p target/anneal-receipts
cargo anneal verify --request formal/anneal/request.json \
  --receipt-out target/anneal-receipts/kernel.json --artifacts target/anneal-artifacts
cargo anneal inspect target/anneal-receipts/kernel.json \
  --verify-artifacts target/anneal-artifacts --require-exact-artifacts \
  --unknown-fields deny --require-untainted --require-containment \
  --require-kernel-replay 1 --allowed-axioms Quot.sound,propext
python3 formal/anneal/check_receipt.py target/anneal-receipts/kernel.json
python3 formal/anneal/check_mutations.py \
  --receipt-out target/anneal-receipts/dag-mutant.json
```

The mutation gate includes 121 mutations, at least one per root including nested pack modules.
Each mutant changes one selected routine in a separate temporary copy. The
verifier runs each copy against the same Lean specification and proof. The gate
requires exit 1 with an untainted Receipt v3 audit failure at the exact
certificate line and with the expected root diagnostic. The delta mutations
exclude byte 12, admit self-reference or allow a wrapping subtraction.
The offset mutations change the bias, radix or first overflowing prefix.
The size mutations accept shift 64, reject the last fitting payload or
reverse the shift. Packet mutations omit the last digit check, change a
place value or reject the maximum. Restart mutations admit an empty
table, reject the maximum count, widen offsets or consume all record
space. Index mutations remove the fixed-length guard, reject the last
fit, change alignment or drop the terminator. Continuation mutations
admit digit 128, reject the last fit, omit the bias or halve the radix.
Chunk mutations allow a gap, reject empty chunks, permit subtraction
underflow, reject a chunk ending at the body limit or add the offsets.
Date mutations allow successor overflow, omit the increment or choose
the earlier date. Decimal mutations admit digit 10, relax the last
prefix guard, reject the maximum or change the radix. Tree mutations
drop the fixed-field guard, reject the last fit, ignore fixed bytes in
the name budget, omit a delimiter or test owner write instead of execute.
Each boundary check requires successful symbolic
execution and tests concrete witnesses independently of branch layout.
Run `python3 formal/anneal/check_mutations.py --dry-run` to check root
order, proof structure and mutation sites locally.
Use `--shard 1/8` through `--shard 8/8` to select the same partitions as CI.

## Pack planner and delta proof boundary

The [pack verification audit](../../docs/pack-verification-audit.md) records
the independent Rust regressions and scoped mutation results.

`REQ-PACK-PLAN-*` and `REQ-PACK-DELTA-*` distinguish standalone forest and
framing theorems from these scalar MIR claims. The delta header loop reuses
`pack::checked_size_digit` and `pack::valid_size_shift`; no duplicate positional
arithmetic is introduced. `checked_copy_span` receives the suffix length only
after the caller checks the offset. The two dimensions therefore establish
`offset + size <= base_len` without overflowing an addition.

The Stage-4 scalar checks byte representability. Its caller still checks the
root residual role cap and global depth limit, while canonical rank makes
cycles impossible. The standalone descendant theorem requires a valid input
subtree and a residual cap for every descendant; a saturated subtraction on
an invalid subtree is not that certificate. Forest traversals, operand-byte
parsing, enum adapters, allocation effects, saturated pair-count products and
commit savings thresholds remain Rust MBT/DST and boundary-test obligations.
The MIR claims do not verify these whole loops or filesystem effects.
