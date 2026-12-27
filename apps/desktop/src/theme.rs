//! Light and dark colours, and the widget style built from them.

use crate::buffer::Style;
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, Theme,
};
use std::sync::Arc;

/// Faces of the Visual editor, read from macOS. Without them the interface font is used.
const DOCUMENT_FONTS: [(&str, &str); 4] = [
    ("document", "Georgia.ttf"),
    ("document-bold", "Georgia Bold.ttf"),
    ("document-italic", "Georgia Italic.ttf"),
    ("document-bold-italic", "Georgia Bold Italic.ttf"),
];

pub fn document_font(size: f32, bold: bool, italic: bool) -> FontId {
    let (name, _) = DOCUMENT_FONTS[usize::from(bold) + 2 * usize::from(italic)];
    FontId::new(size, FontFamily::Name(name.into()))
}

fn install_document_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let fallback = fonts.families[&FontFamily::Proportional].clone();
    for (name, file) in DOCUMENT_FONTS {
        let mut family = fallback.clone();
        if let Ok(data) = std::fs::read(format!("/System/Library/Fonts/Supplemental/{file}")) {
            fonts
                .font_data
                .insert(name.into(), Arc::new(FontData::from_owned(data)));
            family.insert(0, name.into());
        }
        fonts.families.insert(FontFamily::Name(name.into()), family);
    }
    ctx.set_fonts(fonts);
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub surface: Color32,
    pub chrome: Color32,
    pub hover: Color32,
    pub text: Color32,
    pub secondary: Color32,
    pub border: Color32,
    pub accent: Color32,
    pub on_accent: Color32,
    pub error: Color32,
    pub error_surface: Color32,
    pub selection: Color32,
    pub active_line: Color32,
    pub found: Color32,
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const LIGHT: Palette = Palette {
    surface: rgb(0xffffff),
    chrome: rgb(0xf3f3f5),
    hover: rgb(0xe7e7eb),
    text: rgb(0x202124),
    secondary: rgb(0x606168),
    border: rgb(0xd1d2d7),
    accent: rgb(0x0065cb),
    on_accent: rgb(0xffffff),
    error: rgb(0x9b2828),
    error_surface: rgb(0xfff4f3),
    selection: rgb(0xcee4ff),
    active_line: rgb(0xf6f8fb),
    found: rgb(0xffe08a),
};

const DARK: Palette = Palette {
    surface: rgb(0x202123),
    chrome: rgb(0x292a2d),
    hover: rgb(0x393a3e),
    text: rgb(0xf1f1f3),
    secondary: rgb(0xb1b2ba),
    border: rgb(0x4b4c52),
    accent: rgb(0x86baff),
    on_accent: rgb(0x112840),
    error: rgb(0xffb0ab),
    error_surface: rgb(0x382728),
    selection: rgb(0x304d70),
    active_line: rgb(0x26282b),
    found: rgb(0x6b5618),
};

impl Palette {
    pub fn of(theme: Theme) -> &'static Self {
        match theme {
            Theme::Light => &LIGHT,
            Theme::Dark => &DARK,
        }
    }

    pub fn style(&self, style: Style) -> Color32 {
        match style {
            Style::Plain => self.text,
            Style::Command => self.accent,
            Style::Delimiter | Style::Comment => self.secondary,
        }
    }
}

pub fn install(ctx: &egui::Context) {
    install_document_fonts(ctx);
    for theme in [Theme::Light, Theme::Dark] {
        let palette = Palette::of(theme);
        ctx.style_mut_of(theme, |style| {
            let visuals = &mut style.visuals;
            visuals.panel_fill = palette.surface;
            visuals.window_fill = palette.surface;
            visuals.extreme_bg_color = palette.surface;
            visuals.faint_bg_color = palette.chrome;
            visuals.window_stroke = Stroke::new(1.0, palette.border);
            visuals.selection.bg_fill = palette.selection;
            visuals.selection.stroke = Stroke::new(1.0, palette.text);
            visuals.hyperlink_color = palette.accent;
            visuals.error_fg_color = palette.error;
            let widgets = &mut visuals.widgets;
            for (widget, fill) in [
                (&mut widgets.noninteractive, palette.surface),
                (&mut widgets.inactive, palette.surface),
                (&mut widgets.hovered, palette.hover),
                (&mut widgets.active, palette.selection),
                (&mut widgets.open, palette.hover),
            ] {
                widget.bg_fill = fill;
                widget.weak_bg_fill = fill;
                widget.bg_stroke = Stroke::new(1.0, palette.border);
                widget.fg_stroke = Stroke::new(1.0, palette.text);
                widget.corner_radius = CornerRadius::same(5);
                widget.expansion = 0.0;
            }
            style.spacing.button_padding = egui::vec2(9.0, 4.0);
            style.spacing.item_spacing = egui::vec2(7.0, 6.0);
            style.spacing.interact_size.y = 26.0;
        });
    }
}
