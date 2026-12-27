module
prelude
public import Trusted.MirSemantics

@[expose] public section

namespace Specs

open Trusted.MirAst Trusted.MirSemantics

def byte (n : Nat) : Val := .scalar ⟨.i8, false, BitVec.ofNat 128 n⟩

/-- The first equals sign separates the capability name from its value. -/
def bundleDelimiter (n : Nat) : Val := .bool (n == 61)

/-- Bundle capability names use lowercase ASCII letters and hyphen. -/
def bundleKeyByte (n : Nat) : Val :=
  .bool (n == 45 || decide (97 ≤ n ∧ n ≤ 122))

/-- Capability values use the visible ASCII alphabet, without space or DEL. -/
def bundleValueByte (n : Nat) : Val := .bool (decide (33 ≤ n ∧ n ≤ 126))

/-- Section header names admit ASCII alphanumerics, hyphen and the legacy subsection dot. -/
def configSectionNameByte (n : Nat) : Val :=
  .bool (decide ((48 ≤ n ∧ n ≤ 57) ∨ (65 ≤ n ∧ n ≤ 90) ∨ (97 ≤ n ∧ n ≤ 122) ∨ n = 45 ∨ n = 46))

/-- A config variable name starts with an ASCII letter. -/
def configKeyFirstByte (n : Nat) : Val :=
  .bool (decide ((65 ≤ n ∧ n ≤ 90) ∨ (97 ≤ n ∧ n ≤ 122)))

/-- Config variable names admit ASCII alphanumerics and hyphen. -/
def configKeyNameByte (n : Nat) : Val :=
  .bool (decide ((48 ≤ n ∧ n ≤ 57) ∨ (65 ≤ n ∧ n ≤ 90) ∨ (97 ≤ n ∧ n ≤ 122) ∨ n = 45))

/-- A loose object header declares its payload size in ASCII decimal. -/
def objectSizeDigit (n : Nat) : Val := .bool (decide (48 ≤ n ∧ n ≤ 57))

/-- NUL, line feed and the angle brackets would delimit or end an identity field. -/
def identityForbidden (n : Nat) : Val := .bool ([0, 10, 60, 62].contains n)

/-- NUL ends a reflog message, and space, tab, line feed and carriage return collapse. -/
def reflogMessageByte (n : Nat) : Val := .bool (!([0, 9, 10, 13, 32].contains n))

/-- The upper half of the byte alphabet marks the final octopus parent. -/
def terminalEdge (n : Nat) : Val := .bool (decide (128 ≤ n))

/-- Two reachability flags are present exactly when the residue mod four is three. -/
def bothTips (n : Nat) : Val := .bool (n % 4 == 3)

/-- The two positions of a byte in base 16 select digits from the lowercase alphabet. -/
def hex (n : Nat) : Val :=
  let alphabet := [48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 97, 98, 99, 100, 101, 102]
  .array [byte (alphabet[n / 16]?.getD 0), byte (alphabet[n % 16]?.getD 0)]

/-- Pair each ASCII uppercase letter with its lowercase counterpart. -/
def lower (n : Nat) : Val :=
  byte (if 65 ≤ n ∧ n ≤ 90 then n + 32 else n)

/-- Git forbids the ASCII control characters, space and seven punctuation bytes. -/
def forbidden (n : Nat) : Val :=
  .bool (decide (n < 33) || [42, 58, 63, 91, 92, 94, 126, 127].contains n)

/-- The upper half of the byte alphabet carries the continuation flag. -/
def continuation (n : Nat) : Val := .bool (decide (128 ≤ n))

/-- A continuation and a terminal byte contribute the same base-128 digit
when they differ only in their most significant bit. -/
def base128Digit (n : Nat) : Val := byte (n % 128)

/-- Pkt-line accepts the ASCII decimal and both case variants of the hexadecimal alphabet. -/
def packetDigit (n : Nat) : Val :=
  byte (if 48 ≤ n ∧ n ≤ 57 then n - 48 else
    if 65 ≤ n ∧ n ≤ 70 then n - 55 else
    if 97 ≤ n ∧ n ≤ 102 then n - 87 else 255)

/-- Only version one is admitted after the three zero version bytes. -/
def sshsigVersion (n : Nat) : Val := .bool (n == 1)

/-- A sextet followed by one padding character has two unused zero bits. -/
def sshsigPadding (n : Nat) : Val := .bool (n % 4 == 0)

/-- A URL byte is visible ASCII with backslash excluded. -/
def capabilityKeyByte (n : Nat) : Val :=
  .bool (decide ((65 ≤ n ∧ n ≤ 90) ∨ (97 ≤ n ∧ n ≤ 122) ∨
    (48 ≤ n ∧ n ≤ 57) ∨ n = 45 ∨ n = 95))

def serverOptionByte (n : Nat) : Val := .bool (decide (n ≠ 0 ∧ n ≠ 10))

def shallowRevisionByte (n : Nat) : Val := .bool (decide (32 < n ∧ n ≠ 127))

def urlByte (n : Nat) : Val := .bool (decide (32 < n ∧ n < 127 ∧ n ≠ 92))

def sshNameByte (n : Nat) : Val :=
  .bool ([45, 46, 95].contains n || decide (48 ≤ n ∧ n ≤ 57 ∨ 65 ≤ n ∧ n ≤ 90 ∨ 97 ≤ n ∧ n ≤ 122))

def sshFirstByte (n : Nat) : Val := .bool (n != 45)

def sshPathByte (n : Nat) : Val := .bool (decide (32 ≤ n ∧ n ≠ 127))

def sshQuoteByte (n : Nat) : Val := .bool (n == 39)

/-- Only the NUL byte marks a blob's inspected prefix as binary. -/
def mergeBinary (n : Nat) : Val := .bool (n == 0)

/-- Equal sides or an unchanged incoming side prefer ours. An unchanged
current side prefers theirs. A zero relation mask requires conflict handling. -/
def mergeChoice (n : Nat) : Val :=
  byte (if [1, 3, 4, 5, 7].contains (n % 8) then 0
    else if [2, 6].contains (n % 8) then 1 else 2)

def packType (n : Nat) : Val := byte ((n / 16) % 8)

def packSizeNibble (n : Nat) : Val := byte (n % 16)

def packContinues (n : Nat) : Val := .bool (decide (128 ≤ n))

def packDigit (n : Nat) : Val := byte (n % 128)

/-- The top bit of the high flags byte marks an assume-valid entry. -/
def indexAssumeValid (n : Nat) : Val := .bool (decide (128 ≤ n))

/-- Each high-byte half uses its upper 64 values for the extended flag. -/
def indexExtended (n : Nat) : Val := .bool (decide (64 ≤ n % 128))

/-- The stage occupies the two bits above the high nibble of the name length. -/
def indexStage (n : Nat) : Val := byte ((n / 16) % 4)

def resolveUndoTerminator (n : Nat) : Val := .bool (n == 0)

def resolveUndoModeDigit (n : Nat) : Val := .bool (decide (48 ≤ n ∧ n ≤ 55))

def treeModeSeparator (n : Nat) : Val := .bool (n == 32)

def treeNameTerminator (n : Nat) : Val := .bool (n == 0)

/-- A named ref requires HEAD locked when either of the two options is enabled. -/
def writeNeedsHeadLock (n : Nat) : Val := .bool (n % 4 != 0)

def timeHigh (n : Nat) : Val := byte (n % 4)

def dagCovered (n : Nat) : Val := .bool (decide (4 ≤ n % 8))

def optionalExtension (n : Nat) : Val := .bool (decide (65 ≤ n ∧ n ≤ 90))

def mergeSpace (n : Nat) : Val := .bool ([9, 10, 11, 12, 13, 32].contains n)

def oidDigit (n : Nat) : Val :=
  byte (if 48 ≤ n ∧ n ≤ 57 then n - 48 else
    if 97 ≤ n ∧ n ≤ 102 then n - 87 else 255)

def validSizeShift (n : Nat) : Val := .bool (decide (n < 64))

def forbiddenComponent (n : Nat) : Val := .bool ([0, 47, 58, 92].contains n)

def leadingDot (n : Nat) : Val := .bool (n == 46)

def valueTag (n : Nat) : Val := byte (n % 8)

def doublePadding (n : Nat) : Val := .bool (n % 16 == 0)

def pushScheme (n : Nat) : Val := .bool ([0, 1, 2].contains n)

def sortSuffix (n : Nat) : Val := byte (if n = 0 then 47 else 0)

def userExecutable (n : Nat) : Val := .bool (decide (n % 2 = 1))

def requiresHeadMatch (n : Nat) : Val := .bool (decide (2 ≤ n % 4))

/-- The call reaches the specified return, and every terminal outcome equals it. -/
noncomputable def returns (p : Program) (q : Query) (value : Val) : Prop :=
  let outcome := TerminalOut.returned ⟨value, q.callerMem⟩
  BehaviorV2 p q outcome ∧ SatisfiesPostV2 p q (fun out => out = outcome)

/-- For every valid scalar input, return the specified value and leave caller memory intact. -/
noncomputable def returnsByteFunction (p : Program) (identity : String) (result : Nat → Val) : Prop :=
  ∃ (id : Nat) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies id = some body ∧
    body.identity = identity ∧
    ∀ q : Query, ValidEntryArgsV2 body q →
      ∃ n : Nat, n < 256 ∧ q.args = [byte n] ∧
        returns (entryProgForBody p id) q (result n)

def word (n : Nat) : Val := .scalar ⟨.i64, false, BitVec.ofNat 128 n⟩

/-- Append a decimal digit using the mathematical size. Zero also represents
the empty payload when both arguments are zero. -/
def decimalStep (base digit : Nat) : Val :=
  word (if digit < 10 ∧ 10 * base + digit < 2^64 then 10 * base + digit else 0)

/-- Mode and ID bytes, space, name and NUL must all fit in one word. -/
def treeEntryLen (fixed name : Nat) : Val :=
  let size := fixed + 1 + name + 1
  word (if size < 2^64 then size else 0)

/-- A valid distance identifies a strictly earlier position in the record area.
The sum is mathematical, so this condition cannot wrap. -/
def deltaBase (offset distance : Nat) : Val :=
  word (if 0 < distance ∧ 12 + distance ≤ offset then offset - distance else 0)

/-- The biased continuation in mathematical base 128. Zero means overflow. -/
def offsetDigit (distance raw : Nat) : Val :=
  let next := 128 * distance + 128 + raw % 128
  word (if next < 2^64 then next else 0)

/-- A seven-bit payload contributes its exact positional value or the
all-ones sentinel. Even a zero payload requires an in-range position. -/
def sizeDigit (shift raw : Nat) : Val :=
  word (if shift < 64 ∧ raw % 128 * 2^shift < 2^64 then raw % 128 * 2^shift else 2^64 - 1)

/-- Four decoded digits, most significant first. Invalid hex has priority.
Controls keep their wire codes. Three denotes any invalid frame length. -/
def packetLength (a b c d : Nat) : Val :=
  let n := ((a * 16 + b) * 16 + c) * 16 + d
  word (if a < 16 ∧ b < 16 ∧ c < 16 ∧ d < 16 then
          if n ≤ 2 ∨ (4 ≤ n ∧ n ≤ 65520) then n else 3
        else 2^64 - 1)

/-- The two-byte count must describe at least one 24-bit offset and
leave space for a record in the region following the block header. -/
def restartBytes (available count : Nat) : Val :=
  word (if 1 ≤ count ∧ count < 2^16 ∧ 3 * count + 3 ≤ available
        then 2 + 3 * count else 0)

/-- Include the mandatory terminator, then round up to a whole number
of eight-byte units. Zero indicates a span outside the word range. -/
def entrySpan (fixed path : Nat) : Val :=
  let span := ((fixed + path + 1 + 7) / 8) * 8
  word (if span < 2^64 then span else 0)

/-- A continuation contributes one seven-bit digit and a bias of one
before advancing by one base-128 place. Zero is reserved for failure. -/
def continuationValue (digit value : Nat) : Val :=
  let next := 128 * (value + digit + 1)
  word (if digit < 128 ∧ next < 2^64 then next else 0)

/-- A chunk must start at the cursor. Its width must reconstruct the
following offset exactly and fit in the body. All ones is reserved. -/
def chunkSpan (cursor start stop limit : Nat) : Val :=
  let width := stop - cursor
  word (if start = cursor ∧ cursor + width = stop ∧ cursor + width ≤ limit ∧ width < 2^64 - 1
        then width else 2^64 - 1)

/-- Least representable date satisfying both the commit timestamp floor
and strict parent ordering. Zero denotes an impossible successor. -/
def correctedDate (parent time : Nat) : Val :=
  let date := max time (parent + 1)
  word (if date < 2^64 then date else 0)

def layerEnd (a b : Nat) : Val := word (if a + b < 1879048192 then a + b else 0)

def clampLevel (a b : Nat) : Val := word (if a < b then a else b)

def directParent (n : Nat) : Val := .bool (decide (n < 112))

def indexHigh (n : Nat) : Val := byte (n % 128)

def selectOffset (a b : Nat) : Val := word (if a < 2147483648 then a else b)

noncomputable def returnsFourWords (p : Program) (identity : String)
    (result : Nat → Nat → Nat → Nat → Val) : Prop :=
  ∃ (id : Nat) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies id = some body ∧
    body.identity = identity ∧
    ∀ q : Query, ValidEntryArgsV2 body q →
      ∃ a b c d : Nat, a < 2^64 ∧ b < 2^64 ∧ c < 2^64 ∧ d < 2^64 ∧
        q.args = [word a, word b, word c, word d] ∧
        returns (entryProgForBody p id) q (result a b c d)

noncomputable def returnsWords (p : Program) (identity : String) (result : Nat → Nat → Val) : Prop :=
  ∃ (id : Nat) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies id = some body ∧
    body.identity = identity ∧
    ∀ q : Query, ValidEntryArgsV2 body q →
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧
        q.args = [word a, word b] ∧
        returns (entryProgForBody p id) q (result a b)

def copySpan (available size : Nat) : Val := word (if size ≤ available then size else 0)

def crossPathSlack (parent height : Nat) : Val :=
  word (if parent + height + 1 < 256 then parent + height + 1 else 0)

def insertOpcode (n : Nat) : Val := .bool (decide (1 ≤ n ∧ n ≤ 127))

def versionChar (n : Nat) : Val :=
  .bool (decide ((48 ≤ n ∧ n ≤ 57) ∨ (65 ≤ n ∧ n ≤ 90) ∨
    (97 ≤ n ∧ n ≤ 122) ∨ n = 46 ∨ n = 45 ∨ n = 95 ∨ n = 43))

def commitSavings (full delta : Nat) : Val :=
  word (if delta < full then full - delta else 0)

def emitKindSlot (n : Nat) : Val :=
  byte (if n = 0 then 3 else if n = 1 then 2 else if n = 3 then 1 else 0)

noncomputable def specs : SpecsV2 :=
  ⟨fun _ _ => True, fun p =>
    returnsByteFunction p "rust-path-v1::bundle::capability_delimiter" bundleDelimiter ∧
    returnsByteFunction p "rust-path-v1::bundle::capability_key_byte" bundleKeyByte ∧
    returnsByteFunction p "rust-path-v1::bundle::capability_value_byte" bundleValueByte ∧
    returnsFourWords p "rust-path-v1::commit_graph::checked_chunk_span" chunkSpan ∧
    returnsWords p "rust-path-v1::commit_graph::checked_corrected_date" correctedDate ∧
    returnsWords p "rust-path-v1::commit_graph::checked_layer_end" layerEnd ∧
    returnsWords p "rust-path-v1::commit_graph::clamp_level" clampLevel ∧
    returnsByteFunction p "rust-path-v1::commit_graph::direct_parent" directParent ∧
    returnsByteFunction p "rust-path-v1::commit_graph::index_high" indexHigh ∧
    returnsByteFunction p "rust-path-v1::commit_graph::last_edge" terminalEdge ∧
    returnsWords p "rust-path-v1::commit_graph::select_offset" selectOffset ∧
    returnsByteFunction p "rust-path-v1::commit_graph::time_high" timeHigh ∧
    returnsByteFunction p "rust-path-v1::config::key_first_byte" configKeyFirstByte ∧
    returnsByteFunction p "rust-path-v1::config::key_name_byte" configKeyNameByte ∧
    returnsByteFunction p "rust-path-v1::config::section_name_byte" configSectionNameByte ∧
    returnsByteFunction p "rust-path-v1::dag::covered" dagCovered ∧
    returnsByteFunction p "rust-path-v1::dag::reached_from_both" bothTips ∧
    returnsByteFunction p "rust-path-v1::index::assume_valid_flag" indexAssumeValid ∧
    returnsWords p "rust-path-v1::index::checked_entry_span" entrySpan ∧
    returnsByteFunction p "rust-path-v1::index::extended_flag" indexExtended ∧
    returnsByteFunction p "rust-path-v1::index::optional_extension" optionalExtension ∧
    returnsByteFunction p "rust-path-v1::index::stage_from_flags" indexStage ∧
    returnsByteFunction p "rust-path-v1::merge::binary_byte" mergeBinary ∧
    returnsByteFunction p "rust-path-v1::merge::select_entry" mergeChoice ∧
    returnsByteFunction p "rust-path-v1::merge::space_byte" mergeSpace ∧
    returnsByteFunction p "rust-path-v1::object::header_size_digit" objectSizeDigit ∧
    returnsByteFunction p "rust-path-v1::object::identity_forbidden_byte" identityForbidden ∧
    returnsByteFunction p "rust-path-v1::object::reflog_message_byte" reflogMessageByte ∧
    returnsWords p "rust-path-v1::oid::checked_decimal_step" decimalStep ∧
    returnsByteFunction p "rust-path-v1::oid::hex_byte" hex ∧
    returnsByteFunction p "rust-path-v1::oid::hex_digit" oidDigit ∧
    returnsWords p "rust-path-v1::pack::checked_delta_base" deltaBase ∧
    returnsWords p "rust-path-v1::pack::checked_offset_digit" offsetDigit ∧
    returnsWords p "rust-path-v1::pack::checked_size_digit" sizeDigit ∧
    returnsWords p "rust-path-v1::pack::delta::checked_copy_span" copySpan ∧
    returnsByteFunction p "rust-path-v1::pack::delta::insert_opcode" insertOpcode ∧
    returnsByteFunction p "rust-path-v1::pack::entry_type" packType ∧
    returnsWords p "rust-path-v1::pack::plan::checked_commit_savings" commitSavings ∧
    returnsWords p "rust-path-v1::pack::plan::checked_cross_path_slack" crossPathSlack ∧
    returnsWords p "rust-path-v1::pack::plan::checked_window_bound" clampLevel ∧
    returnsByteFunction p "rust-path-v1::pack::plan::emit_kind_slot" emitKindSlot ∧
    returnsByteFunction p "rust-path-v1::pack::plan::is_valid_version_char" versionChar ∧
    returnsByteFunction p "rust-path-v1::pack::size_nibble" packSizeNibble ∧
    returnsByteFunction p "rust-path-v1::pack::valid_size_shift" validSizeShift ∧
    returnsByteFunction p "rust-path-v1::pack::varint_continues" packContinues ∧
    returnsByteFunction p "rust-path-v1::pack::varint_digit" packDigit ∧
    returnsByteFunction p "rust-path-v1::path::fold_ascii" lower ∧
    returnsByteFunction p "rust-path-v1::path::forbidden_component_byte" forbiddenComponent ∧
    returnsFourWords p "rust-path-v1::pktline::checked_length" packetLength ∧
    returnsByteFunction p "rust-path-v1::pktline::hex_digit" packetDigit ∧
    returnsByteFunction p "rust-path-v1::refname::forbidden_byte" forbidden ∧
    returnsByteFunction p "rust-path-v1::refname::leading_dot" leadingDot ∧
    returnsWords p "rust-path-v1::reftable::checked_continuation" continuationValue ∧
    returnsWords p "rust-path-v1::reftable::checked_restart_bytes" restartBytes ∧
    returnsByteFunction p "rust-path-v1::reftable::value_tag" valueTag ∧
    returnsByteFunction p "rust-path-v1::reftable::varint_continues" continuation ∧
    returnsByteFunction p "rust-path-v1::reftable::varint_digit" base128Digit ∧
    returnsByteFunction p "rust-path-v1::resolve_undo::field_terminator" resolveUndoTerminator ∧
    returnsByteFunction p "rust-path-v1::resolve_undo::mode_digit" resolveUndoModeDigit ∧
    returnsByteFunction p "rust-path-v1::ssh_argv::first_byte_allowed" sshFirstByte ∧
    returnsByteFunction p "rust-path-v1::ssh_argv::name_byte" sshNameByte ∧
    returnsByteFunction p "rust-path-v1::ssh_argv::path_byte" sshPathByte ∧
    returnsByteFunction p "rust-path-v1::ssh_argv::quote_byte" sshQuoteByte ∧
    returnsByteFunction p "rust-path-v1::sshsig::double_padding_bits" doublePadding ∧
    returnsByteFunction p "rust-path-v1::sshsig::padding_bits" sshsigPadding ∧
    returnsByteFunction p "rust-path-v1::sshsig::version_byte" sshsigVersion ∧
    returnsByteFunction p "rust-path-v1::transport::capability_key_byte" capabilityKeyByte ∧
    returnsByteFunction p "rust-path-v1::transport::push_scheme" pushScheme ∧
    returnsByteFunction p "rust-path-v1::transport::server_option_byte" serverOptionByte ∧
    returnsByteFunction p "rust-path-v1::transport::shallow_revision_byte" shallowRevisionByte ∧
    returnsByteFunction p "rust-path-v1::transport::url_byte_allowed" urlByte ∧
    returnsWords p "rust-path-v1::tree::checked_entry_len" treeEntryLen ∧
    returnsByteFunction p "rust-path-v1::tree::mode_separator" treeModeSeparator ∧
    returnsByteFunction p "rust-path-v1::tree::name_terminator" treeNameTerminator ∧
    returnsByteFunction p "rust-path-v1::tree::sort_suffix" sortSuffix ∧
    returnsByteFunction p "rust-path-v1::tree::user_executable" userExecutable ∧
    returnsByteFunction p "rust-path-v1::write_plan::needs_head_lock" writeNeedsHeadLock ∧
    returnsByteFunction p "rust-path-v1::write_plan::requires_head_match" requiresHeadMatch⟩

end Specs

end
