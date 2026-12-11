//! Home and a runtime-code theme share one window.
//!
//! Both Android (`NativeActivity`, one `ANativeWindow`) and Wayland require
//! swapping item trees on the existing `HomeWindow` rather than destroying and
//! recreating windows when moving between a custom theme Home and locked
//! launcher surfaces (Settings, review, folders, emergency Home).

use slint::ComponentHandle as _;
use slint::private_unstable_api::re_exports::{ItemTreeRc, VRc, WindowInner};

use super::HomeWindow;

/// The two item trees the window shows.
pub(crate) struct Trees {
    home: ItemTreeRc,
    theme: ItemTreeRc,
}

impl Trees {
    /// The tree `window` shows now.
    pub(crate) fn current(window: &HomeWindow) -> ItemTreeRc {
        WindowInner::from_pub(window.window()).component()
    }

    /// `home` is `HomeWindow`'s tree and `theme` the compiled code theme's.
    pub(crate) fn new(home: ItemTreeRc, theme: ItemTreeRc) -> Self {
        Self { home, theme }
    }

    /// Shows the compiled code theme in `window`, focusing its root key scope.
    pub(crate) fn show_theme(&self, window: &HomeWindow) {
        let inner = WindowInner::from_pub(window.window());
        if !VRc::ptr_eq(&inner.component(), &self.theme) {
            inner.set_component(&self.theme);
            inner.focus_next_item();
        }
    }

    /// Shows `HomeWindow`'s locked pages, restoring keyboard focus to `keys`.
    pub(crate) fn show_home(&self, window: &HomeWindow) {
        show_home_tree(window, &self.home);
    }
}

/// Restores `home` (`HomeWindow`'s tree) in `window`.
pub(crate) fn show_home_tree(window: &HomeWindow, home: &ItemTreeRc) {
    let inner = WindowInner::from_pub(window.window());
    if !VRc::ptr_eq(&inner.component(), home) {
        inner.set_component(home);
        window.invoke_focus_keys();
    }
}
