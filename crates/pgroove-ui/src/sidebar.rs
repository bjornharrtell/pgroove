use std::ops::Range;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pgroove_core::ConnectionProfile;
use pgroove_core::catalog::{self, ObjectKind};
use pgroove_core::data::TableRef;
use pgroove_core::sqlgen;

use crate::mode::ReadOnlyMode;
use crate::object_actions::Subject;
use crate::schema_tree::Row;
use crate::sessions::{DbSession, SessionStatus};
use crate::tabs::TabKind;
use crate::workspace::{
    SidebarActivate, SidebarCollapse, SidebarDown, SidebarExpand, SidebarUp, Workspace,
};
use pgroove_core::ddl::Maintenance;

/// Moves a list cursor by `delta` rows, staying inside `0..len`. With no cursor yet, moving
/// down selects the first row and moving up the last.
pub fn step_cursor(current: Option<usize>, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match current {
        None if delta >= 0 => 0,
        None => len - 1,
        Some(c) => (c.min(len - 1) as isize + delta).clamp(0, len as isize - 1) as usize,
    })
}

/// Height of every sidebar row at the normal interface size; the virtualized list needs them
/// all to be the same.
const ROW_HEIGHT: f32 = 28.;

/// The row height at the interface size in force, so the tree gets denser or looser with the
/// text instead of clipping it.
fn row_height(cx: &App) -> Pixels {
    px(pgroove_core::settings::scaled(
        ROW_HEIGHT,
        crate::theme::ui_scale(cx),
    ))
}

/// Left padding of the first tree level and the extra indent per level.
const TREE_BASE: f32 = 10.;
const INDENT_STEP: f32 = 16.;

/// Width of a row's chevron plus gap: leaf rows (no chevron) are indented by this
/// beyond their parent so their icon lines up with the parent's icon.
const CHEVRON_WIDTH: f32 = 22.;

/// Left padding for a leaf row under a node at `parent_depth`.
fn leaf_indent(parent_depth: usize) -> f32 {
    TREE_BASE + parent_depth as f32 * INDENT_STEP + CHEVRON_WIDTH
}

/// The size shown at the right edge of a relation row; empty without an estimate.
fn size_text(size: Option<i64>) -> String {
    size.map(catalog::format_size).unwrap_or_default()
}

/// Tooltip of an object row: its kind, plus the size when the catalog has one.
fn row_tip(kind: ObjectKind, size: Option<i64>, on_table: Option<&str>) -> String {
    // An index says what it is on: "index on orders".
    let what = match on_table {
        Some(table) => format!("{} on {table}", kind.label()),
        None => kind.label().to_string(),
    };
    match size.map(catalog::format_size) {
        Some(text) => format!("{what} · about {text}"),
        None => what,
    }
}

/// Whether a connection profile matches a lowercase sidebar filter.
pub(crate) fn profile_matches_filter(profile: &ConnectionProfile, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    [
        profile.name.as_str(),
        profile.group.as_str(),
        profile.host.as_str(),
        profile.database.as_str(),
    ]
    .iter()
    .any(|field| field.to_lowercase().contains(filter))
}

/// Hover tooltip for a connection row: endpoint details plus current session status.
fn connection_tooltip(
    profile: &ConnectionProfile,
    open: usize,
    ready: usize,
    failed: usize,
) -> String {
    let endpoint = format!(
        "{}@{}:{}/{}",
        profile.user, profile.host, profile.port, profile.database
    );
    let state = if open == 0 {
        "disconnected · click to connect".to_string()
    } else if ready > 1 {
        format!("connected ({ready} databases) · click to fold")
    } else if ready == 1 {
        "connected · click to fold".to_string()
    } else if failed > 0 {
        "connection failed · click to fold".to_string()
    } else {
        "connecting…".to_string()
    };
    format!("{endpoint} · {state}")
}

/// Hover tooltip for a database row.
fn database_tooltip(status: Option<&SessionStatus>, collapsed: bool) -> &'static str {
    match status {
        None => "Click to connect",
        Some(SessionStatus::Failed(_)) => "Connection failed · click to reconnect",
        Some(SessionStatus::Connecting) => "Connecting…",
        Some(SessionStatus::Ready { .. }) if collapsed => "Connected · click to expand",
        Some(SessionStatus::Ready { .. }) => "Connected · click to collapse (stays connected)",
    }
}

#[derive(Clone)]
enum SidebarItem {
    /// Header of a group of connections (only when there are several groups).
    Group {
        /// Lowercase key, as stored in the session.
        key: String,
        /// Name to show; empty for connections without a group.
        label: String,
        count: usize,
        active: usize,
        collapsed: bool,
    },
    Connection(usize, ConnectionProfile),
    Database {
        profile: ConnectionProfile,
        session: Option<usize>,
    },
    Tree(usize, usize, Row),
    Note(String),
}

impl Workspace {
    /// A tree row for a node at `depth`; each level indents by `INDENT_STEP`.
    fn tree_row(
        &self,
        id: impl Into<ElementId>,
        depth: usize,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        self.tree_row_px(id, TREE_BASE + depth as f32 * INDENT_STEP, cx)
    }

    /// A tree row with an explicit left padding in pixels.
    fn tree_row_px(
        &self,
        id: impl Into<ElementId>,
        left: f32,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        h_flex()
            .id(id)
            .gap_1p5()
            .pl(px(left))
            .pr_2()
            .h(row_height(cx))
            .flex_shrink_0()
            .items_center()
            .text_sm()
            .text_color(cx.theme().sidebar_foreground)
            .overflow_hidden()
    }

    fn render_tree_item(
        &self,
        sid: usize,
        j: usize,
        row: Row,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Ids must stay unique across the open databases.
        let i = sid * 1_000_000 + j;
        let muted = cx.theme().muted_foreground;
        let hover = cx.theme().sidebar_accent;
        let this = cx.entity();
        match row {
            Row::Schema { name, expanded } => {
                let n = name.clone();
                let (refresh_this, copy_name) = (this.clone(), name.clone());
                self.tree_row(("schema", i), 2, cx)
                    .cursor_pointer()
                    .hover(move |d| d.bg(hover))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size_4()
                        .text_color(muted),
                    )
                    .child(Icon::new(IconName::Folder).size_4().text_color(muted))
                    .child(name)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.toggle_schema(sid, n.clone(), cx)),
                    )
                    .context_menu(move |menu, _, cx| {
                        let (t, copy) = (refresh_this.clone(), copy_name.clone());
                        let open = refresh_this.clone();
                        let editable = !cx.global::<ReadOnlyMode>().0;
                        let (rename_this, drop_this) = (refresh_this.clone(), refresh_this.clone());
                        let (rename_name, drop_name) = (copy_name.clone(), copy_name.clone());
                        let menu = menu
                            .item(PopupMenuItem::new("Open Tab Here").on_click(
                                move |_, window, cx| {
                                    open.update(cx, |ws, cx| {
                                        ws.open_tab_here(sid, window, cx);
                                    })
                                },
                            ))
                            .item(PopupMenuItem::new("Refresh").on_click(move |_, _, cx| {
                                t.update(cx, |ws, cx| ws.refresh_session(sid, cx))
                            }))
                            .item(PopupMenuItem::new("Copy name").on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                            }));
                        if !editable {
                            return menu;
                        }
                        menu.separator()
                            .item(
                                PopupMenuItem::new("Rename…").on_click(move |_, window, cx| {
                                    let subject = Subject::Schema(rename_name.clone());
                                    rename_this.update(cx, |ws, cx| {
                                        ws.rename_object(sid, subject, window, cx)
                                    })
                                }),
                            )
                            .item(PopupMenuItem::new("Drop…").on_click(move |_, window, cx| {
                                let subject = Subject::Schema(drop_name.clone());
                                drop_this
                                    .update(cx, |ws, cx| ws.drop_object(sid, subject, window, cx))
                            }))
                    })
                    .into_any_element()
            }
            Row::Category {
                schema,
                category,
                expanded,
                count,
            } => self
                .tree_row(("category", i), 3, cx)
                .cursor_pointer()
                .hover(move |d| d.bg(hover))
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size_4()
                    .text_color(muted),
                )
                .child(Icon::new(IconName::Folder).size_4().text_color(muted))
                .child(category.label())
                .child(div().text_xs().text_color(muted).child(count.to_string()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(s) = this.session_mut(sid) {
                        s.tree.toggle_category(&schema, category);
                    }
                    cx.notify();
                }))
                .into_any_element(),
            Row::Object {
                schema,
                name,
                kind,
                size,
                on_table,
            } => {
                let icon = match kind {
                    ObjectKind::View | ObjectKind::MaterializedView => IconName::Eye,
                    ObjectKind::Sequence => IconName::Hash,
                    ObjectKind::Index => IconName::ListTree,
                    ObjectKind::Function | ObjectKind::Procedure | ObjectKind::Aggregate => {
                        IconName::Braces
                    }
                    ObjectKind::EnumType | ObjectKind::CompositeType | ObjectKind::DomainType => {
                        IconName::Type
                    }
                    _ => IconName::Table,
                };
                let has_definition = matches!(
                    kind,
                    ObjectKind::Function | ObjectKind::Procedure | ObjectKind::EnumType
                );
                let (s, n) = (schema.clone(), name.clone());
                let ctx_this = this.clone();
                let row = self
                    .tree_row_px(("object", i), leaf_indent(4), cx)
                    .child(Icon::new(icon).size_4().text_color(muted))
                    // The name yields space so the trailing size sits at the right edge.
                    .child(div().flex_1().truncate().child(name.clone()))
                    .child(div().text_xs().text_color(muted).child(size_text(size)))
                    .tooltip(move |window, cx| {
                        Tooltip::new(row_tip(kind, size, on_table.as_deref())).build(window, cx)
                    });
                let row = if kind.is_relation() {
                    let table = TableRef::new(schema.clone(), name.clone());
                    row.cursor_pointer()
                        .hover(move |d| d.bg(hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_table(sid, table.clone(), window, cx)
                        }))
                } else if has_definition {
                    row.cursor_pointer()
                        .hover(move |d| d.bg(hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.show_definition(sid, s.clone(), n.clone(), kind, window, cx)
                        }))
                } else {
                    row
                };
                let (s, n) = (schema.clone(), name.clone());
                // MERGE arrived in PostgreSQL 15, so older servers do not offer it.
                let merge = self.session(sid).is_some_and(|s| match &s.status {
                    SessionStatus::Ready { version } => sqlgen::supports_merge(version),
                    _ => false,
                });
                row.context_menu(move |menu, window, cx| {
                    let editable = !cx.global::<ReadOnlyMode>().0;
                    let qualified = format!(
                        "{}.{}",
                        pgroove_core::data::pretty_ident(&s),
                        pgroove_core::data::pretty_ident(&n)
                    );
                    let table = TableRef::new(s.clone(), n.clone());
                    let mut menu = menu;
                    if kind.is_relation() {
                        let (t1, t2, tb1, tb2) = (
                            ctx_this.clone(),
                            ctx_this.clone(),
                            table.clone(),
                            table.clone(),
                        );
                        menu = menu
                            .item(
                                PopupMenuItem::new("Open data").on_click(move |_, window, cx| {
                                    t1.update(cx, |ws, cx| {
                                        ws.open_table(sid, tb1.clone(), window, cx)
                                    })
                                }),
                            )
                            .item(PopupMenuItem::new("Open structure").on_click(
                                move |_, window, cx| {
                                    t2.update(cx, |ws, cx| {
                                        ws.open_structure(sid, tb2.clone(), window, cx)
                                    })
                                },
                            ));
                        let submenu = PopupMenu::build(window, cx, {
                            let this = ctx_this.clone();
                            let table = table.clone();
                            move |menu, _, _| {
                                let mut menu = menu;
                                for statement in sqlgen::Statement::ALL {
                                    if statement == sqlgen::Statement::Merge && !merge {
                                        continue;
                                    }
                                    let (this, table) = (this.clone(), table.clone());
                                    menu =
                                        menu.item(PopupMenuItem::new(statement.label()).on_click(
                                            move |_, window, cx| {
                                                this.update(cx, |ws, cx| {
                                                    ws.generate_sql(
                                                        sid,
                                                        table.clone(),
                                                        statement,
                                                        window,
                                                        cx,
                                                    )
                                                })
                                            },
                                        ));
                                }
                                menu
                            }
                        });
                        menu = menu.item(PopupMenuItem::submenu("Generate SQL", submenu));
                    }
                    if has_definition {
                        let (t, s2, n2) = (ctx_this.clone(), s.clone(), n.clone());
                        menu = menu.item(PopupMenuItem::new("Show definition").on_click(
                            move |_, window, cx| {
                                t.update(cx, |ws, cx| {
                                    ws.show_definition(
                                        sid,
                                        s2.clone(),
                                        n2.clone(),
                                        kind,
                                        window,
                                        cx,
                                    )
                                })
                            },
                        ));
                    }
                    let copy = if kind.is_relation() {
                        qualified
                    } else {
                        n.clone()
                    };
                    let menu =
                        menu.item(PopupMenuItem::new("Copy name").on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                        }));
                    if !editable {
                        return menu;
                    }
                    let subject = Subject::Object {
                        schema: s.clone(),
                        name: n.clone(),
                        kind,
                    };
                    let (rename_this, drop_this) = (ctx_this.clone(), ctx_this.clone());
                    let (rename_subject, drop_subject) = (subject.clone(), subject.clone());
                    // Analyze, vacuum and truncate, for the kinds the server accepts them on.
                    let mut menu = menu;
                    let ops: Vec<Maintenance> = Maintenance::ALL
                        .into_iter()
                        .filter(|op| op.applies_to(kind))
                        .collect();
                    if !ops.is_empty() {
                        menu = menu.separator();
                        for op in ops {
                            let (this, subject) = (ctx_this.clone(), subject.clone());
                            // Truncate asks first, so it ends in an ellipsis like Rename and Drop.
                            let label = if op == Maintenance::Truncate {
                                format!("{}…", op.label())
                            } else {
                                op.label().to_string()
                            };
                            menu = menu.item(PopupMenuItem::new(label).on_click(
                                move |_, window, cx| {
                                    let subject = subject.clone();
                                    this.update(cx, |ws, cx| {
                                        ws.maintain_object(sid, subject, op, window, cx)
                                    })
                                },
                            ));
                        }
                    }
                    menu.separator()
                        .item(
                            PopupMenuItem::new("Rename…").on_click(move |_, window, cx| {
                                let subject = rename_subject.clone();
                                rename_this
                                    .update(cx, |ws, cx| ws.rename_object(sid, subject, window, cx))
                            }),
                        )
                        .item(PopupMenuItem::new("Drop…").on_click(move |_, window, cx| {
                            let subject = drop_subject.clone();
                            drop_this.update(cx, |ws, cx| ws.drop_object(sid, subject, window, cx))
                        }))
                })
                .into_any_element()
            }
            Row::ExtensionsHeader { expanded, count } => self
                .tree_row(("extensions", i), 2, cx)
                .cursor_pointer()
                .hover(move |d| d.bg(hover))
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size_4()
                    .text_color(muted),
                )
                .child(Icon::new(IconName::Puzzle).size_4().text_color(muted))
                .child(format!("Extensions ({})", count.unwrap_or(0)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(s) = this.session_mut(sid) {
                        s.tree.toggle_extensions();
                    }
                    cx.notify();
                }))
                .into_any_element(),
            Row::Extension { name, version } => self
                .tree_row_px(("extension", i), leaf_indent(2), cx)
                .child(Icon::new(IconName::Puzzle).size_4().text_color(muted))
                .child(name)
                .child(div().text_xs().text_color(muted).child(version))
                .into_any_element(),
            Row::Message(m) => div()
                .pl(px(leaf_indent(3)))
                .h(row_height(cx))
                .flex_shrink_0()
                .flex()
                .items_center()
                .text_xs()
                .text_color(muted)
                .child(m)
                .into_any_element(),
        }
    }

    fn connection_row(
        &self,
        i: usize,
        p: ConnectionProfile,
        filtering: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let open_sessions: Vec<&DbSession> = self
            .sessions
            .iter()
            .filter(|s| s.profile.name == p.name)
            .collect();
        let open_count = open_sessions.len();
        let is_active = open_count > 0;
        let ready_count = open_sessions
            .iter()
            .filter(|s| matches!(s.status, SessionStatus::Ready { .. }))
            .count();
        let failed_count = open_sessions
            .iter()
            .filter(|s| matches!(s.status, SessionStatus::Failed(_)))
            .count();
        let is_expanded = is_active && (filtering || !self.collapsed_connections.contains(&p.name));
        let icon_color = if ready_count > 0 {
            theme.success
        } else if failed_count > 0 {
            theme.danger
        } else if is_active {
            theme.warning
        } else {
            theme.muted_foreground
        };
        let tip = connection_tooltip(&p, open_count, ready_count, failed_count);
        let (pc, pe, pd, pdisc) = (p.clone(), p.clone(), p.name.clone(), p.name.clone());
        let hover = theme.sidebar_accent;
        let (menu_this, menu_profile) = (cx.entity(), p.clone());
        self.tree_row(("conn", i), 0, cx)
            .group("conn-row")
            .gap_1()
            .cursor_pointer()
            .hover(move |d| d.bg(hover))
            .when(is_active, |d| d.bg(theme.sidebar_accent))
            .child(
                Icon::new(if is_expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size_4()
                .text_color(theme.muted_foreground),
            )
            .child(Icon::new(IconName::Server).size_4().text_color(icon_color))
            .child(div().flex_1().truncate().child(p.name.clone()))
            .children(p.color.map(|c| {
                div()
                    .size(px(8.))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(rgb(c.rgb()))
            }))
            .child(
                h_flex()
                    .invisible()
                    .group_hover("conn-row", |d| d.visible())
                    .when(is_active, |d| {
                        d.child(
                            Button::new(("disc", i))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Unplug)
                                .tooltip("Disconnect")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.request_close_profile(pdisc.clone(), window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new(("edit", i))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Settings)
                            .tooltip("Edit connection")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_form(Some(pe.clone()), window, cx)
                            })),
                    )
                    .child(
                        Button::new(("delete", i))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Trash)
                            .tooltip("Delete connection")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.confirm_delete(pd.clone(), window, cx)
                            })),
                    ),
            )
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                if is_active {
                    this.toggle_connection_fold(&pc.name, cx);
                } else {
                    this.open_session(pc.clone(), cx);
                }
            }))
            .context_menu(move |menu, _, _| {
                let (conn_this, ref_this, edit_this, dup_this, del_this) = (
                    menu_this.clone(),
                    menu_this.clone(),
                    menu_this.clone(),
                    menu_this.clone(),
                    menu_this.clone(),
                );
                let (p_conn, p_ref, p_edit, p_dup, p_del) = (
                    menu_profile.clone(),
                    menu_profile.name.clone(),
                    menu_profile.clone(),
                    menu_profile.clone(),
                    menu_profile.name.clone(),
                );
                let menu = if is_active {
                    menu.item(
                        PopupMenuItem::new("Disconnect").on_click(move |_, window, cx| {
                            conn_this.update(cx, |ws, cx| {
                                ws.request_close_profile(p_conn.name.clone(), window, cx)
                            })
                        }),
                    )
                } else {
                    menu.item(PopupMenuItem::new("Connect").on_click(move |_, _, cx| {
                        conn_this.update(cx, |ws, cx| {
                            ws.open_session(p_conn.clone(), cx);
                        })
                    }))
                };
                menu.item(
                    PopupMenuItem::new("Refresh")
                        .disabled(ready_count == 0)
                        .on_click(move |_, _, cx| {
                            ref_this.update(cx, |ws, cx| ws.refresh_connection(&p_ref, cx))
                        }),
                )
                .separator()
                .item(PopupMenuItem::new("Edit…").on_click(move |_, window, cx| {
                    edit_this.update(cx, |ws, cx| ws.open_form(Some(p_edit.clone()), window, cx))
                }))
                .item(
                    PopupMenuItem::new("Duplicate…").on_click(move |_, window, cx| {
                        dup_this
                            .update(cx, |ws, cx| ws.duplicate_profile(p_dup.clone(), window, cx))
                    }),
                )
                .item(
                    PopupMenuItem::new("Delete…").on_click(move |_, window, cx| {
                        del_this.update(cx, |ws, cx| ws.confirm_delete(p_del.clone(), window, cx))
                    }),
                )
            })
            .into_any_element()
    }

    fn database_row(
        &self,
        i: usize,
        profile: ConnectionProfile,
        session: Option<usize>,
        filtering: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let hover = theme.sidebar_accent;
        let status = session.and_then(|id| self.session(id)).map(|s| &s.status);
        let open = session.is_some();
        let ready = matches!(status, Some(SessionStatus::Ready { .. }));
        let failed = matches!(status, Some(SessionStatus::Failed(_)));
        let collapsed = self
            .collapsed_databases
            .contains(&(profile.name.clone(), profile.database.clone()));
        let expanded = open && (filtering || !collapsed);
        let icon_color = match status {
            Some(SessionStatus::Ready { .. }) => theme.success,
            Some(SessionStatus::Failed(_)) => theme.danger,
            Some(SessionStatus::Connecting) => theme.warning,
            None => theme.muted_foreground,
        };
        let tip = database_tooltip(status, collapsed);
        let name = profile.database.clone();
        let fold_key = (profile.name.clone(), profile.database.clone());
        let menu_this = cx.entity();
        let mut row = self
            .tree_row(("database", i), 1, cx)
            .group("db-row")
            .cursor_pointer()
            .hover(move |d| d.bg(hover))
            .child(
                Icon::new(if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size_4()
                .text_color(theme.muted_foreground),
            )
            .child(
                Icon::new(IconName::Database)
                    .size_4()
                    .text_color(icon_color),
            )
            .child(div().flex_1().truncate().child(name))
            .when_some(session, |d, id| {
                d.child(
                    h_flex()
                        .invisible()
                        .group_hover("db-row", |d| d.visible())
                        .child(
                            Button::new(("db-disc", i))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Unplug)
                                .tooltip("Disconnect this database")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.request_close_session(id, window, cx)
                                })),
                        ),
                )
            })
            .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| match session {
                Some(id) if failed => {
                    this.collapsed_databases.remove(&fold_key);
                    this.reconnect_session(id, cx);
                }
                Some(_) => this.toggle_database_fold(&fold_key.0, &fold_key.1, cx),
                None => {
                    this.open_session(profile.clone(), cx);
                }
            }));
        if open {
            row = row.font_weight(FontWeight::MEDIUM);
        }
        row.context_menu(move |menu, _, _| {
            let (open_this, refresh_this, reconnect_this, disc_this) = (
                menu_this.clone(),
                menu_this.clone(),
                menu_this.clone(),
                menu_this.clone(),
            );
            // A database that is not open has no connection to run a query on, and no tree to
            // refresh.
            menu.item(PopupMenuItem::new("Open query").disabled(!ready).on_click(
                move |_, window, cx| {
                    if let Some(id) = session {
                        open_this.update(cx, |ws, cx| {
                            ws.open_tab_here(id, window, cx);
                        })
                    }
                },
            ))
            .item(
                PopupMenuItem::new("Refresh")
                    .disabled(!ready)
                    .on_click(move |_, _, cx| {
                        if let Some(id) = session {
                            refresh_this.update(cx, |ws, cx| ws.refresh_session(id, cx))
                        }
                    }),
            )
            .item(
                PopupMenuItem::new("Reconnect")
                    .disabled(session.is_none())
                    .on_click(move |_, _, cx| {
                        if let Some(id) = session {
                            reconnect_this.update(cx, |ws, cx| ws.reconnect_session(id, cx))
                        }
                    }),
            )
            .item(
                PopupMenuItem::new("Disconnect")
                    .disabled(session.is_none())
                    .on_click(move |_, window, cx| {
                        if let Some(id) = session {
                            disc_this.update(cx, |ws, cx| ws.request_close_session(id, window, cx))
                        }
                    }),
            )
        })
        .into_any_element()
    }

    /// The rows of the sidebar tree, top to bottom.
    fn sidebar_items(&self, cx: &App) -> Vec<SidebarItem> {
        let filter = self.tree_filter.read(cx).value().trim().to_lowercase();
        let filtering = !filter.is_empty();
        let profiles = self.store.profiles();
        let ordered: Vec<(usize, ConnectionProfile)> =
            pgroove_core::profile::grouped_order(profiles)
                .into_iter()
                .filter_map(|(i, p)| {
                    let open: Vec<&DbSession> = self
                        .sessions
                        .iter()
                        .filter(|s| s.profile.name == p.name)
                        .collect();
                    if self.connected_only && open.is_empty() {
                        return None;
                    }
                    if filtering {
                        let matches_profile = profile_matches_filter(p, &filter);
                        let matches_open = open.iter().any(|s| {
                            s.profile.database.to_lowercase().contains(&filter)
                                || s.tree.has_filter_matches()
                        });
                        if !matches_profile && !matches_open {
                            return None;
                        }
                    }
                    Some((i, p.clone()))
                })
                .collect();
        let grouped = pgroove_core::profile::has_several_groups(profiles);
        let mut items: Vec<SidebarItem> = Vec::new();
        let mut current: Option<String> = None;
        for (i, p) in &ordered {
            if grouped {
                let key = p.group.trim().to_lowercase();
                if current.as_ref() != Some(&key) {
                    let group_members: Vec<&ConnectionProfile> = ordered
                        .iter()
                        .map(|(_, q)| q)
                        .filter(|q| q.group.trim().to_lowercase() == key)
                        .collect();
                    let active = group_members
                        .iter()
                        .filter(|q| self.sessions.iter().any(|s| s.profile.name == q.name))
                        .count();
                    let collapsed = !filtering && self.collapsed_groups.contains(&key);
                    items.push(SidebarItem::Group {
                        collapsed,
                        label: p.group.trim().to_string(),
                        count: group_members.len(),
                        active,
                        key: key.clone(),
                    });
                    current = Some(key.clone());
                }
                if !filtering && self.collapsed_groups.contains(&key) {
                    continue;
                }
            }
            let open: Vec<&DbSession> = self
                .sessions
                .iter()
                .filter(|s| s.profile.name == p.name)
                .collect();
            items.push(SidebarItem::Connection(*i, p.clone()));
            if open.is_empty() || (!filtering && self.collapsed_connections.contains(&p.name)) {
                continue;
            }
            let mut names: std::collections::BTreeSet<String> =
                open.iter().map(|s| s.profile.database.clone()).collect();
            for s in open.iter().filter(|_| p.show_all_databases) {
                if let Some(dbs) = &s.databases {
                    names.extend(dbs.iter().cloned());
                }
            }
            for name in names {
                let session = open.iter().find(|s| s.profile.database == name);
                if filtering
                    && !profile_matches_filter(p, &filter)
                    && !name.to_lowercase().contains(&filter)
                    && !session.is_some_and(|s| s.tree.has_filter_matches())
                {
                    continue;
                }
                items.push(SidebarItem::Database {
                    profile: ConnectionProfile {
                        database: name.clone(),
                        ..p.clone()
                    },
                    session: session.map(|s| s.id),
                });
                let db_collapsed = !filtering
                    && self
                        .collapsed_databases
                        .contains(&(p.name.clone(), name.clone()));
                if let Some(s) = session
                    && !db_collapsed
                {
                    match &s.status {
                        SessionStatus::Connecting => {
                            items.push(SidebarItem::Note("Connecting…".into()))
                        }
                        SessionStatus::Failed(e) => {
                            items.push(SidebarItem::Note(format!("Couldn't connect: {e}")))
                        }
                        SessionStatus::Ready { .. } => items.extend(
                            s.tree
                                .rows()
                                .into_iter()
                                .enumerate()
                                .map(|(j, r)| SidebarItem::Tree(s.id, j, r)),
                        ),
                    }
                }
            }
        }
        items
    }

    /// The table shown in the front tab, with the database it belongs to.
    fn active_table(&self, cx: &App) -> Option<(usize, TableRef)> {
        match self.tabs.get(self.active_tab)? {
            TabKind::Table(v, sid) => Some((*sid, v.read(cx).table().clone())),
            _ => None,
        }
    }

    /// Whether a sidebar row is expanded (`None` for rows that can't expand).
    fn item_expanded(&self, item: &SidebarItem, filtering: bool) -> Option<bool> {
        match item {
            SidebarItem::Group { collapsed, .. } => Some(!collapsed),
            SidebarItem::Connection(_, p) => {
                let active = self.sessions.iter().any(|s| s.profile.name == p.name);
                Some(active && (filtering || !self.collapsed_connections.contains(&p.name)))
            }
            SidebarItem::Database { profile, session } => Some(
                session.is_some()
                    && (filtering
                        || !self
                            .collapsed_databases
                            .contains(&(profile.name.clone(), profile.database.clone()))),
            ),
            SidebarItem::Tree(
                _,
                _,
                Row::Schema { expanded, .. }
                | Row::Category { expanded, .. }
                | Row::ExtensionsHeader { expanded, .. },
            ) => Some(*expanded),
            _ => None,
        }
    }

    /// Does what clicking the row does (never disconnects an open session).
    fn activate_item(&mut self, item: &SidebarItem, window: &mut Window, cx: &mut Context<Self>) {
        match item {
            SidebarItem::Group { key, .. } => self.toggle_group(key.clone(), cx),
            SidebarItem::Connection(_, p) => {
                if self.sessions.iter().any(|s| s.profile.name == p.name) {
                    self.toggle_connection_fold(&p.name, cx);
                } else {
                    self.open_session(p.clone(), cx);
                }
            }
            SidebarItem::Database { profile, session } => match session {
                Some(id)
                    if matches!(
                        self.session(*id).map(|s| &s.status),
                        Some(SessionStatus::Failed(_))
                    ) =>
                {
                    self.collapsed_databases
                        .remove(&(profile.name.clone(), profile.database.clone()));
                    self.reconnect_session(*id, cx);
                }
                Some(_) => self.toggle_database_fold(&profile.name, &profile.database, cx),
                None => {
                    self.open_session(profile.clone(), cx);
                }
            },
            SidebarItem::Tree(sid, _, row) => match row {
                Row::Schema { name, .. } => self.toggle_schema(*sid, name.clone(), cx),
                Row::Category {
                    schema, category, ..
                } => {
                    if let Some(s) = self.session_mut(*sid) {
                        s.tree.toggle_category(schema, *category);
                    }
                    cx.notify();
                }
                Row::ExtensionsHeader { .. } => {
                    if let Some(s) = self.session_mut(*sid) {
                        s.tree.toggle_extensions();
                    }
                    cx.notify();
                }
                Row::Object {
                    schema, name, kind, ..
                } => {
                    if kind.is_relation() {
                        let table = TableRef::new(schema.clone(), name.clone());
                        self.open_table(*sid, table, window, cx);
                    } else if matches!(
                        kind,
                        ObjectKind::Function | ObjectKind::Procedure | ObjectKind::EnumType
                    ) {
                        self.show_definition(*sid, schema.clone(), name.clone(), *kind, window, cx);
                    }
                }
                Row::Extension { .. } | Row::Message(_) => {}
            },
            SidebarItem::Note(_) => {}
        }
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.sidebar_items(cx).len();
        self.cursor = step_cursor(self.cursor, len, delta);
        if let Some(c) = self.cursor {
            self.sidebar_scroll
                .scroll_to_item(c, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    /// Right and left arrows: expand a collapsed row, or collapse an expanded one.
    fn expand_cursor(&mut self, expand: bool, window: &mut Window, cx: &mut Context<Self>) {
        let filtering = !self.tree_filter.read(cx).value().trim().is_empty();
        let items = self.sidebar_items(cx);
        let Some(item) = self.cursor.and_then(|c| items.get(c)) else {
            return;
        };
        if self.item_expanded(item, filtering) == Some(!expand) {
            if !expand
                && let SidebarItem::Database {
                    profile,
                    session: Some(_),
                } = item
            {
                self.toggle_database_fold(&profile.name, &profile.database, cx);
                return;
            }
            self.activate_item(item, window, cx);
        }
    }

    pub(crate) fn toggle_connection_fold(&mut self, name: &str, cx: &mut Context<Self>) {
        if !self.collapsed_connections.remove(name) {
            self.collapsed_connections.insert(name.to_string());
        }
        cx.notify();
    }

    pub(crate) fn toggle_database_fold(&mut self, name: &str, db: &str, cx: &mut Context<Self>) {
        let key = (name.to_string(), db.to_string());
        if !self.collapsed_databases.remove(&key) {
            self.collapsed_databases.insert(key);
        }
        cx.notify();
    }

    /// Folds every expanded connection, database, and schema in the tree without disconnecting.
    pub(crate) fn collapse_all_sidebar(&mut self, cx: &mut Context<Self>) {
        for s in &mut self.sessions {
            self.collapsed_connections.insert(s.profile.name.clone());
            self.collapsed_databases
                .insert((s.profile.name.clone(), s.profile.database.clone()));
            s.tree.collapse_all();
        }
        cx.notify();
    }

    pub(crate) fn toggle_connected_only(&mut self, cx: &mut Context<Self>) {
        self.connected_only = !self.connected_only;
        self.cursor = None;
        cx.notify();
    }

    fn toggle_group(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.collapsed_groups.remove(&key) {
            self.collapsed_groups.insert(key);
        }
        self.save_session(cx);
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn group_row(
        &self,
        ix: usize,
        key: &str,
        label: &str,
        count: usize,
        active: usize,
        collapsed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let key = key.to_string();
        let hover = theme.sidebar_accent;
        let label = if label.is_empty() { "Ungrouped" } else { label };
        let menu_this = cx.entity();
        let (menu_key, disc_key) = (key.clone(), key.clone());
        let count_label = if active > 0 {
            format!("{active}/{count}")
        } else {
            count.to_string()
        };
        // Looks like an accordion header (title left, chevron right, ruled between groups);
        // the rows stay in the virtualized list, which an accordion's content could not be.
        // The list assumes every row is the same height, so the header keeps that height; a
        // full-width tinted strip sets it apart.
        div()
            .h(row_height(cx))
            .flex_shrink_0()
            .child(
                h_flex()
                    .id(("group", ix))
                    .size_full()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .bg(theme.foreground.opacity(0.06))
                    .cursor_pointer()
                    .hover(move |d| d.bg(hover))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(label.to_string()),
                    )
                    .when(active > 0, |d| {
                        d.child(
                            div()
                                .size(px(6.))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(theme.success),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(count_label),
                    )
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .xsmall()
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .rotate(percentage(if collapsed { 0. } else { 0.5 })),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(key.clone(), cx)))
                    .context_menu(move |menu, _, _| {
                        let (tog_this, disc_this) = (menu_this.clone(), menu_this.clone());
                        let (tk, dk) = (menu_key.clone(), disc_key.clone());
                        menu.item(
                            PopupMenuItem::new(if collapsed { "Expand" } else { "Collapse" })
                                .on_click(move |_, _, cx| {
                                    tog_this.update(cx, |ws, cx| ws.toggle_group(tk.clone(), cx))
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Disconnect all")
                                .disabled(active == 0)
                                .on_click(move |_, window, cx| {
                                    disc_this.update(cx, |ws, cx| {
                                        ws.request_close_group(&dk, window, cx)
                                    })
                                }),
                        )
                    }),
            )
            .into_any_element()
    }

    pub(crate) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let filtering = !self.tree_filter.read(cx).value().trim().is_empty();
        let active_conns: std::collections::HashSet<&str> = self
            .sessions
            .iter()
            .map(|s| s.profile.name.as_str())
            .collect();
        let active_count = active_conns.len();
        let items = self.sidebar_items(cx);
        let empty = items.is_empty();
        let empty_text = if self.store.profiles().is_empty() {
            "Add a connection to get started."
        } else if self.connected_only && active_count == 0 {
            "No active connections."
        } else {
            "No matching connections or objects."
        };
        let items = Rc::new(items);
        let count = items.len();
        let list = uniform_list(
            "sidebar-rows",
            count,
            cx.processor(move |this, range: Range<usize>, window, cx| {
                let theme = cx.theme().clone();
                let open_table = this.active_table(cx);
                let focused = this.sidebar_focus.contains_focused(window, cx);
                range
                    .map(|ix| {
                        let element = match &items[ix] {
                            SidebarItem::Group {
                                key,
                                label,
                                count,
                                active,
                                collapsed,
                            } => this.group_row(ix, key, label, *count, *active, *collapsed, cx),
                            SidebarItem::Connection(i, p) => {
                                this.connection_row(*i, p.clone(), filtering, cx)
                            }
                            SidebarItem::Database { profile, session } => {
                                this.database_row(ix, profile.clone(), *session, filtering, cx)
                            }
                            SidebarItem::Tree(sid, j, r) => {
                                this.render_tree_item(*sid, *j, r.clone(), cx)
                            }
                            SidebarItem::Note(m) => div()
                                .pl(px(leaf_indent(2)))
                                .pr_2()
                                .h(row_height(cx))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(div().flex_1().min_w_0().truncate().child(m.clone()))
                                .into_any_element(),
                        };
                        // The table open in the front tab is marked; the keyboard cursor
                        // shows only while the sidebar has focus.
                        let is_open = matches!(
                            (&items[ix], &open_table),
                            (
                                SidebarItem::Tree(sid, _, Row::Object { schema, name, .. }),
                                Some((open_sid, t)),
                            ) if sid == open_sid && *schema == t.schema && *name == t.name
                        );
                        let is_cursor = focused && this.cursor == Some(ix);
                        div()
                            .w_full()
                            .h(row_height(cx))
                            .flex_shrink_0()
                            .border_l_2()
                            .border_color(if is_cursor {
                                theme.primary
                            } else {
                                gpui::transparent_black()
                            })
                            .when(is_open, |d| d.bg(theme.list_active))
                            .when(is_cursor, |d| d.bg(theme.sidebar_accent))
                            .child(element)
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.sidebar_scroll)
        .size_full();
        let body = if empty {
            div()
                .p_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(empty_text)
                .into_any_element()
        } else {
            list.into_any_element()
        };
        let conn_only_btn = Button::new("connected-only")
            .xsmall()
            .icon(IconName::Plug)
            .tooltip(if self.connected_only {
                "Showing connected only · click to show all"
            } else {
                "Show connected only"
            })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_connected_only(cx)));
        let conn_only_btn = if self.connected_only {
            conn_only_btn.outline()
        } else {
            conn_only_btn.ghost()
        };
        v_flex()
            .size_full()
            .track_focus(&self.sidebar_focus)
            .key_context("Sidebar")
            .on_action(cx.listener(|this, _: &SidebarUp, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &SidebarDown, _, cx| this.move_cursor(1, cx)))
            .on_action(cx.listener(|this, _: &SidebarActivate, window, cx| {
                let items = this.sidebar_items(cx);
                if let Some(item) = this.cursor.and_then(|c| items.get(c)) {
                    this.activate_item(item, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SidebarExpand, window, cx| {
                this.expand_cursor(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SidebarCollapse, window, cx| {
                this.expand_cursor(false, window, cx)
            }))
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                h_flex()
                    .px_3()
                    .h(crate::theme::ui_px(32., cx))
                    .justify_between()
                    .items_center()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Connections"),
                            )
                            .when(active_count > 0, |d| {
                                d.child(div().size(px(6.)).rounded_full().bg(theme.success))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(active_count.to_string()),
                                    )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(conn_only_btn)
                            .child(
                                Button::new("collapse-all")
                                    .ghost()
                                    .xsmall()
                                    .disabled(active_count == 0)
                                    .icon(IconName::ChevronsDownUp)
                                    .tooltip("Collapse all (keeps connections open)")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.collapse_all_sidebar(cx)),
                                    ),
                            )
                            .child(
                                Button::new("refresh-tree")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .tooltip("Refresh schema tree")
                                    .on_click(cx.listener(|this, _, _, cx| this.refresh_all(cx))),
                            )
                            .child(
                                Button::new("add")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .tooltip("New connection")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_form(None, window, cx)
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .pb_2()
                    .child(Input::new(&self.tree_filter).small().cleanable(true)),
            )
            .child(
                div()
                    .id("sidebar-list")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    // Clicking the tree gives it keyboard focus (the search box keeps its own).
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            window.focus(&this.sidebar_focus, cx);
                            cx.notify();
                        }),
                    )
                    .child(body)
                    // The list scrolls with the wheel; the bar shows how much there is.
                    .when(!empty, |d| {
                        use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
                        d.child(
                            div()
                                .absolute()
                                .top_0()
                                .right_0()
                                .bottom_0()
                                .w(Scrollbar::width())
                                .child(
                                    Scrollbar::vertical(&self.sidebar_scroll)
                                        .mode(ScrollbarMode::Scrolling)
                                        .viewport_from_layout(),
                                ),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{leaf_indent, row_tip, size_text, step_cursor};

    #[test]
    fn object_rows_show_the_catalog_size() {
        assert_eq!(size_text(Some(1536)), "1.5 kB");
        assert_eq!(size_text(None), "", "no estimate, nothing to show");
        assert_eq!(
            row_tip(pgroove_core::catalog::ObjectKind::Table, Some(1536), None),
            "table · about 1.5 kB"
        );
        assert_eq!(
            row_tip(pgroove_core::catalog::ObjectKind::View, None, None),
            "view"
        );
    }

    #[test]
    fn an_index_row_says_what_it_is_on() {
        use pgroove_core::catalog::ObjectKind::Index;
        assert_eq!(
            row_tip(Index, Some(16384), Some("orders")),
            "index on orders · about 16 kB"
        );
        // An index the catalog has no size for yet still names its table.
        assert_eq!(row_tip(Index, None, Some("orders")), "index on orders");
    }

    #[test]
    fn cursor_steps_stay_in_range() {
        assert_eq!(step_cursor(None, 0, 1), None, "an empty list has no cursor");
        assert_eq!(step_cursor(None, 5, 1), Some(0));
        assert_eq!(step_cursor(None, 5, -1), Some(4));
        assert_eq!(step_cursor(Some(0), 5, -1), Some(0), "clamped at the top");
        assert_eq!(step_cursor(Some(4), 5, 1), Some(4), "clamped at the bottom");
        assert_eq!(step_cursor(Some(2), 5, 1), Some(3));
        assert_eq!(step_cursor(Some(2), 5, -1), Some(1));
        assert_eq!(
            step_cursor(Some(9), 5, 0),
            Some(4),
            "a stale cursor is pulled back in"
        );
        assert_eq!(step_cursor(Some(3), 0, 1), None);
    }

    #[test]
    fn leaf_icons_align_with_the_parent_icon() {
        // A parent's icon sits after its chevron; its leaf rows start at the same x.
        assert_eq!(leaf_indent(3), 10. + 3. * 16. + 22.);
        assert!(leaf_indent(3) > leaf_indent(2));
    }

    #[test]
    fn profile_filter_matches_name_group_host_and_database() {
        let p = pgroove_core::ConnectionProfile {
            name: "Prod EU".into(),
            group: "Production".into(),
            host: "db-eu.internal".into(),
            database: "billing".into(),
            ..Default::default()
        };
        assert!(super::profile_matches_filter(&p, ""));
        assert!(super::profile_matches_filter(&p, "prod"));
        assert!(super::profile_matches_filter(&p, "production"));
        assert!(super::profile_matches_filter(&p, "db-eu"));
        assert!(super::profile_matches_filter(&p, "bill"));
        assert!(!super::profile_matches_filter(&p, "staging"));
    }

    #[test]
    fn tooltips_describe_connection_and_database_lifecycle() {
        let p = pgroove_core::ConnectionProfile {
            name: "local".into(),
            user: "alice".into(),
            host: "127.0.0.1".into(),
            port: 5432,
            database: "app".into(),
            ..Default::default()
        };
        assert!(super::connection_tooltip(&p, 0, 0, 0).contains("disconnected"));
        assert!(super::connection_tooltip(&p, 1, 1, 0).contains("connected · click to fold"));
        assert!(super::connection_tooltip(&p, 2, 2, 0).contains("2 databases"));
        assert!(super::connection_tooltip(&p, 1, 0, 1).contains("connection failed"));
        assert!(super::connection_tooltip(&p, 1, 0, 0).contains("connecting"));

        let ready = crate::sessions::SessionStatus::Ready {
            version: "16.0".into(),
        };
        let failed = crate::sessions::SessionStatus::Failed("refused".into());
        assert!(super::database_tooltip(None, false).contains("connect"));
        assert!(super::database_tooltip(Some(&failed), false).contains("reconnect"));
        assert!(
            super::database_tooltip(Some(&crate::sessions::SessionStatus::Connecting), false)
                .contains("Connecting")
        );
        assert!(super::database_tooltip(Some(&ready), true).contains("expand"));
        assert!(super::database_tooltip(Some(&ready), false).contains("stays connected"));
    }
}
