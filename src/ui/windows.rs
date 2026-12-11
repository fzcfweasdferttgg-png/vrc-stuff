//! Shared child-window specifications and the GUI-local open/focus registry.
//!
//! Every child shares the primary `GuiState` (and therefore the single
//! `UiSession`, capture client, and probe/preparation workers). Children have
//! no `poll` and no `setup`: only the primary window pumps intents and owns
//! the worker waker. Children also carry no owner/transient/modal or
//! always-on-top coupling — each native window is independent in the window
//! manager, and closing one drops only that child.

use rune::{Cx, El, SharedWindowSpec, Tx};

use super::state::{GuiState, WindowKey};
use super::views;

/// Build the shared secondary-window spec for `window`. Repeated opens of the
/// same key are prevented by [`open_or_focus`] via the GUI-local handle
/// registry, so Rune never sees a duplicate open key.
pub fn child_spec(window: WindowKey) -> SharedWindowSpec<GuiState> {
    debug_assert_ne!(window, WindowKey::Control);
    let view: fn(&GuiState, &mut Cx<GuiState>) -> El = match window {
        WindowKey::Control => views::control_view,
        WindowKey::Transcription => views::transcription_view,
        WindowKey::Settings => views::settings_view,
        WindowKey::ModelCatalog => views::catalog_view,
        WindowKey::Diagnostics => views::diagnostics_view,
    };
    SharedWindowSpec::new(window.key(), window.title(), window.size(), view)
        .min_size(window.min_size())
        .on_close(on_child_close)
}

/// Open `window` from Control, or focus/restore it when it is already open.
///
/// The handle returned by [`Tx::open_shared_window`] is recorded immediately
/// (before the native window finishes creating at the end of the turn), so
/// repeated presses in the same turn or later turns reuse the same window.
pub fn open_or_focus(state: &mut GuiState, tx: &mut Tx, window: WindowKey) {
    if window == WindowKey::Control {
        return;
    }
    if let Some(handle) = state.child_handle(window) {
        handle.open();
        // Only GUI-local window focus changed; no shared snapshot or view
        // input in peer windows depends on it.
        tx.local_only();
        return;
    }
    let handle = tx.open_shared_window(child_spec(window));
    if window == WindowKey::Settings {
        state.sync_provider_drafts();
    }
    state.register_child(window, handle);
}

/// Runs when a child window closes: drop its registry entry (and any open
/// select state) so closing affects only that child and a later open creates
/// a fresh native window with the same key.
fn on_child_close(state: &mut GuiState, tx: &mut Tx) {
    if let Some(window) = tx.window_key().and_then(WindowKey::from_key) {
        state.forget_child(window);
    }
}
