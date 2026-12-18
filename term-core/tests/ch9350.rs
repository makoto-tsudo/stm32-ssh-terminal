use term_core::ch9350::Parser;

fn feed(p: &mut Parser, d: &[u8]) -> Vec<[u8; 8]> {
    d.iter().filter_map(|&b| p.push(b)).collect()
}

const BOOT: [u8; 15] = [0x57, 0xAB, 0x88, 0x0B, 0x11, 0x02, 0x00, 0x04, 0, 0, 0, 0, 0, 0x05, 0x0B];

#[test]
fn state1_example_frame() {
    let mut p = Parser::new();
    let ex = [0x57, 0xAB, 0x83, 0x0C, 0x13, 0x01, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x15];
    assert_eq!(feed(&mut p, &ex), vec![[0, 0, 0x14, 0, 0, 0, 0, 0]]);
}

#[test]
fn noise_then_boot_frame() {
    let mut p = Parser::new();
    let mut d = vec![0x57, 0xAB, 0x82, 0xA3, 0x57, 0xAB, 0x89, 0x57, 0xAB, 0x86, 0x57, 0xAB, 0x80, 0xFF];
    d.extend([0x57, 0xAB, 0x81, 0x02, 0x05, 0x00, 0x57, 0xAB, 0x01, 0x02, 0x03, 0x34, 0x12, 0x99]);
    d.extend(BOOT);
    assert_eq!(feed(&mut p, &d), vec![[0x02, 0, 0x04, 0, 0, 0, 0, 0]]);
}

#[test]
fn bad_checksum_rejected() {
    let mut p = Parser::new();
    let mut bad = BOOT;
    bad[14] ^= 1;
    assert!(feed(&mut p, &bad).is_empty());
    assert_eq!(p.stats.checksum_errors, 1);
}

#[test]
fn state4_frame() {
    let mut p = Parser::new();
    let d = [0x13, 0x57, 0xAB, 0x01, 0, 0, 0x1D, 0, 0, 0, 0, 0];
    assert_eq!(feed(&mut p, &d), vec![[0, 0, 0x1D, 0, 0, 0, 0, 0]]);
}

#[test]
fn mouse_frame_ignored() {
    let mut p = Parser::new();
    let d = [0x57, 0xAB, 0x88, 0x08, 0x21, 0x00, 0x05, 0x00, 0x00, 0x00, 0x05];
    assert!(feed(&mut p, &d).is_empty());
}

#[test]
fn absurd_descriptor_length_resyncs() {
    let mut p = Parser::new();
    // 0x81 with length 0xFFFF (noise), then a key frame right after.
    let mut d = vec![0x57, 0xAB, 0x81, 0x00, 0xFF, 0xFF];
    d.extend([0x57, 0xAB, 0x01, 0x00, 0x00, 0x04, 0, 0, 0, 0, 0]);
    let r = feed(&mut p, &d);
    assert_eq!(r, [[0x00, 0x00, 0x04, 0, 0, 0, 0, 0]]);
    assert_eq!(p.stats.resyncs, 1);
}
