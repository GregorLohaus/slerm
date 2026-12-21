//! Carries a terminal's state to another terminal as output to replay: the
//! scrollback and both screens, then the cursor, colors and modes around them.
//! Kitty images are not included.
use anyhow::Result;
use libghostty_vt::{
    RenderState, Terminal,
    fmt::{Format, Formatter, FormatterOptions},
    render::CursorVisualStyle,
    screen::Screen,
    terminal::{Mode, ModeKind},
};
use serde::{Deserialize, Serialize};
use std::io::Write;

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub struct Recording {
    /// Columns, rows, and the cell's width and height in pixels.
    pub size: (u16, u16, u32, u32),
    /// Every mode's number, whether it is an ANSI one, and its value.
    modes: Vec<(u16, bool, bool)>,
    #[serde(skip)]
    pub output: Vec<u8>,
}

/// These change how the replayed text is laid out, so they are set before it.
const EARLY: [Mode; 2] = [Mode::GRAPHEME_CLUSTER, Mode::LEFT_RIGHT_MARGIN];
/// These also move the cursor, or clear or switch the screen, when a program sets
/// them. The replayed output has done that, so only their values are copied.
const SILENT: [Mode; 6] = [
    Mode::_132_COLUMN,
    Mode::ORIGIN,
    Mode::ALT_SCREEN_LEGACY,
    Mode::ALT_SCREEN,
    Mode::SAVE_CURSOR,
    Mode::ALT_SCREEN_SAVE,
];
const OTHERS: [Mode; 29] = [
    Mode::KAM,
    Mode::INSERT,
    Mode::SRM,
    Mode::LINEFEED,
    Mode::DECCKM,
    Mode::SLOW_SCROLL,
    Mode::REVERSE_COLORS,
    Mode::WRAPAROUND,
    Mode::AUTOREPEAT,
    Mode::X10_MOUSE,
    Mode::CURSOR_BLINKING,
    Mode::CURSOR_VISIBLE,
    Mode::ENABLE_MODE3,
    Mode::REVERSE_WRAP,
    Mode::KEYPAD_KEYS,
    Mode::NORMAL_MOUSE,
    Mode::BUTTON_MOUSE,
    Mode::ANY_MOUSE,
    Mode::FOCUS_EVENT,
    Mode::UTF8_MOUSE,
    Mode::SGR_MOUSE,
    Mode::ALT_SCROLL,
    Mode::URXVT_MOUSE,
    Mode::SGR_PIXELS_MOUSE,
    Mode::NUMLOCK_KEYPAD,
    Mode::ALT_ESC_PREFIX,
    Mode::ALT_SENDS_ESC,
    Mode::REVERSE_WRAP_EXT,
    Mode::BRACKETED_PASTE,
];
// After the rest, as it reports the size once set.
const LATE: [Mode; 2] = [Mode::COLOR_SCHEME_REPORT, Mode::IN_BAND_RESIZE];

const PLAIN: &[u8] = b"\x1b[0m\x1b]8;;\x1b\\";

/// Record `term`, leaving it as it was.
pub fn record(term: &mut Terminal<'_, '_>, size: (u16, u16, u32, u32)) -> Result<Recording> {
    let modes = EARLY
        .into_iter()
        .chain(SILENT)
        .chain(OTHERS)
        .chain(LATE)
        .map(|mode| {
            let ansi = mode.kind() == ModeKind::Ansi;
            Ok((mode.value(), ansi, term.mode(mode)?))
        })
        .collect::<Result<Vec<_>>>()?;
    let cursor_style = cursor_style(term)?;
    let (body, state) = screen(term, true)?;
    let keys = kitty_keys(term)?;
    let mut output = vec![];
    if term.active_screen()? == Screen::Alternate {
        // Visit the primary screen as a program leaving the alternate one would,
        // which also brings back the cursor saved on entry.
        term.vt_write(b"\x1b[?1049l");
        let primary = screen(term, false).and_then(|shown| {
            Ok((
                shown,
                [kitty_keys(term)?, self::cursor_style(term)?].concat(),
            ))
        });
        term.vt_write(b"\x1b[?47h");
        term.vt_write(&state);
        term.vt_write(&cursor_style);
        for (mode, ansi, value) in &modes {
            term.set_mode(Mode::new(*mode, kind(*ansi)), *value)?;
        }
        let ((body, state), keys) = primary?;
        output.extend([body, state, keys].concat());
        output.extend(b"\x1b[?1049h\x1b[H");
    }
    output.extend([body, state, keys].concat());
    let title = term.title()?;
    if !title.is_empty() {
        write!(output, "\x1b]2;{title}\x1b\\")?;
    }
    for (code, color, default) in [
        (10, term.fg_color()?, term.default_fg_color()?),
        (11, term.bg_color()?, term.default_bg_color()?),
        (12, term.cursor_color()?, term.default_cursor_color()?),
    ] {
        if let Some(c) = color.filter(|color| Some(*color) != default) {
            let (r, g, b) = (c.r, c.g, c.b);
            write!(output, "\x1b]{code};rgb:{r:02x}/{g:02x}/{b:02x}\x1b\\")?;
        }
    }
    let defaults = term.default_color_palette()?.0;
    for (index, (c, default)) in term.color_palette()?.0.iter().zip(&defaults).enumerate() {
        if c != default {
            let (r, g, b) = (c.r, c.g, c.b);
            write!(output, "\x1b]4;{index};rgb:{r:02x}/{g:02x}/{b:02x}\x1b\\")?;
        }
    }
    output.extend(cursor_style);
    Ok(Recording {
        size,
        modes,
        output,
    })
}

/// Bring a new terminal to the recorded state. Install the callback that answers
/// the program afterwards: it has had its answers to anything replayed here.
pub fn replay(term: &mut Terminal<'_, '_>, recording: &Recording) -> Result<()> {
    let (cols, rows, width, height) = recording.size;
    term.resize(cols, rows, width, height)?;
    let changed = |term: &Terminal<'_, '_>, early: bool| -> Result<Vec<_>> {
        let mut changed = vec![];
        for (number, ansi, value) in &recording.modes {
            let mode = Mode::new(*number, kind(*ansi));
            if EARLY.contains(&mode) == early && term.mode(mode)? != *value {
                changed.push((mode, *value));
            }
        }
        Ok(changed)
    };
    for (mode, value) in changed(term, true)? {
        term.set_mode(mode, value)?;
    }
    term.vt_write(&recording.output);
    for (mode, value) in changed(term, false)? {
        if SILENT.contains(&mode) {
            term.set_mode(mode, value)?;
        } else {
            let prefix = if mode.kind() == ModeKind::Ansi {
                ""
            } else {
                "?"
            };
            let end = if value { 'h' } else { 'l' };
            term.vt_write(format!("\x1b[{prefix}{}{end}", mode.value()).as_bytes());
        }
    }
    Ok(())
}

fn kind(ansi: bool) -> ModeKind {
    if ansi { ModeKind::Ansi } else { ModeKind::Dec }
}

/// The active screen's text, and the state to set after writing it. With
/// `terminal`, that includes what both screens share, such as margins.
fn screen(term: &Terminal<'_, '_>, terminal: bool) -> Result<(Vec<u8>, Vec<u8>)> {
    let format = |unwrap: bool, state: bool| -> Result<Vec<u8>> {
        let options = FormatterOptions::new()
            .with_format(Format::Vt)
            .with_unwrap(unwrap)
            .with_style(state)
            .with_hyperlink(state)
            .with_protection(state)
            .with_charsets(state)
            .with_scrolling_region(state && terminal)
            .with_tabstops(state && terminal)
            .with_keyboard(state && terminal)
            .with_pwd(state && terminal);
        Ok(Formatter::new(term, options)?.format_alloc(None)?.to_vec())
    };
    // Unwrapped, long lines wrap again by themselves and still reflow later.
    let mut body = format(true, false)?;
    let mut state = PLAIN.to_vec();
    state.extend(&format(true, true)?[body.len()..]);
    write!(
        state,
        "\x1b[{};{}H",
        term.cursor_y()? + 1,
        term.cursor_x()? + 1
    )?;
    // Blank rows at the end are left out. Without them a cleared screen would
    // come back filled with the scrollback above it.
    let breaks = format(false, false)?
        .iter()
        .filter(|b| **b == b'\n')
        .count();
    body.extend(PLAIN);
    body.extend(b"\r\n".repeat(term.total_rows()?.saturating_sub(breaks + 1)));
    Ok((body, state))
}

/// Pushed rather than set, so that a program popping its flags as it exits
/// uncovers the defaults.
fn kitty_keys(term: &Terminal<'_, '_>) -> Result<Vec<u8>> {
    let flags = term.kitty_keyboard_flags()?.bits();
    Ok(if flags == 0 {
        vec![]
    } else {
        format!("\x1b[>{flags}u").into_bytes()
    })
}

/// The cursor shape a program has chosen, or else the default.
fn cursor_style(term: &Terminal<'_, '_>) -> Result<Vec<u8>> {
    let mut state = RenderState::new()?;
    let snapshot = state.update(term)?;
    let steady = match snapshot.cursor_visual_style()? {
        CursorVisualStyle::Block => 2,
        CursorVisualStyle::Underline => 4,
        CursorVisualStyle::Bar => 6,
        _ => return Ok(b"\x1b[0 q".to_vec()),
    };
    let shape = steady - u8::from(snapshot.cursor_blinking()?);
    Ok(format!("\x1b[{shape} q").into_bytes())
}

/// Where an escape sequence or character cut off by the end of `bytes` starts. A
/// parser's progress through one cannot be recorded, so it is handed over whole.
pub fn unfinished(bytes: &[u8]) -> usize {
    enum In {
        Text,
        Escape,
        Control,
        /// A string, and whether BEL ends it as it does for OSC.
        String(bool),
        StringEscape,
    }
    let mut state = In::Text;
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        state = match (state, byte) {
            (In::String(_), 0x1b) => In::StringEscape,
            (In::StringEscape, b'\\') => In::Text,
            (_, 0x1b) => {
                start = index;
                In::Escape
            }
            (In::Text, _) | (_, 0x18 | 0x1a) => In::Text,
            (In::Escape | In::StringEscape, b'[') => In::Control,
            (In::Escape | In::StringEscape, b']') => In::String(true),
            (In::Escape | In::StringEscape, b'P' | b'X' | b'^' | b'_') => In::String(false),
            (state @ In::Escape, 0x20..=0x2f) => state,
            (In::Escape | In::StringEscape, _) => In::Text,
            (In::Control, 0x40..=0x7e) => In::Text,
            (In::Control, _) => In::Control,
            (In::String(true), 0x07) => In::Text,
            (state @ In::String(_), _) => state,
        };
    }
    if !matches!(state, In::Text) {
        return start;
    }
    (1..=3.min(bytes.len()))
        .map(|length| bytes.len() - length)
        .find(|start| bytes[*start] >= 0xc0)
        .filter(|start| {
            std::str::from_utf8(&bytes[*start..]).is_err_and(|e| e.error_len().is_none())
        })
        .unwrap_or(bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, pane, theme};
    use libghostty_vt::terminal::{Point, PointCoordinate};

    const SIZE: (u16, u16, u32, u32) = (20, 6, 8, 16);

    fn terminal(output: &[u8]) -> Terminal<'static, 'static> {
        let mut term = pane::terminal(&Config::default(), &theme::DEFAULT).unwrap();
        term.resize(SIZE.0, SIZE.1, SIZE.2, SIZE.3).unwrap();
        term.vt_write(output);
        term
    }

    fn visible(term: &Terminal<'_, '_>) -> Vec<String> {
        let mut rows = vec![];
        for y in 0..term.rows().unwrap() {
            let mut row = String::new();
            for x in 0..term.cols().unwrap() {
                let at = Point::Active(PointCoordinate { x, y: y.into() });
                let cell = term.grid_ref(at).unwrap();
                let mut text = ['\0'; 8];
                let length = cell.graphemes(&mut text).unwrap();
                // Cells never written to come back as spaces, which look the same.
                row.extend(if length == 0 { &[' '] } else { &text[..length] });
                row.push_str(&format!("{:?}|", cell.style().unwrap()));
            }
            rows.push(row);
        }
        rows
    }

    #[test]
    fn replaying_a_recording_reproduces_the_terminal() {
        let history = (0..40)
            .map(|n| format!("\x1b[3{}mline {n}\x1b[0m\r\n", n % 8))
            .collect::<String>();
        for (name, output) in [
            ("empty", String::new()),
            ("prompt", "~ $ ".into()),
            ("history", format!("{history}~ $ ls")),
            ("cleared", format!("{history}\x1b[H\x1b[2J~ $ ")),
            ("short", "one\r\n\r\nthree\r\n\x1b[2A".into()),
            ("wrapped", format!("{history}a line that is much longer than the screen is wide\r\n$ ")),
            ("wide", "界界界界界界界界界界界界 é e\u{301} 👩\u{200d}💻 x".into()),
            ("full", format!("{}\x1b[3;4H", "0123456789abcdefghij".repeat(6))),
            ("styled", "\x1b[1;4;38;2;1;2;3mbold\x1b[7m inverse\x1b]8;;https://a.b\x1b\\link".into()),
            ("modes", "x\x1b[?1h\x1b[?25l\x1b[?1000h\x1b[?1006h\x1b[?1004h\x1b[?2004h\x1b[?2027h\x1b[4h\x1b[>5u".into()),
            ("margins", "x\x1b[2;4r\x1b[?6h\x1b[2;3H\x1b[5 q\x1b]2;a title\x1b\\\x1b]7;file:///tmp\x1b\\".into()),
            ("colors", "\x1b]4;1;rgb:12/34/56\x1b\\\x1b]10;rgb:aa/bb/cc\x1b\\\x1b]11;rgb:01/02/03\x1b\\\x1b[31mred".into()),
            ("editor", format!("{history}$ vi\x1b[?1049h\x1b[>1u\x1b[2J\x1b[2;3Htext\x1b[5;1H\x1b[7mstatus\x1b[0m\x1b[3;7H\x1b[2 q")),
            ("pager", format!("{history}$ less\x1b[?1h\x1b[?47h\x1b[Hpage")),
        ] {
            let mut source = terminal(output.as_bytes());
            let before = visible(&source);
            let recording = record(&mut source, SIZE).unwrap();
            let mut copy = pane::terminal(&Config::default(), &theme::DEFAULT).unwrap();
            replay(&mut copy, &recording).unwrap();

            // Recording again sees the same state in both, and so covers what the
            // comparisons below do not.
            assert_eq!(visible(&source), before, "{name}: recording changed it");
            let again = record(&mut source, SIZE).unwrap();
            assert_eq!(again, recording, "{name}: recording changed it");
            let copied = record(&mut copy, SIZE).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&copied.output),
                String::from_utf8_lossy(&recording.output),
                "{name}"
            );
            assert_eq!(copied.modes, recording.modes, "{name}");

            // What either does next looks the same: leaving the editor, a resize
            // that reflows wrapped lines, and more output.
            for next in ["", "more\r\n", "\x1b[<u\x1b[?1049l", "\x1b[0mlast"] {
                for term in [&mut source, &mut copy] {
                    term.vt_write(next.as_bytes());
                }
                assert_eq!(visible(&copy), visible(&source), "{name} {next:?}");
                for (a, b) in [
                    (copy.cursor_x(), source.cursor_x()),
                    (copy.cursor_y(), source.cursor_y()),
                ] {
                    assert_eq!(a.unwrap(), b.unwrap(), "{name} {next:?} cursor");
                }
                assert_eq!(copy.total_rows().unwrap(), source.total_rows().unwrap());
                assert_eq!(
                    copy.kitty_keyboard_flags().unwrap(),
                    source.kitty_keyboard_flags().unwrap()
                );
                assert_eq!(copy.title().unwrap(), source.title().unwrap());
                assert_eq!(copy.pwd().unwrap(), source.pwd().unwrap());
            }
            for term in [&mut source, &mut copy] {
                term.resize(33, 8, 8, 16).unwrap();
            }
            assert_eq!(visible(&copy), visible(&source), "{name} resized");
        }
    }

    #[test]
    fn sequences_cut_off_by_the_end_are_held_back() {
        for (text, held) in [
            ("plain", ""),
            ("a\x1b[31mred", ""),
            ("a\x1b", "\x1b"),
            ("a\x1b[38;2;1", "\x1b[38;2;1"),
            ("a\x1b(", "\x1b("),
            ("a\x1b(B", ""),
            ("\x1b]2;title\x07b", ""),
            ("b\x1b]2;ti", "\x1b]2;ti"),
            ("b\x1b]2;title\x1b", "\x1b]2;title\x1b"),
            ("b\x1b]2;title\x1b\\", ""),
            ("b\x1b_Gf=100;AAAA\x07", "\x1b_Gf=100;AAAA\x07"),
            ("b\x1b]2;never ended\x1b[3", "\x1b]2;never ended\x1b[3"),
            ("b\x1b[3\x18c", ""),
        ] {
            let at = unfinished(text.as_bytes());
            assert_eq!(&text[at..], held, "{text:?}");
        }
        let text = "a界".as_bytes();
        assert_eq!(unfinished(text), 4);
        assert_eq!(unfinished(&text[..3]), 1);
        assert_eq!(unfinished(&text[..2]), 1);
        assert_eq!(unfinished(b"a\xff"), 2);
    }
}
