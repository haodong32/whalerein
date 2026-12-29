# stream-markdown-math

Offline LaTeX math typesetter for StreamMarkdown clients. A formula is parsed
and laid out by [RaTeX](https://github.com/erweixin/RaTeX) 0.1.16 and rasterized
to premultiplied RGBA8888 with bundled KaTeX-compatible fonts for direct upload
to iOS `CGImage` / Android `Bitmap`.

## Public API

- `render_math(latex, MathRenderOptions) -> Option<RenderedMath>` — the only
  rendering entry point. `None` is the supported degradation path: empty,
  oversized, invalid or unsupported input — and any panic raised inside the
  third-party RaTeX pipeline — is caught and returned as `None`, so callers show
  the monospace source text instead of crashing or retrying.
- `warm_up()` — pre-initializes the RaTeX pipeline, fonts and the CJK unicode
  fallback so the first formula does not pay cold setup latency.
- `RenderedMath` — `width_px`, `height_px`, premultiplied `rgba`, and baseline
  information (`descent_pt`, `baseline_fraction`).
- `MathRenderOptions` — `font_size_pt` (clamped to 6–96), `scale` (density
  multiplier, clamped to 1–4), `color_rgba` (`0xRRGGBBAA`), `display_mode`.

Results are cached in a bounded LRU: at most 256 entries and a 16 MiB RGBA
budget, so repeated streaming and scroll frames avoid re-parsing and
re-rasterizing while large formulas cannot grow the cache without limit.

## Supported scope

Standard LaTeX math is expected to render: fractions, roots, scripts and
limits, delimiters, `matrix`/`pmatrix`/`bmatrix`/`cases`/`array`/`aligned`
environments, accents, `\text`/`\mathbf`/`\mathbb`/`\mathcal`/`\mathfrak` and
friends, colors, and AMS operators (`\operatorname`, `\overbrace`, `\boxed`, …).

Not supported: anything that needs additional files or a full document (images,
bibliographies, multi-page layout, cross-references). Inputs longer than 4096
bytes are refused.

## Safety boundary

Formula text is untrusted. RaTeX parses and lays out formulas in memory with its
bundled fonts; formula content cannot reference files, dates or environment
resources. The only host inputs the crate reads are the optional
`RATEX_UNICODE_FONT` override and a fixed list of system CJK font paths used for
glyph fallback. Commands that only make sense for full LaTeX documents or other
engines' raw-code escapes are not part of the supported surface and degrade to
`None`.

- `\label` — labels only exist for numbering/anchors in full documents. Plain
  identifier arguments (`[A-Za-z0-9:._+/,-]`, at most 128 bytes after trimming
  surrounding whitespace) are dropped before rendering because this renderer
  has no cross-reference machinery. Any other label argument makes
  `render_math` return `None`.
- Rasterization has a hard budget of 4,000,000 pixels (at most 16 MB of RGBA)
  and 8192 px per dimension; formulas whose laid-out extents exceed it degrade to
  `None` before `ratex-render` rasterizes, and the decoded PNG is checked against
  the same budget.
- `scale` and `font_size_pt` must be finite; `scale` must also be positive.
  Invalid option values return `None` before clamping.
- Any panic inside RaTeX (parse, layout, rasterize or PNG decode) is caught at
  the `render_math` boundary and turned into `None`.

Residual risk: any accepted formula is still laid out and rasterized by RaTeX,
so pathological (but bounded to 4096 input bytes and the bitmap budget) layout
work is possible. Untrusted input should therefore stay on a worker thread/queue
at the caller; the crate itself is safe to call from any thread.

## Tests

```sh
./repo test stream-markdown-math      # unit + public-API regression tests
./repo check stream-markdown-math     # fmt, clippy, docs
cargo test -p stream-markdown-math    # same test suite from the crate directory
```

Coverage is gated at ≥90% by `./repo test stream-markdown-math --coverage`.
Regression tests live inline in `src/lib.rs` (raster, cache/LRU and
panic-boundary units) and in `tests/math_rendering.rs` (public-API behavior,
including malformed input, the bitmap budget, and bracket/typography cases).
