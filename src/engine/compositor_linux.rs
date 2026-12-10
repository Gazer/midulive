//! Compositor de Linux: CPU + tiny-skia. Mantiene la misma API pública que el
//! compositor Metal de macOS (capas, escenas, transiciones y preview) para que
//! el resto del motor no cambie. La salida de programa es NV12 para FFmpeg; el
//! preview es BGRA para GPUI.

use super::gpu::Renderer;
use super::sys::{BufferPool, ColorMatrix, PixelBuffer};
use crate::config::{
    Canvas, ChatBackground, ChatFeed, ChatHighlight, Countdown, CountdownFont, CountdownWeight, Crop, Mask, Scene,
    Source, SourceKind, TwitchAlert, TwitchAlertStyle,
};
use cosmic_text::{Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;
use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, Mask as SkiaMask, Paint, PathBuilder, Pixmap, PixmapPaint,
    PremultipliedColorU8, Rect as SkRect, Stroke, Transform,
};

/// Recursos del compositor. En Linux no hay dispositivo Metal: existe para no
/// cambiar la firma que usa el motor.
#[derive(Clone, Copy, Debug, Default)]
pub struct MetalResources;

impl MetalResources {
    pub fn prepare() -> Option<Self> {
        Some(Self)
    }
}

pub struct SourceFrame {
    pub frame: PixelBuffer,
    pub person: Option<PixelBuffer>,
}

#[derive(Clone)]
enum LayerFrame {
    Live(PixelBuffer),
    Raster(PixelBuffer),
}

impl LayerFrame {
    fn buffer(&self) -> &PixelBuffer {
        match self {
            Self::Live(frame) | Self::Raster(frame) => frame,
        }
    }
}

#[derive(Clone)]
enum LayerContent {
    Color(u32),
    Frame(LayerFrame),
}

#[derive(Clone, Copy)]
struct Shape {
    w: f32,
    h: f32,
    radius: f32,
    border: f32,
    border_rgb: u32,
}

#[derive(Clone, Default)]
struct LayerFx {
    person: Option<PixelBuffer>,
    shape: Option<Shape>,
    shadow: Option<(f32, f32)>,
}

#[derive(Clone)]
pub struct Layer {
    content: LayerContent,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
    region: [f32; 4],
    fx: LayerFx,
}

const FULL_REGION: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Program,
    Preview(u32, u32),
}

#[derive(Clone, PartialEq)]
enum Detail {
    Static,
    Countdown(u64),
    Chat(u64),
    Feed(u64),
}

struct CachedImage {
    source: SourceKind,
    detail: Detail,
    image: Rc<PixelBuffer>,
}

type ImageCache = Rc<RefCell<HashMap<u64, Vec<CachedImage>>>>;

struct TextSystem {
    fonts: FontSystem,
    cache: SwashCache,
}

impl TextSystem {
    fn new() -> Self {
        Self { fonts: FontSystem::new(), cache: SwashCache::new() }
    }
}

struct FeedState {
    style: ChatFeed,
    messages: Arc<Vec<crate::config::ChatMessage>>,
    live: bool,
    image: Option<Rc<PixelBuffer>>,
    dirty: bool,
}

pub struct PendingRender {
    buffer: PixelBuffer,
    preview: Option<PixelBuffer>,
}

pub struct Compositor {
    canvas: (u32, u32),
    cache: ImageCache,
    pub native_sizes: HashMap<u64, (f32, f32)>,
    sizes_changed: bool,
    texts: TextSystem,
    chat: Option<Arc<ChatHighlight>>,
    chat_since: Option<Instant>,
    clock: Instant,
    chat_settling: bool,
    pub chat_rect: Option<(f32, f32, f32, f32)>,
    feeds: HashMap<u64, FeedState>,    feed_messages: Arc<Vec<crate::config::ChatMessage>>,
    feed_live: bool,
    twitch_layers: Vec<Layer>,
    twitch_preview_only: bool,
    _seen_loaded: u64,
}

impl Compositor {
    pub fn new(_metal: MetalResources) -> Self {
        Self {
            canvas: (1280, 720),
            cache: Rc::new(RefCell::new(HashMap::new())),
            native_sizes: HashMap::new(),
            sizes_changed: false,
            texts: TextSystem::new(),
            chat: None,
            chat_since: None,
            clock: Instant::now(),
            chat_settling: false,
            chat_rect: None,
            feeds: HashMap::new(),
            feed_messages: Default::default(),
            feed_live: false,
            twitch_layers: Vec::new(),
            twitch_preview_only: false,
            _seen_loaded: 0,
        }
    }

    pub fn renderer(&self) -> Renderer {
        Renderer::Cpu { name: "CPU (tiny-skia)".to_string() }
    }

    pub fn set_canvas(&mut self, width: u32, height: u32) {
        self.canvas = (width.max(16) & !1, height.max(16) & !1);
    }

    pub fn release_unused_pools(&mut self, _program: bool, _preview: bool) {}
    pub fn finish_transition(&self) {}

    pub fn share_images(&mut self, other: &Compositor) {
        self.cache = other.cache.clone();
    }

    pub fn clear_images(&self) {
        self.cache.borrow_mut().clear();
    }

    pub fn retain_sources(&mut self, keep: &HashMap<u64, bool>, chat: Option<Arc<ChatHighlight>>) {
        self.feeds.retain(|id, _| keep.get(id) == Some(&true));
        let chat_changed = self.chat != chat;
        let same_message = matches!((&self.chat, &chat), (Some(old), Some(new)) if old.key == new.key);
        if chat_changed && !same_message {
            self.chat_since = chat.is_some().then_some(self.clock);
            self.chat_settling = true;
        }
        self.chat = chat;
        self.cache.borrow_mut().retain(|id, entries| {
            if keep.get(id) == Some(&true) {
                return true;
            }
            entries.retain(|e| e.detail == Detail::Static);
            !entries.is_empty()
        });
        let previous = self.native_sizes.len();
        self.native_sizes.retain(|id, _| keep.contains_key(id));
        self.sizes_changed |= self.native_sizes.len() != previous;
    }

    fn note_size(&mut self, id: u64, size: (f32, f32)) {
        self.sizes_changed |= self.native_sizes.insert(id, size) != Some(size);
    }

    pub fn take_sizes_changed(&mut self) -> bool {
        std::mem::take(&mut self.sizes_changed)
    }

    pub fn compose(&mut self, scene: &Scene, frame_for: impl FnMut(usize) -> Option<SourceFrame>) -> Vec<Layer> {
        self.compose_at(scene, crate::config::now_ms(), frame_for)
    }

    pub fn compose_at(
        &mut self,
        scene: &Scene,
        now_ms: u64,
        mut frame_for: impl FnMut(usize) -> Option<SourceFrame>,
    ) -> Vec<Layer> {
        self.chat_rect = None;
        let mut layers = Vec::with_capacity(scene.sources.len());
        for (index, source) in scene.sources.iter().enumerate() {
            if !source.visible || source.w < 1.0 || source.h < 1.0 || source.opacity <= 0.001 {
                self.feeds.remove(&source.id);
                continue;
            }
            let frame: Option<(LayerFrame, Option<PixelBuffer>)> = match &source.kind {
                SourceKind::TwitchAlerts(_) => continue,
                SourceKind::ChatFeed(style) => {
                    self.note_size(source.id, (source.w, source.h));
                    let state = self.feed_state(source.id, style);
                    let stale = state.dirty;
                    if stale || state.image.is_none() {
                        let messages = self.feed_messages.clone();
                        let live = self.feed_live;
                        let image = render_feed(&mut self.texts, style, &messages, live, (source.w, source.h));
                        if let Some(state) = self.feeds.get_mut(&source.id) {
                            state.image = image.map(Rc::new);
                            state.dirty = false;
                        }
                    }
                    let image = self.feeds.get(&source.id).and_then(|s| s.image.clone());
                    image.map(|image| (LayerFrame::Raster((*image).clone()), None))
                }
                SourceKind::Color { rgb } => {
                    self.note_size(source.id, (source.w, source.h));
                    layers.push(Layer {
                        content: LayerContent::Color(*rgb),
                        x: source.x,
                        y: source.y,
                        w: source.w,
                        h: source.h,
                        opacity: source.opacity,
                        region: FULL_REGION,
                        fx: LayerFx::default(),
                    });
                    continue;
                }
                SourceKind::Image { path } => {
                    let image = self.cached(source, Detail::Static, |_this| load_image(path));
                    image.map(|image| (LayerFrame::Raster((*image).clone()), None))
                }
                SourceKind::Text { text, size, rgb } => {
                    let image = self.cached(source, Detail::Static, |this| {
                        text_card(this, text, *size, *rgb, None)
                    });
                    image.map(|image| (LayerFrame::Raster((*image).clone()), None))
                }
                SourceKind::Countdown(countdown) => {
                    let detail = Detail::Countdown(detail_hash(countdown, now_ms));
                    let image = self.cached(source, detail, |this| {
                        countdown_card(this, countdown, now_ms)
                    });
                    image.map(|image| (LayerFrame::Raster((*image).clone()), None))
                }
                SourceKind::Chat(style) => {
                    let Some(chat) = self.chat.clone() else {
                        self.cache.borrow_mut().remove(&source.id);
                        continue;
                    };
                    let detail = Detail::Chat(chat.key);
                    let wrap = source.w.max(120.0);
                    let image = self.cached(source, detail, |this| {
                        chat_card(this, &chat, style.size, wrap)
                    });
                    let Some(image) = image else { continue };
                    let (iw, ih) = (image.width() as f32, image.height() as f32);
                    if iw < 1.0 || ih < 1.0 {
                        continue;
                    }
                    self.note_size(source.id, (iw, ih));
                    let fit = (source.w / iw).min(source.h / ih).min(1.0);
                    let opacity = source.opacity * self.chat_pose();
                    let vertical = self.canvas.1 > self.canvas.0;
                    let (w, h) = (iw * fit, ih * fit);
                    let (x, y) = if vertical {
                        (source.x + (source.w - w) / 2.0, source.y + (source.h - h) / 2.0)
                    } else {
                        (source.x, source.y + source.h - h)
                    };
                    if self.chat.is_some() {
                        self.chat_rect = Some((x, y, w, h));
                    }
                    layers.push(Layer {
                        content: LayerContent::Frame(LayerFrame::Raster((*image).clone())),
                        x,
                        y,
                        w,
                        h,
                        opacity,
                        region: FULL_REGION,
                        fx: LayerFx::default(),
                    });
                    continue;
                }
                SourceKind::Display { .. }
                | SourceKind::Window { .. }
                | SourceKind::Camera { .. }
                | SourceKind::Video { .. }
                | SourceKind::Browser(_) => frame_for(index).map(|s| (LayerFrame::Live(s.frame), s.person)),
            };
            let Some((frame, person)) = frame else { continue };
            let iw = frame.buffer().width() as f32;
            let ih = frame.buffer().height() as f32;
            if iw < 1.0 || ih < 1.0 {
                continue;
            }
            self.note_size(source.id, (iw, ih));
            let ((x, y, w, h), _) = crate::config::contain(source.rect(), source.crop.visible((iw, ih)));
            let region = source.crop.uv((iw, ih));
            let effects = &source.effects;
            let person = person.filter(|_| effects.remove_background);
            let radius = match effects.mask {
                Mask::None => 0.0,
                Mask::Rounded => effects.radius.max(0.0),
                Mask::Circle => 1.0e6,
            };
            let border = effects.border_width.clamp(0.0, w.min(h) / 2.0);
            let (shape_w, shape_h) = if effects.mask == Mask::Circle { (w.min(h), w.min(h)) } else { (w, h) };
            let shape = Shape { w: shape_w, h: shape_h, radius, border, border_rgb: effects.border_rgb };
            if effects.shadow {
                let blur = (w.min(h) * 0.05).clamp(6.0, 48.0);
                let dy = blur * 0.45;
                let (sx, sy, sw, sh) = if person.is_some() {
                    (x, y + dy, w, h)
                } else {
                    (x - blur * 1.5, y - blur * 1.5 + dy, w + blur * 3.0, h + blur * 3.0)
                };
                layers.push(Layer {
                    content: LayerContent::Color(0),
                    x: sx,
                    y: sy,
                    w: sw,
                    h: sh,
                    opacity: source.opacity,
                    region,
                    fx: LayerFx { person: person.clone(), shape: Some(shape), shadow: Some((blur, 0.5)) },
                });
            }
            let shaped = effects.mask != Mask::None || border > 0.0;
            layers.push(Layer {
                content: LayerContent::Frame(frame),
                x,
                y,
                w,
                h,
                opacity: source.opacity,
                region,
                fx: LayerFx { person, shape: shaped.then_some(shape), shadow: None },
            });
        }
        self.chat_settling &= self.chat_animating();
        layers
    }

    fn feed_state(&mut self, id: u64, style: &ChatFeed) -> &mut FeedState {
        let current = Arc::as_ptr(&self.feed_messages);
        let previous = self.feeds.get(&id).map(|s| Arc::as_ptr(&s.messages));
        let changed = previous.is_none_or(|previous| previous != current);
        let messages = self.feed_messages.clone();
        let live = self.feed_live;
        let entry = self.feeds.entry(id).or_insert_with(|| FeedState {
            style: style.clone(),
            messages: messages.clone(),
            live,
            image: None,
            dirty: true,
        });
        if entry.style != *style || changed || entry.live != live {
            entry.style = style.clone();
            entry.messages = messages;
            entry.live = live;
            entry.dirty = true;
        }
        entry
    }

    fn cached(
        &mut self,
        source: &Source,
        detail: Detail,
        make: impl FnOnce(&mut TextSystem) -> Option<PixelBuffer>,
    ) -> Option<Rc<PixelBuffer>> {
        {
            let cache = self.cache.borrow();
            if let Some(entries) = cache.get(&source.id)
                && let Some(hit) = entries.iter().find(|e| e.source == source.kind && e.detail == detail)
            {
                return Some(hit.image.clone());
            }
        }
        let image = make(&mut self.texts).map(Rc::new)?;
        self.cache.borrow_mut().entry(source.id).or_default().push(CachedImage {
            source: source.kind.clone(),
            detail,
            image: image.clone(),
        });
        Some(image)
    }

    pub fn waiting_for_images(&self) -> bool {
        false
    }

    pub fn has_fresh_images(&self) -> bool {
        false
    }

    pub fn set_clock(&mut self, tick: Instant) {
        self.clock = tick;
    }

    fn chat_pose(&self) -> f32 {
        match self.chat_since {
            Some(since) => {
                let t = self.clock.saturating_duration_since(since).as_secs_f32() / 0.7;
                (t * 3.0).min(1.0)
            }
            None => 1.0,
        }
    }

    fn chat_animating(&self) -> bool {
        self.chat_since.is_some_and(|since| self.clock < since + std::time::Duration::from_millis(700))
    }

    pub fn animating(&self) -> bool {
        self.chat_animating() || self.chat_settling
    }

    pub fn update_feeds(&mut self, messages: &Arc<Vec<crate::config::ChatMessage>>, live: bool) -> bool {
        let changed = live != self.feed_live || !Arc::ptr_eq(messages, &self.feed_messages);
        if changed {
            self.feed_messages = messages.clone();
            self.feed_live = live;
            for feed in self.feeds.values_mut() {
                feed.dirty = true;
            }
        }
        changed
    }

    pub fn needs_chat_settle(&self) -> bool {
        self.chat_settling
    }

    pub fn set_twitch_alert(&mut self, _alert: Option<Arc<TwitchAlert>>) {}
    pub fn take_twitch_layers(&mut self) -> Option<TwitchLayers> {
        let layers = std::mem::take(&mut self.twitch_layers);
        (!layers.is_empty()).then_some(TwitchLayers { layers, preview_only: self.twitch_preview_only })
    }
    pub fn shows_twitch_alert(&self) -> bool {
        false
    }

    fn render_layers(&mut self, layers: &[Layer], w: u32, h: u32) -> Pixmap {
        let mut canvas = Pixmap::new(w, h).expect("pixmap del lienzo");
        let background = layers.iter().rev().find_map(|layer| {
            let LayerContent::Color(rgb) = layer.content else { return None };
            (layer.opacity >= 1.0
                && layer.fx.shadow.is_none()
                && layer.fx.shape.is_none()
                && layer.fx.person.is_none()
                && layer.x <= 0.0
                && layer.y <= 0.0
                && layer.x + layer.w >= w as f32
                && layer.y + layer.h >= h as f32)
                .then_some(rgb)
        });
        canvas.fill(Color::from_rgba8(
            ((background.unwrap_or(0) >> 16) & 255) as u8,
            ((background.unwrap_or(0) >> 8) & 255) as u8,
            (background.unwrap_or(0) & 255) as u8,
            255,
        ));
        for layer in layers {
            draw_layer(&mut canvas, layer);
        }
        if std::env::var_os("MIDULIVE_DEBUG_CANVAS").is_some() {
            let at = (h as usize / 2) * w as usize + (w as usize / 2);
            if let Some(px) = canvas.pixels().get(at) {
                let c = px.demultiply();
                eprintln!("[canvas] {}x{} sample rgba={:?} bg={:#x}", w, h, (c.red(), c.green(), c.blue(), c.alpha()), background.unwrap_or(0));
            }
        }
        canvas
    }

    pub fn render(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        self.render_frame(layers, target, None).map(|(frame, _)| frame)
    }

    pub fn render_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let pending = self.submit_frame(layers, target, preview_size)?;
        self.complete_render(pending)
    }

    pub fn submit_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let (cw, ch) = self.canvas;
        let canvas = self.render_layers(layers, cw, ch);
        let buffer = match target {
            Target::Program => pixmap_to_nv12(&canvas)?,
            Target::Preview(pw, ph) => {
                let scaled = scale_pixmap(&canvas, pw.max(16) & !1, ph.max(16) & !1);
                pixmap_to_bgra(&scaled)?
            }
        };
        let preview = preview_size.and_then(|(pw, ph)| {
            let scaled = scale_pixmap(&canvas, pw.max(16) & !1, ph.max(16) & !1);
            pixmap_to_bgra(&scaled)
        });
        Some(PendingRender { buffer, preview })
    }

    #[cfg(test)]
    pub fn render_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let pending = self.submit_transition(first, second, opacity, target, preview_size)?;
        self.complete_render(pending)
    }

    pub fn submit_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let (cw, ch) = self.canvas;
        let a = self.render_layers(first, cw, ch);
        let mut canvas = Pixmap::new(cw, ch)?;
        if second.is_some() {
            canvas.draw_pixmap(
                0,
                0,
                a.as_ref(),
                &PixmapPaint { opacity: 1.0, quality: FilterQuality::Bilinear, ..Default::default() },
                Transform::identity(),
                None,
            );
        } else {
            canvas.fill(Color::from_rgba8(0, 0, 0, 255));
            canvas.draw_pixmap(
                0,
                0,
                a.as_ref(),
                &PixmapPaint { opacity: opacity.clamp(0.0, 1.0), quality: FilterQuality::Bilinear, ..Default::default() },
                Transform::identity(),
                None,
            );
        }
        if let Some(second) = second {
            let b = self.render_layers(second, cw, ch);
            canvas.draw_pixmap(
                0,
                0,
                b.as_ref(),
                &PixmapPaint { opacity: opacity.clamp(0.0, 1.0), quality: FilterQuality::Bilinear, ..Default::default() },
                Transform::identity(),
                None,
            );
        }
        let buffer = match target {
            Target::Program => pixmap_to_nv12(&canvas)?,
            Target::Preview(pw, ph) => {
                let scaled = scale_pixmap(&canvas, pw.max(16) & !1, ph.max(16) & !1);
                pixmap_to_bgra(&scaled)?
            }
        };
        let preview = preview_size.and_then(|(pw, ph)| {
            let scaled = scale_pixmap(&canvas, pw.max(16) & !1, ph.max(16) & !1);
            pixmap_to_bgra(&scaled)
        });
        Some(PendingRender { buffer, preview })
    }

    pub fn complete_render(&mut self, pending: PendingRender) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        Some((pending.buffer, pending.preview))
    }

    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        Layer {
            content: LayerContent::Frame(LayerFrame::Live(frame)),
            x: 0.0,
            y: 0.0,
            w: self.canvas.0 as f32,
            h: self.canvas.1 as f32,
            opacity,
            region: FULL_REGION,
            fx: LayerFx::default(),
        }
    }

    pub fn render_preview_from_output(&mut self, output: &PixelBuffer, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let layer = self.full_layer(output.clone(), 1.0);
        self.render(&[layer], Target::Preview(pw, ph))
    }
}

pub struct TwitchLayers {
    pub layers: Vec<Layer>,
    pub preview_only: bool,
}

// ---------- Rasterizado de texto y tarjetas ----------

fn text_metrics(size: f32) -> Metrics {
    Metrics::new(size.max(1.0), size.max(1.0) * 1.2)
}

fn font_family(font: CountdownFont) -> Family<'static> {
    match font {
        CountdownFont::Mono => Family::Monospace,
        CountdownFont::Serif => Family::Serif,
        CountdownFont::Rounded | CountdownFont::System => Family::SansSerif,
    }
}

fn font_weight(weight: CountdownWeight) -> Weight {
    match weight {
        CountdownWeight::Regular => Weight::NORMAL,
        CountdownWeight::Semibold => Weight::SEMIBOLD,
        CountdownWeight::Bold => Weight::BOLD,
        CountdownWeight::Black => Weight::BLACK,
    }
}

fn shape_text(
    texts: &mut TextSystem,
    text: &str,
    size: f32,
    weight: Weight,
    family: Family<'static>,
    max_width: Option<f32>,
) -> (Buffer, f32, f32) {
    let mut buffer = Buffer::new(&mut texts.fonts, text_metrics(size));
    buffer.set_size(max_width, None);
    let attrs = Attrs::new().family(family).weight(weight);
    buffer.set_text(text, &attrs, Shaping::Advanced, None);
    buffer.shape_until_scroll(&mut texts.fonts, false);
    let mut width: f32 = 0.0;
    let mut height: f32 = 0.0;
    for run in buffer.layout_runs() {
        width = width.max(run.line_w);
        height = height.max(run.line_top + run.line_height);
    }
    (buffer, width, height)
}

fn draw_text(
    texts: &mut TextSystem,
    pixmap: &mut Pixmap,
    buffer: &mut Buffer,
    at: (f32, f32),
    rgb: u32,
    alpha: f32,
) {
    let color = TextColor::rgba(
        ((rgb >> 16) & 255) as u8,
        ((rgb >> 8) & 255) as u8,
        (rgb & 255) as u8,
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    );
    let (ox, oy) = at;
    let width = pixmap.width() as i32;
    let height = pixmap.height() as i32;
    buffer.draw(&mut texts.fonts, &mut texts.cache, color, |x, y, w, h, color| {
        let (r, g, b, a) = color.as_rgba_tuple();
        if a == 0 {
            return;
        }
        for py in 0..h as i32 {
            for px in 0..w as i32 {
                let tx = ox.round() as i32 + x + px;
                let ty = oy.round() as i32 + y + py;
                if tx < 0 || ty < 0 || tx >= width || ty >= height {
                    continue;
                }
                blend_pixel(pixmap, tx as u32, ty as u32, r, g, b, a);
            }
        }
    });
}

fn blend_pixel(pixmap: &mut Pixmap, x: u32, y: u32, r: u8, g: u8, b: u8, a: u8) {
    let width = pixmap.width();
    let Some(slot) = pixmap.pixels_mut().get_mut((y * width + x) as usize) else { return };
    let dst = slot.demultiply();
    let sa = a as u32;
    let da = dst.alpha() as u32;
    let inv = 255 - sa;
    let out_a = sa + da * inv / 255;
    let channel = |src: u8, dst: u8| ((src as u32 * sa + dst as u32 * da * inv / 255) / out_a.max(1)) as u8;
    let premultiply = |value: u8| ((value as u32 * out_a + 127) / 255).min(out_a) as u8;
    *slot = PremultipliedColorU8::from_rgba(
        premultiply(channel(r, dst.red())),
        premultiply(channel(g, dst.green())),
        premultiply(channel(b, dst.blue())),
        out_a as u8,
    )
    .unwrap_or(*slot);
}

fn rounded_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<tiny_skia::Path> {
    let r = radius.max(0.0).min(w.min(h) / 2.0);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    if r <= 0.0 {
        return Some(PathBuilder::from_rect(SkRect::from_xywh(x, y, w, h)?));
    }
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn fill_card(pixmap: &mut Pixmap, rgb: u32, alpha: f32, radius: f32) {
    let (w, h) = (pixmap.width() as f32, pixmap.height() as f32);
    let Some(path) = rounded_path(0.0, 0.0, w, h, radius) else { return };
    let mut paint = Paint::default();
    paint.set_color_rgba8(
        ((rgb >> 16) & 255) as u8,
        ((rgb >> 8) & 255) as u8,
        (rgb & 255) as u8,
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    );
    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
}

fn text_card(texts: &mut TextSystem, text: &str, size: f32, rgb: u32, background: Option<(u32, f32, f32)>) -> Option<PixelBuffer> {
    if text.is_empty() {
        return None;
    }
    let (mut buffer, w, h) = shape_text(texts, text, size, Weight::BOLD, Family::SansSerif, None);
    let (pad, radius) = background.map_or((0.0, 0.0), |(_, _, radius)| (radius.max(0.0) * 0.7, radius));
    let pw = (w.ceil() + pad * 2.0).max(1.0) as u32;
    let ph = (h.ceil() + pad * 2.0).max(1.0) as u32;
    let mut pixmap = Pixmap::new(pw, ph)?;
    if let Some((bg, alpha, _)) = background {
        fill_card(&mut pixmap, bg, alpha, radius);
    }
    draw_text(texts, &mut pixmap, &mut buffer, (pad, pad), rgb, 1.0);
    Some(pixmap_to_premultiplied_bgra(&pixmap)?)
}

fn countdown_card(texts: &mut TextSystem, countdown: &Countdown, now_ms: u64) -> Option<PixelBuffer> {
    let text = countdown.display_text(now_ms);
    let style = &countdown.style;
    let (mut buffer, w, h) = shape_text(
        texts,
        &text,
        style.size,
        font_weight(style.weight),
        font_family(style.font),
        None,
    );
    let pad = if style.background { style.bg_padding.max(0.0) } else { 0.0 };
    let pw = (w.ceil() + pad * 2.0).max(1.0) as u32;
    let ph = (h.ceil() + pad * 2.0).max(1.0) as u32;
    let mut pixmap = Pixmap::new(pw, ph)?;
    if style.background {
        fill_card(&mut pixmap, style.bg_rgb, style.bg_opacity, style.bg_radius);
    }
    draw_text(texts, &mut pixmap, &mut buffer, (pad, pad), style.rgb, 1.0);
    Some(pixmap_to_premultiplied_bgra(&pixmap)?)
}

fn chat_card(texts: &mut TextSystem, chat: &ChatHighlight, size: f32, max_width: f32) -> Option<PixelBuffer> {
    let size = size.clamp(8.0, 400.0);
    let name = chat.name.trim();
    let (mut name_buf, nw, nh) =
        shape_text(texts, name, size * 0.8, Weight::BOLD, Family::SansSerif, Some(max_width));
    let (mut text_buf, tw, th) = shape_text(
        texts,
        &chat.text,
        size,
        Weight::NORMAL,
        Family::SansSerif,
        Some(max_width - size * 1.4),
    );
    if nw <= 0.0 && tw <= 0.0 {
        return None;
    }
    let pad = (size * 0.6).round();
    let header = nh.ceil();
    let pw = (max_width.min(nw.max(tw + size * 1.2) + pad * 2.0)).ceil().max(1.0) as u32;
    let ph = (header + th.ceil() + pad * 2.0 + size * 0.2).ceil().max(1.0) as u32;
    let mut pixmap = Pixmap::new(pw, ph)?;
    let bg = chat.background.unwrap_or(0x101116);
    let alpha = if chat.background.is_some() { 1.0 } else { 0.92 };
    fill_card(&mut pixmap, bg, alpha, size * 0.55);
    let color = chat.color;
    draw_text(texts, &mut pixmap, &mut name_buf, (pad, pad), color, 1.0);
    draw_text(
        texts,
        &mut pixmap,
        &mut text_buf,
        (pad, pad + header + size * 0.15),
        if chat.background.is_some() { color } else { 0xFFFFFF },
        1.0,
    );
    Some(pixmap_to_premultiplied_bgra(&pixmap)?)
}

fn render_feed(
    texts: &mut TextSystem,
    style: &ChatFeed,
    messages: &[crate::config::ChatMessage],
    live: bool,
    size: (f32, f32),
) -> Option<PixelBuffer> {
    let (w, h) = (size.0.max(16.0) as u32, size.1.max(16.0) as u32);
    let mut pixmap = Pixmap::new(w, h)?;
    if style.background == ChatBackground::Panel {
        fill_card(&mut pixmap, style.bg_rgb, style.bg_opacity, style.bg_radius);
    }
    let mut listed: Vec<&crate::config::ChatMessage> =
        messages.iter().filter(|m| style.platforms.includes(m.platform)).collect();
    if !live && listed.is_empty() {
        return Some(pixmap_to_premultiplied_bgra(&pixmap)?);
    }
    let take = 12;
    if listed.len() > take {
        listed = listed.split_off(listed.len() - take);
    }
    let pad = (style.size * 0.6).round().max(0.0);
    let max_width = (w as f32 - pad * 2.0).max(20.0);
    let mut y = pad;
    let gap = style.gap.max(0.0);
    for message in listed {
        let text = if message.content.name.is_empty() {
            message.content.text.clone()
        } else {
            format!("{}: {}", message.content.name, message.content.text)
        };
        let (mut buffer, tw, th) = shape_text(
            texts,
            &text,
            style.size,
            Weight::NORMAL,
            font_family(style.font),
            Some(max_width),
        );
        let name_color = style.name_rgb.unwrap_or(message.content.color);
        let bg = matches!(style.background, ChatBackground::Bubbles).then_some((style.bg_rgb, style.bg_opacity, style.bg_radius));
        let pad_y = if bg.is_some() { style.size * 0.3 } else { 0.0 };
        if y + th + pad_y * 2.0 > h as f32 {
            break;
        }
        if let Some((rgb, alpha, radius)) = bg {
            let bh = (th + pad_y * 2.0).ceil() as u32;
            let mut bubble = Pixmap::new(w, bh)?;
            fill_card(&mut bubble, rgb, alpha, radius);
            draw_text(texts, &mut bubble, &mut buffer, (pad, pad_y), style.rgb, 1.0);
            pixmap.draw_pixmap(
                0,
                y as i32,
                bubble.as_ref(),
                &PixmapPaint { opacity: 1.0, quality: FilterQuality::Bilinear, ..Default::default() },
                Transform::identity(),
                None,
            );
            y += bh as f32 + gap;
        } else {
            draw_text(texts, &mut pixmap, &mut buffer, (pad, y), style.rgb, 1.0);
            let _ = (tw, name_color);
            y += th + gap;
        }
    }
    Some(pixmap_to_premultiplied_bgra(&pixmap)?)
}

fn detail_hash(countdown: &Countdown, now_ms: u64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    countdown.remaining_secs(now_ms).hash(&mut hasher);
    countdown.is_finished(now_ms).hash(&mut hasher);
    hasher.finish()
}

fn load_image(path: &str) -> Option<PixelBuffer> {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return None;
    }
    let image = image::open(path).ok()?.to_rgba8();
    let (w, h) = image.dimensions();
    let mut pixmap = Pixmap::new(w, h)?;
    for (x, y, px) in image.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        if let Some(slot) = pixmap.pixels_mut().get_mut((y * w + x) as usize) {
            let a = a as u32;
            *slot = PremultipliedColorU8::from_rgba(
                (r as u32 * a / 255) as u8,
                (g as u32 * a / 255) as u8,
                (b as u32 * a / 255) as u8,
                a as u8,
            )?;
        }
    }
    pixmap_to_premultiplied_bgra(&pixmap)
}

/// Tamaño en píxeles de una imagen en disco.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    image::image_dimensions(path).ok().map(|(w, h)| (w as f32, h as f32))
}

/// Tamaño de la caja de una cuenta atrás: el de su texto más ancho.
pub fn countdown_size(countdown: &Countdown) -> Option<(f32, f32)> {
    thread_local! {
        static MEASURE: RefCell<TextSystem> = RefCell::new(TextSystem::new());
    }
    MEASURE.with(|texts| {
        let mut texts = texts.borrow_mut();
        let style = &countdown.style;
        let mut size = (0.0f32, 0.0f32);
        for text in countdown.layout_texts() {
            let (_, w, h) = shape_text(
                &mut texts,
                &text,
                style.size,
                font_weight(style.weight),
                font_family(style.font),
                None,
            );
            let pad = if style.background { style.bg_padding.max(0.0) } else { 0.0 };
            size = (size.0.max(w.ceil() + pad * 2.0), size.1.max(h.ceil() + pad * 2.0));
        }
        (size.0 > 0.0).then_some(size)
    })
}

// ---------- Dibujo de capas ----------

fn draw_layer(canvas: &mut Pixmap, layer: &Layer) {
    let (cw, ch) = (canvas.width() as f32, canvas.height() as f32);
    if layer.x >= cw || layer.y >= ch || layer.x + layer.w <= 0.0 || layer.y + layer.h <= 0.0 {
        return;
    }
    if let Some((blur, alpha)) = layer.fx.shadow {
        let shape = layer.fx.shape;
        let (sw, sh, radius) = shape.map_or((layer.w, layer.h, 0.0), |s| (s.w, s.h, s.radius));
        let (sx, sy) = (
            layer.x + (layer.w - sw) / 2.0,
            layer.y + (layer.h - sh) / 2.0 + blur * 0.45,
        );
        for i in 0..4 {
            let grow = blur * (i as f32 + 1.0) / 4.0;
            let Some(path) = rounded_path(sx - grow, sy - grow, sw + grow * 2.0, sh + grow * 2.0, radius) else {
                continue;
            };
            let mut paint = Paint::default();
            paint.set_color_rgba8(0, 0, 0, (alpha * 0.22 * 255.0).round() as u8);
            canvas.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
    let opacity = layer.opacity.clamp(0.0, 1.0);
    match &layer.content {
        LayerContent::Color(rgb) => {
            let (x, y, w, h) = layer_rect(layer);
            let radius = layer.fx.shape.map_or(0.0, |s| s.radius);
            let Some(path) = rounded_path(x, y, w, h, radius) else { return };
            let mut paint = Paint::default();
            paint.set_color_rgba8(
                ((rgb >> 16) & 255) as u8,
                ((rgb >> 8) & 255) as u8,
                (rgb & 255) as u8,
                (opacity * 255.0).round() as u8,
            );
            canvas.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
        LayerContent::Frame(frame) => {
            let Some(source) = buffer_to_pixmap(frame.buffer()) else { return };
            let (x, y, w, h) = layer_rect(layer);
            let dw = w.round().max(1.0) as u32;
            let dh = h.round().max(1.0) as u32;
            let (sw, sh) = (source.width() as f32, source.height() as f32);
            let [u0, v0, u1, v1] = layer.region;
            let (rx0, ry0, rx1, ry1) = (u0 * sw, v0 * sh, u1 * sw, v1 * sh);
            let (rw, rh) = ((rx1 - rx0).max(1.0), (ry1 - ry0).max(1.0));
            let transform = Transform::from_scale(dw as f32 / rw, dh as f32 / rh)
                .post_translate(-rx0 * dw as f32 / rw, -ry0 * dh as f32 / rh);
            let mut temp = match Pixmap::new(dw, dh) {
                Some(pixmap) => pixmap,
                None => return,
            };
            temp.draw_pixmap(
                0,
                0,
                source.as_ref(),
                &PixmapPaint { opacity, quality: FilterQuality::Bilinear, ..Default::default() },
                transform,
                None,
            );
            if let Some(person) = &layer.fx.person {
                apply_person_mask(&mut temp, person, &layer.region);
            }
            if let Some(shape) = layer.fx.shape {
                let radius = shape.radius.min(dw.min(dh) as f32 / 2.0);
                if let Some(path) = rounded_path(0.0, 0.0, dw as f32, dh as f32, radius) {
                    let mut masked = temp;
                    let Some(mut clip) = SkiaMask::new(dw, dh) else { return };
                    clip.fill_path(&path, FillRule::Winding, true, Transform::identity());
                    masked.as_mut().apply_mask(&clip);
                    canvas.draw_pixmap(
                        x.round() as i32,
                        y.round() as i32,
                        masked.as_ref(),
                        &PixmapPaint { opacity: 1.0, quality: FilterQuality::Bilinear, ..Default::default() },
                        Transform::identity(),
                        None,
                    );
                    if shape.border > 0.0 {
                        let mut paint = Paint::default();
                        paint.set_color_rgba8(
                            ((shape.border_rgb >> 16) & 255) as u8,
                            ((shape.border_rgb >> 8) & 255) as u8,
                            (shape.border_rgb & 255) as u8,
                            255,
                        );
                        let mut stroke = Stroke::default();
                        stroke.width = shape.border;
                        let border_path = rounded_path(
                            x,
                            y,
                            w,
                            h,
                            shape.radius.min(w.min(h) / 2.0),
                        );
                        if let Some(path) = border_path {
                            canvas.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                        }
                    }
                    return;
                }
            }
            canvas.draw_pixmap(
                x.round() as i32,
                y.round() as i32,
                temp.as_ref(),
                &PixmapPaint { opacity: 1.0, quality: FilterQuality::Bilinear, ..Default::default() },
                Transform::identity(),
                None,
            );
        }
    }
}

fn layer_rect(layer: &Layer) -> (f32, f32, f32, f32) {
    if let Some(shape) = layer.fx.shape {
        let x = layer.x + (layer.w - shape.w) / 2.0;
        let y = layer.y + (layer.h - shape.h) / 2.0;
        (x, y, shape.w, shape.h)
    } else {
        (layer.x, layer.y, layer.w, layer.h)
    }
}

fn apply_person_mask(temp: &mut Pixmap, person: &PixelBuffer, region: &[f32; 4]) {
    let Some(lock) = person.lock_read() else { return };
    let Some(plane) = lock.plane(0) else { return };
    let (sw, sh) = (plane.width, plane.height);
    let [u0, v0, u1, v1] = *region;
    let (rx0, ry0) = (u0 * sw as f32, v0 * sh as f32);
    let (rw, rh) = (((u1 - u0) * sw as f32).max(1.0), ((v1 - v0) * sh as f32).max(1.0));
    let (dw, dh) = (temp.width(), temp.height());
    for y in 0..dh {
        let sy = (ry0 + y as f32 / dh as f32 * rh) as usize;
        for x in 0..dw {
            let sx = (rx0 + x as f32 / dw as f32 * rw) as usize;
            let coverage = plane.data.get(sy.min(sh - 1) * plane.stride + sx.min(sw - 1)).copied().unwrap_or(255);
            if coverage == 255 {
                continue;
            }
            if let Some(slot) = temp.pixels_mut().get_mut((y * dw + x) as usize) {
                let color = slot.demultiply();
                let a = color.alpha() as u32 * coverage as u32 / 255;
                *slot = PremultipliedColorU8::from_rgba(
                    (color.red() as u32 * coverage as u32 / 255) as u8,
                    (color.green() as u32 * coverage as u32 / 255) as u8,
                    (color.blue() as u32 * coverage as u32 / 255) as u8,
                    a as u8,
                )
                .unwrap_or(*slot);
            }
        }
    }
}

fn buffer_to_pixmap(buffer: &PixelBuffer) -> Option<Pixmap> {
    let lock = buffer.lock_read()?;
    let (w, h) = (buffer.width(), buffer.height());
    if w == 0 || h == 0 {
        return None;
    }
    let mut pixmap = Pixmap::new(w as u32, h as u32)?;
    if buffer.is_planar() {
        let y = lock.plane(0)?;
        let uv = lock.plane(1)?;
        for row in 0..h {
            for col in 0..w {
                let luma = y.row(row, w)[col] as f32;
                let cx = (col / 2).min(uv.width - 1);
                let cy = (row / 2).min(uv.height - 1);
                let uv_row = uv.row(cy, uv.width * 2);
                let u = uv_row[cx * 2] as f32 - 128.0;
                let v = uv_row[cx * 2 + 1] as f32 - 128.0;
                let c = (luma - 16.0) * 255.0 / 219.0;
                let r = (c + 1.5748 * v).clamp(0.0, 255.0) as u8;
                let g = (c - 0.1873 * u - 0.4681 * v).clamp(0.0, 255.0) as u8;
                let b = (c + 1.8556 * u).clamp(0.0, 255.0) as u8;
                if let Some(slot) = pixmap.pixels_mut().get_mut((row * w + col) as usize) {
                    *slot = PremultipliedColorU8::from_rgba(r, g, b, 255)?;
                }
            }
        }
        return Some(pixmap);
    }
    let plane = lock.plane(0)?;
    for row in 0..h {
        let line = plane.row(row, w * 4);
        for col in 0..w {
            let px = &line[col * 4..col * 4 + 4];
            let a = px[3];
            if let Some(slot) = pixmap.pixels_mut().get_mut((row * w + col) as usize) {
                *slot = PremultipliedColorU8::from_rgba(px[2], px[1], px[0], a)?;
            }
        }
    }
    Some(pixmap)
}

fn pixmap_to_premultiplied_bgra(pixmap: &Pixmap) -> Option<PixelBuffer> {
    let (w, h) = (pixmap.width() as usize, pixmap.height() as usize);
    let mut data = vec![0u8; w * h * 4];
    for (i, px) in pixmap.pixels().iter().enumerate() {
        let color = *px;
        data[i * 4] = color.blue();
        data[i * 4 + 1] = color.green();
        data[i * 4 + 2] = color.red();
        data[i * 4 + 3] = color.alpha();
    }
    PixelBuffer::from_bgra(w, h, data, false)
}

fn pixmap_to_bgra(pixmap: &Pixmap) -> Option<PixelBuffer> {
    pixmap_to_premultiplied_bgra(pixmap)
}

fn scale_pixmap(source: &Pixmap, w: u32, h: u32) -> Pixmap {
    let mut out = Pixmap::new(w.max(1), h.max(1)).expect("pixmap escalado");
    let sx = w as f32 / source.width() as f32;
    let sy = h as f32 / source.height() as f32;
    out.draw_pixmap(
        0,
        0,
        source.as_ref(),
        &PixmapPaint { opacity: 1.0, quality: FilterQuality::Bilinear, ..Default::default() },
        Transform::from_scale(sx, sy),
        None,
    );
    out
}

fn pixmap_to_nv12(pixmap: &Pixmap) -> Option<PixelBuffer> {
    let w = (pixmap.width() & !1) as usize;
    let h = (pixmap.height() & !1) as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let mut y_plane = vec![16u8; w * h];
    let mut uv_plane = vec![128u8; w * h / 2];
    let pixels = pixmap.pixels();
    let width = pixmap.width() as usize;
    let rgb = |x: usize, y: usize| {
        let px = pixels[y * width + x].demultiply();
        (px.red() as f32, px.green() as f32, px.blue() as f32)
    };
    for y in 0..h {
        for x in 0..w {
            let (r, g, b) = rgb(x, y);
            let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            y_plane[y * w + x] = (16.0 + luma * 219.0 / 255.0).clamp(16.0, 235.0) as u8;
        }
    }
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let mut u = 0.0f32;
            let mut v = 0.0f32;
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (r, g, b) = rgb((x + dx).min(w - 1), (y + dy).min(h - 1));
                let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                u += (b - luma) / 1.8556;
                v += (r - luma) / 1.5748;
            }
            let u = (128.0 + (u / 4.0) * 224.0 / 255.0).clamp(16.0, 240.0) as u8;
            let v = (128.0 + (v / 4.0) * 224.0 / 255.0).clamp(16.0, 240.0) as u8;
            let index = (y / 2) * w + (x / 2) * 2;
            uv_plane[index] = u;
            uv_plane[index + 1] = v;
        }
    }
    PixelBuffer::from_nv12(w, h, y_plane, uv_plane, true, false)
}

// Mantiene el tipo de la API de macOS para que las pruebas del motor compilen.
#[allow(dead_code)]
type Device = ();

#[allow(dead_code)]
fn _pool(_w: u32, _h: u32) -> Option<BufferPool> {
    BufferPool::new(16, 16, platform::cv::kCVPixelFormatType_32BGRA, ColorMatrix::Bt709)
}

#[allow(dead_code)]
fn _canvas(_: Canvas, _: Crop, _: Mask, _: TwitchAlertStyle) {}
