# rgit-kernel MIR verification

The selected unit uses Anneal MIR Profile v2 on `x86_64-unknown-linux-gnu`.
It states these 41 properties for all 256 inputs to each byte function.
Each call returns the specified value with caller memory unchanged.

| Root | Return property |
| --- | --- |
| `bundle::capability_delimiter` | Equals is the capability key/value separator. |
| `bundle::capability_key_byte` | Capability keys admit lowercase ASCII letters and hyphen. |
| `bundle::capability_value_byte` | Capability values admit visible ASCII bytes. |
| `commit_graph::last_edge` | Bytes at or above 128 terminate a commit's extra-parent list. |
| `config::key_first_byte` | Config variable names start with an ASCII letter. |
| `config::key_name_byte` | Config variable names admit ASCII alphanumerics and hyphen. |
| `config::section_name_byte` | Section header names admit ASCII alphanumerics, hyphen and the legacy subsection dot. |
| `dag::reached_from_both` | Exactly the bytes with residue three modulo four mark reachability from both tips. |
| `index::assume_valid_flag` | Bit 7 of the high entry flags byte marks assume-valid. |
| `index::extended_flag` | Bit 6 of the high flags byte announces extended flags. |
| `index::stage_from_flags` | Bits 5 and 4 of the high flags byte encode the stage. |
| `merge::binary_byte` | NUL is the only byte that marks a blob prefix as binary. |
| `merge::select_entry` | The three equality bits select ours, theirs, or divergent-entry processing. |
| `object::header_size_digit` | Loose object headers declare their size with ASCII decimal digits. |
| `object::identity_forbidden_byte` | NUL, line feed and angle brackets cannot appear in an identity name or email. |
| `object::reflog_message_byte` | Reflog messages keep every byte except NUL and the four collapsed whitespace bytes. |
| `oid::hex_byte` | The byte's base-16 digits select its two lowercase ASCII characters. |
| `pack::entry_type` | Bits 4–6 give the packed object type. |
| `pack::size_nibble` | The low four bits give the first packed size digit. |
| `pack::varint_continues` | The high bit marks another size or offset byte. |
| `pack::varint_digit` | Each size or OFS_DELTA offset byte contributes its low seven bits. |
| `pktline::hex_digit` | ASCII hexadecimal digits decode to their numerical value. All other bytes return the invalid sentinel. |
| `sshsig::version_byte` | Only one is accepted as the last byte of the version field. |
| `sshsig::padding_bits` | A sextet before one base64 padding character has its two low bits clear. |
| `ssh_argv::name_byte` | Host and user atoms admit only ASCII alphanumerics, hyphen, dot and underscore. |
| `ssh_argv::first_byte_allowed` | Only hyphen is forbidden at the start. |
| `ssh_argv::path_byte` | Repository paths exclude ASCII control bytes and DEL. |
| `ssh_argv::quote_byte` | Only apostrophes need escaping in a single-quoted POSIX shell word. |
| `transport::capability_key_byte` | Capability names admit ASCII letters, digits, hyphen and underscore. |
| `transport::server_option_byte` | NUL and line feed are excluded from opaque option values. |
| `transport::shallow_revision_byte` | ASCII space, controls and DEL are excluded from exclusion tokens. |
| `transport::url_byte_allowed` | Visible ASCII other than backslash is allowed. |
| `path::fold_ascii` | ASCII capitals become lowercase. All other bytes are preserved. |
| `refname::forbidden_byte` | The result identifies exactly ASCII controls, space, and the punctuation forbidden anywhere in a Git ref. |
| `reftable::varint_continues` | The upper half of the byte alphabet carries the continuation flag. |
| `reftable::varint_digit` | Each byte contributes its residue modulo 128 to the decoded digit. |
| `resolve_undo::field_terminator` | NUL terminates each path or mode field. |
| `resolve_undo::mode_digit` | Only ASCII octal digits occur in a mode. |
| `tree::mode_separator` | ASCII space separates the mode from the name. |
| `tree::name_terminator` | NUL separates the name from the binary object ID. |
| `write_plan::needs_head_lock` | Either the reflog or required HEAD-target match option requires the HEAD lock for a named ref. |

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

The mutation gate includes 40 mutations across all 19 non-root kernel modules.
Each mutant changes one selected predicate in a separate temporary copy. The
verifier runs each copy against the same Lean specification and proof. The gate
requires exit 1 with an untainted Receipt v3 proof failure unrelated to resource
limits. The command `python3 formal/anneal/check_mutations.py
--dry-run` checks root order, proof structure and mutation sites locally.
