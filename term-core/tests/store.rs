use term_core::store::{Choice, Slot, choose, commit_record, commit_seq, is_blank};

#[test]
fn commit_matches_only_its_contents() {
    let hk = [1u8; 64];
    let st = [2u8; 2048];
    let c = commit_record(7, &hk, &st);
    assert_eq!(commit_seq(&c, &hk, &st), Some(7));
    let mut st2 = st;
    st2[2047] = 0xFF; // settings not fully written
    assert_eq!(commit_seq(&c, &hk, &st2), None);
    assert_eq!(commit_seq(&c, &[0xFF; 64], &st), None);
    assert_eq!(commit_seq(&[0xFF; 32], &hk, &st), None);
    assert!(is_blank(&[0xFF; 32]) && !is_blank(&c));
}

#[test]
fn newest_complete_copy_wins() {
    use Slot::*;
    assert_eq!(choose([Blank, Blank]), Choice::FirstBoot);
    assert_eq!(choose([Valid(3), Valid(4)]), Choice::Use(1));
    assert_eq!(choose([Valid(5), Valid(4)]), Choice::Use(0));
    assert_eq!(choose([Valid(0), Valid(u32::MAX)]), Choice::Use(0)); // wrapped
    // An interrupted save leaves the other copy.
    assert_eq!(choose([Damaged, Valid(4)]), Choice::Use(1));
    assert_eq!(choose([Valid(4), Blank]), Choice::Use(0));
    // Something was written but nothing is complete: not a new board.
    assert_eq!(choose([Damaged, Blank]), Choice::Damaged);
    assert_eq!(choose([Damaged, Damaged]), Choice::Damaged);
}
