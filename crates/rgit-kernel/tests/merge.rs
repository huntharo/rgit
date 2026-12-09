use rgit_kernel::{
    merge::{BlobPlan, Entry, EntryPlan, MergeError, Stages, merge_blob, resolve_entry},
    oid::Oid,
};

fn leaf(mode: u32, object: u8) -> Entry {
    Entry {
        mode,
        oid: Oid::Sha1([object; 20]),
    }
}

#[test]
fn entry_plan_preserves_stages_and_merges_an_independent_mode_change() {
    let base = Some(leaf(0o100644, 1));
    let mode = Some(leaf(0o100755, 1));
    let edit = Some(leaf(0o100644, 2));
    let conflict = Stages {
        base,
        ours: edit,
        theirs: None,
    };
    assert_eq!(resolve_entry(conflict), EntryPlan::Unmerged(conflict));
    assert_eq!(
        resolve_entry(Stages {
            base,
            ours: base,
            theirs: None
        }),
        EntryPlan::Resolved(None)
    );
    assert_eq!(
        resolve_entry(Stages {
            base,
            ours: mode,
            theirs: edit
        }),
        EntryPlan::Resolved(Some(leaf(0o100755, 2)))
    );
    let new_mode = Stages {
        base: None,
        ours: mode,
        theirs: edit,
    };
    assert_eq!(resolve_entry(new_mode), EntryPlan::Unmerged(new_mode));
    assert_eq!(
        resolve_entry(Stages {
            base,
            ours: edit,
            theirs: edit
        }),
        EntryPlan::Resolved(edit)
    );
}

#[test]
fn line_merge_keeps_disjoint_edits_and_marks_overlapping_edits() {
    let merge = |base, ours, theirs| merge_blob(base, ours, theirs, b"HEAD", b"other");

    assert_eq!(
        merge(b"a\nb\nc\n", b"left\nb\nc\n", b"a\nb\nright\n"),
        Ok(BlobPlan::Clean(b"left\nb\nright\n".to_vec()))
    );
    assert_eq!(
        merge(b"a\nb\nc\n", b"a\nleft\nc", b"a\nright\nc"),
        Ok(BlobPlan::Conflict(
            b"a\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> other\nc".to_vec()
        ))
    );
    assert_eq!(
        merge(b"a\nb\n", b"same\na\nb\n", b"same\na\nlast\n"),
        Ok(BlobPlan::Clean(b"same\na\nlast\n".to_vec()))
    );
    assert_eq!(
        merge(b"", b"left", b"right"),
        Ok(BlobPlan::Conflict(
            b"<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> other\n".to_vec()
        ))
    );
    assert_eq!(
        merge(b"base\0", b"ours\0", b"theirs\0"),
        Ok(BlobPlan::BinaryConflict)
    );
    assert_eq!(
        merge(b"base\0", b"base\0", b"theirs\0"),
        Ok(BlobPlan::Clean(b"theirs\0".to_vec()))
    );
    assert_eq!(
        merge(&b"a\n".repeat(4000), &b"b\n".repeat(4000), b"theirs"),
        Err(MergeError::LineMatrixLimit)
    );
}
