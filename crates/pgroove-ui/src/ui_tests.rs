//! Headless window tests: the real workspace, rendered and driven through its commands.

use std::sync::Arc;

use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt;
use std::time::Duration;

use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Entity, TestAppContext, WindowBounds, WindowOptions,
    point, px, size,
};
use pgroove_core::data::TableRef;
use pgroove_core::history::{History, Snippets};
use pgroove_core::secrets::MemoryStore;
use pgroove_core::session::SessionState;
use pgroove_core::settings::Settings;
use pgroove_core::{ConnectionProfile, ProfileStore};

use crate::palette::PaletteCommand;
use crate::sessions::SessionStatus;
use crate::tabs::TabKind;
use crate::workspace::{Startup, Workspace};

struct Fixture {
    window: AnyWindowHandle,
    ws: Entity<Workspace>,
    _dir: tempfile::TempDir,
}

/// Settings that keep a test off the network and away from the user's files.
fn quiet_settings() -> Settings {
    Settings {
        check_for_updates: false,
        dbeaver_import_offered: true,
        ..Default::default()
    }
}

fn open(cx: &mut TestAppContext, profiles: Vec<ConnectionProfile>) -> Fixture {
    // Database work runs on tokio threads and wakes UI tasks from there.
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let mut store = ProfileStore::load(dir.path().join("connections.toml")).unwrap();
    for p in profiles {
        store.upsert(None, p).unwrap();
    }
    let runtime = Arc::new(tokio::runtime::Runtime::new().unwrap());
    let settings = quiet_settings();
    let opened = cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::install(cx);
        crate::theme::apply(&settings, None, cx);
        crate::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(1280.), px(800.)),
            })),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| {
                Workspace::new(
                    store,
                    Arc::new(MemoryStore::default()),
                    runtime,
                    Startup {
                        session: SessionState::default(),
                        session_path: None,
                        settings,
                        settings_path: None,
                    },
                    window,
                    cx,
                )
            })
        })
    });
    // The window opens on a later turn of the loop.
    let (window, ws) = cx
        .foreground_executor()
        .block_test(opened)
        .expect("open test window");
    // The workspace loads the user's history and snippets; keep tests from writing them.
    cx.read(|cx| {
        let ws = ws.read(cx);
        *ws.history.lock().unwrap() = History::in_memory();
        *ws.snippets.lock().unwrap() = Snippets::in_memory();
    });
    let mut f = Fixture {
        window,
        ws,
        _dir: dir,
    };
    f.frame(cx);
    f
}

impl Fixture {
    fn frame(&mut self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }

    fn command(&mut self, cx: &mut TestAppContext, cmd: PaletteCommand) {
        let ws = self.ws.clone();
        cx.update_window(self.window, |_, window, cx| {
            ws.update(cx, |ws, cx| ws.run_command(cmd, window, cx))
        })
        .unwrap();
        self.frame(cx);
    }

    /// Runs `f` on the workspace inside the window, then renders.
    fn with<R>(
        &mut self,
        cx: &mut TestAppContext,
        f: impl FnOnce(&mut Workspace, &mut gpui_kit::Window, &mut gpui_kit::Context<Workspace>) -> R,
    ) -> R {
        let ws = self.ws.clone();
        let r = cx
            .update_window(self.window, |_, window, cx| {
                ws.update(cx, |ws, cx| f(ws, window, cx))
            })
            .unwrap();
        self.frame(cx);
        r
    }

    fn read<R>(&self, cx: &mut TestAppContext, f: impl FnOnce(&Workspace, &App) -> R) -> R {
        cx.read(|cx| f(self.ws.read(cx), cx))
    }

    /// Renders until `done` holds; database work runs on tokio threads, outside the
    /// test executor, so this waits in real time.
    fn wait(
        &mut self,
        cx: &mut TestAppContext,
        what: &str,
        done: impl Fn(&Workspace, &App) -> bool,
    ) {
        for _ in 0..1000 {
            self.frame(cx);
            if self.read(cx, &done) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    fn active_query(&self, cx: &mut TestAppContext) -> Entity<crate::query_tab::QueryTab> {
        self.read(cx, |ws, _| ws.active_query())
            .expect("a query tab")
    }

    fn query_idle(&mut self, cx: &mut TestAppContext) -> (Option<String>, usize) {
        let q = self.active_query(cx);
        self.wait(cx, "the query to finish", |_, cx| {
            !q.read(cx).test_state().0
        });
        let (_, error, rows) = cx.read(|cx| q.read(cx).test_state());
        (error, rows)
    }

    fn set_sql(&mut self, cx: &mut TestAppContext, sql: &str) {
        let q = self.active_query(cx);
        let sql = sql.to_string();
        cx.update_window(self.window, |_, window, cx| {
            q.update(cx, |q, cx| q.set_text(&sql, window, cx))
        })
        .unwrap();
        self.frame(cx);
    }

    fn tab_kinds(&self, cx: &mut TestAppContext) -> Vec<&'static str> {
        self.read(cx, |ws, _| {
            ws.tabs
                .iter()
                .map(|t| match t {
                    TabKind::Query(..) => "query",
                    TabKind::Activity(..) => "activity",
                    TabKind::Table(..) => "table",
                    TabKind::Settings(_) => "settings",
                })
                .collect()
        })
    }

    fn sessions_len(&self, cx: &mut TestAppContext) -> usize {
        self.read(cx, |ws, _| ws.sessions.len())
    }
}

fn profile(name: &str, port: u16) -> ConnectionProfile {
    ConnectionProfile {
        name: name.into(),
        host: "127.0.0.1".into(),
        port,
        user: "postgres".into(),
        database: "postgres".into(),
        ..Default::default()
    }
}

/// The server from `PGROOVE_TEST_PG=host:port:user:password:db`, with its password.
fn live_profile() -> Option<(ConnectionProfile, String)> {
    let spec = std::env::var("PGROOVE_TEST_PG").ok()?;
    let f: Vec<&str> = spec.splitn(5, ':').collect();
    let p = ConnectionProfile {
        name: "live".into(),
        host: f[0].into(),
        port: f[1].parse().unwrap(),
        user: f[2].into(),
        database: f[4].into(),
        ..Default::default()
    };
    Some((p, f[3].to_string()))
}

#[gpui_kit::test]
fn commands_open_tabs_and_dialogs(cx: &mut TestAppContext) {
    let mut grouped = profile("grouped", 1);
    grouped.group = "Team".into();
    let mut f = open(cx, vec![profile("plain", 1), grouped]);
    assert_eq!(f.tab_kinds(cx), ["query"]);

    f.command(cx, PaletteCommand::NewQuery);
    f.command(cx, PaletteCommand::OpenSettings);
    f.command(cx, PaletteCommand::OpenSettings);
    assert_eq!(f.tab_kinds(cx), ["query", "query", "settings"]);

    // Query commands fall back to a query tab when the settings tab is in front.
    f.command(cx, PaletteCommand::ShowHistory);
    f.command(cx, PaletteCommand::ShowSnippets);
    f.set_sql(cx, "select 1 from t where a=1");
    f.command(cx, PaletteCommand::FormatSql);
    assert_eq!(f.query_idle(cx), (None, 0));
    f.command(cx, PaletteCommand::RunQuery);
    let not_connected = Some("Connect to a database first.".to_string());
    assert_eq!(f.query_idle(cx), (not_connected, 0));
    f.command(cx, PaletteCommand::RunScript);
    f.command(cx, PaletteCommand::ExplainQuery);
    f.command(cx, PaletteCommand::NewConnection);
    f.with(cx, |ws, window, cx| ws.open_palette(window, cx));

    // Without a session these do nothing.
    f.command(cx, PaletteCommand::OpenActivity);
    f.command(cx, PaletteCommand::Disconnect);
    f.command(cx, PaletteCommand::RefreshTree);
    assert_eq!(f.tab_kinds(cx), ["query", "query", "settings"]);
}

#[gpui_kit::test]
fn read_only_mode_toggles(cx: &mut TestAppContext) {
    let mut f = open(cx, Vec::new());
    let read_only =
        |cx: &mut TestAppContext| cx.read(|cx| cx.global::<crate::mode::ReadOnlyMode>().0);
    assert!(read_only(cx));
    f.command(cx, PaletteCommand::ToggleReadOnly);
    assert!(!read_only(cx));
    f.command(cx, PaletteCommand::ToggleReadOnly);
    assert!(read_only(cx));
}

#[gpui_kit::test]
fn a_refused_connection_shows_as_failed(cx: &mut TestAppContext) {
    // Port 1 on loopback refuses at once.
    let mut f = open(cx, vec![profile("down", 1)]);
    f.command(cx, PaletteCommand::Connect("down".into()));
    f.wait(cx, "the connection to fail", |ws, _| {
        ws.sessions
            .iter()
            .any(|s| matches!(s.status, SessionStatus::Failed(_)))
    });
    // Render with the failed session so the Reconnect toolbar button is built, then retry.
    f.frame(cx);
    f.command(cx, PaletteCommand::Reconnect);
    f.wait(cx, "the reconnect attempt to fail", |ws, _| {
        ws.sessions
            .iter()
            .any(|s| s.connect_gen >= 2 && matches!(s.status, SessionStatus::Failed(_)))
    });
    f.command(cx, PaletteCommand::Disconnect);
    assert!(f.read(cx, |ws, _| ws.sessions.is_empty()));
}

/// Runs against a live server when `PGROOVE_TEST_PG` is set.
#[gpui_kit::test]
fn a_live_session_browses_and_queries(cx: &mut TestAppContext) {
    let Some((p, password)) = live_profile() else {
        return;
    };
    let mut f = open(cx, vec![p.clone()]);
    if !password.is_empty() {
        f.read(cx, |ws, _| ws.secrets.set(&p.name, &password))
            .unwrap();
    }
    f.command(cx, PaletteCommand::Connect(p.name.clone()));
    f.wait(cx, "the session to connect", |ws, _| {
        ws.sessions.iter().any(|s| s.client.is_some())
    });
    let (sid, client) = f.read(cx, |ws, _| {
        let s = &ws.sessions[0];
        (s.id, s.client.clone().unwrap())
    });
    // Sessions start read-only; the setup lifts that for its own statements only.
    f.read(cx, |ws, _| ws.runtime.clone()).block_on(async {
        for sql in [
            "set default_transaction_read_only = off",
            "create schema if not exists pgroove_ui_t; \
             drop table if exists pgroove_ui_t.items; \
             create table pgroove_ui_t.items (id int primary key, name text); \
             insert into pgroove_ui_t.items select g, 'n' || g from generate_series(1, 30) g",
            "set default_transaction_read_only = on",
        ] {
            client.batch_execute(sql).await.unwrap();
        }
    });
    f.command(cx, PaletteCommand::RefreshTree);

    // A query tab bound to the session runs a statement, a script and a plan.
    f.set_sql(cx, "select * from pgroove_ui_t.items order by id");
    f.command(cx, PaletteCommand::RunQuery);
    assert_eq!(f.query_idle(cx), (None, 30));
    f.command(cx, PaletteCommand::ExplainQuery);
    assert_eq!(f.query_idle(cx).0, None);
    f.set_sql(cx, "select 1; select nope");
    f.command(cx, PaletteCommand::RunScript);
    assert!(f.query_idle(cx).0.is_some());

    // Table data, structure and server activity open as tabs.
    let table = TableRef::new("pgroove_ui_t", "items");
    f.with(cx, |ws, window, cx| {
        ws.open_table(sid, table.clone(), window, cx)
    });
    // Also render the editable toolbar (with disabled Review/Discard when pending == 0).
    f.command(cx, PaletteCommand::ToggleReadOnly);
    f.command(cx, PaletteCommand::ToggleReadOnly);
    f.with(cx, |ws, window, cx| {
        ws.open_structure(sid, table, window, cx)
    });
    f.command(cx, PaletteCommand::OpenActivity);
    for _ in 0..20 {
        f.frame(cx);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(f.tab_kinds(cx), ["query", "table", "activity"]);

    // Reconnecting in place keeps all open tabs and gives them a fresh connection.
    let gen_before = f.read(cx, |ws, _| ws.sessions[0].connect_gen);
    f.command(cx, PaletteCommand::Reconnect);
    f.wait(cx, "in-place reconnect to finish", |ws, _| {
        ws.sessions
            .iter()
            .any(|s| s.connect_gen > gen_before && s.client.is_some())
    });
    assert_eq!(f.tab_kinds(cx), ["query", "table", "activity"]);

    // Staging an edit marks the table tab dirty and blocks silent close behind a confirmation dialog.
    f.with(cx, |ws, _, cx| {
        if let TabKind::Table(v, _) = &ws.tabs[1] {
            v.update(cx, |v, cx| v.stage_delete_row(0, cx));
        }
    });
    f.frame(cx);
    f.with(cx, |ws, window, cx| ws.request_close_tab(1, window, cx));
    assert_eq!(f.tab_kinds(cx), ["query", "table", "activity"]);
    f.with(cx, |_, window, cx| window.close_dialog(cx));
    f.with(cx, |ws, window, cx| {
        ws.request_retain_tabs(|_| false, window, cx)
    });
    assert_eq!(f.tab_kinds(cx), ["query", "table", "activity"]);
    f.with(cx, |_, window, cx| window.close_dialog(cx));

    // Disconnecting a session with staged edits also asks before closing tabs.
    f.command(cx, PaletteCommand::Disconnect);
    assert_eq!(f.sessions_len(cx), 1);
    f.with(cx, |_, window, cx| window.close_dialog(cx));

    // Folding the connection and collapsing all keeps the session and open tabs alive.
    f.with(cx, |ws, _, cx| {
        ws.toggle_connection_fold(&p.name, cx);
        ws.toggle_database_fold(&p.name, &p.database, cx);
    });
    f.frame(cx);
    assert_eq!(f.sessions_len(cx), 1);
    assert_eq!(f.tab_kinds(cx), ["query", "table", "activity"]);
    // Unfolding restores visibility, then collapse_all folds everything without closing tabs.
    f.with(cx, |ws, _, cx| {
        ws.toggle_connection_fold(&p.name, cx);
        ws.toggle_database_fold(&p.name, &p.database, cx);
    });
    f.frame(cx);
    f.with(cx, |ws, _, cx| ws.collapse_all_sidebar(cx));
    f.frame(cx);
    assert_eq!(f.sessions_len(cx), 1);
    assert_eq!(f.tab_kinds(cx), ["query", "table", "activity"]);

    // Filtering by a database/object name works while the session is open.
    f.with(cx, |ws, window, cx| {
        ws.tree_filter
            .update(cx, |i, cx| i.set_value("pg_class", window, cx));
        ws.apply_tree_filter(cx);
    });
    f.frame(cx);
    f.with(cx, |ws, window, cx| {
        ws.tree_filter
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        ws.apply_tree_filter(cx);
    });
    f.frame(cx);

    // Clear staged edit so disconnect proceeds cleanly after drop test.
    f.with(cx, |ws, _, cx| {
        if let TabKind::Table(v, _) = &ws.tabs[1] {
            v.update(cx, |v, cx| v.stage_delete_row(0, cx));
        }
    });

    // Terminating the backend from SQL triggers drop detection on the session.
    let new_client = f.read(cx, |ws, _| ws.sessions[0].client.clone().unwrap());
    let _ = f.read(cx, |ws, _| ws.runtime.clone()).block_on(async {
        new_client
            .batch_execute("select pg_terminate_backend(pg_backend_pid())")
            .await
    });
    f.wait(cx, "dropped connection to surface as failed", |ws, _| {
        ws.sessions
            .iter()
            .any(|s| s.client.is_none() && matches!(s.status, SessionStatus::Failed(_)))
    });

    f.command(cx, PaletteCommand::Disconnect);
    assert!(f.read(cx, |ws, _| ws.sessions.is_empty()));
}

#[gpui_kit::test]
fn opening_reports_whether_the_window_opened(cx: &mut TestAppContext) {
    let ok = cx.update(|cx| crate::finish_opening(gpui_kit::Task::ready(Ok(())), cx));
    assert!(cx.foreground_executor().block_test(ok));
    let failed = cx.update(|cx| {
        crate::finish_opening::<()>(
            gpui_kit::Task::ready(Err(anyhow::anyhow!("no display"))),
            cx,
        )
    });
    assert!(!cx.foreground_executor().block_test(failed));
}

/// A point in the empty stretch of the title bar, left of the palette button.
fn title_gap(window: &mut gpui_kit::Window) -> gpui_kit::Point<gpui_kit::Pixels> {
    let palette = window.find("palette").bounds();
    gpui_kit::point(palette.origin.x - gpui_kit::px(60.), palette.center().y)
}

/// The test window leaves moving and zooming unimplemented, so reaching either panics.
fn reaches_the_window(f: impl FnOnce()) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err()
}

#[gpui_kit::test]
fn dragging_the_empty_title_bar_moves_the_window(cx: &mut TestAppContext) {
    let mut f = open(cx, vec![]);
    f.frame(cx);
    assert!(reaches_the_window(|| {
        cx.update_window(f.window, |_, window, cx| {
            let from = title_gap(window);
            let to = from + gpui_kit::point(gpui_kit::px(40.), gpui_kit::px(0.));
            window.drag(from, to, cx);
        })
        .unwrap();
    }));
}

/// Only Linux zooms from the app; elsewhere the platform handles the double click.
#[cfg(target_os = "linux")]
#[gpui_kit::test]
fn double_clicking_the_empty_title_bar_zooms_the_window(cx: &mut TestAppContext) {
    let f = open(cx, vec![]);
    let mut window = gpui_kit::VisualTestContext::from_window(f.window, cx);
    let position = window.update(|window, cx| {
        window.render_frame(cx);
        title_gap(window)
    });
    assert!(reaches_the_window(|| {
        for click_count in 1..=2 {
            window.simulate_event(gpui_kit::MouseDownEvent {
                position,
                button: gpui_kit::MouseButton::Left,
                modifiers: Default::default(),
                click_count,
                first_mouse: false,
            });
            window.simulate_event(gpui_kit::MouseUpEvent {
                position,
                button: gpui_kit::MouseButton::Left,
                modifiers: Default::default(),
                click_count,
            });
        }
    }));
}

#[cfg(target_os = "linux")]
#[gpui_kit::test]
fn client_decorated_title_bar_renders_window_controls(cx: &mut TestAppContext) {
    let f = open(cx, vec![]);
    cx.simulate_window_decorations_change(
        f.window,
        gpui_kit::Decorations::Client {
            tiling: gpui_kit::Tiling::default(),
        },
    );
    let mut window = gpui_kit::VisualTestContext::from_window(f.window, cx);
    let palette = window.update(|window, cx| {
        window.render_frame(cx);
        window.find("palette").bounds()
    });

    let click_at = |window: &mut gpui_kit::VisualTestContext, offset_x: f32| {
        let position =
            gpui_kit::point(palette.right() + gpui_kit::px(offset_x), palette.center().y);
        window.simulate_event(gpui_kit::MouseDownEvent {
            position,
            button: gpui_kit::MouseButton::Left,
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        });
        window.simulate_event(gpui_kit::MouseUpEvent {
            position,
            button: gpui_kit::MouseButton::Left,
            modifiers: Default::default(),
            click_count: 1,
        });
    };

    // After palette + pr_4 (16px): minimize (+28), maximize (+56), close (+84).
    // Clicking maximize hits `zoom_window()` (unimplemented on TestWindow).
    assert!(reaches_the_window(|| click_at(&mut window, 56.)));
    // Clicking minimize hits `minimize_window()`.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| click_at(&mut window, 28.)));
    // Clicking close hits `remove_window()`.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| click_at(&mut window, 84.)));
}

struct UnavailableSecrets;
impl pgroove_core::secrets::SecretStore for UnavailableSecrets {
    fn get(&self, _name: &str) -> anyhow::Result<Option<String>> {
        anyhow::bail!("no credential store")
    }
    fn set(&self, _name: &str, _password: &str) -> anyhow::Result<()> {
        anyhow::bail!("no credential store")
    }
    fn delete(&self, _name: &str) -> anyhow::Result<()> {
        anyhow::bail!("no credential store")
    }
}

#[gpui_kit::test]
fn unavailable_secret_store_still_attempts_connection(cx: &mut TestAppContext) {
    let mut f = open(cx, vec![profile("down", 1)]);
    f.with(cx, |ws, _, _| ws.secrets = Arc::new(UnavailableSecrets));
    f.command(cx, PaletteCommand::Connect("down".into()));
    f.wait(cx, "the connection to fail at TCP, not secrets", |ws, _| {
        ws.sessions.iter().any(|s| match &s.status {
            SessionStatus::Failed(err) => !err.contains("no credential store"),
            _ => false,
        })
    });
}

#[gpui_kit::test]
fn tabs_can_be_reordered(cx: &mut TestAppContext) {
    let mut f = open(cx, Vec::new());
    f.command(cx, PaletteCommand::NewQuery);
    f.command(cx, PaletteCommand::OpenSettings);
    assert_eq!(f.tab_kinds(cx), ["query", "query", "settings"]);
    assert_eq!(f.read(cx, |ws, _| ws.active_tab), 2);

    // Drag the active Settings tab (index 2) onto the left side of tab 0.
    f.frame(cx);
    cx.update_window(f.window, |_, window, cx| {
        let tab2 = window.find(("close", 2usize)).bounds();
        let tab0 = window.find(("close", 0usize)).bounds();
        let from = gpui_kit::point(tab2.origin.x - gpui_kit::px(30.), tab2.center().y);
        let to = gpui_kit::point(tab0.origin.x - gpui_kit::px(50.), tab0.center().y);
        window.drag(from, to, cx);
    })
    .unwrap();
    f.frame(cx);
    assert_eq!(f.tab_kinds(cx), ["settings", "query", "query"]);
    assert_eq!(f.read(cx, |ws, _| ws.active_tab), 0);

    // Move middle query tab before Settings: Settings shifts to index 1.
    f.with(cx, |ws, _, cx| ws.move_tab(1, 0, cx));
    assert_eq!(f.tab_kinds(cx), ["query", "settings", "query"]);
    assert_eq!(f.read(cx, |ws, _| ws.active_tab), 1);

    // Out-of-bounds and no-op moves leave state intact.
    f.with(cx, |ws, _, cx| {
        ws.move_tab(1, 1, cx);
        ws.move_tab(0, 99, cx);
    });
    assert_eq!(f.tab_kinds(cx), ["query", "settings", "query"]);
    assert_eq!(f.read(cx, |ws, _| ws.active_tab), 1);

    // Right-clicking a tab builds the TabBar context menu.
    let mut window = gpui_kit::VisualTestContext::from_window(f.window, cx);
    let pos = window.update(|window, cx| {
        window.render_frame(cx);
        let tab0 = window.find(("close", 0usize)).bounds();
        gpui_kit::point(tab0.origin.x - gpui_kit::px(30.), tab0.center().y)
    });
    window.simulate_event(gpui_kit::MouseDownEvent {
        position: pos,
        button: gpui_kit::MouseButton::Right,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    window.simulate_event(gpui_kit::MouseUpEvent {
        position: pos,
        button: gpui_kit::MouseButton::Right,
        modifiers: Default::default(),
        click_count: 1,
    });
    window.update(|window, cx| window.render_frame(cx));
}

#[gpui_kit::test]
fn startup_focus_and_tab_shortcuts_work_immediately(cx: &mut TestAppContext) {
    let mut f = open(cx, Vec::new());
    f.frame(cx);
    // The initial query editor has focus right away, without a first click.
    let focused = cx
        .update_window(f.window, |_, window, cx| window.focused(cx).is_some())
        .unwrap();
    assert!(focused);

    let mut window = gpui_kit::VisualTestContext::from_window(f.window, cx);
    window.dispatch_action(crate::NewTab);
    window.update(|window, cx| window.render_frame(cx));
    assert_eq!(f.tab_kinds(cx), ["query", "query"]);
    assert_eq!(f.read(cx, |ws, _| ws.active_tab), 1);

    window.dispatch_action(crate::NextTab);
    assert_eq!(f.read(cx, |ws, _| ws.active_tab), 0);

    window.dispatch_action(crate::PrevTab);
    assert_eq!(f.read(cx, |ws, _| ws.active_tab), 1);

    // Close both tabs via CloseTab; focus stays on the workspace root so NewTab still works.
    window.dispatch_action(crate::CloseTab);
    assert_eq!(f.tab_kinds(cx), ["query"]);
    window.dispatch_action(crate::CloseTab);
    assert!(f.tab_kinds(cx).is_empty());
    window.dispatch_action(crate::CloseTab);
    assert!(f.tab_kinds(cx).is_empty());

    window.dispatch_action(crate::NewTab);
    assert_eq!(f.tab_kinds(cx), ["query"]);
}

#[gpui_kit::test]
fn connection_tree_filters_groups_and_folds_without_disconnecting(cx: &mut TestAppContext) {
    let mut prod = profile("Prod EU", 1);
    prod.group = "Production".into();
    prod.host = "prod.internal".into();
    let mut dev = profile("Dev Local", 1);
    dev.group = "Development".into();
    let mut staging = profile("Staging", 1);
    staging.group = "Development".into();

    let mut f = open(cx, vec![prod.clone(), dev.clone(), staging]);
    f.frame(cx);

    // Connected-only with no active sessions renders the empty connected state.
    f.with(cx, |ws, _, cx| ws.toggle_connected_only(cx));
    f.frame(cx);
    assert!(f.read(cx, |ws, _| ws.connected_only));

    // Open one session (refused on port 1 -> Failed), then fold/unfold without closing it.
    f.command(cx, PaletteCommand::Connect("Prod EU".into()));
    f.wait(cx, "session to fail", |ws, _| {
        ws.sessions
            .iter()
            .any(|s| matches!(s.status, SessionStatus::Failed(_)))
    });
    f.frame(cx);
    f.with(cx, |ws, _, cx| ws.toggle_connection_fold("Prod EU", cx));
    f.frame(cx);
    assert_eq!(f.sessions_len(cx), 1);
    assert!(f.read(cx, |ws, _| ws.collapsed_connections.contains("Prod EU")));

    // Filtering by host/group/name narrows the tree and auto-expands matches.
    f.with(cx, |ws, _, cx| ws.toggle_connected_only(cx));
    f.with(cx, |ws, window, cx| {
        ws.tree_filter
            .update(cx, |i, cx| i.set_value("prod.internal", window, cx));
        ws.apply_tree_filter(cx);
    });
    f.frame(cx);
    f.with(cx, |ws, window, cx| {
        ws.tree_filter
            .update(cx, |i, cx| i.set_value("no-such-match", window, cx));
        ws.apply_tree_filter(cx);
    });
    f.frame(cx);
    f.with(cx, |ws, window, cx| {
        ws.tree_filter
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        ws.apply_tree_filter(cx);
    });

    // Duplicating a profile opens the prefilled form dialog.
    f.with(cx, |ws, window, cx| {
        ws.duplicate_profile(dev.clone(), window, cx)
    });
    f.frame(cx);
    f.with(cx, |_, window, cx| window.close_dialog(cx));

    // Keyboard navigation folds/unfolds groups, connections, and databases without disconnecting.
    f.with(cx, |ws, window, cx| {
        window.focus(&ws.sidebar_focus, cx);
    });
    {
        let mut window = gpui_kit::VisualTestContext::from_window(f.window, cx);
        // Row 0: Development group -> collapse then expand.
        window.dispatch_action(crate::workspace::SidebarDown);
        window.dispatch_action(crate::workspace::SidebarCollapse);
        assert!(window.read_entity(&f.ws, |ws, _| {
            ws.collapsed_groups.contains("development")
        }));
        window.dispatch_action(crate::workspace::SidebarExpand);
        assert!(!window.read_entity(&f.ws, |ws, _| {
            ws.collapsed_groups.contains("development")
        }));
        // Row 1: Dev Local (disconnected) -> expand connects it.
        window.dispatch_action(crate::workspace::SidebarDown);
        window.dispatch_action(crate::workspace::SidebarExpand);
    }
    f.wait(cx, "dev session to fail", |ws, _| {
        ws.sessions
            .iter()
            .filter(|s| matches!(s.status, SessionStatus::Failed(_)))
            .count()
            == 2
    });
    {
        let mut window = gpui_kit::VisualTestContext::from_window(f.window, cx);
        // Active connection folds on SidebarCollapse without disconnecting.
        window.dispatch_action(crate::workspace::SidebarCollapse);
        assert_eq!(window.read_entity(&f.ws, |ws, _| ws.sessions.len()), 2);
        assert!(window.read_entity(&f.ws, |ws, _| {
            ws.collapsed_connections.contains("Dev Local")
        }));
        window.dispatch_action(crate::workspace::SidebarExpand);
        assert!(!window.read_entity(&f.ws, |ws, _| {
            ws.collapsed_connections.contains("Dev Local")
        }));
        // Next row is Dev Local's failed database: collapse folds it, activate reconnects it.
        window.dispatch_action(crate::workspace::SidebarDown);
        window.dispatch_action(crate::workspace::SidebarCollapse);
        assert!(window.read_entity(&f.ws, |ws, _| {
            ws.collapsed_databases
                .contains(&("Dev Local".into(), "postgres".into()))
        }));
        window.dispatch_action(crate::workspace::SidebarActivate);
        assert!(!window.read_entity(&f.ws, |ws, _| {
            ws.collapsed_databases
                .contains(&("Dev Local".into(), "postgres".into()))
        }));
    }
    // Explicit profile disconnect closes only that profile (and no-ops on an idle one).
    f.with(cx, |ws, window, cx| {
        ws.request_close_profile("Staging".into(), window, cx);
        ws.request_close_profile("Dev Local".into(), window, cx);
    });
    assert_eq!(f.sessions_len(cx), 1);

    // Group disconnect closes remaining sessions in that group explicitly.
    f.with(cx, |ws, window, cx| {
        ws.request_close_group("production", window, cx)
    });
    assert_eq!(f.sessions_len(cx), 0);
    assert!(f.read(cx, |ws, _| ws.collapsed_connections.is_empty()));
}
