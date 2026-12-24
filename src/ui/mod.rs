pub mod app;
pub mod files_pane;
pub mod terminal_view;
pub mod tokens;

/// Asset path of the logo, served by `AppAssets`.
pub const LOGO: &str = "logo.svg";

use gpui_kit::component::button::Button;
use gpui_kit::{App, ElementId, KeyBinding, NoAction, Styled as _, actions};

/// A button with the hand cursor; the library's own keeps the arrow.
pub fn button(id: impl Into<ElementId>) -> Button {
    Button::new(id).cursor_pointer()
}

actions!(
    shuttle,
    [
        /// Focus the server search.
        FindServer,
        /// Open the form for a new server.
        NewServer,
        /// Edit the server of the current tab.
        EditServer,
        /// Name the current tab.
        RenameTab,
        /// Another tab to the same server.
        NewTab,
        CloseTab,
        NextTab,
        PrevTab,
        /// Search the scrollback of the current terminal.
        FindInTerminal,
        /// Close the topmost form or bar (Escape inside it).
        Dismiss,
        /// Show or hide the file pane.
        ToggleFiles,
    ]
);

/// Window-wide shortcuts. They are key bindings rather than key listeners so
/// they work wherever focus is, including when nothing is open yet.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-p", FindServer, None),
        KeyBinding::new("ctrl-shift-n", NewServer, None),
        KeyBinding::new("ctrl-shift-r", EditServer, None),
        KeyBinding::new("ctrl-shift-l", RenameTab, None),
        KeyBinding::new("ctrl-shift-t", NewTab, None),
        KeyBinding::new("ctrl-shift-w", CloseTab, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PrevTab, None),
        KeyBinding::new("ctrl-shift-f", FindInTerminal, None),
        KeyBinding::new("ctrl-shift-e", ToggleFiles, None),
        KeyBinding::new("escape", Dismiss, Some("ServerForm")),
        KeyBinding::new("escape", Dismiss, Some("TerminalSearch")),
        KeyBinding::new("escape", Dismiss, Some("FileDialog")),
        KeyBinding::new("escape", Dismiss, Some("TabName")),
        // The window root moves focus on Tab and copies on Ctrl+C. Inside the
        // terminal those keys belong to the remote shell.
        KeyBinding::new("tab", NoAction, Some("Terminal")),
        KeyBinding::new("shift-tab", NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-c", NoAction, Some("Terminal")),
        KeyBinding::new("cmd-c", NoAction, Some("Terminal")),
    ]);
}
