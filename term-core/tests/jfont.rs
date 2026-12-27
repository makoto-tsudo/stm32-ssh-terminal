use term_core::jfont::{self, Font};

fn tiny_font() -> Vec<u8> {
    // 1 wide glyph (U+3042), 1 narrow glyph (U+2500).
    let mut d = b"JF16".to_vec();
    d.extend(1u16.to_le_bytes());
    d.extend(1u16.to_le_bytes());
    d.extend(0x3042u16.to_le_bytes());
    d.extend([0xAA; 32]);
    d.extend(0x2500u16.to_le_bytes());
    d.extend([0x55; 16]);
    d
}

#[test]
fn lookup() {
    let data = tiny_font();
    let f = Font::new(&data).unwrap();
    assert_eq!((f.wide_len(), f.narrow_len()), (1, 1));
    assert_eq!(f.glyph(0x3042).unwrap()[0], 0xAA);
    assert!(f.glyph(0x3043).is_none());
    assert_eq!(f.narrow(0x2500).unwrap()[0], 0x55);
    // Heavy horizontal maps to the light one.
    assert_eq!(f.narrow_or_similar(0x2501).unwrap()[0], 0x55);
}

#[test]
fn empty_and_bad_data() {
    assert_eq!(Font::empty().wide_len(), 0);
    assert!(Font::new(b"XX16\0\0\0\0").is_none());
    assert!(Font::new(b"JF16\x05\0\0\0").is_none()); // truncated
}

#[test]
fn real_font_if_present() {
    let Ok(data) = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../fonts/jfont16.bin")) else {
        return;
    };
    let f = Font::new(&data).unwrap();
    assert_eq!((f.wide_len(), f.narrow_len()), (6652, 280));
    assert!(f.glyph(0x6F22).is_some()); // 漢
    assert!((0xFF61..=0xFF9F).all(|c| f.narrow(c).is_some()));
}

#[test]
fn ascii_approximations() {
    assert_eq!(jfont::ascii_approx(0x2500), b'-');
    assert_eq!(jfont::ascii_approx(0x2502), b'|');
}

#[test]
fn common_symbols_have_an_ascii_stand_in() {
    let shown = |s: &str| s.chars().map(|c| char::from(jfont::ascii_approx(c as u16))).collect::<String>();
    assert_eq!(shown("←→↑↓⇒▶▼❯"), "<>^v>>v>");
    assert_eq!(shown("‐–—−"), "----");
    assert_eq!(shown("•●★※○◎■□"), "****oo##");
    assert_eq!(shown("✓✔✗①⑨€"), "vvx19E");
    assert_eq!(shown("αβμ"), "abu");
    assert_eq!(shown("\u{2003}\u{2009}\u{202F}\u{205F}"), "    ");
    assert_eq!(shown("†∙◇℃≒ⅠⅤⅩⅰⅴⅹ"), "+*#C=IVXivx");
    // Nothing similar.
    assert_eq!(shown("Ж⑩Ⅱ"), "???");
}
