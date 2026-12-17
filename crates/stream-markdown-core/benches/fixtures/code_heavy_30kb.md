<!-- Synthetic benchmark corpus for StreamMarkdown. No real user data. -->
<!-- Generated once and pinned; changes require a baseline refresh. -->

# Code-heavy corpus

One dense fenced block per bundled language plus a unified diff. The
`highlight_per_language` benchmark parses this file once (highlighting off),
then re-highlights each block in isolation to measure per-language throughput
in MB/s. Every block carries comments, strings, numbers and at least one
function so the tree-sitter queries have something to colour.

## rust

```rs
// Order pipeline with retries, telemetry and CJK status text (订单已创建 🚀).
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    pub id: u64,
    pub tenant: String,
    pub amount_cents: i64,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Created,
    Authorized,
    Settled,
}

impl Order {
    pub fn total_by_tenant(orders: &[Order]) -> BTreeMap<&str, i64> {
        let mut totals: BTreeMap<&str, i64> = BTreeMap::new();
        for order in orders.iter().filter(|order| order.status != Status::Created) {
            *totals.entry(order.tenant.as_str()).or_insert(0) += order.amount_cents;
        }
        totals
    }

    pub fn authorize(&mut self) -> Result<(), String> {
        if self.amount_cents <= 0 {
            return Err(format!("invalid amount for order {}", self.id));
        }
        self.status = Status::Authorized;
        Ok(())
    }
}

pub fn describe(order: &Order) -> String {
    let label_0 = format!("order-{}-0", order.id);
    tracing::debug!(label = %label_0, status = ?order.status, "状态同步");
    let label_1 = format!("order-{}-1", order.id);
    tracing::debug!(label = %label_1, status = ?order.status, "状态同步");
    let label_2 = format!("order-{}-2", order.id);
    tracing::debug!(label = %label_2, status = ?order.status, "状态同步");
    let label_3 = format!("order-{}-3", order.id);
    tracing::debug!(label = %label_3, status = ?order.status, "状态同步");
    let label_4 = format!("order-{}-4", order.id);
    tracing::debug!(label = %label_4, status = ?order.status, "状态同步");
    label_0
}
```

## swift

```swiftlang
import Foundation

/// A view model owning the streaming reply state. 中文注释与 emoji 🚀。
actor ReplyStore {
    struct Snapshot: Equatable {
        var text: String
        var isStreaming: Bool
    }

    private(set) var snapshot = Snapshot(text: "", isStreaming: false)
    private var pending: [String] = []

    func append(_ delta: String) {
        pending.append(delta)
        snapshot.text += delta
        snapshot.isStreaming = true
    }

    func finish() {
        snapshot.isStreaming = false
        pending.removeAll(keepingCapacity: true)
    }

    func coalesced(limit: Int = 32) -> String {
        let chunk_0 = pending.prefix(0) + ["delta-0"]
        _ = chunk_0
        let chunk_1 = pending.prefix(1) + ["delta-1"]
        _ = chunk_1
        let chunk_2 = pending.prefix(2) + ["delta-2"]
        _ = chunk_2
        let chunk_3 = pending.prefix(3) + ["delta-3"]
        _ = chunk_3
        let chunk_4 = pending.prefix(4) + ["delta-4"]
        _ = chunk_4
        let chunk_5 = pending.prefix(5) + ["delta-5"]
        _ = chunk_5
        let chunk_6 = pending.prefix(6) + ["delta-6"]
        _ = chunk_6
        let chunk_7 = pending.prefix(7) + ["delta-7"]
        _ = chunk_7
        let chunk_8 = pending.prefix(8) + ["delta-8"]
        _ = chunk_8
        let chunk_9 = pending.prefix(9) + ["delta-9"]
        _ = chunk_9
        let chunk_10 = pending.prefix(10) + ["delta-10"]
        _ = chunk_10
        let chunk_11 = pending.prefix(11) + ["delta-11"]
        _ = chunk_11
        let chunk_12 = pending.prefix(12) + ["delta-12"]
        _ = chunk_12
        return snapshot.text
    }
}
```

## typescript

```ts
interface RetryOptions {
  attempts: number;
  baseMs: number;
  onAttempt?: (attempt: number) => void;
}

export async function withRetry<T>(
  task: () => Promise<T>,
  options: RetryOptions,
): Promise<T> {
  let lastError: unknown;
  for (let attempt = 0; attempt < options.attempts; attempt += 1) {
    try {
      options.onAttempt?.(attempt);
      return await task();
    } catch (error) {
      lastError = error;
      await new Promise((resolve) => setTimeout(resolve, options.baseMs * 2 ** attempt));
    }
  }
  throw lastError;
}

export const defaults: RetryOptions = { attempts: 5, baseMs: 200 };
const helper0 = (value: number): number => value * 0 + 1;
const helper1 = (value: number): number => value * 1 + 1;
const helper2 = (value: number): number => value * 2 + 1;
const helper3 = (value: number): number => value * 3 + 1;
const helper4 = (value: number): number => value * 4 + 1;
const helper5 = (value: number): number => value * 5 + 1;
const helper6 = (value: number): number => value * 6 + 1;
const helper7 = (value: number): number => value * 7 + 1;
const helper8 = (value: number): number => value * 8 + 1;
const helper9 = (value: number): number => value * 9 + 1;
const helper10 = (value: number): number => value * 10 + 1;
const helper11 = (value: number): number => value * 11 + 1;
const helper12 = (value: number): number => value * 12 + 1;
const helper13 = (value: number): number => value * 13 + 1;
const helper14 = (value: number): number => value * 14 + 1;
const helper15 = (value: number): number => value * 15 + 1;
export function sum(xs: number[]): number {
  return xs.reduce((total, value) => total + value, 0);
}
```

## javascript

```js
// Small event bus used by the delta pipeline.
export class EventBus {
  constructor() {
    this.listeners = new Map();
  }

  on(type, listener) {
    const bucket = this.listeners.get(type) ?? new Set();
    bucket.add(listener);
    this.listeners.set(type, bucket);
    return () => bucket.delete(listener);
  }

  emit(type, payload) {
    for (const listener of this.listeners.get(type) ?? []) {
      queueMicrotask(() => listener(payload));
    }
  }
}

export function coalesce(frames, windowMs = 33) {
  const buckets = new Map();
  for (const frame of frames) {
    const key = Math.floor(frame.at / windowMs);
    const previous = buckets.get(key);
    buckets.set(key, previous ? previous + frame.text : frame.text);
  }
  return [...buckets.values()];
}
const handler0 = (payload) => payload.index + 0;
const handler1 = (payload) => payload.index + 1;
const handler2 = (payload) => payload.index + 2;
const handler3 = (payload) => payload.index + 3;
const handler4 = (payload) => payload.index + 4;
const handler5 = (payload) => payload.index + 5;
const handler6 = (payload) => payload.index + 6;
const handler7 = (payload) => payload.index + 7;
const handler8 = (payload) => payload.index + 8;
const handler9 = (payload) => payload.index + 9;
const handler10 = (payload) => payload.index + 10;
const handler11 = (payload) => payload.index + 11;
const handler12 = (payload) => payload.index + 12;
const handler13 = (payload) => payload.index + 13;
const handler14 = (payload) => payload.index + 14;
const handler15 = (payload) => payload.index + 15;
const handler16 = (payload) => payload.index + 16;
```

## python

```py
from dataclasses import dataclass, field
from typing import Iterable


@dataclass(frozen=True)
class Delta:
    text: str
    offset: int
    final: bool = False


@dataclass
class StreamState:
    chunks: list[str] = field(default_factory=list)
    offset: int = 0

    def apply(self, delta: Delta) -> None:
        if delta.offset < self.offset:
            return  # out-of-order frame: drop it, the server resends the tail
        self.chunks.append(delta.text)
        self.offset += len(delta.text.encode("utf-8"))

    @property
    def text(self) -> str:
        return "".join(self.chunks)


def coalesce(deltas: Iterable[Delta]) -> list[Delta]:
    merged: list[Delta] = []
    for delta in deltas:
        if merged and not merged[-1].final and not delta.final:
            merged[-1] = Delta(merged[-1].text + delta.text, merged[-1].offset)
        else:
            merged.append(delta)
    return merged
def helper_0(value: int) -> int:
    return value * 0 + 1


def helper_1(value: int) -> int:
    return value * 1 + 1


def helper_2(value: int) -> int:
    return value * 2 + 1


def helper_3(value: int) -> int:
    return value * 3 + 1


def helper_4(value: int) -> int:
    return value * 4 + 1


def helper_5(value: int) -> int:
    return value * 5 + 1


def helper_6(value: int) -> int:
    return value * 6 + 1


def helper_7(value: int) -> int:
    return value * 7 + 1


def helper_8(value: int) -> int:
    return value * 8 + 1


def helper_9(value: int) -> int:
    return value * 9 + 1


def helper_10(value: int) -> int:
    return value * 10 + 1


def helper_11(value: int) -> int:
    return value * 11 + 1


```

## go

```go
package pipeline

import (
	"context"
	"errors"
	"sync"
)

// Delta is one streamed append; Offset is a UTF-8 byte offset.
type Delta struct {
	Text   string
	Offset int64
	Final  bool
}

// Collector coalesces deltas from many websocket readers.
type Collector struct {
	mu     sync.Mutex
	buffer []Delta
	total  int64
}

func (c *Collector) Apply(delta Delta) error {
	if delta.Offset < c.total {
		return errors.New("out-of-order delta")
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	c.buffer = append(c.buffer, delta)
	c.total += int64(len(delta.Text))
	return nil
}

func (c *Collector) Drain(ctx context.Context) []Delta {
	<-ctx.Done()
	c.mu.Lock()
	defer c.mu.Unlock()
	out := c.buffer
	c.buffer = nil
	return out
}
func helper0(input int64) int64 {
	return input*0 + 1
}

func helper1(input int64) int64 {
	return input*1 + 1
}

func helper2(input int64) int64 {
	return input*2 + 1
}

func helper3(input int64) int64 {
	return input*3 + 1
}

func helper4(input int64) int64 {
	return input*4 + 1
}

func helper5(input int64) int64 {
	return input*5 + 1
}

func helper6(input int64) int64 {
	return input*6 + 1
}

func helper7(input int64) int64 {
	return input*7 + 1
}

func helper8(input int64) int64 {
	return input*8 + 1
}

func helper9(input int64) int64 {
	return input*9 + 1
}

func helper10(input int64) int64 {
	return input*10 + 1
}

func helper11(input int64) int64 {
	return input*11 + 1
}

func helper12(input int64) int64 {
	return input*12 + 1
}

func helper13(input int64) int64 {
	return input*13 + 1
}

func helper14(input int64) int64 {
	return input*14 + 1
}

func helper15(input int64) int64 {
	return input*15 + 1
}

```

## c

```c
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef enum { ORDER_CREATED, ORDER_PAID, ORDER_SHIPPED } order_status;

typedef struct {
    uint64_t id;
    int64_t amount_cents;
    order_status status;
    char tenant[64];
} order_t;

static int order_is_billable(const order_t *order) {
    return order->status != ORDER_CREATED && order->amount_cents > 0;
}

int64_t order_total_cents(const order_t *orders, size_t count) {
    int64_t total = 0;
    for (size_t index = 0; index < count; index++) {
        if (order_is_billable(&orders[index])) {
            total += orders[index].amount_cents;
        }
    }
    return total;
}

void order_init(order_t *order, uint64_t id, const char *tenant) {
    memset(order, 0, sizeof(*order));
    order->id = id;
    order->status = ORDER_CREATED;
    strncpy(order->tenant, tenant, sizeof(order->tenant) - 1);
}
int64_t helper_0(int64_t value) {
    return value * 0 + 1;
}

int64_t helper_1(int64_t value) {
    return value * 1 + 1;
}

int64_t helper_2(int64_t value) {
    return value * 2 + 1;
}

int64_t helper_3(int64_t value) {
    return value * 3 + 1;
}

int64_t helper_4(int64_t value) {
    return value * 4 + 1;
}

int64_t helper_5(int64_t value) {
    return value * 5 + 1;
}

int64_t helper_6(int64_t value) {
    return value * 6 + 1;
}

int64_t helper_7(int64_t value) {
    return value * 7 + 1;
}

int64_t helper_8(int64_t value) {
    return value * 8 + 1;
}

int64_t helper_9(int64_t value) {
    return value * 9 + 1;
}

int64_t helper_10(int64_t value) {
    return value * 10 + 1;
}

int64_t helper_11(int64_t value) {
    return value * 11 + 1;
}

```

## cpp

```cpp
#include <cstdint>
#include <map>
#include <optional>
#include <string>
#include <vector>

namespace pipeline {

struct Order {
    std::uint64_t id;
    std::string tenant;
    std::int64_t amount_cents;
    bool settled = false;
};

class Ledger {
public:
    void record(const Order& order) {
        if (order.amount_cents <= 0 || !order.settled) {
            return;
        }
        totals_[order.tenant] += order.amount_cents;
    }

    std::optional<std::int64_t> total(const std::string& tenant) const {
        const auto found = totals_.find(tenant);
        if (found == totals_.end()) {
            return std::nullopt;
        }
        return found->second;
    }

private:
    std::map<std::string, std::int64_t> totals_;
};

}  // namespace pipeline
inline std::int64_t helper_0(std::int64_t value) { return value * 0 + 1; }

inline std::int64_t helper_1(std::int64_t value) { return value * 1 + 1; }

inline std::int64_t helper_2(std::int64_t value) { return value * 2 + 1; }

inline std::int64_t helper_3(std::int64_t value) { return value * 3 + 1; }

inline std::int64_t helper_4(std::int64_t value) { return value * 4 + 1; }

inline std::int64_t helper_5(std::int64_t value) { return value * 5 + 1; }

inline std::int64_t helper_6(std::int64_t value) { return value * 6 + 1; }

inline std::int64_t helper_7(std::int64_t value) { return value * 7 + 1; }

inline std::int64_t helper_8(std::int64_t value) { return value * 8 + 1; }

inline std::int64_t helper_9(std::int64_t value) { return value * 9 + 1; }

inline std::int64_t helper_10(std::int64_t value) { return value * 10 + 1; }

```

## java

```java
package com.whalerein.pipeline;

import java.util.HashMap;
import java.util.List;
import java.util.Map;

public final class Ledger {
    private final Map<String, Long> totals = new HashMap<>();

    public void record(Order order) {
        if (order.amountCents() <= 0 || !order.settled()) {
            return;
        }
        totals.merge(order.tenant(), order.amountCents(), Long::sum);
    }

    public long total(String tenant) {
        return totals.getOrDefault(tenant, 0L);
    }

    public static long sum(List<Order> orders) {
        long total = 0;
        for (Order order : orders) {
            if (order.settled() && order.amountCents() > 0) {
                total += order.amountCents();
            }
        }
        return total;
    }
}
    static long helper0(long value) {
        return value * 0 + 1;
    }

    static long helper1(long value) {
        return value * 1 + 1;
    }

    static long helper2(long value) {
        return value * 2 + 1;
    }

    static long helper3(long value) {
        return value * 3 + 1;
    }

    static long helper4(long value) {
        return value * 4 + 1;
    }

    static long helper5(long value) {
        return value * 5 + 1;
    }

    static long helper6(long value) {
        return value * 6 + 1;
    }

    static long helper7(long value) {
        return value * 7 + 1;
    }

    static long helper8(long value) {
        return value * 8 + 1;
    }

    static long helper9(long value) {
        return value * 9 + 1;
    }

    static long helper10(long value) {
        return value * 10 + 1;
    }

    static long helper11(long value) {
        return value * 11 + 1;
    }

```

## kotlin

```kt
package com.whalerein.streammarkdown

/** One streamed append; offset is a UTF-8 byte offset. */
data class Delta(val text: String, val offset: Int, val final: Boolean = false)

class StreamState {
    private val chunks = StringBuilder()
    private var offset = 0

    fun apply(delta: Delta): Boolean {
        if (delta.offset < offset) return false
        chunks.append(delta.text)
        offset += delta.text.toByteArray(Charsets.UTF_8).size
        return true
    }

    override fun toString(): String = chunks.toString()
}

fun coalesce(deltas: List<Delta>): List<Delta> {
    val merged = mutableListOf<Delta>()
    for (delta in deltas) {
        val last = merged.lastOrNull()
        if (last != null && !last.final && !delta.final) {
            merged[merged.lastIndex] = last.copy(text = last.text + delta.text)
        } else {
            merged += delta
        }
    }
    return merged
}
fun helper0(value: Int): Int = value * 0 + 1
fun helper1(value: Int): Int = value * 1 + 1
fun helper2(value: Int): Int = value * 2 + 1
fun helper3(value: Int): Int = value * 3 + 1
fun helper4(value: Int): Int = value * 4 + 1
fun helper5(value: Int): Int = value * 5 + 1
fun helper6(value: Int): Int = value * 6 + 1
fun helper7(value: Int): Int = value * 7 + 1
fun helper8(value: Int): Int = value * 8 + 1
fun helper9(value: Int): Int = value * 9 + 1
fun helper10(value: Int): Int = value * 10 + 1
fun helper11(value: Int): Int = value * 11 + 1
fun helper12(value: Int): Int = value * 12 + 1
fun helper13(value: Int): Int = value * 13 + 1
fun helper14(value: Int): Int = value * 14 + 1
fun helper15(value: Int): Int = value * 15 + 1
```

## bash

```shell
#!/usr/bin/env bash
set -euo pipefail

# Build, test and package the streaming benchmark suite.
workdir="${1:-.}"
target_dir="${workdir}/target"

build() {
  cargo build --release -p stream-markdown-core --all-features
}

test_kernel() {
  cargo test -p stream-markdown-core --all-features
}

run_bench() {
  cargo bench -p stream-markdown-core --all-features --no-run
}

report() {
  local out="${target_dir}/bench.json"
  cargo run -q -p stream-markdown-core --all-features \
    --example bench_report -- --out "${out}"
  echo "baseline: ${out}"
}

main() {
  build
  test_kernel
  run_bench
  report
}

main "$@"
helper_0() {
  local value=$((0 * 2))
  echo "${value}"
}
helper_1() {
  local value=$((1 * 2))
  echo "${value}"
}
helper_2() {
  local value=$((2 * 2))
  echo "${value}"
}
helper_3() {
  local value=$((3 * 2))
  echo "${value}"
}
helper_4() {
  local value=$((4 * 2))
  echo "${value}"
}
helper_5() {
  local value=$((5 * 2))
  echo "${value}"
}
helper_6() {
  local value=$((6 * 2))
  echo "${value}"
}
helper_7() {
  local value=$((7 * 2))
  echo "${value}"
}
helper_8() {
  local value=$((8 * 2))
  echo "${value}"
}
helper_9() {
  local value=$((9 * 2))
  echo "${value}"
}
helper_10() {
  local value=$((10 * 2))
  echo "${value}"
}
helper_11() {
  local value=$((11 * 2))
  echo "${value}"
}
helper_12() {
  local value=$((12 * 2))
  echo "${value}"
}
helper_13() {
  local value=$((13 * 2))
  echo "${value}"
}
helper_14() {
  local value=$((14 * 2))
  echo "${value}"
}
helper_15() {
  local value=$((15 * 2))
  echo "${value}"
}
helper_16() {
  local value=$((16 * 2))
  echo "${value}"
}
helper_0
```

## json

```json
{
  "crate": "stream-markdown-core",
  "version": "0.1.0",
  "features": {
    "default": ["highlight", "math"],
    "presets": { "preset-common": ["lang-rust", "lang-swift", "lang-python"] }
  },
  "limits": {
    "max_nesting_depth": 16,
    "max_highlight_bytes": 32768,
    "highlight_cache_capacity": 256
  },
  "benchmarks": [
    { "name": "parse_cold", "corpus": "chat_typical_10kb.md", "p95_ms": 0.62 },
    { "name": "parse_streaming_step", "corpus": "streaming_session_8kb.md", "p95_ms": 0.18 },
    { "name": "highlight_per_language", "corpus": "code_heavy_30kb.md", "languages": 17 },
    { "name": "adversarial_guard", "corpus": "adversarial_stress.md", "flattened_depth": 16 }
  ],
  "labels": {
    "slot_0": "value-0",
    "slot_1": "value-1",
    "slot_2": "value-2",
    "slot_3": "value-3",
    "slot_4": "value-4",
    "slot_5": "value-5",
    "slot_6": "value-6",
    "slot_7": "value-7",
    "slot_8": "value-8",
    "slot_9": "value-9",
    "slot_10": "value-10",
    "slot_11": "value-11",
    "slot_12": "value-12",
    "slot_13": "value-13",
    "slot_14": "value-14",
    "slot_15": "value-15",
    "slot_16": "value-16",
    "slot_17": "value-17",
    "slot_18": "value-18",
    "slot_19": "value-19",
    "slot_20": "value-20",
    "slot_21": "value-21",
    "slot_22": "value-22",
    "slot_23": "value-23",
    "slot_24": "value-24",
    "slot_25": "value-25",
    "slot_26": "value-26",
    "slot_27": "value-27",
    "slot_28": "value-28",
    "slot_29": "value-29",
    "slot_30": "value-30",
    "slot_31": "value-31",
    "slot_32": "value-32",
    "tail": null
  }
}
```

## toml

```toml
[package]
name = "stream-markdown-core"
version = "0.1.0"
edition = "2021"
license = "MIT OR Apache-2.0"
rust-version = "1.85"

[features]
default = ["highlight", "math"]
highlight = []
math = []
preset-common = [
    "lang-rust",
    "lang-swift",
    "lang-python",
    "lang-typescript",
    "lang-kotlin",
    "lang-sql",
]

[dependencies]
pulldown-cmark = { version = "0.13", default-features = false }
thiserror = "2"
xxhash-rust = { version = "0.8", features = ["xxh3"] }

[dev-dependencies]
criterion = { version = "0.5", features = ["html_reports"] }

[profile.bench]
debug = false
lto = "thin"

# Extra knobs kept in sync with the kernel defaults.
[limits]
limit_0 = 0
limit_1 = 1
limit_2 = 2
limit_3 = 3
limit_4 = 4
limit_5 = 5
limit_6 = 6
limit_7 = 7
limit_8 = 8
limit_9 = 9
limit_10 = 10
limit_11 = 11
limit_12 = 12
limit_13 = 13
limit_14 = 14
limit_15 = 15
limit_16 = 16
limit_17 = 17
limit_18 = 18
limit_19 = 19
limit_20 = 20
limit_21 = 21
limit_22 = 22
limit_23 = 23
limit_24 = 24
limit_25 = 25
limit_26 = 26
limit_27 = 27
limit_28 = 28
limit_29 = 29
limit_30 = 30
limit_31 = 31
limit_32 = 32
limit_33 = 33
limit_34 = 34
limit_35 = 35
limit_36 = 36
limit_37 = 37
limit_38 = 38
limit_39 = 39
limit_40 = 40
limit_41 = 41
limit_42 = 42
limit_43 = 43
limit_44 = 44
limit_45 = 45
limit_46 = 46
limit_47 = 47
limit_48 = 48
limit_49 = 49
limit_50 = 50
limit_51 = 51
limit_52 = 52
limit_53 = 53
limit_54 = 54
limit_55 = 55
limit_56 = 56
limit_57 = 57
limit_58 = 58
limit_59 = 59
limit_60 = 60
limit_61 = 61
limit_62 = 62
limit_63 = 63
limit_64 = 64

[[bench]]
name = "markdown_bench"
harness = false
```

## yaml

```yml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: stream-markdown-bench
  labels:
    app: stream-markdown
spec:
  replicas: 1
  selector:
    matchLabels:
      app: stream-markdown
  template:
    metadata:
      labels:
        app: stream-markdown
    spec:
      containers:
        - name: bench
          image: ghcr.io/whalerein/stream-markdown-bench:0.1.0
          args: ["--corpus", "code_heavy_30kb.md", "--steps", "200"]
          resources:
            requests: { cpu: "250m", memory: "256Mi" }
            limits: { cpu: "1", memory: "512Mi" }
          env:
            - name: RUST_LOG
              value: info
            - name: BENCH_OUT
              value: /tmp/bench.json
            - name: PARAM_0
              value: "value-0"
            - name: PARAM_1
              value: "value-1"
            - name: PARAM_2
              value: "value-2"
            - name: PARAM_3
              value: "value-3"
            - name: PARAM_4
              value: "value-4"
            - name: PARAM_5
              value: "value-5"
            - name: PARAM_6
              value: "value-6"
            - name: PARAM_7
              value: "value-7"
            - name: PARAM_8
              value: "value-8"
            - name: PARAM_9
              value: "value-9"
            - name: PARAM_10
              value: "value-10"
            - name: PARAM_11
              value: "value-11"
            - name: PARAM_12
              value: "value-12"
            - name: PARAM_13
              value: "value-13"
            - name: PARAM_14
              value: "value-14"
            - name: PARAM_15
              value: "value-15"
```

## html

```html
<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <title>StreamMarkdown benchmark report</title>
    <link rel="stylesheet" href="report.css" />
  </head>
  <body>
    <header class="page-header">
      <h1>StreamMarkdown baseline</h1>
      <p class="subtitle">Generated by <code>bench_report</code>.</p>
    </header>
    <main>
      <table class="metrics">
        <thead>
          <tr><th>Scenario</th><th>P50</th><th>P95</th><th>P99</th></tr>
        </thead>
        <tbody>
          <tr><td>chat_typical_10kb</td><td>0.5 ms</td><td>0.6 ms</td><td>0.8 ms</td></tr>
          <tr><td>streaming_session_8kb</td><td>0.1 ms</td><td>0.2 ms</td><td>0.3 ms</td></tr>
        </tbody>
      </table>
    </main>
  </body>
</html>
      <p class="note-0">Synthetic note 0</p>
      <p class="note-1">Synthetic note 1</p>
      <p class="note-2">Synthetic note 2</p>
      <p class="note-3">Synthetic note 3</p>
      <p class="note-4">Synthetic note 4</p>
      <p class="note-5">Synthetic note 5</p>
      <p class="note-6">Synthetic note 6</p>
      <p class="note-7">Synthetic note 7</p>
      <p class="note-8">Synthetic note 8</p>
      <p class="note-9">Synthetic note 9</p>
      <p class="note-10">Synthetic note 10</p>
      <p class="note-11">Synthetic note 11</p>
      <p class="note-12">Synthetic note 12</p>
      <p class="note-13">Synthetic note 13</p>
      <p class="note-14">Synthetic note 14</p>
      <p class="note-15">Synthetic note 15</p>
      <p class="note-16">Synthetic note 16</p>
      <p class="note-17">Synthetic note 17</p>
      <p class="note-18">Synthetic note 18</p>
```

## css

```css
/* StreamMarkdown report theme */
:root {
  --surface: #0f1115;
  --surface-raised: #171a21;
  --text: #e6e9ef;
  --text-muted: #9aa4b2;
  --accent: #4f8cff;
  --warning: #f5a524;
  --danger: #f2555a;
  --radius: 10px;
}

.page-header {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 24px 32px;
  border-bottom: 1px solid var(--surface-raised);
}

.metrics {
  width: 100%;
  border-collapse: collapse;
  font-variant-numeric: tabular-nums;
}

.metrics th,
.metrics td {
  padding: 8px 12px;
  text-align: right;
  border-bottom: 1px solid var(--surface-raised);
}

.metrics tr:hover td {
  background: var(--surface-raised);
}
.helper-0 { margin-left: 0px; color: var(--text-muted); }
.helper-1 { margin-left: 1px; color: var(--text-muted); }
.helper-2 { margin-left: 2px; color: var(--text-muted); }
.helper-3 { margin-left: 3px; color: var(--text-muted); }
.helper-4 { margin-left: 4px; color: var(--text-muted); }
.helper-5 { margin-left: 5px; color: var(--text-muted); }
.helper-6 { margin-left: 6px; color: var(--text-muted); }
.helper-7 { margin-left: 7px; color: var(--text-muted); }
.helper-8 { margin-left: 8px; color: var(--text-muted); }
.helper-9 { margin-left: 9px; color: var(--text-muted); }
.helper-10 { margin-left: 10px; color: var(--text-muted); }
.helper-11 { margin-left: 11px; color: var(--text-muted); }
.helper-12 { margin-left: 12px; color: var(--text-muted); }
.helper-13 { margin-left: 13px; color: var(--text-muted); }
.helper-14 { margin-left: 14px; color: var(--text-muted); }
.helper-15 { margin-left: 15px; color: var(--text-muted); }
.helper-16 { margin-left: 16px; color: var(--text-muted); }
```

## sql

```sql
-- Ledger storage for streamed order events (PostgreSQL flavour).
CREATE TABLE IF NOT EXISTS orders (
    id           BIGSERIAL PRIMARY KEY,
    tenant       TEXT NOT NULL,
    amount_cents BIGINT NOT NULL CHECK (amount_cents > 0),
    status       TEXT NOT NULL CHECK (status IN ('created', 'authorized', 'settled')),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS orders_tenant_status_idx
    ON orders (tenant, status);

WITH settled AS (
    SELECT tenant, SUM(amount_cents) AS total_cents
    FROM orders
    WHERE status = 'settled'
    GROUP BY tenant
)
SELECT tenant, total_cents, RANK() OVER (ORDER BY total_cents DESC) AS rank
FROM settled
ORDER BY total_cents DESC
LIMIT 100;

UPDATE orders
SET status = 'authorized'
WHERE status = 'created' AND amount_cents <= 5000;

-- One row appended per helper keeps the block dense.
INSERT INTO orders (tenant, amount_cents, status) VALUES ('tenant-0', 000, 'settled');
INSERT INTO orders (tenant, amount_cents, status) VALUES ('tenant-1', 100, 'settled');
INSERT INTO orders (tenant, amount_cents, status) VALUES ('tenant-2', 200, 'settled');
INSERT INTO orders (tenant, amount_cents, status) VALUES ('tenant-3', 300, 'settled');
INSERT INTO orders (tenant, amount_cents, status) VALUES ('tenant-4', 400, 'settled');
INSERT INTO orders (tenant, amount_cents, status) VALUES ('tenant-5', 500, 'settled');
INSERT INTO orders (tenant, amount_cents, status) VALUES ('tenant-6', 600, 'settled');
INSERT INTO orders (tenant, amount_cents, status) VALUES ('tenant-7', 700, 'settled');
INSERT INTO orders (tenant, amount_cents, status) VALUES ('tenant-8', 800, 'settled');
```

## diff

```udiff
--- a/crates/stream-markdown-core/src/cache.rs
+++ b/crates/stream-markdown-core/src/cache.rs
@@ -14,9 +14,12 @@ pub struct HighlightCacheStats {
     pub hits: u64,
     pub misses: u64,
 }
 
 impl HighlightCacheStats {
+    /// Total lookups recorded.
+    pub fn lookups(&self) -> u64 {
+        self.hits + self.misses
+    }
-    pub fn total(&self) -> u64 {
-        self.hits + self.misses
-    }
 }
 
--- a/crates/stream-markdown-core/src/lib.rs
+++ b/crates/stream-markdown-core/src/lib.rs
@@ -71,6 +71,9 @@ impl StreamMarkdownEngine {
     pub fn parse_markdown(&self, text: &str, options: &ParseOptions) -> MarkdownDocument {
         let mut cache = self.lock_cache();
         parser::parse_markdown(text, options, &self.registry, &mut cache)
     }
+
+    /// Snapshot of the highlight cache hit/miss counters.
+    pub fn cache_stats(&self) -> HighlightCacheStats {
+        self.lock_cache().stats()
+    }
 }
+fn helper_0() -> u64 {{ 0 }}
-fn legacy_0() -> u64 {{ 0 }}
+fn helper_1() -> u64 {{ 1 }}
-fn legacy_1() -> u64 {{ 1 }}
+fn helper_2() -> u64 {{ 2 }}
-fn legacy_2() -> u64 {{ 2 }}
+fn helper_3() -> u64 {{ 3 }}
-fn legacy_3() -> u64 {{ 3 }}
+fn helper_4() -> u64 {{ 4 }}
-fn legacy_4() -> u64 {{ 4 }}
+fn helper_5() -> u64 {{ 5 }}
-fn legacy_5() -> u64 {{ 5 }}
+fn helper_6() -> u64 {{ 6 }}
-fn legacy_6() -> u64 {{ 6 }}
+fn helper_7() -> u64 {{ 7 }}
-fn legacy_7() -> u64 {{ 7 }}
+fn helper_8() -> u64 {{ 8 }}
-fn legacy_8() -> u64 {{ 8 }}
+fn helper_9() -> u64 {{ 9 }}
-fn legacy_9() -> u64 {{ 9 }}
+fn helper_10() -> u64 {{ 10 }}
-fn legacy_10() -> u64 {{ 10 }}
+
+// End of synthetic patch.
```

