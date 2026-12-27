//! Window-level key handling.

use super::*;

/// Window-level key fallback (`AppSpec::on_key`): Rune routes unhandled keys
/// here, even while nothing has focus, so Escape leaves focus mode from
/// anywhere. It runs after the focused control, so a text field keeps its
/// own Escape handling first.
pub(super) fn handle_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key != rune::Key::Escape {
        return false;
    }
    if s.share_open {
        s.share_open = false;
        s.share_form.copied = None;
        tx.focus("share-remote", true);
        tx.instant();
        return true;
    }
    if s.pairing_open {
        s.pairing_open = false;
        tx.focus("pair-open", true);
        tx.instant();
        return true;
    }
    let id = s.close_device();
    let Some(id) = id else {
        return false;
    };
    tx.focus(format!("focus-{id}"), true);
    tx.instant();
    true
}
