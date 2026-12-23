//! Top-level TUI renderer: turns a [`ScreenModel`] into ratatui calls and
//! returns the [`UiHits`] needed for interaction.

use konsol_core::{
    AgentColor, Side, TOOLBAR_ICONS, ThemeAccentPreset, Tone, ToolbarScope, TranscriptEntry,
    TranscriptKind, parse_hex_rgb, resolve_toolbar_icon,
};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};

use crate::model::*;
use crate::panel_lines::render_panel;
use crate::terminal as term_view;
use crate::text::{ellipsize, plain_line, str_width, wrap_plain};
use crate::theme::Theme;
use crate::transcript::Row;

fn agent_color_rgb(color: AgentColor) -> Option<Color> {
    color.rgb().map(|(r, g, b)| Color::Rgb(r, g, b))
}

/// Render the whole screen and return interaction regions.
pub fn draw(frame: &mut Frame, model: &ScreenModel<'_>) -> UiHits {
    let area = frame.area();
    let mut hits = UiHits::default();
    let theme = model.theme;

    if area.width < 24 || area.height < 5 {
        frame.render_widget(
            Paragraph::new(format!(
                "konsol: terminal too small ({}x{})",
                area.width, area.height
            ))
            .style(Style::new().fg(theme.warning).bg(theme.bg)),
            area,
        );
        return hits;
    }

    frame
        .buffer_mut()
        .set_style(area, Style::new().bg(theme.bg).fg(theme.text));

    let top = Rect::new(area.x, area.y, area.width, 1);
    let toolbar_h: u16 = if area.height < 10 {
        0
    } else if model.toolbar.multiline {
        3
    } else {
        1
    };
    // A subtle one-row breathing room above and below the Action Ribbon on
    // normal-sized terminals; omitted on very short windows to preserve space.
    let toolbar_margin: u16 = if toolbar_h > 0 && area.height >= 12 {
        1
    } else {
        0
    };
    let toolbar_rect = Rect::new(area.x, area.y + 1 + toolbar_margin, area.width, toolbar_h);
    let bottom = Rect::new(area.x, area.bottom() - 1, area.width, 1);
    let main = Rect::new(
        area.x,
        area.y + 1 + toolbar_margin + toolbar_h + toolbar_margin,
        area.width,
        area.height
            .saturating_sub(2 + toolbar_h + toolbar_margin * 2),
    );

    render_top_bar(frame.buffer_mut(), model, top, &mut hits);
    if toolbar_h > 0 {
        if toolbar_margin > 0 {
            let buf = frame.buffer_mut();
            let top_margin_rect = Rect::new(area.x, area.y + 1, area.width, toolbar_margin);
            let bottom_margin_rect = Rect::new(
                area.x,
                toolbar_rect.y + toolbar_h,
                area.width,
                toolbar_margin,
            );
            buf.set_style(top_margin_rect, Style::new().bg(theme.bg));
            buf.set_style(bottom_margin_rect, Style::new().bg(theme.bg));
        }
        render_toolbar(
            frame.buffer_mut(),
            &model.toolbar,
            toolbar_rect,
            &mut hits,
            theme,
        );
    }
    render_footer(frame.buffer_mut(), model, bottom);

    let has_left = !model.zoom && model.left.is_some() && main.width >= 48;
    let has_right =
        !model.zoom && model.right.is_some() && main.width >= if has_left { 72 } else { 48 };

    let (left_rect, center_rect, right_rect) = match (has_left, has_right) {
        (true, true) => {
            let (l, r) = column_widths(main.width, model.left_width, model.right_width);
            let lr = Rect::new(main.x, main.y, l, main.height);
            let cr = Rect::new(main.x + l, main.y, main.width - l - r, main.height);
            let rr = Rect::new(main.x + main.width - r, main.y, r, main.height);
            (Some(lr), cr, Some(rr))
        }
        (true, false) => {
            let l = model
                .left_width
                .clamp(14, 46)
                .min(main.width.saturating_sub(26));
            let lr = Rect::new(main.x, main.y, l, main.height);
            let cr = Rect::new(main.x + l, main.y, main.width - l, main.height);
            (Some(lr), cr, None)
        }
        (false, true) => {
            let r = model
                .right_width
                .clamp(14, 46)
                .min(main.width.saturating_sub(26));
            let cr = Rect::new(main.x, main.y, main.width - r, main.height);
            let rr = Rect::new(main.x + main.width - r, main.y, r, main.height);
            (None, cr, Some(rr))
        }
        (false, false) => (None, main, None),
    };

    if let (Some(lr), Some(panel)) = (left_rect, model.left.as_ref()) {
        hits.left_rect = Some(lr);
        // 2-column drag handle: right border of the left panel + left border of
        // the center pane.
        hits.left_resize = Some(Rect::new(
            lr.right().saturating_sub(1),
            main.y,
            2,
            main.height,
        ));
        render_panel(frame.buffer_mut(), lr, panel, &mut hits, theme);
    }
    if let (Some(rr), Some(panel)) = (right_rect, model.right.as_ref()) {
        hits.right_rect = Some(rr);
        render_panel(frame.buffer_mut(), rr, panel, &mut hits, theme);
    }
    hits.center_rect = Some(center_rect);
    if let Some(center) = &model.center {
        render_center(
            frame,
            center_rect,
            center,
            model.selection,
            &mut hits,
            theme,
        );
    }

    if let Some(overlay) = &model.overlay {
        hits.overlay_hits = render_overlay(
            frame,
            overlay,
            model.overlay_scroll,
            model.overlay_follow_focus,
            theme,
            area,
        );
    }

    hits
}

/// Width split: sidebar widths shrink gracefully on narrow terminals.
fn column_widths(total: u16, left_req: u16, right_req: u16) -> (u16, u16) {
    let mut l = left_req.clamp(14, 46).min(total);
    let mut r = right_req.clamp(14, 46).min(total);
    let min_center = 26u16;
    let min_side = 14u16;
    while l.saturating_add(r).saturating_add(min_center) > total && (l > min_side || r > min_side) {
        if r >= l && r > min_side {
            r -= 1;
        } else if l > min_side {
            l -= 1;
        } else if r > min_side {
            r -= 1;
        }
    }
    (l, r)
}

fn render_top_bar(buf: &mut Buffer, model: &ScreenModel<'_>, area: Rect, hits: &mut UiHits) {
    let theme = model.theme;
    buf.set_style(area, Style::new().bg(theme.surface).fg(theme.text));
    let y = area.y;
    let mut x = area.x + 1;

    let brand = Line::from(vec![Span::styled(
        model.brand,
        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
    )]);
    let bw = brand.width() as u16;
    if x + bw >= area.right() {
        return;
    }
    buf.set_line(x, y, &brand, bw);
    x += bw + 1;

    // When the left panel is collapsed, show a top-bar expand control; when
    // open, the toggle lives in the sidebar's "Navigation" header row.
    let toggle_label = " ▶ Navigation ";
    let toggle_w = str_width(toggle_label) as u16;
    if model.left_collapsed && toggle_w > 0 && x + toggle_w < area.right().saturating_sub(24) {
        let toggle_rect = Rect::new(x, y, toggle_w, 1);
        buf.set_style(
            toggle_rect,
            Style::new().bg(theme.surface_alt).fg(theme.accent),
        );
        buf.set_line(
            x,
            y,
            &Line::from(Span::styled(
                toggle_label,
                Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
            )),
            toggle_w,
        );
        hits.left_toggle = Some(toggle_rect);
        x += toggle_w + 1;
    }

    // Right-aligned Settings + Plugins buttons + status summary.
    let mut right_edge = area.right().saturating_sub(1);
    let settings_label = " Settings ";
    let settings_w = str_width(settings_label) as u16;
    let settings_x = right_edge.saturating_sub(settings_w);
    if settings_x > x + 16 {
        let s_rect = Rect::new(settings_x, y, settings_w, 1);
        buf.set_style(s_rect, Style::new().bg(theme.surface_alt).fg(theme.muted));
        buf.set_line(
            settings_x,
            y,
            &Line::from(Span::styled(settings_label, Style::new().fg(theme.text))),
            settings_w,
        );
        hits.settings = Some(s_rect);
        right_edge = settings_x.saturating_sub(1);
    }

    // Deployed tasks manager chip (replaces the old Plugins / mcp+task text).
    let deployed_label = format!(" Deployed tasks: {} ", model.deployed_tasks);
    let deployed_w = str_width(&deployed_label) as u16;
    let deployed_x = right_edge.saturating_sub(deployed_w);
    if deployed_w > 0 && deployed_x > x + 6 {
        let d_rect = Rect::new(deployed_x, y, deployed_w, 1);
        buf.set_style(d_rect, Style::new().bg(theme.surface_alt).fg(theme.info));
        buf.set_line(
            deployed_x,
            y,
            &Line::from(Span::styled(
                deployed_label,
                Style::new().fg(theme.info).add_modifier(Modifier::BOLD),
            )),
            deployed_w,
        );
        hits.deployed_tasks = Some(d_rect);
        right_edge = deployed_x.saturating_sub(1);
    }

    // Compact total system stats (shown when Settings -> Show system stats ON).
    let stats = model.right_status;
    let right_w = str_width(stats) as u16;
    if right_w > 0 && right_edge > x + 12 {
        let avail = right_edge.saturating_sub(x + 2) as usize;
        let shown = ellipsize(stats, avail);
        let shown_w = str_width(&shown) as u16;
        let stats_x = right_edge.saturating_sub(shown_w);
        if stats_x > x + 2 {
            buf.set_line(
                stats_x,
                y,
                &Line::from(Span::styled(shown, Style::new().fg(theme.muted))),
                shown_w,
            );
            right_edge = stats_x.saturating_sub(1);
        }
    }
    let limit_x = right_edge.saturating_sub(1);

    for (i, tab) in model.tabs.iter().enumerate() {
        let title = ellipsize(tab.title, 16);
        let dot_color = if tab.alive {
            if tab.active {
                theme.terminal_bg
            } else {
                theme.success
            }
        } else {
            theme.dim
        };
        let num_style = Style::new()
            .fg(if tab.active {
                theme.terminal_bg
            } else {
                theme.dim
            })
            .add_modifier(Modifier::BOLD);
        let title_style = if tab.active {
            Style::new()
                .fg(theme.terminal_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.muted)
        };
        let close_style = if tab.active {
            Style::new()
                .fg(theme.terminal_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.muted)
        };
        let head = Line::from(vec![
            Span::styled(format!(" {} ", i + 1), num_style),
            match tab.attention {
                Some(tone) => Span::styled(
                    "! ",
                    Style::new()
                        .fg(if tab.active {
                            theme.terminal_bg
                        } else {
                            theme.tone(tone)
                        })
                        .add_modifier(Modifier::BOLD),
                ),
                None => Span::styled("● ", Style::new().fg(dot_color)),
            },
            Span::styled(title, title_style),
            Span::styled(" ", Style::default()),
        ]);
        let close = Line::from(Span::styled("× ", close_style));
        let tab_w = head.width() as u16;
        let close_w = close.width() as u16;
        let cw = tab_w + close_w;
        if cw == 0 || x + cw > limit_x {
            break;
        }
        let chip = Rect::new(x, y, cw, 1);
        if tab.active {
            buf.set_style(chip, Style::new().bg(theme.accent).fg(theme.terminal_bg));
        } else {
            buf.set_style(chip, Style::new().bg(theme.surface_alt).fg(theme.muted));
        }
        buf.set_line(x, y, &head, tab_w);
        buf.set_line(x + tab_w, y, &close, close_w);
        // The tab body selects the tab; the "× " at the end closes it.
        hits.tabs
            .push((Rect::new(x, y, tab_w, 1), tab.id.to_string()));
        hits.close_tab_rects
            .push((Rect::new(x + tab_w, y, close_w, 1), tab.id.to_string()));
        x += cw + 1;
    }

    let plus = Line::from(Span::styled(
        " + ",
        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
    ));
    let pw = plus.width() as u16;
    if pw > 0 && x + pw <= limit_x {
        let rect = Rect::new(x, y, pw, 1);
        buf.set_style(rect, Style::new().bg(theme.surface_alt).fg(theme.accent));
        buf.set_line(x, y, &plus, pw);
        hits.plus = Some(rect);
    }
}

fn render_footer(buf: &mut Buffer, model: &ScreenModel<'_>, area: Rect) {
    let theme = model.theme;
    buf.set_style(area, Style::new().bg(theme.surface).fg(theme.muted));
    let y = area.y;

    let mut left_limit = area.right().saturating_sub(1);
    if let Some((text, tone)) = model.toast {
        let label = format!("● {} ", ellipsize(text, 46));
        let w = str_width(&label) as u16;
        if w + 6 < area.width {
            let x = area.right().saturating_sub(w);
            let line = Line::from(Span::styled(
                label,
                Style::new()
                    .fg(theme.tone(tone))
                    .add_modifier(Modifier::BOLD),
            ));
            buf.set_line(x, y, &line, w);
            left_limit = x.saturating_sub(2);
        }
    }

    let avail = left_limit.saturating_sub(area.x + 1);
    if avail == 0 {
        return;
    }
    let (text, style) = if model.prefix {
        (
            format!(" PREFIX  {} ", model.hint),
            Style::new()
                .fg(theme.terminal_bg)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (format!(" {} ", model.hint), Style::new().fg(theme.muted))
    };
    let line = Line::from(Span::styled(ellipsize(&text, avail as usize), style));
    if model.prefix {
        // Paint the prefix segment with a warning background.
        let seg_w = (text.chars().count().min(avail as usize)) as u16;
        buf.set_style(
            Rect::new(area.x + 1, y, seg_w, 1),
            Style::new().bg(theme.warning),
        );
    }
    buf.set_line(area.x + 1, y, &line, avail);
}

fn render_center(
    frame: &mut Frame,
    area: Rect,
    center: &CenterModel<'_>,
    selection: Option<TextSelection>,
    hits: &mut UiHits,
    theme: &Theme,
) {
    let border = if center.focused {
        theme.border_focus
    } else {
        theme.border
    };
    let dot = theme.tone(center.status_tone);
    let title = Line::from(vec![
        Span::styled(" ● ", Style::new().fg(dot)),
        Span::styled(
            center.program.to_string(),
            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" · {} ", ellipsize(center.title, 40)),
            Style::new().fg(theme.muted),
        ),
    ]);
    let status = Line::from(Span::styled(
        format!(" {} ", center.status_text),
        Style::new().fg(dot).add_modifier(Modifier::BOLD),
    ))
    .right_aligned();
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .style(Style::new().bg(theme.terminal_bg))
        .title(title)
        .title_top(status);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    frame.buffer_mut().set_style(
        inner,
        Style::new().bg(theme.terminal_bg).fg(theme.terminal_fg),
    );

    hits.center_inner = Some(inner);
    if let Some(view) = &center.editor {
        crate::editor::render_editor(frame, area, inner, view, center.focused, hits, theme);
        hits.center_lines.clear();
        return;
    }
    if let Some(proj) = &center.project {
        hits.center_scroll =
            render_project_screen(frame, inner, proj, &mut hits.center_hits, theme);
    } else if let Some(orch) = &center.orchestration {
        hits.center_scroll =
            render_orchestration_screen(frame, inner, orch, &mut hits.center_hits, theme);
    } else if let Some(handle) = center.handle {
        handle.resize(inner.height, inner.width);
        term_view::render_terminal(frame.buffer_mut(), inner, handle, theme);
        let (len, offset) = handle.with_screen(|s| (s.scrollback_len(), s.scrollback()));
        hits.center_scroll = Some(ScrollArea {
            rect: inner,
            top: len.saturating_sub(offset),
            max_top: len,
        });
        if center.focused {
            let (pos, hidden) = handle.with_screen(|s| (s.cursor_position(), s.hide_cursor()));
            if !hidden {
                let cx = (inner.x + pos.1).min(inner.right().saturating_sub(1));
                let cy = (inner.y + pos.0).min(inner.bottom().saturating_sub(1));
                frame.set_cursor_position(Position::new(cx, cy));
            }
        }
    } else if let Some(view) = &center.transcript {
        hits.center_scroll = Some(render_acp_transcript(
            frame,
            inner,
            view,
            center.focused,
            theme,
        ));
    } else if let Some(err) = center.error {
        let lines: Vec<Line<'static>> = wrap_plain(err, inner.width as usize)
            .into_iter()
            .map(|l| plain_line(l, Style::new().fg(theme.danger)))
            .collect();
        frame.render_widget(
            Paragraph::new(lines).style(Style::new().bg(theme.terminal_bg)),
            inner,
        );
    } else {
        let lines: Vec<Line<'static>> = wrap_plain("Starting terminal…", inner.width as usize)
            .into_iter()
            .map(|l| plain_line(l, Style::new().fg(theme.muted)))
            .collect();
        frame.render_widget(
            Paragraph::new(lines).style(Style::new().bg(theme.terminal_bg)),
            inner,
        );
    }

    // Snapshot rendered inner text rows so mouse drag selection & copy work
    // identically across shells, OpenCode/Claude TUIs, ACP transcripts, and
    // Orchestration screens.
    let buf = frame.buffer_mut();
    hits.center_lines.clear();
    hits.center_lines.reserve(inner.height as usize);
    for row in 0..inner.height {
        let y = inner.y + row;
        let mut s = String::with_capacity(inner.width as usize);
        let mut skip = 0;
        for col in 0..inner.width {
            let x = inner.x + col;
            if skip > 0 {
                // Trailing cell of a wide glyph.
                skip -= 1;
                continue;
            }
            if let Some(cell) = buf.cell((x, y)) {
                let symbol = cell.symbol();
                s.push_str(symbol);
                if symbol.len() > 1 {
                    skip = str_width(symbol).saturating_sub(1);
                }
            } else {
                s.push(' ');
            }
        }
        hits.center_lines.push(s);
    }

    // Paint active drag text selection highlight inside the center inner pane.
    if let Some(sel) = selection.filter(|s| s.is_non_empty()) {
        let ((sc, sr), (ec, er)) = sel.normalized();
        let highlight = Style::new()
            .bg(theme.selection_bg)
            .fg(theme.selection_fg)
            .add_modifier(Modifier::BOLD);
        let (top, visible_h) = match hits.center_scroll {
            Some(area) if !sel.fixed => (area.top, area.rect.height),
            _ => (0, inner.height),
        };
        let last_x = inner.right().saturating_sub(1);
        for row in sr.max(top)..=er {
            let Some(y) = u16::try_from(row - top)
                .ok()
                .filter(|dy| *dy < visible_h)
                .map(|dy| inner.y + dy)
            else {
                break;
            };
            let x_start = if row == sr { inner.x + sc } else { inner.x };
            let x_end = if row == er {
                (inner.x + ec).min(last_x)
            } else {
                last_x
            };
            for x in x_start..=x_end {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_style(highlight);
                }
            }
        }
    }
}

fn render_toolbar(
    buf: &mut Buffer,
    toolbar: &ToolbarView<'_>,
    area: Rect,
    hits: &mut UiHits,
    theme: &Theme,
) {
    if area.height == 0 || area.width < 12 {
        return;
    }
    buf.set_style(area, Style::new().bg(theme.bg).fg(theme.text));

    // Far-right Usage button (default visible; hideable from Settings), then
    // the "✎" edit-mode toggle and "+ Action" chip to its left.
    let usage_label = " Usage ";
    let usage_w = str_width(usage_label) as u16;
    let usage_x = area.right().saturating_sub(usage_w + 1);
    let usage_visible = toolbar.show_usage && usage_w > 0 && usage_x > area.x + 8;
    let right_edge = if usage_visible { usage_x } else { area.right() };
    let edit_label = " ✎ ";
    let edit_w = str_width(edit_label) as u16;
    let edit_x = right_edge.saturating_sub(edit_w + 1);
    let add_label = if toolbar.buttons.is_empty() {
        " + Add Action "
    } else {
        " + "
    };
    let add_w = str_width(add_label) as u16;
    let add_x = edit_x.saturating_sub(add_w + 1);
    let edit_visible = edit_w > 0 && edit_x > area.x + 8;
    let add_visible = add_w > 0 && add_x > area.x + 8;
    let controls_x = if add_visible {
        add_x
    } else if edit_visible {
        edit_x
    } else if usage_visible {
        usage_x
    } else {
        area.right()
    };
    let limit_x = controls_x.saturating_sub(1);
    if usage_visible {
        let usage_y = area.y + area.height / 2;
        let usage_rect = Rect::new(usage_x, usage_y, usage_w, 1);
        buf.set_style(
            usage_rect,
            Style::new().bg(theme.surface_alt).fg(theme.info),
        );
        buf.set_line(
            usage_x,
            usage_y,
            &Line::from(Span::styled(
                usage_label,
                Style::new().fg(theme.info).add_modifier(Modifier::BOLD),
            )),
            usage_w,
        );
        hits.toolbar_hits
            .push((usage_rect, "@tb:usage".to_string()));
    }
    if edit_visible {
        let edit_y = area.y + area.height / 2;
        let edit_rect = Rect::new(edit_x, edit_y, edit_w, 1);
        let (bg, fg) = if toolbar.edit_mode {
            (theme.accent, theme.terminal_bg)
        } else {
            (theme.surface_alt, theme.accent)
        };
        buf.set_style(edit_rect, Style::new().bg(bg).fg(fg));
        buf.set_line(
            edit_x,
            edit_y,
            &Line::from(Span::styled(
                edit_label,
                Style::new().fg(fg).add_modifier(Modifier::BOLD),
            )),
            edit_w,
        );
        hits.toolbar_hits.push((edit_rect, "@tb:edit".to_string()));
    }
    if add_visible {
        let add_y = area.y + area.height / 2;
        let add_rect = Rect::new(add_x, add_y, add_w, 1);
        buf.set_style(
            add_rect,
            Style::new().bg(theme.surface_alt).fg(theme.accent),
        );
        buf.set_line(
            add_x,
            add_y,
            &Line::from(Span::styled(
                add_label,
                Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
            )),
            add_w,
        );
        hits.toolbar_hits.push((add_rect, "@tb:add".to_string()));
    }

    // Far-left information icon (replaces the old placeholder sentence).
    let info_label = " i ";
    let info_w = str_width(info_label) as u16;
    let mut x = area.x + 1;
    if info_w > 0 && x.saturating_add(info_w) <= limit_x {
        let info_y = area.y + area.height / 2;
        let info_rect = Rect::new(x, info_y, info_w, 1);
        buf.set_style(info_rect, Style::new().bg(theme.surface_alt).fg(theme.info));
        buf.set_line(
            x,
            info_y,
            &Line::from(Span::styled(
                info_label,
                Style::new().fg(theme.info).add_modifier(Modifier::BOLD),
            )),
            info_w,
        );
        hits.toolbar_hits.push((info_rect, "@tb:info".to_string()));
        x = x.saturating_add(info_w + 1);
    }

    // Scope chip: shows General or the active project; click opens picker.
    let scope_budget = limit_x.saturating_sub(x) as usize;
    let scope_text = match toolbar.project_name {
        Some(p) => {
            let prefix = " ▸ Project: ";
            let suffix = " ";
            // Prefix includes leading space + glyph + space + "Project:" + space
            let fixed = str_width("▸ Project: ") + 2 + str_width(suffix);
            if scope_budget >= fixed + 4 {
                let label_budget = (scope_budget - fixed).min(22);
                format!("{prefix}{}{suffix}", ellipsize(p, label_budget))
            } else {
                String::new()
            }
        }
        None if scope_budget >= str_width(" ▸ General ") => " ▸ General ".to_string(),
        None => String::new(),
    };
    let scope_w = str_width(&scope_text) as u16;
    if scope_w > 0 && x.saturating_add(scope_w) <= limit_x {
        let scope_y = area.y + area.height / 2;
        let scope_rect = Rect::new(x, scope_y, scope_w, 1);
        buf.set_style(
            scope_rect,
            Style::new().bg(theme.surface_alt).fg(theme.info),
        );
        buf.set_line(
            x,
            scope_y,
            &Line::from(Span::styled(
                scope_text,
                Style::new().fg(theme.info).add_modifier(Modifier::BOLD),
            )),
            scope_w,
        );
        hits.toolbar_hits
            .push((scope_rect, "@tb:context".to_string()));
        x = x.saturating_add(scope_w + 1);
    }
    if toolbar.buttons.is_empty() {
        return;
    }

    if !toolbar.multiline || area.height < 3 {
        for btn in &toolbar.buttons {
            let glyph = btn.icon.first().map(String::as_str).unwrap_or("");
            let mut base_text = if btn.icon_only && !glyph.is_empty() {
                format!(" {glyph} ")
            } else if glyph.is_empty() {
                format!(" {} ", btn.label)
            } else {
                format!(" {glyph} {} ", btn.label)
            };
            let mark = btn.mark.filter(|_| !toolbar.edit_mode);
            if let Some((symbol, _)) = mark {
                base_text = format!("{base_text}{symbol} ");
            }
            let avail = limit_x.saturating_sub(x);
            let (text, w) = if toolbar.edit_mode {
                let prefix = "⠿";
                let suffix = "× ";
                let extra = (str_width(prefix) + str_width(suffix)) as u16;
                let total = str_width(&base_text) as u16 + extra;
                let raw_w = total.min(avail);
                if raw_w < 5 {
                    break;
                }
                let shown = if total <= raw_w {
                    format!("{prefix}{base_text}{suffix}")
                } else {
                    let keep = raw_w.saturating_sub(extra) as usize;
                    format!("{prefix}{}{suffix}", ellipsize(&base_text, keep))
                };
                let shown_w = (str_width(&shown) as u16).min(raw_w);
                (shown, shown_w)
            } else {
                let raw_w = (str_width(&base_text) as u16).min(avail);
                if raw_w < 3 {
                    break;
                }
                (base_text, raw_w)
            };
            let rect = Rect::new(x, area.y, w, 1);
            let fg = if toolbar.edit_mode {
                theme.bright
            } else {
                theme.tone(btn.tone)
            };
            let bg = if toolbar.edit_mode {
                theme.selection_bg
            } else {
                theme.surface_alt
            };
            buf.set_style(rect, Style::new().bg(bg).fg(fg));
            buf.set_line(
                x,
                area.y,
                &Line::from(Span::styled(
                    ellipsize(&text, w as usize),
                    Style::new().fg(fg).add_modifier(Modifier::BOLD),
                )),
                w,
            );
            if let Some((_, tone)) = mark.filter(|_| usize::from(w) >= str_width(&text)) {
                let at = Rect::new(rect.right() - 2, area.y, 1, 1);
                buf.set_style(at, Style::new().fg(theme.tone(tone)));
            }
            let main_w = if toolbar.edit_mode {
                w.saturating_sub(2).max(1)
            } else {
                w
            };
            if toolbar.edit_mode {
                hits.toolbar_hits.push((
                    Rect::new(x + w.saturating_sub(2), area.y, 2.min(w), 1),
                    format!("@tb:del:{}:{}", btn.scope.as_str(), btn.id),
                ));
            }
            hits.toolbar_hits.push((
                Rect::new(x, area.y, main_w, 1),
                format!("@tb:{}:{}", btn.scope.as_str(), btn.id),
            ));
            x = x.saturating_add(w + 1);
        }
    } else {
        for btn in &toolbar.buttons {
            let icon0 = btn.icon.first().map(String::as_str).unwrap_or("");
            let icon1 = btn.icon.get(1).map(String::as_str).unwrap_or("");
            let label_src = if btn.icon_only { "" } else { btn.label };
            let content_w = str_width(label_src)
                .max(str_width(icon0))
                .max(str_width(icon1))
                .clamp(4, 20);
            // Reserve two trailing columns in edit mode so the × control
            // lives on the label row without covering the 2-line icon art.
            let tile_w = (content_w + 2 + if toolbar.edit_mode { 2 } else { 0 }) as u16;
            if x + tile_w > limit_x {
                break;
            }
            let rect = Rect::new(x, area.y, tile_w, 3);
            let fg = if toolbar.edit_mode {
                theme.bright
            } else {
                theme.tone(btn.tone)
            };
            let bg = if toolbar.edit_mode {
                theme.selection_bg
            } else {
                theme.surface_alt
            };
            buf.set_style(rect, Style::new().bg(bg).fg(fg));

            let center_text = |s: &str, w: usize| -> String {
                let sw = str_width(s);
                if sw >= w {
                    ellipsize(s, w)
                } else {
                    let left = (w - sw) / 2;
                    let right = w - sw - left;
                    format!("{}{}{}", " ".repeat(left), s, " ".repeat(right))
                }
            };
            let tw = tile_w as usize;
            let label_w = if toolbar.edit_mode {
                tile_w.saturating_sub(2) as usize
            } else {
                tw
            };
            if btn.icon.len() >= 2 {
                buf.set_line(
                    x,
                    area.y,
                    &Line::from(Span::styled(center_text(icon0, tw), Style::new().fg(fg))),
                    tile_w,
                );
                buf.set_line(
                    x,
                    area.y + 1,
                    &Line::from(Span::styled(center_text(icon1, tw), Style::new().fg(fg))),
                    tile_w,
                );
                buf.set_line(
                    x,
                    area.y + 2,
                    &Line::from(Span::styled(
                        center_text(label_src, label_w),
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                    )),
                    label_w as u16,
                );
            } else {
                let top_glyph = if icon0.is_empty() { "·" } else { icon0 };
                buf.set_line(
                    x,
                    area.y,
                    &Line::from(Span::styled(
                        center_text(top_glyph, tw),
                        Style::new().fg(fg).add_modifier(Modifier::BOLD),
                    )),
                    tile_w,
                );
                buf.set_line(
                    x,
                    area.y + 2,
                    &Line::from(Span::styled(
                        center_text(label_src, label_w),
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                    )),
                    label_w as u16,
                );
            }
            if let Some((symbol, tone)) = btn.mark.filter(|_| !toolbar.edit_mode) {
                let style = Style::new().fg(theme.tone(tone)).bg(bg);
                buf.set_string(rect.right() - 1, area.y, symbol, style);
            }
            if toolbar.edit_mode {
                let close_x = x + tile_w.saturating_sub(2);
                let close_y = area.y + 2;
                buf.set_line(
                    close_x,
                    close_y,
                    &Line::from(Span::styled(
                        "× ",
                        Style::new()
                            .fg(theme.danger)
                            .bg(theme.selection_bg)
                            .add_modifier(Modifier::BOLD),
                    )),
                    2.min(tile_w),
                );
                hits.toolbar_hits.push((
                    Rect::new(close_x, close_y, 2.min(tile_w), 1),
                    format!("@tb:del:{}:{}", btn.scope.as_str(), btn.id),
                ));
            }
            hits.toolbar_hits
                .push((rect, format!("@tb:{}:{}", btn.scope.as_str(), btn.id)));
            x = x.saturating_add(tile_w + 1);
        }
    }
}

/// Dedicated Project Overview & Action Ribbon customization screen.
fn render_project_screen(
    frame: &mut Frame,
    area: Rect,
    proj: &ProjectView<'_>,
    center_hits: &mut Vec<(Rect, String)>,
    theme: &Theme,
) -> Option<ScrollArea> {
    let buf = frame.buffer_mut();
    buf.set_style(area, Style::new().bg(theme.terminal_bg).fg(theme.text));
    if area.width < 24 || area.height < 6 {
        return None;
    }
    let pad_x = area.x + 2;
    let content_w = (area.width as usize).saturating_sub(4).max(20);
    let mut rows: Vec<(Vec<HitSpan>, Option<String>)> = Vec::new();
    let empty_row = || (Vec::<HitSpan>::new(), None::<String>);

    let mut title_spans = vec![HitSpan {
        text: ellipsize(proj.name, content_w.saturating_sub(24).max(12)),
        style: Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
        hit_id: None,
    }];
    if let Some(branch) = proj.git_branch {
        title_spans.push(HitSpan {
            text: format!("   git:{branch}"),
            style: Style::new().fg(theme.success),
            hit_id: None,
        });
    }
    rows.push((title_spans, None));
    rows.push((
        vec![HitSpan {
            text: ellipsize(proj.path, content_w),
            style: Style::new().fg(theme.dim),
            hit_id: None,
        }],
        None,
    ));
    rows.push(empty_row());

    let actions = vec![
        HitSpan {
            text: " + New Orchestration ".into(),
            style: Style::new()
                .bg(theme.accent)
                .fg(theme.terminal_bg)
                .add_modifier(Modifier::BOLD),
            hit_id: Some("@proj:new-orch".into()),
        },
        HitSpan {
            text: "  ".into(),
            style: Style::default(),
            hit_id: None,
        },
        HitSpan {
            text: " Open Shell ".into(),
            style: Style::new().bg(theme.surface_alt).fg(theme.text),
            hit_id: Some("@proj:shell".into()),
        },
        HitSpan {
            text: "  ".into(),
            style: Style::default(),
            hit_id: None,
        },
        HitSpan {
            text: " + Action Button ".into(),
            style: Style::new()
                .bg(theme.surface_alt)
                .fg(theme.success)
                .add_modifier(Modifier::BOLD),
            hit_id: Some("@proj:tb-add".into()),
        },
        HitSpan {
            text: "  ".into(),
            style: Style::default(),
            hit_id: None,
        },
        HitSpan {
            text: " Rename ".into(),
            style: Style::new().bg(theme.surface_alt).fg(theme.muted),
            hit_id: Some("@proj:rename".into()),
        },
        HitSpan {
            text: "  ".into(),
            style: Style::default(),
            hit_id: None,
        },
        HitSpan {
            text: " Remove ".into(),
            style: Style::new().bg(theme.surface_alt).fg(theme.danger),
            hit_id: Some("@proj:remove".into()),
        },
    ];
    rows.push((actions, None));
    rows.push(empty_row());
    rows.push((
        vec![HitSpan {
            text: "─".repeat(content_w),
            style: Style::new().fg(theme.border),
            hit_id: None,
        }],
        None,
    ));

    rows.push((
        vec![HitSpan {
            text: format!("▍ Orchestrations ({})", proj.orchestrations.len()),
            style: Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
            hit_id: None,
        }],
        None,
    ));
    if proj.orchestrations.is_empty() {
        rows.push((
            vec![HitSpan {
                text: "  No orchestrations in this project yet. Click '+ New Orchestration' or press 'n'.".into(),
                style: Style::new().fg(theme.dim),
                hit_id: None,
            }],
            None,
        ));
    } else {
        for o in &proj.orchestrations {
            let dot = if o.running > 0 { "●" } else { "○" };
            let dot_fg = if o.running > 0 {
                theme.success
            } else {
                theme.muted
            };
            let goal_part = o
                .goal
                .map(|g| {
                    format!(
                        "  ·  {}",
                        ellipsize(g, content_w.saturating_sub(36).max(12))
                    )
                })
                .unwrap_or_default();
            rows.push((
                vec![
                    HitSpan {
                        text: format!("  {dot} "),
                        style: Style::new().fg(dot_fg).add_modifier(Modifier::BOLD),
                        hit_id: Some(format!("@proj:open-orch:{}", o.orch_id)),
                    },
                    HitSpan {
                        text: o.name.to_string(),
                        style: Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                        hit_id: Some(format!("@proj:open-orch:{}", o.orch_id)),
                    },
                    HitSpan {
                        text: format!("  ({}/{})", o.running, o.total),
                        style: Style::new().fg(if o.running > 0 {
                            theme.success
                        } else {
                            theme.dim
                        }),
                        hit_id: Some(format!("@proj:open-orch:{}", o.orch_id)),
                    },
                    HitSpan {
                        text: goal_part,
                        style: Style::new().fg(theme.muted),
                        hit_id: Some(format!("@proj:open-orch:{}", o.orch_id)),
                    },
                ],
                Some(format!("@proj:open-orch:{}", o.orch_id)),
            ));
        }
    }

    rows.push(empty_row());
    rows.push((
        vec![HitSpan {
            text: "─".repeat(content_w),
            style: Style::new().fg(theme.border),
            hit_id: None,
        }],
        None,
    ));

    rows.push((
        vec![HitSpan {
            text: format!(
                "▍ Action Ribbon · Project ({}) + Global ({})",
                proj.project_toolbar.len(),
                proj.global_toolbar.len()
            ),
            style: Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
            hit_id: None,
        }],
        None,
    ));
    rows.push((
        vec![HitSpan {
            text: "  Customize buttons manually here or let agents manage them via MCP (toolbar_upsert_button).".into(),
            style: Style::new().fg(theme.dim),
            hit_id: None,
        }],
        None,
    ));
    let mut render_tb_list = |title: &str, scope: ToolbarScope, list: &[ToolbarButtonView<'_>]| {
        rows.push(empty_row());
        rows.push((
            vec![HitSpan {
                text: format!("  {title}"),
                style: Style::new().fg(theme.muted).add_modifier(Modifier::BOLD),
                hit_id: None,
            }],
            None,
        ));
        if list.is_empty() {
            rows.push((
                vec![HitSpan {
                    text: "    (none)".into(),
                    style: Style::new().fg(theme.dim),
                    hit_id: None,
                }],
                None,
            ));
            return;
        }
        for b in list {
            let fg = theme.tone(b.tone);
            let icon_preview = if b.icon.is_empty() {
                "·".to_string()
            } else {
                b.icon.join(" / ")
            };
            let scope_s = scope.as_str();
            let desc_part = b
                .description
                .map(|d| format!("  {}", ellipsize(d, 28)))
                .unwrap_or_default();
            rows.push((
                vec![
                    HitSpan {
                        text: format!("    [{}] ", ellipsize(&icon_preview, 14)),
                        style: Style::new().fg(fg),
                        hit_id: Some(format!("@proj:tb-run:{scope_s}:{}", b.id)),
                    },
                    HitSpan {
                        text: format!("{:<16}", ellipsize(b.label, 16)),
                        style: Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                        hit_id: Some(format!("@proj:tb-run:{scope_s}:{}", b.id)),
                    },
                    HitSpan {
                        text: " Run ".into(),
                        style: Style::new().bg(theme.surface_alt).fg(theme.success),
                        hit_id: Some(format!("@proj:tb-run:{scope_s}:{}", b.id)),
                    },
                    HitSpan {
                        text: " ".into(),
                        style: Style::default(),
                        hit_id: None,
                    },
                    HitSpan {
                        text: " Edit ".into(),
                        style: Style::new().bg(theme.surface_alt).fg(theme.info),
                        hit_id: Some(format!("@proj:tb-edit:{scope_s}:{}", b.id)),
                    },
                    HitSpan {
                        text: " ".into(),
                        style: Style::default(),
                        hit_id: None,
                    },
                    HitSpan {
                        text: " × ".into(),
                        style: Style::new().bg(theme.surface_alt).fg(theme.danger),
                        hit_id: Some(format!("@proj:tb-del:{scope_s}:{}", b.id)),
                    },
                    HitSpan {
                        text: desc_part,
                        style: Style::new().fg(theme.dim),
                        hit_id: None,
                    },
                ],
                None,
            ));
        }
    };
    render_tb_list(
        "Project buttons (this folder only)",
        ToolbarScope::Project,
        &proj.project_toolbar,
    );
    render_tb_list(
        "Global buttons (every workspace)",
        ToolbarScope::Global,
        &proj.global_toolbar,
    );

    let legend_h = usize::from(area.height >= 10);
    let view_h = (area.height as usize).saturating_sub(legend_h);
    let max_scroll = rows.len().saturating_sub(view_h);
    let scroll = proj.scroll.min(max_scroll);
    let right = area.right().saturating_sub(1);
    for (vi, (spans, fallback_hit)) in rows.into_iter().skip(scroll).take(view_h).enumerate() {
        let y = area.y + vi as u16;
        let mut x = pad_x;
        for hs in spans {
            if x >= right {
                break;
            }
            let w = str_width(&hs.text) as u16;
            let draw_w = w.min(right.saturating_sub(x));
            if draw_w == 0 {
                continue;
            }
            let line = Line::from(Span::styled(hs.text, hs.style));
            buf.set_line(x, y, &line, draw_w);
            if let Some(hit_id) = hs.hit_id {
                center_hits.push((Rect::new(x, y, draw_w, 1), hit_id));
            }
            x = x.saturating_add(draw_w);
        }
        if let Some(fb) = fallback_hit
            && x < right
        {
            center_hits.push((Rect::new(x, y, right - x, 1), fb));
        }
    }
    if legend_h == 1 {
        let ly = area.bottom().saturating_sub(1);
        let legend = ellipsize(
            "n new orchestration · c open shell · b add action button · r rename · X remove from Konsol",
            content_w,
        );
        buf.set_line(
            pad_x,
            ly,
            &Line::from(Span::styled(legend, Style::new().fg(theme.dim))),
            content_w as u16,
        );
    }
    Some(ScrollArea {
        rect: Rect::new(area.x, area.y, area.width, view_h as u16),
        top: scroll,
        max_top: max_scroll,
    })
}

impl crate::Transcript {
    /// The text as drawn in a pane of `area_width`, one string per row.
    pub fn text_rows(&self, area_width: u16) -> Vec<String> {
        let (width, body_w) = transcript_widths(area_width);
        let theme = Theme::default();
        self.rows(body_w, 0, self.height(body_w))
            .into_iter()
            .map(|row| match row {
                Row::Header(entry) => transcript_header(entry, width, &theme).to_string(),
                Row::Body(_, body, i) => format!("    {}", body[i]),
                Row::Blank => String::new(),
            })
            .collect()
    }
}

/// Width of the transcript and of the text in it.
fn transcript_widths(area_width: u16) -> (usize, usize) {
    let width = area_width.saturating_sub(2).max(8) as usize;
    (width, width.saturating_sub(4).max(8))
}

fn render_acp_transcript(
    frame: &mut Frame,
    area: Rect,
    view: &AcpTranscriptView<'_>,
    focused: bool,
    theme: &Theme,
) -> ScrollArea {
    let input_h: u16 = if area.height >= 4 { 2 } else { 0 };
    let body_h = area.height.saturating_sub(input_h);
    let body_rect = Rect::new(area.x, area.y, area.width, body_h);
    let (width, body_w) = transcript_widths(area.width);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(sid) = view.session_id {
        lines.push(Line::from(vec![
            Span::styled(
                "  ACP ",
                Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("session {sid}"), Style::new().fg(theme.dim)),
        ]));
        lines.push(Line::default());
    }
    if view.pending_permissions > 0 {
        lines.push(Line::from(vec![
            Span::styled(
                format!(
                    "  ! {} permission request(s) awaiting approval in the right panel (or via permission_respond)",
                    view.pending_permissions
                ),
                Style::new().fg(theme.warning).add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::default());
    }
    if view.entries.is_empty() {
        lines.push(plain_line(
            "  Waiting for ACP agent output… (type below and press Enter to send a prompt)",
            Style::new().fg(theme.muted),
        ));
    }

    let intro = lines.len();
    let total = intro + view.entries.height(body_w);
    let visible_h = body_h as usize;
    let max_offset = total.saturating_sub(visible_h);
    let skip = match view.pinned_top {
        Some(top) => top.min(max_offset),
        None => max_offset.saturating_sub(view.scroll),
    };
    let mut visible: Vec<Line<'static>> = lines.into_iter().skip(skip).take(visible_h).collect();
    let rest = visible_h - visible.len();
    for row in view.entries.rows(body_w, skip.saturating_sub(intro), rest) {
        visible.push(match row {
            Row::Header(entry) => transcript_header(entry, width, theme),
            Row::Body(entry, body, i) => plain_line(
                format!("    {}", body[i]),
                transcript_body_style(entry, theme),
            ),
            Row::Blank => Line::default(),
        });
    }
    frame.render_widget(
        Paragraph::new(Text::from(visible))
            .style(Style::new().bg(theme.terminal_bg).fg(theme.terminal_fg)),
        body_rect,
    );

    if input_h == 2 {
        let sep_y = area.y + body_h;
        let sep = plain_line(
            "─".repeat(area.width as usize),
            Style::new().fg(theme.border),
        );
        frame.buffer_mut().set_line(area.x, sep_y, &sep, area.width);

        let prompt_y = sep_y + 1;
        let prefix = " › ";
        let avail = area.width.saturating_sub(4) as usize;
        let input_chars: Vec<char> = view.input.chars().collect();
        let cursor = view.input_cursor.min(input_chars.len());
        let (shown, cursor_col) = if avail > 0 && input_chars.len() > avail {
            let win = avail.saturating_sub(2).max(1);
            let start = cursor.saturating_sub(win / 2).min(input_chars.len() - win);
            let end = (start + win).min(input_chars.len());
            let mut text = String::new();
            let mut col = 0usize;
            if start > 0 {
                text.push('…');
                col += 1;
            }
            for (i, ch) in input_chars.iter().enumerate().take(end).skip(start) {
                if i == cursor {
                    col = str_width(&text);
                }
                text.push(*ch);
            }
            if cursor >= end {
                col = str_width(&text);
            }
            if end < input_chars.len() {
                text.push('…');
            }
            (text, col)
        } else {
            let before: String = input_chars.iter().take(cursor).collect();
            (view.input.to_string(), str_width(&before))
        };
        let prompt_line = if view.input.is_empty() {
            Line::from(vec![
                Span::styled(
                    prefix,
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "Type prompt · Enter send · Ctrl+C cancel turn",
                    Style::new().fg(theme.dim),
                ),
            ])
        } else {
            Line::from(vec![
                Span::styled(
                    prefix,
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(shown.clone(), Style::new().fg(theme.bright)),
            ])
        };
        frame
            .buffer_mut()
            .set_line(area.x, prompt_y, &prompt_line, area.width);
        if focused {
            let cx = (area.x + 3 + cursor_col as u16).min(area.right().saturating_sub(1));
            frame.set_cursor_position(Position::new(cx, prompt_y));
        }
    }
    ScrollArea {
        rect: body_rect,
        top: skip,
        max_top: max_offset,
    }
}

fn transcript_header(entry: &TranscriptEntry, width: usize, theme: &Theme) -> Line<'static> {
    let (badge, color) = match entry.kind {
        TranscriptKind::Prompt => ("▸ Prompt", theme.accent),
        TranscriptKind::Thought => ("· Thought", theme.dim),
        TranscriptKind::Message => ("● Agent", theme.bright),
        TranscriptKind::ToolCall => ("• Tool", theme.info),
        TranscriptKind::ToolResult => ("↳ Result", theme.muted),
        TranscriptKind::Permission => ("! Permission", theme.warning),
        TranscriptKind::System => ("● System", theme.tone(entry.tone)),
        TranscriptKind::Error => ("✗ Error", theme.danger),
    };
    let mut header = vec![
        Span::styled(format!("  {} ", entry.at), Style::new().fg(theme.dim)),
        Span::styled(badge, Style::new().fg(color).add_modifier(Modifier::BOLD)),
    ];
    if let Some(title) = &entry.title {
        header.push(Span::styled(
            format!(" · {}", ellipsize(title, width.saturating_sub(24).max(12))),
            Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(status) = &entry.status {
        header.push(Span::styled(
            format!(" [{status}]"),
            Style::new().fg(theme.tone(entry.tone)),
        ));
    }
    Line::from(header)
}

fn transcript_body_style(entry: &TranscriptEntry, theme: &Theme) -> Style {
    match entry.kind {
        TranscriptKind::Message => Style::new().fg(theme.terminal_fg),
        TranscriptKind::Thought => Style::new().fg(theme.dim).add_modifier(Modifier::ITALIC),
        TranscriptKind::Error => Style::new().fg(theme.danger),
        TranscriptKind::Permission => Style::new().fg(theme.warning),
        TranscriptKind::Prompt => Style::new().fg(theme.bright),
        _ => Style::new().fg(theme.text),
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn format_elapsed(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

#[derive(Clone)]
struct HitSpan {
    text: String,
    style: Style,
    hit_id: Option<String>,
}

fn spans_width(spans: &[HitSpan]) -> usize {
    spans.iter().map(|s| str_width(&s.text)).sum()
}

/// Join a left-aligned span group and a right-aligned span group onto one row
/// of `total_w` columns, hiding the right group gracefully if space is too tight.
fn split_row(
    mut left: Vec<HitSpan>,
    right: Vec<HitSpan>,
    total_w: usize,
) -> (Vec<HitSpan>, Option<String>) {
    if right.is_empty() {
        return (left, None);
    }
    let lw = spans_width(&left);
    let rw = spans_width(&right);
    if lw + rw + 2 <= total_w {
        left.push(HitSpan {
            text: " ".repeat(total_w - lw - rw),
            style: Style::default(),
            hit_id: None,
        });
        left.extend(right);
    }
    (left, None)
}

/// Pad or ellipsize `text` to an exact display width of `w` columns.
fn fixed_col(text: &str, w: usize) -> String {
    let fitted = ellipsize(text, w);
    let used = str_width(&fitted);
    if used < w {
        format!("{fitted}{}", " ".repeat(w - used))
    } else {
        fitted
    }
}

fn render_orchestration_screen(
    frame: &mut Frame,
    area: Rect,
    orch: &OrchestrationView<'_>,
    center_hits: &mut Vec<(Rect, String)>,
    theme: &Theme,
) -> Option<ScrollArea> {
    if area.width < 12 || area.height < 6 {
        return None;
    }
    let buf = frame.buffer_mut();
    let pad_x = area.x + 1;
    let content_w = area.width.saturating_sub(2) as usize;

    let mut rows: Vec<(Vec<HitSpan>, Option<String>)> = Vec::new();
    let plain_row = |text: String, style: Style| -> (Vec<HitSpan>, Option<String>) {
        (
            vec![HitSpan {
                text,
                style,
                hit_id: None,
            }],
            None,
        )
    };
    let empty_row = || -> (Vec<HitSpan>, Option<String>) { (Vec::new(), None) };

    // --- Row 1: Orchestration title + workspace path (left), quiet links (right) ---
    let right_links = vec![
        HitSpan {
            text: "Rename".into(),
            style: Style::new().fg(theme.muted),
            hit_id: Some("@orch:rename".into()),
        },
        HitSpan {
            text: " · ".into(),
            style: Style::new().fg(theme.border),
            hit_id: None,
        },
        HitSpan {
            text: "Goal".into(),
            style: Style::new().fg(theme.muted),
            hit_id: Some("@orch:goal".into()),
        },
        HitSpan {
            text: " · ".into(),
            style: Style::new().fg(theme.border),
            hit_id: None,
        },
        HitSpan {
            text: "Shell".into(),
            style: Style::new().fg(theme.muted),
            hit_id: Some("@orch:shell".into()),
        },
        HitSpan {
            text: " · ".into(),
            style: Style::new().fg(theme.border),
            hit_id: None,
        },
        HitSpan {
            text: "Delete".into(),
            style: Style::new().fg(theme.danger),
            hit_id: Some("@orch:delete".into()),
        },
    ];
    let links_w = spans_width(&right_links);
    let left_budget = content_w.saturating_sub(links_w + 3).max(16);
    let name_shown = ellipsize(orch.name, left_budget.min(32));
    let cwd_room = left_budget.saturating_sub(str_width(&name_shown) + 5);
    let mut header_left = vec![HitSpan {
        text: name_shown,
        style: Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
        hit_id: Some("@orch:rename".into()),
    }];
    if cwd_room >= 8 {
        header_left.push(HitSpan {
            text: "  ·  ".into(),
            style: Style::new().fg(theme.dim),
            hit_id: None,
        });
        header_left.push(HitSpan {
            text: ellipsize(orch.cwd, cwd_room),
            style: Style::new().fg(theme.muted),
            hit_id: None,
        });
    }
    rows.push(split_row(header_left, right_links, content_w));

    // --- Row 2: Goal with persistent Run #N badge + queued backlog ---
    let run_badge = format!("Run #{}", orch.run_number.max(1));
    if let Some(goal) = orch.goal.filter(|g| !g.trim().is_empty()) {
        for (i, line) in wrap_plain(goal, content_w.max(12))
            .into_iter()
            .take(2)
            .enumerate()
        {
            let mut spans = Vec::new();
            if i == 0 {
                spans.push(HitSpan {
                    text: format!("{run_badge}  "),
                    style: Style::new()
                        .bg(theme.surface_alt)
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                    hit_id: None,
                });
            }
            spans.push(HitSpan {
                text: line,
                style: Style::new().fg(theme.text),
                hit_id: Some("@orch:goal".into()),
            });
            rows.push((spans, Some("@orch:goal".into())));
        }
    } else {
        rows.push((
            vec![HitSpan {
                text: format!("{run_badge}  + Set orchestration goal (g)"),
                style: Style::new().fg(theme.dim),
                hit_id: Some("@orch:goal".into()),
            }],
            Some("@orch:goal".into()),
        ));
    }
    if !orch.backlog.is_empty() {
        rows.push((
            vec![HitSpan {
                text: format!("Backlog ({} queued):", orch.backlog.len()),
                style: Style::new().fg(theme.info).add_modifier(Modifier::BOLD),
                hit_id: Some("@orch:start-next".into()),
            }],
            Some("@orch:start-next".into()),
        ));
        for (i, goal) in orch.backlog.iter().take(3).enumerate() {
            let edit_hit = format!("@orch:backlog-edit:{i}");
            let del_hit = format!("@orch:backlog-del:{i}");
            let main_text = format!(
                "  {}. {}",
                i + 1,
                ellipsize(goal, content_w.saturating_sub(10))
            );
            rows.push((
                vec![
                    HitSpan {
                        text: main_text,
                        style: Style::new().fg(theme.muted),
                        hit_id: Some(edit_hit),
                    },
                    HitSpan {
                        text: "  ×".into(),
                        style: Style::new().fg(theme.danger).add_modifier(Modifier::BOLD),
                        hit_id: Some(del_hit),
                    },
                ],
                None,
            ));
        }
        if orch.backlog.len() > 3 {
            rows.push((
                vec![HitSpan {
                    text: format!("  ... +{} more queued", orch.backlog.len() - 3),
                    style: Style::new().fg(theme.dim),
                    hit_id: Some("@orch:start-next".into()),
                }],
                Some("@orch:start-next".into()),
            ));
        }
    }
    rows.push(empty_row());

    // --- Row 4-5: Underline Tabs + Right-aligned Non-Zero Live Stats Strip ---
    let ov_active = orch.active_tab == OrchestrationTab::Overview;
    let cm_active = orch.active_tab == OrchestrationTab::Comms;
    let unread_comms = orch.comms.iter().filter(|m| !m.read).count();

    let ov_text = format!("Overview ({})", orch.agents.len());
    let cm_text = if !cm_active && unread_comms > 0 {
        format!("Agent Comms ({} ●)", orch.comms.len())
    } else {
        format!("Agent Comms ({})", orch.comms.len())
    };
    let ov_w = str_width(&ov_text);
    let cm_w = str_width(&cm_text);
    let tab_gap = 4usize;

    let tabs_left = vec![
        HitSpan {
            text: ov_text,
            style: if ov_active {
                Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(theme.muted)
            },
            hit_id: Some("@orch:tab:overview".into()),
        },
        HitSpan {
            text: " ".repeat(tab_gap),
            style: Style::default(),
            hit_id: None,
        },
        HitSpan {
            text: cm_text,
            style: if cm_active {
                Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
            } else if unread_comms > 0 {
                Style::new().fg(theme.info).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(theme.muted)
            },
            hit_id: Some("@orch:tab:comms".into()),
        },
    ];

    let st = &orch.stats;
    let mut stats_right: Vec<HitSpan> = Vec::new();
    let mut push_stat = |glyph: &str, text: String, color: ratatui::style::Color| {
        if !stats_right.is_empty() {
            stats_right.push(HitSpan {
                text: " · ".into(),
                style: Style::new().fg(theme.dim),
                hit_id: None,
            });
        }
        stats_right.push(HitSpan {
            text: format!("{glyph} {text}"),
            style: Style::new().fg(color),
            hit_id: None,
        });
    };
    if st.running > 0 {
        push_stat("●", format!("{} running", st.running), theme.accent);
    }
    if st.waiting > 0 {
        push_stat("●", format!("{} waiting", st.waiting), theme.warning);
    }
    if st.done > 0 {
        push_stat("●", format!("{} done", st.done), theme.success);
    }
    if st.failed > 0 {
        push_stat("●", format!("{} failed", st.failed), theme.danger);
    }
    if st.idle > 0 {
        push_stat("○", format!("{} idle", st.idle), theme.muted);
    }
    if !stats_right.is_empty() {
        stats_right.push(HitSpan {
            text: " · ".into(),
            style: Style::new().fg(theme.dim),
            hit_id: None,
        });
    }
    stats_right.push(HitSpan {
        text: format_elapsed(st.elapsed_secs),
        style: Style::new().fg(theme.dim),
        hit_id: None,
    });
    rows.push(split_row(tabs_left, stats_right, content_w));

    // Divider rule with accent underline under active tab
    let rule_spans = if ov_active {
        let u = ov_w.min(content_w);
        vec![
            HitSpan {
                text: "─".repeat(u),
                style: Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                hit_id: None,
            },
            HitSpan {
                text: "─".repeat(content_w.saturating_sub(u)),
                style: Style::new().fg(theme.border),
                hit_id: None,
            },
        ]
    } else {
        let pre = (ov_w + tab_gap).min(content_w);
        let u = cm_w.min(content_w.saturating_sub(pre));
        let post = content_w.saturating_sub(pre + u);
        vec![
            HitSpan {
                text: "─".repeat(pre),
                style: Style::new().fg(theme.border),
                hit_id: None,
            },
            HitSpan {
                text: "─".repeat(u),
                style: Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                hit_id: None,
            },
            HitSpan {
                text: "─".repeat(post),
                style: Style::new().fg(theme.border),
                hit_id: None,
            },
        ]
    };
    rows.push((rule_spans, None));

    if cm_active {
        return Some(render_orchestration_comms_tab(
            buf,
            area,
            orch,
            rows,
            center_hits,
            theme,
        ));
    }

    // Compact status strip with quick actions for a finished/stopped/failed run.
    if orch.run_completed || orch.run_stopped || orch.run_failed {
        let button_style = Style::new()
            .bg(theme.surface_alt)
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD);
        let (status_text, status_color) = if orch.run_failed {
            (
                format!(" Run #{} failed ", orch.run_number.max(1)),
                theme.danger,
            )
        } else if orch.run_stopped {
            (
                format!(" Run #{} stopped ", orch.run_number.max(1)),
                theme.warning,
            )
        } else {
            (
                format!(" Run #{} complete ", orch.run_number.max(1)),
                theme.success,
            )
        };
        let mut banner = vec![
            HitSpan {
                text: status_text,
                style: Style::new()
                    .bg(theme.surface_alt)
                    .fg(status_color)
                    .add_modifier(Modifier::BOLD),
                hit_id: None,
            },
            HitSpan {
                text: "   ".into(),
                style: Style::default(),
                hit_id: None,
            },
            HitSpan {
                text: "[ Follow-up ]".into(),
                style: button_style,
                hit_id: Some("@orch:followup".into()),
            },
            HitSpan {
                text: "  ".into(),
                style: Style::default(),
                hit_id: None,
            },
        ];
        if !orch.backlog.is_empty() {
            banner.push(HitSpan {
                text: "[ Start Next ]".into(),
                style: Style::new()
                    .bg(theme.accent)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD),
                hit_id: Some("@orch:start-next".into()),
            });
        } else {
            banner.push(HitSpan {
                text: "[ + Next Goal ]".into(),
                style: Style::new()
                    .bg(theme.surface_alt)
                    .fg(theme.info)
                    .add_modifier(Modifier::BOLD),
                hit_id: Some("@orch:next-goal".into()),
            });
        }
        rows.push((banner, None));
        rows.push(empty_row());
    }

    // --- Row 6: Action Bar (Primary CTA + Batch controls left, secondary counters right) ---
    let has_running = st.running + st.waiting > 0;
    let lead_mode = orch.mode == konsol_core::OrchestrationMode::LeadDriven;
    let action_left = vec![
        HitSpan {
            text: format!(" Style: {} ", orch.mode.label()),
            style: Style::new()
                .bg(theme.surface_alt)
                .fg(if lead_mode { theme.info } else { theme.muted })
                .add_modifier(Modifier::BOLD),
            hit_id: Some("@orch:mode".into()),
        },
        HitSpan {
            text: "   ".into(),
            style: Style::default(),
            hit_id: None,
        },
        HitSpan {
            text: " + Add Agent ".into(),
            style: Style::new()
                .bg(theme.accent)
                .fg(theme.terminal_bg)
                .add_modifier(Modifier::BOLD),
            hit_id: Some("@orch:add-agent".into()),
        },
        HitSpan {
            text: "   ".into(),
            style: Style::default(),
            hit_id: None,
        },
        HitSpan {
            text: if lead_mode {
                " Start Lead "
            } else {
                " Start All "
            }
            .into(),
            style: Style::new()
                .bg(theme.surface_alt)
                .fg(theme.success)
                .add_modifier(Modifier::BOLD),
            hit_id: Some("@orch:start-all".into()),
        },
        HitSpan {
            text: "  ".into(),
            style: Style::default(),
            hit_id: None,
        },
        HitSpan {
            text: " Stop All ".into(),
            style: if has_running {
                Style::new()
                    .bg(theme.surface_alt)
                    .fg(theme.danger)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.dim)
            },
            hit_id: Some("@orch:stop-all".into()),
        },
        HitSpan {
            text: "  ".into(),
            style: Style::default(),
            hit_id: None,
        },
        HitSpan {
            text: " + Next Goal ".into(),
            style: Style::new()
                .bg(theme.surface_alt)
                .fg(theme.info)
                .add_modifier(Modifier::BOLD),
            hit_id: Some("@orch:next-goal".into()),
        },
    ];
    let mut action_left = action_left;
    if !orch.backlog.is_empty() {
        action_left.push(HitSpan {
            text: "  ".into(),
            style: Style::default(),
            hit_id: None,
        });
        action_left.push(HitSpan {
            text: " Start Next ".into(),
            style: Style::new()
                .bg(theme.accent)
                .fg(theme.terminal_bg)
                .add_modifier(Modifier::BOLD),
            hit_id: Some("@orch:start-next".into()),
        });
    }
    let mut secondary_right: Vec<HitSpan> = Vec::new();
    let mut push_sec = |text: String, color: ratatui::style::Color| {
        if !secondary_right.is_empty() {
            secondary_right.push(HitSpan {
                text: " · ".into(),
                style: Style::new().fg(theme.border),
                hit_id: None,
            });
        }
        secondary_right.push(HitSpan {
            text,
            style: Style::new().fg(color),
            hit_id: None,
        });
    };
    if st.worktrees > 0 {
        push_sec(
            format!(
                "{} worktree{}",
                st.worktrees,
                if st.worktrees == 1 { "" } else { "s" }
            ),
            theme.dim,
        );
    }
    if st.total_bytes > 0 {
        push_sec(format_bytes(st.total_bytes), theme.dim);
    }
    if st.pending_approvals > 0 {
        push_sec(format!("{} appr", st.pending_approvals), theme.warning);
    }
    if st.verified_total > 0 {
        push_sec(
            format!("{}/{} verified", st.verified_passed, st.verified_total),
            theme.success,
        );
    }
    rows.push(split_row(action_left, secondary_right, content_w));
    rows.push(empty_row());

    // --- Column Layout for Agent Table ---
    // Fixed overhead: marker(2) + dot(2) + agent(agent_w) + gaps + effort(effort_w) + wt(wt_w) + mode(mode_w) + color(color_w) + action(act_w) + remove(3)
    let compact = content_w < 88;
    let agent_w: usize = if compact { 9 } else { 12 };
    let effort_w: usize = 8;
    let wt_w: usize = if compact { 7 } else { 9 };
    let mode_w: usize = 5;
    let color_w: usize = if compact { 7 } else { 9 };
    let act_w: usize = 7;
    let rm_w: usize = 3;
    // 8 gaps of 1 space between columns + 4 leading cols ("▸ ● ")
    let fixed_used = 4 + agent_w + effort_w + wt_w + mode_w + color_w + act_w + rm_w + 8;
    let flex = content_w.saturating_sub(fixed_used).max(16);
    let role_w = ((flex * 44) / 100).clamp(9, 20);
    let model_w = flex.saturating_sub(role_w).max(9);

    // Table header
    let hdr_style = Style::new().fg(theme.dim);
    rows.push((
        vec![HitSpan {
            text: format!(
                "    {} {} {} {} {} {} {}",
                fixed_col("AGENT", agent_w),
                fixed_col("ROLE", role_w),
                fixed_col("MODEL", model_w),
                fixed_col("EFFORT", effort_w),
                fixed_col("WORKTREE", wt_w),
                fixed_col("MODE", mode_w),
                fixed_col("COLOR", color_w),
            ),
            style: hdr_style,
            hit_id: None,
        }],
        None,
    ));
    rows.push(plain_row(
        "─".repeat(content_w),
        Style::new().fg(theme.border),
    ));

    let mut selected_row_range: Option<(usize, usize)> = None;
    if orch.agents.is_empty() {
        rows.push(empty_row());
        rows.push(plain_row(
            "  No agents configured yet.".into(),
            Style::new().fg(theme.muted),
        ));
        rows.push((
            vec![HitSpan {
                text: "  Click  + Add Agent  above (or press 'a') to add claude, codex, opencode, or antigravity.".into(),
                style: Style::new().fg(theme.dim),
                hit_id: Some("@orch:add-agent".into()),
            }],
            Some("@orch:add-agent".into()),
        ));
    } else {
        for card in &orch.agents {
            let card_start_row = rows.len();
            let row_bg = if card.selected {
                theme.surface
            } else {
                theme.terminal_bg
            };
            let focus_style = Style::new()
                .bg(theme.accent)
                .fg(theme.terminal_bg)
                .add_modifier(Modifier::BOLD);
            let is_field = |idx: usize| card.focused_field == Some(idx);

            let (dot, status_label, status_color) = match card.status {
                Some(s) => {
                    let g = match s {
                        konsol_core::TaskStatus::Queued => "○",
                        _ => "●",
                    };
                    (g, s.label(), theme.tone(s.tone()))
                }
                None => ("○", "configured", theme.muted),
            };
            let marker = if card.selected { "▸ " } else { "  " };
            let cell_bg = if card.selected {
                theme.surface_alt
            } else {
                row_bg
            };
            let sep = HitSpan {
                text: " ".into(),
                style: Style::new().bg(row_bg),
                hit_id: Some(format!("@oa:select:{}", card.id)),
            };

            // 0: Role
            let role_raw = if card.is_custom_role {
                format!("{} *", card.role_title)
            } else {
                card.role_title.to_string()
            };
            let role_text = fixed_col(&role_raw, role_w);
            let role_style = if is_field(0) {
                focus_style
            } else {
                Style::new()
                    .bg(cell_bg)
                    .fg(theme.tone(card.role_tone))
                    .add_modifier(Modifier::BOLD)
            };

            // 1: Model
            let model_text = fixed_col(card.model, model_w);
            let model_style = if is_field(1) {
                focus_style
            } else {
                Style::new().bg(cell_bg).fg(if card.model == "default" {
                    theme.muted
                } else {
                    theme.text
                })
            };

            // 2: Effort
            let effort_text = fixed_col(card.effort, effort_w);
            let effort_style = if is_field(2) {
                focus_style
            } else {
                Style::new().bg(cell_bg).fg(if card.effort == "default" {
                    theme.dim
                } else {
                    theme.warning
                })
            };

            // 3: Worktree
            let wt_raw = if !orch.in_git_repo {
                "n/a"
            } else if card.worktree {
                "isolated"
            } else {
                "shared"
            };
            let wt_text = fixed_col(wt_raw, wt_w);
            let wt_style = if is_field(3) {
                focus_style
            } else {
                Style::new()
                    .bg(cell_bg)
                    .fg(if card.worktree && orch.in_git_repo {
                        theme.success
                    } else {
                        theme.muted
                    })
            };

            // 4: Runtime / Mode
            let mode_text = fixed_col(card.runtime_label, mode_w);
            let mode_style = if is_field(4) {
                focus_style
            } else {
                Style::new().bg(cell_bg).fg(theme.info)
            };

            // 5: Color
            let custom_rgb = agent_color_rgb(card.color);
            let color_raw = format!("● {}", card.color.label());
            let color_text = fixed_col(&color_raw, color_w);
            let color_style = if is_field(5) {
                focus_style
            } else {
                Style::new()
                    .bg(cell_bg)
                    .fg(custom_rgb.unwrap_or(theme.muted))
                    .add_modifier(if custom_rgb.is_some() {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    })
            };

            // 6: Start / Open
            let act_raw = if card.tab_id.is_some() {
                " Open  "
            } else {
                " Start "
            };
            let act_style = if is_field(6) {
                focus_style
            } else {
                Style::new()
                    .bg(theme.surface_alt)
                    .fg(if card.tab_id.is_some() {
                        theme.info
                    } else {
                        theme.success
                    })
                    .add_modifier(Modifier::BOLD)
            };

            // 7: Remove ×
            let rm_style = if is_field(7) {
                Style::new()
                    .bg(theme.danger)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(row_bg).fg(if card.selected {
                    theme.danger
                } else {
                    theme.dim
                })
            };

            // Line 1: all 8 interactive cells, jitter-free fixed widths
            let mut line1 = vec![
                HitSpan {
                    text: marker.into(),
                    style: Style::new()
                        .bg(row_bg)
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                    hit_id: Some(format!("@oa:select:{}", card.id)),
                },
                HitSpan {
                    text: format!("{dot} "),
                    style: Style::new()
                        .bg(row_bg)
                        .fg(status_color)
                        .add_modifier(Modifier::BOLD),
                    hit_id: Some(format!("@oa:select:{}", card.id)),
                },
                HitSpan {
                    text: fixed_col(card.agent, agent_w),
                    style: Style::new()
                        .bg(row_bg)
                        .fg(custom_rgb.unwrap_or(theme.bright))
                        .add_modifier(Modifier::BOLD),
                    hit_id: Some(format!("@oa:select:{}", card.id)),
                },
                sep.clone(),
                HitSpan {
                    text: role_text,
                    style: role_style,
                    hit_id: Some(format!("@oa:role:{}", card.id)),
                },
                sep.clone(),
                HitSpan {
                    text: model_text,
                    style: model_style,
                    hit_id: Some(format!("@oa:model:{}", card.id)),
                },
                sep.clone(),
                HitSpan {
                    text: effort_text,
                    style: effort_style,
                    hit_id: Some(format!("@oa:effort:{}", card.id)),
                },
                sep.clone(),
                HitSpan {
                    text: wt_text,
                    style: wt_style,
                    hit_id: Some(format!("@oa:worktree:{}", card.id)),
                },
                sep.clone(),
                HitSpan {
                    text: mode_text,
                    style: mode_style,
                    hit_id: Some(format!("@oa:runtime:{}", card.id)),
                },
                sep.clone(),
                HitSpan {
                    text: color_text,
                    style: color_style,
                    hit_id: Some(format!("@oa:color:{}", card.id)),
                },
                sep.clone(),
                HitSpan {
                    text: act_raw.into(),
                    style: act_style,
                    hit_id: Some(format!("@oa:start:{}", card.id)),
                },
                sep.clone(),
                HitSpan {
                    text: " × ".into(),
                    style: rm_style,
                    hit_id: Some(format!("@oa:remove:{}", card.id)),
                },
            ];
            let l1_used = spans_width(&line1);
            if l1_used < content_w {
                line1.push(HitSpan {
                    text: " ".repeat(content_w - l1_used),
                    style: Style::new().bg(row_bg),
                    hit_id: Some(format!("@oa:select:{}", card.id)),
                });
            }
            rows.push((line1, Some(format!("@oa:select:{}", card.id))));

            // Line 2: read-only metadata (status · branch · bytes · note/role_preview)
            let mut meta_tail: Vec<String> = Vec::new();
            if let Some(br) = card.worktree_branch {
                meta_tail.push(format!("branch {br}"));
            }
            if card.bytes_read > 0 {
                meta_tail.push(format_bytes(card.bytes_read));
            }
            if let Some(note) = card.note {
                meta_tail.push(note.to_string());
            } else {
                meta_tail.push(card.role_preview.to_string());
            }
            let status_prefix = format!("    {status_label}");
            let tail_room = content_w.saturating_sub(str_width(&status_prefix) + 3);
            let tail_text = if tail_room > 6 {
                format!(" · {}", ellipsize(&meta_tail.join(" · "), tail_room))
            } else {
                String::new()
            };
            let mut line2 = vec![
                HitSpan {
                    text: status_prefix,
                    style: Style::new().bg(row_bg).fg(status_color),
                    hit_id: Some(format!("@oa:select:{}", card.id)),
                },
                HitSpan {
                    text: tail_text,
                    style: Style::new().bg(row_bg).fg(theme.dim),
                    hit_id: Some(format!("@oa:select:{}", card.id)),
                },
            ];
            let l2_used = spans_width(&line2);
            if l2_used < content_w {
                line2.push(HitSpan {
                    text: " ".repeat(content_w - l2_used),
                    style: Style::new().bg(row_bg),
                    hit_id: Some(format!("@oa:select:{}", card.id)),
                });
            }
            rows.push((line2, Some(format!("@oa:select:{}", card.id))));

            let card_end_row = rows.len();
            if card.selected {
                selected_row_range = Some((card_start_row, card_end_row));
            }
        }
    }

    // --- Lead-driven delegated tasks (children spawned dynamically via delegate_task) ---
    if !orch.delegated.is_empty() || lead_mode {
        rows.push(empty_row());
        if orch.delegated.is_empty() {
            rows.push(plain_row(
                "  Delegated tasks: none yet — Start Lead opens the Lead chat; children spawned with delegate_task appear here live.".into(),
                Style::new().fg(theme.dim),
            ));
        } else {
            rows.push(plain_row(
                format!("  Delegated by Lead ({})", orch.delegated.len()),
                Style::new().fg(theme.info).add_modifier(Modifier::BOLD),
            ));
            for d in &orch.delegated {
                let color = theme.tone(d.status.tone());
                let indent = "  ".repeat(d.depth + 1);
                let hit = format!("@orch:task:{}", d.task_id);
                let title_room = 34usize;
                let mut meta_parts: Vec<String> = Vec::new();
                if let Some(agent) = d.agent {
                    meta_parts.push(agent.to_string());
                }
                if let Some(role) = d.role {
                    meta_parts.push(role.to_string());
                }
                meta_parts.push(d.status.label().to_string());
                if let Some(branch) = d.branch {
                    meta_parts.push(format!("branch {branch}"));
                }
                if let Some(note) = d.note {
                    meta_parts.push(note.to_string());
                }
                let meta_room = content_w
                    .saturating_sub(str_width(&indent) + title_room + 4)
                    .max(8);
                let spans = vec![
                    HitSpan {
                        text: format!("{indent}{} ", d.status.glyph()),
                        style: Style::new().fg(color).add_modifier(Modifier::BOLD),
                        hit_id: Some(hit.clone()),
                    },
                    HitSpan {
                        text: format!("{}  ", ellipsize(d.title, title_room)),
                        style: Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                        hit_id: Some(hit.clone()),
                    },
                    HitSpan {
                        text: ellipsize(&meta_parts.join(" · "), meta_room),
                        style: Style::new().fg(theme.muted),
                        hit_id: Some(hit.clone()),
                    },
                ];
                rows.push((spans, Some(hit)));
            }
        }
    }

    // Reserve 1 docked bottom row for the subtle shortcut legend.
    let legend_h = usize::from(area.height >= 10);
    let view_h = (area.height as usize).saturating_sub(legend_h);
    let max_scroll = rows.len().saturating_sub(view_h);
    let mut scroll = orch.scroll.min(max_scroll);
    if let Some((start_r, end_r)) = selected_row_range {
        if start_r < scroll {
            scroll = start_r;
        } else if end_r > scroll + view_h {
            scroll = end_r.saturating_sub(view_h).min(max_scroll);
        }
    }
    let right = area.right().saturating_sub(1);
    for (vi, (spans, fallback_hit)) in rows.into_iter().skip(scroll).take(view_h).enumerate() {
        let y = area.y + vi as u16;
        let mut x = pad_x;
        for hs in spans {
            if x >= right {
                break;
            }
            let w = str_width(&hs.text) as u16;
            let draw_w = w.min(right.saturating_sub(x));
            if draw_w == 0 {
                continue;
            }
            let line = Line::from(Span::styled(hs.text, hs.style));
            buf.set_line(x, y, &line, draw_w);
            if let Some(hit_id) = hs.hit_id {
                center_hits.push((Rect::new(x, y, draw_w, 1), hit_id));
            }
            x = x.saturating_add(draw_w);
        }
        if let Some(fb) = fallback_hit
            && x < right
        {
            center_hits.push((Rect::new(x, y, right - x, 1), fb));
        }
    }

    if legend_h == 1 {
        let ly = area.bottom().saturating_sub(1);
        let legend = ellipsize(
            "↑↓ agent · ←→/Tab field · Enter edit/open · p color · a add · s/S start/stop · t style · n rename · C comms",
            content_w,
        );
        buf.set_line(
            pad_x,
            ly,
            &Line::from(Span::styled(legend, Style::new().fg(theme.dim))),
            content_w as u16,
        );
    }
    Some(ScrollArea {
        rect: Rect::new(area.x, area.y, area.width, view_h as u16),
        top: scroll,
        max_top: max_scroll,
    })
}

/// Buttons of the folder picker with their click tokens. "Choose" names the
/// folder it takes: the open one, not the highlighted row.
fn folder_picker_buttons(current_dir: &str) -> [(String, &'static str); 4] {
    let name = match current_dir.trim_end_matches('/').rsplit('/').next() {
        Some(name) if !name.is_empty() => name,
        _ => "/",
    };
    [
        (" Open ↵ ".into(), "@fp:go"),
        (
            format!(" ✓ Choose \"{}\" ", ellipsize(name, 22)),
            "@fp:choose",
        ),
        (" + New Folder ".into(), "@fp:mkdir"),
        (" Cancel ".into(), "@fp:cancel"),
    ]
}

/// Clean Agent Communication UI rendered when the Orchestration's `Comms` tab is
/// active: single-line team/filter strip, per-agent bordered message boxes, and
/// a compact 3-line framed composer with target embedded in the top border.
fn render_orchestration_comms_tab(
    buf: &mut Buffer,
    area: Rect,
    orch: &OrchestrationView<'_>,
    mut rows: Vec<(Vec<HitSpan>, Option<String>)>,
    center_hits: &mut Vec<(Rect, String)>,
    theme: &Theme,
) -> ScrollArea {
    let pad_x = area.x + 1;
    let content_w = area.width.saturating_sub(2) as usize;
    let composer_h: u16 = if area.height >= 10 { 3 } else { 0 };
    let feed_h = area.height.saturating_sub(composer_h) as usize;
    // Disambiguate duplicate CLI names (e.g. several `claude` children) with
    // their stable target index suffix.
    let short_labels: Vec<String> = {
        let bases: Vec<&str> = orch
            .comms_agents
            .iter()
            .map(|a| a.label.split(" · ").next().unwrap_or(&a.label))
            .collect();
        bases
            .iter()
            .enumerate()
            .map(|(i, base)| {
                if bases.iter().filter(|other| *other == base).count() > 1 {
                    format!("{base}#{}", orch.comms_agents[i].target_index)
                } else {
                    (*base).to_string()
                }
            })
            .collect()
    };

    // --- Single merged row: Team recipients (left) + All / Direct / Broadcast filter (right) ---
    let mut team_left: Vec<HitSpan> = vec![HitSpan {
        text: "To: ".into(),
        style: Style::new().fg(theme.muted),
        hit_id: None,
    }];
    let all_selected = !orch.comms_agents.iter().any(|a| a.is_selected_target);
    team_left.push(HitSpan {
        text: " All ".into(),
        style: if all_selected {
            Style::new()
                .bg(theme.accent)
                .fg(theme.terminal_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.muted)
        },
        hit_id: Some("@orch:comms:target:0".into()),
    });
    for (ag_i, ag) in orch.comms_agents.iter().enumerate() {
        team_left.push(HitSpan {
            text: "  ".into(),
            style: Style::default(),
            hit_id: None,
        });
        let dot = if ag.running { "●" } else { "○" };
        let short_name = short_labels[ag_i].as_str();
        let pill_fg = agent_color_rgb(ag.color).unwrap_or_else(|| theme.tone(ag.tone));
        team_left.push(HitSpan {
            text: format!(" {dot} {short_name} "),
            style: if ag.is_selected_target {
                Style::new()
                    .bg(pill_fg)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(pill_fg)
            },
            hit_id: Some(format!("@orch:comms:target:{}", ag.target_index)),
        });
    }

    let total_all = orch.comms.len();
    let total_bc = orch.comms.iter().filter(|m| m.is_broadcast).count();
    let total_direct = total_all.saturating_sub(total_bc);
    let filt_style = |active: bool| {
        if active {
            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.dim)
        }
    };
    let filter_right = vec![
        HitSpan {
            text: format!("All ({total_all})"),
            style: filt_style(orch.comms_filter == CommsFilter::All),
            hit_id: Some("@orch:comms:filter:all".into()),
        },
        HitSpan {
            text: " · ".into(),
            style: Style::new().fg(theme.border),
            hit_id: None,
        },
        HitSpan {
            text: format!("Direct ({total_direct})"),
            style: filt_style(orch.comms_filter == CommsFilter::Direct),
            hit_id: Some("@orch:comms:filter:direct".into()),
        },
        HitSpan {
            text: " · ".into(),
            style: Style::new().fg(theme.border),
            hit_id: None,
        },
        HitSpan {
            text: format!("Broadcast ({total_bc})"),
            style: filt_style(orch.comms_filter == CommsFilter::Broadcast),
            hit_id: Some("@orch:comms:filter:broadcast".into()),
        },
    ];
    rows.push(split_row(team_left, filter_right, content_w));
    // Live per-agent status strip: the latest tracked task state for each
    // roster member / delegated child, right inside Agent Comms.
    if !orch.comms_agents.is_empty() {
        let mut status_row: Vec<HitSpan> = vec![HitSpan {
            text: "  Status: ".into(),
            style: Style::new().fg(theme.dim),
            hit_id: None,
        }];
        for (si, ag) in orch.comms_agents.iter().enumerate() {
            if si > 0 {
                status_row.push(HitSpan {
                    text: "  ·  ".into(),
                    style: Style::new().fg(theme.border),
                    hit_id: None,
                });
            }
            let short_name = short_labels[si].as_str();
            let (glyph, status_text, status_color) = match ag.status {
                Some(st) => (
                    st.glyph().to_string(),
                    st.label().to_string(),
                    theme.tone(st.tone()),
                ),
                None => ("○".to_string(), "not started".to_string(), theme.dim),
            };
            status_row.push(HitSpan {
                text: format!("{glyph} {short_name} "),
                style: Style::new().fg(agent_color_rgb(ag.color).unwrap_or(theme.bright)),
                hit_id: Some(format!("@orch:comms:target:{}", ag.target_index)),
            });
            status_row.push(HitSpan {
                text: status_text,
                style: Style::new().fg(status_color),
                hit_id: Some(format!("@orch:comms:target:{}", ag.target_index)),
            });
        }
        rows.push((status_row, None));
    }
    rows.push((
        vec![HitSpan {
            text: "─".repeat(content_w),
            style: Style::new().fg(theme.border),
            hit_id: None,
        }],
        None,
    ));

    let filtered_msgs: Vec<&CommsMessageView> = orch
        .comms
        .iter()
        .filter(|m| match orch.comms_filter {
            CommsFilter::All => true,
            CommsFilter::Direct => !m.is_broadcast,
            CommsFilter::Broadcast => m.is_broadcast,
        })
        .collect();

    if filtered_msgs.is_empty() {
        let empty_title = if orch.comms.is_empty() {
            "No inter-agent messages yet."
        } else {
            "No messages match this filter."
        };
        let empty_hint = if orch.comms.is_empty() {
            "Agents communicate via Konsol MCP (message_send / task_complete), or press 'i' below to message the team."
        } else {
            "Press 'f' or click All above to view every message."
        };
        rows.push((Vec::new(), None));
        rows.push((
            vec![HitSpan {
                text: format!("  {empty_title}"),
                style: Style::new().fg(theme.muted).add_modifier(Modifier::BOLD),
                hit_id: None,
            }],
            None,
        ));
        for line in wrap_plain(empty_hint, content_w.saturating_sub(4).max(16)) {
            rows.push((
                vec![HitSpan {
                    text: format!("  {line}"),
                    style: Style::new().fg(theme.dim),
                    hit_id: None,
                }],
                None,
            ));
        }
    } else {
        for (mi, msg) in filtered_msgs.iter().enumerate() {
            if mi > 0 {
                rows.push((Vec::new(), None));
            }
            let from_custom = agent_color_rgb(msg.from_color);
            let to_custom = agent_color_rgb(msg.to_color);
            let from_fg = from_custom.unwrap_or_else(|| theme.tone(msg.from_tone));
            let to_fg = to_custom.unwrap_or_else(|| theme.tone(msg.to_tone));
            let accent_color = if let Some(c) = from_custom {
                c
            } else if msg.is_from_user {
                theme.accent
            } else if msg.is_result {
                theme.success
            } else if msg.is_broadcast {
                theme.purple
            } else {
                theme.tone(msg.from_tone)
            };
            let body_fg = from_custom.unwrap_or(theme.terminal_fg);
            let tag = if msg.is_result {
                Some(("handoff", theme.success))
            } else if msg.is_broadcast {
                Some(("broadcast", theme.purple))
            } else if !msg.read {
                Some(("live", theme.accent))
            } else {
                None
            };
            // Each agent message lives in its own bordered box so senders are
            // easy to distinguish visually: ╭─ HH:MM:SS  from ▸ to  ·  tag ─╮
            let box_w = content_w.max(8);
            let inner_w = box_w.saturating_sub(4).max(4);
            let mut hdr = vec![
                HitSpan {
                    text: "╭─ ".into(),
                    style: Style::new().fg(accent_color),
                    hit_id: None,
                },
                HitSpan {
                    text: format!("{}  ", msg.at),
                    style: Style::new().fg(theme.dim),
                    hit_id: None,
                },
                HitSpan {
                    text: msg.from_label.clone(),
                    style: Style::new().fg(from_fg).add_modifier(Modifier::BOLD),
                    hit_id: None,
                },
                HitSpan {
                    text: " ▸ ".into(),
                    style: Style::new().fg(theme.dim),
                    hit_id: None,
                },
                HitSpan {
                    text: msg.to_label.clone(),
                    style: Style::new().fg(to_fg).add_modifier(Modifier::BOLD),
                    hit_id: None,
                },
            ];
            if let Some((label, color)) = tag {
                hdr.push(HitSpan {
                    text: "  ·  ".into(),
                    style: Style::new().fg(theme.dim),
                    hit_id: None,
                });
                hdr.push(HitSpan {
                    text: label.into(),
                    style: Style::new().fg(color),
                    hit_id: None,
                });
            }
            let used_w: usize = hdr.iter().map(|h| str_width(&h.text)).sum();
            let closing_w = box_w.saturating_sub(used_w);
            if closing_w >= 1 {
                if closing_w > 1 {
                    hdr.push(HitSpan {
                        text: "─".repeat(closing_w - 1),
                        style: Style::new().fg(accent_color),
                        hit_id: None,
                    });
                }
                hdr.push(HitSpan {
                    text: "╮".into(),
                    style: Style::new().fg(accent_color),
                    hit_id: None,
                });
            }
            rows.push((hdr, None));
            for raw_para in msg.text.lines() {
                if raw_para.trim().is_empty() {
                    rows.push((
                        vec![
                            HitSpan {
                                text: "│ ".into(),
                                style: Style::new().fg(accent_color),
                                hit_id: None,
                            },
                            HitSpan {
                                text: " ".repeat(inner_w),
                                style: Style::default(),
                                hit_id: None,
                            },
                            HitSpan {
                                text: " │".into(),
                                style: Style::new().fg(accent_color),
                                hit_id: None,
                            },
                        ],
                        None,
                    ));
                    continue;
                }
                for line in wrap_plain(raw_para, inner_w) {
                    let pad = inner_w.saturating_sub(str_width(&line));
                    rows.push((
                        vec![
                            HitSpan {
                                text: "│ ".into(),
                                style: Style::new().fg(accent_color),
                                hit_id: None,
                            },
                            HitSpan {
                                text: line,
                                style: Style::new().fg(body_fg),
                                hit_id: None,
                            },
                            HitSpan {
                                text: " ".repeat(pad),
                                style: Style::default(),
                                hit_id: None,
                            },
                            HitSpan {
                                text: " │".into(),
                                style: Style::new().fg(accent_color),
                                hit_id: None,
                            },
                        ],
                        None,
                    ));
                }
            }
            let mut bottom = vec![HitSpan {
                text: "╰".into(),
                style: Style::new().fg(accent_color),
                hit_id: None,
            }];
            if box_w > 2 {
                bottom.push(HitSpan {
                    text: "─".repeat(box_w - 2),
                    style: Style::new().fg(accent_color),
                    hit_id: None,
                });
            }
            bottom.push(HitSpan {
                text: "╯".into(),
                style: Style::new().fg(accent_color),
                hit_id: None,
            });
            rows.push((bottom, None));
        }
    }

    let max_scroll = rows.len().saturating_sub(feed_h);
    let start_row = max_scroll.saturating_sub(orch.scroll.min(max_scroll));
    let scroll_area = ScrollArea {
        rect: Rect::new(area.x, area.y, area.width, feed_h as u16),
        top: start_row,
        max_top: max_scroll,
    };
    let right = area.right().saturating_sub(1);
    for (vi, (spans, fallback_hit)) in rows.into_iter().skip(start_row).take(feed_h).enumerate() {
        let y = area.y + vi as u16;
        let mut x = pad_x;
        for hs in spans {
            if x >= right {
                break;
            }
            let w = str_width(&hs.text) as u16;
            let draw_w = w.min(right.saturating_sub(x));
            if draw_w == 0 {
                continue;
            }
            let line = Line::from(Span::styled(hs.text, hs.style));
            buf.set_line(x, y, &line, draw_w);
            if let Some(hit_id) = hs.hit_id {
                center_hits.push((Rect::new(x, y, draw_w, 1), hit_id));
            }
            x = x.saturating_add(draw_w);
        }
        if let Some(fb) = fallback_hit
            && x < right
        {
            center_hits.push((Rect::new(x, y, right - x, 1), fb));
        }
    }

    // --- Compact 3-Line Framed Composer (target embedded in top border) ---
    if composer_h >= 3 {
        let top_y = area.y + feed_h as u16;
        let input_y = top_y + 1;
        let bot_y = top_y + 2;
        // Writing to everyone looks different from writing to one agent.
        let to_all = orch.comms_target == 0;
        let target_color = if to_all { theme.purple } else { theme.accent };
        let border_color = if orch.comms_composing {
            target_color
        } else {
            theme.border
        };
        let box_inner = content_w.saturating_sub(2);
        let title_label = format!(" To: {} (Tab to cycle) ", orch.comms_target_label);
        // Lead / All switch at the right end of the top border.
        let switch: Vec<(String, usize, bool, Color)> = match orch.comms_lead {
            Some(lead) if box_inner >= 48 => vec![
                (
                    " ★ Lead ".into(),
                    lead,
                    orch.comms_target == lead,
                    theme.accent,
                ),
                (
                    format!(" All ({}) ", orch.comms_agents.len()),
                    0,
                    to_all,
                    theme.purple,
                ),
            ],
            _ => Vec::new(),
        };
        // One space on both sides of and between the options, one rule after.
        let switch_w = if switch.is_empty() {
            0
        } else {
            switch.iter().map(|s| str_width(&s.0) + 1).sum::<usize>() + 2
        };
        let title_shown = ellipsize(&title_label, box_inner.saturating_sub(3 + switch_w));
        let title_w = str_width(&title_shown);
        let rem_rule = box_inner.saturating_sub(1 + title_w);
        let top_line = Line::from(vec![
            Span::styled("╭─", Style::new().fg(border_color)),
            Span::styled(
                title_shown,
                Style::new()
                    .fg(if orch.comms_composing {
                        target_color
                    } else {
                        theme.muted
                    })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{}╮", "─".repeat(rem_rule)),
                Style::new().fg(border_color),
            ),
        ]);
        buf.set_line(pad_x, top_y, &top_line, content_w as u16);
        center_hits.push((
            Rect::new(pad_x + 2, top_y, title_w.min(content_w) as u16, 1),
            "@orch:comms:target".into(),
        ));
        if !switch.is_empty() {
            let mut x = pad_x + (1 + box_inner - switch_w) as u16;
            buf.set_string(x, top_y, " ", Style::default());
            x += 1;
            for (label, target, active, color) in &switch {
                let w = str_width(label) as u16;
                let style = if *active {
                    Style::new()
                        .bg(*color)
                        .fg(theme.terminal_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new().bg(theme.surface_alt).fg(theme.muted)
                };
                buf.set_string(x, top_y, label, style);
                buf.set_string(x + w, top_y, " ", Style::default());
                center_hits.push((
                    Rect::new(x, top_y, w, 1),
                    format!("@orch:comms:target:{target}"),
                ));
                x += w + 1;
            }
        }
        buf.set_line(
            pad_x,
            bot_y,
            &Line::from(Span::styled(
                format!("╰{}╯", "─".repeat(box_inner)),
                Style::new().fg(border_color),
            )),
            content_w as u16,
        );

        let send_label = " Send ";
        let send_w = str_width(send_label) as u16;
        let send_x = pad_x + content_w.saturating_sub(1 + send_w as usize + 1) as u16;
        let input_max_w = send_x.saturating_sub(pad_x + 2);
        let input_rect = Rect::new(pad_x + 1, input_y, content_w.saturating_sub(2) as u16, 1);
        buf.set_style(
            input_rect,
            Style::new().bg(if orch.comms_composing {
                theme.surface_alt
            } else {
                theme.terminal_bg
            }),
        );
        buf.set_line(
            pad_x,
            input_y,
            &Line::from(Span::styled("│", Style::new().fg(border_color))),
            1,
        );
        let prompt_line = if orch.comms_composing {
            let max_chars = input_max_w.saturating_sub(3) as usize;
            let mut spans = vec![Span::styled(
                " > ",
                Style::new().fg(target_color).add_modifier(Modifier::BOLD),
            )];
            spans.extend(input_spans(
                orch.comms_input,
                orch.comms_cursor,
                max_chars,
                Style::new().fg(theme.bright),
                input_cursor_style(theme),
                Style::new().fg(theme.dim),
            ));
            Line::from(spans)
        } else {
            Line::from(vec![
                Span::styled(" > ", Style::new().fg(theme.muted)),
                Span::styled(
                    if to_all {
                        "Press 'i' or click to message everyone…".to_string()
                    } else if orch.comms_lead == Some(orch.comms_target) {
                        "Press 'i' or click to message the lead agent…".to_string()
                    } else {
                        format!("Press 'i' or click to message {}…", orch.comms_target_label)
                    },
                    Style::new().fg(theme.dim),
                ),
            ])
        };
        buf.set_line(pad_x + 1, input_y, &prompt_line, input_max_w);
        center_hits.push((
            Rect::new(pad_x + 1, input_y, input_max_w, 1),
            "@orch:comms:compose".into(),
        ));
        if send_x > pad_x + 4 {
            let can_send = !orch.comms_input.trim().is_empty();
            buf.set_line(
                send_x,
                input_y,
                &Line::from(Span::styled(
                    send_label,
                    if can_send {
                        Style::new()
                            .bg(theme.accent)
                            .fg(theme.terminal_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().bg(theme.surface_alt).fg(theme.dim)
                    },
                )),
                send_w,
            );
            center_hits.push((
                Rect::new(send_x, input_y, send_w, 1),
                "@orch:comms:send".into(),
            ));
        }
        buf.set_line(
            pad_x + content_w.saturating_sub(1) as u16,
            input_y,
            &Line::from(Span::styled("│", Style::new().fg(border_color))),
            1,
        );
    }
    scroll_area
}

/// Up to 5 wrapped summary lines shown in the Next Goal mode chooser.
fn orch_summary_preview_lines(summary: &str) -> Vec<String> {
    let mut lines: Vec<String> = wrap_plain(summary.trim(), 68).into_iter().take(5).collect();
    if lines.is_empty() {
        lines.push("(no previous results yet)".to_string());
    }
    lines
}

fn dialog_body_lines(body: &str) -> Vec<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    wrap_plain(trimmed, 72).into_iter().take(8).collect()
}

fn modal_padded_width(width_pref: u16, area_width: u16) -> u16 {
    let w = width_pref
        .min(area_width.saturating_sub(4))
        .max(30)
        .min(area_width.max(1));
    w.saturating_sub(4)
}

fn focus_follow_scroll(
    requested: u16,
    focus_start: u16,
    focus_end: u16,
    max_scroll: u16,
    view_h: u16,
) -> u16 {
    if view_h == 0 || max_scroll == 0 {
        return 0;
    }
    // Keep the whole focused block [focus_start, focus_end] visible if it fits;
    // otherwise align the block's first row at the top.
    let lower = focus_end
        .saturating_sub(view_h.saturating_sub(1))
        .min(max_scroll);
    let upper = focus_start.min(max_scroll);
    let (lo, hi) = if lower <= upper {
        (lower, upper)
    } else {
        (upper, upper)
    };
    requested.clamp(lo, hi)
}

fn settings_selected_row(selected: usize, preset_count: usize) -> u16 {
    let row = match selected.saturating_sub(preset_count) {
        // Colors, auto mode, system stats and usage button.
        0..=6 => 3 + selected,
        // Blank line and heading, then MCP toggle and port.
        7 | 8 => 5 + selected,
        // Blank line, then plugins.
        9 => 6 + selected,
        // Blank line and heading, then one row per switch.
        _ => 8 + selected,
    };
    row as u16
}

fn task_manager_title_width(avail_width: u16) -> usize {
    // marker(2) + gaps(3) + status(9) + cpu(5) + ram(7) + stop(6) = 32
    (avail_width as usize).saturating_sub(32).min(48)
}

enum TaskManagerEntry {
    SectionHeader(String),
    ColumnHeader(&'static str),
    Empty(&'static str),
    Blank,
    AgentRow { idx: usize, selected: bool },
    SpawnedRow { idx: usize, selected: bool },
}

const TASK_MANAGER_MAX_BODY: usize = 16;

fn task_manager_layout(view: &TaskManagerView) -> (Vec<TaskManagerEntry>, usize, usize) {
    let total = view.rows.len() + view.spawned.len();
    let sel = if total > 0 {
        Some(view.selected.min(total - 1))
    } else {
        None
    };
    let mut entries = Vec::new();
    let mut selected_line: Option<usize> = None;

    entries.push(TaskManagerEntry::SectionHeader(format!(
        "Agent Tasks ({})",
        view.rows.len()
    )));
    if view.rows.is_empty() {
        entries.push(TaskManagerEntry::Empty("  No active agent tasks."));
    } else {
        entries.push(TaskManagerEntry::ColumnHeader("TASK"));
        for idx in 0..view.rows.len() {
            let is_sel = sel == Some(idx);
            if is_sel {
                selected_line = Some(entries.len());
            }
            entries.push(TaskManagerEntry::AgentRow {
                idx,
                selected: is_sel,
            });
        }
    }

    entries.push(TaskManagerEntry::Blank);
    entries.push(TaskManagerEntry::SectionHeader(format!(
        "Agent-Started Tasks ({})",
        view.spawned.len()
    )));
    if view.spawned.is_empty() {
        entries.push(TaskManagerEntry::Empty(
            "  No agent-started servers or ports (e.g. localhost:3000).",
        ));
    } else {
        entries.push(TaskManagerEntry::ColumnHeader("ENDPOINT / SERVICE"));
        for idx in 0..view.spawned.len() {
            let is_sel = sel == Some(view.rows.len() + idx);
            if is_sel {
                selected_line = Some(entries.len());
            }
            entries.push(TaskManagerEntry::SpawnedRow {
                idx,
                selected: is_sel,
            });
        }
    }

    let len = entries.len();
    if len <= TASK_MANAGER_MAX_BODY {
        return (entries, 0, len);
    }
    let focus = selected_line.unwrap_or(0);
    let win_start = if focus >= TASK_MANAGER_MAX_BODY {
        (focus + 1 - TASK_MANAGER_MAX_BODY).min(len.saturating_sub(TASK_MANAGER_MAX_BODY))
    } else {
        0
    };
    let win_end = (win_start + TASK_MANAGER_MAX_BODY).min(len);
    (entries, win_start, win_end)
}

/// Red, green and blue of any terminal color; the first 16 as in xterm.
pub(crate) fn color_rgb(color: Color, default: (u8, u8, u8)) -> (u8, u8, u8) {
    let index = match color {
        Color::Rgb(r, g, b) => return (r, g, b),
        Color::Reset => return default,
        Color::Indexed(i) => i,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
    };
    match index {
        7 => (229, 229, 229),
        8 => (127, 127, 127),
        0..=15 => {
            let on = if index < 8 { 205 } else { 255 };
            let part = |bit: u8| if index & bit != 0 { on } else { 0 };
            (part(1), part(2), part(4))
        }
        16..=231 => {
            let part = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
            let i = index - 16;
            (part(i / 36), part(i / 6 % 6), part(i % 6))
        }
        _ => {
            let gray = 8 + 10 * (index - 232);
            (gray, gray, gray)
        }
    }
}

/// Lay a dark filter over what is already drawn in `area`.
fn darken(buf: &mut Buffer, area: Rect, theme: &Theme) {
    let shade = |color: Color, default: Color| {
        let (r, g, b) = color_rgb(color, color_rgb(default, (0, 0, 0)));
        let part = |v: u8| (u16::from(v) * 45 / 100) as u8;
        Color::Rgb(part(r), part(g), part(b))
    };
    let area = area.intersection(buf.area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buf[(x, y)];
            cell.fg = shade(cell.fg, theme.text);
            cell.bg = shade(cell.bg, theme.bg);
        }
    }
}

fn render_overlay(
    frame: &mut Frame,
    overlay: &OverlayModel<'_>,
    overlay_scroll: u16,
    overlay_follow_focus: bool,
    theme: &Theme,
    area: Rect,
) -> Vec<(Rect, String)> {
    let (title, width_pref, body): (&str, u16, Vec<Line<'static>>) = match overlay {
        OverlayModel::Palette(view) => {
            let (width, lines) = view.lines(theme);
            (view.title, width, lines)
        }
        OverlayModel::Color(view) => {
            let (width, lines) = view.lines(theme);
            ("Choose a color", width, lines)
        }
        OverlayModel::Form(view) => {
            let (width, lines) = view.lines(theme);
            (view.title, width, lines)
        }
        OverlayModel::Help => ("Help & keybindings", 72, help_lines(theme, 68)),
        OverlayModel::AgentPicker { selected, items } => {
            let mut lines = Vec::new();
            for (i, item) in items.iter().enumerate() {
                let is_sel = i == *selected;
                let marker = if is_sel { "▸ " } else { "  " };
                let name = format!("{marker}{}", item.name);
                let name = format!("{name:<16}");
                let cmd = format!("{:<18}", ellipsize(item.command, 18));
                let mut spans = vec![
                    Span::styled(
                        name,
                        if is_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(theme.text).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(format!("{cmd} "), Style::new().fg(theme.info)),
                    Span::styled(item.description.to_string(), Style::new().fg(theme.muted)),
                ];
                if !item.available {
                    spans.push(Span::styled(
                        " (not found)".to_string(),
                        Style::new().fg(theme.warning),
                    ));
                }
                lines.push(Line::from(spans));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "↑↓ choose · Enter open · Esc cancel",
                Style::new().fg(theme.dim),
            ));
            ("New tab · choose an agent", 86, lines)
        }
        OverlayModel::Rename {
            heading,
            current_name,
            value,
            cursor,
        } => {
            let lines = vec![
                Line::from(vec![
                    Span::styled("Rename ", Style::new().fg(theme.muted)),
                    Span::styled(
                        (*current_name).to_string(),
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" to:", Style::new().fg(theme.muted)),
                ]),
                Line::default(),
                layout_input_line(value, *cursor, theme),
                Line::default(),
                plain_line("Enter save · Esc cancel", Style::new().fg(theme.dim)),
            ];
            (*heading, 60, lines)
        }
        OverlayModel::McpInfo { url, .. } => {
            let url_text = url.unwrap_or("MCP server disabled");
            let mut lines: Vec<Line<'static>> = vec![Line::from(vec![
                Span::styled(
                    "● ",
                    Style::new().fg(if url.is_some() {
                        theme.success
                    } else {
                        theme.dim
                    }),
                ),
                Span::styled(
                    url_text.to_string(),
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                ),
            ])];
            lines.push(Line::default());
            let entry = |label: &str, cmd: String, lines: &mut Vec<Line<'static>>| {
                lines.push(plain_line(
                    label,
                    Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                ));
                for wrapped in wrap_plain(&cmd, 70) {
                    lines.push(plain_line(wrapped, Style::new().fg(theme.info)));
                }
            };
            if let Some(url) = url {
                entry(
                    "Claude Code",
                    format!("claude mcp add --transport http konsol {url}"),
                    &mut lines,
                );
                entry(
                    "OpenCode (opencode.json)",
                    format!("mcp.konsol = {{ \"type\": \"remote\", \"url\": \"{url}\" }}"),
                    &mut lines,
                );
                entry(
                    "Codex (~/.codex/config.toml)",
                    format!("[mcp_servers.konsol]\nurl = \"{url}\""),
                    &mut lines,
                );
                entry(
                    "Antigravity CLI (agy)",
                    "agy mcp  (or configure HTTP server URL above in ~/.gemini/antigravity-cli/settings.json)".to_string(),
                    &mut lines,
                );
                entry(
                    "Stdio-only clients",
                    "konsol mcp-bridge".to_string(),
                    &mut lines,
                );
                let hook_url = url.replace("/mcp", "/hooks/event");
                entry(
                    "Provider hooks (Claude/Codex/custom)",
                    format!("POST {hook_url}?task=$KONSOL_TASK_ID"),
                    &mut lines,
                );
                entry(
                    "Auto-injection",
                    "ACP tasks receive mcpServers automatically; PTY tasks inject --mcp-config / -c / OPENCODE_CONFIG_CONTENT.".to_string(),
                    &mut lines,
                );
            }
            lines.push(Line::default());
            for wrapped in wrap_plain(
                "Agents can shape both sidebars with ui_* tools, press buttons with action_invoke, drive terminals with terminal_*, and run parallel work with task_* and worktree_*.",
                70,
            ) {
                lines.push(plain_line(wrapped, Style::new().fg(theme.muted)));
            }
            lines.push(plain_line("Press Esc to close", Style::new().fg(theme.dim)));
            ("MCP connection", 76, lines)
        }
        OverlayModel::NewThread(model) => new_thread_overlay(model, theme),
        OverlayModel::NewOrchestration {
            step,
            name,
            name_cursor,
            goal,
            goal_cursor,
            error,
        } => {
            let mut lines = if *step == 0 {
                vec![
                    plain_line(
                        "Orchestration name (e.g. Spacecraft)",
                        Style::new().fg(theme.muted),
                    ),
                    Line::default(),
                    dialog_input_line(name, *name_cursor, theme),
                ]
            } else {
                vec![
                    Line::from(vec![
                        Span::styled("Orchestration: ", Style::new().fg(theme.muted)),
                        Span::styled(
                            (*name).to_string(),
                            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::default(),
                    plain_line(
                        "Goal / mission summary (optional)",
                        Style::new().fg(theme.muted),
                    ),
                    Line::default(),
                    dialog_input_line(goal, *goal_cursor, theme),
                ]
            };
            if let Some(err) = error {
                lines.push(Line::default());
                lines.push(plain_line(
                    format!("✗ {err}"),
                    Style::new().fg(theme.danger).add_modifier(Modifier::BOLD),
                ));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                if *step == 0 {
                    "Enter next · Esc cancel"
                } else {
                    "Enter open orchestration workspace · Esc back"
                },
                Style::new().fg(theme.dim),
            ));
            ("New Orchestration", 68, lines)
        }
        OverlayModel::OrchAddAgent {
            orch_name,
            selected,
            items,
        } => {
            let mut lines = Vec::new();
            for (i, item) in items.iter().enumerate() {
                let is_sel = i == *selected;
                let marker = if is_sel { "▸ " } else { "  " };
                let name = format!("{marker}{}", item.name);
                let name = format!("{name:<16}");
                let cmd = format!("{:<18}", ellipsize(item.command, 18));
                let mut spans = vec![
                    Span::styled(
                        name,
                        if is_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(theme.text).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(format!("{cmd} "), Style::new().fg(theme.info)),
                    Span::styled(item.description.to_string(), Style::new().fg(theme.muted)),
                ];
                if !item.available {
                    spans.push(Span::styled(
                        " (not found on PATH)".to_string(),
                        Style::new().fg(theme.warning),
                    ));
                }
                lines.push(Line::from(spans));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                format!("Adding to '{orch_name}' · ↑↓ choose · Enter add · Esc cancel"),
                Style::new().fg(theme.dim),
            ));
            ("Add Agent to Orchestration", 86, lines)
        }
        OverlayModel::OrchRolePicker {
            agent_label,
            selected,
            items,
            custom_mode,
            custom_field,
            custom_title,
            custom_title_cursor,
            custom_instructions,
            custom_instructions_cursor,
            error,
        } => {
            if *custom_mode {
                let mut lines = vec![
                    Line::from(vec![
                        Span::styled("Custom Task & Role for ", Style::new().fg(theme.muted)),
                        Span::styled(
                            (*agent_label).to_string(),
                            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::default(),
                    plain_line(
                        if *custom_field == 0 {
                            "▸ Title (active)"
                        } else {
                            "  Title"
                        },
                        Style::new().fg(if *custom_field == 0 {
                            theme.accent
                        } else {
                            theme.muted
                        }),
                    ),
                    if *custom_field == 0 {
                        dialog_input_line(custom_title, *custom_title_cursor, theme)
                    } else {
                        plain_line(format!("  {custom_title}"), Style::new().fg(theme.text))
                    },
                    Line::default(),
                    plain_line(
                        if *custom_field == 1 {
                            "▸ Agent instructions / description (active)"
                        } else {
                            "  Agent instructions / description"
                        },
                        Style::new().fg(if *custom_field == 1 {
                            theme.accent
                        } else {
                            theme.muted
                        }),
                    ),
                    if *custom_field == 1 {
                        dialog_input_line(custom_instructions, *custom_instructions_cursor, theme)
                    } else {
                        plain_line(
                            format!("  {}", ellipsize(custom_instructions, 66)),
                            Style::new().fg(theme.text),
                        )
                    },
                ];
                if let Some(err) = error {
                    lines.push(Line::default());
                    lines.push(plain_line(
                        format!("✗ {err}"),
                        Style::new().fg(theme.danger).add_modifier(Modifier::BOLD),
                    ));
                }
                lines.push(Line::default());
                lines.push(plain_line(
                    "Tab switch field · Enter save · Esc back to presets",
                    Style::new().fg(theme.dim),
                ));
                ("Custom Task & Role", 76, lines)
            } else {
                let mut lines = Vec::new();
                for (i, (title, desc, tone)) in items.iter().enumerate() {
                    let is_sel = i == *selected;
                    let marker = if is_sel { "▸ " } else { "  " };
                    let label = format!("{marker}{title:<18}");
                    lines.push(Line::from(vec![
                        Span::styled(
                            label,
                            if is_sel {
                                Style::new()
                                    .bg(theme.selection_bg)
                                    .fg(theme.selection_fg)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::new()
                                    .fg(theme.tone(*tone))
                                    .add_modifier(Modifier::BOLD)
                            },
                        ),
                        Span::styled((*desc).to_string(), Style::new().fg(theme.muted)),
                    ]));
                }
                let custom_idx = items.len();
                let is_custom_sel = *selected == custom_idx;
                let marker = if is_custom_sel { "▸ " } else { "  " };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{marker}{:<18}", "+ Custom..."),
                        if is_custom_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(
                        "Write your own title & agent instructions",
                        Style::new().fg(theme.muted),
                    ),
                ]));
                lines.push(Line::default());
                lines.push(plain_line(
                    format!(
                        "Task & Role for {agent_label} · ↑↓ choose · Enter select · Esc cancel"
                    ),
                    Style::new().fg(theme.dim),
                ));
                ("Choose Task & Role", 82, lines)
            }
        }
        OverlayModel::OrchModelPicker {
            agent_label,
            selected,
            models,
            filter,
            filter_cursor,
            source,
            loading,
            custom_mode,
            custom_value,
            custom_value_cursor,
        } => {
            if *custom_mode {
                let lines = vec![
                    Line::from(vec![
                        Span::styled("Custom model ID for ", Style::new().fg(theme.muted)),
                        Span::styled(
                            (*agent_label).to_string(),
                            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::default(),
                    dialog_input_line(custom_value, *custom_value_cursor, theme),
                    Line::default(),
                    plain_line("Enter save · Esc back", Style::new().fg(theme.dim)),
                ];
                ("Custom Model", 68, lines)
            } else {
                let max_visible = 12usize;
                let total_items = models.len() + 1; // models + "+ Custom model..."
                let sel = (*selected).min(total_items.saturating_sub(1));
                let win_start = if sel >= max_visible {
                    sel + 1 - max_visible
                } else {
                    0
                };
                let win_end = (win_start + max_visible).min(total_items);

                let status_badge = if *loading {
                    "fetching live models...".to_string()
                } else {
                    format!("{source} ({})", models.len())
                };
                let mut lines = vec![
                    {
                        let mut spans =
                            vec![Span::styled("Filter: ", Style::new().fg(theme.muted))];
                        if filter.is_empty() {
                            spans
                                .push(Span::styled("(type to search)", Style::new().fg(theme.dim)));
                        } else {
                            spans.extend(input_spans(
                                filter,
                                *filter_cursor,
                                42,
                                Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                                input_cursor_style(theme),
                                Style::new().fg(theme.dim),
                            ));
                        }
                        spans.push(Span::styled("   ", Style::default()));
                        spans.push(Span::styled(
                            status_badge,
                            Style::new().fg(if *loading {
                                theme.warning
                            } else {
                                theme.success
                            }),
                        ));
                        Line::from(spans)
                    },
                    plain_line("─".repeat(70), Style::new().fg(theme.border)),
                ];
                for idx in win_start..win_end {
                    let is_sel = idx == sel;
                    let marker = if is_sel { "▸ " } else { "  " };
                    if idx < models.len() {
                        let m = models[idx];
                        lines.push(Line::from(Span::styled(
                            format!("{marker}{m}"),
                            if is_sel {
                                Style::new()
                                    .bg(theme.selection_bg)
                                    .fg(theme.selection_fg)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::new().fg(theme.info).add_modifier(Modifier::BOLD)
                            },
                        )));
                    } else {
                        lines.push(Line::from(Span::styled(
                            format!("{marker}+ Custom model..."),
                            if is_sel {
                                Style::new()
                                    .bg(theme.selection_bg)
                                    .fg(theme.selection_fg)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
                            },
                        )));
                    }
                }
                let range_badge = if total_items > max_visible {
                    format!(" · {}-{} / {total_items}", win_start + 1, win_end)
                } else {
                    String::new()
                };
                lines.push(Line::default());
                lines.push(plain_line(
                    format!(
                        "Model for {agent_label}{range_badge} · type to filter · ↑↓/scroll choose · Ctrl+R refresh · Enter · Esc"
                    ),
                    Style::new().fg(theme.dim),
                ));
                ("Choose Model (Live)", 78, lines)
            }
        }
        OverlayModel::OrchEffortPicker {
            agent_label,
            selected,
        } => {
            let options = [
                ("default", "Use the agent CLI's default reasoning effort"),
                ("low", "Fastest responses, minimal reasoning overhead"),
                ("medium", "Balanced speed and reasoning depth"),
                (
                    "high",
                    "Deep reasoning for complex implementation & debugging",
                ),
                ("xhigh", "Extra-deep reasoning, below the maximum"),
                (
                    "max",
                    "Maximum reasoning budget for hardest architecture tasks",
                ),
            ];
            let mut lines = Vec::new();
            for (i, (label, desc)) in options.iter().enumerate() {
                let is_sel = i == *selected;
                let marker = if is_sel { "▸ " } else { "  " };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{marker}{label:<12}"),
                        if is_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(theme.warning).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled((*desc).to_string(), Style::new().fg(theme.muted)),
                ]));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                format!("Effort for {agent_label} · ↑↓ choose · Enter select · Esc cancel"),
                Style::new().fg(theme.dim),
            ));
            ("Choose Effort Level", 74, lines)
        }
        OverlayModel::OrchColorPicker {
            agent_label,
            selected,
        } => {
            let mut lines = Vec::new();
            for (i, &c) in AgentColor::ALL.iter().enumerate() {
                let is_sel = i == *selected;
                let marker = if is_sel { "▸ " } else { "  " };
                let fg = agent_color_rgb(c).unwrap_or(theme.muted);
                let swatch = if c == AgentColor::Auto {
                    "──"
                } else {
                    "██"
                };
                let preview = if c == AgentColor::Auto {
                    "Use default color for this agent"
                } else {
                    "Agent Comms messages appear in this color"
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        marker.to_string(),
                        if is_sel {
                            Style::new().bg(theme.selection_bg).fg(theme.selection_fg)
                        } else {
                            Style::new().fg(theme.dim)
                        },
                    ),
                    Span::styled(format!("{swatch} "), Style::new().fg(fg)),
                    Span::styled(
                        format!("{:<10}", c.label()),
                        if is_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(fg).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(format!("  {preview}"), Style::new().fg(fg)),
                ]));
            }
            let is_sel = *selected == AgentColor::ALL.len();
            let style = if is_sel {
                Style::new().bg(theme.selection_bg).fg(theme.selection_fg)
            } else {
                Style::new().fg(theme.info)
            };
            let marker = if is_sel { "▸ " } else { "  " };
            lines.push(plain_line(format!("{marker}+  Pick another color…"), style));
            lines.push(Line::default());
            lines.push(plain_line(
                format!("Color for {agent_label} · ↑↓/scroll choose · Enter select · Esc cancel"),
                Style::new().fg(theme.dim),
            ));
            ("Choose Agent Color", 68, lines)
        }
        OverlayModel::OrchEditGoal {
            orch_name,
            value,
            cursor,
        } => {
            let lines = vec![
                Line::from(vec![
                    Span::styled("Goal for ", Style::new().fg(theme.muted)),
                    Span::styled(
                        (*orch_name).to_string(),
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(":", Style::new().fg(theme.muted)),
                ]),
                Line::default(),
                dialog_input_line(value, *cursor, theme),
                Line::default(),
                plain_line("Enter save · Esc cancel", Style::new().fg(theme.dim)),
            ];
            ("Edit Orchestration Goal", 72, lines)
        }
        OverlayModel::OrchAddGoal {
            orch_name,
            value,
            cursor,
            is_edit,
        } => {
            let heading = if *is_edit {
                "Edit queued goal for "
            } else {
                "Queue next goal for "
            };
            let lines = vec![
                Line::from(vec![
                    Span::styled(heading, Style::new().fg(theme.muted)),
                    Span::styled(
                        (*orch_name).to_string(),
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(":", Style::new().fg(theme.muted)),
                ]),
                Line::default(),
                dialog_input_line(value, *cursor, theme),
                Line::default(),
                Line::from(vec![
                    Span::styled(
                        "  Add Goal  ",
                        Style::new()
                            .bg(theme.accent)
                            .fg(theme.terminal_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("    ", Style::new()),
                    Span::styled(
                        "  Cancel  ",
                        Style::new().bg(theme.surface_alt).fg(theme.muted),
                    ),
                ]),
                Line::default(),
                plain_line(
                    "Enter add to backlog · Esc cancel",
                    Style::new().fg(theme.dim),
                ),
            ];
            (
                if *is_edit {
                    "Edit Queued Goal"
                } else {
                    "Add Next Goal"
                },
                76,
                lines,
            )
        }
        OverlayModel::OrchNextGoal {
            orch_name,
            goal,
            summary,
            backlog_len,
            selected,
        } => {
            let opts = [
                (
                    "Fresh team + summary",
                    "relaunch roster with clean context using previous summary",
                ),
                ("Keep Lead", "send next goal as follow-up to the live team"),
                ("Cancel", "stay on the current goal"),
            ];
            let summary_lines = orch_summary_preview_lines(summary);
            let mut lines = vec![
                Line::from(vec![
                    Span::styled("Start next goal for ", Style::new().fg(theme.muted)),
                    Span::styled(
                        (*orch_name).to_string(),
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  ({backlog_len} queued)"),
                        Style::new().fg(theme.dim),
                    ),
                ]),
                Line::default(),
                Line::from(vec![
                    Span::styled("Goal: ", Style::new().fg(theme.muted)),
                    Span::styled(
                        ellipsize(goal, 68),
                        Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::default(),
                plain_line("Previous run summary:", Style::new().fg(theme.muted)),
            ];
            for line in summary_lines {
                lines.push(plain_line(line, Style::new().fg(theme.dim)));
            }
            lines.push(Line::default());
            for (i, (label, desc)) in opts.iter().enumerate() {
                let is_sel = i == *selected;
                let marker = if is_sel { "▸ " } else { "  " };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{marker}{label}"),
                        if is_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(format!("  — {desc}"), Style::new().fg(theme.dim)),
                ]));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "↑↓ choose · Enter start · Esc cancel",
                Style::new().fg(theme.dim),
            ));
            ("Next Goal · Run", 80, lines)
        }
        OverlayModel::ConfirmDeleteOrchestration {
            orch_name,
            cwd,
            agent_count,
            running_count,
            is_legacy_task,
            is_project,
            confirm_input,
            confirm_input_cursor,
            error,
        } => {
            let can_delete = confirm_input.trim().eq_ignore_ascii_case("delete");
            let del_style = if can_delete {
                Style::new()
                    .bg(theme.danger)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.dim)
            };
            let cancel_style = Style::new()
                .bg(theme.surface_alt)
                .fg(theme.bright)
                .add_modifier(Modifier::BOLD);
            let scope_note = if *is_project {
                "Removes this project entry, its custom buttons and its Konsol orchestrations (files on disk untouched).".to_string()
            } else if *is_legacy_task {
                "Only removes this legacy task entry from Konsol state.".to_string()
            } else if *running_count > 0 {
                format!(
                    "Only removes it from Konsol UI ({agent_count} agent{}, {running_count} running will stop).",
                    if *agent_count == 1 { "" } else { "s" }
                )
            } else {
                format!(
                    "Only removes the Konsol entry ({agent_count} configured agent{}).",
                    if *agent_count == 1 { "" } else { "s" }
                )
            };
            let buttons = Line::from(vec![
                Span::raw("      "),
                Span::styled("  Delete  ", del_style),
                Span::raw("    "),
                Span::styled("  Cancel  ", cancel_style),
            ]);
            let kind_word = if *is_project {
                "Remove project "
            } else if *is_legacy_task {
                "Remove legacy entry "
            } else {
                "Remove orchestration "
            };
            let mut lines = vec![
                Line::from(vec![
                    Span::styled(kind_word, Style::new().fg(theme.bright)),
                    Span::styled(
                        format!("\"{orch_name}\""),
                        Style::new().fg(theme.warning).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" from Konsol?", Style::new().fg(theme.bright)),
                ]),
                Line::default(),
                plain_line(
                    "✓ Your project folder and files on disk will NOT be deleted.",
                    Style::new().fg(theme.success).add_modifier(Modifier::BOLD),
                ),
                plain_line(
                    format!("  Safe folder: {}", ellipsize(cwd, 54)),
                    Style::new().fg(theme.muted),
                ),
                plain_line(scope_note, Style::new().fg(theme.muted)),
                Line::default(),
                Line::from(vec![
                    Span::styled("Type ", Style::new().fg(theme.muted)),
                    Span::styled(
                        "delete",
                        Style::new().fg(theme.danger).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" to confirm:", Style::new().fg(theme.muted)),
                ]),
                dialog_input_line(confirm_input, *confirm_input_cursor, theme),
            ];
            if let Some(err) = error {
                lines.push(plain_line(
                    format!("✗ {err}"),
                    Style::new().fg(theme.danger).add_modifier(Modifier::BOLD),
                ));
            }
            lines.push(Line::default());
            lines.push(buttons);
            lines.push(Line::default());
            lines.push(plain_line(
                "Type 'delete' then press Enter · Esc cancel",
                Style::new().fg(theme.dim),
            ));
            let title = if *is_project {
                "Delete Project?"
            } else {
                "Delete Orchestration?"
            };
            (title, 70, lines)
        }
        OverlayModel::ConfirmDeleteRemote { name, selected } => {
            let del_style = if *selected == 0 {
                Style::new()
                    .bg(theme.danger)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.danger)
            };
            let cancel_style = if *selected == 1 {
                Style::new()
                    .bg(theme.accent)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.text)
            };
            let buttons = Line::from(vec![
                Span::raw("      "),
                Span::styled("  Delete  ", del_style),
                Span::raw("    "),
                Span::styled("  Cancel  ", cancel_style),
            ]);
            let lines = vec![
                Line::from(vec![
                    Span::styled(
                        "Remove saved remote connection ",
                        Style::new().fg(theme.bright),
                    ),
                    Span::styled(
                        format!("\"{name}\""),
                        Style::new().fg(theme.warning).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("?", Style::new().fg(theme.bright)),
                ]),
                Line::default(),
                plain_line(
                    "Only removes this saved connection from Konsol. Open tabs are untouched.",
                    Style::new().fg(theme.muted),
                ),
                Line::default(),
                buttons,
                Line::default(),
                plain_line(
                    "←→ / Tab switch · Enter confirm · y/n · Esc cancel",
                    Style::new().fg(theme.dim),
                ),
            ];
            ("Remove Remote Connection?", 72, lines)
        }
        OverlayModel::ConfirmRemoveAgent {
            orch_name,
            agent_label,
            role_title,
            selected,
        } => {
            let rm_style = if *selected == 0 {
                Style::new()
                    .bg(theme.danger)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.danger)
            };
            let cancel_style = if *selected == 1 {
                Style::new()
                    .bg(theme.accent)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.text)
            };
            let buttons = Line::from(vec![
                Span::raw("      "),
                Span::styled("  Remove  ", rm_style),
                Span::raw("    "),
                Span::styled("  Cancel  ", cancel_style),
            ]);
            let lines = vec![
                Line::from(vec![
                    Span::styled(
                        "Stop and remove running agent ",
                        Style::new().fg(theme.bright),
                    ),
                    Span::styled(
                        format!("{agent_label} ({role_title})"),
                        Style::new().fg(theme.warning).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("?", Style::new().fg(theme.bright)),
                ]),
                Line::default(),
                plain_line(
                    format!(
                        "Orchestration: {orch_name} — the running process and tab will be closed."
                    ),
                    Style::new().fg(theme.muted),
                ),
                Line::default(),
                buttons,
                Line::default(),
                plain_line(
                    "←→ / Tab switch · Enter confirm · y/n · Esc cancel",
                    Style::new().fg(theme.dim),
                ),
            ];
            ("Remove Running Agent?", 68, lines)
        }
        OverlayModel::Plugins { selected, items } => {
            let mut lines = vec![
                plain_line(
                    "ACP Adapters & CLI Plugins — check availability and install directly from Konsol",
                    Style::new().fg(theme.muted),
                ),
                Line::default(),
            ];
            for (i, item) in items.iter().enumerate() {
                let is_sel = i == *selected;
                let marker = if is_sel { "▸ " } else { "  " };
                let (dot, status_text, status_color) = if item.installing {
                    ("●", "installing...", theme.accent)
                } else if item.installed {
                    ("●", "installed", theme.success)
                } else {
                    ("○", "not installed", theme.warning)
                };
                let action_text = if item.installing {
                    " ... "
                } else if item.installed {
                    " Reinstall "
                } else if item.install_cmd.is_empty() {
                    " Manual "
                } else {
                    " Install "
                };
                let name_col = format!("{marker}{:<18}", ellipsize(item.name, 18));
                let bin_col = format!("{:<18}", ellipsize(item.binary, 18));
                let st_col = format!("{dot} {:<14}", status_text);
                let mut row_spans = vec![
                    Span::styled(
                        name_col,
                        if is_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(bin_col, Style::new().fg(theme.info)),
                    Span::styled(st_col, Style::new().fg(status_color)),
                    Span::styled(
                        action_text,
                        if is_sel {
                            Style::new()
                                .bg(theme.accent)
                                .fg(theme.terminal_bg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().bg(theme.surface_alt).fg(theme.muted)
                        },
                    ),
                ];
                if let Some(note) = item.status_note {
                    row_spans.push(Span::styled(
                        format!("  {}", ellipsize(note, 22)),
                        Style::new().fg(theme.dim),
                    ));
                }
                lines.push(Line::from(row_spans));
                let sub = if item.install_cmd.is_empty() {
                    "    Install via provider installer / ensure binary is on PATH".to_string()
                } else {
                    format!("    cmd: {}", ellipsize(item.install_cmd, 74))
                };
                lines.push(plain_line(sub, Style::new().fg(theme.dim)));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "↑↓ choose · Enter / click Install · r refresh PATH · Esc close",
                Style::new().fg(theme.dim),
            ));
            ("Plugins · ACP Adapters", 88, lines)
        }
        OverlayModel::Settings {
            version,
            config_path,
            accent,
            nav_color,
            bg_color,
            mcp_enabled,
            mcp_host,
            mcp_port_input,
            mcp_port_cursor,
            editing_port,
            mcp_active_url,
            auto_mode,
            show_system_stats,
            show_usage_button,
            switches,
            selected,
            plugins_installed,
            plugins_total,
            error,
        } => {
            let mut lines = vec![
                Line::from(vec![
                    Span::styled(
                        "Konsol ",
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("v{version}"),
                        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("   ·   config: ", Style::new().fg(theme.dim)),
                    Span::styled(ellipsize(config_path, 46), Style::new().fg(theme.muted)),
                ]),
                plain_line("─".repeat(72), Style::new().fg(theme.border)),
                plain_line(
                    "Theme Accent Color (borders, focus, active indicators)",
                    Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                ),
            ];
            let editing_any = *editing_port;
            for (i, &preset) in ThemeAccentPreset::ALL.iter().enumerate() {
                let is_sel = *selected == i && !editing_any;
                let is_active = ThemeAccentPreset::parse(accent) == Some(preset);
                let (r, g, b) = preset.rgb();
                let fg = Color::Rgb(r, g, b);
                let marker = if is_sel { "▸ " } else { "  " };
                let badge = if is_active { "  (active)" } else { "" };
                lines.push(Line::from(vec![
                    Span::styled(
                        marker.to_string(),
                        if is_sel {
                            Style::new().bg(theme.selection_bg).fg(theme.selection_fg)
                        } else {
                            Style::new().fg(theme.dim)
                        },
                    ),
                    Span::styled("██ ", Style::new().fg(fg)),
                    Span::styled(
                        format!("{:<18}", preset.label()),
                        if is_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(fg).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(
                        format!("#{r:02X}{g:02X}{b:02X}{badge}"),
                        Style::new().fg(if is_active { theme.success } else { theme.dim }),
                    ),
                ]));
            }
            let hex_idx = ThemeAccentPreset::ALL.len();
            let row = |idx: usize, label: &'static str| {
                let chosen = *selected == idx && !editing_any;
                let style = if chosen {
                    Style::new()
                        .bg(theme.selection_bg)
                        .fg(theme.selection_fg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(theme.muted)
                };
                let marker = if chosen { "▸ " } else { "  " };
                vec![
                    Span::styled(marker, Style::new().fg(theme.accent)),
                    Span::styled(label, style),
                ]
            };
            let info = Style::new().fg(theme.info);
            let custom = parse_hex_rgb(accent).map(|_| *accent);
            for (offset, label, color) in [
                (0, "Custom accent: ", custom),
                (1, "Navigation color: ", Some(*nav_color)),
                (2, "General background: ", Some(*bg_color)),
            ] {
                let mut spans = row(hex_idx + offset, label);
                if let Some((r, g, b)) = color.and_then(parse_hex_rgb) {
                    spans.push(Span::styled("██ ", Style::new().fg(Color::Rgb(r, g, b))));
                }
                let text = color.map_or("Enter to pick a color".to_string(), |c| {
                    format!("{c}  (Enter to pick)")
                });
                spans.push(Span::styled(text, info));
                lines.push(Line::from(spans));
            }
            let mut spans = row(hex_idx + 3, "Reset theme: ");
            spans.push(Span::styled("back to the original colors", info));
            lines.push(Line::from(spans));
            let auto_idx = hex_idx + 4;
            let auto_sel = *selected == auto_idx && !editing_any;
            lines.push(Line::from(vec![
                Span::styled(
                    if auto_sel { "▸ " } else { "  " },
                    Style::new().fg(theme.accent),
                ),
                Span::styled(
                    "Auto mode: ",
                    if auto_sel {
                        Style::new()
                            .bg(theme.selection_bg)
                            .fg(theme.selection_fg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(theme.muted)
                    },
                ),
                Span::styled(
                    if *auto_mode {
                        "[x] ON  — auto-approve normal work; ask on home/root delete, push/prod; ReadOnly stays read-only"
                    } else {
                        "[ ] OFF — ask user when policy requires approval"
                    },
                    Style::new()
                        .fg(if *auto_mode { theme.success } else { theme.warning })
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            let system_idx = auto_idx + 1;
            let system_sel = *selected == system_idx && !editing_any;
            lines.push(Line::from(vec![
                Span::styled(
                    if system_sel { "▸ " } else { "  " },
                    Style::new().fg(theme.accent),
                ),
                Span::styled(
                    "System stats: ",
                    if system_sel {
                        Style::new()
                            .bg(theme.selection_bg)
                            .fg(theme.selection_fg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(theme.muted)
                    },
                ),
                Span::styled(
                    if *show_system_stats {
                        "[x] ON  — show CPU / RAM / GPU totals and task process stats"
                    } else {
                        "[ ] OFF — hide system stats"
                    },
                    Style::new()
                        .fg(if *show_system_stats {
                            theme.success
                        } else {
                            theme.warning
                        })
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            let usage_idx = system_idx + 1;
            let usage_sel = *selected == usage_idx && !editing_any;
            lines.push(Line::from(vec![
                Span::styled(
                    if usage_sel { "▸ " } else { "  " },
                    Style::new().fg(theme.accent),
                ),
                Span::styled(
                    "Usage button: ",
                    if usage_sel {
                        Style::new()
                            .bg(theme.selection_bg)
                            .fg(theme.selection_fg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(theme.muted)
                    },
                ),
                Span::styled(
                    if *show_usage_button {
                        "[x] ON  — show Usage at the far right of the Action Ribbon"
                    } else {
                        "[ ] OFF — hide Usage button from the Action Ribbon"
                    },
                    Style::new()
                        .fg(if *show_usage_button {
                            theme.success
                        } else {
                            theme.warning
                        })
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            lines.push(Line::default());
            let (srv_dot, srv_status, srv_color) = match mcp_active_url {
                Some(url) => ("● ", url.to_string(), theme.success),
                None => ("○ ", "stopped".to_string(), theme.dim),
            };
            lines.push(Line::from(vec![
                Span::styled(
                    "MCP & Hooks Server  ",
                    Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                ),
                Span::styled(srv_dot, Style::new().fg(srv_color)),
                Span::styled(ellipsize(&srv_status, 46), Style::new().fg(srv_color)),
            ]));
            let mcp_toggle_idx = hex_idx + 7;
            let mcp_toggle_sel = *selected == mcp_toggle_idx && !editing_any;
            lines.push(Line::from(vec![
                Span::styled(
                    if mcp_toggle_sel { "▸ " } else { "  " },
                    Style::new().fg(theme.accent),
                ),
                Span::styled(
                    "Server Status: ",
                    if mcp_toggle_sel {
                        Style::new()
                            .bg(theme.selection_bg)
                            .fg(theme.selection_fg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(theme.muted)
                    },
                ),
                Span::styled(
                    if *mcp_enabled {
                        "[x] Enabled  (Enter/Space to stop)"
                    } else {
                        "[ ] Disabled (Enter/Space to start)"
                    },
                    Style::new().fg(if *mcp_enabled {
                        theme.success
                    } else {
                        theme.warning
                    }),
                ),
            ]));
            let mcp_port_idx = hex_idx + 8;
            let mcp_port_sel = (*selected == mcp_port_idx && !editing_any) || *editing_port;
            let mut port_spans = vec![
                Span::styled(
                    if mcp_port_sel { "▸ " } else { "  " },
                    Style::new().fg(theme.accent),
                ),
                Span::styled(
                    "MCP Port:      ",
                    if mcp_port_sel {
                        Style::new()
                            .bg(theme.selection_bg)
                            .fg(theme.selection_fg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(theme.muted)
                    },
                ),
            ];
            if *editing_port {
                port_spans.extend(input_spans(
                    mcp_port_input,
                    *mcp_port_cursor,
                    16,
                    Style::new()
                        .bg(theme.selection_bg)
                        .fg(theme.bright)
                        .add_modifier(Modifier::BOLD),
                    input_cursor_style(theme),
                    Style::new().fg(theme.dim),
                ));
            } else {
                port_spans.push(Span::styled(
                    format!("{mcp_port_input}  ({mcp_host} · Enter to edit & restart)"),
                    Style::new().fg(theme.info),
                ));
            }
            lines.push(Line::from(port_spans));
            lines.push(Line::default());
            let plug_idx = hex_idx + 9;
            let plug_sel = *selected == plug_idx && !editing_any;
            lines.push(Line::from(vec![
                Span::styled(
                    if plug_sel { "▸ " } else { "  " },
                    Style::new().fg(theme.accent),
                ),
                Span::styled(
                    format!(" ACP Plugins ({plugins_installed}/{plugins_total} installed) — Open Manager "),
                    if plug_sel {
                        Style::new()
                            .bg(theme.accent)
                            .fg(theme.terminal_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::new()
                            .bg(theme.surface_alt)
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD)
                    },
                ),
            ]));
            lines.push(Line::default());
            lines.push(plain_line(
                "Agents & worktrees",
                Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
            ));
            for (i, (label, on, text)) in switches.iter().enumerate() {
                let sel = *selected == plug_idx + 1 + i && !editing_any;
                let label_style = if sel {
                    Style::new()
                        .bg(theme.selection_bg)
                        .fg(theme.selection_fg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(theme.muted)
                };
                let (mark, color) = if *on {
                    ("[x] ON  — ", theme.success)
                } else {
                    ("[ ] OFF — ", theme.warning)
                };
                lines.push(Line::from(vec![
                    Span::styled(if sel { "▸ " } else { "  " }, Style::new().fg(theme.accent)),
                    Span::styled(format!("{label}:"), label_style),
                    Span::raw(" ".repeat(17usize.saturating_sub(str_width(label)))),
                    Span::styled(
                        format!("{mark}{text}"),
                        Style::new().fg(color).add_modifier(Modifier::BOLD),
                    ),
                ]));
            }
            if let Some(err) = error {
                lines.push(plain_line(
                    format!("✗ {err}"),
                    Style::new().fg(theme.danger),
                ));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "↑↓/scroll choose · Enter edit/apply · Esc close  (Cmd+Shift+P / Ctrl+Shift+P / Ctrl+B ,)",
                Style::new().fg(theme.dim),
            ));
            ("Settings", 78, lines)
        }
        OverlayModel::FolderPicker {
            current_dir,
            entries,
            selected,
            show_hidden,
            creating_folder,
            new_folder_name,
            new_folder_name_cursor,
            path_input,
            path_cursor,
            editing_path,
            error,
        } => {
            let max_visible = 12usize;
            let total = entries.len();
            let sel = if total == 0 {
                0
            } else {
                (*selected).min(total - 1)
            };
            let win_start = if sel >= max_visible {
                sel + 1 - max_visible
            } else {
                0
            };
            let win_end = (win_start + max_visible).min(total);
            let path_line = if *editing_path {
                let mut spans = vec![Span::styled("Path: ", Style::new().fg(theme.muted))];
                spans.extend(input_spans(
                    path_input,
                    *path_cursor,
                    64,
                    Style::new()
                        .bg(theme.selection_bg)
                        .fg(theme.bright)
                        .add_modifier(Modifier::BOLD),
                    input_cursor_style(theme),
                    Style::new().fg(theme.dim),
                ));
                Line::from(spans)
            } else {
                Line::from(vec![
                    Span::styled("Path: ", Style::new().fg(theme.muted)),
                    Span::styled(
                        ellipsize(current_dir, 54),
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("  (Tab / click to edit)", Style::new().fg(theme.dim)),
                ])
            };
            let mut lines = vec![
                path_line,
                plain_line("─".repeat(74), Style::new().fg(theme.border)),
            ];
            if *creating_folder {
                lines.push(plain_line(
                    "New folder name (created inside current folder):",
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                ));
                lines.push(dialog_input_line(
                    new_folder_name,
                    *new_folder_name_cursor,
                    theme,
                ));
                if let Some(err) = error {
                    lines.push(plain_line(
                        format!("✗ {err}"),
                        Style::new().fg(theme.danger),
                    ));
                }
                lines.push(Line::default());
                lines.push(plain_line(
                    "Enter create & enter · Esc back",
                    Style::new().fg(theme.dim),
                ));
                ("New Folder", 78, lines)
            } else {
                if entries.is_empty() {
                    lines.push(plain_line("  (no subfolders)", Style::new().fg(theme.dim)));
                } else {
                    for (idx, entry) in entries.iter().enumerate().take(win_end).skip(win_start) {
                        let is_sel = idx == sel;
                        let marker = if is_sel { "▸ " } else { "  " };
                        let icon = if entry.is_parent { "↩ " } else { "▪ " };
                        lines.push(Line::from(vec![
                            Span::styled(
                                format!("{marker}{icon}"),
                                if is_sel {
                                    Style::new().bg(theme.selection_bg).fg(theme.accent)
                                } else {
                                    Style::new().fg(theme.muted)
                                },
                            ),
                            Span::styled(
                                ellipsize(entry.name, 66),
                                if is_sel {
                                    Style::new()
                                        .bg(theme.selection_bg)
                                        .fg(theme.selection_fg)
                                        .add_modifier(Modifier::BOLD)
                                } else if entry.is_parent {
                                    Style::new().fg(theme.muted)
                                } else {
                                    Style::new().fg(theme.text)
                                },
                            ),
                        ]));
                    }
                }
                if let Some(err) = error {
                    lines.push(Line::default());
                    for w in wrap_plain(err, 72) {
                        lines.push(plain_line(w, Style::new().fg(theme.danger)));
                    }
                }
                lines.push(Line::default());
                let button = Style::new().bg(theme.surface_alt);
                let styles = [
                    // Enter opens the highlighted folder, so this one is filled.
                    Style::new()
                        .bg(theme.accent)
                        .fg(theme.terminal_bg)
                        .add_modifier(Modifier::BOLD),
                    button.fg(theme.success).add_modifier(Modifier::BOLD),
                    button.fg(theme.info),
                    button.fg(theme.muted),
                ];
                let mut spans = Vec::new();
                for ((label, _), style) in
                    folder_picker_buttons(current_dir).into_iter().zip(styles)
                {
                    spans.push(Span::styled(label, style));
                    spans.push(Span::raw("  "));
                }
                lines.push(Line::from(spans));
                lines.push(plain_line(
                    format!(
                        "↑↓ select · Enter/→ open · ← back · Tab edit path · . hidden({}) · Esc",
                        if *show_hidden { "on" } else { "off" }
                    ),
                    Style::new().fg(theme.dim),
                ));
                ("Select Project Folder", 80, lines)
            }
        }
        OverlayModel::ProjectsList {
            items,
            selected,
            filter,
            filter_cursor,
        } => {
            let max_visible = 12usize;
            let total = items.len();
            let sel = if total == 0 {
                0
            } else {
                (*selected).min(total - 1)
            };
            let win_start = if sel >= max_visible {
                sel + 1 - max_visible
            } else {
                0
            };
            let win_end = (win_start + max_visible).min(total);
            let filter_line = {
                let mut spans = vec![Span::styled("Filter: ", Style::new().fg(theme.muted))];
                if filter.is_empty() {
                    spans.push(Span::styled(
                        "(type to search projects)",
                        Style::new().fg(theme.dim),
                    ));
                } else {
                    spans.extend(input_spans(
                        filter,
                        *filter_cursor,
                        56,
                        Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                        input_cursor_style(theme),
                        Style::new().fg(theme.dim),
                    ));
                }
                Line::from(spans)
            };
            let mut lines = vec![
                filter_line,
                plain_line("─".repeat(74), Style::new().fg(theme.border)),
            ];
            if items.is_empty() {
                lines.push(plain_line(
                    "  No matching projects. Click '+ New Project' to add a folder.",
                    Style::new().fg(theme.dim),
                ));
            } else {
                for (idx, item) in items.iter().enumerate().take(win_end).skip(win_start) {
                    let is_sel = idx == sel;
                    let marker = if is_sel { "▸ " } else { "  " };
                    let hidden_tag = if item.hidden { " [hidden]" } else { "" };
                    let meta = format!(
                        " ({} orch · {} btn){hidden_tag} ",
                        item.orch_count, item.toolbar_count
                    );
                    let name_col = format!("{:<18}", ellipsize(item.name, 18));
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("{marker}{name_col}"),
                            if is_sel {
                                Style::new()
                                    .bg(theme.selection_bg)
                                    .fg(theme.selection_fg)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
                            },
                        ),
                        Span::styled(meta, Style::new().fg(theme.accent)),
                        Span::styled(ellipsize(item.path, 34), Style::new().fg(theme.dim)),
                    ]));
                }
            }
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::styled(
                    " + New Project ",
                    Style::new()
                        .bg(theme.accent)
                        .fg(theme.terminal_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("   "),
                Span::styled(
                    "↑↓/scroll select · Enter open · Esc close",
                    Style::new().fg(theme.dim),
                ),
            ]));
            ("All Projects", 80, lines)
        }
        OverlayModel::ToolbarScopePicker { selected, items } => {
            let max_visible = 10usize;
            let sel = (*selected).min(items.len().saturating_sub(1));
            let win_start = if sel >= max_visible {
                sel + 1 - max_visible
            } else {
                0
            };
            let win_end = (win_start + max_visible).min(items.len());
            let mut lines = vec![
                plain_line(
                    "Choose which Action Bar scope to view and customize:",
                    Style::new().fg(theme.muted),
                ),
                Line::default(),
            ];
            for (vi, item) in items[win_start..win_end].iter().enumerate() {
                let idx = win_start + vi;
                let is_sel = idx == *selected;
                let marker = if is_sel { "▸ " } else { "  " };
                let active_mark = if item.active { "  (current)" } else { "" };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{marker}{}", item.label),
                        if is_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(
                        format!("{active_mark}  ·  {}", item.detail),
                        Style::new().fg(theme.dim),
                    ),
                ]));
            }
            if items.len() > max_visible {
                lines.push(plain_line(
                    format!(
                        "Showing {}-{} of {} scopes",
                        win_start + 1,
                        win_end,
                        items.len()
                    ),
                    Style::new().fg(theme.dim),
                ));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "↑↓ choose · Enter switch scope · Esc cancel",
                Style::new().fg(theme.dim),
            ));
            ("Action Bar Scope", 88, lines)
        }
        OverlayModel::CustomDialog {
            title,
            body,
            fields,
            buttons,
            action_preview,
            action_preview_critical,
            error,
        } => {
            let mut lines: Vec<Line<'static>> = Vec::new();
            for line in dialog_body_lines(body) {
                lines.push(plain_line(line, Style::new().fg(theme.text)));
            }
            lines.push(Line::default());
            for f in fields {
                lines.push(plain_line(
                    f.label.clone(),
                    if f.focused {
                        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(theme.muted)
                    },
                ));
                if f.focused {
                    if f.value.is_empty() && !f.placeholder.is_empty() {
                        lines.push(Line::from(vec![
                            Span::styled(
                                "▸ ",
                                Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(" ", Style::new().bg(theme.selection_bg).fg(theme.bright)),
                            Span::styled(
                                f.placeholder.clone(),
                                Style::new().fg(theme.dim).add_modifier(Modifier::ITALIC),
                            ),
                        ]));
                    } else {
                        lines.push(dialog_input_line(&f.value, f.cursor, theme));
                    }
                } else if f.value.is_empty() && !f.placeholder.is_empty() {
                    lines.push(plain_line(
                        format!("  {}", f.placeholder),
                        Style::new().fg(theme.dim),
                    ));
                } else {
                    lines.push(plain_line(
                        format!("  {}", f.value),
                        Style::new().fg(theme.text),
                    ));
                }
            }
            lines.push(Line::default());
            for b in buttons {
                let style = if b.focused {
                    Style::new()
                        .bg(theme.accent)
                        .fg(theme.terminal_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                        .bg(theme.surface_alt)
                        .fg(theme.tone(b.tone))
                        .add_modifier(Modifier::BOLD)
                };
                lines.push(Line::from(Span::styled(
                    format!("  [ {} ]  ", b.label),
                    style,
                )));
            }
            if let Some(preview) = action_preview {
                let style = if *action_preview_critical {
                    Style::new().fg(theme.danger).add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(theme.info)
                };
                for line in wrap_plain(&format!("Action preview: {preview}"), 70)
                    .into_iter()
                    .take(4)
                {
                    lines.push(plain_line(line, style));
                }
                if *action_preview_critical {
                    lines.push(plain_line(
                        "Critical action · clicking will ask for explicit confirmation",
                        Style::new().fg(theme.warning),
                    ));
                }
            }
            if let Some(err) = error {
                lines.push(plain_line(
                    format!("Error: {err}"),
                    Style::new().fg(theme.danger),
                ));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "Tab/Up/Down switch field/button · type to edit · Enter run · Esc close",
                Style::new().fg(theme.dim),
            ));
            (title.as_str(), 76, lines)
        }
        OverlayModel::ConfirmDialogCommand {
            dialog_title,
            button_label,
            preview,
            selected,
        } => {
            let run_style = if *selected == 0 {
                Style::new()
                    .bg(theme.danger)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.danger)
            };
            let cancel_style = if *selected == 1 {
                Style::new()
                    .bg(theme.accent)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.text)
            };
            let lines = vec![
                Line::from(vec![
                    Span::styled("Agent dialog ", Style::new().fg(theme.bright)),
                    Span::styled(
                        format!("\"{dialog_title}\""),
                        Style::new().fg(theme.info).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" button ", Style::new().fg(theme.bright)),
                    Span::styled(
                        format!("\"{button_label}\""),
                        Style::new().fg(theme.info).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        " wants to run a critical command:",
                        Style::new().fg(theme.bright),
                    ),
                ]),
                Line::default(),
                plain_line(
                    ellipsize(preview, 70),
                    Style::new().fg(theme.warning).add_modifier(Modifier::BOLD),
                ),
                Line::default(),
                plain_line(
                    "This action is not run silently; confirm to execute it once.",
                    Style::new().fg(theme.muted),
                ),
                Line::default(),
                Line::from(vec![
                    Span::raw("      "),
                    Span::styled("  Run once  ", run_style),
                    Span::raw("    "),
                    Span::styled("  Cancel  ", cancel_style),
                ]),
                Line::default(),
                plain_line(
                    "←→ / Tab switch · Enter confirm · y/n · Esc cancel",
                    Style::new().fg(theme.dim),
                ),
            ];
            ("Critical Action Confirmation", 82, lines)
        }
        OverlayModel::ToolbarInfo => {
            let lines = vec![
                plain_line(
                    "Action Ribbon",
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                ),
                Line::default(),
                plain_line(
                    "The Action Ribbon sits under the tab bar. Its left chip shows the active",
                    Style::new().fg(theme.text),
                ),
                plain_line(
                    "scope (General or Project) and opens a picker to switch and customize each.",
                    Style::new().fg(theme.text),
                ),
                Line::default(),
                plain_line(
                    "+ adds a button. The edit pencil enters edit mode: drag buttons to reorder,",
                    Style::new().fg(theme.text),
                ),
                plain_line(
                    "click one to edit it, press x on a button to delete it, Esc or click outside",
                    Style::new().fg(theme.text),
                ),
                plain_line("to leave edit mode.", Style::new().fg(theme.text)),
                Line::default(),
                plain_line(
                    "Button actions: run a command, open a tab, start an agent task, notify,",
                    Style::new().fg(theme.text),
                ),
                plain_line(
                    "type terminal input, select a tab, respond to permissions, or open an",
                    Style::new().fg(theme.text),
                ),
                plain_line(
                    "agent-defined custom dialog (open_dialog). Buttons can show a plain terminal",
                    Style::new().fg(theme.text),
                ),
                plain_line(
                    "icon glyph instead of text (icon_only). Agents manage the ribbon over MCP:",
                    Style::new().fg(theme.text),
                ),
                plain_line(
                    "toolbar_get, toolbar_upsert_button, toolbar_remove_button; dialogs via",
                    Style::new().fg(theme.text),
                ),
                plain_line(
                    "ui_register_dialog / ui_open_dialog / ui_remove_dialog.",
                    Style::new().fg(theme.text),
                ),
                Line::default(),
                plain_line("Esc / Enter close", Style::new().fg(theme.dim)),
            ];
            ("Action Ribbon Info", 84, lines)
        }
        OverlayModel::Usage(view) => {
            let mut lines: Vec<Line<'static>> = Vec::new();
            let header = if view.loading {
                "Refreshing usage limits...".to_string()
            } else if !view.updated_at.is_empty() {
                format!("Updated {}  ·  press r to refresh", view.updated_at)
            } else {
                "Press r to refresh".to_string()
            };
            lines.push(plain_line(
                header,
                Style::new().fg(if view.loading { theme.info } else { theme.dim }),
            ));
            lines.push(Line::default());
            if view.agents.is_empty() {
                lines.push(plain_line(
                    "No installed agent presets found.",
                    Style::new().fg(theme.muted).add_modifier(Modifier::BOLD),
                ));
                lines.push(Line::default());
                lines.push(plain_line(
                    "Install an agent CLI (claude, codex, opencode, antigravity) and refresh.",
                    Style::new().fg(theme.dim),
                ));
            } else {
                for (i, agent) in view.agents.iter().enumerate() {
                    if i > 0 {
                        lines.push(Line::default());
                    }
                    let mut head = vec![
                        Span::styled(
                            "▍ ",
                            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            agent.name.clone(),
                            Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if !agent.subtitle.trim().is_empty() {
                        head.push(Span::styled(
                            format!("  ·  {}", agent.subtitle),
                            Style::new().fg(theme.muted),
                        ));
                    }
                    lines.push(Line::from(head));
                    for w in &agent.windows {
                        let pct = w.percent.max(0.0);
                        let clamped = pct.clamp(0.0, 100.0);
                        let color = if pct >= 90.0 {
                            theme.danger
                        } else if pct >= 70.0 {
                            theme.warning
                        } else {
                            theme.success
                        };
                        let bar_w = 18usize;
                        let filled = ((clamped / 100.0) * bar_w as f32)
                            .round()
                            .clamp(0.0, bar_w as f32) as usize;
                        let bar = format!("{}{}", "█".repeat(filled), "░".repeat(bar_w - filled));
                        let mut spans = vec![
                            Span::styled(
                                format!("  {:<16} ", ellipsize(&w.label, 16)),
                                Style::new().fg(theme.text),
                            ),
                            Span::styled(bar, Style::new().fg(color)),
                            Span::styled(
                                format!(" {:>3.0}%", pct),
                                Style::new().fg(color).add_modifier(Modifier::BOLD),
                            ),
                        ];
                        if !w.reset.is_empty() {
                            spans.push(Span::styled(
                                format!("  {}", w.reset),
                                Style::new().fg(theme.muted),
                            ));
                        }
                        lines.push(Line::from(spans));
                        if let Some(detail) = &w.detail {
                            for line in wrap_plain(detail, 76) {
                                lines.push(plain_line(
                                    format!("     {line}"),
                                    Style::new().fg(theme.dim),
                                ));
                            }
                        }
                    }
                    for note in &agent.notes {
                        for line in wrap_plain(note, 78) {
                            lines.push(plain_line(
                                format!("   {line}"),
                                Style::new().fg(theme.info),
                            ));
                        }
                    }
                    if let Some(err) = &agent.error {
                        for line in wrap_plain(err, 78) {
                            lines.push(plain_line(
                                format!("   ! {line}"),
                                Style::new().fg(theme.danger),
                            ));
                        }
                    }
                    if !agent.updated.is_empty() {
                        lines.push(plain_line(
                            format!("   updated {}", agent.updated),
                            Style::new().fg(theme.dim),
                        ));
                    }
                }
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "↑↓/scroll · r refresh · Esc close",
                Style::new().fg(theme.dim),
            ));
            ("Agent Usage Limits", 88, lines)
        }
        OverlayModel::TaskManager(view) => {
            let mut lines = vec![
                if view.stats_line.is_empty() {
                    plain_line("System stats unavailable", Style::new().fg(theme.dim))
                } else {
                    plain_line(
                        format!("System: {}", view.stats_line),
                        Style::new().fg(theme.info).add_modifier(Modifier::BOLD),
                    )
                },
                Line::default(),
            ];
            let avail = modal_padded_width(96, area.width);
            let title_w = task_manager_title_width(avail);
            let stop_col = avail.saturating_sub(6) as usize;
            let left_w = 26 + title_w;
            let pad_cols = stop_col.saturating_sub(left_w);
            let (entries, win_start, win_end) = task_manager_layout(view);

            for entry in &entries[win_start..win_end] {
                match entry {
                    TaskManagerEntry::Blank => lines.push(Line::default()),
                    TaskManagerEntry::SectionHeader(title) => {
                        lines.push(plain_line(
                            title.clone(),
                            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                        ));
                    }
                    TaskManagerEntry::ColumnHeader(label) => {
                        let col_title = ellipsize(label, title_w);
                        let col_pad = " ".repeat(title_w.saturating_sub(str_width(&col_title)));
                        lines.push(plain_line(
                            format!(
                                "  {col_title}{col_pad} {:<9} {:>5} {:>7}{}ACTION",
                                "STATUS",
                                "CPU",
                                "RAM",
                                " ".repeat(pad_cols),
                            ),
                            Style::new().fg(theme.muted).add_modifier(Modifier::BOLD),
                        ));
                    }
                    TaskManagerEntry::Empty(msg) => {
                        lines.push(plain_line((*msg).to_string(), Style::new().fg(theme.dim)));
                    }
                    TaskManagerEntry::AgentRow { idx, selected } => {
                        let row = &view.rows[*idx];
                        let is_sel = *selected;
                        let base = if is_sel {
                            Style::new().bg(theme.selection_bg).fg(theme.selection_fg)
                        } else {
                            Style::new().fg(theme.text)
                        };
                        let marker = if is_sel { "▸ " } else { "  " };
                        let title = if title_w > 0 {
                            let t = ellipsize(&row.title, title_w);
                            let t_pad = " ".repeat(title_w.saturating_sub(str_width(&t)));
                            format!("{t}{t_pad}")
                        } else {
                            String::new()
                        };
                        let status = format!("{:<9}", ellipsize(&row.status, 9));
                        let cpu = format!("{:>5}", ellipsize(&row.cpu, 5));
                        let ram = format!("{:>7}", ellipsize(&row.ram, 7));
                        lines.push(Line::from(vec![
                            Span::styled(marker.to_string(), base.fg(theme.accent)),
                            Span::styled(title, base.add_modifier(Modifier::BOLD)),
                            Span::styled(" ", base),
                            Span::styled(
                                status,
                                if is_sel {
                                    base
                                } else {
                                    Style::new().fg(theme.tone(row.status_tone))
                                },
                            ),
                            Span::styled(" ", base),
                            Span::styled(cpu, base.fg(theme.info)),
                            Span::styled(" ", base),
                            Span::styled(ram, base.fg(theme.muted)),
                            Span::styled(" ".repeat(pad_cols), base),
                            Span::styled(
                                "[Stop]",
                                if is_sel {
                                    Style::new()
                                        .bg(theme.selection_bg)
                                        .fg(theme.danger)
                                        .add_modifier(Modifier::BOLD)
                                } else {
                                    Style::new().fg(theme.danger).add_modifier(Modifier::BOLD)
                                },
                            ),
                        ]));
                    }
                    TaskManagerEntry::SpawnedRow { idx, selected } => {
                        let row = &view.spawned[*idx];
                        let is_sel = *selected;
                        let base = if is_sel {
                            Style::new().bg(theme.selection_bg).fg(theme.selection_fg)
                        } else {
                            Style::new().fg(theme.text)
                        };
                        let marker = if is_sel { "▸ " } else { "  " };
                        let mut spans =
                            vec![Span::styled(marker.to_string(), base.fg(theme.accent))];
                        if title_w > 0 {
                            let ep = ellipsize(&row.endpoint, title_w);
                            let ep_w = str_width(&ep);
                            let ep_style = if is_sel {
                                base.add_modifier(Modifier::BOLD)
                            } else {
                                base.fg(theme.info).add_modifier(Modifier::BOLD)
                            };
                            spans.push(Span::styled(ep, ep_style));
                            if ep_w + 3 < title_w && !row.detail.is_empty() {
                                let rest_max = title_w - ep_w - 3;
                                let det = ellipsize(&row.detail, rest_max);
                                let used = ep_w + 3 + str_width(&det);
                                spans.push(Span::styled(
                                    " · ",
                                    if is_sel { base } else { base.fg(theme.dim) },
                                ));
                                spans.push(Span::styled(det, base));
                                spans.push(Span::styled(
                                    " ".repeat(title_w.saturating_sub(used)),
                                    base,
                                ));
                            } else {
                                spans.push(Span::styled(
                                    " ".repeat(title_w.saturating_sub(ep_w)),
                                    base,
                                ));
                            }
                        }
                        let status = format!("{:<9}", ellipsize(&row.status, 9));
                        let cpu = format!("{:>5}", ellipsize(&row.cpu, 5));
                        let ram = format!("{:>7}", ellipsize(&row.ram, 7));
                        spans.extend([
                            Span::styled(" ", base),
                            Span::styled(
                                status,
                                if is_sel {
                                    base
                                } else {
                                    Style::new().fg(theme.tone(row.status_tone))
                                },
                            ),
                            Span::styled(" ", base),
                            Span::styled(cpu, base.fg(theme.info)),
                            Span::styled(" ", base),
                            Span::styled(ram, base.fg(theme.muted)),
                            Span::styled(" ".repeat(pad_cols), base),
                            Span::styled(
                                "[Stop]",
                                if is_sel {
                                    Style::new()
                                        .bg(theme.selection_bg)
                                        .fg(theme.danger)
                                        .add_modifier(Modifier::BOLD)
                                } else {
                                    Style::new().fg(theme.danger).add_modifier(Modifier::BOLD)
                                },
                            ),
                        ]);
                        lines.push(Line::from(spans));
                    }
                }
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "↑↓ select · Enter open tab · x/Delete stop · r refresh stats · Esc close",
                Style::new().fg(theme.dim),
            ));
            ("Deployed Tasks", 96, lines)
        }
        OverlayModel::RemoteEditor {
            is_edit,
            kind,
            name,
            name_cursor,
            host,
            host_cursor,
            user,
            user_cursor,
            port,
            port_cursor,
            identity_file,
            identity_file_cursor,
            active_field,
            error,
        } => {
            let field_lbl = |idx: usize| {
                if *active_field == idx {
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(theme.muted)
                }
            };
            let field_value =
                |idx: usize, value: &str, cursor: usize, lines: &mut Vec<Line<'static>>| {
                    if *active_field == idx {
                        lines.push(dialog_input_line(value, cursor, theme));
                    } else {
                        lines.push(plain_line(
                            format!("  {value}"),
                            Style::new().fg(theme.text),
                        ));
                    }
                };
            let mut lines = vec![
                Line::from(vec![
                    Span::styled("Type (Space): ", field_lbl(0)),
                    Span::styled(
                        format!(" {} ", kind.label()),
                        Style::new()
                            .bg(theme.surface_alt)
                            .fg(theme.info)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::default(),
                plain_line("Name:", field_lbl(1)),
            ];
            field_value(1, name, *name_cursor, &mut lines);
            lines.push(Line::default());
            lines.push(plain_line("Host (hostname or IP):", field_lbl(2)));
            field_value(2, host, *host_cursor, &mut lines);
            lines.push(Line::default());
            lines.push(plain_line("User (optional):", field_lbl(3)));
            field_value(3, user, *user_cursor, &mut lines);
            lines.push(Line::default());
            lines.push(plain_line("Port (default 22):", field_lbl(4)));
            field_value(4, port, *port_cursor, &mut lines);
            lines.push(Line::default());
            lines.push(plain_line("Identity file (-i, optional):", field_lbl(5)));
            field_value(5, identity_file, *identity_file_cursor, &mut lines);
            if let Some(err) = error {
                lines.push(plain_line(
                    format!("Error: {err}"),
                    Style::new().fg(theme.danger).add_modifier(Modifier::BOLD),
                ));
            }
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::styled(
                    "  Save  ",
                    Style::new()
                        .bg(theme.accent)
                        .fg(theme.terminal_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("   "),
                Span::styled(
                    " Cancel ",
                    Style::new().bg(theme.surface_alt).fg(theme.muted),
                ),
            ]));
            lines.push(plain_line(
                "Tab / Up/Down switch field · Space toggle SSH/SFTP · Enter save · Esc cancel",
                Style::new().fg(theme.dim),
            ));
            let title = match (*is_edit, kind) {
                (false, konsol_core::RemoteKind::Ssh) => "New SSH Connection",
                (false, konsol_core::RemoteKind::Sftp) => "New SFTP Connection",
                (true, konsol_core::RemoteKind::Ssh) => "Edit SSH Connection",
                (true, konsol_core::RemoteKind::Sftp) => "Edit SFTP Connection",
            };
            (title, 66, lines)
        }
        OverlayModel::ToolbarEditor {
            is_edit,
            scope,
            label,
            label_cursor,
            icon_input,
            icon_input_cursor,
            command,
            command_cursor,
            tone,
            icon_only,
            active_field,
            error,
        } => {
            let field_lbl = |idx: usize| {
                if *active_field == idx {
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(theme.muted)
                }
            };
            let scope_text = match scope {
                ToolbarScope::Project => "Project (this directory)",
                ToolbarScope::Global => "Global (every workspace)",
            };
            let mut lines = vec![
                Line::from(vec![
                    Span::styled("Scope (Tab/Space): ", field_lbl(0)),
                    Span::styled(
                        format!(" {scope_text} "),
                        Style::new()
                            .bg(theme.surface_alt)
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::default(),
                plain_line("Label:", field_lbl(1)),
                if *active_field == 1 {
                    dialog_input_line(label, *label_cursor, theme)
                } else {
                    plain_line(format!("  {label}"), Style::new().fg(theme.text))
                },
                Line::default(),
                plain_line(
                    "Icon (optional: pick below, or type a name, glyph, emoji or 2 art lines like ╭▶╮|╰─╯):",
                    field_lbl(2),
                ),
                if *active_field == 2 {
                    dialog_input_line(icon_input, *icon_input_cursor, theme)
                } else {
                    plain_line(format!("  {icon_input}"), Style::new().fg(theme.text))
                },
                icon_palette_row(0, icon_input, theme),
                icon_palette_row(1, icon_input, theme),
                Line::default(),
                plain_line(
                    "Command to run (executes in project workspace):",
                    field_lbl(3),
                ),
                if *active_field == 3 {
                    dialog_input_line(command, *command_cursor, theme)
                } else {
                    plain_line(format!("  {command}"), Style::new().fg(theme.info))
                },
                Line::default(),
                Line::from(vec![
                    Span::styled("Tone (Space): ", field_lbl(4)),
                    Span::styled(
                        format!(" {:?} ", tone),
                        Style::new()
                            .bg(theme.surface_alt)
                            .fg(theme.tone(*tone))
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("Icon-only (Space): ", field_lbl(5)),
                    Span::styled(
                        if *icon_only {
                            " [x] ON — show the plain icon only (label kept as metadata) "
                        } else {
                            " [ ] OFF — show icon + label "
                        },
                        Style::new()
                            .fg(if *icon_only {
                                theme.success
                            } else {
                                theme.muted
                            })
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
            ];
            if let Some(err) = error {
                lines.push(plain_line(
                    format!("✗ {err}"),
                    Style::new().fg(theme.danger),
                ));
            }
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::styled(
                    "  Save  ",
                    Style::new()
                        .bg(theme.accent)
                        .fg(theme.terminal_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("   "),
                Span::styled(
                    " Cancel ",
                    Style::new().bg(theme.surface_alt).fg(theme.muted),
                ),
            ]));
            lines.push(plain_line(
                "Tab / ↑↓ field · Ctrl+←→ or click: icon · Space cycle/toggle · Enter save · Esc cancel",
                Style::new().fg(theme.dim),
            ));
            let title = if *is_edit {
                "Edit Action Ribbon Button"
            } else {
                "New Action Ribbon Button"
            };
            (title, 82, lines)
        }
        OverlayModel::ConfirmQuit {
            selected,
            open_tabs,
            running_processes,
        } => {
            let detail = if *running_processes > 0 {
                format!(
                    "{open_tabs} open tab{} · {running_processes} running process{} will be terminated.",
                    if *open_tabs == 1 { "" } else { "s" },
                    if *running_processes == 1 { "" } else { "es" },
                )
            } else {
                format!(
                    "{open_tabs} open tab{}.",
                    if *open_tabs == 1 { "" } else { "s" }
                )
            };
            let ok_style = if *selected == 0 {
                Style::new()
                    .bg(theme.danger)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.text)
            };
            let cancel_style = if *selected == 1 {
                Style::new()
                    .bg(theme.accent)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.text)
            };
            let buttons = Line::from(vec![
                Span::raw("      "),
                Span::styled("   OK   ", ok_style),
                Span::raw("    "),
                Span::styled(" Cancel ", cancel_style),
            ]);
            let lines = vec![
                plain_line(
                    "Do you want to close Konsol?",
                    Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                ),
                Line::default(),
                plain_line(detail, Style::new().fg(theme.muted)),
                Line::default(),
                buttons,
                Line::default(),
                plain_line(
                    "←→ / Tab switch · Enter confirm · y/n · Esc cancel",
                    Style::new().fg(theme.dim),
                ),
            ];
            ("Quit Konsol?", 58, lines)
        }
    };

    // Keep the modal inside the terminal area even on narrow windows; an
    // undersized terminal used to underflow `area.width - w` here and corrupt
    // the whole frame when resizing/switching windows with an overlay open.
    let w = width_pref
        .min(area.width.saturating_sub(4))
        .max(30)
        .min(area.width.max(1));
    let max_h = area.height.saturating_sub(2);
    let h = (body.len() as u16 + 3)
        .min(max_h)
        .max(5)
        .min(area.height.max(1));
    let rect = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    // The color picker shows its color on the screen behind it.
    if !matches!(overlay, OverlayModel::Color(_)) {
        // The last row tells the keys of the dialog.
        let behind = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(1));
        darken(frame.buffer_mut(), behind, theme);
    }
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme.accent))
        .style(Style::new().bg(theme.surface).fg(theme.text))
        .title(Line::from(vec![
            Span::styled(" ", Style::default()),
            Span::styled(
                title.to_string(),
                Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", Style::default()),
        ]));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let mut overlay_hits = Vec::new();
    if inner.width < 2 || inner.height == 0 {
        return overlay_hits;
    }
    let padded = Rect::new(inner.x + 1, inner.y, inner.width - 2, inner.height);
    let scroll_y = match overlay {
        OverlayModel::Help | OverlayModel::McpInfo { .. } | OverlayModel::Usage(_) => {
            let max_scroll = body.len().saturating_sub(padded.height as usize) as u16;
            overlay_scroll.min(max_scroll)
        }
        OverlayModel::Settings { selected, .. } => {
            let max_scroll = body.len().saturating_sub(padded.height as usize) as u16;
            let focus_row = settings_selected_row(*selected, ThemeAccentPreset::ALL.len());
            focus_follow_scroll(
                overlay_scroll,
                focus_row,
                focus_row,
                max_scroll,
                padded.height,
            )
        }
        OverlayModel::CustomDialog {
            body: dialog_body,
            fields,
            buttons,
            action_preview,
            action_preview_critical,
            error,
            ..
        } => {
            let body_rows = dialog_body_lines(dialog_body).len() as u16;
            let fields_start = body_rows + 1;
            let buttons_start = fields_start + (fields.len() as u16) * 2 + 1;
            let focus_row = if let Some(i) = fields.iter().position(|f| f.focused) {
                fields_start + (i as u16) * 2 + 1
            } else if let Some(i) = buttons.iter().position(|b| b.focused) {
                buttons_start + i as u16
            } else {
                0
            };
            let preview_lines = action_preview
                .as_ref()
                .map(|p| {
                    wrap_plain(&format!("Action preview: {p}"), 70).len().min(4)
                        + usize::from(*action_preview_critical)
                })
                .unwrap_or(0);
            let error_lines = usize::from(error.is_some());
            let total_lines = body_rows as usize
                + 1
                + fields.len() * 2
                + 1
                + buttons.len()
                + preview_lines
                + error_lines
                + 1
                + 1;
            let max_scroll = total_lines.saturating_sub(padded.height as usize) as u16;
            if !overlay_follow_focus {
                // Manual wheel scrolling: keep the requested scroll position
                // instead of snapping back to the focused field.
                overlay_scroll.min(max_scroll)
            } else {
                // When a button is focused, keep its action preview / critical
                // warning lines visible too, not just the button row.
                let focus_end = if buttons.iter().any(|b| b.focused) {
                    buttons_start
                        .saturating_add(buttons.len() as u16)
                        .saturating_add(preview_lines as u16)
                        .saturating_add(error_lines as u16)
                        .saturating_sub(1)
                        .max(focus_row)
                } else {
                    focus_row
                };
                focus_follow_scroll(
                    overlay_scroll,
                    focus_row,
                    focus_end,
                    max_scroll,
                    padded.height,
                )
            }
        }
        _ => 0,
    };
    frame.render_widget(
        Paragraph::new(Text::from(body))
            .scroll((scroll_y, 0))
            .style(Style::new().bg(theme.surface).fg(theme.text)),
        padded,
    );
    // Rows of the agent pickers and ConfirmQuit buttons are clickable.
    match overlay {
        OverlayModel::Palette(view) => overlay_hits = view.hits(padded),
        OverlayModel::Color(view) => overlay_hits = view.hits(padded),
        OverlayModel::Form(view) => overlay_hits = view.hits(padded),
        OverlayModel::AgentPicker { items, .. } => {
            for i in 0..items.len() {
                let row = i as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@picker:{i}"),
                    ));
                }
            }
        }
        OverlayModel::NewThread(model) if model.step == DialogStep::Agent => {
            for i in 0..model.items.len() {
                let row = i as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@dialog-agent:{i}"),
                    ));
                }
            }
        }
        OverlayModel::OrchAddAgent { items, .. } => {
            for i in 0..items.len() {
                let row = i as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@orch-add:{i}"),
                    ));
                }
            }
        }
        OverlayModel::OrchRolePicker {
            items,
            custom_mode: false,
            ..
        } => {
            for i in 0..=items.len() {
                let row = i as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@orch-role:{i}"),
                    ));
                }
            }
        }
        OverlayModel::OrchModelPicker {
            selected,
            models,
            custom_mode: false,
            ..
        } => {
            let max_visible = 12usize;
            let total_items = models.len() + 1;
            let sel = (*selected).min(total_items.saturating_sub(1));
            let win_start = if sel >= max_visible {
                sel + 1 - max_visible
            } else {
                0
            };
            let win_end = (win_start + max_visible).min(total_items);
            for (vi, idx) in (win_start..win_end).enumerate() {
                let row = (vi + 2) as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@orch-model:{idx}"),
                    ));
                }
            }
        }
        OverlayModel::OrchEffortPicker { .. } => {
            for i in 0..5 {
                let row = i as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@orch-effort:{i}"),
                    ));
                }
            }
        }
        OverlayModel::OrchColorPicker { .. } => {
            for i in 0..=AgentColor::ALL.len() {
                let row = i as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@orch-color:{i}"),
                    ));
                }
            }
        }
        OverlayModel::OrchAddGoal { .. } => {
            // Action buttons live on body row 4: "  Add Goal  " (12) + 4 gap + "  Cancel  " (10)
            let row = 4u16;
            if row < padded.height {
                if 12 <= padded.width {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, 12, 1),
                        "@orch-goal:save".into(),
                    ));
                }
                if 16 + 10 <= padded.width {
                    overlay_hits.push((
                        Rect::new(padded.x + 16, padded.y + row, 10, 1),
                        "@orch-goal:cancel".into(),
                    ));
                }
            }
        }
        OverlayModel::OrchNextGoal { summary, .. } => {
            let summary_rows = orch_summary_preview_lines(summary).len() as u16;
            for i in 0..3u16 {
                let row = 6 + summary_rows + i;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@orch-next:{i}"),
                    ));
                }
            }
        }
        OverlayModel::ConfirmDeleteOrchestration { error, .. } => {
            // Button line is at index 9 (or 10 when an error line is shown):
            // "      " (6) + "  Delete  " (10) + "    " (4) + "  Cancel  " (10).
            let row = if error.is_some() { 10u16 } else { 9u16 };
            if row < padded.height {
                let del_x = padded.x + 6;
                let cancel_x = del_x + 10 + 4;
                if del_x + 10 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(del_x, padded.y + row, 10, 1),
                        "@del-orch:confirm".into(),
                    ));
                }
                if cancel_x + 10 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(cancel_x, padded.y + row, 10, 1),
                        "@del-orch:cancel".into(),
                    ));
                }
            }
        }
        OverlayModel::ConfirmDeleteRemote { .. } => {
            // Button line at index 4: "      " (6) + "  Delete  " (10) + "    " (4) + "  Cancel  " (10).
            let row = 4u16;
            if row < padded.height {
                let del_x = padded.x + 6;
                let cancel_x = del_x + 10 + 4;
                if del_x + 10 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(del_x, padded.y + row, 10, 1),
                        "@remote-del:confirm".into(),
                    ));
                }
                if cancel_x + 10 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(cancel_x, padded.y + row, 10, 1),
                        "@remote-del:cancel".into(),
                    ));
                }
            }
        }
        OverlayModel::ConfirmRemoveAgent { .. } => {
            // Button line is at index 4: "      " (6) + "  Remove  " (10) + "    " (4) + "  Cancel  " (10).
            let row = 4u16;
            if row < padded.height {
                let rm_x = padded.x + 6;
                let cancel_x = rm_x + 10 + 4;
                if rm_x + 10 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(rm_x, padded.y + row, 10, 1),
                        "@rm-agent:confirm".into(),
                    ));
                }
                if cancel_x + 10 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(cancel_x, padded.y + row, 10, 1),
                        "@rm-agent:cancel".into(),
                    ));
                }
            }
        }
        OverlayModel::Plugins { items, .. } => {
            // Header takes 2 lines (0..2); each plugin item renders 2 lines (row + cmd).
            for i in 0..items.len() {
                let row = (2 + i * 2) as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(
                            padded.x,
                            padded.y + row,
                            padded.width,
                            2.min(padded.height - row),
                        ),
                        format!("@plugin:install:{i}"),
                    ));
                }
            }
        }
        OverlayModel::ConfirmQuit { .. } => {
            // Button line is at index 4: "      " (6) + "   OK   " (8) + "    " (4) + " Cancel " (8).
            let row = 4u16;
            if row < padded.height {
                let ok_x = padded.x + 6;
                let cancel_x = ok_x + 8 + 4;
                if ok_x + 8 <= padded.right() {
                    overlay_hits.push((Rect::new(ok_x, padded.y + row, 8, 1), "@quit:ok".into()));
                }
                if cancel_x + 8 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(cancel_x, padded.y + row, 8, 1),
                        "@quit:cancel".into(),
                    ));
                }
            }
        }
        OverlayModel::Settings { switches, .. } => {
            let visible_y = |row: u16| -> Option<u16> {
                row.checked_sub(scroll_y)
                    .filter(|r| *r < padded.height)
                    .map(|r| padded.y + r)
            };
            for i in 0..ThemeAccentPreset::ALL.len() {
                let row = (3 + i) as u16;
                if let Some(y) = visible_y(row) {
                    overlay_hits.push((
                        Rect::new(padded.x, y, padded.width, 1),
                        format!("@settings:accent:{i}"),
                    ));
                }
            }
            let hex_row = (3 + ThemeAccentPreset::ALL.len()) as u16;
            if let Some(y) = visible_y(hex_row) {
                overlay_hits.push((
                    Rect::new(padded.x, y, padded.width, 1),
                    "@settings:hex".into(),
                ));
            }
            let nav_row = hex_row + 1;
            if let Some(y) = visible_y(nav_row) {
                overlay_hits.push((
                    Rect::new(padded.x, y, padded.width, 1),
                    "@settings:nav-color".into(),
                ));
            }
            let bg_row = hex_row + 2;
            if let Some(y) = visible_y(bg_row) {
                overlay_hits.push((
                    Rect::new(padded.x, y, padded.width, 1),
                    "@settings:bg-color".into(),
                ));
            }
            if let Some(y) = visible_y(hex_row + 3) {
                let row = Rect::new(padded.x, y, padded.width, 1);
                overlay_hits.push((row, "@settings:reset-theme".into()));
            }
            // hex_row +4 Auto, +5 System stats, +6 Usage button, +7 blank,
            // +8 MCP header, +9 toggle, +10 port, +11 blank, +12 plugins.
            let auto_row = hex_row + 4;
            if let Some(y) = visible_y(auto_row) {
                overlay_hits.push((
                    Rect::new(padded.x, y, padded.width, 1),
                    "@settings:auto-mode".into(),
                ));
            }
            let system_row = hex_row + 5;
            if let Some(y) = visible_y(system_row) {
                overlay_hits.push((
                    Rect::new(padded.x, y, padded.width, 1),
                    "@settings:system-stats".into(),
                ));
            }
            let usage_row = hex_row + 6;
            if let Some(y) = visible_y(usage_row) {
                overlay_hits.push((
                    Rect::new(padded.x, y, padded.width, 1),
                    "@settings:usage-button".into(),
                ));
            }
            let mcp_toggle_row = hex_row + 9;
            if let Some(y) = visible_y(mcp_toggle_row) {
                overlay_hits.push((
                    Rect::new(padded.x, y, padded.width, 1),
                    "@settings:mcp-toggle".into(),
                ));
            }
            let mcp_port_row = hex_row + 10;
            if let Some(y) = visible_y(mcp_port_row) {
                overlay_hits.push((
                    Rect::new(padded.x, y, padded.width, 1),
                    "@settings:mcp-port".into(),
                ));
            }
            let plug_row = hex_row + 12;
            if let Some(y) = visible_y(plug_row) {
                overlay_hits.push((
                    Rect::new(padded.x, y, padded.width, 1),
                    "@settings:plugins".into(),
                ));
            }
            for i in 0..switches.len() {
                if let Some(y) = visible_y(plug_row + 3 + i as u16) {
                    overlay_hits.push((
                        Rect::new(padded.x, y, padded.width, 1),
                        format!("@settings:feature:{i}"),
                    ));
                }
            }
        }
        OverlayModel::FolderPicker {
            current_dir,
            entries,
            selected,
            creating_folder: false,
            error,
            ..
        } => {
            if padded.height > 0 {
                overlay_hits.push((
                    Rect::new(padded.x, padded.y, padded.width, 1),
                    "@fp:path".into(),
                ));
            }
            let max_visible = 12usize;
            let total = entries.len();
            let sel = if total == 0 {
                0
            } else {
                (*selected).min(total - 1)
            };
            let win_start = if sel >= max_visible {
                sel + 1 - max_visible
            } else {
                0
            };
            let win_end = (win_start + max_visible).min(total);
            let shown_rows = (win_end - win_start).max(1);
            for (vi, idx) in (win_start..win_end).enumerate() {
                let row = (2 + vi) as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@fp:row:{idx}"),
                    ));
                }
            }
            let err_rows = error.map(|e| 1 + wrap_plain(e, 72).len()).unwrap_or(0);
            let btn_row = (2 + shown_rows + err_rows + 1) as u16;
            if btn_row < padded.height {
                let mut x = padded.x;
                for (label, token) in folder_picker_buttons(current_dir) {
                    let w = str_width(&label) as u16;
                    overlay_hits.push((Rect::new(x, padded.y + btn_row, w, 1), token.into()));
                    x += w + 2;
                }
            }
        }
        OverlayModel::ProjectsList {
            items, selected, ..
        } => {
            let max_visible = 12usize;
            let total = items.len();
            let sel = if total == 0 {
                0
            } else {
                (*selected).min(total - 1)
            };
            let win_start = if sel >= max_visible {
                sel + 1 - max_visible
            } else {
                0
            };
            let win_end = (win_start + max_visible).min(total);
            let shown_rows = (win_end - win_start).max(1);
            for (vi, idx) in (win_start..win_end).enumerate() {
                let row = (2 + vi) as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@plist:{idx}"),
                    ));
                }
            }
            let btn_row = (2 + shown_rows + 1) as u16;
            if btn_row < padded.height {
                overlay_hits.push((
                    Rect::new(padded.x, padded.y + btn_row, 15, 1),
                    "@plist:new".into(),
                ));
            }
        }
        OverlayModel::ToolbarScopePicker { selected, items } => {
            let max_visible = 10usize;
            let sel = (*selected).min(items.len().saturating_sub(1));
            let win_start = if sel >= max_visible {
                sel + 1 - max_visible
            } else {
                0
            };
            let win_end = (win_start + max_visible).min(items.len());
            for (vi, idx) in (win_start..win_end).enumerate() {
                let row = (2 + vi) as u16;
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@tbscope:{idx}"),
                    ));
                }
            }
        }
        OverlayModel::TaskManager(view) => {
            let (entries, win_start, win_end) = task_manager_layout(view);
            let stop_col = padded.width.saturating_sub(6);
            for (vi, entry) in entries[win_start..win_end].iter().enumerate() {
                let row = 2 + vi as u16;
                if row >= padded.height {
                    break;
                }
                match entry {
                    TaskManagerEntry::AgentRow { idx, .. } => {
                        let task_id = &view.rows[*idx].task_id;
                        overlay_hits.push((
                            Rect::new(padded.x + stop_col, padded.y + row, 6, 1),
                            format!("@tm:kill:{task_id}"),
                        ));
                        overlay_hits.push((
                            Rect::new(padded.x, padded.y + row, padded.width, 1),
                            format!("@tm:open:{task_id}"),
                        ));
                    }
                    TaskManagerEntry::SpawnedRow { idx, .. } => {
                        let sp = &view.spawned[*idx];
                        overlay_hits.push((
                            Rect::new(padded.x + stop_col, padded.y + row, 6, 1),
                            format!("@tm:spawned:kill:{}", sp.pid),
                        ));
                        overlay_hits.push((
                            Rect::new(padded.x, padded.y + row, padded.width, 1),
                            format!("@tm:spawned:open:{}", sp.owner_tab_id),
                        ));
                    }
                    _ => {}
                }
            }
        }
        OverlayModel::CustomDialog {
            body,
            fields,
            buttons,
            ..
        } => {
            let body_rows = dialog_body_lines(body).len() as u16;
            let fields_start = body_rows + 1;
            for i in 0..fields.len() {
                let label_row = fields_start + (i as u16) * 2;
                let start = label_row.max(scroll_y);
                let end = (label_row + 2).min(scroll_y.saturating_add(padded.height));
                if start < end {
                    overlay_hits.push((
                        Rect::new(
                            padded.x,
                            padded.y + (start - scroll_y),
                            padded.width,
                            end - start,
                        ),
                        format!("@dialog:field:{i}"),
                    ));
                }
            }
            let buttons_start = fields_start + (fields.len() as u16) * 2 + 1;
            for i in 0..buttons.len() {
                let row = buttons_start + i as u16;
                if row >= scroll_y && row < scroll_y.saturating_add(padded.height) {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + (row - scroll_y), padded.width, 1),
                        format!("@dialog:btn:{i}"),
                    ));
                }
            }
        }
        OverlayModel::ConfirmDialogCommand { .. } => {
            let row = 6u16;
            if row < padded.height {
                let run_x = padded.x + 6;
                let cancel_x = run_x + 12 + 4;
                if run_x + 12 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(run_x, padded.y + row, 12, 1),
                        "@dlgcmd:confirm".into(),
                    ));
                }
                if cancel_x + 10 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(cancel_x, padded.y + row, 10, 1),
                        "@dlgcmd:cancel".into(),
                    ));
                }
            }
        }
        OverlayModel::RemoteEditor { error, .. } => {
            for (field, row) in [(0u8, 0u16), (1, 3), (2, 6), (3, 9), (4, 12), (5, 15)] {
                if row < padded.height {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + row, padded.width, 1),
                        format!("@remote-ed:field:{field}"),
                    ));
                }
            }
            let err_rows = usize::from(error.is_some());
            let btn_row = (17 + err_rows) as u16;
            if btn_row < padded.height {
                if padded.x + 8 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(padded.x, padded.y + btn_row, 8, 1),
                        "@remote-ed:save".into(),
                    ));
                }
                if padded.x + 19 <= padded.right() {
                    overlay_hits.push((
                        Rect::new(padded.x + 11, padded.y + btn_row, 8, 1),
                        "@remote-ed:cancel".into(),
                    ));
                }
            }
        }
        OverlayModel::ToolbarEditor { error, .. } => {
            let err_rows = usize::from(error.is_some());
            for (i, (name, _)) in TOOLBAR_ICONS.iter().enumerate() {
                let x = (i % ICONS_PER_ROW * ICON_CELL_W) as u16;
                let y = 7 + (i / ICONS_PER_ROW) as u16;
                if y < padded.height && x + ICON_CELL_W as u16 <= padded.width {
                    overlay_hits.push((
                        Rect::new(padded.x + x, padded.y + y, ICON_CELL_W as u16, 1),
                        format!("@tbed:icon:{name}"),
                    ));
                }
            }
            let btn_row = (16 + err_rows) as u16;
            if btn_row < padded.height {
                overlay_hits.push((
                    Rect::new(padded.x, padded.y + btn_row, 8, 1),
                    "@tbed:save".into(),
                ));
                overlay_hits.push((
                    Rect::new(padded.x + 11, padded.y + btn_row, 8, 1),
                    "@tbed:cancel".into(),
                ));
            }
        }
        _ => {}
    }
    overlay_hits
}

const ICONS_PER_ROW: usize = 19;
const ICON_CELL_W: usize = 4;

/// One row of the predefined icons in the Action Ribbon button editor.
fn icon_palette_row(row: usize, current: &str, theme: &Theme) -> Line<'static> {
    let current = resolve_toolbar_icon(current).trim();
    let cells = TOOLBAR_ICONS
        .iter()
        .skip(row * ICONS_PER_ROW)
        .take(ICONS_PER_ROW)
        .map(|(_, glyph)| {
            let style = if *glyph == current {
                Style::new()
                    .bg(theme.accent)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(theme.text)
            };
            Span::styled(crate::text::fit(&format!(" {glyph}"), ICON_CELL_W), style)
        });
    Line::from(cells.collect::<Vec<_>>())
}

/// Spans rendering a single-line text value with an inline block cursor at
/// `cursor` (character index). The visible window scrolls horizontally to keep
/// the cursor in view; `max_chars` bounds the display width.
pub(crate) fn input_spans(
    value: &str,
    cursor: usize,
    max_chars: usize,
    text_style: Style,
    cursor_style: Style,
    ellipsis_style: Style,
) -> Vec<Span<'static>> {
    let chars: Vec<char> = value.chars().collect();
    let len = chars.len();
    let cursor = cursor.min(len);
    let max_chars = max_chars.max(2);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let cursor_at_end = cursor == len;
    if len + usize::from(cursor_at_end) <= max_chars {
        for (i, ch) in chars.iter().enumerate() {
            if i == cursor {
                spans.push(Span::styled(ch.to_string(), cursor_style));
            } else {
                spans.push(Span::styled(ch.to_string(), text_style));
            }
        }
        if cursor_at_end {
            spans.push(Span::styled(" ", cursor_style));
        }
        return spans;
    }
    // Reserve one cell on each side for ellipsis markers.
    let win = max_chars.saturating_sub(2).max(1);
    let start;
    let end;
    if cursor_at_end {
        end = len;
        start = len.saturating_sub(win);
    } else {
        let mut st = cursor.saturating_sub(win / 2);
        if st + win > len {
            st = len.saturating_sub(win);
        }
        start = st;
        end = (start + win).min(len);
    }
    if start > 0 {
        spans.push(Span::styled("…", ellipsis_style));
    }
    for (i, ch) in chars.iter().enumerate().take(end).skip(start) {
        if i == cursor {
            spans.push(Span::styled(ch.to_string(), cursor_style));
        } else {
            spans.push(Span::styled(ch.to_string(), text_style));
        }
    }
    if cursor_at_end {
        spans.push(Span::styled(" ", cursor_style));
    }
    if end < len {
        spans.push(Span::styled("…", ellipsis_style));
    }
    spans
}

pub(crate) fn input_cursor_style(theme: &Theme) -> Style {
    Style::new()
        .bg(theme.accent)
        .fg(theme.terminal_bg)
        .add_modifier(Modifier::BOLD)
}

fn dialog_input_line(value: &str, cursor: usize, theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::styled(
        "▸ ",
        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
    )];
    spans.extend(input_spans(
        value,
        cursor,
        60,
        Style::new().bg(theme.selection_bg).fg(theme.bright),
        input_cursor_style(theme),
        Style::new().fg(theme.dim),
    ));
    Line::from(spans)
}

fn new_thread_overlay(
    model: &NewThreadModel<'_>,
    theme: &Theme,
) -> (&'static str, u16, Vec<Line<'static>>) {
    match model.step {
        DialogStep::Name => {
            let mut lines = vec![
                plain_line("Thread name", Style::new().fg(theme.muted)),
                Line::default(),
                dialog_input_line(model.name, model.name_cursor, theme),
            ];
            if let Some(err) = model.error {
                lines.push(Line::default());
                lines.push(plain_line(
                    format!("✗ {err}"),
                    Style::new().fg(theme.danger).add_modifier(Modifier::BOLD),
                ));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "Enter next · Esc cancel",
                Style::new().fg(theme.dim),
            ));
            ("New orchestration · Name", 64, lines)
        }
        DialogStep::Agent => {
            let mut lines = Vec::new();
            for (i, item) in model.items.iter().enumerate() {
                let is_sel = i == model.selected_agent;
                let marker = if is_sel { "▸ " } else { "  " };
                let name = format!("{marker}{}", item.name);
                let name = format!("{name:<16}");
                let cmd = format!("{:<18}", ellipsize(item.command, 18));
                let mut spans = vec![
                    Span::styled(
                        name,
                        if is_sel {
                            Style::new()
                                .bg(theme.selection_bg)
                                .fg(theme.selection_fg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(theme.text).add_modifier(Modifier::BOLD)
                        },
                    ),
                    Span::styled(format!("{cmd} "), Style::new().fg(theme.info)),
                ];
                if item.available {
                    spans.push(Span::styled(
                        item.description.to_string(),
                        Style::new().fg(theme.muted),
                    ));
                } else {
                    spans.push(Span::styled(
                        format!("{} (not found on PATH)", ellipsize(item.description, 28)),
                        Style::new().fg(theme.warning),
                    ));
                }
                lines.push(Line::from(spans));
            }
            lines.push(Line::default());
            lines.push(plain_line(
                "↑↓ choose · Enter next · Esc back",
                Style::new().fg(theme.dim),
            ));
            ("New orchestration · Agent", 86, lines)
        }
        DialogStep::Prompt => {
            let mut lines = vec![
                plain_line(
                    format!("What should {} do? (optional)", model.agent),
                    Style::new().fg(theme.muted),
                ),
                Line::default(),
                dialog_input_line(model.prompt, model.prompt_cursor, theme),
                Line::default(),
            ];
            if model.worktree_enabled {
                let mark = if model.worktree { "[x]" } else { "[ ]" };
                let color = if model.worktree {
                    theme.success
                } else {
                    theme.muted
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{mark} "),
                        Style::new().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "Isolated git worktree + branch konsol/<slug>",
                        Style::new().fg(if model.worktree {
                            theme.text
                        } else {
                            theme.muted
                        }),
                    ),
                ]));
            } else {
                lines.push(Line::from(Span::styled(
                    "[–] Isolated git worktree · workspace is not a git repository",
                    Style::new().fg(theme.dim),
                )));
            }
            if let Some(err) = model.error {
                lines.push(Line::default());
                lines.push(plain_line(
                    format!("✗ {err}"),
                    Style::new().fg(theme.danger).add_modifier(Modifier::BOLD),
                ));
            }
            lines.push(Line::default());
            let hint = if model.worktree_enabled {
                "Enter start · Tab toggle worktree · Esc back"
            } else {
                "Enter start · Esc back"
            };
            lines.push(plain_line(hint, Style::new().fg(theme.dim)));
            ("New orchestration · Prompt", 78, lines)
        }
    }
}

fn layout_input_line(value: &str, cursor: usize, theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::styled(
        "▸ ",
        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
    )];
    spans.extend(input_spans(
        value,
        cursor,
        60,
        Style::new().bg(theme.selection_bg).fg(theme.bright),
        input_cursor_style(theme),
        Style::new().fg(theme.dim),
    ));
    Line::from(spans)
}

fn help_lines(theme: &Theme, width: usize) -> Vec<Line<'static>> {
    const HELP: &[(&str, &str)] = &[
        ("TABS", ""),
        (
            "Click  tab / ×",
            "Select a tab · close tab or delete orchestration with ×",
        ),
        (
            "Right-click  tab/orch",
            "Rename a shell tab or orchestration",
        ),
        ("Ctrl+B  1..9 / n / p", "Switch tab / next / previous"),
        (
            "Ctrl+B  c / o / x / r",
            "New shell / new agent / close / rename",
        ),
        ("LAYOUT", ""),
        (
            "Ctrl+B  h / l / Tab",
            "Focus left / right panel / cycle focus",
        ),
        ("Ctrl+B  z", "Zoom terminal (hide sidebars)"),
        (
            "Ctrl+B  [ ]   { }",
            "Shrink / grow left panel · right panel",
        ),
        (
            "◀ top bar / drag divider",
            "Collapse or expand the left menu · drag its right border to resize it",
        ),
        (
            "Action bar ✎",
            "Edit mode: drag reorder · × delete · click edit · Esc exit · click outside exits · ▸ scope switches General/project",
        ),
        (
            "Orchestration",
            "N queue next goal · G start next (Fresh+Summary / Keep Lead) · buttons also clickable",
        ),
        ("AGENTS", ""),
        (
            "Ctrl+B  f",
            "Search tabs, tasks, past conversations and commands",
        ),
        ("Ctrl+B  /  /  k", "Search this tab / list its links"),
        ("Ctrl+click", "Open the link under the mouse"),
        (
            "Ctrl+B  i  /  W",
            "Prompts that wait for a busy agent / clean up worktrees",
        ),
        ("Ctrl+B  w", "Go to the next agent that waits for you"),
        ("Ctrl+B  u", "Undo a turn: put the files back as they were"),
        ("Ctrl+B  v", "Editor; Ctrl+P there opens a file"),
        (
            "Editor",
            "Ctrl+S save, Ctrl+F find, Ctrl+R replace, Ctrl+G line",
        ),
        (
            "Editor",
            "Ctrl+Z / Y undo / redo, Ctrl+X / C / V, Ctrl+W close",
        ),
        (
            "Editor",
            "Alt+Up/Down move lines, Ctrl+/ comment, Ctrl+D select word",
        ),
        (
            "Files list",
            "Enter open, . hidden files, m or right-click menu",
        ),
        (
            "Action button",
            "right-click: stop, restart, show its shell",
        ),
        (
            "Ctrl+B  g / s",
            "GitHub pull requests and issues / scheduled tasks",
        ),
        ("Ctrl+B  e", "Agent profiles (second account) and fallback"),
        ("SIDEBARS", ""),
        ("↑↓ or j k · Enter", "Select and open a tab, task or action"),
        (
            "Mouse",
            "Click tabs, ×, +, buttons, overlay rows; wheel scrolls",
        ),
        ("TERMINAL", ""),
        (
            "type · wheel",
            "Type into terminal · scroll back with wheel",
        ),
        (
            "Drag  /  Shift+Drag",
            "Select text in shell or orchestration & auto-copy (Shift overrides TUI mouse)",
        ),
        (
            "Ctrl+B  y  /  P",
            "Copy visible pane text to clipboard / open Plugins (ACP installer)",
        ),
        (
            "Ctrl+Esc / Ctrl+Q",
            "Open Quit confirmation dialog from anywhere",
        ),
        (
            "Ctrl+B  L / m / ? / q",
            "Force full screen refresh / MCP info / help / quit dialog",
        ),
    ];
    let mut lines = Vec::new();
    for (key, desc) in HELP {
        if desc.is_empty() {
            lines.push(plain_line(
                key.to_string(),
                Style::new().fg(theme.purple).add_modifier(Modifier::BOLD),
            ));
            continue;
        }
        let key_col = format!("  {key:<22}");
        let _ = width;
        lines.push(Line::from(vec![
            Span::styled(key_col, Style::new().fg(theme.accent)),
            Span::styled((*desc).to_string(), Style::new().fg(theme.text)),
        ]));
    }
    lines
}

// Keep the `Side` / `Tone` imports meaningful for downstream features.
#[allow(dead_code)]
fn _tone_marker(side: Side) -> Tone {
    match side {
        Side::Left => Tone::Accent,
        Side::Right => Tone::Info,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use konsol_core::Focus;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn renders_acp_transcript_and_prompt_input() {
        let theme = Theme::dark();
        let entries = crate::Transcript::from(vec![
            TranscriptEntry {
                at: "10:00:00".into(),
                kind: TranscriptKind::Prompt,
                title: None,
                text: "Implement search".into(),
                tone: Tone::Accent,
                status: None,
                call_id: None,
            },
            TranscriptEntry {
                at: "10:00:01".into(),
                kind: TranscriptKind::ToolCall,
                title: Some("Edit src/search.rs".into()),
                text: "src/search.rs".into(),
                tone: Tone::Info,
                status: Some("completed".into()),
                call_id: Some("tc-1".into()),
            },
            TranscriptEntry {
                at: "10:00:02".into(),
                kind: TranscriptKind::Message,
                title: None,
                text: "Done! Added **pagination**.".into(),
                tone: Tone::Success,
                status: None,
                call_id: None,
            },
        ]);
        let model = ScreenModel {
            theme: &theme,
            brand: "konsol",
            tabs: vec![TabChip {
                id: "tab-1",
                title: "API",
                alive: true,
                active: true,
                attention: None,
            }],
            active_tab: 0,
            toolbar: ToolbarView::default(),
            left: None,
            right: None,
            center: Some(CenterModel {
                title: "API",
                program: "opencode [acp]",
                handle: None,
                transcript: Some(AcpTranscriptView {
                    pinned_top: None,
                    entries: &entries,
                    scroll: 0,
                    input: "add tests",
                    input_cursor: 9,
                    pending_permissions: 1,
                    session_id: Some("sess-42"),
                }),
                orchestration: None,
                project: None,
                editor: None,
                error: None,
                focused: true,
                status_text: "acp ready",
                status_tone: Tone::Success,
            }),
            focus: Focus::Center,
            prefix: false,
            zoom: true,
            left_collapsed: false,
            hint: "hint",
            right_status: "mcp",
            toast: None,
            overlay: None,
            overlay_scroll: 0,
            overlay_follow_focus: true,
            left_width: 26,
            right_width: 30,
            selection: None,
            plugins_installed: 0,
            plugins_total: 0,
            deployed_tasks: 0,
        };
        let backend = TestBackend::new(90, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                draw(f, &model);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(screen.contains("sess-42"), "missing session id:\n{screen}");
        assert!(
            screen.contains("permission request"),
            "missing perm banner:\n{screen}"
        );
        assert!(
            screen.contains("Implement search"),
            "missing prompt:\n{screen}"
        );
        assert!(
            screen.contains("Edit src/search.rs"),
            "missing tool:\n{screen}"
        );
        assert!(screen.contains("add tests"), "missing input box:\n{screen}");
    }

    /// The straightforward layout of the whole transcript that the cached one
    /// must match exactly.
    fn reference_lines(
        entries: &[TranscriptEntry],
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        for entry in entries {
            out.push(transcript_header(entry, width, theme));
            if !entry.text.trim().is_empty() {
                for line in wrap_plain(&entry.text, width.saturating_sub(4).max(8)) {
                    out.push(plain_line(
                        format!("    {line}"),
                        transcript_body_style(entry, theme),
                    ));
                }
            }
            out.push(Line::default());
        }
        out
    }

    #[test]
    fn cached_transcript_matches_full_layout() {
        let theme = Theme::dark();
        // Small deterministic generator (xorshift).
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut rnd = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let words = [
            "lorem",
            "a",
            "世界",
            "🚀",
            "⚙️",
            "x\ty",
            "\n",
            "\n\n",
            "verylongwordwithoutanybreaks",
            " ",
        ];
        let kinds = [
            TranscriptKind::Prompt,
            TranscriptKind::Thought,
            TranscriptKind::Message,
            TranscriptKind::ToolCall,
            TranscriptKind::Error,
        ];
        let mut transcript = crate::Transcript::default();
        let (mut width, mut height) = (80u16, 24u16);
        for step in 0..3000 {
            // Start over regularly: laying out everything for the comparison is slow.
            if step % 150 == 0 {
                transcript = crate::Transcript::default();
            }
            let text: String = (0..rnd(40))
                .map(|_| format!("{} ", words[rnd(words.len())]))
                .collect();
            match rnd(12) {
                0..=3 => transcript.push(TranscriptEntry {
                    at: "10:00".into(),
                    kind: kinds[rnd(kinds.len())],
                    title: (rnd(2) == 0).then(|| "Some title".repeat(rnd(12))),
                    text,
                    tone: Tone::Info,
                    status: None,
                    call_id: Some(rnd(50).to_string()),
                }),
                4..=6 => {
                    if let Some(last) = transcript.last_mut() {
                        last.text.push_str(&text);
                    }
                }
                7 => {
                    let id = rnd(50).to_string();
                    if let Some(e) = transcript.find_last_mut(|e| e.call_id.as_deref() == Some(&id))
                    {
                        e.text = text;
                        e.status = Some("completed".into());
                    }
                }
                8 if rnd(20) == 0 => transcript.drop_oldest(rnd(30)),
                9 if rnd(6) == 0 => {
                    width = 12 + rnd(110) as u16;
                    height = 1 + rnd(40) as u16;
                }
                _ => {}
            }
            let area = Rect::new(0, 0, width, height);
            let wrap_w = width.saturating_sub(2).max(8) as usize;
            let mut all = Vec::new();
            let session = (step % 3 == 0).then_some("s-1");
            if let Some(sid) = session {
                all.push(Line::from(vec![
                    Span::styled(
                        "  ACP ",
                        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("session {sid}"), Style::new().fg(theme.dim)),
                ]));
                all.push(Line::default());
            }
            if transcript.is_empty() {
                continue;
            }
            all.extend(reference_lines(&transcript, wrap_w, &theme));
            let body_h = height.saturating_sub(if height >= 4 { 2 } else { 0 });
            let max = all.len().saturating_sub(body_h as usize);
            let scroll = [0, rnd(10), rnd(all.len() + 5)][rnd(3)];
            let pinned_top = (rnd(4) == 0).then(|| rnd(max + 3));
            let top = pinned_top.map_or(max.saturating_sub(scroll), |t| t.min(max));

            let mut expected = Buffer::empty(Rect::new(0, 0, width, body_h));
            let visible: Vec<_> = all.into_iter().skip(top).take(body_h as usize).collect();
            ratatui::widgets::Widget::render(
                Paragraph::new(Text::from(visible))
                    .style(Style::new().bg(theme.terminal_bg).fg(theme.terminal_fg)),
                expected.area,
                &mut expected,
            );
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| {
                    let view = AcpTranscriptView {
                        entries: &transcript,
                        scroll,
                        pinned_top,
                        input: "",
                        input_cursor: 0,
                        pending_permissions: 0,
                        session_id: session,
                    };
                    let got = render_acp_transcript(frame, area, &view, false, &theme);
                    assert_eq!((got.top, got.max_top), (top, max), "step {step}");
                    for y in 0..body_h {
                        for x in 0..width {
                            assert_eq!(
                                frame.buffer_mut()[(x, y)],
                                expected[(x, y)],
                                "step {step} at {x},{y}"
                            );
                        }
                    }
                })
                .unwrap();
        }
        assert!(transcript.len() > 20);
    }
}
