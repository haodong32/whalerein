# stream-markdown-math

Offline LaTeX math typesetter for StreamMarkdown clients. A formula is converted
to Typst markup with [MiTeX](https://github.com/mitex-rs/mitex), compiled
against embedded Typst fonts in an in-memory `typst::World`, and rasterized to
premultiplied RGBA8888 for direct upload to iOS `CGImage` / Android `Bitmap`.

## Public API

- `render_math(latex, MathRenderOptions) -> Option<RenderedMath>` — the only
  rendering entry point. `None` is the supported degradation path: callers show
  the monospace source text instead of panicking or retrying.
- `warm_up()` — pre-initializes the Typst library and fonts so the first
  formula does not pay cold setup latency.
- `RenderedMath` — `width_px`, `height_px`, premultiplied `rgba`, and baseline
  information (`descent_pt`, `baseline_fraction`).
- `MathRenderOptions` — `font_size_pt` (clamped to 6–96), `scale` (density
  multiplier, clamped to 1–4), `color_rgba`, `display_mode`.

Results are cached in a bounded LRU (256 entries), so repeated streaming and
scroll frames are cheap.

## Supported scope

Standard LaTeX math is expected to render: fractions, roots, scripts and
limits, delimiters, `matrix`/`pmatrix`/`bmatrix`/`cases`/`array`/`aligned`
environments, accents, `\text`/`\mathbf`/`\mathbb`/`\mathcal`/`\mathfrak` and
friends, colors, AMS operators (`\operatorname`, `\overbrace`, `\boxed`, …),
and the symbol names that Typst renamed after MiTeX 0.2.4's spec was generated
(handled by `TYPST_SYMBOL_COMPAT` plus the preamble in `src/lib.rs`).

Not supported: anything that needs additional files or a full document (images,
bibliographies, multi-page layout, cross-references). Inputs longer than 4096
bytes are refused.

## Safety boundary

Formula text is untrusted. The in-memory `World` denies every file and date
access, and the crate refuses input that MiTeX would lower to raw Typst code:

- `\iftypst` — MiTeX's escape hatch copies its body into the Typst source
  verbatim, i.e. arbitrary code (including unbounded loops and huge layouts).
- `\includegraphics` — MiTeX interpolates the path into a Typst string without
  escaping, and the in-memory world has no files to resolve anyway.
- `\label` — in text mode MiTeX writes the argument into Typst markup verbatim
  (`<...>`), so an argument such as `x> #for i in range(1000000) [#i] <y` would
  execute. Only plain identifier arguments are accepted
  (`[A-Za-z0-9:._+/-]`, at most 128 bytes) and those are **dropped** before
  conversion, because this renderer has no cross-reference machinery. Any other
  label argument makes `render_math` return `None`.

Additional hardening:

- Rasterization has a hard budget of 16 Mi pixels (at most 64 MiB of RGBA) and
  16384 px per dimension; formulas whose laid-out page exceeds it degrade to
  `None` instead of triggering an enormous allocation.
- `scale` must be finite and positive; non-finite/non-positive values return
  `None` before clamping.
- MiTeX/Typst panics on malformed input are caught at the crate boundary and
  turned into `None`.

Residual risk: any accepted formula is still compiled by Typst, so pathological
(but bounded to 4096 input bytes and the bitmap budget) layout work is possible.
Untrusted input should therefore stay on a worker thread/queue at the caller.

## Tests

```sh
./repo test stream-markdown-math      # unit + public-API regression tests
./repo check stream-markdown-math     # fmt, clippy, docs
cargo test -p stream-markdown-math    # same test suite from the crate directory
```

Coverage is gated at ≥90% by `./repo test stream-markdown-math --coverage`.
Regression tests live inline in `src/lib.rs` (scanner/normalizer units) and in
`tests/math_rendering.rs` (public-API behavior, including the label injection,
bitmap budget, and bracket/typography cases).
