//! One SQL editor tab: editor, run/explain, results, history and snippets.

use std::sync::{Arc, Mutex};

use crate::dialogs::DialogActions;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::highlighter::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{Editor, EditorState, Input, InputState, RopeExt};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::*;
use gpui_kit::*;
use pgroove_core::cursor::{MAX_LOADED_ROWS, RowCursor};
use pgroove_core::explain::Plan;
use pgroove_core::history::{self, History, HistoryEntry, Snippets};
use pgroove_core::query::{self, QueryError, QueryOutput, ResultSet};
use pgroove_core::secrets::SecretStore;
use pgroove_core::sqlsplit::RunScope;
use pgroove_core::structure::format_bytes;
use tokio::runtime::Runtime;

use crate::grid_pane::GridPane;
use crate::sql_completion::{SharedIndex, SqlCompletions};

actions!(query_tab, [RunQuery, RunScript, CancelQuery, FormatSql]);

/// What a tab needs to open a cursor on its own connection (a cursor lives in a transaction,
/// so it cannot share the session's connection with other tabs).
#[derive(Clone)]
pub struct ConnectSpec {
    pub profile: pgroove_core::ConnectionProfile,
    pub secrets: Arc<dyn SecretStore>,
}

/// How a run ended up being served.
enum Served {
    /// A cursor, with its first batch.
    Cursor(RowCursor, Arc<ResultSet>, std::time::Duration),
    /// The ordinary limited run (scripts, statements a cursor can't read).
    Plain(QueryOutput),
}

/// A fetched batch of rows, and whether the result is now complete.
type Batch = (Vec<Vec<Option<String>>>, bool);

/// The open cursor of the shown result.
type SharedCursor = Arc<tokio::sync::Mutex<RowCursor>>;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RunState {
    Idle,
    Running,
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BottomTab {
    Results,
    Messages,
    Plan,
}

/// Failure of a run: display text plus the error span in the executed SQL.
pub struct RunFailure {
    pub text: String,
    pub span: Option<std::ops::Range<usize>>,
}

/// Splits a task result into success or a failure with the error's source span.
pub fn split_result<T>(
    r: Result<anyhow::Result<T>, tokio::task::JoinError>,
    sql: &str,
) -> Result<T, RunFailure> {
    match r {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            let span = e.downcast_ref::<QueryError>().and_then(|q| q.span_in(sql));
            Err(RunFailure {
                text: format!("{e:#}"),
                span,
            })
        }
        Err(e) => Err(RunFailure {
            text: e.to_string(),
            span: None,
        }),
    }
}

/// First line of a statement, shortened for list display.
pub fn one_line(sql: &str, max: usize) -> String {
    let first = sql
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if first.chars().count() > max {
        format!("{}…", first.chars().take(max).collect::<String>())
    } else {
        first.to_string()
    }
}

pub struct QueryTab {
    runtime: Arc<Runtime>,
    client: Option<Arc<pgroove_core::Client>>,
    editor: Entity<EditorState>,
    results: Entity<GridPane>,
    run: RunState,
    output: Option<QueryOutput>,
    bottom: BottomTab,
    plan: Option<Plan>,
    history: Arc<Mutex<History>>,
    snippets: Arc<Mutex<Snippets>>,
    /// The open database this tab runs against.
    session: Option<usize>,
    /// Completion data of that database (the editor's provider reads it).
    index: SharedIndex,
    /// Rows fetched at a time; a script's results show at most this many.
    row_limit: u32,
    /// How to open a cursor connection for this tab's database.
    connect: Option<ConnectSpec>,
    /// The cursor of the shown result while more rows can be fetched from it.
    cursor: Option<SharedCursor>,
    /// Cancels a fetch running on the cursor's connection.
    cursor_cancel: Option<pgroove_core::cursor::CancelToken>,
    /// Counts runs, so a batch arriving for an earlier result is dropped.
    run_gen: u64,
    /// A batch is being fetched.
    fetching: bool,
    /// The shown result came from a cursor (scrolling loads more of it).
    cursor_result: bool,
    /// Rows of that result loaded so far. Kept here because the grid asks for more while it
    /// is itself being updated and cannot be read then.
    loaded: usize,
    /// Loading stopped at the cap with more rows left.
    capped: bool,
    /// Why loading more failed, if it did.
    fetch_error: Option<String>,
    /// Editor above, results below; the divider can be dragged.
    split: Entity<ResizableState>,
    editor_height: f32,
    /// Label of the bound database and the open databases to choose from.
    database: String,
    choices: Vec<(usize, String)>,
}

/// Emitted when the user picks another open database for this tab.
pub struct DatabaseChosen(pub usize);

impl EventEmitter<DatabaseChosen> for QueryTab {}

/// Emitted when the editor pane is resized, so the height can be remembered.
pub struct EditorResized(pub f32);

impl EventEmitter<EditorResized> for QueryTab {}

/// Emitted when the user picks another row limit, so it can be remembered.
pub struct RowLimitChanged(pub u32);

impl EventEmitter<RowLimitChanged> for QueryTab {}

/// Formats a limit with a thin grouping space: `10 000`.
pub fn format_limit(n: u32) -> String {
    pgroove_core::settings::group_thousands(n)
}

impl QueryTab {
    /// The grid size changed: the result grid rebuilds its columns.
    pub(crate) fn rescale(&mut self, cx: &mut Context<Self>) {
        self.results.update(cx, |p, cx| p.rescale(cx));
    }

    /// Focus handle of the SQL editor.
    pub(crate) fn editor_focus(&self, cx: &App) -> FocusHandle {
        self.editor.read(cx).focus_handle(cx)
    }

    pub fn new(
        runtime: Arc<Runtime>,
        completions: SharedIndex,
        history: Arc<Mutex<History>>,
        snippets: Arc<Mutex<Snippets>>,
        row_limit: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql".to_string())
                .line_number(true)
                .soft_wrap(false)
                .placeholder("select now();")
        });
        editor.update(cx, |e, _| {
            e.lsp_mut().completion_provider = Some(std::rc::Rc::new(SqlCompletions {
                index: completions.clone(),
            }));
        });
        let results = cx.new(|cx| GridPane::new(false, window, cx));
        let split = cx.new(|_| ResizableState::default());
        cx.subscribe(&split, |_, state, _: &ResizablePanelEvent, cx| {
            if let Some(h) = state.read(cx).sizes().first() {
                cx.emit(EditorResized(f32::from(*h)));
            }
        })
        .detach();
        Self {
            split,
            editor_height: pgroove_core::session::EDITOR_HEIGHT.0,
            database: "No database".into(),
            choices: Vec::new(),
            runtime,
            client: None,
            editor,
            results,
            run: RunState::Idle,
            output: None,
            bottom: BottomTab::Results,
            plan: None,
            history,
            snippets,
            session: None,
            index: completions,
            row_limit: pgroove_core::settings::clamp_row_limit(row_limit),
            connect: None,
            cursor: None,
            cursor_cancel: None,
            run_gen: 0,
            fetching: false,
            cursor_result: false,
            loaded: 0,
            capped: false,
            fetch_error: None,
        }
    }

    /// Sets the limit without announcing it (used to follow another tab's choice).
    pub(crate) fn apply_limit(&mut self, limit: u32, cx: &mut Context<Self>) {
        self.row_limit = pgroove_core::settings::clamp_row_limit(limit);
        cx.notify();
    }

    fn pick_limit(&mut self, limit: u32, cx: &mut Context<Self>) {
        self.apply_limit(limit, cx);
        cx.emit(RowLimitChanged(self.row_limit));
    }

    /// Sets the editor pane height used when the tab is first drawn.
    pub(crate) fn set_editor_height(&mut self, height: f32) {
        self.editor_height = height;
    }

    pub(crate) fn session(&self) -> Option<usize> {
        self.session
    }

    /// Points the tab at an open database (or none), with its completion data.
    pub(crate) fn bind(
        &mut self,
        session: Option<usize>,
        client: Option<Arc<pgroove_core::Client>>,
        index: Option<pgroove_core::completion::Index>,
        connect: Option<ConnectSpec>,
        cx: &mut Context<Self>,
    ) {
        self.session = session;
        self.client = client;
        self.connect = connect;
        self.set_index(index);
        // A cursor belongs to the connection it was opened for.
        self.drop_cursor();
        cx.notify();
    }

    /// Closes the open cursor (its connection ends with it) and forgets a pending fetch.
    fn drop_cursor(&mut self) {
        self.cursor = None;
        self.cursor_cancel = None;
        self.fetching = false;
        self.run_gen += 1;
    }

    /// Replaces the completion data without changing the binding.
    pub(crate) fn set_index(&mut self, index: Option<pgroove_core::completion::Index>) {
        if let Ok(mut slot) = self.index.write() {
            *slot = index;
        }
    }

    pub(crate) fn text(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    pub(crate) fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |e, cx| e.set_value(text.to_string(), window, cx));
    }

    /// Appends text to the editor, separated by a blank line when it isn't empty.
    pub fn append(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.editor.read(cx).value().to_string();
        let joined = if current.trim().is_empty() {
            text.to_string()
        } else {
            format!("{}\n\n{}", current.trim_end(), text)
        };
        self.editor
            .update(cx, |e, cx| e.set_value(joined, window, cx));
    }

    /// The selection, else what `scope` says (the statement at the cursor, or the whole text),
    /// with the byte offset where it starts.
    fn sql_to_run(&self, scope: RunScope, cx: &App) -> (String, usize) {
        let e = self.editor.read(cx);
        pgroove_core::sqlsplit::sql_to_run(&e.value(), e.selected_range(), scope)
    }

    fn clear_diagnostics(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| {
            if let Some(set) = e.diagnostics_mut() {
                set.clear();
            }
            cx.notify();
        });
    }

    fn mark_error(&mut self, span: std::ops::Range<usize>, text: &str, cx: &mut Context<Self>) {
        let message = text.lines().next().unwrap_or("Error").to_string();
        self.editor.update(cx, |e, cx| {
            let rope = e.text().clone();
            let (start, end) = (span.start.min(rope.len()), span.end.min(rope.len()));
            if let Some(set) = e.diagnostics_mut() {
                set.clear();
                set.push(
                    Diagnostic::new(
                        rope.offset_to_position(start)..rope.offset_to_position(end),
                        message,
                    )
                    .with_severity(DiagnosticSeverity::Error),
                );
            }
            cx.notify();
        });
    }

    fn record(&mut self, sql: &str, millis: u64, ok: bool) {
        let entry = HistoryEntry {
            sql: sql.trim().to_string(),
            at: history::now_secs(),
            millis,
            ok,
        };
        if let Ok(mut h) = self.history.lock() {
            h.push(entry);
        }
    }

    fn not_connected(&mut self, cx: &mut Context<Self>) {
        self.run = RunState::Failed("Connect to a database first.".into());
        self.bottom = BottomTab::Messages;
        cx.notify();
    }

    /// Run: the selection, else the statement at the cursor.
    pub(crate) fn run_query(&mut self, cx: &mut Context<Self>) {
        self.run_scope(RunScope::Statement, cx);
    }

    /// Run script: the selection, else the whole text.
    pub(crate) fn run_script(&mut self, cx: &mut Context<Self>) {
        self.run_scope(RunScope::Script, cx);
    }

    fn run_scope(&mut self, scope: RunScope, cx: &mut Context<Self>) {
        if self.run == RunState::Running {
            return;
        }
        let Some(client) = self.client.clone() else {
            return self.not_connected(cx);
        };
        let (sql, base) = self.sql_to_run(scope, cx);
        if sql.trim().is_empty() {
            return;
        }
        let limit = self.row_limit as usize;
        // One plain query can be read through a cursor, so more of it loads as you scroll.
        let cursor_text = match pgroove_core::sqlsplit::split_statements(&sql).as_slice() {
            [one] if pgroove_core::sqlsplit::is_select_like(&one.text) => Some(one.text.clone()),
            _ => None,
        };
        let spec = self.connect.clone().filter(|_| cursor_text.is_some());
        // The new run replaces the shown result, and with it the old cursor.
        self.drop_cursor();
        let generation = self.run_gen;
        self.clear_diagnostics(cx);
        self.run = RunState::Running;
        cx.notify();
        let run_sql = sql.clone();
        let task = self.runtime.spawn(async move {
            if let (Some(spec), Some(text)) = (spec, cursor_text) {
                let start = std::time::Instant::now();
                let password = spec.secrets.get(&spec.profile.name).ok().flatten();
                match RowCursor::open(&spec.profile, password.as_deref(), &text, limit).await {
                    Ok(Some((cursor, set))) => {
                        return Ok(Served::Cursor(cursor, Arc::new(set), start.elapsed()));
                    }
                    Ok(None) => log::debug!("the server declined a cursor for this statement"),
                    Err(e) => log::warn!("no cursor, running the query plainly: {e:#}"),
                }
            }
            query::run_limited(&client, &run_sql, limit)
                .await
                .map(Served::Plain)
        });
        cx.spawn(async move |this, cx| {
            let result = split_result(task.await, &sql);
            this.update(cx, |this, cx| {
                if this.run_gen == generation {
                    this.finish_query(&sql, base, result, cx)
                }
            })
            .ok();
        })
        .detach();
    }

    fn finish_query(
        &mut self,
        sql: &str,
        base: usize,
        result: Result<Served, RunFailure>,
        cx: &mut Context<Self>,
    ) {
        self.capped = false;
        self.fetch_error = None;
        match result {
            Ok(Served::Plain(out)) => {
                self.record(sql, out.elapsed.as_millis() as u64, true);
                self.run = RunState::Idle;
                let set = out.last_rowset_shared();
                self.bottom = if set.is_some() {
                    BottomTab::Results
                } else {
                    BottomTab::Messages
                };
                // The grid shares this tab's allocation instead of cloning the rows.
                self.cursor_result = false;
                self.results.update(cx, |p, cx| {
                    p.set_data(set, cx);
                    p.set_more(None, false, cx);
                });
                self.output = Some(out);
            }
            Ok(Served::Cursor(cursor, set, elapsed)) => {
                self.record(sql, elapsed.as_millis() as u64, true);
                self.run = RunState::Idle;
                self.bottom = BottomTab::Results;
                self.cursor_result = true;
                self.loaded = set.rows.len();
                let more = !cursor.is_done();
                self.cursor_cancel = Some(cursor.cancel_token());
                // A finished result keeps no cursor, so its connection closes at once.
                self.cursor = more.then(|| Arc::new(tokio::sync::Mutex::new(cursor)));
                let loader: Option<crate::results::MoreLoader> = more.then(|| {
                    let weak = cx.weak_entity();
                    std::rc::Rc::new(move |cx: &mut App| {
                        weak.update(cx, |tab, cx| tab.fetch_more(cx)).ok();
                    }) as crate::results::MoreLoader
                });
                self.results.update(cx, |p, cx| {
                    p.set_data(Some(set.clone()), cx);
                    p.set_more(loader, more, cx);
                });
                self.output = Some(QueryOutput {
                    sets: vec![set],
                    elapsed,
                    limit: None,
                });
            }
            Err(f) => {
                self.record(sql, 0, false);
                if let Some(span) = &f.span {
                    self.mark_error(span.start + base..span.end + base, &f.text, cx);
                }
                self.run = RunState::Failed(f.text);
                self.bottom = BottomTab::Messages;
            }
        }
        cx.notify();
    }

    /// Fetches the next batch of the shown result (the grid asked: it was scrolled near the end).
    fn fetch_more(&mut self, cx: &mut Context<Self>) {
        let Some(cursor) = self.cursor.clone() else {
            return;
        };
        if self.fetching {
            return;
        }
        if self.loaded >= MAX_LOADED_ROWS {
            self.stop_loading(true, None, cx);
            return;
        }
        self.fetching = true;
        let (generation, batch) = (self.run_gen, self.row_limit as usize);
        cx.notify();
        let task = self.runtime.spawn(async move {
            let mut cursor = cursor.lock().await;
            let set = cursor.fetch(batch).await?;
            anyhow::Ok((set.rows, cursor.is_done()))
        });
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Ok(r) => r.map_err(|e| format!("{e:#}")),
                Err(e) => Err(e.to_string()),
            };
            this.update(cx, |this, cx| {
                if this.run_gen == generation {
                    this.batch_arrived(result, cx)
                }
            })
            .ok();
        })
        .detach();
    }

    /// A fetched batch reached the tab: add it to the grid, or stop loading on a failure.
    fn batch_arrived(&mut self, result: Result<Batch, String>, cx: &mut Context<Self>) {
        self.fetching = false;
        match result {
            Ok((rows, done)) => {
                self.loaded += rows.len();
                let total = self.loaded;
                let capped = !done && total >= MAX_LOADED_ROWS;
                let more = !done && !capped;
                self.results
                    .update(cx, |p, cx| p.append_rows(rows, Vec::new(), more, cx));
                if !more {
                    self.stop_loading(capped, None, cx);
                }
            }
            Err(e) => self.stop_loading(false, Some(e), cx),
        }
        cx.notify();
    }

    /// No more fetching for the shown result: closes the cursor (and its connection).
    fn stop_loading(&mut self, capped: bool, error: Option<String>, cx: &mut Context<Self>) {
        self.cursor = None;
        self.cursor_cancel = None;
        self.fetching = false;
        self.capped = capped;
        self.fetch_error = error;
        self.results.update(cx, |p, cx| p.set_more(None, false, cx));
        cx.notify();
    }

    /// Streams the full result of the selected (or only) query to a CSV file.
    pub(crate) fn export_csv(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.run == RunState::Running {
            return;
        }
        let Some(client) = self.client.clone() else {
            return self.not_connected(cx);
        };
        let (sql, _) = self.sql_to_run(RunScope::Statement, cx);
        let statement = match query::export_statement(&sql) {
            Ok(s) => s,
            Err(e) => {
                window.push_notification(Notification::error(e.to_string()), cx);
                return;
            }
        };
        let dir = std::env::current_dir().unwrap_or_default();
        let rx = cx.prompt_for_new_path(&dir, Some("export.csv"));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                this.start_export(client, statement, path, window, cx)
            })
            .ok();
        })
        .detach();
    }

    fn start_export(
        &mut self,
        client: Arc<pgroove_core::Client>,
        statement: String,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run = RunState::Running;
        cx.notify();
        let dest = path.clone();
        let task = self
            .runtime
            .spawn(async move { query::export_csv(&client, &statement, &dest).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = split_result(task.await, "");
            this.update_in(cx, move |this, window, cx| {
                match result {
                    Ok(bytes) => {
                        this.run = RunState::Idle;
                        window.push_notification(
                            format!("Exported {} to {}", format_bytes(bytes), path.display()),
                            cx,
                        );
                    }
                    Err(f) => {
                        window.push_notification(
                            Notification::error(format!("Export failed: {}", f.text)),
                            cx,
                        );
                        this.run = RunState::Failed(f.text);
                        this.bottom = BottomTab::Messages;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel_query(&mut self, cx: &mut Context<Self>) {
        // A batch being fetched is cancelled on the cursor's own connection.
        if self.fetching
            && let Some(token) = self.cursor_cancel.clone()
        {
            self.runtime.spawn(async move {
                if let Err(e) = pgroove_core::cursor::cancel(&token).await {
                    log::warn!("cancel failed: {e:#}");
                }
            });
            return;
        }
        if self.run != RunState::Running {
            return;
        }
        if let Some(client) = self.client.clone() {
            self.runtime.spawn(async move {
                if let Err(e) = query::cancel(&client).await {
                    log::warn!("cancel failed: {e:#}");
                }
            });
        }
        cx.notify();
    }

    pub(crate) fn format_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let formatted = pgroove_core::format::format_sql(&text);
        // `replace_all` records the change, so Ctrl+Z restores the unformatted text;
        // `set_value` would clear the undo history.
        self.editor
            .update(cx, |e, cx| e.replace_all(formatted, window, cx));
    }

    pub(crate) fn explain(&mut self, analyze: bool, cx: &mut Context<Self>) {
        if self.run == RunState::Running {
            return;
        }
        let Some(client) = self.client.clone() else {
            return self.not_connected(cx);
        };
        let (sql, _) = self.sql_to_run(RunScope::Statement, cx);
        self.run = RunState::Running;
        cx.notify();
        let run_sql = sql.clone();
        let task = self
            .runtime
            .spawn(async move { pgroove_core::explain::run(&client, &run_sql, analyze).await });
        cx.spawn(async move |this, cx| {
            let result = split_result(task.await, &sql);
            this.update(cx, |this, cx| {
                match result {
                    Ok(plan) => {
                        this.run = RunState::Idle;
                        this.plan = Some(plan);
                        this.bottom = BottomTab::Plan;
                    }
                    Err(f) => {
                        this.run = RunState::Failed(f.text);
                        this.bottom = BottomTab::Messages;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity();
        let history = self.history.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let theme = cx.theme().clone();
            let now = history::now_secs();
            let entries: Vec<HistoryEntry> = history
                .lock()
                .map(|h| h.recent().take(100).cloned().collect())
                .unwrap_or_default();
            let rows = entries.into_iter().enumerate().map(|(i, e)| {
                let (t, sql) = (this.clone(), e.sql.clone());
                v_flex()
                    .id(("history", i))
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .hover(|d| d.bg(theme.list_hover))
                    .child(
                        div()
                            .text_sm()
                            .font_family(theme.mono_font_family.clone())
                            .child(one_line(&e.sql, 90)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if e.ok {
                                theme.muted_foreground
                            } else {
                                theme.danger
                            })
                            .child(format!(
                                "{} · {} ms{}",
                                history::relative_time(e.at, now),
                                e.millis,
                                if e.ok { "" } else { " · failed" }
                            )),
                    )
                    .on_click(move |_, window, cx| {
                        t.update(cx, |t, cx| t.append(&sql, window, cx));
                        window.close_dialog(cx);
                    })
            });
            let clear_history = history.clone();
            dialog
                .title("History")
                .w(px(640.))
                .child(
                    v_flex()
                        .id("history-list")
                        .max_h(px(420.))
                        .overflow_y_scroll()
                        .children(rows)
                        .child(
                            h_flex().justify_end().pt_2().child(
                                Button::new("clear-history")
                                    .ghost()
                                    .xsmall()
                                    .label("Clear history")
                                    .on_click(move |_, window, _| {
                                        if let Ok(mut h) = clear_history.lock() {
                                            h.clear();
                                        }
                                        window.refresh();
                                    }),
                            ),
                        ),
                )
                .actions("Close", false, |_, _, _| true)
        });
    }

    pub(crate) fn open_snippets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity();
        let snippets = self.snippets.clone();
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Snippet name"));
        window.open_dialog(cx, move |dialog, _, cx| {
            let theme = cx.theme().clone();
            let items: Vec<_> = snippets
                .lock()
                .map(|s| s.items().to_vec())
                .unwrap_or_default();
            let rows = items.into_iter().enumerate().map(|(i, s)| {
                let (t, sql, del, name_del) = (
                    this.clone(),
                    s.sql.clone(),
                    snippets.clone(),
                    s.name.clone(),
                );
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .hover(|d| d.bg(theme.list_hover))
                    .child(
                        v_flex()
                            .id(("snippet", i))
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .child(div().text_sm().child(s.name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .font_family(theme.mono_font_family.clone())
                                    .child(one_line(&s.sql, 80)),
                            )
                            .on_click(move |_, window, cx| {
                                t.update(cx, |t, cx| t.append(&sql, window, cx));
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new(("del-snippet", i))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Trash)
                            .tooltip("Delete snippet")
                            .on_click(move |_, window, _| {
                                if let Ok(mut s) = del.lock() {
                                    s.remove(&name_del);
                                }
                                window.refresh();
                            }),
                    )
            });
            let (save_this, save_snips, save_name) = (this.clone(), snippets.clone(), name.clone());
            dialog
                .title("Snippets")
                .w(px(560.))
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&name)))
                                .child(
                                    Button::new("save-snippet")
                                        .outline()
                                        .small()
                                        .label("Save current SQL")
                                        .on_click(move |_, window, cx| {
                                            let sql = save_this
                                                .read(cx)
                                                .editor
                                                .read(cx)
                                                .value()
                                                .to_string();
                                            let n = save_name.read(cx).value().to_string();
                                            let res = save_snips
                                                .lock()
                                                .map_err(|_| anyhow::anyhow!("snippets are locked"))
                                                .and_then(|mut s| s.save(&n, &sql));
                                            match res {
                                                Ok(()) => window.refresh(),
                                                Err(e) => window.push_notification(
                                                    Notification::error(format!("{e:#}")),
                                                    cx,
                                                ),
                                            }
                                        }),
                                ),
                        )
                        .child(
                            v_flex()
                                .id("snippet-list")
                                .max_h(px(320.))
                                .overflow_y_scroll()
                                .children(rows),
                        ),
                )
                .actions("Close", false, |_, _, _| true)
        });
    }

    /// Updates the database picker; true when something changed.
    pub fn set_databases(&mut self, label: String, choices: Vec<(usize, String)>) -> bool {
        let changed = self.database != label || self.choices != choices;
        self.database = label;
        self.choices = choices;
        changed
    }

    /// The database picker at the start of the toolbar.
    fn render_database_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let choices = self.choices.clone();
        let this = cx.entity();
        Button::new("query-database")
            .ghost()
            .xsmall()
            .icon(IconName::Database)
            .label(self.database.clone())
            .max_w(px(200.))
            .tooltip("Choose which open database this query runs against")
            .dropdown_menu(move |menu, _, _| {
                if choices.is_empty() {
                    return menu.item(PopupMenuItem::new("No open databases").disabled(true));
                }
                choices.iter().fold(menu, |m, (id, label)| {
                    let (t, id) = (this.clone(), *id);
                    m.item(PopupMenuItem::new(label.clone()).on_click(move |_, _, cx| {
                        t.update(cx, |_, cx| cx.emit(DatabaseChosen(id)))
                    }))
                })
            })
    }

    /// The row limit control: the label always states the limit that Run applies.
    fn render_limit_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let current = self.row_limit;
        Button::new("row-limit")
            .outline()
            .xsmall()
            .label(format!("Fetch {} rows", format_limit(current)))
            .tooltip(
                "Rows fetched at a time. A query's result loads more as you scroll; a script \
                 shows only this many per statement. Export CSV streams a whole result.",
            )
            .dropdown_menu(move |menu, _, _| {
                pgroove_core::settings::ROW_LIMIT_PRESETS
                    .iter()
                    .fold(menu, |m, &n| {
                        let this = this.clone();
                        m.item(
                            PopupMenuItem::new(format!("{} rows", format_limit(n)))
                                .checked(n == current)
                                .on_click(move |_, _, cx| {
                                    this.update(cx, |t, cx| t.pick_limit(n, cx))
                                }),
                        )
                    })
            })
    }

    fn render_results_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let tab = |id: &'static str, label: &'static str, which: BottomTab| {
            let on = self.bottom == which;
            div()
                .id(id)
                .cursor_pointer()
                .text_color(if on {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.bottom = which;
                    cx.notify();
                }))
        };
        let summary = match (&self.run, &self.output) {
            (RunState::Running, _) => "Running…".to_string(),
            (_, Some(o)) if self.cursor_result => {
                let n = self.loaded;
                let tail = if self.fetching {
                    " · loading more…"
                } else if self.cursor.is_some() {
                    " · scroll for more"
                } else if self.capped {
                    " · stopped at the limit"
                } else {
                    ""
                };
                format!(
                    "{} rows{tail} · {} ms",
                    format_limit(n as u32),
                    o.elapsed.as_millis()
                )
            }
            (_, Some(o)) => {
                let n = o.last_rowset().map(|s| s.rows.len()).unwrap_or(0);
                match o.limit {
                    Some(l) => format!(
                        "{n} rows · limit {} · {} ms",
                        format_limit(l as u32),
                        o.elapsed.as_millis()
                    ),
                    None => format!("{n} rows · {} ms", o.elapsed.as_millis()),
                }
            }
            _ => String::new(),
        };
        h_flex()
            .gap_4()
            .px_3()
            .h(crate::theme::ui_px(34., cx))
            .items_center()
            .text_xs()
            .border_b_1()
            .border_color(theme.border)
            .child(tab("tab-results", "Results", BottomTab::Results))
            .child(tab("tab-messages", "Messages", BottomTab::Messages))
            .child(tab("tab-plan", "Plan", BottomTab::Plan))
            .child(div().flex_1())
            .child(div().text_color(theme.muted_foreground).child(summary))
            .child(self.results.read(cx).actions())
    }

    fn render_results_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let note = |text: String, color: Hsla| {
            div()
                .flex_1()
                .p_3()
                .text_sm()
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        if self.bottom == BottomTab::Plan {
            return crate::plan_view::render(self.plan.as_ref(), &theme);
        }
        if self.bottom == BottomTab::Messages {
            if let RunState::Failed(e) = &self.run {
                return note(e.clone(), theme.danger);
            }
            let text = self
                .output
                .as_ref()
                .map(|o| o.messages().join("\n"))
                .unwrap_or_else(|| "No messages.".into());
            return note(text, theme.foreground);
        }
        if let Some(set) = self.output.as_ref().and_then(|o| o.last_rowset()) {
            let notice = if self.cursor_result {
                self.fetch_error
                    .as_ref()
                    .map(|e| format!("Couldn't load more rows: {e}"))
                    .or_else(|| {
                        self.capped.then(|| {
                            format!(
                                "Loaded the first {} rows. The result has more: export it to \
                                 get everything.",
                                format_limit(MAX_LOADED_ROWS as u32)
                            )
                        })
                    })
            } else {
                set.truncated.then(|| {
                    format!(
                        "Showing only the first {} rows: the query has more. Raise the limit \
                         (up to {}) or export the whole result.",
                        format_limit(set.rows.len() as u32),
                        format_limit(pgroove_core::settings::MAX_ROW_LIMIT),
                    )
                })
            };
            let exportable =
                self.cursor_result && self.fetch_error.is_none() || !self.cursor_result;
            let banner = notice.map(|text| {
                h_flex()
                    .gap_3()
                    .px_3()
                    .h(crate::theme::ui_px(30., cx))
                    .items_center()
                    .flex_shrink_0()
                    .text_xs()
                    .bg(theme.warning.opacity(0.14))
                    .child(text)
                    .children(exportable.then(|| {
                        Button::new("export-banner")
                            .outline()
                            .xsmall()
                            .icon(IconName::Download)
                            .label("Export all rows…")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.export_csv(window, cx)),
                            )
                    }))
            });
            v_flex()
                .flex_1()
                .min_h_0()
                .children(banner)
                .child(div().flex_1().min_h_0().child(self.results.clone()))
                .into_any_element()
        } else {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Run a query to see results.")
                .into_any_element()
        }
    }
}

impl Render for QueryTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let strip = || {
            h_flex()
                .gap_2()
                .px_3()
                .h(crate::theme::ui_px(34., cx))
                .items_center()
                .border_b_1()
                .border_color(theme.border)
        };
        v_flex()
            .size_full()
            .key_context("QueryTab")
            .on_action(cx.listener(|this, _: &RunQuery, _, cx| this.run_query(cx)))
            .on_action(cx.listener(|this, _: &RunScript, _, cx| this.run_script(cx)))
            .on_action(cx.listener(|this, _: &CancelQuery, _, cx| this.cancel_query(cx)))
            .on_action(cx.listener(|this, _: &FormatSql, window, cx| this.format_sql(window, cx)))
            .child(
                strip()
                    .child(self.render_database_button(cx))
                    .child(
                        Button::new("run")
                            .outline()
                            .xsmall()
                            .icon(IconName::Play)
                            .label("Run")
                            .tooltip(if cfg!(target_os = "macos") {
                                "Run the selection, or the statement at the cursor (Cmd+Enter)"
                            } else {
                                "Run the selection, or the statement at the cursor (Ctrl+Enter)"
                            })
                            .loading(self.run == RunState::Running)
                            .on_click(cx.listener(|this, _, _, cx| this.run_query(cx))),
                    )
                    .child(
                        Button::new("run-script")
                            .outline()
                            .xsmall()
                            .label("Run script")
                            .tooltip("Run the selection, or the whole script (Alt+X)")
                            .on_click(cx.listener(|this, _, _, cx| this.run_script(cx))),
                    )
                    .child(
                        Button::new("explain")
                            .outline()
                            .xsmall()
                            .label("Explain")
                            .tooltip("Estimated plan; does not run the statement")
                            .on_click(cx.listener(|this, _, _, cx| this.explain(false, cx))),
                    )
                    .child(
                        Button::new("analyze")
                            .outline()
                            .xsmall()
                            .label("Analyze")
                            .tooltip("Runs the statement in a transaction that is rolled back")
                            .on_click(cx.listener(|this, _, _, cx| this.explain(true, cx))),
                    )
                    .child(
                        Button::new("format")
                            .ghost()
                            .xsmall()
                            .label("Format")
                            .tooltip(if cfg!(target_os = "macos") {
                                "Format SQL (Cmd+Shift+F)"
                            } else {
                                "Format SQL (Ctrl+Shift+F)"
                            })
                            .on_click(
                                cx.listener(|this, _, window, cx| this.format_sql(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("cancel")
                            .ghost()
                            .xsmall()
                            .disabled(self.run != RunState::Running)
                            .label("Cancel")
                            .tooltip("Cancel the running statement (Esc)")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_query(cx))),
                    )
                    .child(self.render_limit_button(cx))
                    .child(
                        Button::new("export")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Download)
                            .label("Export…")
                            .tooltip(
                                "Stream the full result of one query to a file, with no row limit",
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.export_csv(window, cx)),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("history")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Clock)
                            .tooltip("Query history")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_history(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("snippets")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Bookmark)
                            .tooltip("Saved snippets")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_snippets(window, cx)),
                            ),
                    ),
            )
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable("query-split")
                        .with_state(&self.split)
                        .child(
                            resizable_panel()
                                .size(px(self.editor_height))
                                .size_range(
                                    px(pgroove_core::session::EDITOR_HEIGHT.1)
                                        ..px(pgroove_core::session::EDITOR_HEIGHT.2),
                                )
                                .child(
                                    div().size_full().child(
                                        Editor::new(&self.editor)
                                            .bordered(false)
                                            .p_0()
                                            .h_full()
                                            .font_family(theme.mono_font_family.clone())
                                            .text_size(theme.mono_font_size),
                                    ),
                                ),
                        )
                        .child(
                            resizable_panel().child(
                                v_flex()
                                    .size_full()
                                    .child(self.render_results_header(cx))
                                    .child(self.render_results_body(cx)),
                            ),
                        ),
                ),
            )
    }
}

#[cfg(test)]
impl QueryTab {
    /// For window tests: whether a run is in progress, its error, and the rows loaded.
    pub(crate) fn test_state(&self) -> (bool, Option<String>, usize) {
        let error = match &self.run {
            RunState::Failed(e) => Some(e.clone()),
            _ => None,
        };
        (self.run == RunState::Running, error, self.loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::{format_limit, one_line, split_result};
    use pgroove_core::query::QueryError;

    #[test]
    fn limits_are_grouped() {
        assert_eq!(format_limit(50), "50");
        assert_eq!(format_limit(200), "200");
        assert_eq!(format_limit(1000), "1\u{202f}000");
        assert_eq!(format_limit(10_000), "10\u{202f}000");
    }

    #[test]
    fn one_line_shortens() {
        assert_eq!(one_line("\n  select 1\nfrom t", 50), "select 1");
        assert_eq!(one_line("select 12345", 6), "select…");
        assert_eq!(one_line("", 5), "");
    }

    #[test]
    fn split_result_carries_span() {
        let ok: Result<anyhow::Result<u8>, tokio::task::JoinError> = Ok(Ok(1));
        assert_eq!(split_result(ok, "x").ok(), Some(1));
        let err = anyhow::Error::new(QueryError {
            message: "boom".into(),
            position: Some(8),
        });
        let r: Result<anyhow::Result<u8>, tokio::task::JoinError> = Ok(Err(err));
        let f = split_result(r, "select foo from t").err().unwrap();
        assert_eq!(f.text, "boom");
        assert_eq!(f.span, Some(7..10));
        let plain: Result<anyhow::Result<u8>, tokio::task::JoinError> =
            Ok(Err(anyhow::anyhow!("plain")));
        assert!(split_result(plain, "x").err().unwrap().span.is_none());
    }
}
