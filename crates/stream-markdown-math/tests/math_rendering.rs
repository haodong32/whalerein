//! Public-API regression tests for the LaTeX math renderer.
//!
//! These cases cover malformed input (the public contract is to return `None`
//! without crashing), standard LaTeX constructs that MiTeX lowers to Typst
//! handlers, and Typst symbol names that changed after the MiTeX 0.2.4 spec.

use stream_markdown_math::{render_math, MathRenderOptions, RenderedMath};

fn inline(latex: &str) -> RenderedMath {
    render_math(
        latex,
        MathRenderOptions {
            display_mode: false,
            ..MathRenderOptions::default()
        },
    )
    .unwrap_or_else(|| panic!("expected inline formula to render: {latex}"))
}

fn display(latex: &str) -> RenderedMath {
    render_math(
        latex,
        MathRenderOptions {
            display_mode: true,
            ..MathRenderOptions::default()
        },
    )
    .unwrap_or_else(|| panic!("expected display formula to render: {latex}"))
}

fn assert_has_ink(rendered: &RenderedMath, latex: &str) {
    assert!(rendered.width_px > 0, "{latex}: width");
    assert!(rendered.height_px > 0, "{latex}: height");
    assert_eq!(
        rendered.rgba.len(),
        (rendered.width_px * rendered.height_px * 4) as usize,
        "{latex}: rgba buffer size"
    );
    assert!(
        rendered.rgba.chunks_exact(4).any(|px| px[3] > 0),
        "{latex}: expected visible pixels"
    );
}

#[test]
fn malformed_commands_degrade_to_none_without_panicking() {
    // Each of these reaches a panicking `expect`/slice in MiTeX 0.2.4.
    let malformed = [
        r"\label",
        r"\label*",
        r"\label[]",
        r"\label ",
        r"\includegraphics",
        r"\includegraphics[width=1cm]",
        r"\includegraphics[width=1cm) #let x = 1 //]{a}",
        r"\begin{tabular}",
        r"\begin {tabular}",
        r"\begin{figure}\caption\end{figure}",
        r"\begin{}",
    ];
    for latex in malformed {
        assert!(
            render_math(latex, MathRenderOptions::default()).is_none(),
            "expected malformed input to degrade to None: {latex:?}"
        );
    }
}

#[test]
fn text_and_font_commands_render_visible_output() {
    let hello = inline(r"\text{hello}");
    let hello_world = inline(r"\text{hello world}");
    assert_has_ink(&hello, r"\text{hello}");
    assert_has_ink(&hello_world, r"\text{hello world}");
    assert!(
        hello_world.width_px > hello.width_px,
        "expected spaces in \\text to be preserved: {} vs {}",
        hello_world.width_px,
        hello.width_px
    );

    for latex in [
        r"\text{a#b}",
        r"\text{http://x}",
        r"\text{100\%}",
        r"\text{if $a \oplus b$}",
        r"\mathbf{v}",
        r"\bf v",
        r"\it v",
        r"\rm v",
        r"\sf v",
        r"\tt v",
        r"\cal L",
        r"\frak g",
    ] {
        let rendered = inline(latex);
        assert_has_ink(&rendered, latex);
    }
}

#[test]
fn renamed_typst_symbols_render() {
    // MiTeX 0.2.4's spec emits pre-Typst-0.15 symbol paths; they must still
    // resolve to their current Typst equivalents.
    for latex in [
        r"\partial f / \partial x",
        r"\nabla \cdot \mathbf{E}",
        r"a \oplus b",
        r"a \otimes b",
        r"a \odot b",
        r"a \ominus b",
        r"a \oplus b \oplus c",
        r"\bigoplus_i A_i",
        r"\bigodot_i A_i",
        r"\bigotimes_i A_i",
        r"A \cap B",
        r"\bigcap_i A_i",
        r"\bigcup_i A_i",
        r"\langle x \rangle",
        r"\llbracket x \rrbracket",
        r"\hbar",
        r"\mho",
        r"\dashleftarrow",
        r"\dashrightarrow",
        r"\circledast",
        r"\circledcirc",
        r"\circleddash",
    ] {
        let rendered = inline(latex);
        assert_has_ink(&rendered, latex);
    }
}

#[test]
fn aligned_and_matrix_environments_render_all_rows() {
    let single_row = display("a=b");
    let aligned = display(r"\begin{aligned}a&=b\\c&=d\end{aligned}");
    assert_has_ink(&aligned, "aligned");
    assert!(
        aligned.height_px * 2 > single_row.height_px * 3,
        "expected aligned environment to stack both rows: aligned={} single={}",
        aligned.height_px,
        single_row.height_px
    );

    for latex in [
        r"\begin{align}a&=b\\c&=d\end{align}",
        r"\begin{align*}a&=b\\c&=d\end{align*}",
        r"\begin{alignedat}{2}a&=b&c&=d\end{alignedat}",
        r"\begin{equation}x\label{eq:1}\end{equation}",
        r"\begin{gather}a\\b\end{gather}",
        r"\begin{gathered}a\\b\end{gathered}",
        r"\begin{split}a&=b\\&=c\end{split}",
    ] {
        let rendered = display(latex);
        assert_has_ink(&rendered, latex);
    }

    let one_cell = display(r"\begin{pmatrix}a\end{pmatrix}");
    let matrix = display(r"\begin{pmatrix}a&b\\c&d\end{pmatrix}");
    assert_has_ink(&matrix, "pmatrix");
    assert!(
        matrix.height_px > one_cell.height_px,
        "expected pmatrix to keep both rows: matrix={} one={}",
        matrix.height_px,
        one_cell.height_px
    );
    assert!(
        matrix.width_px > one_cell.width_px,
        "expected pmatrix to keep both columns: matrix={} one={}",
        matrix.width_px,
        one_cell.width_px
    );

    for latex in [
        r"\begin{matrix}a&b\\c&d\end{matrix}",
        r"\begin{bmatrix}a&b\\c&d\end{bmatrix}",
        r"\begin{Bmatrix}a&b\\c&d\end{Bmatrix}",
        r"\begin{vmatrix}a&b\\c&d\end{vmatrix}",
        r"\begin{Vmatrix}a&b\\c&d\end{Vmatrix}",
        r"\begin{smallmatrix}a&b\\c&d\end{smallmatrix}",
        r"\begin{cases}x&y\\z&w\end{cases}",
        r"\begin{rcases}x&y\\z&w\end{rcases}",
        r"\begin{array}{cc}a&b\\c&d\end{array}",
        r"\begin{subarray}{c}a\\b\end{subarray}",
    ] {
        let rendered = display(latex);
        assert_has_ink(&rendered, latex);
    }
}

#[test]
fn operators_scripts_and_accents_render() {
    for latex in [
        r"\operatorname{rank} A",
        r"\operatorname*{argmax}_{x} f(x)",
        r"\dfrac{1}{2} + \tfrac{1}{2}",
        r"\binom{n}{k}",
        r"\overbrace{a+b}^{n}",
        r"\underbrace{a+b}_{n}",
        r"\overbracket{a+b}^{n}",
        r"\underbracket{a+b}_{n}",
        r"\Bigl( \frac{a}{b} \Bigr)",
        r"\bigl(x\bigr)",
        r"\Big(x\Big)",
        r"\bigg(x\bigg)",
        r"\Bigg(x\Bigg)",
        r"\color{red}{x}",
        r"\textcolor{blue}{x}",
        r"\colorbox{yellow}{x}",
        r"\boxed{x}",
        r"\overset{a}{b}",
        r"\underset{a}{b}",
        r"\stackrel{a}{b}",
        r"\substack{a\\b}",
        r"\fbox{x}",
        r"\hbox{ab}",
        r"\pmod{n}",
        r"x \tag{1}",
        r"a\!b",
        r"a\quad b",
        r"a\qquad b",
        r"\left(a\middle|b\right)",
        r"\not= \not\in",
        r"\sqrt[3]{x}",
        r"\sqrt{x}",
        r"\vec{v}",
        r"\hat{x}",
        r"\bar{x}",
        r"\overline{AB}",
        r"\mathbb{R}",
        r"\mathcal{L}",
        r"\mathfrak{g}",
        r"\mathsf{A}",
        r"\mathtt{A}",
        r"\boldsymbol{\alpha}",
        r"\arcsin x",
        r"\arctg x",
        r"\bcancel{x}",
        r"\xcancel{x}",
        r"\sout{x}",
        r"\lim_{n\to\infty} a_n",
        r"\sum_{i=1}^{n} i",
        r"\int_0^1 x^2 \, dx",
        r"\prod_{k=1}^n k",
        r"\varGamma",
        r"\argmax f",
        r"\thickapprox",
        r"\xrightarrow{f}",
        r"\overgroup{AB}",
        r"\underbar{x}",
        r"\mathring{x}",
        r"\mathbin{+}",
        r"\braket{a}",
        r"\Braket{a}",
        r"\Bra{a}",
        r"\Ket{a}",
        r"\set{x}",
    ] {
        let rendered = inline(latex);
        assert_has_ink(&rendered, latex);
    }

    // \phantom occupies the same space as its argument but draws nothing.
    let phantom = inline(r"\phantom{x}");
    assert!(phantom.width_px > 0, "phantom width");
    assert!(phantom.height_px > 0, "phantom height");
    assert!(
        phantom.rgba.chunks_exact(4).all(|px| px[3] == 0),
        "expected \\phantom to draw no pixels"
    );
}

#[test]
fn iftypst_raw_typst_program_is_rejected() {
    // `\iftypst` emits raw Typst code from the LaTeX input. Left enabled, a
    // short formula can execute loops that stall the renderer or allocate huge
    // images. It is not part of the LaTeX math surface.
    for latex in [
        r"\iftypst #for i in range(1000) [#i] \fi",
        r"\iftypst #set page(width: 1cm) \fi x",
        r"\newcommand{\foo}{\iftypst #for i in range(1000) [#i] \fi} \foo",
    ] {
        assert!(
            render_math(latex, MathRenderOptions::default()).is_none(),
            "expected raw Typst escape hatch to be rejected: {latex:?}"
        );
    }
}

#[test]
fn text_content_escapes_typst_label_syntax() {
    // Typst parses `<name>` in content blocks as a label: unescaped, it is
    // silently dropped (or fails with "unclosed label"). Text from `\text`
    // must render literally.
    let plain = inline(r"\text{x}");
    for latex in [
        r"\text{<x>}",
        r"\text{a <x> b}",
        r"\text{<eq:1>}",
        r"\text{<x y>}",
        r"\text{a <= b}",
    ] {
        let rendered = inline(latex);
        assert_has_ink(&rendered, latex);
        assert!(
            rendered.width_px > plain.width_px,
            "{latex}: expected rendered text, got width {}",
            rendered.width_px
        );
    }
}

#[test]
fn includegraphics_is_rejected_without_panicking() {
    // The in-memory world has no files, so images can never render; rejecting
    // the command also closes the unescaped string interpolation path in
    // MiTeX's `#image("...")` lowering.
    for latex in [
        r"\includegraphics{a}",
        r#"\includegraphics{a"b}"#,
        r#"\includegraphics{a") $) #for i in range(1000) [#i] //}"#,
    ] {
        assert!(
            render_math(latex, MathRenderOptions::default()).is_none(),
            "expected \\includegraphics to be rejected: {latex:?}"
        );
    }
}

#[test]
fn label_content_cannot_inject_raw_typst() {
    // MiTeX 0.2.4 lowers `\label{...}` in text mode to a raw `<label>` markup
    // sequence, so its body becomes executable Typst. Any label whose body is
    // not a plain identifier must be refused before conversion.
    for latex in [
        r"\text{\label{x> #for i in range(10) [#i] <y}}",
        r"\text{\label{#set page(width: 100cm)}}",
        r"\text{\label{<x>}}",
        r"\text{a \label{x>y} b}",
    ] {
        assert!(
            render_math(latex, MathRenderOptions::default()).is_none(),
            "expected injected label content to be rejected: {latex:?}"
        );
    }
}

#[test]
fn label_million_iteration_payload_is_rejected_without_hanging() {
    // Exact DoS payload from the review: if the label body is lowered to
    // Typst, the loop executes during layout. The command scanner must reject
    // it before MiTeX or Typst ever see it.
    const PAYLOAD: &str = r"\text{\label{x> #for i in range(1000000) [#i] <y}}";
    let started = std::time::Instant::now();
    assert!(
        render_math(PAYLOAD, MathRenderOptions::default()).is_none(),
        "expected the million-iteration label payload to be rejected"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "rejection took {:?}; the payload must be refused before conversion",
        started.elapsed()
    );
}

#[test]
fn benign_labels_are_dropped_without_changing_rendering() {
    // Labels only exist for numbering/anchors in full LaTeX documents; the
    // renderer has no cross-reference machinery, so they must be dropped
    // instead of executed or emitted as Typst labels.
    let plain = inline(r"x+y");
    let labelled = inline(r"x\label{eq:sum}+y");
    assert_has_ink(&labelled, r"x\label{eq:sum}+y");
    assert_eq!(
        (plain.width_px, plain.height_px),
        (labelled.width_px, labelled.height_px),
        "labels must not change the rendered layout"
    );

    let labelled_text = inline(r"\text{see \label{eq:foo} here}");
    assert_has_ink(&labelled_text, "labelled text");

    let labelled_equation = display(r"\begin{equation}x\label{eq:1}\end{equation}");
    assert_has_ink(&labelled_equation, "labelled equation");
}

#[test]
fn non_finite_and_non_positive_scale_is_rejected() {
    for scale in [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        0.0,
        -0.0,
        -1.0,
        -4.0,
    ] {
        let options = MathRenderOptions {
            scale,
            ..MathRenderOptions::default()
        };
        assert!(
            render_math("a+b", options).is_none(),
            "expected scale {scale:?} to be rejected"
        );
    }
}

#[test]
fn oversized_bitmap_is_rejected_before_allocation() {
    // 96 pt at 4x density turns `\qquad` padding into a bitmap tens of
    // thousands of pixels wide. It must be refused before rasterization; a
    // normal formula at the same size must keep rendering.
    let oversized = format!("x{}", r"\qquad".repeat(64));
    assert!(
        render_math(
            &oversized,
            MathRenderOptions {
                font_size_pt: 96.0,
                scale: 4.0,
                display_mode: true,
                ..MathRenderOptions::default()
            },
        )
        .is_none(),
        "expected an oversized bitmap to be rejected"
    );

    let normal = render_math(
        "a+b",
        MathRenderOptions {
            font_size_pt: 96.0,
            scale: 4.0,
            display_mode: true,
            ..MathRenderOptions::default()
        },
    )
    .expect("expected a normally sized bitmap to render");
    assert_has_ink(&normal, "large font formula");
}

#[test]
fn bracketed_formulas_stay_in_math_mode() {
    // MiTeX escapes math-mode brackets to `\[`/`\]`; normalize_typst_compat
    // must not mistake them for Typst content blocks, which would suspend
    // symbol rewriting and escape math shorthands.
    let plain = inline(r"a \oplus b");
    for latex in [r"[a \oplus b]", r"[0, 1) \oplus x", r"[a \le b]"] {
        let rendered = inline(latex);
        assert_has_ink(&rendered, latex);
    }
    assert!(
        inline(r"[a \oplus b]").width_px > plain.width_px,
        "expected rendered brackets to widen the formula"
    );
    assert!(
        inline(r"[a \le b]").width_px > inline(r"a \le b").width_px,
        "expected rendered brackets to widen the formula"
    );
}
