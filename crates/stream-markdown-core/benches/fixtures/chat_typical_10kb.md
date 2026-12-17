<!-- Synthetic benchmark corpus for StreamMarkdown. No real user data. -->
<!-- Generated once and pinned; changes require a baseline refresh. -->

# Shipping a streaming markdown renderer in four weeks

This is the kind of long-form technical answer a chat assistant produces: a
short plan, a couple of tables, three languages of sample code, and enough
inline math to exercise the parser without turning the reply into a paper.

The rendering budget comes from a simple observation: if a token append is
`O(1)` amortised and a full re-parse is fast enough, the client can re-parse the
whole accumulated document on every frame and stay inside $16\,\mathrm{ms}$.
The interesting question is not the parser throughput but the constant factor
of re-highlighting code blocks, which is why the engine keeps a bounded LRU
keyed by `(language, code_hash)`.

## Architecture at a glance

1. **Transport** - a websocket carries `LiveDelta` frames with byte offsets.
   - Frames are coalesced at roughly 30 Hz before they reach the UI.
   - Out-of-order frames are dropped, not buffered; the server resends on resume.
2. **Kernel** - a pure Rust crate turns Markdown into a flat arena IR.
   - Containers reference children by `u32` arena indices.
   - Highlight spans are UTF-8 byte offsets in 19 semantic classes.
     - Renderers map them to UTF-16 on Android and to `AttributedString` on iOS.
3. **Renderer** - SwiftUI and Compose components own layout, folding, selection
   and accessibility. They never parse Markdown themselves.

The end-to-end latency a user can feel is dominated by layout, not parsing:
for a 10 KB reply the kernel spends well under a millisecond, while SwiftUI
re-measures text in the low single-digit milliseconds.

| Stage | Budget | Typical | Notes |
| --- | ---: | ---: | --- |
| Parse (cold) | 3.0 ms | 0.6 ms | includes three code blocks |
| Highlight (cached) | 0.2 ms | 0.02 ms | LRU hit for closed fences |
| Layout (iOS) | 8.0 ms | 4.1 ms | `Text` measurement dominates |
| Layout (Android) | 8.0 ms | 5.3 ms | Compose text layout |

## Backend: the hot path

```rust
use std::collections::BTreeMap;
use std::sync::Arc;

/// One parsed block; containers reference children by arena index.
pub struct Block {
    pub stable_id: u64,
    pub kind: BlockKind,
}

pub enum BlockKind {
    Paragraph(Vec<InlineSpan>),
    Code { language: Option<String>, content: String, spans: Vec<Span> },
    Math { latex: String, is_closed: bool },
}

pub struct Stats {
    pub blocks: usize,
    pub spans: usize,
}

/// Rebuild the document from scratch; cheap enough to call per frame.
pub fn parse_document(source: &str, cache: &Arc<Cache>) -> Stats {
    let mut blocks = Vec::new();
    let mut spans = 0usize;
    let mut totals: BTreeMap<u64, usize> = BTreeMap::new();
    for (index, line) in source.lines().enumerate() {
        let stable_id = stable_id(index, line);
        // 事件 index：保留已确认的顺序 🚀
        totals.entry(stable_id).or_insert(index);
        let highlighted = cache.lookup("rust", line);
        spans += highlighted.len();
        blocks.push(Block { stable_id, kind: BlockKind::Code {
            language: Some("rust".to_string()),
            content: line.to_string(),
            spans: highlighted,
        }});
    }
    Stats { blocks: blocks.len(), spans }
}
```

A display formula can appear between paragraphs:

$$
T_{\text{frame}} = T_{\text{parse}} + T_{\text{layout}} + T_{\text{compose}} \le 16\,\mathrm{ms}
$$

## iOS client: SwiftUI rendering

```swift
import SwiftUI

struct StreamMarkdownView: View {
    let text: String
    var isStreaming = false
    @ScaledMetric(relativeTo: .body) private var bodySize: CGFloat = 17
    @State private var document: MarkdownDocument?

    var body: some View {
        Group {
            if let document {
                MarkdownArenaView(document: document, bodySize: bodySize)
            } else {
                Color.clear.frame(height: 0)
            }
        }
        .task(id: text) { await reparse() }
    }

    @MainActor
    private func reparse() async {
        if isStreaming {
            try? await Task.sleep(nanoseconds: 33_000_000)
        }
        let options = MarkdownParseOptions(streaming: isStreaming)
        document = await Task.detached(priority: .userInitiated) {
            StreamMarkdownEngine.parse(text, options: options)
        }.value
    }
}
```

Inline math such as $\alpha + \beta = \gamma$ and code like `engine.parse(text)`
share the same flat inline span array, so a paragraph can mix **bold**, *emphasis*,
`code`, $e^{i\pi} + 1 = 0$ and a [link](https://example.com/spec "spec") without
nesting the IR.

## Android client: Compose

```kotlin
@Composable
fun StreamMarkdown(
    text: String,
    isStreaming: Boolean = false,
    config: StreamMarkdownConfig = StreamMarkdownConfig(),
) {
    val parser = LocalMarkdownParser.current
    var document by remember { mutableStateOf<MarkdownDocument?>(null) }
    LaunchedEffect(text, isStreaming) {
        document = withContext(Dispatchers.Default) {
            parser.parse(text, streaming = isStreaming)
        }
    }
    document?.let { MarkdownArena(document, config, Modifier.fillMaxWidth()) }
}

// Highlight spans arrive as UTF-8 byte offsets and are mapped to UTF-16 indices.
fun mapSpans(code: String, spans: List<HighlightSpan>): List<IntRange> =
    HighlightSpanMapper(code).map(spans)
```

| Component | Owns | Must not own |
| --- | --- | --- |
| Rust kernel | parsing, highlighting | layout, colours, copy |
| iOS `StreamMarkdown` | SwiftUI views | business state |
| Android `:stream-markdown-compose` | Compose views | FFI, parsing |

## Operational notes

The cache is deliberately small. A long streaming session only ever re-reads
the fences that are fully closed, and a 256-entry LRU covers a very long answer
(the worst realistic case is a few dozen closed fences). Every entry is keyed
by the canonical language id and a 64-bit code hash, so aliases such as `rs`
and `RUST` share one entry.

When a fence exceeds `max_highlight_bytes` the kernel returns no spans at all:
colouring a 40 KB code block costs more than the frame budget the host is
trying to protect, and a monospaced fallback renders instantly. The threshold
is $32768$ bytes today, which is comfortably above the p99 fence size in real
conversations.

Backpressure is handled at the transport layer. The client never queues
unbounded deltas; it keeps the latest complete snapshot and lets the server
resend the tail after a reconnect. That makes the renderer's worst case a
single large re-parse rather than a backlog of stale frames, and the expected
cache hit probability $1 - (1 - p)^k$ stays close to one for the handful of
closed fences in a normal reply.

## Checklist

- [x] Kernel parses CommonMark + GFM in one pass
- [x] Highlight spans stay in UTF-8 byte offsets
- [x] Streaming tail marked with `is_closed = false`
- [ ] Add a per-language throughput report to CI
- [ ] Compare iOS and Android frame times on a 200-message conversation

Finally, a few formulas used throughout the design notes: $O(n \log n)$ sorting,
$\sum_{i=1}^{n} i = n(n+1)/2$, $\frac{\partial L}{\partial w}$, and
$\sqrt{x^2 + y^2}$. Together with the three display formulas above they keep the
math path exercised on every end-to-end render.

## Appendix: extended operational notes

Runbook note 00. The streaming client keeps a single snapshot and drops stale deltas instead of buffering them; the server resends the tail after a reconnect, so a long outage costs one re-parse and never a backlog. Rollouts compare the new baseline against the previous json report and fail the build when a critical scenario regresses by more than twenty percent or when a closed fence misses the highlight cache.

Runbook note 01. The streaming client keeps a single snapshot and drops stale deltas instead of buffering them; the server resends the tail after a reconnect, so a long outage costs one re-parse and never a backlog. Rollouts compare the new baseline against the previous json report and fail the build when a critical scenario regresses by more than twenty percent or when a closed fence misses the highlight cache.

Runbook note 02. The streaming client keeps a single snapshot and drops stale deltas instead of buffering them; the server resends the tail after a reconnect, so a long outage costs one re-parse and never a backlog. Rollouts compare the new baseline against the previous json report and fail the build when a critical scenario regresses by more than twenty percent or when a closed fence misses the highlight cache.

Runbook note 03. The streaming client keeps a single snapshot and drops stale deltas instead of buffering them; the server resends the tail after a reconnect, so a long outage costs one re-parse and never a backlog. Rollouts compare the new baseline against the previous json report and fail the build when a critical scenario regresses by more than twenty percent or when a closed fence misses the highlight cache.

Runbook note 04. The streaming client keeps a single snapshot and drops stale deltas instead of buffering them; the server resends the tail after a reconnect, so a long outage costs one re-parse and never a backlog. Rollouts compare the new baseline against the previous json report and fail the build when a critical scenario regresses by more than twenty percent or when a closed fence misses the highlight cache.

Runbook note 05. The streaming client keeps a single snapshot and drops stale deltas instead of buffering them; the server resends the tail after a reconnect, so a long outage costs one re-parse and never a backlog. Rollouts compare the new baseline against the previous json report and fail the build when a critical scenario regresses by more than twenty percent or when a closed fence misses the highlight cache.

Runbook note 06. The streaming client keeps a single snapshot and drops stale deltas instead of buffering them; the server resends the tail after a reconnect, so a long outage costs one re-parse and never a backlog. Rollouts compare the new baseline against the previous json report and fail the build when a critical scenario regresses by more than twenty percent or when a closed fence misses the highlight cache.

