//! Scrolling PDF reader with zoom, find, links, text selection and copy.

use crate::{
    pdf::{PageImage, Reader, Target, find},
    theme::Palette,
};
use eframe::egui::{
    self, Align2, Color32, FontId, Id, Key, Pos2, Rect, RichText, Sense, Ui, Vec2, pos2, vec2,
};
use std::ops::Range;

const MARGIN: f32 = 16.0;
/// Interface points per PDF point at 100 percent.
const ACTUAL_SIZE: f32 = 96.0 / 72.0;
const MAX_MATCHES: usize = 500;
/// Pages kept drawn on each side of the visible ones.
const NEIGHBOURS: usize = 2;

#[derive(Clone, Copy, PartialEq)]
enum Zoom {
    Width,
    Page,
    Percent(u16),
}

const ZOOMS: [Zoom; 9] = [
    Zoom::Width,
    Zoom::Page,
    Zoom::Percent(50),
    Zoom::Percent(75),
    Zoom::Percent(100),
    Zoom::Percent(125),
    Zoom::Percent(150),
    Zoom::Percent(200),
    Zoom::Percent(300),
];

impl Zoom {
    fn label(self) -> String {
        match self {
            Self::Width => "Fit width".into(),
            Self::Page => "Fit page".into(),
            Self::Percent(percent) => format!("{percent}%"),
        }
    }
}

/// A character position: page index, then index into the text of the page.
type Place = (usize, usize);

#[derive(Default)]
struct Search {
    text: String,
    query: Vec<char>,
    matches: Vec<(usize, Range<usize>)>,
    current: usize,
    /// Pages searched so far; more follow as their text is read.
    searched: usize,
}

pub struct PdfViewer {
    pub file: String,
    pub object: String,
    reader: Reader,
    zoom: Zoom,
    page: usize,
    page_field: String,
    /// Page and distance from its top, in points, to show next.
    jump: Option<(usize, f32)>,
    /// The place at the top of the view, kept across zoom, resize and reload.
    position: (usize, f32),
    scale: f32,
    search: Search,
    selection: Option<(Place, Place)>,
    notice: String,
}

impl PdfViewer {
    /// Opens a file, staying at the same place if it is a rebuilt version of the one shown.
    pub fn new(file: String, object: String, reader: Reader, previous: Option<Self>) -> Self {
        let kept = previous.filter(|viewer| viewer.file == file);
        let (zoom, position) = kept.as_ref().map_or((Zoom::Width, (0, 0.0)), |viewer| {
            (viewer.zoom, viewer.position)
        });
        let page = position.0.min(reader.sizes.len() - 1);
        let mut viewer = Self {
            file,
            object,
            reader,
            zoom,
            page,
            page_field: (page + 1).to_string(),
            jump: Some((page, position.1)),
            position: (page, position.1),
            scale: 0.0,
            search: Search::default(),
            selection: None,
            notice: String::new(),
        };
        if let Some(kept) = kept {
            viewer.search.text = kept.search.text;
            viewer.search.query = kept.search.query;
        }
        viewer
    }

    fn go_to(&mut self, page: usize) {
        self.jump = Some((page.min(self.reader.sizes.len() - 1), 0.0));
    }

    fn start_search(&mut self) {
        let text = self.search.text.trim().to_owned();
        self.search = Search {
            query: text.chars().collect(),
            text: self.search.text.clone(),
            ..Search::default()
        };
    }

    /// Searches pages whose text has arrived, in order.
    fn continue_search(&mut self) {
        if self.search.query.is_empty() || self.search.searched == self.reader.sizes.len() {
            return;
        }
        let first = self.search.matches.is_empty();
        for content in &self.reader.contents()[self.search.searched..] {
            let Some(content) = content else { break };
            let room = MAX_MATCHES - self.search.matches.len();
            let page = self.search.searched;
            let found = find(&content.text, &self.search.query, room);
            self.search
                .matches
                .extend(found.into_iter().map(|range| (page, range)));
            self.search.searched += 1;
        }
        if first && !self.search.matches.is_empty() {
            // Start from the page being read, not from the front of the document.
            let page = self.page;
            let at = self.search.matches.partition_point(|(at, _)| *at < page);
            self.search.current = if at == self.search.matches.len() {
                0
            } else {
                at
            };
            self.show_match();
        }
    }

    fn step_match(&mut self, forward: bool) {
        let count = self.search.matches.len();
        if count > 0 {
            let step = if forward { 1 } else { count - 1 };
            self.search.current = (self.search.current + step) % count;
            self.show_match();
        }
    }

    fn show_match(&mut self) {
        let (page, range) = &self.search.matches[self.search.current];
        if let Some(content) = self.reader.content(*page) {
            self.jump = Some((*page, content.text.boxes[range.start].top() - 80.0));
        }
    }

    /// Returns true when the user asks to save a copy.
    fn toolbar(&mut self, ui: &mut Ui, palette: &Palette) -> bool {
        let count = self.reader.sizes.len();
        let mut save = false;
        ui.horizontal_wrapped(|ui| {
            let previous = egui::Button::new("Previous");
            if ui.add_enabled(self.page > 0, previous).clicked() {
                self.go_to(self.page - 1);
            }
            let label = ui.label("Page");
            let field = ui
                .add(egui::TextEdit::singleline(&mut self.page_field).desired_width(44.0))
                .labelled_by(label.id);
            if field.lost_focus()
                && let Ok(page) = self.page_field.trim().parse::<usize>()
            {
                self.go_to(page.clamp(1, count) - 1);
            } else if !field.has_focus() {
                self.page_field = (self.page + 1).to_string();
            }
            ui.label(format!("of {count}"));
            let next = egui::Button::new("Next");
            if ui.add_enabled(self.page + 1 < count, next).clicked() {
                self.go_to(self.page + 1);
            }
            egui::ComboBox::from_id_salt("pdf-zoom")
                .selected_text(self.zoom.label())
                .width(84.0)
                .show_ui(ui, |ui| {
                    for zoom in ZOOMS {
                        ui.selectable_value(&mut self.zoom, zoom, zoom.label());
                    }
                });
            save = ui.button("Save a copy…").clicked();
        });
        ui.horizontal_wrapped(|ui| {
            let label = ui.label("Find in PDF");
            let field = ui
                .add(egui::TextEdit::singleline(&mut self.search.text).desired_width(130.0))
                .labelled_by(label.id);
            let entered = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let asked = ui.button("Find").clicked() || entered;
            let changed = self
                .search
                .text
                .trim()
                .chars()
                .ne(self.search.query.iter().copied());
            if asked && changed {
                self.start_search();
            } else if asked {
                self.step_match(true);
            }
            if entered {
                field.request_focus();
            }
            let any = !self.search.matches.is_empty();
            if ui
                .add_enabled(any, egui::Button::new("Previous match"))
                .clicked()
            {
                self.step_match(false);
            }
            if ui
                .add_enabled(any, egui::Button::new("Next match"))
                .clicked()
            {
                self.step_match(true);
            }
            let total = self.search.matches.len();
            let searching = self.search.searched < count && total < MAX_MATCHES;
            let status = if self.search.query.is_empty() {
                String::new()
            } else if any {
                let limit = if total == MAX_MATCHES {
                    " (stopped at 500)"
                } else {
                    ""
                };
                format!("{} of {total}{limit}", self.search.current + 1)
            } else if searching {
                "Searching…".into()
            } else {
                "No matches".into()
            };
            ui.label(RichText::new(status).color(palette.secondary));
        });
        if !self.notice.is_empty() {
            ui.label(RichText::new(&self.notice).color(palette.secondary));
        }
        save
    }

    fn wanted_scale(&self, view: Vec2) -> f32 {
        let sizes = &self.reader.sizes;
        let widest = sizes.iter().fold(1.0f32, |widest, size| widest.max(size.x));
        let width = (view.x - 2.0 * MARGIN).max(50.0) / widest;
        match self.zoom {
            Zoom::Width => width,
            Zoom::Page => {
                let height = (view.y - 2.0 * MARGIN).max(50.0) / sizes[self.page].y;
                width.min(height)
            }
            Zoom::Percent(percent) => f32::from(percent) / 100.0 * ACTUAL_SIZE,
        }
    }

    pub fn show(&mut self, ui: &mut Ui, palette: &Palette) -> bool {
        self.continue_search();
        let save = egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| self.toolbar(ui, palette))
            .inner;
        let id = Id::unique("pdf-pages");
        // Leaves room for the scroll bar, so fitting the width never adds a horizontal one.
        let view = ui.available_size() - vec2(ui.spacing().scroll.allocated_width() + 2.0, 0.0);
        let scale = self.wanted_scale(view);
        if scale != self.scale {
            self.jump = self.jump.or(Some(self.position));
            self.scale = scale;
        }
        let mut tops = Vec::with_capacity(self.reader.sizes.len());
        let mut height = MARGIN;
        let mut width = view.x;
        for size in &self.reader.sizes {
            tops.push(height);
            height += size.y * scale + MARGIN;
            width = width.max(size.x * scale + 2.0 * MARGIN);
        }

        let mut area = egui::ScrollArea::both()
            .id_salt("pdf-scroll")
            .auto_shrink(false);
        if let Some((page, below)) = self.jump.take() {
            let top = tops[page] + below * scale - if below > 0.0 { 0.0 } else { MARGIN / 2.0 };
            let limit = (height - view.y).max(0.0);
            area = area.vertical_scroll_offset(top.clamp(0.0, limit));
        }
        if let Some(step) = self.keyboard(ui, id, view.y, height) {
            let now = tops[self.position.0] + self.position.1 * scale;
            let limit = (height - view.y).max(0.0);
            area = area.vertical_scroll_offset((now + step).clamp(0.0, limit));
        }
        area.show_viewport(ui, |ui, viewport| {
            ui.set_min_size(vec2(width, height));
            let origin = ui.min_rect().min;
            self.pages(ui, id, palette, &tops, viewport, origin, width);
        });
        save
    }

    /// Scroll distance asked for with the keyboard, while the pages have focus.
    fn keyboard(&mut self, ui: &Ui, id: Id, view: f32, height: f32) -> Option<f32> {
        if !ui.memory(|memory| memory.has_focus(id)) {
            return None;
        }
        let filter = egui::EventFilter {
            vertical_arrows: true,
            ..Default::default()
        };
        ui.memory_mut(|memory| memory.set_focus_lock_filter(id, filter));
        if ui.input(|i| i.events.contains(&egui::Event::Copy)) {
            let text = self.selected_text();
            if !text.is_empty() {
                ui.copy_text(text);
            }
        }
        let step = ui.input(|i| {
            let pressed = |key: Key| i.num_presses(key) as f32;
            pressed(Key::ArrowDown) * 60.0 - pressed(Key::ArrowUp) * 60.0
                + (pressed(Key::PageDown) + pressed(Key::Space) - pressed(Key::PageUp)) * view * 0.9
                + (pressed(Key::End) - pressed(Key::Home)) * height
        });
        (step != 0.0).then_some(step)
    }

    fn selected(&self) -> Option<(Place, Place)> {
        self.selection
            .map(|(a, b)| (a.min(b), a.max(b)))
            .filter(|(a, b)| a != b)
    }

    /// Selected characters of one page.
    fn selected_on(&self, page: usize, length: usize) -> Range<usize> {
        let Some((from, to)) = self.selected() else {
            return 0..0;
        };
        if page < from.0 || page > to.0 {
            return 0..0;
        }
        let start = if page == from.0 { from.1 } else { 0 };
        let end = if page == to.0 { to.1 } else { length };
        start.min(length)..end.min(length)
    }

    fn selected_text(&self) -> String {
        let Some((from, to)) = self.selected() else {
            return String::new();
        };
        let parts: Vec<String> = (from.0..=to.0)
            .filter_map(|page| self.reader.content(page).map(|content| (page, content)))
            .map(|(page, content)| {
                let range = self.selected_on(page, content.text.chars.len());
                content.text.chars[range].iter().collect()
            })
            .collect();
        parts.join("\n")
    }

    /// The gap between characters nearest to a point on a page.
    fn place(&self, page: usize, point: Pos2) -> Place {
        let Some(content) = self.reader.content(page) else {
            return (page, 0);
        };
        let nearest = content
            .text
            .boxes
            .iter()
            .enumerate()
            .filter(|(_, area)| area.width() > 0.0)
            // Vertical distance counts more, so a point beside a line stays on that line.
            .map(|(at, area)| {
                let across = (area.left() - point.x).max(point.x - area.right()).max(0.0);
                let down = (area.top() - point.y).max(point.y - area.bottom()).max(0.0);
                (at, area, across + down * 8.0)
            })
            .min_by(|a, b| a.2.total_cmp(&b.2));
        let at = nearest.map_or(0, |(at, area, _)| {
            at + usize::from(point.x > area.center().x)
        });
        (page, at)
    }

    #[allow(clippy::too_many_arguments)]
    fn pages(
        &mut self,
        ui: &mut Ui,
        id: Id,
        palette: &Palette,
        tops: &[f32],
        viewport: Rect,
        origin: Pos2,
        width: f32,
    ) {
        let (scale, count) = (self.scale, tops.len());
        let first = tops.partition_point(|top| *top <= viewport.top()).max(1) - 1;
        let last = tops.partition_point(|top| *top < viewport.bottom()).max(1) - 1;
        self.position = (first, ((viewport.top() - tops[first]) / scale).max(0.0));
        // The current page is the one across the middle of the view.
        let middle = viewport.center().y;
        self.page = tops.partition_point(|top| *top <= middle).max(1) - 1;

        let near = first.saturating_sub(NEIGHBOURS)..=(last + NEIGHBOURS).min(count - 1);
        let mut wanted: Vec<usize> = (first..=last).collect();
        wanted.extend(near.clone().filter(|page| *page < first || *page > last));
        let density = ui.ctx().pixels_per_point().min(2.0);
        self.reader.want(&wanted, scale * density, &near);

        let visible = Rect::from_min_size(origin + viewport.min.to_vec2(), viewport.size());
        let painter = ui.painter().clone();
        painter.rect_filled(visible, 0.0, palette.hover);
        let pointer = ui.interact(visible, id, Sense::click_and_drag());
        let label = format!("PDF pages, page {} of {count}", self.page + 1);
        pointer
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Document, true, label.clone()));
        let page_area = |page: usize| {
            let size = self.reader.sizes[page] * scale;
            let left = origin.x + (width - size.x) / 2.0;
            Rect::from_min_size(pos2(left, origin.y + tops[page]), size)
        };

        if let Some(position) = pointer.interact_pointer_pos() {
            let below = position.y - origin.y;
            let page = tops.partition_point(|top| *top <= below).max(1) - 1;
            let point = ((position - page_area(page).min) / scale).to_pos2();
            let place = self.place(page, point);
            if ui.input(|i| i.pointer.any_pressed()) {
                pointer.request_focus();
                self.selection = Some((place, place));
            } else if pointer.dragged()
                && let Some((_, head)) = &mut self.selection
            {
                *head = place;
            }
        }

        let mut clicked = None;
        for page in first..=last {
            let area = page_area(page);
            painter.rect_filled(area, 0.0, Color32::WHITE);
            match self.reader.image(page).as_deref() {
                Some(PageImage::Ready { texture, .. }) => {
                    let whole = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
                    painter.image(texture.id(), area, whole, Color32::WHITE);
                }
                Some(PageImage::Failed) => {
                    painter.text(
                        area.center(),
                        Align2::CENTER_CENTER,
                        "This page cannot be displayed.",
                        FontId::proportional(14.0),
                        Color32::DARK_GRAY,
                    );
                }
                None => {}
            }
            let content = self.reader.content(page);
            let node = ui.interact(area, id.with(page), Sense::hover());
            node.widget_info(|| {
                let label = format!("Page {} of {count}", page + 1);
                egui::WidgetInfo::labeled(egui::Role::Image, true, label)
            });
            let Some(content) = content else { continue };
            ui.ctx().accesskit_node_builder(node.id, |node| {
                node.set_value(content.text.chars.iter().collect::<String>());
            });
            let on_page = |rect: Rect| {
                Rect::from_min_max(
                    area.min + rect.min.to_vec2() * scale,
                    area.min + rect.max.to_vec2() * scale,
                )
            };
            // Page paper is white in both themes, so these marks do not follow the theme.
            let mark = |range: Range<usize>, color: Color32| {
                for rect in &content.text.boxes[range] {
                    if rect.width() > 0.0 {
                        painter.rect_filled(on_page(*rect), 0.0, color);
                    }
                }
            };
            mark(
                self.selected_on(page, content.text.chars.len()),
                Color32::from_rgba_unmultiplied(0, 101, 203, 70),
            );
            let from = self.search.matches.partition_point(|(at, _)| *at < page);
            for (at, (_, range)) in self.search.matches[from..]
                .iter()
                .take_while(|(at, _)| *at == page)
                .enumerate()
            {
                let color = if from + at == self.search.current {
                    Color32::from_rgba_unmultiplied(255, 130, 0, 120)
                } else {
                    Color32::from_rgba_unmultiplied(255, 210, 0, 90)
                };
                mark(range.clone(), color);
            }
            for (at, link) in content.links.iter().enumerate() {
                let label = match &link.target {
                    Target::Page(page, _) => format!("Go to page {}", page + 1),
                    Target::Web(address) => format!("Web link: {address}"),
                    Target::Unavailable => "Link destination unavailable".to_owned(),
                };
                let area = on_page(link.area);
                let link_id = id.with(("link", page, at));
                let response = ui
                    .interact(area, link_id, Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(&label);
                response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, &label));
                if response.has_focus() {
                    let stroke = egui::Stroke::new(2.0, Color32::from_rgb(0, 101, 203));
                    painter.rect_stroke(area, 2.0, stroke, egui::StrokeKind::Outside);
                }
                if response.clicked() {
                    clicked = Some(link.target.clone());
                }
            }
        }
        if pointer.has_focus() {
            let stroke = egui::Stroke::new(1.0, palette.accent);
            painter.rect_stroke(visible, 0.0, stroke, egui::StrokeKind::Inside);
        }
        match clicked {
            Some(Target::Page(page, top)) => {
                self.jump = Some((page, top.map_or(0.0, |top| (top - 12.0).max(0.0))));
                self.notice = format!("Moved to page {} from an internal link.", page + 1);
                ui.ctx().request_repaint();
            }
            Some(Target::Web(address)) => {
                self.notice = format!("Web link: {address}. This version does not open web links.");
            }
            Some(Target::Unavailable) => {
                self.notice =
                    "This link points to a destination that could not be found in this PDF.".into();
            }
            None => {}
        }
    }
}
