<!-- Synthetic benchmark corpus for StreamMarkdown. No real user data. -->
<!-- Generated once and pinned; changes require a baseline refresh. -->

# Streaming a build log into a chat reply

The assistant is writing its answer token by token. Each append is 20 to 40
bytes, the client re-parses the accumulated text on every step, and everything
a previous append already settled must keep its identity.

The first closed fence is a short Rust helper:

```rust
fn retry_delay(attempt: u32) -> u64 {
    let base = 250u64;
    base.saturating_mul(1u64 << attempt.min(6))
}
```

Inline math like $d_n = 2^n \cdot 250$ and $n \le 6$ stays outside the fence.
A second, longer fence follows after a short paragraph that explains the
backoff table:

```python
def backoff(attempt: int, base_ms: int = 250) -> int:
    """Exponential backoff capped at 16x the base delay."""
    return base_ms * min(2 ** attempt, 16)


def schedule(attempts: int) -> list[int]:
    return [backoff(attempt) for attempt in range(attempts)]
```

The renderer only re-highlights fences that are already closed; the open tail
is re-highlighted on every append because its content hash changes. That is the
whole point of the bounded LRU: closed blocks cost nothing after their first
closure, while the growing block costs one small parse. Per append the cost is
$O(1)$ amortised, and a single frame re-parses at most $O(n)$ bytes.

A display formula summarizes the schedule:

$$\text{delay}_n = 250 \cdot 2^{\min(n, 4)}\,\mathrm{ms}$$

Now the assistant starts a shell transcript. This fence is deliberately left
open at the end of the fixture, so a streaming re-parse marks it
`is_closed = false` and the growing tail exercises the incremental path; the
client renders it as a live block with a caret and a copy button disabled until
the closing fence arrives. The remaining appends keep feeding lines into this
block:

Session note 00. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 01. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 02. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 03. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 04. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 05. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 06. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 07. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 08. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 09. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

Session note 10. The renderer throttles re-parses to roughly thirty frames per second while streaming, so a burst of tiny appends collapses into one parse; the final document skips the throttle and becomes visible at once. Every intermediate prefix is a legal document, which is what lets a partial fence, a half-written table row or an unterminated formula degrade to plain text instead of an error.

```bash
$ stream-markdown bench --corpus streaming_session_8kb
corpus: streaming_session_8kb.md (streamed as 200 appends)
steps: 200, append size: 20-40 bytes
cache: 256 entries, closed-fence hit rate 100%
step 001  parse  0.01 ms  cache hit
step 002  parse  0.02 ms  cache hit
step 003  parse  0.03 ms  cache hit
step 004  parse  0.04 ms  cache hit
step 005  parse  0.05 ms  cache hit
step 006  parse  0.06 ms  cache hit
step 007  parse  0.07 ms  cache hit
step 008  parse  0.08 ms  cache hit
step 009  parse  0.09 ms  cache hit
step 010  parse  0.01 ms  cache hit
step 011  parse  0.02 ms  cache hit
step 012  parse  0.03 ms  cache hit
step 013  parse  0.04 ms  cache hit
step 014  parse  0.05 ms  cache hit
step 015  parse  0.06 ms  cache hit
step 016  parse  0.07 ms  cache hit
step 017  parse  0.08 ms  cache hit
step 018  parse  0.09 ms  cache hit
step 019  parse  0.01 ms  cache hit
step 020  parse  0.02 ms  cache hit
step 021  parse  0.03 ms  cache hit
step 022  parse  0.04 ms  cache hit
step 023  parse  0.05 ms  cache hit
step 024  parse  0.06 ms  cache hit
step 025  parse  0.07 ms  cache hit
