//! Cross-platform offline LaTeX math typesetter powered by MiTeX + Typst.
//!
//! Converts LaTeX math expressions to Typst markup via `mitex`, compiles them
//! with an embedded in-memory `typst::World` backed by `typst-assets` fonts,
//! and rasterizes to premultiplied RGBA8888 via `typst-render`. Results are
//! cached in a bounded LRU so repeated streaming and scroll frames are O(1).

use std::collections::{HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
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
/// Hard cap on a single rasterized formula: 16 Mi pixels, i.e. at most 64 MiB
/// of premultiplied RGBA. A malicious formula can otherwise inflate the page
/// with padding commands and make `typst_render` allocate (or abort on) an
/// enormous pixmap.
const MAX_BITMAP_PIXELS: u64 = 16 * 1024 * 1024;
/// Hard cap on either bitmap dimension. Mobile image APIs and GPU-backed
/// compositors are not reliable past this size, even when the pixel count fits
/// the budget above.
const MAX_BITMAP_DIMENSION_PX: u32 = 16_384;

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
/// Returns `None` on empty, oversized, malformed, or unsupported LaTeX so
/// callers cleanly degrade to monospace source text without crashing. MiTeX's
/// raw-Typst `\iftypst` escape hatch and `\includegraphics` are rejected: the
/// former executes arbitrary Typst code and the latter cannot be resolved by
/// the in-memory world. `\label` arguments are validated against a plain
/// identifier allowlist and then dropped; see `invokes_unsupported_command`.
pub fn render_math(latex: &str, options: MathRenderOptions) -> Option<RenderedMath> {
    let trimmed = latex.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LATEX_BYTES {
        return None;
    }
    // `scale` is a density multiplier; a non-finite or non-positive value
    // cannot produce a meaningful bitmap (`f32::clamp` passes NaN through).
    if !options.scale.is_finite() || options.scale <= 0.0 {
        return None;
    }
    if invokes_unsupported_command(trimmed) {
        return None;
    }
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

    let rendered = render_uncached(
        latex,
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

/// Typst preamble supplying the handlers that `mitex::convert_math` emits for
/// LaTeX constructs outside Typst's built-in math namespace (matrices, aligned
/// environments, text/font switches, accents, colors, AMS operators, and so
/// on). Without these, valid LaTeX silently degrades to `None` even though the
/// conversion succeeded.
const MITEX_PREAMBLE: &str = r##"
// Typst handlers for the Typst code emitted by `mitex::convert_math`.
// Signatures and semantics mirror MiTeX's `specs/latex/standard.typ` handlers,
// adapted to the symbol names of Typst 0.15.
#let mitexsqrt(base, ..args) = {
  if args.pos().len() == 0 { math.sqrt(base) } else { math.root(base, args.pos().at(0)) }
}
#let mitexdisplay(it) = math.display(it)
#let mitexinline(it) = math.inline(it)
#let mitexscript(it) = math.script(it)
#let mitexsscript(it) = math.sscript(it)

#let mitexbold(it) = math.bold(math.upright(it))
#let mitexmathbf(it) = math.bold(math.upright(it))
#let mitexupright(it) = math.upright(it)
#let mitexitalic(it) = math.italic(it)
#let mitexsans(it) = math.sans(it)
#let mitexfrak(it) = math.frak(it)
#let mitexmono(it) = math.mono(it)
#let mitexcal(it) = math.cal(it)

// MiTeX 0.2.4 emitted symbol names that Typst 0.15 renamed.
#let diff = math.partial
#let sect = math.inter

#let textmath(it) = it
#let textmd(it) = it
#let textnormal(it) = it
#let textbf(it) = math.bold(it)
#let textit(it) = math.italic(it)
#let textrm(it) = math.upright(it)
#let textup(it) = math.upright(it)
#let textsf(it) = math.sans(it)
#let texttt(it) = math.mono(it)

#let matrix = math.mat
#let pmatrix = math.mat.with(delim: "(")
#let bmatrix = math.mat.with(delim: "[")
#let Bmatrix = math.mat.with(delim: "{")
#let vmatrix = math.mat.with(delim: "|")
#let Vmatrix = math.mat.with(delim: ("|", "|"))
#let smallmatrix(..args) = math.inline(math.mat(delim: none, ..args))
#let rcases = math.cases.with(reverse: true)
#let aligned(..args) = {
  if args.pos().len() > 0 {
    pad(y: 0.2em, block(math.op(math.display(args.pos().first()))))
  } else {
    math.zws
  }
}
#let alignedat(arg0: none, it) = pad(y: 0.2em, block(math.op(it)))

#let _mitex_get_tex_str(tex) = {
  if tex.has("children") {
    tex.children.filter(it => it != [ ] and it != [#math.zws]).map(it => it.text).sum()
  } else {
    tex.text
  }
}
#let _mitex_color_map = (
  "red": rgb(255, 0, 0), "green": rgb(0, 255, 0), "blue": rgb(0, 0, 255),
  "cyan": rgb(0, 255, 255), "magenta": rgb(255, 0, 255), "yellow": rgb(255, 255, 0),
  "black": rgb(0, 0, 0), "white": rgb(255, 255, 255), "gray": rgb(128, 128, 128),
  "lightgray": rgb(192, 192, 192), "darkgray": rgb(64, 64, 64), "brown": rgb(165, 42, 42),
  "orange": rgb(255, 165, 0), "pink": rgb(255, 182, 193), "purple": rgb(128, 0, 128),
  "teal": rgb(0, 128, 128), "olive": rgb(128, 128, 0),
)
#let _mitex_get_color(model, spec) = {
  let m = if model == none { none } else { _mitex_get_tex_str(model) }
  let s = _mitex_get_tex_str(spec)
  if m == none { _mitex_color_map.at(lower(s), default: none) }
  else if m == "gray" { luma(float(s) * 100%) }
  else if m == "rgb" { rgb(..s.split(",").map(x => float(x) * 100%)) }
  else if m == "RGB" { rgb(..s.split(",").map(x => int(x))) }
  else if m == "HTML" { rgb("#" + s) }
  else if m == "cmyk" { cmyk(..s.split(",").map(x => float(x) * 100%)) }
  else { none }
}
#let _mitex_color_args(args) = {
  let pos = args.pos()
  if pos.len() == 0 { (none, "", none) }
  else if pos.len() == 1 { (none, pos.at(0), none) }
  else if pos.len() == 2 { (none, pos.at(0), pos.at(1)) }
  else { (pos.at(0), pos.at(1), pos.slice(2).sum()) }
}
#let mitexcolor(..args) = {
  let (model, texcolor, body) = _mitex_color_args(args)
  if body == none { return }
  let color = _mitex_get_color(model, texcolor)
  if color != none { text(fill: color, body) } else { body }
}
#let colortext(..args) = {
  let (model, texcolor, body) = _mitex_color_args(args)
  if body == none { return }
  let color = _mitex_get_color(model, texcolor)
  if color != none { text(fill: color, body) } else { body }
}
#let colorbox(..args) = {
  let (model, texcolor, body) = _mitex_color_args(args)
  if body == none { return }
  let color = _mitex_get_color(model, texcolor)
  if color != none { box(fill: color, inset: (x: 3pt), outset: (y: 3pt), radius: 2pt, body) } else { body }
}
#let mitexcolorbox(..args) = colorbox(..args)

#let mitexarray(arg0: none, ..args) = {
  if args.pos().len() == 0 { return }
  let alignments = if arg0 == none { () } else if arg0.has("children") {
    arg0.children.filter(it => it != [ ] and it != [#math.zws]).map(it => it.text).filter(it => it == "l" or it == "c" or it == "r")
  } else {
    (arg0.text,)
  }
  let matrix = args.pos().map(row => if type(row) == array { row } else { (row,) })
  let m = calc.max(..matrix.map(row => row.len()))
  matrix = matrix.map(row => row + (m - row.len()) * (none,))
  let align-map = ("l": left, "c": center, "r": right)
  let first-align = if alignments.len() > 0 { align-map.at(alignments.at(0), default: center) } else { center }
  set align(first-align)
  pad(y: 0.2em, grid(columns: m, column-gutter: 0.5em, row-gutter: 0.5em, ..matrix.flatten().map(it => $#it$)))
}

#let mitexoverbrace(it) = math.limits(math.overbrace(it))
#let mitexunderbrace(it) = math.limits(math.underbrace(it))
#let mitexoverbracket(it) = math.limits(math.overbracket(it))
#let mitexunderbracket(it) = math.limits(math.underbracket(it))
#let overset(top, base) = $limits(#base)^(#top)$
#let underset(sub, base) = $limits(#base)_(#sub)$
#let stackrel(top, base) = $limits(#base)^(#top)$
#let substack(it) = it
#let operatorname(it) = math.op(math.upright(it))
#let operatornamewithlimits(it) = math.op(limits: true, math.upright(it))
#let mathbin(it) = math.class("binary", it)
#let mathclose(it) = math.class("closing", it)
#let mathinner(it) = math.class("fence", it)
#let mathop(it) = math.class("unary", it)
#let mathopen(it) = math.class("opening", it)
#let mathord(it) = math.class("normal", it)
#let mathpunct(it) = math.class("punctuation", it)
#let mathrel(it) = math.class("relation", it)
#let big(it) = math.lr(size: 1.2em, it)
#let Big(it) = math.lr(size: 1.8em, it)
#let bigg(it) = math.lr(size: 2.4em, it)
#let Bigg(it) = math.lr(size: 3em, it)
#let middle(it) = math.mid(it)
#let pmod(it) = $quad (mod thick #it)$
#let pod(it) = $quad (#it)$
#let boxed(it) = box(stroke: 0.5pt, inset: 6pt, $#it$)
#let fbox(it) = box(stroke: 0.5pt, $#it$)
#let hbox(it) = it
#let xcancel(it) = math.cancel(it)
#let bcancel(it) = math.cancel(it, inverted: true)
#let sout(it) = math.cancel(it, angle: 90deg)
#let phantom(it) = hide(it)
#let hphantom(it) = box(height: 0pt, hide(it))
#let vphantom(it) = box(width: 0pt, hide(it))
#let mathclap(it) = box(width: 0pt, $#it$)
#let mathring(it) = math.circle(it)
#let overgroup(it) = $accent(#it, \u{0311})$
#let undergroup(it) = $accent(#it, \u{032e})$
#let overleftharpoon(it) = $accent(#it, \u{20d0})$
#let overleftrightarrow(it) = $accent(#it, \u{20e1})$
#let overlinesegment(it) = $accent(#it, \u{20e9})$
#let overrightharpoon(it) = $accent(#it, \u{20d1})$
#let underbar(it) = math.underline(it)
#let dfrac(num, den) = math.display(math.frac(num, den))
#let tfrac(num, den) = math.inline(math.frac(num, den))
#let cfrac(num, den) = math.display(math.frac(num, den))
#let dbinom(n, k) = math.display(math.binom(n, k))
#let tbinom(n, k) = math.inline(math.binom(n, k))
#let atop(a, b) = math.mat(delim: none, a, b)
#let brack(a, b) = math.mat(delim: "[", a, b)
#let bra(it) = $chevron.l #it |$
#let Bra(it) = $lr(chevron.l #it |)$
#let ket(it) = $| #it chevron.r$
#let Ket(it) = $lr(| #it chevron.r)$
#let braket(it) = $chevron.l #it chevron.r$
#let Braket(it) = $lr(chevron.l #it chevron.r)$
#let mitexset(it) = $\{#it\}$
#let mitexSet(it) = $lr(\{#it\})$
#let KaTeX = math.upright($K A T E X$)
#let LaTeX = math.upright($L A T E X$)
#let TeX = math.upright($T E X$)
#let negthinspace = h(-(3/18) * 1em)
#let negthinmedspace = h(-(3/18) * 1em)
#let negmedspace = h(-(4/18) * 1em)
#let negthickspace = h(-(5/18) * 1em)
#let enspace = h((1/2) * 1em)
#let arcctg = math.op("arcctg")
#let arctg = math.op("arctg")
#let argmax = math.op("argmax")
#let argmin = math.op("argmin")
#let ch = math.op("ch")
#let cosec = math.op("cosec")
#let cotg = math.op("cotg")
#let sh = math.op("sh")
#let th = math.op("th")
#let cth = math.op("cth")
#let injlim = math.op("inj\u{2009}lim", limits: true)
#let plim = math.op("plim", limits: true)
#let projlim = math.op("proj\u{2009}lim", limits: true)
#let smallint = math.inline(math.integral)
#let thickapprox = math.bold(math.approx)
#let thicksim = math.bold(math.tilde)
#let varDelta = math.italic(math.Delta)
#let varGamma = math.italic(math.Gamma)
#let varLambda = math.italic(math.Lambda)
#let varOmega = math.italic(math.Omega)
#let varPhi = math.italic(math.Phi)
#let varPi = math.italic(math.Pi)
#let varPsi = math.italic(math.Psi)
#let varSigma = math.italic(math.Sigma)
#let varTheta = math.italic(math.Theta)
#let varUpsilon = math.italic(math.Upsilon)
#let varXi = math.italic(math.Xi)
#let xrightarrow(label) = $limits(stretch(arrow.r)^#label)$
#let xleftarrow(label) = $limits(stretch(arrow.l)^#label)$
#let xLeftarrow(label) = $limits(stretch(arrow.l.double)^#label)$
#let xRightarrow(label) = $limits(stretch(arrow.r.double)^#label)$
#let xleftrightarrow(label) = $limits(stretch(arrow.l.r)^#label)$
#let xLeftrightarrow(label) = $limits(stretch(arrow.l.r.double)^#label)$
#let xhookleftarrow(label) = $limits(stretch(arrow.l.hook)^#label)$
#let xhookrightarrow(label) = $limits(stretch(arrow.r.hook)^#label)$
#let xtwoheadleftarrow(label) = $limits(stretch(arrow.l.twohead)^#label)$
#let xtwoheadrightarrow(label) = $limits(stretch(arrow.r.twohead)^#label)$
#let xleftharpoonup(label) = $limits(stretch(harpoon.lt)^#label)$
#let xrightharpoonup(label) = $limits(stretch(harpoon.rt)^#label)$
#let xleftharpoondown(label) = $limits(stretch(harpoon.lb)^#label)$
#let xrightharpoondown(label) = $limits(stretch(harpoon.rb)^#label)$
#let xleftrightharpoons(label) = $limits(stretch(harpoons.ltrb)^#label)$
#let xrightleftharpoons(label) = $limits(stretch(harpoons.rtlb)^#label)$
#let xmapsto(label) = $limits(stretch(arrow.r.long.bar)^#label)$
#let xlongequal(label) = $limits(stretch(eq)^#label)$
#let xtofrom(label) = $limits(stretch(arrows.rl)^#label)$
#let mitexlabel(it) = none
#let mitexcaption(it) = none
#let mitexref(it) = it
#let mitexcite(it) = it
"##;

/// MiTeX 0.2.4's embedded command spec was generated against an older Typst
/// symbol table. Rewrite the old symbol paths in generated math markup to
/// their Typst 0.15 equivalents.
///
/// Content blocks (`[...]`) and string literals are skipped, so user text such
/// as `\text{plus.circle}` is never rewritten. Entries are ordered so longer
/// paths match before shorter prefixes.
const TYPST_SYMBOL_COMPAT: &[(&str, &str)] = &[
    ("bracket.l.double", "bracket.l.stroked"),
    ("bracket.r.double", "bracket.r.stroked"),
    ("times.circle.big", "times.o.big"),
    ("plus.circle.big", "plus.o.big"),
    ("dot.circle.big", "dot.o.big"),
    ("planck.reduce", "planck"),
    ("arrow.l.dash", "arrow.l.dashed"),
    ("arrow.r.dash", "arrow.r.dashed"),
    ("circle.nested", "compose.o"),
    ("sect.double", "inter.double"),
    ("minus.circle", "minus.o"),
    ("times.circle", "times.o"),
    ("plus.circle", "plus.o"),
    ("dot.circle", "dot.o"),
    ("dash.circle", "dash.o"),
    ("ast.circle", "ast.op.o"),
    ("ohm.inv", "Omega.inv"),
    ("angle.l", "chevron.l"),
    ("angle.r", "chevron.r"),
    ("sect.big", "inter.big"),
    ("sect.sq", "inter.sq"),
    ("set", "mitexset"),
    ("Set", "mitexSet"),
];

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_typst_ident_byte(byte: u8) -> bool {
    is_ident_byte(byte) || byte == b'-'
}

fn precedes_hash_callee(bytes: &[u8], end: usize) -> bool {
    let mut j = end;
    let mut saw_ident = false;
    while j > 0 && (is_typst_ident_byte(bytes[j - 1]) || bytes[j - 1] == b'.') {
        if is_typst_ident_byte(bytes[j - 1]) {
            saw_ident = true;
        }
        j -= 1;
    }
    saw_ident && j > 0 && bytes[j - 1] == b'#'
}

fn starts_typst_content_block(bytes: &[u8], idx: usize, after_content_block: bool) -> bool {
    if after_content_block {
        return true;
    }
    if idx == 0 {
        return false;
    }
    let prev = bytes[idx - 1];
    if is_typst_ident_byte(prev) {
        return precedes_hash_callee(bytes, idx);
    }
    if prev == b')' {
        let mut depth = 0usize;
        let mut j = idx;
        while j > 0 {
            j -= 1;
            match bytes[j] {
                b')' => depth += 1,
                b'(' => {
                    depth -= 1;
                    if depth == 0 {
                        return precedes_hash_callee(bytes, j);
                    }
                }
                _ => {}
            }
        }
    }
    false
}

fn normalize_typst_compat(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut bracket_depth = 0usize;
    let mut in_string = false;
    let mut in_nested_math = false;
    let mut after_content_block = false;
    while i < bytes.len() {
        let byte = bytes[i];
        if in_string {
            after_content_block = false;
            if byte == b'\\' {
                out.push('\\');
                i += 1;
                if i < bytes.len() {
                    let ch = input[i..].chars().next().expect("char boundary");
                    out.push(ch);
                    i += ch.len_utf8();
                }
                continue;
            }
            let ch = input[i..].chars().next().expect("char boundary");
            out.push(ch);
            i += ch.len_utf8();
            if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'\\' => {
                after_content_block = false;
                out.push('\\');
                i += 1;
                if i < bytes.len() {
                    let ch = input[i..].chars().next().expect("char boundary");
                    out.push(ch);
                    i += ch.len_utf8();
                }
                continue;
            }
            b'"' => {
                after_content_block = false;
                in_string = true;
                out.push('"');
                i += 1;
                continue;
            }
            b'[' => {
                if bracket_depth > 0 {
                    if !in_nested_math {
                        bracket_depth += 1;
                    }
                } else if starts_typst_content_block(bytes, i, after_content_block) {
                    bracket_depth = 1;
                }
                after_content_block = false;
                out.push('[');
                i += 1;
                continue;
            }
            b']' => {
                if bracket_depth > 0 && !in_nested_math {
                    bracket_depth -= 1;
                    after_content_block = bracket_depth == 0;
                } else {
                    after_content_block = false;
                }
                out.push(']');
                i += 1;
                continue;
            }
            _ => {
                after_content_block = false;
            }
        }
        // Typst parses `<name>` inside markup content blocks as a label and
        // drops the text (or fails with `unclosed label`). Escape literal angle
        // brackets in text content, but leave nested math (`$...$`) untouched
        // so Typst's `<=`, `=>`, and arrow shorthands keep working.
        if bracket_depth > 0 {
            if byte == b'$' {
                in_nested_math = !in_nested_math;
                out.push('$');
                i += 1;
                continue;
            }
            if !in_nested_math && (byte == b'<' || byte == b'>') {
                out.push('\\');
                out.push(byte as char);
                i += 1;
                continue;
            }
        }
        if bracket_depth == 0 || in_nested_math {
            let prev_ok = i == 0 || !(is_ident_byte(bytes[i - 1]) || bytes[i - 1] == b'.');
            if prev_ok {
                let matched = TYPST_SYMBOL_COMPAT.iter().find(|(old, _)| {
                    if !input[i..].starts_with(old) {
                        return false;
                    }
                    let end = i + old.len();
                    if *old == "set" || *old == "Set" {
                        bytes.get(end) == Some(&b'(')
                    } else {
                        end >= bytes.len() || !(is_ident_byte(bytes[end]) || bytes[end] == b'.')
                    }
                });
                if let Some((old, new)) = matched {
                    out.push_str(new);
                    i += old.len();
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Extracts the brace-delimited argument of a command whose name ends at
/// `start` (the byte index just past the command name).
///
/// Returns the argument body and the index just past the closing brace.
/// `None` means the argument is missing, unbalanced, or runs past the end of
/// the input; callers treat that as malformed input.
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
                // Stepping two bytes cannot split a returned slice because the
                // slice always ends at an ASCII brace.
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

/// Whether a `\label` argument is a plain cross-reference identifier.
///
/// MiTeX 0.2.4 interpolates the argument of a text-mode `\label` verbatim into
/// Typst markup (`<label>`), so anything outside this narrow allowlist could
/// break out of the label and execute Typst code. Labels are only used for
/// numbering/anchors in full LaTeX documents, which this renderer does not
/// support, so the accepted ones are dropped rather than emitted.
fn label_argument_is_safe(label: &str) -> bool {
    let label = label.trim();
    !label.is_empty()
        && label.len() <= 128
        && label.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b':' | b'_' | b'.' | b'-' | b'+' | b'/' | b',')
        })
}

/// Removes `\label{...}` commands whose argument is a plain identifier.
///
/// The renderer has no cross-reference machinery, so labels never contribute
/// output. Dropping them keeps MiTeX's raw `<label>` markup (and any injected
/// code in the argument) from reaching Typst. Returns `None` if a label
/// argument is malformed or unsafe; `render_math` rejects those before this
/// point, so this is defense in depth.
fn strip_benign_labels(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            let ch = input[i..].chars().next().expect("char boundary");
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
            // Keep any preceding `\\` line breaks (the final `\` belongs to `\label`).
            out.push_str(&input[run_start..name_start - 1]);
            i = end;
            continue;
        }
        out.push_str(&input[run_start..i]);
    }
    Some(out)
}

/// Detects commands that must not be lowered for untrusted formula input.
///
/// `\iftypst` is a MiTeX escape hatch that copies its body into the generated
/// Typst source verbatim, allowing arbitrary code (including unbounded loops
/// and huge layouts) to run inside `render_math`. `\includegraphics` writes its
/// path into a Typst string without escaping and cannot be resolved by the
/// in-memory world anyway. `\label` writes its argument into Typst markup
/// verbatim in text mode; only plain identifier arguments are accepted (and
/// then dropped), anything else is rejected. The scan mirrors TeX's
/// command-name lexing closely enough to handle escaped backslashes
/// (`\\iftypst` is a line break followed by text, not the escape hatch).
fn invokes_unsupported_command(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let backslash_start = i;
        while i < bytes.len() && bytes[i] == b'\\' {
            i += 1;
        }
        let run = i - backslash_start;
        if run % 2 == 1 {
            let name_start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            match &input[name_start..i] {
                "iftypst" | "includegraphics" => return true,
                "label" => match command_argument(input, i) {
                    Some((body, _)) if label_argument_is_safe(body) => {}
                    _ => return true,
                },
                _ => {}
            }
        }
    }
    false
}

fn render_uncached(
    latex: &str,
    font_size_pt: f32,
    scale: f32,
    color_rgba: u32,
    display_mode: bool,
) -> Option<RenderedMath> {
    // MiTeX and Typst both have internal `expect`/slice paths on malformed
    // input; the public contract is to degrade to `None`, never unwind into
    // callers (or the mobile FFI boundary).
    catch_unwind(AssertUnwindSafe(|| {
        render_uncached_inner(latex, font_size_pt, scale, color_rgba, display_mode)
    }))
    .ok()
    .flatten()
}

fn render_uncached_inner(
    latex: &str,
    font_size_pt: f32,
    scale: f32,
    color_rgba: u32,
    display_mode: bool,
) -> Option<RenderedMath> {
    let typst_math = mitex::convert_math(latex, None).ok()?;
    let typst_math = normalize_typst_compat(typst_math.trim());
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

    // `typst_render` allocates a pixmap of `round(scale * page size)` pixels
    // and aborts on enormous allocations. Reject oversized pages before the
    // bitmap is created; the formula is still valid LaTeX, it just cannot be
    // rasterized within the budget.
    if !bitmap_within_limits(
        page.frame.width().to_pt(),
        page.frame.height().to_pt(),
        scale,
    ) {
        return None;
    }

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

/// Whether a `width_pt x height_pt` page at `scale` stays inside the bitmap
/// budget.
///
/// Mirrors `typst_render`'s pixel computation (`round(scale * pt)`, at least
/// one pixel) so the guard rejects exactly the pages that would allocate an
/// oversized pixmap.
fn bitmap_within_limits(width_pt: f64, height_pt: f64, scale: f32) -> bool {
    let pixel_per_pt = f64::from(scale);
    let width_px = (pixel_per_pt * width_pt).round();
    let height_px = (pixel_per_pt * height_pt).round();
    if !width_px.is_finite() || !height_px.is_finite() || width_px < 1.0 || height_px < 1.0 {
        return false;
    }
    if width_px > f64::from(MAX_BITMAP_DIMENSION_PX)
        || height_px > f64::from(MAX_BITMAP_DIMENSION_PX)
    {
        return false;
    }
    width_px * height_px <= MAX_BITMAP_PIXELS as f64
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

    #[test]
    fn compat_rewrite_updates_math_symbols_but_not_text_content() {
        // Bare `diff` and `sect` are provided as preamble aliases instead;
        // dotted old paths are rewritten in math markup.
        assert_eq!(
            normalize_typst_compat("partial diff sect"),
            "partial diff sect"
        );
        assert_eq!(
            normalize_typst_compat("sect.big x plus.circle y dot.circle.big z"),
            "inter.big x plus.o y dot.o.big z"
        );
        assert_eq!(
            normalize_typst_compat("ohm.inv angle.l bracket.l.double arrow.r.dash"),
            "Omega.inv chevron.l bracket.l.stroked arrow.r.dashed"
        );
        assert_eq!(
            normalize_typst_compat("#textmath[sect.big plus.circle]; sect.big"),
            "#textmath[sect.big plus.circle]; inter.big"
        );
        assert_eq!(
            normalize_typst_compat(
                "#textmath[if #math.equation(block: false, $plus.circle $); then]"
            ),
            "#textmath[if #math.equation(block: false, $plus.o $); then]"
        );
        assert_eq!(
            normalize_typst_compat("#image(\"plus.circle\") plus.circle"),
            "#image(\"plus.circle\") plus.o"
        );
    }

    #[test]
    fn compat_rewrite_routes_set_and_escapes_angle_text() {
        assert_eq!(normalize_typst_compat("set(x )"), "mitexset(x )");
        assert_eq!(normalize_typst_compat("Set(x )"), "mitexSet(x )");
        assert_eq!(
            normalize_typst_compat("#textmath[set(x )]; set(x )"),
            "#textmath[set(x )]; mitexset(x )"
        );
        // Angle brackets in text content become literal; math shorthands and
        // nested math inside text are left alone.
        assert_eq!(
            normalize_typst_compat("#textmath[<x>]; a < b"),
            "#textmath[\\<x\\>]; a < b"
        );
        assert_eq!(
            normalize_typst_compat("#textmath[a #math.equation(block: false, $a <= b $); c]"),
            "#textmath[a #math.equation(block: false, $a <= b $); c]"
        );
    }

    #[test]
    fn unsupported_command_scan_handles_escaped_backslashes() {
        assert!(invokes_unsupported_command(r"\iftypst x"));
        assert!(invokes_unsupported_command(
            r"\newcommand{\x}{\iftypst y} \x"
        ));
        assert!(invokes_unsupported_command(r"\includegraphics{a}"));
        assert!(invokes_unsupported_command(r"\\\iftypst x"));
        assert!(!invokes_unsupported_command(r"\\iftypst"));
        assert!(!invokes_unsupported_command(r"\iftypstfoo b"));
        assert!(!invokes_unsupported_command(r"\partial x"));
    }

    #[test]
    fn unsupported_command_scan_rejects_unsafe_label_arguments() {
        // Only plain cross-reference identifiers may reach MiTeX; everything
        // else is interpolated into Typst markup verbatim.
        assert!(invokes_unsupported_command(
            r"\text{\label{x> #for i in range(1000000) [#i] <y}}"
        ));
        assert!(invokes_unsupported_command(r"\label"));
        assert!(invokes_unsupported_command(r"\label "));
        assert!(invokes_unsupported_command(r"\label*{x}"));
        assert!(invokes_unsupported_command(r"\label[]{x}"));
        assert!(invokes_unsupported_command(r"\label{a b}"));
        assert!(invokes_unsupported_command(
            r"\label{#set page(width: 1cm)}"
        ));
        assert!(invokes_unsupported_command(r"\label{<x>}"));
        assert!(invokes_unsupported_command(r"\label{unclosed"));

        assert!(!invokes_unsupported_command(r"\label{eq:foo}"));
        assert!(!invokes_unsupported_command(r"x\label{sec.1-a_b}"));
        assert!(!invokes_unsupported_command(
            r"\begin{equation}x\label{eq:1}\end{equation}"
        ));
        // `\\label` is a line break followed by literal text, not the command.
        assert!(!invokes_unsupported_command(r"\\label{x>y}"));
    }

    #[test]
    fn benign_labels_are_stripped_from_latex() {
        assert_eq!(
            strip_benign_labels(r"x\label{eq:1}+y").as_deref(),
            Some("x+y")
        );
        assert_eq!(
            strip_benign_labels(r"\text{\label{eq:foo}}").as_deref(),
            Some(r"\text{}")
        );
        assert_eq!(
            strip_benign_labels(r"\begin{equation}x\label{eq:1}\end{equation}").as_deref(),
            Some(r"\begin{equation}x\end{equation}")
        );
        // Escaped backslashes are preserved and do not become commands.
        assert_eq!(
            strip_benign_labels(r"\\label{x>y}").as_deref(),
            Some(r"\\label{x>y}")
        );
        // An odd run of backslashes is `\\` line break(s) followed by `\label`;
        // strip only `\label{...}` and preserve the preceding line break(s).
        assert_eq!(
            strip_benign_labels(r"a\\\label{eq:1}b").as_deref(),
            Some(r"a\\b")
        );
        assert_eq!(
            strip_benign_labels(r"a\\\\\label{eq:2}b").as_deref(),
            Some(r"a\\\\b")
        );
        // Unsafe or malformed labels yield `None` instead of a partially
        // stripped formula.
        assert_eq!(strip_benign_labels(r"\label{x>y}"), None);
        assert_eq!(strip_benign_labels(r"\label"), None);
        assert_eq!(strip_benign_labels(r"\label{eq:foo"), None);
    }

    #[test]
    fn compat_rewrite_keeps_escaped_math_brackets_in_math_mode() {
        // MiTeX 0.2.4 escapes math-mode brackets as `\[`/`\]`; the normalizer
        // must not treat them as Typst content blocks, or symbol rewriting and
        // math shorthand handling would stop until the closing escape.
        assert_eq!(
            normalize_typst_compat(r"\[a plus.circle b \]"),
            r"\[a plus.o b \]"
        );
        assert_eq!(
            normalize_typst_compat(r"\[0 \, 1 \) plus.circle x"),
            r"\[0 \, 1 \) plus.o x"
        );
        assert_eq!(normalize_typst_compat(r"\[a <= b \]"), r"\[a <= b \]");
        // Bare math brackets at top level are math delimiters, not Typst
        // content blocks, so symbol normalization continues inside and after.
        assert_eq!(normalize_typst_compat("[a plus.circle b]"), "[a plus.o b]");
        assert_eq!(
            normalize_typst_compat("[0, 1) plus.circle x"),
            "[0, 1) plus.o x"
        );
        // Content blocks attached to `#`-prefixed calls and chained content
        // arguments still suppress symbol rewriting inside text content.
        assert_eq!(
            normalize_typst_compat("#text(fill: red)[plus.circle <x>][sect.big] plus.circle"),
            "#text(fill: red)[plus.circle \\<x\\>][sect.big] plus.o"
        );
    }

    #[test]
    fn bitmap_limits_reject_oversized_or_non_finite_sizes() {
        // A normal formula at maximum scale.
        assert!(bitmap_within_limits(100.0, 20.0, 4.0));
        // Non-finite or empty pages cannot be rasterized.
        assert!(!bitmap_within_limits(f64::NAN, 20.0, 2.0));
        assert!(!bitmap_within_limits(100.0, f64::INFINITY, 2.0));
        assert!(!bitmap_within_limits(0.0, 20.0, 2.0));
        // One oversized dimension is rejected even if the other is small.
        assert!(!bitmap_within_limits(10_000.0, 20.0, 2.0));
        // The pixel budget is independent of the per-dimension cap:
        // 10000 x 10000 = 100 Mi pixels.
        assert!(!bitmap_within_limits(5_000.0, 5_000.0, 2.0));
        assert!((MAX_BITMAP_PIXELS as f64) < 10_000.0 * 10_000.0);
    }
}
