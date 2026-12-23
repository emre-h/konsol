//! Converts declarative sidebar panels into pre-wrapped terminal lines and
//! records which lines are clickable.

use konsol_core::{ActivityEvent, Button, Task, Tone, Widget, WidgetBody};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Paragraph, Widget as _};

use crate::model::{NavFile, NavModel, NavShell, PanelData, PanelModel, UiHits};
use crate::text::{ellipsize, fit, plain_line, str_width, to_line, wrap_plain, wrap_styled};
use crate::theme::Theme;

/// Result of laying out a panel's widgets at a fixed width.
pub struct BuiltPanel {
    pub lines: Vec<Line<'static>>,
    /// (line index, pseudo/action id) for clickable lines.
    pub action_positions: Vec<(u16, String)>,
    /// Unique clickable ids in visual order.
    pub action_order: Vec<String>,
    /// (line index, tab/target id) for rows that show a close/delete "×" button.
    pub close_positions: Vec<(u16, String)>,
    /// (line index, target id) for rows that show a hide "-" button to the left of "×".
    pub hide_positions: Vec<(u16, String)>,
    /// Everything in `action_order`.
    known: std::collections::HashSet<String>,
}

impl BuiltPanel {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            action_positions: Vec::new(),
            action_order: Vec::new(),
            close_positions: Vec::new(),
            hide_positions: Vec::new(),
            known: Default::default(),
        }
    }

    fn record(&mut self, line: u16, id: String) {
        if self.known.insert(id.clone()) {
            self.action_order.push(id.clone());
        }
        self.action_positions.push((line, id));
    }

    fn record_close(&mut self, line: u16, tab_id: String) {
        self.close_positions.push((line, tab_id));
    }

    fn record_hide(&mut self, line: u16, target_id: String) {
        self.hide_positions.push((line, target_id));
    }
}

/// Render one sidebar panel into `buf`, filling hit-test data.
pub fn render_panel(
    buf: &mut Buffer,
    rect: Rect,
    panel: &PanelModel<'_>,
    hits: &mut UiHits,
    theme: &Theme,
) {
    let side = panel.side.index();
    let border_color = if panel.focused {
        theme.border_focus
    } else {
        theme.border
    };
    let title_style = Style::new()
        .fg(if panel.focused {
            theme.accent
        } else {
            theme.muted
        })
        .add_modifier(Modifier::BOLD);

    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border_color))
        .style(Style::new().bg(theme.surface).fg(theme.text));
    if !panel.title.trim().is_empty() {
        block = block.title(Line::from(vec![
            Span::styled(" ", Style::default()),
            Span::styled(ellipsize(panel.title, 40), title_style),
            Span::styled(" ", Style::default()),
        ]));
    }

    let inner = block.inner(rect);
    let built = build_panel_with_nav(
        panel.nav.as_ref(),
        panel.widgets,
        inner.width.max(1) as usize,
        &panel.data,
        panel.selected,
        theme,
    );

    let view_h = inner.height as usize;
    let max_scroll = built
        .lines
        .len()
        .saturating_sub(view_h)
        .min(u16::MAX as usize) as u16;
    let applied = panel.scroll.min(max_scroll);

    hits.max_scroll[side] = max_scroll;
    hits.applied_scroll[side] = applied;
    hits.view_height[side] = inner.height;
    hits.action_order[side] = built.action_order.clone();
    hits.action_positions[side] = built.action_positions.clone();
    hits.action_rects[side].clear();
    for (line_idx, id) in &built.action_positions {
        if *line_idx >= applied && (*line_idx - applied) < inner.height {
            let y = inner.y + (*line_idx - applied);
            hits.action_rects[side].push((Rect::new(inner.x, y, inner.width, 1), id.clone()));
        }
    }
    if inner.width >= 6 {
        for (line_idx, hide_id) in &built.hide_positions {
            if *line_idx >= applied && (*line_idx - applied) < inner.height {
                let y = inner.y + (*line_idx - applied);
                hits.close_tab_rects.push((
                    Rect::new(inner.x + inner.width - 4, y, 2, 1),
                    hide_id.clone(),
                ));
            }
        }
    }
    if inner.width >= 4 {
        for (line_idx, tab_id) in &built.close_positions {
            if *line_idx >= applied && (*line_idx - applied) < inner.height {
                let y = inner.y + (*line_idx - applied);
                hits.close_tab_rects.push((
                    Rect::new(inner.x + inner.width - 2, y, 2, 1),
                    tab_id.clone(),
                ));
            }
        }
    }

    // Block first (paints border + background), then the content.
    Block::render(block, rect, buf);
    if inner.width > 0 && inner.height > 0 {
        buf.set_style(inner, Style::new().bg(theme.surface));
        let visible: Vec<Line<'static>> = built
            .lines
            .into_iter()
            .skip(applied as usize)
            .take(view_h)
            .collect();
        let paragraph = Paragraph::new(Text::from(visible))
            .style(Style::new().bg(theme.surface).fg(theme.text));
        Paragraph::render(paragraph, inner, buf);
        // Scrollbar hint in the right border when content overflows.
        if max_scroll > 0 && rect.height > 2 {
            let track = rect.height as usize - 2;
            let content_h = view_h + max_scroll as usize;
            let thumb = ((view_h.max(1) * track) / content_h.max(1)).clamp(1, track);
            let pos = ((applied as usize * (track - thumb)) / (max_scroll as usize).max(1))
                .min(track - thumb);
            let x = rect.right().saturating_sub(1);
            for i in 0..track {
                let ch = if i >= pos && i < pos + thumb {
                    "┃"
                } else {
                    "│"
                };
                let color = if i >= pos && i < pos + thumb {
                    theme.accent
                } else {
                    theme.border
                };
                if let Some(cell) = buf.cell_mut((x, rect.y + 1 + i as u16)) {
                    cell.set_symbol(ch);
                    cell.set_style(Style::new().fg(color).bg(theme.surface));
                }
            }
        }
    }
}

/// Build the full line list for a list of widgets at `width` columns.
pub fn build_panel(
    widgets: &[Widget],
    width: usize,
    data: &PanelData<'_>,
    selected: Option<&str>,
    theme: &Theme,
) -> BuiltPanel {
    build_panel_with_nav(None, widgets, width, data, selected, theme)
}

/// Build a panel with the optional fixed navigation (Shells + Orchestration)
/// rendered above the custom widgets.
pub fn build_panel_with_nav(
    nav: Option<&NavModel<'_>>,
    widgets: &[Widget],
    width: usize,
    data: &PanelData<'_>,
    selected: Option<&str>,
    theme: &Theme,
) -> BuiltPanel {
    let width = width.max(1);
    let mut out = BuiltPanel::new();
    if let Some(nav) = nav {
        render_nav(nav, width, selected, theme, &mut out);
        if !widgets.is_empty() {
            out.lines.push(Line::default());
            out.lines
                .push(plain_line("─".repeat(width), Style::new().fg(theme.border)));
            out.lines.push(Line::default());
        }
    }
    for (wi, widget) in widgets.iter().enumerate() {
        if wi > 0 {
            out.lines.push(Line::default());
        }
        if let Some(title) = &widget.title {
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                let title_text = ellipsize(trimmed, width.saturating_sub(2).max(1));
                out.lines.push(Line::from(vec![
                    Span::styled(
                        "▍ ",
                        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        title_text,
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                    ),
                ]));
            }
        }
        if let Some(subtitle) = &widget.subtitle {
            for line in wrap_plain(subtitle, width) {
                out.lines.push(plain_line(
                    line,
                    Style::new().fg(theme.muted).add_modifier(Modifier::ITALIC),
                ));
            }
        }
        render_body(&widget.body, width, data, selected, theme, &mut out);
    }
    out
}

fn file_row(
    out: &mut BuiltPanel,
    file: &NavFile<'_>,
    width: usize,
    selected: Option<&str>,
    theme: &Theme,
) {
    // Deep folders must not push the names out of a narrow panel.
    let indent = " ".repeat((6 + file.depth).min(width / 2));
    let lead = match file.folder {
        Some(true) => "▾ ",
        Some(false) => "▸ ",
        None => "  ",
    };
    let mark = if file.dirty { " ●" } else { "" };
    let room = width.saturating_sub(indent.len() + 2 + str_width(mark));
    let name = ellipsize(file.name, room.max(1));
    let style = if file.id.is_empty() {
        Style::new().fg(theme.dim)
    } else if selected == Some(file.id.as_str()) {
        Style::new()
            .bg(theme.selection_bg)
            .fg(theme.selection_fg)
            .add_modifier(Modifier::BOLD)
    } else if file.active {
        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
    } else if file.folder.is_some() {
        Style::new().fg(theme.info)
    } else {
        Style::new().fg(theme.text)
    };
    if !file.id.is_empty() {
        out.record(out.lines.len() as u16, file.id.clone());
    }
    let text = fit(&format!("{indent}{lead}{name}{mark}"), width);
    out.lines.push(Line::from(Span::styled(text, style)));
}

/// Left-panel navigation: user shells + orchestration task tree + "+ New".
/// Every row that represents an open tab carries a clickable "× " at the
/// right edge; rows are clickable as a whole via `action_positions`.
fn render_nav(
    nav: &NavModel<'_>,
    width: usize,
    selected: Option<&str>,
    theme: &Theme,
    out: &mut BuiltPanel,
) {
    let header = |out: &mut BuiltPanel, title: &str| {
        out.lines.push(Line::from(Span::styled(
            format!("▍ {title}"),
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        )));
    };
    let action_row = |out: &mut BuiltPanel, label: &str, id: &str, color: ratatui::style::Color| {
        let is_sel = selected == Some(id);
        let idx = out.lines.len() as u16;
        if is_sel {
            out.lines.push(Line::from(Span::styled(
                fit(&format!("  {label}"), width),
                Style::new()
                    .bg(theme.selection_bg)
                    .fg(theme.selection_fg)
                    .add_modifier(Modifier::BOLD),
            )));
        } else {
            out.lines.push(Line::from(Span::styled(
                format!("  {label}"),
                Style::new().fg(color).add_modifier(Modifier::BOLD),
            )));
        }
        out.record(idx, id.to_string());
    };
    let has_close = width >= 12;
    let close_w = 2usize;
    let content_w = if has_close { width - close_w } else { width };
    let close_style = |is_sel: bool, active: bool| -> Style {
        if is_sel {
            Style::new().bg(theme.selection_bg).fg(theme.muted)
        } else if active {
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.muted)
        }
    };

    // ---- Navigation header row (collapse toggle on the left) ----------
    let nav_idx = out.lines.len() as u16;
    let nav_sel = selected == Some("@nav:toggle");
    let nav_style = if nav_sel {
        Style::new()
            .bg(theme.selection_bg)
            .fg(theme.selection_fg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
    };
    let nav_label = fit("  ◀ Navigation", width);
    out.lines
        .push(Line::from(Span::styled(nav_label, nav_style)));
    out.record(nav_idx, "@nav:toggle".to_string());

    let render_shell = |out: &mut BuiltPanel, shell: &NavShell<'_>, indent: &str| {
        let pseudo = format!("@tab:{}", shell.tab_id);
        let is_sel = selected == Some(pseudo.as_str());
        let idx = out.lines.len() as u16;
        let marker = if shell.active { "▸" } else { "●" };
        let marker_color = if shell.active {
            theme.accent
        } else if shell.alive {
            theme.success
        } else {
            theme.dim
        };
        let title_style = if is_sel {
            Style::new()
                .bg(theme.selection_bg)
                .fg(theme.selection_fg)
                .add_modifier(Modifier::BOLD)
        } else if shell.active {
            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.text)
        };
        let prefix = format!("{indent}{marker} ");
        let gap = usize::from(has_close);
        let room = content_w.saturating_sub(str_width(&prefix) + gap).max(1);
        let title = ellipsize(shell.title, room);
        let used = str_width(&prefix) + str_width(&title);
        let mut spans: Vec<Span<'static>> = vec![
            Span::styled(
                prefix.clone(),
                if is_sel {
                    Style::new()
                        .bg(theme.selection_bg)
                        .fg(theme.selection_fg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(marker_color).add_modifier(Modifier::BOLD)
                },
            ),
            Span::styled(title, title_style),
        ];
        if is_sel {
            let pad = content_w.saturating_sub(used);
            if pad > 0 {
                spans.push(Span::styled(
                    " ".repeat(pad),
                    Style::new().bg(theme.selection_bg),
                ));
            }
        }
        if has_close {
            if !is_sel {
                let pad = content_w.saturating_sub(used);
                if pad > 0 {
                    spans.push(Span::raw(" ".repeat(pad)));
                }
            }
            spans.push(Span::styled("× ", close_style(is_sel, shell.active)));
            out.record_close(idx, shell.tab_id.to_string());
        }
        out.lines.push(Line::from(spans));
        out.record(idx, pseudo);
    };

    // ---- Shells of no project ----------------------------------------
    header(out, "General");
    for shell in &nav.shells {
        render_shell(out, shell, "  ");
    }
    action_row(out, "+ New shell", "@new-shell", theme.muted);

    // ---- Projects (recent 4) with Orchestrations indented 2 spaces under each ----
    out.lines.push(Line::default());
    header(out, "Projects");
    if nav.projects.is_empty() && nav.orchestrations.is_empty() && nav.tasks.is_empty() {
        out.lines
            .push(plain_line("  No projects yet.", Style::new().fg(theme.dim)));
    }
    let render_orch_item =
        |out: &mut BuiltPanel, orch: &crate::model::NavOrch<'_>, base_indent: &str| {
            let pseudo = format!("@orch:{}", orch.orch_id);
            let is_sel = selected == Some(pseudo.as_str());
            let idx = out.lines.len() as u16;
            let marker = if orch.active { "▸" } else { "●" };
            let count_suffix = if orch.total_agents > 0 {
                format!(" {}/{}", orch.running_count, orch.total_agents)
            } else {
                String::new()
            };
            let row_w = if has_close { content_w } else { width };
            let prefix = format!("{base_indent}{marker} ");
            let gap = usize::from(has_close);
            let room = row_w
                .saturating_sub(str_width(&prefix) + str_width(&count_suffix) + gap)
                .max(1);
            let title = ellipsize(orch.name, room);
            let used = str_width(&prefix) + str_width(&title) + str_width(&count_suffix);
            let sel_style = Style::new()
                .bg(theme.selection_bg)
                .fg(theme.selection_fg)
                .add_modifier(Modifier::BOLD);
            let mut spans = vec![
                Span::styled(
                    prefix,
                    if is_sel {
                        sel_style
                    } else if orch.active {
                        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(theme.purple).add_modifier(Modifier::BOLD)
                    },
                ),
                Span::styled(
                    title,
                    if is_sel {
                        sel_style
                    } else if orch.active {
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(theme.text).add_modifier(Modifier::BOLD)
                    },
                ),
            ];
            if !count_suffix.is_empty() {
                spans.push(Span::styled(
                    count_suffix,
                    if is_sel {
                        sel_style
                    } else if orch.running_count > 0 {
                        Style::new().fg(theme.success)
                    } else {
                        Style::new().fg(theme.dim)
                    },
                ));
            }
            if is_sel || has_close {
                let pad = row_w.saturating_sub(used);
                if pad > 0 {
                    spans.push(Span::styled(
                        " ".repeat(pad),
                        if is_sel {
                            Style::new().bg(theme.selection_bg)
                        } else {
                            Style::default()
                        },
                    ));
                }
            }
            if has_close {
                spans.push(Span::styled("× ", close_style(is_sel, orch.active)));
                out.record_close(idx, format!("@orch:{}", orch.orch_id));
            }
            out.lines.push(Line::from(spans));
            out.record(idx, pseudo);

            let member_indent = format!("{base_indent}  ");
            for member in &orch.agents {
                let mpseudo = match member.tab_id {
                    Some(tid) => format!("@tab:{tid}"),
                    None => format!("@orch-agent:{}:{}", orch.orch_id, member.agent_id),
                };
                let m_sel = selected == Some(mpseudo.as_str());
                let midx = out.lines.len() as u16;
                let has_tab = member.tab_id.is_some();
                let row_close = has_close && has_tab;
                let row_w = if row_close { content_w } else { width };
                let (glyph, tone_color) = match member.status {
                    Some(st) => (st.glyph(), theme.tone(st.tone())),
                    None => ("○", theme.dim),
                };
                let prefix = format!("{member_indent}{glyph} ");
                let label = format!("{} · {}", member.agent, member.role_title);
                let gap = usize::from(row_close);
                let mroom = row_w.saturating_sub(str_width(&prefix) + gap).max(1);
                let shown = ellipsize(&label, mroom);
                let mused = str_width(&prefix) + str_width(&shown);
                let mut mspans = vec![
                    Span::styled(
                        prefix,
                        if m_sel {
                            sel_style
                        } else {
                            Style::new().fg(tone_color).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(
                        shown,
                        if m_sel {
                            sel_style
                        } else if member.active {
                            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(theme.muted)
                        },
                    ),
                ];
                if m_sel {
                    let pad = row_w.saturating_sub(mused);
                    if pad > 0 {
                        mspans.push(Span::styled(
                            " ".repeat(pad),
                            Style::new().bg(theme.selection_bg),
                        ));
                    }
                }
                if row_close {
                    if !m_sel {
                        let pad = row_w.saturating_sub(mused);
                        if pad > 0 {
                            mspans.push(Span::raw(" ".repeat(pad)));
                        }
                    }
                    mspans.push(Span::styled("× ", close_style(m_sel, member.active)));
                    if let Some(tid) = member.tab_id {
                        out.record_close(midx, tid.to_string());
                    }
                }
                out.lines.push(Line::from(mspans));
                out.record(midx, mpseudo);
            }
        };

    for proj in &nav.projects {
        let pseudo = format!("@project:{}", proj.project_id);
        let is_sel = selected == Some(pseudo.as_str());
        let idx = out.lines.len() as u16;
        let marker = if proj.active { "▸" } else { "▪" };
        let prefix = format!("  {marker} ");
        let show_hide = width >= 14;
        let show_del = has_close;
        let controls_w = if show_hide {
            4
        } else if show_del {
            2
        } else {
            0
        };
        let row_w = width.saturating_sub(controls_w);
        let gap = usize::from(controls_w > 0);
        let room = row_w.saturating_sub(str_width(&prefix) + gap).max(1);
        let title = ellipsize(proj.name, room);
        let used = str_width(&prefix) + str_width(&title);
        let sel_style = Style::new()
            .bg(theme.selection_bg)
            .fg(theme.selection_fg)
            .add_modifier(Modifier::BOLD);
        let mut spans = vec![
            Span::styled(
                prefix,
                if is_sel {
                    sel_style
                } else if proj.active {
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(theme.muted)
                },
            ),
            Span::styled(
                title,
                if is_sel {
                    sel_style
                } else if proj.active {
                    Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(theme.text).add_modifier(Modifier::BOLD)
                },
            ),
        ];
        if is_sel || controls_w > 0 {
            let pad = row_w.saturating_sub(used);
            if pad > 0 {
                spans.push(Span::styled(
                    " ".repeat(pad),
                    if is_sel {
                        Style::new().bg(theme.selection_bg)
                    } else {
                        Style::default()
                    },
                ));
            }
        }
        if show_hide {
            spans.push(Span::styled("- ", close_style(is_sel, proj.active)));
            out.record_hide(idx, format!("@hide-project:{}", proj.project_id));
        }
        if show_del {
            spans.push(Span::styled("× ", close_style(is_sel, proj.active)));
            out.record_close(idx, format!("@project:{}", proj.project_id));
        }
        out.lines.push(Line::from(spans));
        out.record(idx, pseudo);

        // Orchestrations belonging to this project are indented by 2 spaces under it.
        for orch in &proj.orchestrations {
            render_orch_item(out, orch, "    ");
        }
        if !proj.shells.is_empty() {
            let style = Style::new().fg(theme.muted).add_modifier(Modifier::BOLD);
            out.lines.push(plain_line("    Shells", style));
            for shell in &proj.shells {
                render_shell(out, shell, "      ");
            }
            let id = format!("@project-shell:{}", proj.project_id);
            action_row(out, "    + New shell", &id, theme.muted);
        }
        if let Some(files) = &proj.files {
            let arrow = if files.open { "▾" } else { "▸" };
            let id = format!("@files:{}", proj.project_id);
            action_row(out, &format!("  {arrow} Files"), &id, theme.muted);
            if files.open {
                let mark = if files.hidden { "●" } else { "○" };
                let label = format!("    {mark} Hidden files");
                action_row(out, &label, "@hidden-files", theme.dim);
            }
            for file in &files.rows {
                file_row(out, file, width, selected, theme);
            }
        }
    }
    for orch in &nav.orchestrations {
        render_orch_item(out, orch, "  ");
    }
    for task in &nav.tasks {
        let pseudo = match task.tab_id {
            Some(tab_id) => format!("@tab:{tab_id}"),
            None => format!("@task:{}", task.task_id),
        };
        let is_sel = selected == Some(pseudo.as_str());
        let row_close = has_close;
        let row_content_w = if row_close { content_w } else { width };
        let idx = out.lines.len() as u16;
        let indent = "  ".repeat(task.depth + 1);
        let mut suffix = String::new();
        if task.pending_perms > 0 {
            suffix.push_str(&format!(" !{}", task.pending_perms));
        }
        if task.queued > 0 {
            suffix.push_str(&format!(" ⇥{}", task.queued));
        }
        if task.is_acp && suffix.is_empty() && row_content_w >= 20 {
            suffix.push_str(" acp");
        }
        let tone = theme.tone(task.status.tone());
        let selected_style = Style::new()
            .bg(theme.selection_bg)
            .fg(theme.selection_fg)
            .add_modifier(Modifier::BOLD);
        let glyph_part = format!("{indent}{} ", task.status.glyph());
        let gap = usize::from(row_close);
        let room = row_content_w
            .saturating_sub(str_width(&glyph_part) + str_width(&suffix) + gap)
            .max(1);
        let title = ellipsize(task.title, room);
        let used = str_width(&glyph_part) + str_width(&title) + str_width(&suffix);
        let title_style = if is_sel {
            selected_style
        } else if task.active {
            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
        } else if task.status == konsol_core::TaskStatus::Cancelled {
            Style::new().fg(theme.muted)
        } else {
            Style::new().fg(theme.text)
        };
        let glyph_style = if is_sel {
            selected_style
        } else {
            Style::new().fg(tone).add_modifier(Modifier::BOLD)
        };
        let mut spans: Vec<Span<'static>> = vec![
            Span::styled(glyph_part, glyph_style),
            Span::styled(title, title_style),
        ];
        if task.queued > 0 {
            spans.push(Span::styled(
                suffix,
                if is_sel {
                    selected_style
                } else {
                    Style::new().fg(theme.warning)
                },
            ));
        }
        if is_sel || row_close {
            let pad = row_content_w.saturating_sub(used);
            if pad > 0 {
                spans.push(Span::styled(
                    " ".repeat(pad),
                    if is_sel {
                        Style::new().bg(theme.selection_bg)
                    } else {
                        Style::default()
                    },
                ));
            }
        }
        if row_close {
            spans.push(Span::styled("× ", close_style(is_sel, task.active)));
            let close_target = match task.tab_id {
                Some(tid) => tid.to_string(),
                None => format!("@task:{}", task.task_id),
            };
            out.record_close(idx, close_target);
        }
        out.lines.push(Line::from(spans));
        out.record(idx, pseudo);
    }
    action_row(out, "+ New", "@new-project", theme.accent);
    let list_label = if nav.total_projects > 4 {
        format!("≡ List ({})", nav.total_projects)
    } else {
        "≡ List".to_string()
    };
    action_row(out, &list_label, "@list-projects", theme.muted);

    // ---- Remote (independent of Projects and Shells) ----
    out.lines.push(Line::default());
    header(out, "Remote");
    for kind in [konsol_core::RemoteKind::Ssh, konsol_core::RemoteKind::Sftp] {
        out.lines.push(plain_line(
            format!("  {}", kind.label()),
            Style::new().fg(theme.muted).add_modifier(Modifier::BOLD),
        ));
        for remote in nav.remotes.iter().filter(|r| r.kind == kind) {
            let pseudo = format!("@remote:{}", remote.remote_id);
            let is_sel = selected == Some(pseudo.as_str());
            let idx = out.lines.len() as u16;
            let marker = if is_sel { "▸" } else { "●" };
            let prefix = format!("    {marker} ");
            let gap = usize::from(has_close);
            let room = content_w.saturating_sub(str_width(&prefix) + gap).max(1);
            let title = ellipsize(remote.name, room);
            let used = str_width(&prefix) + str_width(&title);
            let sel_style = Style::new()
                .bg(theme.selection_bg)
                .fg(theme.selection_fg)
                .add_modifier(Modifier::BOLD);
            let mut spans = vec![
                Span::styled(
                    prefix,
                    if is_sel {
                        sel_style
                    } else {
                        Style::new().fg(theme.info).add_modifier(Modifier::BOLD)
                    },
                ),
                Span::styled(
                    title,
                    if is_sel {
                        sel_style
                    } else {
                        Style::new().fg(theme.text)
                    },
                ),
            ];
            if is_sel || has_close {
                let pad = content_w.saturating_sub(used);
                if pad > 0 {
                    spans.push(Span::styled(
                        " ".repeat(pad),
                        if is_sel {
                            Style::new().bg(theme.selection_bg)
                        } else {
                            Style::default()
                        },
                    ));
                }
            }
            if has_close {
                spans.push(Span::styled("× ", close_style(is_sel, false)));
                out.record_close(idx, format!("@remote:{}", remote.remote_id));
            }
            out.lines.push(Line::from(spans));
            out.record(idx, pseudo);
        }
        let (label, id) = match kind {
            konsol_core::RemoteKind::Ssh => ("+ New SSH", "@new-remote-ssh"),
            konsol_core::RemoteKind::Sftp => ("+ New SFTP", "@new-remote-sftp"),
        };
        action_row(out, label, id, theme.accent);
    }
}

fn render_body(
    body: &WidgetBody,
    width: usize,
    data: &PanelData<'_>,
    selected: Option<&str>,
    theme: &Theme,
    out: &mut BuiltPanel,
) {
    match body {
        WidgetBody::Text { text } => {
            for line in markdown_lines(text, width, theme) {
                out.lines.push(line);
            }
        }
        WidgetBody::List { items } => {
            if items.is_empty() {
                out.lines
                    .push(plain_line("(empty)", Style::new().fg(theme.dim)));
                return;
            }
            for item in items {
                let tone = item.tone.unwrap_or(Tone::Neutral);
                let label_color = match item.tone {
                    Some(Tone::Neutral) | None => theme.text,
                    Some(t) => theme.tone(t),
                };
                let mut spans: Vec<(String, Style)> =
                    vec![(item.label.clone(), Style::new().fg(label_color))];
                if let Some(badge) = &item.badge {
                    spans.push((
                        format!(" [{badge}]"),
                        Style::new()
                            .fg(theme.tone(tone))
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                out.lines.extend(wrapped_with_indent(
                    spans,
                    width,
                    vec![(
                        "• ".to_string(),
                        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                    )],
                    vec![("  ".to_string(), Style::default())],
                ));
                if let Some(detail) = &item.detail {
                    out.lines.extend(wrapped_with_indent(
                        vec![(detail.clone(), Style::new().fg(theme.muted))],
                        width,
                        vec![("  ".to_string(), Style::default())],
                        vec![("  ".to_string(), Style::default())],
                    ));
                }
            }
        }
        WidgetBody::Table { columns, rows } => render_table(columns, rows, width, theme, out),
        WidgetBody::KeyValue { pairs } => {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|p| (p.key.clone(), p.value.clone()))
                .collect();
            push_pairs(&pairs, width, theme, out);
        }
        WidgetBody::Progress {
            value,
            label,
            detail,
            tone,
        } => {
            let pct = value.round() as i32;
            let label = label.as_deref().unwrap_or("Progress");
            let right = format!("{pct}%");
            let left = ellipsize(label, width.saturating_sub(str_width(&right) + 1).max(1));
            let gap = width
                .saturating_sub(str_width(&left) + str_width(&right))
                .max(1);
            let tone_color = theme.tone(tone.unwrap_or(Tone::Accent));
            out.lines.push(Line::from(vec![
                Span::styled(
                    left,
                    Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}{}", " ".repeat(gap), right),
                    Style::new().fg(tone_color).add_modifier(Modifier::BOLD),
                ),
            ]));
            let filled = ((value / 100.0) * width as f32)
                .round()
                .clamp(0.0, width as f32) as usize;
            let filled = filled.min(width);
            let mut spans: Vec<Span<'static>> = Vec::new();
            if filled > 0 {
                spans.push(Span::styled(
                    "█".repeat(filled),
                    Style::new().fg(tone_color),
                ));
            }
            if filled < width {
                spans.push(Span::styled(
                    "░".repeat(width - filled),
                    Style::new().fg(theme.dim),
                ));
            }
            out.lines.push(Line::from(spans));
            if let Some(detail) = detail {
                for line in wrap_plain(detail, width) {
                    out.lines
                        .push(plain_line(line, Style::new().fg(theme.muted)));
                }
            }
        }
        WidgetBody::Actions { buttons } => render_buttons(buttons, width, selected, theme, out),
        WidgetBody::Tasks => render_tasks(data.tasks, width, selected, theme, out),
        WidgetBody::Activity { limit } => {
            render_activity(data.activity, limit.unwrap_or(8), width, theme, out)
        }
        WidgetBody::WorkspaceInfo => {
            let agents = if data.agents.is_empty() {
                "—".to_string()
            } else {
                data.agents
                    .iter()
                    .map(|a| a.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let pairs = vec![
                ("Workspace".to_string(), data.workspace.to_string()),
                ("Tab".to_string(), data.tab_title.to_string()),
                ("Terminal".to_string(), data.terminal_program.to_string()),
                ("Agents".to_string(), agents),
                (
                    "MCP".to_string(),
                    data.mcp_url.unwrap_or("disabled").to_string(),
                ),
            ];
            push_pairs(&pairs, width, theme, out);
        }
        WidgetBody::Divider => {
            out.lines
                .push(plain_line("─".repeat(width), Style::new().fg(theme.border)));
        }
    }
}

fn push_pairs(pairs: &[(String, String)], width: usize, theme: &Theme, out: &mut BuiltPanel) {
    for (key, value) in pairs {
        let spans = vec![
            (
                format!("{key}: "),
                Style::new().fg(theme.muted).add_modifier(Modifier::BOLD),
            ),
            (value.clone(), Style::new().fg(theme.text)),
        ];
        out.lines.extend(wrapped_with_indent(
            spans,
            width,
            Vec::new(),
            vec![("  ".to_string(), Style::default())],
        ));
    }
}

/// Wrap spans, prefixing each line with `first`/`rest` prefixes (hanging indent).
fn wrapped_with_indent(
    spans: Vec<(String, Style)>,
    width: usize,
    first: Vec<(String, Style)>,
    rest: Vec<(String, Style)>,
) -> Vec<Line<'static>> {
    let fw: usize = first.iter().map(|(s, _)| str_width(s)).sum();
    let rw: usize = rest.iter().map(|(s, _)| str_width(s)).sum();
    let indent = fw.max(rw);
    let sub = width.saturating_sub(indent).max(1);
    let wrapped = wrap_styled(&spans, sub);
    wrapped
        .into_iter()
        .enumerate()
        .map(|(i, mut words)| {
            let mut line = if i == 0 { first.clone() } else { rest.clone() };
            line.append(&mut words);
            to_line(line)
        })
        .collect()
}

fn inline_spans(text: &str, base: Style, theme: &Theme) -> Vec<(String, Style)> {
    let bold = base.add_modifier(Modifier::BOLD).fg(theme.bright);
    let code = Style::new().fg(theme.info);
    let mut out: Vec<(String, Style)> = Vec::new();
    let mut buf = String::new();
    let mut rest = text;
    let flush = |buf: &mut String, out: &mut Vec<(String, Style)>| {
        if !buf.is_empty() {
            out.push((std::mem::take(buf), base));
        }
    };
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("**")
            && let Some(end) = after.find("**")
        {
            flush(&mut buf, &mut out);
            if end > 0 {
                out.push((after[..end].to_string(), bold));
            }
            rest = &after[end + 2..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('`')
            && let Some(end) = after.find('`')
        {
            flush(&mut buf, &mut out);
            if end > 0 {
                out.push((after[..end].to_string(), code));
            }
            rest = &after[end + 1..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        buf.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    flush(&mut buf, &mut out);
    if out.is_empty() {
        out.push((String::new(), base));
    }
    out
}

/// Markdown-lite renderer: headings, bullets and inline bold/code.
pub fn markdown_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.replace('\t', "    ").split('\n') {
        let line = raw.trim_end();
        if line.trim().is_empty() {
            out.push(Line::default());
            continue;
        }
        let base = Style::new().fg(theme.text);
        let (bullet, content, style) = if let Some(c) = line.strip_prefix("### ") {
            (
                false,
                c,
                Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
            )
        } else if let Some(c) = line.strip_prefix("## ") {
            (
                false,
                c,
                Style::new().fg(theme.purple).add_modifier(Modifier::BOLD),
            )
        } else if let Some(c) = line.strip_prefix("# ") {
            (
                false,
                c,
                Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
            )
        } else if let Some(c) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            (true, c, base)
        } else {
            (false, line, base)
        };
        let spans = inline_spans(content, style, theme);
        if bullet {
            out.extend(wrapped_with_indent(
                spans,
                width,
                vec![(
                    "• ".to_string(),
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                )],
                vec![("  ".to_string(), Style::default())],
            ));
        } else {
            for words in wrap_styled(&spans, width) {
                out.push(to_line(words));
            }
        }
    }
    out
}

fn render_buttons(
    buttons: &[Button],
    width: usize,
    selected: Option<&str>,
    theme: &Theme,
    out: &mut BuiltPanel,
) {
    for button in buttons {
        let id = button.id.clone();
        let is_sel = id.is_some() && selected == id.as_deref();
        let base_color = match button.tone {
            Some(t) => theme.tone(t),
            None => theme.accent,
        };
        let marker = if is_sel { "▸ " } else { "  " };
        let label = format!("{marker}{}", button.label);
        let label_style = if is_sel {
            Style::new()
                .bg(theme.selection_bg)
                .fg(theme.selection_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(base_color).add_modifier(Modifier::BOLD)
        };
        let idx = out.lines.len() as u16;
        let text = if is_sel {
            fit(&label, width)
        } else {
            ellipsize(&label, width)
        };
        out.lines.push(Line::from(Span::styled(text, label_style)));
        if let Some(id) = &id {
            out.record(idx, id.clone());
        }
        if let Some(desc) = &button.description {
            let desc_style = if is_sel {
                Style::new().bg(theme.selection_bg).fg(theme.muted)
            } else {
                Style::new().fg(theme.muted)
            };
            for wrapped in wrap_plain(desc, width.saturating_sub(3).max(1)) {
                let text = format!("   {wrapped}");
                let idx = out.lines.len() as u16;
                let text = if is_sel { fit(&text, width) } else { text };
                out.lines.push(Line::from(Span::styled(text, desc_style)));
                if let Some(id) = &id {
                    out.record(idx, id.clone());
                }
            }
        }
    }
    if buttons.is_empty() {
        out.lines
            .push(plain_line("(no buttons)", Style::new().fg(theme.dim)));
    }
}

fn render_tasks(
    tasks: &[Task],
    width: usize,
    selected: Option<&str>,
    theme: &Theme,
    out: &mut BuiltPanel,
) {
    if tasks.is_empty() {
        for line in wrap_plain(
            "No tasks yet. Agents can start one over MCP with task_create, or add a run button to this panel.",
            width,
        ) {
            out.lines.push(plain_line(line, Style::new().fg(theme.dim)));
        }
        return;
    }
    let max_show = 30usize;
    let shown = if tasks.len() > max_show {
        &tasks[tasks.len() - max_show..]
    } else {
        tasks
    };
    for (i, task) in shown.iter().enumerate() {
        if i > 0 {
            out.lines.push(Line::default());
        }
        let pseudo = task.tab_id.as_ref().map(|id| format!("@tab:{id}"));
        let is_sel = pseudo.is_some() && selected == pseudo.as_deref();
        let tone_color = theme.tone(task.status.tone());
        let title_style = if is_sel {
            Style::new()
                .bg(theme.selection_bg)
                .fg(theme.selection_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
        };
        let idx = out.lines.len() as u16;
        if is_sel {
            let text = fit(&format!("{} {}", task.status.glyph(), task.title), width);
            out.lines.push(Line::from(Span::styled(text, title_style)));
        } else {
            let title = ellipsize(&task.title, width.saturating_sub(2).max(1));
            out.lines.push(Line::from(vec![
                Span::styled(
                    format!("{} ", task.status.glyph()),
                    Style::new().fg(tone_color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(title, title_style),
            ]));
        }
        if let Some(pseudo) = &pseudo {
            out.record(idx, pseudo.clone());
        }

        let mut parts: Vec<String> = Vec::new();
        if let Some(agent) = &task.agent {
            parts.push(agent.clone());
        }
        if let Some(command) = &task.command {
            parts.push(ellipsize(command, 24));
        }
        parts.push(task.status.label().to_string());
        if let Some(wt) = &task.worktree {
            parts.push(ellipsize(&wt.branch, 28));
        }
        if let Some(note) = &task.note {
            parts.push(ellipsize(note, 40));
        }
        let meta = format!(
            "  {}",
            ellipsize(&parts.join(" · "), width.saturating_sub(2).max(1))
        );
        let meta_style = if is_sel {
            Style::new().bg(theme.selection_bg).fg(theme.muted)
        } else {
            Style::new().fg(theme.muted)
        };
        let idx = out.lines.len() as u16;
        let meta = if is_sel { fit(&meta, width) } else { meta };
        out.lines.push(Line::from(Span::styled(meta, meta_style)));
        if let Some(pseudo) = &pseudo {
            out.record(idx, pseudo.clone());
        }
    }
}

fn render_activity(
    events: &[ActivityEvent],
    limit: usize,
    width: usize,
    theme: &Theme,
    out: &mut BuiltPanel,
) {
    if events.is_empty() {
        out.lines
            .push(plain_line("No activity yet.", Style::new().fg(theme.dim)));
        return;
    }
    for event in events.iter().rev().take(limit) {
        let msg_color = match event.tone {
            Tone::Neutral => theme.text,
            t => theme.tone(t),
        };
        let prefix = format!("{} ", event.at);
        let msg = ellipsize(
            &event.message,
            width.saturating_sub(str_width(&prefix)).max(1),
        );
        out.lines.push(Line::from(vec![
            Span::styled(prefix, Style::new().fg(theme.dim)),
            Span::styled(msg, Style::new().fg(msg_color)),
        ]));
    }
}

fn render_table(
    columns: &[String],
    rows: &[Vec<String>],
    width: usize,
    theme: &Theme,
    out: &mut BuiltPanel,
) {
    let n = columns.len();
    let sep = " │ ";
    let sep_w = 3usize;
    let seps = sep_w * n.saturating_sub(1);
    let available = width.saturating_sub(seps);
    let min_col = 4usize;

    if n > 1 && available < min_col * n {
        // Too narrow for a table: render each row as key/value pairs.
        if rows.is_empty() {
            out.lines
                .push(plain_line("(no rows)", Style::new().fg(theme.dim)));
            return;
        }
        for (ri, row) in rows.iter().enumerate() {
            if ri > 0 {
                out.lines.push(Line::default());
            }
            for (i, cell) in row.iter().enumerate() {
                let spans = vec![
                    (
                        format!("{}: ", columns.get(i).map(String::as_str).unwrap_or("?")),
                        Style::new().fg(theme.muted).add_modifier(Modifier::BOLD),
                    ),
                    (cell.clone(), Style::new().fg(theme.text)),
                ];
                out.lines.extend(wrapped_with_indent(
                    spans,
                    width,
                    Vec::new(),
                    vec![("  ".to_string(), Style::default())],
                ));
            }
        }
        return;
    }

    let mut widths: Vec<usize> = (0..n)
        .map(|i| {
            let mut w = str_width(columns.get(i).map(String::as_str).unwrap_or(""));
            for row in rows {
                if let Some(cell) = row.get(i) {
                    w = w.max(str_width(cell));
                }
            }
            w.clamp(3, 40)
        })
        .collect();
    let mut total: usize = widths.iter().sum();
    while total > available {
        match widths
            .iter()
            .enumerate()
            .filter(|(_, w)| **w > min_col)
            .max_by_key(|(_, w)| **w)
            .map(|(i, _)| i)
        {
            Some(i) => {
                widths[i] -= 1;
                total -= 1;
            }
            None => break,
        }
    }

    let header = columns
        .iter()
        .enumerate()
        .map(|(i, c)| fit(c, widths[i]))
        .collect::<Vec<_>>()
        .join(sep);
    out.lines.push(plain_line(
        ellipsize(&header, width),
        Style::new().fg(theme.muted).add_modifier(Modifier::BOLD),
    ));
    out.lines
        .push(plain_line("─".repeat(width), Style::new().fg(theme.border)));
    for row in rows {
        let line = row
            .iter()
            .enumerate()
            .map(|(i, c)| fit(c, widths.get(i).copied().unwrap_or(4)))
            .collect::<Vec<_>>()
            .join(sep);
        out.lines.push(plain_line(
            ellipsize(&line, width),
            Style::new().fg(theme.text),
        ));
    }
    if rows.is_empty() {
        out.lines
            .push(plain_line("(no rows)", Style::new().fg(theme.dim)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PanelData;
    use konsol_core::{ActionSpec, Widget};
    use ratatui::style::Color;

    fn sample_data() -> PanelData<'static> {
        PanelData {
            tasks: &[],
            activity: &[],
            workspace: "/tmp/project",
            tab_title: "shell",
            terminal_program: "zsh",
            mcp_url: Some("http://127.0.0.1:7777/mcp"),
            agents: &[],
        }
    }

    fn action_widget() -> Widget {
        Widget::actions(
            "Run",
            vec![Button {
                id: Some("act-1".into()),
                label: "Run tests".into(),
                description: Some("cargo test".into()),
                tone: None,
                action: ActionSpec::TerminalInput {
                    text: "cargo test".into(),
                    submit: true,
                },
            }],
        )
    }

    #[test]
    fn wraps_markdown_and_bullets() {
        let theme = Theme::dark();
        let lines = markdown_lines(
            "# Title\n\n- first item that is fairly long for a narrow panel\n**bold** `code`",
            20,
            &theme,
        );
        assert!(lines.iter().any(|l| l.width() > 0));
        let joined: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Title"));
        assert!(joined.contains("• first item"));
        assert!(joined.contains("bold"));
    }

    #[test]
    fn records_clickable_lines_for_buttons() {
        let theme = Theme::dark();
        let widgets = vec![action_widget()];
        let built = build_panel(&widgets, 24, &sample_data(), Some("act-1"), &theme);
        assert_eq!(built.action_order, vec!["act-1".to_string()]);
        assert_eq!(built.action_positions.len(), 2); // label + description
        let selected_line = &built.lines[built.action_positions[0].0 as usize];
        let text: String = selected_line
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(text.starts_with("▸ Run tests"));
        assert!(selected_line.spans[0].style.bg.is_some());
    }

    #[test]
    fn table_falls_back_when_narrow() {
        let theme = Theme::dark();
        let widgets = vec![Widget {
            id: Some("w-1".into()),
            title: None,
            subtitle: None,
            body: WidgetBody::Table {
                columns: vec!["Name".into(), "Status".into()],
                rows: vec![vec!["build".into(), "ok".into()]],
            },
        }];
        let built = build_panel(&widgets, 10, &sample_data(), None, &theme);
        let text: String = built
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Name:"));
        assert!(text.contains("build"));
        assert!(text.contains("Status:"));
        assert!(!text.contains("│"));
        let wide = build_panel(&widgets, 40, &sample_data(), None, &theme);
        let text: String = wide
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Name"));
        assert!(text.contains("│"));
    }

    #[test]
    fn progress_bar_renders_with_theme_colors() {
        let theme = Theme::dark();
        let widgets = vec![Widget {
            id: Some("p".into()),
            title: None,
            subtitle: None,
            body: WidgetBody::Progress {
                value: 50.0,
                label: Some("Build".into()),
                detail: None,
                tone: Some(Tone::Success),
            },
        }];
        let built = build_panel(&widgets, 20, &sample_data(), None, &theme);
        assert_eq!(built.lines.len(), 2);
        let bar_text: String = built.lines[1]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(bar_text.chars().count(), 20);
        assert_eq!(built.lines[1].spans[0].style.fg, Some(theme.success));
        let _ = Color::Reset;
    }

    #[test]
    fn nav_renders_shells_orchestration_tree_and_close_buttons() {
        use crate::model::{NavModel, NavTask};
        use konsol_core::TaskStatus;

        let nav = NavModel {
            shells: vec![
                NavShell {
                    tab_id: "tab-1",
                    title: "shell",
                    alive: true,
                    active: true,
                },
                NavShell {
                    tab_id: "tab-2",
                    title: "dev",
                    alive: true,
                    active: false,
                },
            ],
            projects: Vec::new(),
            total_projects: 0,
            orchestrations: Vec::new(),
            remotes: Vec::new(),
            tasks: vec![
                NavTask {
                    task_id: "task-1",
                    title: "Lead thread",
                    status: TaskStatus::Working,
                    depth: 0,
                    tab_id: Some("tab-3"),
                    active: false,
                    queued: 2,
                    is_acp: false,
                    pending_perms: 0,
                },
                NavTask {
                    task_id: "task-2",
                    title: "Child done",
                    status: TaskStatus::Done,
                    depth: 1,
                    tab_id: None,
                    active: false,
                    queued: 0,
                    is_acp: true,
                    pending_perms: 0,
                },
            ],
        };
        let theme = Theme::dark();
        let widgets = vec![action_widget()];
        let built = build_panel_with_nav(
            Some(&nav),
            &widgets,
            26,
            &sample_data(),
            Some("@new-project"),
            &theme,
        );
        let line_text = |idx: usize| -> String {
            built.lines[idx]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<Vec<_>>()
                .join("")
        };
        let all: Vec<String> = (0..built.lines.len()).map(line_text).collect();
        let joined = all.join("\n");
        for needle in [
            "◀ Navigation",
            "▍ General",
            "▸ shell",
            "+ New shell",
            "▍ Projects",
            "Lead thread",
            "Child done",
            "+ New",
            "≡ List",
        ] {
            assert!(
                joined.contains(needle),
                "nav contains {needle:?}:\n{joined}"
            );
        }
        // Every shell and orchestration/legacy task row carries a close/delete "×".
        let close_ids: Vec<&str> = built
            .close_positions
            .iter()
            .map(|(_, id)| id.as_str())
            .collect();
        assert_eq!(close_ids, vec!["tab-1", "tab-2", "tab-3", "@task:task-2"]);
        // Custom widget buttons appear after the fixed navigation entries.
        assert_eq!(
            built.action_order,
            vec![
                "@nav:toggle",
                "@tab:tab-1",
                "@tab:tab-2",
                "@new-shell",
                "@tab:tab-3",
                "@task:task-2",
                "@new-project",
                "@list-projects",
                "@new-remote-ssh",
                "@new-remote-sftp",
                "act-1",
            ]
        );
        // Delegated child is indented deeper than its parent.
        let lead_line = all.iter().find(|l| l.contains("Lead thread")).unwrap();
        let child_line = all.iter().find(|l| l.contains("Child done")).unwrap();
        let lead_indent = lead_line.chars().take_while(|c| *c == ' ').count();
        let child_indent = child_line.chars().take_while(|c| *c == ' ').count();
        assert!(
            child_indent > lead_indent,
            "child indented deeper ({child_indent} > {lead_indent})"
        );
        assert!(
            lead_line.contains("⇥2"),
            "queued count shown: {lead_line:?}"
        );
        assert!(
            child_line.contains('×'),
            "legacy/closed task also has a delete × button"
        );
        // Selected "+ New" row is highlighted across its width.
        let selected_row = all
            .iter()
            .find(|l| l.trim_start().starts_with("+ New") && !l.contains("shell"))
            .unwrap();
        assert!(selected_row.starts_with("  + New"));
    }

    #[test]
    fn system_widgets_render_data() {
        let task = Task {
            id: "task-1".into(),
            title: "Fix login".into(),
            prompt: None,
            agent: Some("claude".into()),
            command: None,
            status: konsol_core::TaskStatus::Working,
            tab_id: Some("tab-2".into()),
            terminal_id: Some("term-2".into()),
            cwd: "/tmp".into(),
            repo: None,
            worktree: None,
            note: None,
            exit_code: None,
            parent_id: None,
            queue: Vec::new(),
            parent_notified: false,
            parent_needs_input_notified: false,
            wake_notices: Vec::new(),
            role: None,
            scope: None,
            depends_on: Vec::new(),
            verify_cmd: None,
            max_verify_retries: 0,
            permission_policy: konsol_core::PermissionPolicy::AutoInWorktree,
            runtime: konsol_core::RuntimeKind::Pty,
            acp_session_id: None,
            completion: None,
            verification: None,
            verifying: false,
            verify_epoch: 0,
            pending_spec: None,
            model: None,
            effort: konsol_core::EffortLevel::Default,
            orchestration_id: None,
            created_at: "10:00:00".into(),
            updated_at: "10:00:00".into(),
        };
        let data = PanelData {
            tasks: std::slice::from_ref(&task),
            ..sample_data()
        };
        let theme = Theme::dark();
        let widgets = vec![Widget::system(WidgetBody::Tasks, Some("Tasks"))];
        let built = build_panel(&widgets, 30, &data, Some("@tab:tab-2"), &theme);
        assert!(built.action_order.contains(&"@tab:tab-2".to_string()));
        let text: String = built
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Fix login"));
        assert!(text.contains("working"));
    }
    #[test]
    fn nav_renders_remote_ssh_and_sftp_sections_with_saved_connections() {
        use crate::model::{NavModel, NavRemote};
        use konsol_core::RemoteKind;

        let nav = NavModel {
            remotes: vec![
                NavRemote {
                    remote_id: "remote-1",
                    name: "prod-web",
                    kind: RemoteKind::Ssh,
                },
                NavRemote {
                    remote_id: "remote-2",
                    name: "files",
                    kind: RemoteKind::Sftp,
                },
            ],
            ..Default::default()
        };
        let theme = Theme::dark();
        let built = build_panel_with_nav(Some(&nav), &[], 28, &sample_data(), None, &theme);
        let all: String = built
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        for needle in [
            "▍ Remote",
            "  SSH",
            "prod-web",
            "+ New SSH",
            "  SFTP",
            "files",
            "+ New SFTP",
        ] {
            assert!(all.contains(needle), "nav missing {needle:?}:\n{all}");
        }
        assert!(
            built.action_order.iter().any(|a| a == "@remote:remote-1"),
            "SSH row clickable"
        );
        assert!(
            built.action_order.iter().any(|a| a == "@remote:remote-2"),
            "SFTP row clickable"
        );
        let ssh_pos = all.find("prod-web").unwrap();
        let ssh_header = all.find("  SSH").unwrap();
        let sftp_header = all.find("  SFTP").unwrap();
        let files_pos = all.find("files").unwrap();
        assert!(ssh_header < ssh_pos && ssh_pos < sftp_header);
        assert!(sftp_header < files_pos);
        assert!(
            built
                .close_positions
                .iter()
                .any(|(_, id)| id == "@remote:remote-1")
        );
        assert!(
            built
                .close_positions
                .iter()
                .any(|(_, id)| id == "@remote:remote-2")
        );
    }
}
