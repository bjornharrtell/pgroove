use std::sync::Arc;

use gpui_kit::component::WindowExt as _;
use gpui_kit::*;
use pgroove_core::data::TableRef;
use pgroove_core::session::ActiveTab;
use pgroove_core::{ConnectionProfile, connect::connect_monitored};

use crate::dialogs::DialogActions;
use crate::mode::ReadOnlyMode;
use crate::query_tab::QueryTab;
use crate::schema_tree::SchemaTree;
use crate::tabs::TabKind;
use crate::workspace::{Workspace, flatten};

/// How far a session's connection has got.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum SessionStatus {
    Connecting,
    Ready { version: String },
    Failed(String),
}

impl SessionStatus {
    /// Status bar text for a session labelled `label`.
    pub(crate) fn text(&self, label: &str) -> String {
        match self {
            SessionStatus::Connecting => format!("Connecting to {label}…"),
            SessionStatus::Ready { version } => format!("{label} · PostgreSQL {version}"),
            SessionStatus::Failed(e) => format!("Couldn't connect to {label}: {e}"),
        }
    }
}

/// The ids of the connected sessions of the connection called `name`, from `(id, connection
/// name, connected)` triples: sessions still connecting or failed have nothing to refresh.
pub(crate) fn ready_ids_of(sessions: &[(usize, &str, bool)], name: &str) -> Vec<usize> {
    sessions
        .iter()
        .filter(|(_, n, ready)| *ready && *n == name)
        .map(|(id, _, _)| *id)
        .collect()
}

/// One open database: its own connection, schema tree and completion data.
pub(crate) struct DbSession {
    pub(crate) id: usize,
    pub(crate) profile: ConnectionProfile,
    pub(crate) client: Option<Arc<pgroove_core::Client>>,
    pub(crate) status: SessionStatus,
    pub(crate) tree: SchemaTree,
    /// Databases of the server, as listed by this session.
    pub(crate) databases: Option<Vec<String>>,
    pub(crate) index: Option<pgroove_core::completion::Index>,
    /// Bumped on every connect/reconnect so stale results or drop signals are ignored.
    pub(crate) connect_gen: u64,
}

impl DbSession {
    pub(crate) fn label(&self) -> String {
        format!("{} / {}", self.profile.name, self.profile.database)
    }

    /// Who connects where, for telling servers apart: `user@host:port`.
    pub(crate) fn detail(&self) -> String {
        format!(
            "{}@{}:{}",
            self.profile.user, self.profile.host, self.profile.port
        )
    }
}

/// A table tab to reopen once its database is connected.
pub(crate) struct PendingTable {
    pub(crate) connection: String,
    pub(crate) database: String,
    pub(crate) table: TableRef,
}

impl Workspace {
    pub(crate) fn session(&self, id: usize) -> Option<&DbSession> {
        self.sessions.iter().find(|s| s.id == id)
    }

    pub(crate) fn session_mut(&mut self, id: usize) -> Option<&mut DbSession> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    pub(crate) fn client_of(&self, id: usize) -> Option<Arc<pgroove_core::Client>> {
        self.session(id).and_then(|s| s.client.clone())
    }

    pub(crate) fn ready_sessions(&self) -> impl Iterator<Item = &DbSession> {
        self.sessions.iter().filter(|s| s.client.is_some())
    }

    /// The session the user is looking at: the active tab's, else the latest opened.
    pub(crate) fn focused_session(&self, cx: &App) -> Option<usize> {
        let from_tab = match self.tabs.get(self.active_tab) {
            Some(TabKind::Query(q, _)) => q.read(cx).session(),
            Some(TabKind::Table(_, s)) | Some(TabKind::Activity(_, s)) => Some(*s),
            // The settings pane belongs to no connection.
            Some(TabKind::Settings(_)) | None => None,
        };
        from_tab
            .filter(|id| self.session(*id).is_some())
            .or(self.last_session.filter(|id| self.session(*id).is_some()))
            .or_else(|| self.sessions.last().map(|s| s.id))
    }

    /// Opens a database (or focuses it when already open).
    pub(crate) fn open_session(
        &mut self,
        profile: ConnectionProfile,
        cx: &mut Context<Self>,
    ) -> usize {
        self.collapsed_connections.remove(&profile.name);
        self.collapsed_databases
            .remove(&(profile.name.clone(), profile.database.clone()));
        if let Some(s) = self
            .sessions
            .iter()
            .find(|s| s.profile.name == profile.name && s.profile.database == profile.database)
        {
            let id = s.id;
            self.last_session = Some(id);
            cx.notify();
            return id;
        }
        let id = self.next_session;
        self.next_session += 1;
        self.last_session = Some(id);
        self.sessions.push(DbSession {
            id,
            profile,
            client: None,
            status: SessionStatus::Connecting,
            tree: SchemaTree::default(),
            databases: None,
            index: None,
            connect_gen: 0,
        });
        self.connect_session(id, cx);
        id
    }

    /// Reconnects an existing session in place, keeping its open table, query, and activity tabs.
    pub(crate) fn reconnect_session(&mut self, id: usize, cx: &mut Context<Self>) {
        if self.session(id).is_none() {
            return;
        }
        self.last_session = Some(id);
        self.connect_session(id, cx);
    }

    fn connect_session(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(s) = self.session_mut(id) else {
            return;
        };
        s.connect_gen += 1;
        let generation = s.connect_gen;
        s.client = None;
        s.status = SessionStatus::Connecting;
        let profile = s.profile.clone();
        cx.notify();
        let secrets = self.secrets.clone();
        let read_only = cx.global::<ReadOnlyMode>().0;
        let task = self.runtime.spawn(async move {
            let pw = match secrets.get(&profile.name) {
                Ok(pw) => pw,
                Err(e) => {
                    log::warn!("credential store unavailable for {}: {e:#}", profile.name);
                    None
                }
            };
            let (client, version, closed_rx) = connect_monitored(&profile, pw.as_deref()).await?;
            pgroove_core::edit::set_read_only(&client, read_only).await?;
            anyhow::Ok((client, version, closed_rx))
        });
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Ok(r) => r,
                Err(e) => Err(e.into()),
            };
            this.update(cx, |this, cx| {
                let Some(s) = this.session_mut(id) else {
                    return; // closed while connecting
                };
                if s.connect_gen != generation {
                    return; // superseded by a newer reconnect
                }
                match result {
                    Ok((client, version, closed_rx)) => {
                        let client = Arc::new(client);
                        s.client = Some(client.clone());
                        s.status = SessionStatus::Ready { version };
                        this.rebind_session_tabs(id, client, cx);
                        this.bind_unbound_queries(id, cx);
                        this.save_session(cx);
                        this.load_schemas(id, cx);
                        this.load_extensions(id, cx);
                        this.load_databases(id, cx);
                        this.load_completions(id, cx);
                        let text = this.tree_filter.read(cx).value().to_string();
                        this.sync_filter(id, &text, cx);
                        this.watch_connection_drop(id, generation, closed_rx, cx);
                    }
                    Err(e) => {
                        log::warn!("connect failed: {e:#}");
                        s.status = SessionStatus::Failed(format!("{e:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Rebinds open tabs belonging to `id` after an in-place reconnect.
    fn rebind_session_tabs(
        &mut self,
        id: usize,
        client: Arc<pgroove_core::Client>,
        cx: &mut Context<Self>,
    ) {
        let tabs: Vec<TabKind> = self
            .tabs
            .iter()
            .filter_map(|t| match t {
                TabKind::Query(q, n) if q.read(cx).session() == Some(id) => {
                    Some(TabKind::Query(q.clone(), *n))
                }
                TabKind::Table(v, s) if *s == id => Some(TabKind::Table(v.clone(), *s)),
                TabKind::Activity(v, s) if *s == id => Some(TabKind::Activity(v.clone(), *s)),
                _ => None,
            })
            .collect();
        for tab in tabs {
            match tab {
                TabKind::Query(q, _) => self.bind_query(&q, Some(id), cx),
                TabKind::Table(v, _) => v.update(cx, |v, cx| v.rebind(client.clone(), cx)),
                TabKind::Activity(v, _) => v.update(cx, |v, cx| v.rebind(client.clone(), cx)),
                TabKind::Settings(_) => {}
            }
        }
    }

    /// Marks the session as failed if the underlying TCP connection closes unexpectedly.
    fn watch_connection_drop(
        &self,
        id: usize,
        generation: u64,
        closed_rx: pgroove_core::connect::DisconnectRx,
        cx: &mut Context<Self>,
    ) {
        let wait = self.runtime.spawn(async move { closed_rx.await.ok() });
        cx.spawn(async move |this, cx| {
            let Ok(Some(reason)) = wait.await else {
                return;
            };
            this.update(cx, |this, cx| {
                let Some(s) = this.session_mut(id) else {
                    return;
                };
                if s.connect_gen != generation {
                    return;
                }
                let msg = match reason {
                    Some(e) => format!("connection lost: {e}"),
                    None => "connection closed by server".to_string(),
                };
                s.client = None;
                s.status = SessionStatus::Failed(msg);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Closes one open database and the tabs that belong to it.
    pub(crate) fn close_session(&mut self, id: usize, cx: &mut Context<Self>) {
        let closed_key = self
            .session(id)
            .map(|s| (s.profile.name.clone(), s.profile.database.clone()));
        if let Some(key) = &closed_key {
            self.collapsed_databases.remove(key);
        }
        self.sessions.retain(|s| s.id != id);
        if let Some((name, _)) = closed_key
            && !self.sessions.iter().any(|s| s.profile.name == name)
        {
            self.collapsed_connections.remove(&name);
        }
        self.tabs.retain(|t| match t {
            TabKind::Table(_, s) | TabKind::Activity(_, s) => *s != id,
            TabKind::Query(..) | TabKind::Settings(_) => true,
        });
        for t in &self.tabs {
            if let TabKind::Query(q, _) = t
                && q.read(cx).session() == Some(id)
            {
                q.update(cx, |q, cx| q.bind(None, None, None, None, cx));
            }
        }
        if self.last_session == Some(id) {
            self.last_session = None;
        }
        self.active_tab = self.active_tab.min(self.tabs.len().saturating_sub(1));
        self.save_session(cx);
        cx.notify();
    }

    /// Closes every open database of a connection profile.
    pub(crate) fn close_profile(&mut self, name: &str, cx: &mut Context<Self>) {
        self.collapsed_connections.remove(name);
        let ids: Vec<usize> = self
            .sessions
            .iter()
            .filter(|s| s.profile.name == name)
            .map(|s| s.id)
            .collect();
        for id in ids {
            self.close_session(id, cx);
        }
    }

    /// Disconnects one session, confirming first if any of its open table tabs have staged edits.
    pub(crate) fn request_close_session(
        &mut self,
        id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_disconnect_sessions(vec![id], window, cx);
    }

    /// Disconnects every open database of `name`, confirming first if staged edits would be lost.
    pub(crate) fn request_close_profile(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids: Vec<usize> = self
            .sessions
            .iter()
            .filter(|s| s.profile.name == name)
            .map(|s| s.id)
            .collect();
        self.confirm_disconnect_sessions(ids, window, cx);
    }

    /// Disconnects every open database belonging to connections in group `key`.
    pub(crate) fn request_close_group(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids: Vec<usize> = self
            .sessions
            .iter()
            .filter(|s| s.profile.group.trim().to_lowercase() == key)
            .map(|s| s.id)
            .collect();
        self.confirm_disconnect_sessions(ids, window, cx);
    }

    fn confirm_disconnect_sessions(
        &mut self,
        ids: Vec<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ids.is_empty() {
            return;
        }
        let closing: Vec<(String, usize)> = self
            .tabs
            .iter()
            .filter_map(|t| match t {
                TabKind::Table(v, sid) if ids.contains(sid) => {
                    let view = v.read(cx);
                    Some((view.table().name.clone(), view.pending(cx)))
                }
                _ => None,
            })
            .collect();
        if let Some(prompt) = crate::tabs::pending_edits_summary(&closing) {
            let ws = cx.entity();
            let prompt = prompt.replace('?', " and disconnect?");
            window.open_dialog(cx, move |dialog, _, _| {
                let (ws, ids) = (ws.clone(), ids.clone());
                dialog
                    .title("Unsaved edits")
                    .child(div().text_sm().child(prompt.clone()))
                    .actions("Discard & disconnect", true, move |_, window, cx| {
                        ws.update(cx, |this, cx| {
                            for id in &ids {
                                this.close_session(*id, cx);
                            }
                            this.focus_initial(window, cx);
                        });
                        true
                    })
            });
            return;
        }
        for id in ids {
            self.close_session(id, cx);
        }
        self.focus_initial(window, cx);
    }

    /// Binds query tabs that have no database yet to a newly ready one.
    fn bind_unbound_queries(&mut self, id: usize, cx: &mut Context<Self>) {
        let (client, index, connect) = match self.session(id) {
            Some(s) => (s.client.clone(), s.index.clone(), self.connect_spec(s)),
            None => return,
        };
        for t in &self.tabs {
            if let TabKind::Query(q, _) = t
                && q.read(cx).session().is_none()
            {
                q.update(cx, |q, cx| {
                    q.bind(Some(id), client.clone(), index.clone(), connect.clone(), cx)
                });
            }
        }
    }

    /// Points a query tab at an open database.
    pub(crate) fn bind_query(
        &mut self,
        tab: &Entity<QueryTab>,
        id: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let (client, index) = id
            .and_then(|id| self.session(id))
            .map_or((None, None), |s| (s.client.clone(), s.index.clone()));
        let id = id.filter(|_| client.is_some());
        let connect = id
            .and_then(|id| self.session(id))
            .and_then(|s| self.connect_spec(s));
        tab.update(cx, |q, cx| q.bind(id, client, index, connect, cx));
    }

    /// What a query tab needs to open a cursor connection to a database.
    fn connect_spec(&self, s: &DbSession) -> Option<crate::query_tab::ConnectSpec> {
        Some(crate::query_tab::ConnectSpec {
            profile: s.profile.clone(),
            secrets: self.secrets.clone(),
        })
    }

    fn load_schemas(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(client) = self.client_of(id) else {
            return;
        };
        if let Some(s) = self.session_mut(id) {
            s.tree.start_loading_schemas();
        }
        let task = self
            .runtime
            .spawn(async move { pgroove_core::catalog::schemas(&client).await });
        cx.spawn(async move |this, cx| {
            let result = flatten(task.await);
            this.update(cx, |this, cx| {
                if let Some(s) = this.session_mut(id) {
                    s.tree.set_schemas(result);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn load_databases(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(client) = self.client_of(id) else {
            return;
        };
        let wanted = self
            .session(id)
            .and_then(|s| {
                self.store
                    .profiles()
                    .iter()
                    .find(|p| p.name == s.profile.name)
            })
            .is_none_or(|p| p.show_all_databases);
        if !wanted {
            if let Some(s) = self.session_mut(id) {
                s.databases = None;
            }
            return;
        }
        let task = self
            .runtime
            .spawn(async move { pgroove_core::catalog::databases(&client).await });
        cx.spawn(async move |this, cx| {
            let result = flatten(task.await);
            this.update(cx, |this, cx| {
                match (this.session_mut(id), result) {
                    (Some(s), Ok(dbs)) => s.databases = Some(dbs),
                    (_, Err(e)) => log::warn!("could not list databases: {e}"),
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_extensions(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(client) = self.client_of(id) else {
            return;
        };
        let task = self
            .runtime
            .spawn(async move { pgroove_core::catalog::extensions(&client).await });
        cx.spawn(async move |this, cx| {
            let result = flatten(task.await);
            this.update(cx, |this, cx| {
                if let Some(s) = this.session_mut(id) {
                    s.tree.set_extensions(result);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn fetch_objects(&mut self, id: usize, schema: String, cx: &mut Context<Self>) {
        let Some(client) = self.client_of(id) else {
            return;
        };
        let name = schema.clone();
        let task = self
            .runtime
            .spawn(async move { pgroove_core::catalog::objects(&client, &name).await });
        cx.spawn(async move |this, cx| {
            let result = flatten(task.await);
            this.update(cx, |this, cx| {
                if let Some(s) = this.session_mut(id) {
                    s.tree.set_objects(&schema, result);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_completions(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(client) = self.client_of(id) else {
            return;
        };
        let task = self
            .runtime
            .spawn(async move { pgroove_core::completion::load(&client).await });
        cx.spawn(async move |this, cx| match flatten(task.await) {
            Ok(index) => {
                this.update(cx, |this, cx| {
                    if let Some(s) = this.session_mut(id) {
                        s.index = Some(index.clone());
                    }
                    for t in &this.tabs {
                        if let TabKind::Query(q, _) = t {
                            q.update(cx, |q, _| {
                                if q.session() == Some(id) {
                                    q.set_index(Some(index.clone()));
                                }
                            });
                        }
                    }
                })
                .ok();
            }
            Err(e) => log::warn!("could not load completion index: {e}"),
        })
        .detach();
    }

    /// The id of a ready session for a connection profile and database.
    fn ready_session_for(&self, connection: &str, database: &str) -> Option<usize> {
        self.sessions
            .iter()
            .find(|s| {
                s.client.is_some() && s.profile.name == connection && s.profile.database == database
            })
            .map(|s| s.id)
    }

    /// Reopens what was open last time as its database connects: table tabs, activity
    /// monitors, expanded schemas, and finally the tab that was in front.
    pub(crate) fn restore_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_tables.is_empty()
            && self.pending_activity.is_empty()
            && self.pending_expanded.is_empty()
            && self.pending_active.is_none()
        {
            return;
        }
        for p in std::mem::take(&mut self.pending_tables) {
            match self.ready_session_for(&p.connection, &p.database) {
                Some(sid) => self.open_table(sid, p.table, window, cx),
                None => self.pending_tables.push(p),
            }
        }
        for (c, d) in std::mem::take(&mut self.pending_activity) {
            match self.ready_session_for(&c, &d) {
                Some(sid) => self.open_activity(sid, window, cx),
                None => self.pending_activity.push((c, d)),
            }
        }
        for e in std::mem::take(&mut self.pending_expanded) {
            match self.ready_session_for(&e.connection, &e.database) {
                Some(sid) => {
                    let open = self
                        .session(sid)
                        .is_some_and(|s| s.tree.expanded_schemas().contains(&e.schema));
                    if !open {
                        self.toggle_schema(sid, e.schema, cx);
                    }
                }
                None => self.pending_expanded.push(e),
            }
        }
        // Items whose database never connected would wait forever; give up once nothing is
        // still connecting.
        let connecting = self
            .sessions
            .iter()
            .any(|s| matches!(s.status, SessionStatus::Connecting));
        if !connecting {
            self.pending_tables.clear();
            self.pending_activity.clear();
            self.pending_expanded.clear();
        }
        if self.pending_tables.is_empty()
            && self.pending_activity.is_empty()
            && let Some(active) = self.pending_active.take()
        {
            if let Some(ix) = self.find_tab(&active, cx) {
                self.active_tab = ix;
            }
            self.save_session(cx);
            cx.notify();
        }
    }

    /// Finds the tab matching a saved descriptor.
    fn find_tab(&self, active: &ActiveTab, cx: &App) -> Option<usize> {
        match active {
            ActiveTab::Query { index } => self
                .tabs
                .iter()
                .enumerate()
                .filter(|(_, t)| matches!(t, TabKind::Query(..)))
                .nth(*index)
                .map(|(i, _)| i),
            ActiveTab::Table {
                connection,
                database,
                schema,
                name,
            } => {
                let sid = self.ready_session_for(connection, database)?;
                self.tabs.iter().position(|t| match t {
                    TabKind::Table(v, s) => {
                        let t = v.read(cx).table();
                        *s == sid && t.schema == *schema && t.name == *name
                    }
                    _ => false,
                })
            }
            ActiveTab::Activity {
                connection,
                database,
            } => {
                let sid = self.ready_session_for(connection, database)?;
                self.tabs
                    .iter()
                    .position(|t| matches!(t, TabKind::Activity(_, s) if *s == sid))
            }
        }
    }

    /// Applies the search box text to every open database.
    pub(crate) fn apply_tree_filter(&mut self, cx: &mut Context<Self>) {
        let text = self.tree_filter.read(cx).value().to_string();
        let ids: Vec<usize> = self.sessions.iter().map(|s| s.id).collect();
        for id in ids {
            self.sync_filter(id, &text, cx);
        }
        self.save_session(cx);
        cx.notify();
    }

    fn sync_filter(&mut self, id: usize, text: &str, cx: &mut Context<Self>) {
        let need = self.session_mut(id).is_some_and(|s| {
            s.tree.set_filter(text);
            s.tree.needs_all_objects()
        });
        if need {
            self.load_all_objects(id, cx);
        }
    }

    /// Loads every object of the database so a search can look across schemas.
    fn load_all_objects(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(client) = self.client_of(id) else {
            return;
        };
        if let Some(s) = self.session_mut(id) {
            s.tree.start_loading_all();
        }
        let task = self
            .runtime
            .spawn(async move { pgroove_core::catalog::all_objects(&client).await });
        cx.spawn(async move |this, cx| {
            let result = flatten(task.await);
            this.update(cx, |this, cx| {
                if let Some(s) = this.session_mut(id) {
                    s.tree.set_all_objects(result);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reloads one database's schemas, open schemas' objects, extensions and completion data.
    pub(crate) fn refresh_session(&mut self, id: usize, cx: &mut Context<Self>) {
        let open = match self.session_mut(id) {
            Some(s) if s.client.is_some() => s.tree.refresh(),
            _ => return,
        };
        self.load_schemas(id, cx);
        for schema in open {
            self.fetch_objects(id, schema, cx);
        }
        self.load_extensions(id, cx);
        self.load_databases(id, cx);
        self.load_completions(id, cx);
        if self.session(id).is_some_and(|s| s.tree.needs_all_objects()) {
            self.load_all_objects(id, cx);
        }
        cx.notify();
    }

    pub(crate) fn refresh_all(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<usize> = self.ready_sessions().map(|s| s.id).collect();
        for id in ids {
            self.refresh_session(id, cx);
        }
    }

    /// Refreshes every open database of one saved connection.
    pub(crate) fn refresh_connection(&mut self, name: &str, cx: &mut Context<Self>) {
        let sessions: Vec<(usize, &str, bool)> = self
            .sessions
            .iter()
            .map(|s| (s.id, s.profile.name.as_str(), s.client.is_some()))
            .collect();
        let ids = ready_ids_of(&sessions, name);
        for id in ids {
            self.refresh_session(id, cx);
        }
    }

    pub(crate) fn toggle_schema(&mut self, sid: usize, schema: String, cx: &mut Context<Self>) {
        let fetch = self
            .session_mut(sid)
            .is_some_and(|s| s.tree.toggle(&schema));
        if fetch {
            self.fetch_objects(sid, schema, cx);
        }
        self.save_session(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::ready_ids_of;

    #[test]
    fn a_connection_refreshes_only_its_own_connected_databases() {
        // (id, connection, connected): two databases of `prod` are open, one still connecting.
        let sessions = [
            (1, "prod", true),
            (2, "test", true),
            (3, "prod", true),
            (4, "prod", false),
        ];
        assert_eq!(ready_ids_of(&sessions, "prod"), [1, 3]);
        assert_eq!(ready_ids_of(&sessions, "test"), [2]);
        // Nothing open, or an unknown name, refreshes nothing.
        assert!(ready_ids_of(&sessions, "other").is_empty());
        assert!(ready_ids_of(&[], "prod").is_empty());
        // Names match exactly, not by prefix or case.
        assert!(ready_ids_of(&sessions, "pro").is_empty());
        assert!(ready_ids_of(&sessions, "Prod").is_empty());
    }
}
