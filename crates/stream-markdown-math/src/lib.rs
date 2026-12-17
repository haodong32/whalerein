//! Cross-platform offline LaTeX math typesetter powered by MiTeX + Typst.
//!
//! Converts LaTeX math expressions to Typst markup via `mitex`, compiles them
//! with an embedded in-memory `typst::World` backed by `typst-assets` fonts,
//! and rasterizes to premultiplied RGBA8888 via `typst-render`. Results are
//! cached in a bounded LRU so repeated streaming and scroll frames are O(1).

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::layout::{Frame, FrameItem};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::{LazyHash, Scalar};
use typst::{Library, LibraryExt, World};
use typst_layout::PagedDocument;
use xxhash_rust::xxh3::xxh3_64;

/// A rasterized LaTeX formula ready for direct upload to iOS `CGImage` or
/// Android `Bitmap` (`ARGB_8888` premultiplied RGBA).
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedMath {
    pub width_px: u32,
    pub height_px: u32,
    /// Distance from the bottom edge of the image to the typographic baseline,
    /// in logical points (i.e. already divided by `scale`).
    pub descent_pt: f32,
    /// Fraction of the image height where the baseline sits from the top
    /// (`0.0` = top edge, `1.0` = bottom edge).
    pub baseline_fraction: f32,
    /// Premultiplied RGBA8888 pixels (`width_px * height_px * 4` bytes).
    pub rgba: Vec<u8>,
}

/// Request parameters for [`render_math`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MathRenderOptions {
    /// Logical font size in points/sp (clamped to `6.0..=96.0`).
    pub font_size_pt: f32,
    /// Display density scale factor (`1.0..=4.0`, e.g. `3.0` on 3x screens).
    pub scale: f32,
    /// Foreground color packed as `0xRRGGBBAA`.
    pub color_rgba: u32,
    /// `true` for block/display math (`$$...$$`), `false` for inline (`$...$`).
    pub display_mode: bool,
}

impl Default for MathRenderOptions {
    fn default() -> Self {
        Self {
            font_size_pt: 17.0,
            scale: 2.0,
            color_rgba: 0x111827FF,
            display_mode: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    latex_hash: u64,
    latex_len: usize,
    font_size_bits: u32,
    scale_bits: u32,
    color_rgba: u32,
    display_mode: bool,
}

struct MathCache {
    capacity: usize,
    entries: HashMap<CacheKey, Option<RenderedMath>>,
    order: VecDeque<CacheKey>,
}

impl MathCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::with_capacity(capacity.max(1)),
            order: VecDeque::with_capacity(capacity.max(1)),
        }
    }

    fn get(&mut self, key: CacheKey) -> Option<Option<RenderedMath>> {
        let value = self.entries.get(&key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| *k == key) {
            self.order.remove(pos);
            self.order.push_back(key);
        }
        Some(value)
    }

    fn insert(&mut self, key: CacheKey, value: Option<RenderedMath>) {
        if self.entries.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| *k == key) {
                self.order.remove(pos);
            }
        } else if self.entries.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
        self.entries.insert(key, value);
        self.order.push_back(key);
    }
}

struct FontStore {
    book: LazyHash<FontBook>,
    fonts: Vec<Font>,
}

static LIBRARY: OnceLock<LazyHash<Library>> = OnceLock::new();
static FONTS: OnceLock<FontStore> = OnceLock::new();
static CACHE: OnceLock<Mutex<MathCache>> = OnceLock::new();
const DEFAULT_CACHE_CAPACITY: usize = 256;
const MAX_LATEX_BYTES: usize = 4_096;

fn library() -> &'static LazyHash<Library> {
    LIBRARY.get_or_init(|| LazyHash::new(Library::default()))
}

fn fonts() -> &'static FontStore {
    FONTS.get_or_init(|| {
        let mut book = FontBook::new();
        let mut loaded = Vec::new();
        for data in typst_assets::fonts() {
            let buffer = Bytes::new(data);
            for font in Font::iter(buffer) {
                book.push(font.info().clone());
                loaded.push(font);
            }
        }
        FontStore {
            book: LazyHash::new(book),
            fonts: loaded,
        }
    })
}

fn cache() -> &'static Mutex<MathCache> {
    CACHE.get_or_init(|| Mutex::new(MathCache::new(DEFAULT_CACHE_CAPACITY)))
}

/// Pre-initializes the Typst standard library and embedded math fonts so the
/// first rendered formula does not pay cold setup latency.
pub fn warm_up() {
    let _ = library();
    let _ = fonts();
}

/// Typesets and rasterizes a LaTeX math expression into premultiplied RGBA8888.
///
/// Returns `None` on empty, oversized, or invalid LaTeX so callers cleanly
/// degrade to monospace source text without crashing.
pub fn render_math(latex: &str, options: MathRenderOptions) -> Option<RenderedMath> {
    let trimmed = latex.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LATEX_BYTES {
        return None;
    }
    let font_size_pt = options.font_size_pt.clamp(6.0, 96.0);
    let scale = options.scale.clamp(1.0, 4.0);
    let key = CacheKey {
        latex_hash: xxh3_64(trimmed.as_bytes()),
        latex_len: trimmed.len(),
        font_size_bits: font_size_pt.to_bits(),
        scale_bits: scale.to_bits(),
        color_rgba: options.color_rgba,
        display_mode: options.display_mode,
    };

    if let Ok(mut guard) = cache().lock() {
        if let Some(hit) = guard.get(key) {
            return hit;
        }
    }

    let rendered = render_uncached(
        trimmed,
        font_size_pt,
        scale,
        options.color_rgba,
        options.display_mode,
    );

    if let Ok(mut guard) = cache().lock() {
        guard.insert(key, rendered.clone());
    }
    rendered
}

/// Minimal Typst preamble providing helpers that `mitex::convert_math` emits
/// for LaTeX constructs not directly in Typst's built-in math namespace.
const MITEX_PREAMBLE: &str = r#"
#let mitexsqrt(base, ..args) = {
  if args.pos().len() == 0 { math.sqrt(base) } else { math.root(base, args.pos().at(0)) }
}
#let mitexdisplay(body) = math.display(body)
#let mitexinline(body) = math.inline(body)
#let mitexscript(body) = math.script(body)
#let mitexsscript(body) = math.sscript(body)
"#;

fn render_uncached(
    latex: &str,
    font_size_pt: f32,
    scale: f32,
    color_rgba: u32,
    display_mode: bool,
) -> Option<RenderedMath> {
    let typst_math = mitex::convert_math(latex, None).ok()?;
    let typst_math = typst_math.trim();
    if typst_math.is_empty() {
        return None;
    }

    let r = (color_rgba >> 24) & 0xFF;
    let g = (color_rgba >> 16) & 0xFF;
    let b = (color_rgba >> 8) & 0xFF;
    let a = color_rgba & 0xFF;
    let margin_spec = if display_mode {
        "2pt"
    } else {
        "(x: 0.5pt, y: 0pt)"
    };

    let body = if display_mode {
        format!("$ {typst_math} $")
    } else {
        // Wrapping inline math in `#box(...)` ensures Typst preserves a
        // `FrameItem::Group` carrying the equation's exact OpenType MATH baseline
        // even for fractions/radicals that have no baseline-level text glyph.
        format!("#box(${typst_math}$)")
    };

    let source_text = format!(
        "{MITEX_PREAMBLE}\n#set page(width: auto, height: auto, margin: {margin_spec}, fill: none)\n#set text(size: {font_size_pt}pt, top-edge: \"bounds\", bottom-edge: \"bounds\", fill: rgb({r}, {g}, {b}, {a}))\n{body}\n"
    );

    let world = MathWorld::new(source_text);
    let warned = typst::compile::<PagedDocument>(&world);
    let document = warned.output.ok()?;
    let page = document.pages().first()?;

    let render_opts = typst_render::RenderOptions {
        pixel_per_pt: Scalar::new(f64::from(scale)),
        ..Default::default()
    };
    let pixmap = typst_render::render(page, &render_opts);
    let width_px = pixmap.width();
    let height_px = pixmap.height();
    if width_px == 0 || height_px == 0 {
        return None;
    }

    let height_pt = page.frame.height().to_pt() as f32;
    let baseline_pt = extract_baseline_pt(&page.frame);
    let (descent_pt, baseline_fraction) = match baseline_pt {
        Some(bp) if height_pt > 0.0 && bp > 0.0 && bp <= height_pt => {
            let descent = (height_pt - bp).max(0.0);
            let frac = (bp / height_pt).clamp(0.05, 1.0);
            (descent, frac)
        }
        _ => {
            let descent = height_pt * 0.22;
            (descent, 0.78)
        }
    };

    Some(RenderedMath {
        width_px,
        height_px,
        descent_pt,
        baseline_fraction,
        rgba: pixmap.take(),
    })
}

/// Extracts the true typographic baseline (in points from the top of the page)
/// from Typst's laid-out frame tree.
///
/// The outer `Page` frame itself has no inline baseline (its `baseline()`
/// defaults to `height()`), whereas the inner math line `FrameItem::Group`
/// carries the exact baseline computed by Typst's OpenType MATH layout engine.
fn extract_baseline_pt(frame: &Frame) -> Option<f32> {
    fn walk_groups(frame: &Frame, offset_y: f64) -> Option<f32> {
        for (pos, item) in frame.items() {
            let item_y = offset_y + pos.y.to_pt();
            if let FrameItem::Group(group) = item {
                if group.frame.has_baseline() {
                    return Some((item_y + group.frame.baseline().to_pt()) as f32);
                }
                if let Some(found) = walk_groups(&group.frame, item_y) {
                    return Some(found);
                }
            }
        }
        None
    }

    fn walk_text(frame: &Frame, offset_y: f64) -> Option<f32> {
        for (pos, item) in frame.items() {
            let item_y = offset_y + pos.y.to_pt();
            match item {
                FrameItem::Text(_) => return Some(item_y as f32),
                FrameItem::Group(group) => {
                    if let Some(found) = walk_text(&group.frame, item_y) {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }
        None
    }

    walk_groups(frame, 0.0).or_else(|| walk_text(frame, 0.0))
}

struct MathWorld {
    main_id: FileId,
    source: Source,
}

impl MathWorld {
    fn new(text: String) -> Self {
        let vpath = VirtualPath::new("math.typ").expect("valid virtual path");
        let main_id = FileId::new(RootedPath::new(VirtualRoot::Project, vpath));
        let source = Source::new(main_id, text);
        Self { main_id, source }
    }
}

impl World for MathWorld {
    fn library(&self) -> &LazyHash<Library> {
        library()
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &fonts().book
    }

    fn main(&self) -> FileId {
        self.main_id
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main_id {
            Ok(self.source.clone())
        } else {
            Err(FileError::NotFound(id.vpath().get_without_slash().into()))
        }
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        Err(FileError::NotFound(id.vpath().get_without_slash().into()))
    }

    fn font(&self, index: usize) -> Option<Font> {
        fonts().fonts.get(index).cloned()
    }

    fn today(&self, _offset: Option<Duration>) -> Option<Datetime> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_inline_and_display_formulas() {
        warm_up();
        let samples = [
            ("E = mc^2", false),
            (r"\alpha + \beta", false),
            (r"a^2+b^2=c^2", false),
            (r"\lim_{n \to \infty} \frac{1}{n} = 0", false),
            (r"\int_0^1 x^2 \, dx = \frac{1}{3}", true),
            (r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}", true),
            (r"\sqrt{x^2 + y^2}", true),
        ];
        for (latex, display_mode) in samples {
            let rendered = render_math(
                latex,
                MathRenderOptions {
                    font_size_pt: 18.0,
                    scale: 2.0,
                    color_rgba: 0x111827FF,
                    display_mode,
                },
            )
            .unwrap_or_else(|| panic!("expected formula to render: {latex}"));
            assert!(rendered.width_px > 0, "{latex} width");
            assert!(rendered.height_px > 0, "{latex} height");
            assert_eq!(
                rendered.rgba.len(),
                (rendered.width_px * rendered.height_px * 4) as usize,
                "{latex} rgba buffer size"
            );
            assert!(
                rendered.rgba.chunks_exact(4).any(|px| px[3] > 0),
                "{latex} non-transparent pixels"
            );
        }
    }

    #[test]
    fn empty_and_invalid_latex_degrade_to_none() {
        assert!(render_math("", MathRenderOptions::default()).is_none());
        assert!(render_math("   ", MathRenderOptions::default()).is_none());
        assert!(render_math(
            &"x".repeat(MAX_LATEX_BYTES + 1),
            MathRenderOptions::default()
        )
        .is_none());
        assert!(render_math(r"\frac{", MathRenderOptions::default()).is_none());
    }

    #[test]
    fn repeated_calls_hit_cache() {
        let opts = MathRenderOptions::default();
        let first = render_math("x^2 + 1", opts).expect("renders");
        let second = render_math("x^2 + 1", opts).expect("cached");
        assert_eq!(first, second);
    }

    #[test]
    fn inline_baseline_reflects_descenders() {
        let opts = MathRenderOptions {
            font_size_pt: 16.0,
            scale: 3.0,
            color_rgba: 0x111827FF,
            display_mode: false,
        };
        let no_descender = render_math("a^2 + b^2 = c^2", opts).expect("renders");
        let with_beta = render_math(r"\alpha + \beta", opts).expect("renders");
        let fraction = render_math(r"\frac{1}{n}", opts).expect("renders");

        // Formulas without descenders have their baseline close to the bottom;
        // formulas with descenders (\beta) or denominators (\frac{1}{n}) sit higher.
        assert!(
            no_descender.baseline_fraction > with_beta.baseline_fraction,
            "expected no_descender ({}) > with_beta ({})",
            no_descender.baseline_fraction,
            with_beta.baseline_fraction,
        );
        assert!(
            with_beta.baseline_fraction > fraction.baseline_fraction,
            "expected with_beta ({}) > fraction ({})",
            with_beta.baseline_fraction,
            fraction.baseline_fraction,
        );
        assert!(
            fraction.baseline_fraction > 0.4 && fraction.baseline_fraction < 0.78,
            "unexpected fraction baseline_fraction: {}",
            fraction.baseline_fraction,
        );
    }

    #[test]
    fn lru_cache_evicts_least_recently_used_and_updates_existing() {
        let key = |hash: u64| CacheKey {
            latex_hash: hash,
            latex_len: 1,
            font_size_bits: 16.0_f32.to_bits(),
            scale_bits: 2.0_f32.to_bits(),
            color_rgba: 0x111827FF,
            display_mode: false,
        };
        let mut cache = MathCache::new(2);
        cache.insert(key(1), None);
        cache.insert(key(2), None);
        // Update existing key(1) and touch it so key(2) becomes LRU.
        cache.insert(key(1), None);
        assert!(cache.get(key(1)).is_some());
        // Inserting key(3) should evict key(2), keeping key(1) and key(3).
        cache.insert(key(3), None);
        assert!(cache.get(key(2)).is_none());
        assert!(cache.get(key(1)).is_some());
        assert!(cache.get(key(3)).is_some());
    }

    #[test]
    fn math_world_denies_external_files_and_dates() {
        let world = MathWorld::new("$x$".to_owned());
        let other_vpath = VirtualPath::new("other.typ").expect("valid virtual path");
        let other_id = FileId::new(RootedPath::new(VirtualRoot::Project, other_vpath));
        assert!(world.source(other_id).is_err());
        assert!(world.file(world.main()).is_err());
        assert!(world.today(None).is_none());
        assert!(extract_baseline_pt(&Frame::soft(typst::layout::Size::zero())).is_none());
    }
}
