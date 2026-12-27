//! Reads a PDF on background threads: page images, positioned text and links.

use eframe::egui::{self, Pos2, Rect, TextureHandle, Vec2, pos2, vec2};
use hayro::{
    RenderCache, RenderSettings,
    hayro_interpret::{
        BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
        InterpreterCache, InterpreterSettings, SoftMask, TransformExt,
        font::{Glyph, GlyphRun},
        hayro_cmap::BfString,
        interpret_page,
    },
    hayro_syntax::{
        Pdf,
        object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, String as PdfString},
        page::Page,
    },
    kurbo::{Affine, BezPath, Point},
    vello_cpu::color::palette::css::WHITE,
};
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
};

const MAX_SIDE: f32 = 8192.0;
const MAX_AREA: f32 = 16.0 * 1024.0 * 1024.0;

/// Characters of a page in reading order, with their boxes in points from the top left.
#[derive(Default)]
pub struct PageText {
    pub chars: Vec<char>,
    pub boxes: Vec<Rect>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// A page index and an optional height on that page.
    Page(usize, Option<f32>),
    Web(String),
    Unavailable,
}

pub struct Link {
    pub area: Rect,
    pub target: Target,
}

pub struct PageContent {
    pub text: PageText,
    pub links: Vec<Link>,
}

pub enum PageImage {
    Ready { scale: f32, texture: TextureHandle },
    Failed,
}

#[derive(Default)]
struct State {
    /// Pages to draw next, most urgent first. Replaced as the view moves, so work never piles up.
    wanted: Vec<(usize, f32)>,
    images: HashMap<usize, Arc<PageImage>>,
    contents: Vec<Option<Arc<PageContent>>>,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Reader {
    /// Page sizes in points.
    pub sizes: Vec<Vec2>,
    shared: Arc<Shared>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.wake.notify_all();
    }
}

impl Reader {
    pub fn open(bytes: Vec<u8>, ctx: &egui::Context) -> Result<Self, String> {
        let pdf = catch_unwind(AssertUnwindSafe(|| Pdf::new(bytes)))
            .map_err(|_| "The PDF is damaged and cannot be read.".to_owned())?
            .map_err(|error| format!("The PDF cannot be read: {error}."))?;
        let sizes: Vec<Vec2> = pdf
            .pages()
            .iter()
            .map(|page| {
                let (width, height) = page.render_dimensions();
                vec2(width.max(1.0), height.max(1.0))
            })
            .collect();
        if sizes.is_empty() {
            return Err("The PDF has no pages.".into());
        }
        let shared = Arc::new(Shared::default());
        shared.lock().contents.resize_with(sizes.len(), || None);
        let pdf = Arc::new(pdf);
        {
            let (pdf, shared, ctx) = (Arc::clone(&pdf), Arc::clone(&shared), ctx.clone());
            thread::spawn(move || draw_pages(&pdf, &shared, &ctx));
        }
        {
            let (shared, ctx) = (Arc::clone(&shared), ctx.clone());
            thread::spawn(move || read_pages(&pdf, &shared, &ctx));
        }
        Ok(Self { sizes, shared })
    }

    pub fn image(&self, page: usize) -> Option<Arc<PageImage>> {
        self.shared.lock().images.get(&page).cloned()
    }

    pub fn content(&self, page: usize) -> Option<Arc<PageContent>> {
        self.shared.lock().contents.get(page)?.clone()
    }

    /// Pages whose text has been read so far.
    pub fn contents(&self) -> Vec<Option<Arc<PageContent>>> {
        self.shared.lock().contents.clone()
    }

    /// Asks for pages in order of urgency and forgets images of pages not in `keep`.
    pub fn want(&self, pages: &[usize], scale: f32, keep: &std::ops::RangeInclusive<usize>) {
        let mut state = self.shared.lock();
        state.images.retain(|page, _| keep.contains(page));
        state.wanted = pages
            .iter()
            .map(|page| (*page, limited_scale(self.sizes[*page], scale)))
            .filter(
                |(page, scale)| match state.images.get(page).map(Arc::as_ref) {
                    Some(PageImage::Ready { scale: ready, .. }) => (ready - scale).abs() > 0.001,
                    Some(PageImage::Failed) => false,
                    None => true,
                },
            )
            .collect();
        if !state.wanted.is_empty() {
            self.shared.wake.notify_all();
        }
    }
}

/// Keeps a page image within what a texture can hold.
fn limited_scale(size: Vec2, scale: f32) -> f32 {
    scale
        .min(MAX_SIDE / size.x)
        .min(MAX_SIDE / size.y)
        .min((MAX_AREA / (size.x * size.y)).sqrt())
}

fn draw_pages(pdf: &Pdf, shared: &Shared, ctx: &egui::Context) {
    let mut cache = RenderCache::new();
    let settings = InterpreterSettings::default();
    loop {
        let (index, scale) = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    return;
                }
                if !state.wanted.is_empty() {
                    break state.wanted.remove(0);
                }
                state = shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let drawn = catch_unwind(AssertUnwindSafe(|| {
            let pixmap = hayro::render(
                &pdf.pages()[index],
                &cache,
                &settings,
                &RenderSettings::default(),
                &hayro::PixmapSettings {
                    x_scale: scale,
                    y_scale: scale,
                    bg_color: WHITE,
                },
            );
            let size = [usize::from(pixmap.width()), usize::from(pixmap.height())];
            egui::ColorImage::from_rgba_premultiplied(size, pixmap.data_as_u8_slice())
        }));
        let image = match drawn {
            Ok(image) => PageImage::Ready {
                scale,
                texture: ctx.load_texture(
                    format!("pdf-page-{index}"),
                    image,
                    egui::TextureOptions::LINEAR,
                ),
            },
            Err(_) => {
                cache = RenderCache::new();
                PageImage::Failed
            }
        };
        shared.lock().images.insert(index, Arc::new(image));
        ctx.request_repaint();
    }
}

fn read_pages(pdf: &Pdf, shared: &Shared, ctx: &egui::Context) {
    let destinations = catch_unwind(AssertUnwindSafe(|| Destinations::read(pdf)));
    let destinations = destinations.unwrap_or_default();
    let settings = InterpreterSettings::default();
    for (index, page) in pdf.pages().iter().enumerate() {
        if shared.lock().stop {
            return;
        }
        let content = catch_unwind(AssertUnwindSafe(|| {
            let transform = page.initial_transform(true).to_kurbo();
            let (width, height) = page.render_dimensions();
            let area = hayro::kurbo::Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
            // A new cache per page keeps memory flat in long documents.
            let cache = InterpreterCache::new();
            let mut context = Context::new(transform, area, &cache, pdf.xref(), settings.clone());
            let mut device = TextDevice::default();
            interpret_page(page, &mut context, &mut device);
            PageContent {
                text: device.text,
                links: destinations.links(page),
            }
        }));
        // A page that cannot be read has no text to find; its image reports the failure.
        let content = content.unwrap_or(PageContent {
            text: PageText::default(),
            links: Vec::new(),
        });
        shared.lock().contents[index] = Some(Arc::new(content));
        ctx.request_repaint();
    }
}

fn map(transform: Affine, x: f64, y: f64) -> Pos2 {
    let point = transform * Point::new(x, y);
    pos2(point.x as f32, point.y as f32)
}

#[derive(Default)]
struct TextDevice {
    text: PageText,
    /// Where the previous glyph ended, and its height.
    last: Option<(Pos2, f32)>,
}

impl TextDevice {
    /// PDFs made by TeX store no spaces, so gaps and line changes are read from positions.
    fn separate(&mut self, start: Pos2, height: f32) {
        let Some((end, previous)) = self.last else {
            return;
        };
        let size = height.max(previous);
        let separator = if (start.y - end.y).abs() > size * 0.6 || start.x < end.x - size {
            '\n'
        } else if start.x - end.x > size * 0.16 {
            ' '
        } else {
            return;
        };
        if self.text.chars.last().is_some_and(|c| !c.is_whitespace()) {
            self.text.chars.push(separator);
            self.text.boxes.push(Rect::from_min_max(
                pos2(end.x, end.y - previous * 0.8),
                pos2(end.x, end.y + previous * 0.2),
            ));
        }
    }
}

impl<'a> Device<'a> for TextDevice {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            let Some(unicode) = glyph.as_unicode() else {
                continue;
            };
            let transform = props.transform * glyph.transform();
            let advance = match &**glyph {
                Glyph::Outline(outline) => outline.advance_width(),
                Glyph::Type3(glyph) => glyph.advance_width(),
            };
            let advance = f64::from(advance.unwrap_or(500.0));
            let (start, end) = (map(transform, 0.0, 0.0), map(transform, advance, 0.0));
            let height = (map(transform, 0.0, 1000.0) - start).length();
            if !height.is_finite() || !start.is_finite() || !end.is_finite() {
                continue;
            }
            let text = match unicode {
                BfString::Char(c) => c.to_string(),
                BfString::String(text) => text,
            };
            let text = match text.as_str() {
                "\u{fb00}" => "ff",
                "\u{fb01}" => "fi",
                "\u{fb02}" => "fl",
                "\u{fb03}" => "ffi",
                "\u{fb04}" => "ffl",
                text => text,
            };
            if text.chars().all(char::is_whitespace) {
                continue;
            }
            self.separate(start, height);
            let area =
                Rect::from_two_pos(map(transform, 0.0, -200.0), map(transform, advance, 800.0));
            for c in text.chars() {
                self.text.chars.push(c);
                self.text.boxes.push(area);
            }
            self.last = Some((end, height));
        }
    }
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

/// Named places in the document, resolved to pages.
#[derive(Default)]
struct Destinations {
    pages: HashMap<ObjectIdentifier, (usize, Affine)>,
    names: HashMap<Vec<u8>, Target>,
}

impl Destinations {
    fn read(pdf: &Pdf) -> Self {
        let mut found = Self::default();
        for (index, page) in pdf.pages().iter().enumerate() {
            if let Some(id) = page.raw().obj_id() {
                let transform = page.initial_transform(true).to_kurbo();
                found.pages.insert(id, (index, transform));
            }
        }
        let xref = pdf.xref();
        let Some(root) = xref.get::<Dict<'_>>(xref.root_id()) else {
            return found;
        };
        if let Some(old) = root.get::<Dict<'_>>("Dests") {
            for key in old.keys() {
                if let Some(value) = old.get::<Object<'_>>(key.as_ref()) {
                    let target = found.target(&value);
                    found.names.insert(key.as_ref().to_vec(), target);
                }
            }
        }
        if let Some(tree) = root
            .get::<Dict<'_>>("Names")
            .and_then(|names| names.get::<Dict<'_>>("Dests"))
        {
            found.read_tree(&tree, 0);
        }
        found
    }

    fn read_tree(&mut self, node: &Dict<'_>, depth: usize) {
        // A damaged file can make the tree refer to itself.
        if depth > 16 {
            return;
        }
        if let Some(names) = node.get::<Array<'_>>("Names") {
            let mut entries = names.iter::<Object<'_>>();
            while let (Some(key), Some(value)) = (entries.next(), entries.next()) {
                if let Object::String(key) = key {
                    let target = self.target(&value);
                    self.names.insert(key.as_bytes().to_vec(), target);
                }
            }
        }
        if let Some(kids) = node.get::<Array<'_>>("Kids") {
            for kid in kids.iter::<Dict<'_>>() {
                self.read_tree(&kid, depth + 1);
            }
        }
    }

    fn named(&self, name: &[u8]) -> Target {
        self.names.get(name).cloned().unwrap_or(Target::Unavailable)
    }

    fn target(&self, value: &Object<'_>) -> Target {
        match value {
            Object::String(name) => self.named(name.as_bytes()),
            Object::Name(name) => self.named(name.as_ref()),
            Object::Dict(dict) => dict
                .get::<Array<'_>>("D")
                .map_or(Target::Unavailable, |place| self.place(&place)),
            Object::Array(place) => self.place(place),
            _ => Target::Unavailable,
        }
    }

    fn place(&self, place: &Array<'_>) -> Target {
        let mut items = place.raw_iter();
        let Some(MaybeRef::Ref(page)) = items.next() else {
            return Target::Unavailable;
        };
        let Some((index, transform)) = self.pages.get(&page.into()) else {
            return Target::Unavailable;
        };
        let items: Vec<Object<'_>> = place.iter::<Object<'_>>().skip(1).collect();
        let kind = match items.first() {
            Some(Object::Name(name)) => name.as_ref().to_vec(),
            _ => Vec::new(),
        };
        let top = match kind.as_slice() {
            b"XYZ" => items.get(2),
            b"FitH" | b"FitBH" => items.get(1),
            _ => None,
        };
        let top = top.and_then(|value| value.clone().into_f32());
        Target::Page(
            *index,
            top.map(|top| map(*transform, 0.0, f64::from(top)).y),
        )
    }

    fn links(&self, page: &Page<'_>) -> Vec<Link> {
        let Some(annotations) = page.raw().get::<Array<'_>>("Annots") else {
            return Vec::new();
        };
        let transform = page.initial_transform(true).to_kurbo();
        annotations
            .iter::<Dict<'_>>()
            .filter(|link| {
                link.get::<Name<'_>>("Subtype")
                    .is_some_and(|kind| kind.as_ref() == b"Link")
            })
            .filter_map(|link| {
                let sides: Vec<f32> = link.get::<Array<'_>>("Rect")?.iter::<f32>().collect();
                let [a, b, c, d] = sides[..] else {
                    return None;
                };
                let corner = |x: f32, y: f32| map(transform, f64::from(x), f64::from(y));
                let target = match link.get::<Dict<'_>>("A") {
                    Some(action) => match action.get::<PdfString<'_>>("URI") {
                        Some(address) => {
                            Target::Web(String::from_utf8_lossy(address.as_bytes()).into_owned())
                        }
                        None => action
                            .get::<Object<'_>>("D")
                            .map_or(Target::Unavailable, |place| self.target(&place)),
                    },
                    None => link
                        .get::<Object<'_>>("Dest")
                        .map_or(Target::Unavailable, |place| self.target(&place)),
                };
                Some(Link {
                    area: Rect::from_two_pos(corner(a, b), corner(c, d)),
                    target,
                })
            })
            .collect()
    }
}

/// Positions of `query` in the text, ignoring case and treating any whitespace as equal.
pub fn find(text: &PageText, query: &[char], limit: usize) -> Vec<std::ops::Range<usize>> {
    let same = |a: char, b: char| {
        a == b || (a.is_whitespace() && b.is_whitespace()) || a.to_lowercase().eq(b.to_lowercase())
    };
    let mut found = Vec::new();
    let mut at = 0;
    while !query.is_empty() && at + query.len() <= text.chars.len() && found.len() < limit {
        let window = &text.chars[at..at + query.len()];
        if window.iter().zip(query).all(|(a, b)| same(*a, *b)) {
            found.push(at..at + query.len());
            at += query.len();
        } else {
            at += 1;
        }
    }
    found
}
