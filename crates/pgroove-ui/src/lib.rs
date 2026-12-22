//! gpui views built on gpui-kit.

mod activity_view;
mod commands;
mod connections;
mod dbeaver_dialog;
mod dialogs;
mod grid_pane;
mod mode;
mod object_actions;
mod palette;
mod plan_view;
mod profiles;
mod query_tab;
mod results;
mod schema_tree;
mod selection;
mod sessions;
mod settings_view;
mod sidebar;
mod sql_completion;
mod structure_view;
mod table_view;
mod tabs;
pub mod theme;
mod title_bar;
mod updates;
mod workspace;

#[cfg(test)]
mod ui_tests;

pub use workspace::Workspace;

use gpui_kit::{App, KeyBinding};

pub use query_tab::{CancelQuery, FormatSql, RunQuery, RunScript};
pub use sidebar::step_cursor;
pub use workspace::{CloseTab, NewTab, NextTab, OpenPalette, PrevTab, Startup, ToggleFullscreen};

/// The action and key context for a command name from `pgroove_core::keys`.
fn action_for(name: &str) -> Option<(Box<dyn gpui_kit::Action>, Option<&'static str>)> {
    Some(match name {
        "run_query" => (Box::new(RunQuery), None),
        "run_script" => (Box::new(RunScript), None),
        "cancel_query" => (Box::new(CancelQuery), Some("QueryTab")),
        "format_sql" => (Box::new(FormatSql), None),
        "open_palette" => (Box::new(OpenPalette), None),
        "toggle_fullscreen" => (Box::new(ToggleFullscreen), None),
        "new_tab" => (Box::new(NewTab), None),
        "close_tab" => (Box::new(CloseTab), None),
        "next_tab" => (Box::new(NextTab), None),
        "prev_tab" => (Box::new(PrevTab), None),
        _ => return None,
    })
}

/// Builds a binding; `None` when the command is unknown or the keystroke is invalid.
fn binding(name: &str, keystroke: &str, cx: &App) -> Option<KeyBinding> {
    let (action, context) = action_for(name)?;
    let predicate = match context {
        Some(c) => Some(std::rc::Rc::new(
            gpui_kit::KeyBindingContextPredicate::parse(c).ok()?,
        )),
        None => None,
    };
    KeyBinding::load(keystroke, action, predicate, false, None, cx).ok()
}

gpui_kit::actions!(app, [Quit, CloseWindow]);

/// Waits for the main window to open. Logs the outcome and quits the app when
/// the window fails to open. Resolves to whether the window opened.
pub fn finish_opening<T: 'static>(
    opened: gpui_kit::Task<anyhow::Result<T>>,
    cx: &mut App,
) -> gpui_kit::Task<bool> {
    cx.spawn(async move |cx| match opened.await {
        Ok(_) => {
            log::info!("pgroove started");
            true
        }
        Err(err) => {
            log::error!("failed to open window: {err:#}");
            cx.update(|cx| cx.quit());
            false
        }
    })
}

/// Registers key bindings (defaults plus the user's `keybindings.toml`); call once at startup.
pub fn init(cx: &mut App) {
    cx.set_global(mode::ReadOnlyMode(true));
    let overrides = pgroove_core::keys::default_path()
        .map(|p| {
            pgroove_core::keys::load_overrides(&p).unwrap_or_else(|e| {
                log::warn!("ignoring keybindings: {e:#}");
                Default::default()
            })
        })
        .unwrap_or_default();
    let (pairs, unknown) = pgroove_core::keys::resolve(&overrides);
    for name in unknown {
        log::warn!("keybindings: unknown command {name}");
    }
    let bindings: Vec<KeyBinding> = pairs
        .iter()
        .filter_map(|(name, key)| {
            let b = binding(name, key, cx);
            if b.is_none() {
                log::warn!("keybindings: invalid keystroke {key:?} for {name}");
            }
            b
        })
        .collect();
    cx.bind_keys(bindings);
    // Copy and select-all while a result grid has focus.
    cx.bind_keys([
        KeyBinding::new("ctrl-c", grid_pane::CopyCells, Some("ResultGrid")),
        KeyBinding::new("cmd-c", grid_pane::CopyCells, Some("ResultGrid")),
        KeyBinding::new(
            "ctrl-shift-c",
            grid_pane::CopyCellsWithHeaders,
            Some("ResultGrid"),
        ),
        KeyBinding::new(
            "cmd-shift-c",
            grid_pane::CopyCellsWithHeaders,
            Some("ResultGrid"),
        ),
        KeyBinding::new("ctrl-a", grid_pane::SelectAllCells, Some("ResultGrid")),
        KeyBinding::new("cmd-a", grid_pane::SelectAllCells, Some("ResultGrid")),
        // The kit moves by cell, page, and to the ends of the row; these go to the ends of
        // the grid and of the column, as in a spreadsheet.
        KeyBinding::new("ctrl-home", grid_pane::JumpFirst, Some("ResultGrid")),
        KeyBinding::new("ctrl-end", grid_pane::JumpLast, Some("ResultGrid")),
        KeyBinding::new("ctrl-up", grid_pane::JumpTop, Some("ResultGrid")),
        KeyBinding::new("ctrl-down", grid_pane::JumpBottom, Some("ResultGrid")),
        KeyBinding::new("ctrl-left", grid_pane::JumpRowStart, Some("ResultGrid")),
        KeyBinding::new("ctrl-right", grid_pane::JumpRowEnd, Some("ResultGrid")),
        KeyBinding::new("cmd-up", grid_pane::JumpTop, Some("ResultGrid")),
        KeyBinding::new("cmd-down", grid_pane::JumpBottom, Some("ResultGrid")),
        KeyBinding::new("cmd-left", grid_pane::JumpRowStart, Some("ResultGrid")),
        KeyBinding::new("cmd-right", grid_pane::JumpRowEnd, Some("ResultGrid")),
    ]);
    // Always a way to leave, whatever the window frame shows.
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("ctrl-q", Quit, None),
    ]);
    cx.set_menus([gpui_kit::Menu {
        name: "pgroove".into(),
        items: vec![gpui_kit::MenuItem::action("Quit pgroove", Quit)],
        disabled: false,
    }]);
    // Arrow keys move through the sidebar tree while it has focus.
    cx.bind_keys([
        KeyBinding::new("up", workspace::SidebarUp, Some("Sidebar")),
        KeyBinding::new("down", workspace::SidebarDown, Some("Sidebar")),
        KeyBinding::new("enter", workspace::SidebarActivate, Some("Sidebar")),
        KeyBinding::new("right", workspace::SidebarExpand, Some("Sidebar")),
        KeyBinding::new("left", workspace::SidebarCollapse, Some("Sidebar")),
    ]);
}

#[cfg(test)]
mod tests {
    use super::action_for;

    #[test]
    fn every_default_command_has_an_action() {
        for (name, _) in pgroove_core::keys::DEFAULTS {
            assert!(action_for(name).is_some(), "{name}");
        }
        assert!(action_for("nope").is_none());
        assert_eq!(action_for("cancel_query").unwrap().1, Some("QueryTab"));
    }
}
