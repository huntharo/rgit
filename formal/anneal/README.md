# rgit-kernel MIR verification

The selected unit uses Anneal MIR Profile v2 on `x86_64-unknown-linux-gnu`.
It proves these thirteen properties for all 256 inputs to each byte function.
Each call returns the specified value with caller memory unchanged.

| Root | Return property |
| --- | --- |
| `commit_graph::last_edge` | Bytes at or above 128 terminate a commit's extra-parent list. |
| `dag::reached_from_both` | Exactly the bytes with residue three modulo four mark reachability from both tips. |
| `merge::binary_byte` | NUL is the only byte that marks a blob prefix as binary. |
| `merge::select_entry` | The three equality bits select ours, theirs, or divergent-entry processing. |
| `oid::hex_byte` | The byte's base-16 digits select its two lowercase ASCII characters. |
| `pktline::hex_digit` | ASCII hexadecimal digits decode to their numerical value. All other bytes return the invalid sentinel. |
| `sshsig::version_byte` | Only one is accepted as the last byte of the version field. |
| `sshsig::padding_bits` | A sextet before one base64 padding character has its two low bits clear. |
| `transport::url_byte_allowed` | Visible ASCII other than backslash is allowed. |
| `path::fold_ascii` | ASCII capitals become lowercase. All other bytes are preserved. |
| `refname::forbidden_byte` | The result identifies exactly ASCII controls, space, and the punctuation forbidden anywhere in a Git ref. |
| `reftable::varint_continues` | The upper half of the byte alphabet carries the continuation flag. |
| `reftable::varint_digit` | Each byte contributes its residue modulo 128 to the decoded digit. |

The specification admits every valid input without additional caller
preconditions. The proof runs Anneal's symbolic executor over the captured
bodies. Lean kernel reduction checks its return and value obligations at each
byte, and the bundled soundness theorem establishes the corresponding MIR
behavior. The full validators, codecs, DAG traversal, write planner and I/O
lifecycle are outside this selected unit. Merge's entry-mode reconciliation,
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
  --receipt-out target/anneal-receipts/kernel.json
cargo anneal inspect target/anneal-receipts/kernel.json
python3 formal/anneal/check_mutations.py \
  --receipt-out target/anneal-receipts/dag-mutant.json
```

The mutation gate changes the extra-parent marker, two-tip bit predicate and the varint digit mask
in separate temporary copies of the Rust sources. Each runs against the original
Lean specification and proof and must exit 1 with an untainted Receipt v3 proof
failure without a resource-limit reason. The Reftable receipt is written next
to the DAG receipt as `reftable-mutant.json`.
