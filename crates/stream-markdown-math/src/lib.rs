//! Cross-platform offline LaTeX math typesetter powered by RaTeX.
//!
//! `ratex-parser` parses the LaTeX math source, `ratex-layout` lays it out into
//! a display list with KaTeX's font metrics, and `ratex-render` rasterizes it to
//! premultiplied RGBA8888 with the bundled KaTeX fonts. Results are cached in a
//! bounded LRU so repeated streaming and scroll frames avoid re-rasterizing.
//!
//! The public contract is stable across engine upgrades: [`render_math`]
//! returns premultiplied RGBA8888 plus the formula baseline, and every failure
//! — including a panic raised inside the third-party RaTeX pipeline — degrades
//! to `None` so callers can fall back to monospaced LaTeX source.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use ratex_layout::{layout, to_display_list, LayoutOptions};
use ratex_render::{render_to_png, RenderOptions};
use ratex_types::{Color as MathColor, MathStyle};
use xxhash_rust::xxh3::xxh3_64;

/// A rasterized LaTeX formula ready for direct upload to iOS `CGImage` or
/// Android `Bitmap` (`ARGB_8888` premultiplied RGBA).
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedMath {
    pub width_px: u32,
    pub height_px: u32,
    /// Typographic descent from the baseline to the bottom of the ink, in
    /// logical points (already divided by `scale`). The image's bottom padding
    /// is not included; use [`Self::baseline_fraction`] to place the baseline.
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
    bytes: usize,
    entries: HashMap<CacheKey, Option<RenderedMath>>,
    order: VecDeque<CacheKey>,
}

impl MathCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            bytes: 0,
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
            self.remove_entry(key);
        }
        let incoming = entry_bytes(&value);
        while self.entries.len() >= self.capacity
            || (self.bytes > 0 && self.bytes + incoming > MAX_CACHE_BYTES)
        {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            self.remove_entry(evicted);
            if self.entries.is_empty() {
                break;
            }
        }
        self.entries.insert(key, value);
        self.bytes += incoming;
        self.order.push_back(key);
    }

    fn remove_entry(&mut self, key: CacheKey) {
        if let Some(removed) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(entry_bytes(&removed));
        }
    }
}

fn entry_bytes(value: &Option<RenderedMath>) -> usize {
    value.as_ref().map_or(0, |rendered| rendered.rgba.len())
}

static CACHE: OnceLock<Mutex<MathCache>> = OnceLock::new();
const DEFAULT_CACHE_CAPACITY: usize = 256;
/// Byte budget for cached rasters; large formulas are evicted before this grows.
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_LATEX_BYTES: usize = 4_096;
/// Cap on rasterized pixels per formula. `ratex-render` allows up to 16.7 M
/// pixels (66 MB of RGBA), which one chat message could turn into an OOM or a
/// multi-hundred-millisecond main-thread stall, so cap well below that.
const MAX_RENDER_PIXELS: u64 = 4_000_000;

/// Hard cap on either raster dimension. Mobile image APIs and GPU compositors
/// are unreliable past this size even when the pixel count fits the budget.
const MAX_RENDER_DIMENSION_PX: u64 = 8_192;

/// System CJK fonts probed when the host did not set `RATEX_UNICODE_FONT`.
///
/// RaTeX discovers CJK/emoji fallback faces for glyphs missing from KaTeX's
/// fonts; its built-in probe paths only cover desktop operating systems, so
/// Android needs one of these to render `\text{中文}` inside formulas. Entries
/// may carry RaTeX's `path#family` selector: a bare collection path resolves to
/// face 0, which is the Japanese face of Android's Noto CJK collection.
const CJK_FONT_CANDIDATES: &[&str] = &[
    "/system/fonts/NotoSansCJK-Regular.ttc#Noto Sans CJK SC",
    "/system/fonts/NotoSansCJK-VF.otf.ttc#Noto Sans CJK SC",
    "/system/fonts/NotoSansCJK-wght-400-900.otf.ttc#Noto Sans CJK SC",
    "/system/fonts/NotoSansSC-Regular.otf",
    "/system/fonts/NotoSansHans-Regular.otf",
    "/system/fonts/NotoSansSC-Regular.ttf",
    "/system/fonts/DroidSansFallback.ttf",
];

/// Candidate specs probed for the CJK fallback, in priority order.
fn unicode_font_candidates() -> &'static [&'static str] {
    CJK_FONT_CANDIDATES
}

fn cache() -> &'static Mutex<MathCache> {
    CACHE.get_or_init(|| Mutex::new(MathCache::new(DEFAULT_CACHE_CAPACITY)))
}

/// Pre-initializes the RaTeX pipeline so the first rendered formula does not
/// pay font parsing latency. Safe to call repeatedly and from any thread.
pub fn warm_up() {
    configure_unicode_font();
    let _ = render_math("x", MathRenderOptions::default());
    // `x` never misses a glyph, so also render CJK text to initialize the
    // unicode fallback instead of paying that cost on the first 中文 formula.
    let _ = render_math(r"\text{中}", MathRenderOptions::default());
}

/// Typesets and rasterizes a LaTeX math expression into premultiplied RGBA8888.
///
/// Returns `None` on empty, oversized, or invalid LaTeX so callers cleanly
/// degrade to monospace source text without crashing. A panic inside RaTeX is
/// caught at this boundary and also becomes `None`.
pub fn render_math(latex: &str, options: MathRenderOptions) -> Option<RenderedMath> {
    let trimmed = latex.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LATEX_BYTES {
        return None;
    }
    // `f32::clamp` passes NaN through, so reject non-finite inputs explicitly.
    if !options.font_size_pt.is_finite() || !options.scale.is_finite() || options.scale <= 0.0 {
        return None;
    }
    // Labels only exist for numbering/anchors in full documents; drop them so
    // copied LaTeX still renders, but reject anything that is not a plain id.
    let label_free = strip_benign_labels(trimmed)?;
    let latex = label_free.trim();
    if latex.is_empty() {
        return None;
    }
    let font_size_pt = options.font_size_pt.clamp(6.0, 96.0);
    let scale = options.scale.clamp(1.0, 4.0);
    let key = CacheKey {
        latex_hash: xxh3_64(latex.as_bytes()),
        latex_len: latex.len(),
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

    let rendered = degrade_on_panic(|| {
        render_uncached(
            latex,
            font_size_pt,
            scale,
            options.color_rgba,
            options.display_mode,
        )
    });

    if let Ok(mut guard) = cache().lock() {
        guard.insert(key, rendered.clone());
    }
    rendered
}

/// Run one RaTeX render, turning an unwind into the documented `None`
/// degradation path instead of letting a third-party panic cross the API.
fn degrade_on_panic(render: impl FnOnce() -> Option<RenderedMath>) -> Option<RenderedMath> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(render)).unwrap_or(None)
}

fn render_uncached(
    latex: &str,
    font_size_pt: f32,
    scale: f32,
    color_rgba: u32,
    display_mode: bool,
) -> Option<RenderedMath> {
    configure_unicode_font();

    let nodes = ratex_parser::parse(latex).ok()?;
    let layout_options = LayoutOptions {
        style: if display_mode {
            MathStyle::Display
        } else {
            MathStyle::Text
        },
        color: math_color(color_rgba),
        ..LayoutOptions::default()
    };
    let root = layout(&nodes, &layout_options);
    let display_list = to_display_list(&root);
    if display_list.width <= 0.0 || display_list.height + display_list.depth <= 0.0 {
        return None;
    }

    let (width_estimate, height_estimate) = estimated_size(&display_list, font_size_pt, scale);
    if width_estimate > MAX_RENDER_DIMENSION_PX
        || height_estimate > MAX_RENDER_DIMENSION_PX
        || width_estimate.saturating_mul(height_estimate) > MAX_RENDER_PIXELS
    {
        return None;
    }

    // Display formulas get breathing room so tall radicals are not clipped;
    // inline formulas keep a sub-pixel margin to stay on the text baseline.
    let padding_pt = if display_mode { 2.0 } else { 0.5 };
    let render_options = RenderOptions {
        font_size: font_size_pt,
        padding: padding_pt,
        background_color: MathColor::new(0.0, 0.0, 0.0, 0.0),
        font_dir: String::new(),
        device_pixel_ratio: scale,
    };
    let png = render_to_png(&display_list, &render_options).ok()?;
    let (width_px, height_px, mut rgba) = decode_rgba_png(&png)?;
    premultiply_rgba(&mut rgba);

    let (descent_pt, baseline_fraction) =
        baseline_metrics(&display_list, font_size_pt, scale, padding_pt, height_px);

    Some(RenderedMath {
        width_px,
        height_px,
        descent_pt,
        baseline_fraction,
        rgba,
    })
}

/// Converts a `0xRRGGBBAA` foreground color into RaTeX's float RGBA color.
fn math_color(color_rgba: u32) -> MathColor {
    let channel = |shift: u32| ((color_rgba >> shift) & 0xFF) as f32 / 255.0;
    MathColor::new(channel(24), channel(16), channel(8), channel(0))
}

/// Derives the typographic baseline from the display list extent in ems.
///
/// The raster is `ceil(total_height * font_size * scale + 2 * padding * scale)`
/// tall with the baseline `padding + height` below the top edge.
fn baseline_metrics(
    display_list: &ratex_types::DisplayList,
    font_size_pt: f32,
    scale: f32,
    padding_pt: f32,
    height_px: u32,
) -> (f32, f32) {
    let em_px = f64::from(font_size_pt) * f64::from(scale);
    let pad_px = f64::from(padding_pt) * f64::from(scale);
    let baseline_px = pad_px + display_list.height.max(0.0) * em_px;
    let fraction = if height_px == 0 {
        0.78
    } else {
        let fraction = baseline_px / f64::from(height_px);
        if fraction.is_finite() {
            fraction.clamp(0.0, 1.0) as f32
        } else {
            0.78
        }
    };
    let descent_pt = (display_list.depth.max(0.0) * f64::from(font_size_pt)) as f32;
    (descent_pt, fraction)
}

/// Upper bound for the raster size `ratex-render` will allocate for `list`.
fn estimated_size(
    display_list: &ratex_types::DisplayList,
    font_size_pt: f32,
    scale: f32,
) -> (u64, u64) {
    let em_px = f64::from(font_size_pt) * f64::from(scale);
    let pad_px = 2.0 * f64::from(scale);
    let width = (display_list.width.max(0.0) * em_px + 2.0 * pad_px).ceil();
    let height = ((display_list.height.max(0.0) + display_list.depth.max(0.0)) * em_px
        + 2.0 * pad_px)
        .ceil();
    let width = width.clamp(0.0, u64::MAX as f64) as u64;
    let height = height.clamp(0.0, u64::MAX as f64) as u64;
    (width, height)
}

/// Decodes `ratex-render`'s RGBA8 PNG into straight-alpha pixels.
///
/// `ratex-render` demultiplies alpha before encoding, so the decoded buffer is
/// straight RGBA and [`premultiply_rgba`] restores the FFI contract.
fn decode_rgba_png(source: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let decoder = png::Decoder::new(std::io::Cursor::new(source));
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    let (width, height) = (u64::from(info.width), u64::from(info.height));
    if width > MAX_RENDER_DIMENSION_PX
        || height > MAX_RENDER_DIMENSION_PX
        || width.saturating_mul(height) > MAX_RENDER_PIXELS
    {
        return None;
    }
    let mut buffer = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buffer).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buffer.truncate(info.buffer_size());
    Some((info.width, info.height, buffer))
}

/// Converts straight RGBA8888 into the premultiplied layout Android bitmaps and
/// iOS `CGImage` expect from this crate.
fn premultiply_rgba(pixels: &mut [u8]) {
    for pixel in pixels.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}

/// Points RaTeX's CJK fallback at a system font when the host has not chosen
/// one. Runs once per process.
///
/// RaTeX resolves the fallback on its first lookup and caches it, so a host
/// value only wins if it is set before the first render. This also mutates the
/// process environment, so it must not run concurrently with other environment
/// users; Android calls [`warm_up`] during startup for that reason.
fn configure_unicode_font() {
    static CONFIGURED: OnceLock<()> = OnceLock::new();
    CONFIGURED.get_or_init(|| {
        if std::env::var_os("RATEX_UNICODE_FONT").is_some() {
            return;
        }
        let Some(path) = unicode_font_candidates()
            .iter()
            .find(|spec| std::path::Path::new(candidate_path(spec)).is_file())
        else {
            return;
        };
        std::env::set_var("RATEX_UNICODE_FONT", path);
    });
}

/// Removes `\label{...}` arguments, returning `None` for a malformed label.
///
/// RaTeX has no cross-reference machinery, so a label would be an undefined
/// control sequence. Dropping it keeps copied LaTeX usable without letting the
/// argument smuggle arbitrary commands through.
fn strip_benign_labels(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            let ch = input[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let run_start = i;
        while i < bytes.len() && bytes[i] == b'\\' {
            i += 1;
        }
        let run_is_command = (i - run_start) % 2 == 1;
        let name_start = i;
        while run_is_command && i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if run_is_command && &input[name_start..i] == "label" {
            let (body, end) = command_argument(input, i)?;
            if !label_argument_is_safe(body) {
                return None;
            }
            // Keep any preceding `\\` line breaks; the last `\` belongs to `\label`.
            out.push_str(&input[run_start..name_start - 1]);
            i = end;
            continue;
        }
        out.push_str(&input[run_start..i]);
    }
    Some(out)
}

/// Returns the braces-delimited argument starting at `start` (just past the
/// command name) and the index after the closing brace.
fn command_argument(input: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = input.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    let body_start = i;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                // An escaped character (e.g. `\{`) is literal argument text.
                i += 2;
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&input[body_start..i], i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Accepts only plain label ids (letters, digits and a few separators).
fn label_argument_is_safe(label: &str) -> bool {
    let label = label.trim();
    !label.is_empty()
        && label.len() <= 128
        && label.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b':' | b'_' | b'.' | b'-' | b'+' | b'/' | b',')
        })
}

/// Splits RaTeX's `path#family` font spec into the filesystem path.
fn candidate_path(spec: &str) -> &str {
    spec.split('#').next().unwrap_or(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded_png(width: u32, height: u32, color: png::ColorType, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(rgba).expect("png data");
        }
        out
    }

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
    fn ratex_panics_degrade_to_none() {
        assert!(degrade_on_panic(|| panic!("ratex panic fixture")).is_none());
        assert!(degrade_on_panic(|| None).is_none());
        assert!(super::render_uncached("x", 6.0, 1.0, 0x000000FF, true,).is_some());
    }

    #[test]
    fn repeated_calls_hit_cache() {
        let opts = MathRenderOptions::default();
        let first = render_math("x^2 + 1", opts).expect("renders");
        let second = render_math("x^2 + 1", opts).expect("cached");
        assert_eq!(first, second);
        // Invalid formulas are cached as `None` too, so a broken formula does
        // not re-parse on every streaming frame.
        assert!(render_math(r"\frac{", opts).is_none());
        assert!(render_math(r"\frac{", opts).is_none());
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
            fraction.baseline_fraction > 0.4 && fraction.baseline_fraction < 0.9,
            "unexpected fraction baseline_fraction: {}",
            fraction.baseline_fraction,
        );
        assert!(fraction.descent_pt > 0.0);
        assert!(no_descender.descent_pt >= 0.0);
    }

    #[test]
    fn display_mode_has_wider_padding_than_inline() {
        let base = MathRenderOptions {
            font_size_pt: 16.0,
            scale: 2.0,
            color_rgba: 0x111827FF,
            display_mode: false,
        };
        let inline = render_math(r"\frac{1}{2}", base).expect("renders");
        let display = render_math(
            r"\frac{1}{2}",
            MathRenderOptions {
                display_mode: true,
                ..base
            },
        )
        .expect("renders");
        assert!(display.height_px > inline.height_px);
        assert!(display.baseline_fraction < inline.baseline_fraction);
    }

    #[test]
    fn clamps_font_size_and_scale() {
        let rendered = render_math(
            "x",
            MathRenderOptions {
                font_size_pt: 1.0,
                scale: 0.1,
                color_rgba: 0x000000FF,
                display_mode: false,
            },
        )
        .expect("renders");
        assert!(rendered.width_px > 0 && rendered.height_px > 0);

        let clamped = render_math(
            "x",
            MathRenderOptions {
                font_size_pt: 1_000.0,
                scale: 100.0,
                color_rgba: 0x000000FF,
                display_mode: false,
            },
        )
        .expect("renders");
        // 96pt at 4x is the documented upper bound; a 1000pt/100x request must
        // not produce a proportionally larger bitmap.
        let at_max = render_math(
            "x",
            MathRenderOptions {
                font_size_pt: 96.0,
                scale: 4.0,
                color_rgba: 0x000000FF,
                display_mode: false,
            },
        )
        .expect("renders");
        assert_eq!(clamped.width_px, at_max.width_px);
        assert_eq!(clamped.height_px, at_max.height_px);
    }

    #[test]
    fn foreground_color_controls_glyph_pixels() {
        let white = render_math(
            "x",
            MathRenderOptions {
                color_rgba: 0xFFFFFFFF,
                ..MathRenderOptions::default()
            },
        )
        .expect("renders");
        let black = render_math(
            "x",
            MathRenderOptions {
                color_rgba: 0x000000FF,
                ..MathRenderOptions::default()
            },
        )
        .expect("renders");

        // Premultiplied white text keeps r == g == b and r <= a; black text is
        // all zero. Both are fully opaque, so antialiased edges prove the alpha
        // premultiplication.
        let white_opaque = white
            .rgba
            .chunks_exact(4)
            .find(|px| px[3] == 255)
            .expect("opaque white pixel");
        assert_eq!(white_opaque[0], 255);
        assert!(white.rgba.chunks_exact(4).all(|px| px[0] <= px[3]));
        assert!(black.rgba.chunks_exact(4).all(|px| px[0] == 0));
        assert!(black.rgba.chunks_exact(4).any(|px| px[3] > 0));
    }

    #[test]
    fn oversized_raster_returns_none() {
        // A wide formula at the maximum font size exceeds the renderer's
        // pixel budget and must degrade instead of allocating the bitmap.
        let latex = "x+".repeat(120);
        let rendered = render_math(
            &latex,
            MathRenderOptions {
                font_size_pt: 96.0,
                scale: 4.0,
                color_rgba: 0x111827FF,
                display_mode: false,
            },
        );
        assert!(rendered.is_none());
    }

    #[test]
    #[ignore = "requires a system font with CJK glyphs"]
    fn cjk_text_uses_unicode_fallback_when_available() {
        let rendered = render_math(r"\text{速度} = \frac{s}{t}", MathRenderOptions::default())
            .expect("renders");
        assert!(rendered.width_px > 0);
        assert!(rendered.rgba.chunks_exact(4).any(|px| px[3] > 0));
    }

    #[test]
    fn non_finite_options_return_none() {
        let base = MathRenderOptions::default();
        let cases = [
            MathRenderOptions {
                scale: f32::NAN,
                ..base
            },
            MathRenderOptions { scale: 0.0, ..base },
            MathRenderOptions {
                scale: -2.0,
                ..base
            },
            MathRenderOptions {
                font_size_pt: f32::NAN,
                ..base
            },
            MathRenderOptions {
                font_size_pt: f32::INFINITY,
                ..base
            },
        ];
        for options in cases {
            assert!(
                render_math("x", options).is_none(),
                "expected None for {options:?}"
            );
        }
    }

    #[test]
    fn oversized_single_rule_returns_none() {
        // `\rule` can request a huge square from a 17-byte formula; the size
        // estimate must reject it before the raster is allocated.
        let rendered = render_math(
            r"\rule{60em}{60em}",
            MathRenderOptions {
                font_size_pt: 17.0,
                scale: 3.0,
                color_rgba: 0x111827FF,
                display_mode: false,
            },
        );
        assert!(rendered.is_none());
    }

    #[test]
    fn cjk_candidates_use_family_selectors_for_collections() {
        let candidates = unicode_font_candidates();
        assert!(!candidates.is_empty());
        for spec in candidates {
            assert!(!spec.is_empty());
            assert!(candidate_path(spec).starts_with("/system/fonts/"));
        }
        // Android's Noto CJK collection orders Japanese first, so the probe
        // must select the Simplified Chinese family explicitly.
        assert!(
            candidates
                .iter()
                .any(|spec| spec.contains("#Noto Sans CJK SC")),
            "expected a family-selected CJK collection candidate"
        );
        // Variable-font builds ship different file names than the static TTC.
        assert!(candidates
            .iter()
            .any(|spec| spec.contains("NotoSansCJK-VF.otf.ttc")));
    }

    #[test]
    fn cache_evicts_by_byte_budget() {
        let key = |hash: u64| CacheKey {
            latex_hash: hash,
            latex_len: 1,
            font_size_bits: 17.0_f32.to_bits(),
            scale_bits: 3.0_f32.to_bits(),
            color_rgba: 0x111827FF,
            display_mode: false,
        };
        let big = |len: usize| {
            Some(RenderedMath {
                width_px: 1,
                height_px: 1,
                descent_pt: 0.0,
                baseline_fraction: 0.5,
                rgba: vec![0; len],
            })
        };
        let mut cache = MathCache::new(4);
        cache.insert(key(1), big(MAX_CACHE_BYTES / 2));
        cache.insert(key(2), big(MAX_CACHE_BYTES / 2));
        // A third half-budget raster overflows the budget, so key(1) goes.
        cache.insert(key(3), big(MAX_CACHE_BYTES / 2));
        assert!(cache.get(key(1)).is_none());
        assert!(cache.get(key(2)).is_some());
        assert!(cache.get(key(3)).is_some());
        assert!(cache.bytes <= MAX_CACHE_BYTES);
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
    fn decodes_rgba_png_and_rejects_other_formats() {
        let png = encoded_png(2, 1, png::ColorType::Rgba, &[1, 2, 3, 4, 5, 6, 7, 8]);
        let (width, height, pixels) = decode_rgba_png(&png).expect("rgba png");
        assert_eq!((width, height), (2, 1));
        assert_eq!(pixels, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        let rgb = encoded_png(1, 1, png::ColorType::Rgb, &[1, 2, 3]);
        assert!(decode_rgba_png(&rgb).is_none());
        assert!(decode_rgba_png(b"not a png").is_none());
    }

    #[test]
    fn premultiplies_alpha() {
        let mut pixels = vec![255, 255, 255, 255, 255, 255, 255, 0, 200, 100, 50, 128];
        premultiply_rgba(&mut pixels);
        assert_eq!(&pixels[0..4], &[255, 255, 255, 255]);
        assert_eq!(&pixels[4..8], &[0, 0, 0, 0]);
        assert_eq!(pixels[8], 100);
        assert_eq!(pixels[9], 50);
        assert_eq!(pixels[10], 25);
        assert_eq!(pixels[11], 128);
    }

    #[test]
    fn baseline_metrics_clamp_degenerate_input() {
        let list = ratex_types::DisplayList {
            items: Vec::new(),
            width: 0.0,
            height: -1.0,
            depth: -2.0,
        };
        let (descent, fraction) = baseline_metrics(&list, 17.0, 2.0, 0.5, 0);
        assert_eq!(descent, 0.0);
        assert!((fraction - 0.78).abs() < f32::EPSILON);
    }

    #[test]
    fn math_color_packs_rgba() {
        let color = math_color(0xFF00FF80);
        assert!((color.r - 1.0).abs() < f32::EPSILON);
        assert!(color.g.abs() < f32::EPSILON);
        assert!((color.b - 1.0).abs() < f32::EPSILON);
        assert!((color.a - (128.0 / 255.0)).abs() < f32::EPSILON);
    }

    #[test]
    fn unicode_font_configuration_is_idempotent() {
        configure_unicode_font();
        configure_unicode_font();
        if let Some(path) = std::env::var_os("RATEX_UNICODE_FONT") {
            assert!(!path.is_empty());
        }
    }
}
