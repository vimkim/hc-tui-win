//! Host mouse-reporting mode sequences. Derived from herdr
//! src/terminal_modes.rs (Apache-2.0).

use std::io::{self, Write};

/// Disables every mouse-reporting mode the host could have on —
/// including SGR pixels (`1016`) and the legacy `9`/`1005`/`1015`
/// encodings — so a straggler host mode never feeds pixels where the
/// reader expects cells, or vice versa.
const DISABLE_HOST_MOUSE_REPORTING_SEQUENCE: &[u8] =
    b"\x1b[?1006l\x1b[?1016l\x1b[?1015l\x1b[?1005l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?9l";

/// Explicit VT sequences used on Windows so we never fall through crossterm's
/// legacy WinAPI `SetConsoleMode(ENABLE_MOUSE_INPUT)` path.
#[cfg(windows)]
const ENABLE_HOST_MOUSE_CAPTURE_SEQUENCE: &[u8] =
    b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1006h";
#[cfg(windows)]
const DISABLE_HOST_MOUSE_CAPTURE_SEQUENCE: &[u8] =
    b"\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l";

/// Clears all known host mouse modes — written unconditionally at
/// setup before capture is enabled, and again on restore.
pub(crate) fn clear_host_mouse_reporting<W: Write>(writer: &mut W) -> io::Result<()> {
    writer.write_all(DISABLE_HOST_MOUSE_REPORTING_SEQUENCE)?;
    writer.flush()
}

/// Source's set_mouse_capture: clear all formats before the negotiated one.
pub(crate) fn mouse_capture_sequence(enabled: bool, pixels: bool) -> io::Result<Vec<u8>> {
    #[cfg(not(windows))]
    use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
    let mut output = Vec::new();
    clear_host_mouse_reporting(&mut output)?;
    if enabled {
        #[cfg(windows)]
        output.extend_from_slice(ENABLE_HOST_MOUSE_CAPTURE_SEQUENCE);
        #[cfg(not(windows))]
        crossterm::queue!(output, EnableMouseCapture)?;
        if pixels {
            output.extend_from_slice(b"\x1b[?1016h");
        }
    } else {
        #[cfg(windows)]
        output.extend_from_slice(DISABLE_HOST_MOUSE_CAPTURE_SEQUENCE);
        #[cfg(not(windows))]
        crossterm::queue!(output, DisableMouseCapture)?;
    }
    Ok(output)
}

/// Builds the idempotent host-mode reassertion sequence written after a host
/// terminal resize or focus-in so terminals that rebuilt their PTY/screen
/// recover bracketed paste, focus reporting, color-scheme reports, line-wrap
/// disable, mouse reporting, optional modifyOtherKeys, and Kitty keyboard
/// flags without pushing extra entries onto the Kitty keyboard stack (`CSI =`
/// replaces the active flags instead of `CSI >` push).
pub(crate) fn reassert_host_modes_sequence(
    mouse_enabled: bool,
    pixel_mouse: bool,
    kitty_keyboard_confirmed: bool,
    report_all_keys: bool,
    modify_other_keys: Option<&str>,
) -> io::Result<Vec<u8>> {
    #[cfg(not(windows))]
    use crossterm::event::{EnableBracketedPaste, EnableFocusChange};
    #[cfg(not(windows))]
    use crossterm::terminal::DisableLineWrap;
    let mut output = Vec::new();
    #[cfg(windows)]
    output.extend_from_slice(b"\x1b[?2004h\x1b[?1004h\x1b[?7l");
    #[cfg(not(windows))]
    crossterm::queue!(
        output,
        EnableBracketedPaste,
        EnableFocusChange,
        DisableLineWrap
    )?;
    // Color-scheme change reporting (?2031h) is idempotent.
    output.extend_from_slice(b"\x1b[?2031h");
    if kitty_keyboard_confirmed {
        // `CSI = <flags> ; 1 u` sets the exact flags without pushing a new
        // stack frame (`7` = disambiguate | event-types | alternate-keys;
        // `31` adds report-all-keys | associated-text).
        output.extend_from_slice(if report_all_keys {
            b"\x1b[=31;1u"
        } else {
            b"\x1b[=7;1u"
        });
    }
    if let Some(mok) = modify_other_keys {
        output.extend_from_slice(mok.as_bytes());
    }
    output.extend_from_slice(&mouse_capture_sequence(mouse_enabled, pixel_mouse)?);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The clear sequence names every mode the reference resets —
    /// a missing entry would leave a stale host mode live.
    #[test]
    fn clears_all_known_host_mouse_modes() {
        let mut output = Vec::new();
        clear_host_mouse_reporting(&mut output).unwrap();
        let text = String::from_utf8_lossy(&output);
        for mode in ["9", "1000", "1002", "1003", "1005", "1006", "1015", "1016"] {
            assert!(
                text.contains(&format!("[?{mode}l")),
                "missing mouse mode {mode}"
            );
        }
    }

    #[test]
    fn reassert_uses_kitty_set_mode_not_push_and_never_enters_alt_screen() {
        let seq = reassert_host_modes_sequence(true, true, true, true, Some("\x1b[>4;2m")).unwrap();
        let text = String::from_utf8_lossy(&seq);
        assert!(text.contains("\x1b[?2004h"), "missing bracketed paste");
        assert!(text.contains("\x1b[?1004h"), "missing focus reporting");
        assert!(text.contains("\x1b[?2031h"), "missing scheme reporting");
        assert!(text.contains("\x1b[?7l"), "missing disable line wrap");
        assert!(text.contains("\x1b[=31;1u"), "expected Kitty set flags");
        assert!(
            !text.contains("\x1b[>31u") && !text.contains("\x1b[>7u"),
            "reassertion must never push onto the Kitty keyboard stack"
        );
        assert!(text.contains("\x1b[>4;2m"), "missing modifyOtherKeys");
        assert!(text.contains("\x1b[?1016h"), "missing SGR pixel mouse");
        assert!(
            !text.contains("\x1b[?1049h"),
            "reassertion must never replay EnterAlternateScreen"
        );

        let plain = reassert_host_modes_sequence(false, false, false, false, None).unwrap();
        let plain_text = String::from_utf8_lossy(&plain);
        assert!(
            !plain_text.contains("\x1b[="),
            "unconfirmed hosts must not receive Kitty keyboard flags"
        );
        assert!(
            !plain_text.contains("\x1b[?1016h") && !plain_text.contains("\x1b[?1003h"),
            "disabled mouse capture must stay off"
        );
    }
}
