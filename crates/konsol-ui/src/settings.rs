//! The Settings dialog: pages at the left, the settings of one page at the
//! right and an explanation of the chosen one below.
//!
//! A setting is known by its number: the accent colors come first, then the
//! ones in [`Row`], then the switches and last the terminal colors.

use konsol_core::ThemeAccentPreset;
use konsol_core::parse_hex_rgb;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::render::{input_cursor_style, input_spans};
use crate::text::{ellipsize, plain_line, str_width, wrap_plain};
use crate::theme::Theme;

pub(crate) const WIDTH: u16 = 84;
const PAGE_WIDTH: usize = 14;
const LABEL: usize = 22;
/// Lines for the explanation.
const TEXT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Appearance,
    Window,
    Agents,
    Terminals,
    Projects,
    Server,
}

impl Page {
    pub const ALL: [Page; 6] = [
        Page::Appearance,
        Page::Window,
        Page::Agents,
        Page::Terminals,
        Page::Projects,
        Page::Server,
    ];

    fn label(self) -> &'static str {
        match self {
            Page::Appearance => "Appearance",
            Page::Window => "Window",
            Page::Agents => "Agents",
            Page::Terminals => "Terminals",
            Page::Projects => "Projects",
            Page::Server => "MCP server",
        }
    }
}

const PRESETS: usize = ThemeAccentPreset::ALL.len();

/// Numbers of the settings between the accent colors and the switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Accent = PRESETS as isize,
    Navigation,
    Background,
    ResetTheme,
    AutoMode,
    SystemStats,
    UsageButton,
    Server,
    Port,
    Plugins,
}

/// Number of the first switch.
pub const SWITCHES: usize = Row::Plugins as usize + 1;

/// The settings of `page` in their order; `switches` has the page of each.
pub fn rows(page: Page, switches: &[Page]) -> Vec<usize> {
    let mut rows: Vec<usize> = match page {
        Page::Appearance => {
            let last = SWITCHES + switches.len();
            (0..=Row::ResetTheme as usize).chain([last]).collect()
        }
        Page::Window => vec![Row::SystemStats as usize, Row::UsageButton as usize],
        Page::Agents => vec![Row::AutoMode as usize],
        Page::Terminals | Page::Projects => Vec::new(),
        Page::Server => vec![Row::Server as usize, Row::Port as usize],
    };
    let own = switches.iter().enumerate().filter(|(_, p)| **p == page);
    rows.extend(own.map(|(i, _)| SWITCHES + i));
    if page == Page::Agents {
        rows.push(Row::Plugins as usize);
    }
    rows
}

pub fn page_of(row: usize, switches: &[Page]) -> Page {
    let has = |page: &Page| rows(*page, switches).contains(&row);
    Page::ALL.into_iter().find(has).unwrap_or(Page::Appearance)
}

/// The setting `step` places away, also on the next page.
pub fn neighbor(row: usize, step: isize, switches: &[Page]) -> usize {
    let all: Vec<usize> = Page::ALL.iter().flat_map(|p| rows(*p, switches)).collect();
    let at = all.iter().position(|r| *r == row).unwrap_or(0);
    all[at.saturating_add_signed(step).min(all.len() - 1)]
}

/// First setting of the page `step` places away, around the ends.
pub fn neighbor_page(row: usize, step: isize, switches: &[Page]) -> usize {
    let at = page_of(row, switches) as isize + step;
    let page = Page::ALL[at.rem_euclid(Page::ALL.len() as isize) as usize];
    rows(page, switches)[0]
}

pub struct Switch {
    pub label: &'static str,
    pub page: Page,
    pub on: bool,
    /// What it means to be on and off.
    pub text: [&'static str; 2],
}

pub struct SettingsView<'a> {
    pub version: &'a str,
    pub config_path: &'a str,
    pub accent: &'a str,
    pub nav_color: &'a str,
    pub bg_color: &'a str,
    pub terminal_colors: &'a str,
    pub mcp_enabled: bool,
    pub mcp_host: &'a str,
    pub mcp_port_input: &'a str,
    pub mcp_port_cursor: usize,
    pub editing_port: bool,
    pub mcp_active_url: Option<&'a str>,
    pub auto_mode: bool,
    pub show_system_stats: bool,
    pub show_usage_button: bool,
    pub switches: Vec<Switch>,
    pub selected: usize,
    pub plugins_installed: usize,
    pub plugins_total: usize,
    pub error: Option<&'a str>,
}

/// State and explanation of a setting.
enum Value {
    Switch(bool, [&'static str; 2]),
    Color(Option<(u8, u8, u8)>, String, &'static str),
    Text(String, String),
}

impl SettingsView<'_> {
    fn pages(&self) -> Vec<Page> {
        self.switches.iter().map(|s| s.page).collect()
    }

    /// Settings of the open page; `None` is an empty line.
    fn shown(&self) -> Vec<Option<usize>> {
        let pages = self.pages();
        let mut out = Vec::new();
        for row in rows(page_of(self.selected, &pages), &pages) {
            if row == PRESETS {
                out.push(None);
            }
            out.push(Some(row));
        }
        out
    }

    /// Line of the chosen setting within the dialog.
    pub(crate) fn focus(&self) -> u16 {
        let shown = self.shown();
        let at = shown.iter().position(|r| *r == Some(self.selected));
        at.unwrap_or(0) as u16
    }

    fn setting(&self, row: usize) -> (&'static str, Value) {
        let color = |text: &str, about| Value::Color(parse_hex_rgb(text), text.to_string(), about);
        const PICK: &str = "Enter opens the color picker.";
        if let Some(preset) = ThemeAccentPreset::ALL.get(row) {
            let on = ThemeAccentPreset::parse(self.accent) == Some(*preset);
            let mark = if on { "✓ in use" } else { "" };
            let about = "Color of borders, the focus and active parts. Enter uses it.";
            let value = Value::Color(Some(preset.rgb()), mark.to_string(), about);
            return (preset.label(), value);
        }
        if let Some(s) = row.checked_sub(SWITCHES).and_then(|i| self.switches.get(i)) {
            return (s.label, Value::Switch(s.on, s.text));
        }
        let text = |value: &str, about: &str| Value::Text(value.to_string(), about.to_string());
        match row {
            r if r == Row::Accent as usize => match parse_hex_rgb(self.accent) {
                Some(_) => ("Own accent color", color(self.accent, PICK)),
                None => ("Own accent color", text("choose…", PICK)),
            },
            r if r == Row::Navigation as usize => ("Side bars", color(self.nav_color, PICK)),
            r if r == Row::Background as usize => ("Background", color(self.bg_color, PICK)),
            r if r == Row::ResetTheme as usize => {
                let about = "Back to the original colors. Your saved colors stay. Asks first.";
                ("Reset colors", text("reset…", about))
            }
            r if r == Row::AutoMode as usize => {
                let on = "normal work needs no approval; deleting your home or root folder, \
                          pushing and production still ask. Read-only agents stay read-only";
                let off = "you are asked whenever the rules of an agent want an approval";
                ("Auto mode", Value::Switch(self.auto_mode, [on, off]))
            }
            r if r == Row::SystemStats as usize => {
                let on = "CPU, memory and GPU in the top bar, and what each task uses";
                let text = [on, "nothing is measured or shown"];
                ("System stats", Value::Switch(self.show_system_stats, text))
            }
            r if r == Row::UsageButton as usize => {
                let on = "a button at the top right shows the limits of your agents";
                let text = [on, "no Usage button in the action bar"];
                ("Usage button", Value::Switch(self.show_usage_button, text))
            }
            r if r == Row::Server as usize => {
                let on = "agents can use Konsol's tools and report their state";
                let text = [on, "agents run without a connection to Konsol"];
                ("Server", Value::Switch(self.mcp_enabled, text))
            }
            r if r == Row::Port as usize => {
                let about = match (self.editing_port, self.mcp_active_url) {
                    (true, _) => "Enter saves and restarts the server, Esc cancels.".to_string(),
                    (_, Some(url)) => format!("Running at {url}. Enter changes the port."),
                    (_, None) => format!("Not running. Host {}.", self.mcp_host),
                };
                ("Port", Value::Text(self.mcp_port_input.to_string(), about))
            }
            r if r == Row::Plugins as usize => {
                let value = format!(
                    "{} of {} installed ›",
                    self.plugins_installed, self.plugins_total
                );
                let about = "Adapters that show an agent as a chat instead of its own screen.";
                ("ACP Plugins", Value::Text(value, about.to_string()))
            }
            _ => {
                let about = "How many colors your terminal shows. Change it if colors look wrong.";
                ("Terminal colors", text(self.terminal_colors, about))
            }
        }
    }

    pub(crate) fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let pages = self.pages();
        let open = page_of(self.selected, &pages);
        let bold = Modifier::BOLD;
        let shown = self.shown();
        // The dialog keeps its height on all pages.
        let height = Page::ALL
            .iter()
            .map(|p| rows(*p, &pages).len() + usize::from(*p == Page::Appearance))
            .max()
            .unwrap_or(0);
        let right = width.saturating_sub(PAGE_WIDTH + 2);
        let mut lines = Vec::new();
        for i in 0..height {
            let mut spans = match Page::ALL.get(i) {
                Some(page) => {
                    let style = if *page == open {
                        Style::new().fg(theme.accent).add_modifier(bold)
                    } else {
                        Style::new().fg(theme.muted)
                    };
                    let mark = if *page == open { "▍" } else { " " };
                    let text = format!("{mark}{:<w$}", page.label(), w = PAGE_WIDTH - 1);
                    vec![Span::styled(text, style)]
                }
                None => vec![Span::raw(" ".repeat(PAGE_WIDTH))],
            };
            spans.push(Span::styled("│ ", Style::new().fg(theme.border)));
            if let Some(row) = shown.get(i).copied().flatten() {
                spans.extend(self.row(row, right, theme));
            }
            lines.push(Line::from(spans));
        }
        let rule = format!("{}┴{}", "─".repeat(PAGE_WIDTH), "─".repeat(right + 1));
        lines.push(plain_line(rule, Style::new().fg(theme.border)));
        lines.extend(self.explanation(width, theme));
        let about = format!("Konsol v{} · {}", self.version, self.config_path);
        lines.push(plain_line(
            ellipsize(&about, width),
            Style::new().fg(theme.dim),
        ));
        lines
    }

    fn row(&self, row: usize, width: usize, theme: &Theme) -> Vec<Span<'static>> {
        let chosen = row == self.selected;
        let (label, value) = self.setting(row);
        let base = if chosen {
            Style::new().bg(theme.selection_bg)
        } else {
            Style::new()
        };
        let label_style = if chosen {
            base.fg(theme.selection_fg).add_modifier(Modifier::BOLD)
        } else {
            base.fg(theme.text)
        };
        let mark = if chosen { "▸ " } else { "  " };
        let mut spans = vec![
            Span::styled(mark, base.fg(theme.accent)),
            Span::styled(format!("{label:<LABEL$}"), label_style),
        ];
        match value {
            Value::Switch(true, _) => spans.push(Span::styled("● On", base.fg(theme.success))),
            Value::Switch(false, _) => spans.push(Span::styled("○ Off", base.fg(theme.muted))),
            Value::Color(rgb, text, _) => {
                if let Some((r, g, b)) = rgb {
                    spans.push(Span::styled("██ ", base.fg(Color::Rgb(r, g, b))));
                }
                spans.push(Span::styled(text, base.fg(theme.muted)));
            }
            Value::Text(..) if row == Row::Port as usize && self.editing_port => {
                spans.extend(input_spans(
                    self.mcp_port_input,
                    self.mcp_port_cursor,
                    16,
                    base.fg(theme.bright).add_modifier(Modifier::BOLD),
                    input_cursor_style(theme),
                    base.fg(theme.dim),
                ));
            }
            Value::Text(text, _) => spans.push(Span::styled(text, base.fg(theme.info))),
        }
        if chosen {
            let used: usize = spans.iter().map(|s| str_width(&s.content)).sum();
            spans.push(Span::styled(" ".repeat(width.saturating_sub(used)), base));
        }
        spans
    }

    fn explanation(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if let Some(error) = self.error {
            for text in wrap_plain(&format!("✗ {error}"), width) {
                lines.push(plain_line(text, Style::new().fg(theme.danger)));
            }
        } else {
            match self.setting(self.selected).1 {
                Value::Switch(on, [yes, no]) => {
                    for (name, now, text) in [("On   ", on, yes), ("Off  ", !on, no)] {
                        let color = if now { theme.text } else { theme.dim };
                        for (i, text) in wrap_plain(text, width.saturating_sub(5).max(10))
                            .into_iter()
                            .enumerate()
                        {
                            let name = if i == 0 { name } else { "     " };
                            let line = format!("{name}{text}");
                            lines.push(plain_line(line, Style::new().fg(color)));
                        }
                    }
                }
                Value::Color(_, _, text) => {
                    lines.push(plain_line(text.to_string(), Style::new().fg(theme.text)));
                }
                Value::Text(_, text) => {
                    for text in wrap_plain(&text, width) {
                        lines.push(plain_line(text, Style::new().fg(theme.text)));
                    }
                }
            }
        }
        lines.resize(TEXT, Line::default());
        lines
    }

    pub(crate) fn hits(&self, area: Rect, scroll: u16) -> Vec<(Rect, String)> {
        let line = |i: usize, x: u16, width: u16| {
            let y = (i as u16)
                .checked_sub(scroll)
                .filter(|y| *y < area.height)?;
            let rect = Rect::new(area.x + x, area.y + y, width, 1);
            Some(rect.intersection(area))
        };
        let left = PAGE_WIDTH as u16;
        let mut hits = Vec::new();
        for i in 0..Page::ALL.len() {
            hits.extend(line(i, 0, left).map(|r| (r, format!("@settings:page:{i}"))));
        }
        for (i, row) in self.shown().into_iter().enumerate() {
            let Some(row) = row else { continue };
            let token = match row {
                r if r < PRESETS => format!("@settings:accent:{r}"),
                r if r == Row::Accent as usize => "@settings:hex".into(),
                r if r == Row::Navigation as usize => "@settings:nav-color".into(),
                r if r == Row::Background as usize => "@settings:bg-color".into(),
                r if r == Row::ResetTheme as usize => "@settings:reset-theme".into(),
                r if r == Row::AutoMode as usize => "@settings:auto-mode".into(),
                r if r == Row::SystemStats as usize => "@settings:system-stats".into(),
                r if r == Row::UsageButton as usize => "@settings:usage-button".into(),
                r if r == Row::Server as usize => "@settings:mcp-toggle".into(),
                r if r == Row::Port as usize => "@settings:mcp-port".into(),
                r if r == Row::Plugins as usize => "@settings:plugins".into(),
                r if r < SWITCHES + self.switches.len() => {
                    format!("@settings:feature:{}", r - SWITCHES)
                }
                _ => "@settings:terminal-colors".into(),
            };
            let rect = line(i, left + 2, area.width.saturating_sub(left + 2));
            hits.extend(rect.map(|r| (r, token)));
        }
        hits
    }
}
