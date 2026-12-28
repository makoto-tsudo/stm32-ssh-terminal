use term_core::vt::{self, Vt, COLS, NARROW, WIDE_L, WIDE_R};

fn row(v: &Vt, r: usize) -> String {
    (0..COLS)
        .filter(|&c| v.cell(r, c).width != WIDE_R)
        .map(|c| char::from_u32(v.cell(r, c).ch as u32).unwrap())
        .collect::<String>()
        .trim_end()
        .to_string()
}

#[test]
fn text_and_newline() {
    let mut v = Vt::new();
    v.feed(b"hello\r\nworld");
    assert_eq!(row(&v, 0), "hello");
    assert_eq!(row(&v, 1), "world");
    assert_eq!((v.cursor_x, v.cursor_y), (5, 1));
}

#[test]
fn scroll_counts_lines() {
    let mut v = Vt::new();
    v.feed(b"hello\r\nworld");
    v.take_scrolled();
    for i in 0..35 {
        v.feed(format!("\r\nline{i}").as_bytes());
    }
    assert_eq!(v.take_scrolled(), 7);
    assert_eq!(row(&v, 29), "line34");
    assert_eq!(row(&v, 0), "line5");
}

#[test]
fn cursor_position_report() {
    let mut v = Vt::new();
    v.feed(b"junk\x1b[2J\x1b[5;10H\x1b[6n");
    assert_eq!(&v.replies[..], b"\x1b[5;10R");
    assert!(row(&v, 0).is_empty());
}

#[test]
fn sgr_bright_red() {
    let mut v = Vt::new();
    v.feed(b"\x1b[5;10H\x1b[1;31mR\x1b[0m");
    let c = v.cell(4, 9);
    assert_eq!((c.ch, c.fg, c.bg), (b'R' as u16, 9, vt::DEFAULT_BG));
}

#[test]
fn autowrap() {
    let mut v = Vt::new();
    v.feed(&[b'x'; COLS + 1]);
    assert_eq!(row(&v, 1), "x");
    assert_eq!(v.cell(0, COLS - 1).ch, b'x' as u16);
}

#[test]
fn utf8_and_wide() {
    let mut v = Vt::new();
    v.feed("é€あ".as_bytes());
    assert_eq!(v.cell(0, 0).ch, 0xE9);
    assert_eq!(v.cell(0, 1).ch, 0x20AC);
    assert_eq!((v.cell(0, 2).ch, v.cell(0, 2).width), (0x3042, WIDE_L));
    assert_eq!(v.cell(0, 3).width, WIDE_R);
    assert_eq!(v.cursor_x, 4);
}

#[test]
fn overwrite_half_of_wide_char() {
    let mut v = Vt::new();
    v.feed("あい".as_bytes());
    v.feed(b"\x1b[1;2Hx");
    assert_eq!(v.cell(0, 0).width, NARROW);
    assert_eq!(v.cell(0, 1).ch, b'x' as u16);
    assert_eq!(v.cell(0, 2).width, WIDE_L);
}

#[test]
fn wide_char_wraps_at_last_column() {
    let mut v = Vt::new();
    v.feed(&[b'.'; COLS - 1]);
    v.feed("あ".as_bytes());
    assert_eq!(v.cell(1, 0).ch, 0x3042);
    assert_eq!(v.cell(1, 0).width, WIDE_L);
}

#[test]
fn combining_dakuten_composes() {
    let mut v = Vt::new();
    v.feed("か\u{3099}".as_bytes());
    assert_eq!(v.cell(0, 0).ch, 0x304C); // が
    assert_eq!(v.cursor_x, 2);
}

#[test]
fn zero_width_skipped() {
    let mut v = Vt::new();
    v.feed("a\u{200B}b".as_bytes());
    assert_eq!(row(&v, 0), "ab");
}

#[test]
fn decckm_sets_field_and_reset_clears() {
    let mut v = Vt::new();
    assert!(!v.app_cursor);
    v.feed(b"\x1b[?1h");
    assert!(v.app_cursor);
    v.feed(b"\x1b[?1l");
    assert!(!v.app_cursor);
    v.feed(b"\x1b[?1h\x1bc");
    assert!(!v.app_cursor);
}

#[test]
fn scroll_region() {
    let mut v = Vt::new();
    v.feed(b"A\r\nB\r\nC\r\nD\r\nE");
    v.take_scrolled();
    v.feed(b"\x1b[2;4r\x1b[4;1H\nZ");
    let rows: Vec<_> = (0..5).map(|r| row(&v, r)).collect();
    assert_eq!(rows, ["A", "C", "D", "Z", "E"]);
    assert_eq!(v.take_scrolled(), 0);
}

#[test]
fn delete_lines() {
    let mut v = Vt::new();
    v.feed(b"A\r\nB\r\nC\r\nD");
    v.feed(b"\x1b[1;1H\x1b[2M");
    assert_eq!(row(&v, 0), "C");
    assert_eq!(row(&v, 1), "D");
    assert_eq!(row(&v, 2), "");
}

#[test]
fn insert_lines() {
    let mut v = Vt::new();
    v.feed(b"A\r\nB\r\nC");
    v.feed(b"\x1b[2;1H\x1b[L");
    let rows: Vec<_> = (0..4).map(|r| row(&v, r)).collect();
    assert_eq!(rows, ["A", "", "B", "C"]);
}

#[test]
fn erase_in_display_variants() {
    let mut v = Vt::new();
    v.feed(b"111\r\n222\r\n333");
    v.feed(b"\x1b[2;2H\x1b[J");
    assert_eq!([row(&v, 0), row(&v, 1), row(&v, 2)], ["111", "2", ""]);
    let mut v = Vt::new();
    v.feed(b"111\r\n222\r\n333");
    v.feed(b"\x1b[2;2H\x1b[1J");
    assert_eq!([row(&v, 0), row(&v, 1), row(&v, 2)], ["", "  2", "333"]);
}

#[test]
fn erase_in_line_variants() {
    let mut v = Vt::new();
    v.feed(b"abcdef\x1b[1;3H\x1b[K");
    assert_eq!(row(&v, 0), "ab");
    v.feed(b"\r\nabcdef\x1b[2;3H\x1b[1K");
    assert_eq!(row(&v, 1), "   def");
    v.feed(b"\x1b[2K");
    assert_eq!(row(&v, 1), "");
}

#[test]
fn insert_and_delete_chars() {
    let mut v = Vt::new();
    v.feed(b"abcdef\x1b[1;2H\x1b[2P");
    assert_eq!(row(&v, 0), "adef");
    v.feed(b"\x1b[1;2H\x1b[2@");
    assert_eq!(row(&v, 0), "a  def");
    v.feed(b"\x1b[1;1H\x1b[3X");
    assert_eq!(row(&v, 0), "   def");
}

#[test]
fn delete_char_splitting_wide_is_repaired() {
    let mut v = Vt::new();
    v.feed("aあb".as_bytes());
    v.feed(b"\x1b[1;2H\x1b[P"); // removes the left half of あ
    assert_ne!(v.cell(0, 1).width, WIDE_R);
}

#[test]
fn dec_line_drawing() {
    let mut v = Vt::new();
    v.feed(b"\x1b(0qx\x1b(B");
    assert_eq!(v.cell(0, 0).ch, 0x2500);
    assert_eq!(v.cell(0, 1).ch, 0x2502);
}

#[test]
fn save_restore_cursor() {
    let mut v = Vt::new();
    v.feed(b"\x1b[3;4H\x1b7\x1b[10;10H\x1b8X");
    assert_eq!(v.cell(2, 3).ch, b'X' as u16);
}

#[test]
fn dirty_bits_after_take() {
    let mut v = Vt::new();
    for r in 0..vt::ROWS {
        v.take_dirty(r);
    }
    v.feed(b"\x1b[2;3Hab");
    assert_eq!(v.take_dirty(1), 0b1100);
    assert_eq!(v.take_dirty(0), 0);
    assert_eq!(v.take_dirty(1), 0);
}

#[test]
fn device_replies() {
    let mut v = Vt::new();
    v.feed(b"\x1b[5n\x1b[c\x1b[>c");
    assert_eq!(&v.replies[..], b"\x1b[0n\x1b[?1;2c\x1b[>0;0;0c");
}

#[test]
fn alternate_screen_clears_and_restores_cursor() {
    let mut v = Vt::new();
    v.feed(b"text\x1b[3;7H\x1b[?1049h");
    assert_eq!(row(&v, 0), "");
    v.feed(b"\x1b[10;10H\x1b[?1049l");
    assert_eq!((v.cursor_x, v.cursor_y), (6, 2));
}

#[test]
fn cursor_visibility_and_origin_mode() {
    let mut v = Vt::new();
    v.feed(b"\x1b[?25l");
    assert!(!v.cursor_visible);
    v.feed(b"\x1b[?25h\x1b[5;10r\x1b[?6h\x1b[2;3H");
    assert_eq!((v.cursor_x, v.cursor_y), (2, 5));
}

#[test]
fn colon_form_colours() {
    let mut v = Vt::new();
    // 38:2::r:g:b (empty colour-space id), 48:2:r:g:b, 38:5:n, then a plain
    // parameter after the sub-parameters.
    v.feed(b"\x1b[38:2::255:0:0;48:2:0:0:255mA\x1b[38:5:2;49mB");
    let a = v.cell(0, 0);
    assert_eq!((a.fg, a.bg), (9, 12));
    assert_eq!(v.cell(0, 1).fg, 2);
    // Sub-parameters of other attributes are skipped, not read as attributes.
    v.feed(b"\x1b[0;4:1mC");
    assert_eq!(v.cell(0, 2).fg, vt::DEFAULT_FG);
}

#[test]
fn huge_256_colour_index_is_ignored() {
    let mut v = Vt::new();
    v.feed(b"\x1b[31m\x1b[38;5;7000mA\x1b[48;5;65535;1mB");
    assert_eq!(v.cell(0, 0).fg, 1);
    let b = v.cell(0, 1);
    assert_eq!((b.fg, b.bg), (9, vt::DEFAULT_BG)); // bold after the bad colour still applies
}

#[test]
fn line_insert_at_right_edge_clears_pending_wrap() {
    for seq in [&b"\x1b[L"[..], b"\x1b[M", b"\x1b[K", b"\x1b[J", b"\x1b[@", b"\x1b[P"] {
        let mut v = Vt::new();
        v.feed(&[b'x'; COLS]);
        v.feed(seq);
        v.feed(b"Z");
        assert_eq!(v.cursor_y, 0, "{:?}", seq);
    }
}

#[test]
fn escape_strings_are_swallowed() {
    let mut v = Vt::new();
    v.feed(b"\x1b%GA\x1b#8B\x1bP+q544e\x1b\\C\x1b_apc\x1b\\D\x1b^pm\x07E\x1b*0F");
    assert_eq!(row(&v, 0), "ABCDEF");
}

#[test]
fn control_inside_csi_is_executed() {
    let mut v = Vt::new();
    v.feed(b"abc\x1b[5\r;10H*");
    assert_eq!(v.cell(4, 9).ch, b'*' as u16);
    assert_eq!(row(&v, 0), "abc");
}

#[test]
fn csi_with_intermediate_is_ignored() {
    let mut v = Vt::new();
    v.feed(b"\x1b[3;4H\x1b[1;1;5;5$r\x1b[2 @\x1b[=c");
    assert_eq!((v.cursor_x, v.cursor_y), (3, 2));
    assert!(v.replies.is_empty());
}

#[test]
fn cursor_up_stops_at_top_margin_from_below() {
    let mut v = Vt::new();
    v.feed(b"\x1b[5;10r\x1b[20;1H\x1b[20A");
    assert_eq!(v.cursor_y, 4);
    v.feed(b"\x1b[1;1H\x1b[20B");
    assert_eq!(v.cursor_y, 9);
}

#[test]
fn emoji_are_wide() {
    let mut v = Vt::new();
    v.feed("✅x🚀y".as_bytes());
    assert_eq!(v.cell(0, 0).width, WIDE_L);
    assert_eq!(v.cell(0, 2).ch, b'x' as u16);
    assert_eq!(v.cell(0, 3).width, WIDE_L);
    assert_eq!(v.cell(0, 5).ch, b'y' as u16);
}

#[test]
fn invalid_utf8_shows_replacement() {
    let mut v = Vt::new();
    v.feed(b"\xc0\x81a\xc2\x85b\xe0\x80\x80c\xed\xa0\x80d");
    assert_eq!(row(&v, 0), "?a?b?c?d");
    let _ = NARROW;
}

#[test]
fn unterminated_string_ends_at_next_escape() {
    for start in ["\x1b]", "\x1bP", "\x1bX", "\x1b^", "\x1b_"] {
        let mut v = Vt::new();
        v.feed(b"old");
        v.feed(start.as_bytes());
        v.feed(b"noise\x1b[2;1Hprompt");
        assert_eq!(row(&v, 1), "prompt", "{start:?}");
        v.feed(start.as_bytes());
        v.feed(b"noise\x1bclogin");
        assert_eq!((row(&v, 0).as_str(), row(&v, 1).as_str()), ("login", ""), "{start:?}");
    }
}

#[test]
fn bottom_margin_past_the_last_row_is_clamped() {
    let mut v = Vt::new();
    v.feed(b"top\x1b[5;999r\x1b[30;1Hx\r\n");
    assert_eq!((row(&v, 0).as_str(), row(&v, 28).as_str()), ("top", "x"));
    assert_eq!(v.take_scrolled(), 0);
}

#[test]
fn leaving_the_main_screen_as_alternate_keeps_it() {
    // Sent after `ssh` / `bridge` whether or not the screen is in use.
    let mut v = Vt::new();
    v.feed(b"text\x1b[?1049l+");
    assert_eq!(row(&v, 0), "text+");
    // DECSC inside the alternate screen does not change where 1049l goes.
    v.feed(b"\x1b[3;7H\x1b[?1049h\x1b[9;9H\x1b7\x1b8\x1b[?1049l");
    assert_eq!((v.cursor_x, v.cursor_y), (6, 2));
}

#[test]
fn last_character_is_repeated() {
    let mut v = Vt::new();
    v.feed("-\x1b[9b|\r\n\x1b(0q\x1b[3b\x1b(B|\r\n漢\x1b[2b|\r\nか\u{3099}\x1b[b|".as_bytes());
    assert_eq!(row(&v, 0), "----------|");
    assert_eq!(row(&v, 1), "────|");
    assert_eq!(row(&v, 2), "漢漢漢|");
    assert_eq!(row(&v, 3), "がが|");
    // It wraps like typed text, and takes the current colours.
    let mut v = Vt::new();
    v.feed(format!("x\x1b[31m\x1b[{COLS}b").as_bytes());
    assert_eq!((v.cursor_x, v.cursor_y, v.cell(0, 1).fg), (1, 1, 1));
    // Nothing to repeat: ignored.
    let mut v = Vt::new();
    v.feed(b"x\x1bc\x1b[5b");
    assert_eq!((row(&v, 0).as_str(), v.cursor_x), ("", 0));
}

#[test]
fn tabs_in_both_directions() {
    let mut v = Vt::new();
    v.feed(b"\x1b[21G\x1b[Z");
    assert_eq!(v.cursor_x, 16);
    v.feed(b"\x1b[Z");
    assert_eq!(v.cursor_x, 8);
    v.feed(b"\x1b[9Z");
    assert_eq!(v.cursor_x, 0);
    v.feed(b"\x1b[2I");
    assert_eq!(v.cursor_x, 16);
}

#[test]
fn insert_mode_shifts_the_line() {
    let mut v = Vt::new();
    v.feed("abc\r\x1b[4hX漢\x1b[4lY".as_bytes());
    assert_eq!(row(&v, 0), "X漢Ybc");
    // A character pushed over the edge is gone, and the line does not wrap.
    v.feed(format!("\x1b[2;{COLS}Hz\x1b[2;1H\x1b[4hq").as_bytes());
    assert_eq!((row(&v, 1).as_str(), row(&v, 2).as_str()), ("q", ""));
    v.feed(b"\x1bcab\rX");
    assert_eq!(row(&v, 0), "Xb");
}

#[test]
fn erasing_the_scrollback_keeps_the_screen() {
    let mut v = Vt::new();
    v.feed(b"text\x1b[3J");
    assert_eq!(row(&v, 0), "text");
}

#[test]
fn saved_cursor_includes_the_character_sets() {
    let mut v = Vt::new();
    v.feed(b"\x1b(0\x1b7\x1b(B\x1b8q");
    assert_eq!(row(&v, 0), "─");
    // SO and G1 as well, and back to ASCII.
    v.feed(b"\x1bc\x1b)0\x1b7\x0eq\x1b8q");
    assert_eq!(row(&v, 0), "q");
    v.feed(b"\x1bc\x1b(0\x1b8q");
    assert_eq!(row(&v, 0), "q");
}

#[test]
fn tab_stops_can_be_changed() {
    let mut v = Vt::new();
    v.feed(b"\x1b[3g\x1b[5G\x1bH\x1b[21G\x1bH\r\t");
    assert_eq!(v.cursor_x, 4);
    v.feed(b"\t");
    assert_eq!(v.cursor_x, 20);
    v.feed(b"\t");
    assert_eq!(v.cursor_x, COLS - 1);
    v.feed(b"\x1b[Z");
    assert_eq!(v.cursor_x, 20);
    // Without the stop at column 21, back tab goes further.
    v.feed(b"\x1b[g\x1b[50G\x1b[Z");
    assert_eq!(v.cursor_x, 4);
    v.feed(b"\x1b[Z");
    assert_eq!(v.cursor_x, 0);
    v.feed(b"\x1bc\t");
    assert_eq!(v.cursor_x, 8);
}

#[test]
fn repeat_is_limited_to_one_line() {
    let mut v = Vt::new();
    v.feed(b"x\x1b[9999b");
    assert_eq!((v.cursor_y, v.cursor_x), (1, 1));
}

#[test]
fn decst8c_restores_the_default_tab_stops() {
    let mut v = Vt::new();
    v.feed(b"\x1b[3g\x1b[?4W\r\t");
    assert_eq!(v.cursor_x, 99);
    v.feed(b"\x1b[?5W\r\t");
    assert_eq!(v.cursor_x, 8);
    v.feed(b"\t");
    assert_eq!(v.cursor_x, 16);
}
