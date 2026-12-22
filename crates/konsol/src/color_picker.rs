//! The color picker used by every color setting.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use konsol_core::{AgentColor, ThemeAccentPreset, Tone, parse_hex_rgb, resolve_accent_rgb};
use konsol_ui::color::{ColorFocus, ColorView, Hsv, MAX_CUSTOM, Rgb, preset_colors};
use konsol_ui::depth::{ColorDepth, detect_depth};
use ratatui::layout::{Position, Rect};

use crate::app::{App, Overlay};
use crate::config::UiConfig;
use crate::extras::Action;
use crate::palette::{Item, Palette};
use crate::text_input;

/// The setting that gets the color.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColorTarget {
    Accent,
    Navigation,
    Background,
    Agent { orch: String, agent: String },
}

#[derive(Debug, Clone)]
pub struct ColorPicker {
    target: ColorTarget,
    label: String,
    color: Hsv,
    before: Rgb,
    hex: String,
    cursor: usize,
    /// Typing replaces the hex value until it was edited.
    fresh: bool,
    focus: ColorFocus,
    swatch: usize,
    pub(crate) error: Option<String>,
    /// Part held by the mouse, with its place.
    held: Option<(ColorFocus, Rect)>,
}

fn hex((r, g, b): Rgb) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

impl ColorPicker {
    fn set(&mut self, color: Hsv) {
        self.color = color;
        self.hex = hex(color.rgb());
        self.cursor = self.hex.len();
        self.fresh = true;
        self.error = None;
    }

    fn set_rgb(&mut self, rgb: Rgb) {
        self.set(self.color.with_rgb(rgb));
    }

    fn edited(&mut self) {
        self.fresh = false;
        self.error = None;
        if let Some(rgb) = parse_hex_rgb(&self.hex) {
            self.color = self.color.with_rgb(rgb);
        }
    }

    fn type_hex(&mut self, text: &str) {
        if std::mem::take(&mut self.fresh) {
            self.hex.clear();
            self.cursor = 0;
        }
        let digits = |c: &char| *c == '#' || c.is_ascii_hexdigit();
        let text: String = text.chars().filter(digits).collect();
        text_input::insert_str(&mut self.hex, &mut self.cursor, &text, 7);
        self.edited();
    }

    fn point(&mut self, part: ColorFocus, area: Rect, pos: Position) {
        self.focus = part;
        self.set(match part {
            ColorFocus::Hue => self.color.at_hue(area, pos.x),
            _ => self.color.at_field(area, pos.x, pos.y),
        });
    }

    fn arrow(&mut self, key: KeyCode, custom: &[Rgb]) {
        let step = match key {
            KeyCode::Left | KeyCode::Up => -1.0,
            _ => 1.0,
        };
        let mut color = self.color;
        match self.focus {
            ColorFocus::Field if matches!(key, KeyCode::Up | KeyCode::Down) => {
                color.v = (color.v - step * 0.05).clamp(0.0, 1.0);
                self.set(color);
            }
            ColorFocus::Field => {
                color.s = (color.s + step / 47.0).clamp(0.0, 1.0);
                self.set(color);
            }
            ColorFocus::Hue => {
                color.h = (color.h + step * 5.0).rem_euclid(360.0);
                self.set(color);
            }
            ColorFocus::Presets | ColorFocus::Custom => {
                let presets = preset_colors();
                let list = if self.focus == ColorFocus::Presets {
                    &presets[..]
                } else {
                    custom
                };
                let last = list.len().saturating_sub(1);
                self.swatch = self.swatch.saturating_add_signed(step as isize).min(last);
                if let Some(rgb) = list.get(self.swatch) {
                    self.set_rgb(*rgb);
                }
            }
        }
    }

    pub fn view<'a>(&'a self, custom: &[String]) -> ColorView<'a> {
        ColorView {
            label: &self.label,
            color: self.color,
            before: self.before,
            hex: &self.hex,
            cursor: self.cursor,
            focus: self.focus,
            swatch: self.swatch,
            custom: saved(custom),
            error: self.error.as_deref(),
        }
    }
}

fn saved(custom: &[String]) -> Vec<Rgb> {
    let colors = custom.iter().filter_map(|c| parse_hex_rgb(c));
    colors.take(MAX_CUSTOM).collect()
}

impl App {
    pub(crate) fn pick_color(&mut self, target: ColorTarget) {
        let ui = &self.cfg.ui;
        let surface = |spec: &str, normal: &str| {
            parse_hex_rgb(spec)
                .or(parse_hex_rgb(normal))
                .unwrap_or_default()
        };
        let normal = UiConfig::default();
        let (label, before) = match &target {
            ColorTarget::Accent => ("Accent color".to_string(), resolve_accent_rgb(&ui.accent)),
            ColorTarget::Navigation => (
                "Navigation color".to_string(),
                surface(&ui.nav_color, &normal.nav_color),
            ),
            ColorTarget::Background => (
                "General background".to_string(),
                surface(&ui.bg_color, &normal.bg_color),
            ),
            ColorTarget::Agent { orch, agent } => {
                let orch = self.orchestrations.iter().find(|o| &o.id == orch);
                let Some(member) = orch.and_then(|o| o.agents.iter().find(|a| &a.id == agent))
                else {
                    return;
                };
                let color = member.color.resolve_for(&member.agent).rgb();
                (
                    format!("Color of {}", member.agent),
                    color.unwrap_or(resolve_accent_rgb(&ui.accent)),
                )
            }
        };
        let gray = Hsv {
            h: 210.0,
            s: 0.0,
            v: 0.0,
        };
        let mut picker = ColorPicker {
            target,
            label,
            color: gray,
            before,
            hex: String::new(),
            cursor: 0,
            fresh: true,
            focus: ColorFocus::Field,
            swatch: 0,
            error: None,
            held: None,
        };
        picker.set_rgb(before);
        self.overlay = Some(Overlay::Color(Box::new(picker)));
        self.overlay_scroll = 0;
    }

    /// Show a theme color while it is being chosen, and the saved ones after.
    pub(crate) fn preview_color(&mut self) {
        let candidate = match &self.overlay {
            Some(Overlay::Color(p)) => Some((p.target.clone(), hex(p.color.rgb()))),
            _ => None,
        };
        let mut colors = [
            &self.cfg.ui.accent,
            &self.cfg.ui.nav_color,
            &self.cfg.ui.bg_color,
        ];
        let previewing = match &candidate {
            Some((ColorTarget::Accent, c)) => {
                colors[0] = c;
                true
            }
            Some((ColorTarget::Navigation, c)) => {
                colors[1] = c;
                true
            }
            Some((ColorTarget::Background, c)) => {
                colors[2] = c;
                true
            }
            _ => false,
        };
        if previewing || self.color_preview {
            self.theme = konsol_ui::Theme::with_colors(colors[0], colors[1], colors[2]);
        }
        self.color_preview = previewing;
    }

    /// Handles keys of the color picker; false if another dialog is open.
    pub(crate) fn color_key(&mut self, key: KeyEvent) -> bool {
        let Some(Overlay::Color(p)) = self.overlay.as_mut() else {
            return false;
        };
        let custom = saved(&self.cfg.ui.custom_colors);
        let order = [
            ColorFocus::Field,
            ColorFocus::Hue,
            ColorFocus::Presets,
            ColorFocus::Custom,
        ];
        let at = order.iter().position(|f| *f == p.focus).unwrap_or(0);
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return true;
        }
        match key.code {
            KeyCode::Esc => self.leave_color_picker(),
            KeyCode::Enter => self.use_color(),
            KeyCode::Tab => (p.focus, p.swatch) = (order[(at + 1) % 4], 0),
            KeyCode::BackTab => (p.focus, p.swatch) = (order[(at + 3) % 4], 0),
            KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right => {
                p.arrow(key.code, &custom);
            }
            KeyCode::Backspace => {
                text_input::backspace(&mut p.hex, &mut p.cursor);
                p.edited();
            }
            KeyCode::Delete if p.focus == ColorFocus::Custom => {
                if let Some(rgb) = custom.get(p.swatch) {
                    p.swatch = p.swatch.saturating_sub(1);
                    let gone = hex(*rgb);
                    self.cfg.ui.custom_colors.retain(|c| *c != gone);
                    self.persist_config();
                }
            }
            KeyCode::Char('s' | 'S') => self.save_color(),
            KeyCode::Char(c) => p.type_hex(&c.to_string()),
            _ => {}
        }
        true
    }

    pub(crate) fn color_paste(&mut self, text: &str) -> bool {
        let Some(Overlay::Color(p)) = self.overlay.as_mut() else {
            return false;
        };
        p.type_hex(text);
        true
    }

    /// Handles clicks on the color picker; false for other tokens.
    pub(crate) fn color_click(&mut self, token: &str, area: Rect, pos: Position) -> bool {
        let (Some(part), Some(Overlay::Color(p))) =
            (token.strip_prefix("@color:"), self.overlay.as_mut())
        else {
            return false;
        };
        let custom = saved(&self.cfg.ui.custom_colors);
        match part {
            "use" => self.use_color(),
            "cancel" => self.leave_color_picker(),
            "default" => self.default_color(),
            "save" => self.save_color(),
            "field" | "hue" => {
                let part = if part == "hue" {
                    ColorFocus::Hue
                } else {
                    ColorFocus::Field
                };
                p.held = Some((part, area));
                p.point(part, area, pos);
            }
            _ => {
                let (focus, list, i) = match part.split_once(':') {
                    Some(("preset", i)) => (ColorFocus::Presets, preset_colors(), i),
                    Some((_, i)) => (ColorFocus::Custom, custom, i),
                    None => return true,
                };
                if let Some((i, rgb)) = i.parse().ok().and_then(|i| Some((i, list.get(i)?))) {
                    (p.focus, p.swatch) = (focus, i);
                    p.set_rgb(*rgb);
                }
            }
        }
        true
    }

    /// Follow the mouse that holds the field or the hue bar.
    pub(crate) fn color_drag(&mut self, pos: Option<Position>) {
        if let Some(Overlay::Color(p)) = self.overlay.as_mut() {
            match (p.held, pos) {
                (Some((part, area)), Some(pos)) => p.point(part, area, pos),
                _ => p.held = None,
            }
        }
    }

    fn save_color(&mut self) {
        if let Some(Overlay::Color(p)) = &self.overlay {
            let new = hex(p.color.rgb());
            let list = &mut self.cfg.ui.custom_colors;
            list.retain(|c| *c != new);
            list.insert(0, new);
            list.truncate(MAX_CUSTOM);
            self.persist_config();
        }
    }

    /// Back to where the picker was opened.
    fn leave_color_picker(&mut self) {
        let Some(Overlay::Color(p)) = self.overlay.take() else {
            return;
        };
        let row = match p.target {
            ColorTarget::Accent => 0,
            ColorTarget::Navigation => 1,
            ColorTarget::Background => 2,
            ColorTarget::Agent { orch, agent } => {
                self.open_orch_color_picker(&orch, &agent);
                return;
            }
        };
        self.open_settings();
        if let Some(Overlay::Settings { selected, .. }) = self.overlay.as_mut() {
            *selected = ThemeAccentPreset::ALL.len() + row;
        }
    }

    fn use_color(&mut self) {
        let Some(Overlay::Color(p)) = self.overlay.as_mut() else {
            return;
        };
        let Some(rgb) = parse_hex_rgb(&p.hex) else {
            p.error = Some("Use the form #RRGGBB".to_string());
            return;
        };
        let (target, color) = (p.target.clone(), hex(rgb));
        self.leave_color_picker();
        let _ = match target {
            ColorTarget::Accent => self.apply_theme_accent(&color),
            ColorTarget::Navigation => self.apply_nav_color(&color),
            ColorTarget::Background => self.apply_bg_color(&color),
            ColorTarget::Agent { orch, agent } => {
                self.overlay = None;
                self.apply_orch_color(&orch, &agent, AgentColor::Custom(rgb.0, rgb.1, rgb.2));
                Ok(())
            }
        };
    }

    fn default_color(&mut self) {
        let Some(Overlay::Color(p)) = &self.overlay else {
            return;
        };
        let target = p.target.clone();
        let normal = UiConfig::default();
        self.leave_color_picker();
        let _ = match target {
            ColorTarget::Accent => self.apply_theme_accent(&normal.accent),
            ColorTarget::Navigation => self.apply_nav_color(&normal.nav_color),
            ColorTarget::Background => self.apply_bg_color(&normal.bg_color),
            ColorTarget::Agent { orch, agent } => {
                self.overlay = None;
                self.apply_orch_color(&orch, &agent, AgentColor::Auto);
                Ok(())
            }
        };
    }

    pub(crate) fn update_color_depth(&mut self) {
        self.depth = match self.cfg.ui.colors.as_str() {
            "truecolor" => ColorDepth::True,
            "256" => ColorDepth::Indexed,
            "16" => ColorDepth::Sixteen,
            _ => detect_depth(|key| std::env::var(key).ok()),
        };
    }

    pub(crate) fn open_color_depths(&mut self) {
        let found = match detect_depth(|key| std::env::var(key).ok()) {
            ColorDepth::True => "found: all colors",
            ColorDepth::Indexed => "found: 256 colors",
            ColorDepth::Sixteen => "found: 16 colors",
        };
        let items = [
            ("auto", "Automatic", found),
            ("truecolor", "All colors", ""),
            ("256", "256 colors", ""),
            ("16", "16 colors", ""),
        ]
        .map(|(value, title, detail)| {
            let item = Item::new(title, detail, Action::ColorDepth(value));
            if self.cfg.ui.colors == value {
                item.tone(Tone::Success)
            } else {
                item
            }
        });
        let intro = "What the terminal window around Konsol can show. Over SSH it often cannot be found out; choose \"All colors\" if they look right.";
        self.show(Palette::new("Terminal colors", items.to_vec()).intro(intro));
    }

    pub(crate) fn set_color_depth(&mut self, value: &str) {
        self.cfg.ui.colors = value.to_string();
        self.update_color_depth();
        self.persist_config();
        self.open_color_depths();
    }

    pub(crate) fn confirm_theme_reset(&mut self) {
        let items = vec![
            Item::new("Reset the theme", "", Action::ResetTheme).tone(Tone::Warning),
            Item::new("Keep it", "", Action::Settings),
        ];
        let intro = "Accent, navigation and background go back to the colors Konsol came with. Your saved colors and the colors of agents stay.";
        self.show(Palette::new("Reset theme", items).intro(intro));
    }

    pub(crate) fn reset_theme(&mut self) {
        let normal = UiConfig::default();
        let ui = &mut self.cfg.ui;
        (ui.accent, ui.nav_color, ui.bg_color) = (normal.accent, normal.nav_color, normal.bg_color);
        self.rebuild_theme();
        self.persist_config();
        self.toast("Theme reset", Tone::Success);
        self.open_settings();
    }
}
