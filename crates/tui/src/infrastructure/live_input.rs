//! 実端末から届いた live 入力を TUI の `Key` 語彙へ分類する。
//!
//! 端末バックエンド（crossterm）そのものは合成ルートが持ち、ここは既に
//! backend 非依存な `LiveInput` だけを見る。

use std::time::Duration;

use crate::usecase::application::Key;
use crate::usecase::application::controller::{AppKey, classify_management_input};
use crate::usecase::terminal_input::{
    GlobalControlChord, KeyCode, KeyEventKind, LiveInput, LiveInputClassifier, LiveInputOutput,
    Modifiers,
};

/// Apply the process-wide input ordering policy before projecting terminal input
/// into the management [`Key`] vocabulary. `LiveInputClassifier` is the sole
/// owner of leader precedence for every workspace surface; this adapter only
/// translates its resolved output.
#[must_use]
pub fn classify_terminal_input(
    classifier: &mut LiveInputClassifier,
    now: Duration,
    input: &LiveInput,
) -> Option<Key> {
    match classifier.classify(now, input.clone()) {
        LiveInputOutput::Action(action) => Some(Key::Live(action)),
        LiveInputOutput::GlobalControl(control) => Some(match control {
            GlobalControlChord::CtrlC => terminal_copy_key(input).unwrap_or(Key::Quit),
            GlobalControlChord::CtrlQ => Key::CtrlQ,
            GlobalControlChord::CtrlD => Key::CtrlD,
            GlobalControlChord::CtrlX => Key::CtrlX,
            GlobalControlChord::Help => Key::Help,
        }),
        LiveInputOutput::Swallowed => None,
        LiveInputOutput::Passthrough(bytes) => match input {
            LiveInput::Pointer(pointer) => Some(Key::Pointer(*pointer)),
            LiveInput::Mouse { column, row } => Some(Key::Click {
                column: *column,
                row: *row,
            }),
            _ => terminal_copy_key(input).or_else(|| Some(passthrough_key(input, bytes))),
        },
    }
}

/// Maps each supported platform's terminal copy chord to a selection-aware
/// request. Windows retains Ctrl-C as a PTY SIGINT when there is no selection.
#[must_use]
pub fn terminal_copy_key(input: &LiveInput) -> Option<Key> {
    let LiveInput::Key(key) = input else {
        return None;
    };
    let only = |control, shift, super_| {
        key.modifiers.control == control
            && key.modifiers.shift == shift
            && key.modifiers.super_ == super_
            && !key.modifiers.alt
            && !key.modifiers.hyper
            && !key.modifiers.meta
    };
    // `adapt_key` canonicalizes a shifted ASCII letter to uppercase. Linux's
    // native copy chord includes Shift, while terminals that already resolve
    // the character can still supply lowercase. Keep the character spelling
    // protocol-independent without relaxing the platform modifier contract.
    let copy_character = matches!(key.code, KeyCode::Char('c' | 'C'));
    #[cfg(target_os = "macos")]
    let matches_copy = copy_character && only(false, false, true);
    #[cfg(target_os = "windows")]
    let matches_copy = copy_character && only(true, false, false);
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let matches_copy = copy_character && only(true, true, false);

    #[cfg(target_os = "windows")]
    let fallback = vec![3];
    #[cfg(not(target_os = "windows"))]
    let fallback = Vec::new();

    matches_copy.then_some(Key::TerminalCopy { fallback })
}

/// Map a non-prefix terminal input to the management `Key` vocabulary. The
/// process-wide classifier has already reserved the `Ctrl-O` prefix, so this
/// preserves the prior mapping for every other key and text/paste payload.
#[must_use]
pub fn passthrough_key(input: &LiveInput, bytes: Vec<u8>) -> Key {
    let key = match input {
        LiveInput::Key(key) => key,
        // Some terminal decoders preserve Return as its original byte instead
        // of emitting a semantic key event. Management modals must accept both
        // forms, otherwise Closeup actions appear to ignore Enter.
        LiveInput::Raw(bytes) if bytes.as_slice() == b"\r" || bytes.as_slice() == b"\n" => {
            return Key::Enter;
        }
        LiveInput::Text(text) if text == "\r" || text == "\n" => {
            return Key::Enter;
        }
        // A bracketed paste is delivered as one block. Carry the text so the
        // focused live pane wraps it in bracketed-paste markers before it reaches
        // the PTY (agents insert it instead of submitting each embedded newline)
        // and a management text input inserts it verbatim.
        LiveInput::Paste(_) => {
            return Key::Paste(String::from_utf8_lossy(&bytes).into_owned());
        }
        LiveInput::Raw(_) | LiveInput::Text(_) => {
            return Key::Passthrough(bytes);
        }
        LiveInput::Mouse { .. }
        | LiveInput::WheelUp { .. }
        | LiveInput::WheelDown { .. }
        | LiveInput::Pointer(_) => return Key::Other,
    };
    // Some terminal backends report an auto-repeat as the first observable
    // key event.  Treat it like a press so management controls (notably
    // Closeup's Enter action) are never dropped; only releases are inert.
    if matches!(key.kind, KeyEventKind::Release) {
        return Key::Other;
    }
    // Ctrl-A / Ctrl-E become semantic caret keys. A focused text field reads
    // them as emacs line-start / line-end; the reducer's navigation branch maps
    // `LineStart` back to the reserved `+ new session` action (IME-safe),
    // and `key_to_terminal_bytes` still forwards U+0001 / U+0005 to a focused
    // shell. `Home` / `End` carry the same split without the control modifier.
    let ctrl_only = key.modifiers.control
        && !key.modifiers.shift
        && !key.modifiers.alt
        && !key.modifiers.super_
        && !key.modifiers.hyper
        && !key.modifiers.meta;
    let plain_or_ctrl = key.modifiers == Modifiers::default() || ctrl_only;
    if (ctrl_only && key.code == KeyCode::Char('a'))
        || (plain_or_ctrl && key.code == KeyCode::Char('\u{1}'))
    {
        return Key::LineStart;
    }
    if (ctrl_only && key.code == KeyCode::Char('e'))
        || (plain_or_ctrl && key.code == KeyCode::Char('\u{5}'))
    {
        return Key::LineEnd;
    }
    // Shift+motion extends a selection in the focused input; a live shell still
    // receives movement via `key_to_terminal_bytes`. Handle these before the
    // generic modified-chord passthrough below swallows the Shift.
    let shift_only = key.modifiers.shift
        && !key.modifiers.control
        && !key.modifiers.alt
        && !key.modifiers.super_
        && !key.modifiers.hyper
        && !key.modifiers.meta;
    match key.code {
        KeyCode::Left if shift_only => return Key::SelectLeft,
        KeyCode::Right if shift_only => return Key::SelectRight,
        KeyCode::Home if shift_only => return Key::SelectHome,
        KeyCode::End if shift_only => return Key::SelectEnd,
        KeyCode::BackTab if shift_only || key.modifiers == Modifiers::default() => {
            return Key::BackTab;
        }
        _ => {}
    }
    // The live classifier has already encoded the original terminal input.
    // Keep modified chords opaque so this management-key adapter cannot drop
    // their Ctrl/Alt bytes before Closeup forwards them to the focused pane.
    // Crossterm reports Shift even though `Char` already carries the resulting
    // uppercase (or shifted-symbol) Unicode scalar.  It is text input, not an
    // opaque terminal chord, so pass it to management forms normally.
    if key.modifiers != Modifiers::default()
        && !(shift_only && matches!(key.code, KeyCode::Char(_)))
    {
        if let Some(action @ AppKey::SaveRoles) = classify_management_input(input.clone()) {
            return Key::Management {
                action,
                passthrough: bytes,
            };
        }
        return Key::Passthrough(bytes);
    }
    match key.code {
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::Delete => Key::Delete,
        KeyCode::Enter => Key::Enter,
        KeyCode::Tab => Key::Tab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Escape => Key::Escape,
        KeyCode::Char(ch) => Key::Char(ch),
        // Insert and function keys have no management action. Keep the
        // classifier's encoding (including backend-provided bytes) for the PTY.
        _ if !bytes.is_empty() => Key::Passthrough(bytes),
        _ => Key::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usecase::terminal_input::KeyEvent;

    #[test]
    fn line_edge_and_selection_keys_require_exact_ctrl_or_shift_modifiers() {
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            passthrough_key(
                &LiveInput::Key(KeyEvent::new(KeyCode::Char('a'), ctrl, KeyEventKind::Press)),
                vec![1],
            ),
            Key::LineStart
        );
        assert_eq!(
            passthrough_key(
                &LiveInput::Key(KeyEvent::new(KeyCode::Char('e'), ctrl, KeyEventKind::Press)),
                vec![5],
            ),
            Key::LineEnd
        );
        for extra in [
            Modifiers {
                control: true,
                shift: true,
                ..Modifiers::default()
            },
            Modifiers {
                control: true,
                alt: true,
                ..Modifiers::default()
            },
            Modifiers {
                control: true,
                super_: true,
                ..Modifiers::default()
            },
            Modifiers {
                control: true,
                hyper: true,
                ..Modifiers::default()
            },
            Modifiers {
                control: true,
                meta: true,
                ..Modifiers::default()
            },
        ] {
            assert!(matches!(
                passthrough_key(
                    &LiveInput::Key(KeyEvent::new(
                        KeyCode::Char('a'),
                        extra,
                        KeyEventKind::Press,
                    )),
                    vec![1],
                ),
                Key::Passthrough(_)
            ));
            assert!(matches!(
                passthrough_key(
                    &LiveInput::Key(KeyEvent::new(
                        KeyCode::Char('e'),
                        extra,
                        KeyEventKind::Press,
                    )),
                    vec![5],
                ),
                Key::Passthrough(_)
            ));
        }
    }

    #[test]
    fn selection_keys_require_exact_shift_modifier() {
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(
            passthrough_key(
                &LiveInput::Key(KeyEvent::new(KeyCode::Left, shift, KeyEventKind::Press)),
                b"\x1b[1;2D".to_vec(),
            ),
            Key::SelectLeft
        );
        for extra in [
            Modifiers {
                shift: true,
                control: true,
                ..Modifiers::default()
            },
            Modifiers {
                shift: true,
                alt: true,
                ..Modifiers::default()
            },
            Modifiers {
                shift: true,
                super_: true,
                ..Modifiers::default()
            },
            Modifiers {
                shift: true,
                hyper: true,
                ..Modifiers::default()
            },
            Modifiers {
                shift: true,
                meta: true,
                ..Modifiers::default()
            },
        ] {
            assert!(matches!(
                passthrough_key(
                    &LiveInput::Key(KeyEvent::new(KeyCode::Left, extra, KeyEventKind::Press)),
                    b"\x1b[1;6D".to_vec(),
                ),
                Key::Passthrough(_)
            ));
            assert!(matches!(
                passthrough_key(
                    &LiveInput::Key(KeyEvent::new(
                        KeyCode::Char('A'),
                        extra,
                        KeyEventKind::Press,
                    )),
                    b"A".to_vec(),
                ),
                Key::Passthrough(_)
            ));
        }
    }

    #[test]
    fn passthrough_key_covers_non_key_live_input_variants_and_modifiers() {
        use crate::usecase::terminal_input::{PointerEvent, PointerKind};

        assert_eq!(
            passthrough_key(&LiveInput::Raw(b"\r".to_vec()), b"\r".to_vec()),
            Key::Enter
        );
        assert_eq!(
            passthrough_key(&LiveInput::Raw(b"\n".to_vec()), b"\n".to_vec()),
            Key::Enter
        );
        assert_eq!(
            passthrough_key(&LiveInput::Text("\r".into()), b"\r".to_vec()),
            Key::Enter
        );
        assert_eq!(
            passthrough_key(&LiveInput::Text("\n".into()), b"\n".to_vec()),
            Key::Enter
        );
        assert_eq!(
            passthrough_key(&LiveInput::Paste(b"hi".to_vec()), b"hi".to_vec()),
            Key::Paste("hi".into())
        );
        assert_eq!(
            passthrough_key(&LiveInput::Raw(b"abc".to_vec()), b"abc".to_vec()),
            Key::Passthrough(b"abc".to_vec())
        );
        assert_eq!(
            passthrough_key(&LiveInput::Text("xyz".into()), b"xyz".to_vec()),
            Key::Passthrough(b"xyz".to_vec())
        );
        assert_eq!(
            passthrough_key(&LiveInput::Mouse { column: 1, row: 1 }, vec![]),
            Key::Other
        );
        assert_eq!(
            passthrough_key(
                &LiveInput::WheelUp {
                    column: 1,
                    row: 1,
                    notches: 1,
                },
                vec![],
            ),
            Key::Other
        );
        assert_eq!(
            passthrough_key(
                &LiveInput::WheelDown {
                    column: 1,
                    row: 1,
                    notches: 1,
                },
                vec![],
            ),
            Key::Other
        );
        assert_eq!(
            passthrough_key(
                &LiveInput::Pointer(PointerEvent {
                    kind: PointerKind::Down,
                    column: 1,
                    row: 1,
                }),
                vec![],
            ),
            Key::Other
        );
    }

    #[test]
    fn plain_function_and_insert_keys_keep_their_encoded_bytes() {
        let mut classifier = LiveInputClassifier::default();
        let mut classify = |code, kind, raw_bytes: &[u8]| {
            let mut event = KeyEvent::new(code, Modifiers::default(), kind);
            event.raw_bytes = raw_bytes.to_vec();
            classify_terminal_input(&mut classifier, Duration::ZERO, &LiveInput::Key(event))
        };
        for code in (1..=12).map(KeyCode::Function).chain([KeyCode::Insert]) {
            for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
                let bytes = crate::usecase::terminal_input::encode_key(&KeyEvent::new(
                    code,
                    Modifiers::default(),
                    kind,
                ));
                assert_eq!(classify(code, kind, &[]), Some(Key::Passthrough(bytes)));
            }
            assert_eq!(classify(code, KeyEventKind::Release, &[]), None);
        }
        assert_eq!(
            classify(KeyCode::Function(13), KeyEventKind::Press, &[]),
            Some(Key::Other)
        );
        assert_eq!(
            classify(KeyCode::Function(13), KeyEventKind::Press, b"\x1b[25~"),
            Some(Key::Passthrough(b"\x1b[25~".to_vec()))
        );
    }

    #[test]
    fn passthrough_key_covers_every_key_code_and_modifier_branch() {
        let plain = Modifiers::default();
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        let press = |code, mods, bytes: Vec<u8>| {
            passthrough_key(
                &LiveInput::Key(KeyEvent::new(code, mods, KeyEventKind::Press)),
                bytes,
            )
        };
        assert_eq!(
            passthrough_key(
                &LiveInput::Key(KeyEvent::new(
                    KeyCode::Char('a'),
                    plain,
                    KeyEventKind::Release
                )),
                vec![b'a'],
            ),
            Key::Other
        );
        assert_eq!(
            press(KeyCode::Char('\u{1}'), plain, vec![1]),
            Key::LineStart
        );
        assert_eq!(press(KeyCode::Char('\u{5}'), plain, vec![5]), Key::LineEnd);
        for (code, expected) in [
            (KeyCode::Right, Key::SelectRight),
            (KeyCode::Home, Key::SelectHome),
            (KeyCode::End, Key::SelectEnd),
            (KeyCode::BackTab, Key::BackTab),
        ] {
            assert_eq!(press(code, shift, vec![]), expected);
        }
        assert_eq!(press(KeyCode::BackTab, plain, vec![]), Key::BackTab);
        assert_eq!(
            press(KeyCode::Char('s'), ctrl, vec![0x13]),
            Key::Management {
                action: AppKey::SaveRoles,
                passthrough: vec![0x13],
            }
        );
        assert_eq!(press(KeyCode::Char('A'), shift, vec![b'A']), Key::Char('A'));
        for (code, expected) in [
            (KeyCode::Up, Key::Up),
            (KeyCode::Down, Key::Down),
            (KeyCode::PageUp, Key::PageUp),
            (KeyCode::PageDown, Key::PageDown),
            (KeyCode::Left, Key::Left),
            (KeyCode::Right, Key::Right),
            (KeyCode::Home, Key::Home),
            (KeyCode::End, Key::End),
            (KeyCode::Delete, Key::Delete),
            (KeyCode::Enter, Key::Enter),
            (KeyCode::Tab, Key::Tab),
            (KeyCode::Backspace, Key::Backspace),
            (KeyCode::Escape, Key::Escape),
            (KeyCode::Char('z'), Key::Char('z')),
            (KeyCode::Unknown, Key::Other),
        ] {
            assert_eq!(press(code, plain, vec![]), expected);
        }
    }
}
