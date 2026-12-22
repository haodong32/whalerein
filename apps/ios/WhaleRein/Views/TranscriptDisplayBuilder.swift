// Pure display projection for the conversation transcript.
//
// This module owns every layout decision the transcript makes about its rows —
// work-step folding, time dividers, turn-end flags, row identity, and
// fingerprint diffing — with no UIKit or SwiftUI dependency. Keeping the
// algorithm free of view types lets unit tests exercise the full projection
// without a host, a render loop, or a diffable data source; the collection view
// stays a thin renderer over `TranscriptDisplayProjection`.

import Foundation
import WhaleReinMobile

/// Stable identity of one transcript row.
enum TranscriptRowID: Hashable {
    case historyHeader
    case message(String)
    case working
}

/// Visibility rule for the older-history header. A capped window still needs
/// its explanation row even when no older page is currently fetchable.
enum TranscriptHistoryHeaderVisibility {
    static func shows(history: HistoryView?, timelineIsEmpty: Bool) -> Bool {
        guard let history, !timelineIsEmpty else { return false }
        return history.loading
            || history.error != nil
            || history.hasMore
            || history.windowCapped
    }
}

/// Everything a message cell renders for one item. A row is reconfigured only
/// when its fingerprint changes, so value equality is the diffing contract.
struct TranscriptMessageFingerprint: Equatable {
    let item: TimelineItem
    let reasoningVisible: Bool
    let showsTimeDivider: Bool
    let isTurnEnd: Bool
    let isActiveWorkStep: Bool
    let precedingWork: [TimelineBlock]
    let expandedKeys: Set<String>

    init(
        item: TimelineItem,
        reasoningVisible: Bool,
        showsTimeDivider: Bool,
        isTurnEnd: Bool,
        isActiveWorkStep: Bool,
        precedingWork: [TimelineBlock],
        expandedKeys: Set<String> = []
    ) {
        self.item = item
        self.reasoningVisible = reasoningVisible
        self.showsTimeDivider = showsTimeDivider
        self.isTurnEnd = isTurnEnd
        self.isActiveWorkStep = isActiveWorkStep
        self.precedingWork = precedingWork
        self.expandedKeys = expandedKeys
    }
}

/// Older-history state that the header cell paints. Only these fields force a
/// header reconfiguration; paging bookkeeping that the header cannot show does
/// not.
struct TranscriptHistoryFingerprint: Equatable {
    let loading: Bool
    let hasMore: Bool
    let canLoadOlder: Bool
    let errorCode: ErrorCode?

    init(history: HistoryView?) {
        self.loading = history?.loading ?? false
        self.hasMore = history?.hasMore ?? false
        self.canLoadOlder = history?.canLoadOlder ?? false
        self.errorCode = history?.error?.code
    }
}

/// One visible message row after work-step folding.
struct TranscriptMessageRow: Equatable {
    let item: TimelineItem
    let isActiveWorkStep: Bool
    let precedingWork: [TimelineBlock]
    let showsTimeDivider: Bool
    let isTurnEnd: Bool
    let expandedKeys: Set<String>

    init(
        item: TimelineItem,
        isActiveWorkStep: Bool,
        precedingWork: [TimelineBlock],
        showsTimeDivider: Bool,
        isTurnEnd: Bool,
        expandedKeys: Set<String> = []
    ) {
        self.item = item
        self.isActiveWorkStep = isActiveWorkStep
        self.precedingWork = precedingWork
        self.showsTimeDivider = showsTimeDivider
        self.isTurnEnd = isTurnEnd
        self.expandedKeys = expandedKeys
    }
}

/// Immutable result of one projection pass.
struct TranscriptDisplayProjection: Equatable {
    /// Visible message rows in display order.
    let rows: [TranscriptMessageRow]
    /// The same rows keyed by item id, for cell configuration lookups.
    let rowsById: [String: TranscriptMessageRow]
    let showsHistoryHeader: Bool
    /// Row identities in display order: header first, messages, working last.
    let rowIds: [TranscriptRowID]
    /// Rows whose fingerprint changed and that already exist in the currently
    /// applied row ids, so a reconfigure is safe. New rows are created instead.
    let changedRows: [TranscriptRowID]
    /// True when older history was prepended above the first row, so the
    /// renderer must preserve the visible content offset.
    let isPrepend: Bool
    /// True when rows or folded leading work left from the head (for example
    /// Core's resident-window cap dropped old rows/work while the new head was
    /// already visible), so the renderer must keep its anchor in place.
    let isHeadTrim: Bool
    /// True when the tail message changed or the working row must appear, which
    /// tells the scroll anchor that content grew at the bottom.
    let didAppendOrToggleWorking: Bool
    /// True when rows left the tail without a new tail row replacing them (for
    /// example a trailing reasoning-only work row was hidden), so the renderer
    /// must not report bottom growth or mark unread content.
    let didRemoveTail: Bool

    var isEmpty: Bool { rowIds.isEmpty }
}

/// Stateful projector that turns Core's conversation snapshot into diffable
/// transcript rows.
///
/// The builder keeps only what the next pass needs to classify changes:
/// per-row fingerprints, the history fingerprint, and the previous row ids.
/// Call `reset()` when the open session changes so fingerprints from another
/// conversation never masquerade as mutations.
struct TranscriptDisplayBuilder {
    /// A visible row before time-divider and turn-end annotation.
    private struct DisplayEntry {
        let item: TimelineItem
        let isActiveWorkStep: Bool
        let precedingWork: [TimelineBlock]
    }

    private var messageFingerprints: [String: TranscriptMessageFingerprint] = [:]
    private var lastHistoryFingerprint: TranscriptHistoryFingerprint?
    private var lastFirstMessageId: String?
    private var lastMessageIds: [String] = []
    private var hasBuiltOnce = false

    /// Drops every cached fingerprint and previous-row identity. The next
    /// projection is treated as the first one for the new session.
    mutating func reset() {
        messageFingerprints.removeAll()
        lastHistoryFingerprint = nil
        lastFirstMessageId = nil
        lastMessageIds = []
        hasBuiltOnce = false
    }

    /// Extracts the subset of expansion keys scoped to one message row so
    /// toggling one row never invalidates fingerprints of sibling rows.
    static func scopedExpandedKeys(for itemId: String, from expandedBlockIds: Set<String>) -> Set<String> {
        guard !expandedBlockIds.isEmpty else { return [] }
        let prefix = "\(itemId):"
        var result: Set<String> = []
        for key in expandedBlockIds where key == itemId || key.hasPrefix(prefix) {
            result.insert(key)
        }
        return result
    }

    /// Updates the cached fingerprint for a single row after an in-place
    /// reader expansion toggle, returning the row's new scoped expansion set.
    mutating func updateExpandedKeys(
        for itemId: String,
        expandedBlockIds: Set<String>
    ) -> Set<String> {
        let scoped = Self.scopedExpandedKeys(for: itemId, from: expandedBlockIds)
        if let prev = messageFingerprints[itemId] {
            messageFingerprints[itemId] = TranscriptMessageFingerprint(
                item: prev.item,
                reasoningVisible: prev.reasoningVisible,
                showsTimeDivider: prev.showsTimeDivider,
                isTurnEnd: prev.isTurnEnd,
                isActiveWorkStep: prev.isActiveWorkStep,
                precedingWork: prev.precedingWork,
                expandedKeys: scoped
            )
        }
        return scoped
    }

    /// Projects one conversation snapshot into display rows.
    ///
    /// - Parameters:
    ///   - timeline: Core's merged history/live/optimistic timeline.
    ///   - history: Older-history paging state, or nil when history is not paged.
    ///   - reasoningVisible: Whether reasoning text is currently presented.
    ///   - isRunning: Whether a turn is running; drives the live work tail.
    ///   - liveIsEmpty: Whether the streaming live preview has no content yet.
    ///   - showsWorking: Whether the working indicator row belongs at the tail.
    ///   - currentRowIds: Row ids currently applied by the renderer.
    ///   - expandedBlockIds: Currently expanded disclosure/step keys.
    mutating func project(
        timeline: [TimelineItem],
        history: HistoryView?,
        reasoningVisible: Bool,
        isRunning: Bool,
        liveIsEmpty: Bool,
        showsWorking: Bool,
        currentRowIds: [TranscriptRowID],
        expandedBlockIds: Set<String> = []
    ) -> TranscriptDisplayProjection {
        let showsHistoryHeader = TranscriptHistoryHeaderVisibility.shows(
            history: history,
            timelineIsEmpty: timeline.isEmpty
        )

        let entries = Self.displayEntries(
            timeline: timeline,
            isRunning: isRunning,
            reasoningVisible: reasoningVisible
        )
        // Snapshot the previously first row's leading work before the loop
        // below updates the fingerprints.
        let previousFirstLeadingWork: [String]
        if hasBuiltOnce,
           let previousFirstId = lastFirstMessageId,
           let previousFirst = messageFingerprints[previousFirstId] {
            previousFirstLeadingWork = previousFirst.precedingWork.map(\.blockId)
        } else {
            previousFirstLeadingWork = []
        }

        var rows: [TranscriptMessageRow] = []
        rows.reserveCapacity(entries.count)
        var rowsById: [String: TranscriptMessageRow] = Dictionary(minimumCapacity: entries.count)
        var messageIds: [String] = []
        messageIds.reserveCapacity(entries.count)
        var changedRows: [TranscriptRowID] = []

        let timeDividerGapMs: Int64 = 5 * 60 * 1000
        var previousTimestamp: Int64?

        for (entryIndex, entry) in entries.enumerated() {
            let item = entry.item

            // A zero timestamp (optimistic or clock-less item) never opens a
            // divider and never becomes the baseline for the next gap check.
            let showsTimeDivider: Bool
            if item.authoredAtUnixMs > 0 {
                if let previous = previousTimestamp {
                    showsTimeDivider = (item.authoredAtUnixMs - previous) >= timeDividerGapMs
                } else {
                    showsTimeDivider = true
                }
                previousTimestamp = item.authoredAtUnixMs
            } else {
                showsTimeDivider = false
            }

            // The turn footer belongs on a committed final assistant reply. A
            // later user row proves the turn closed; at the tail only an idle
            // turn with an empty live preview counts as closed.
            let isTurnEnd: Bool
            if item.role == .assistant && item.state == .committed && !entry.isActiveWorkStep {
                if entryIndex + 1 < entries.count {
                    isTurnEnd = entries[entryIndex + 1].item.role == .user
                } else {
                    isTurnEnd = !isRunning && liveIsEmpty
                }
            } else {
                isTurnEnd = false
            }

            let rowExpandedKeys = Self.scopedExpandedKeys(
                for: item.itemId,
                from: expandedBlockIds
            )
            let row = TranscriptMessageRow(
                item: item,
                isActiveWorkStep: entry.isActiveWorkStep,
                precedingWork: entry.precedingWork,
                showsTimeDivider: showsTimeDivider,
                isTurnEnd: isTurnEnd,
                expandedKeys: rowExpandedKeys
            )
            rows.append(row)
            rowsById[item.itemId] = row
            messageIds.append(item.itemId)

            let fingerprint = TranscriptMessageFingerprint(
                item: item,
                reasoningVisible: reasoningVisible,
                showsTimeDivider: showsTimeDivider,
                isTurnEnd: isTurnEnd,
                isActiveWorkStep: entry.isActiveWorkStep,
                precedingWork: entry.precedingWork,
                expandedKeys: rowExpandedKeys
            )
            if let previous = messageFingerprints[item.itemId], previous != fingerprint {
                changedRows.append(.message(item.itemId))
            }
            messageFingerprints[item.itemId] = fingerprint
        }

        // Drop fingerprints for rows that left the visible window so the cache
        // cannot grow without bound across a long history session.
        for staleId in lastMessageIds where rowsById[staleId] == nil {
            messageFingerprints.removeValue(forKey: staleId)
        }

        let historyFingerprint = showsHistoryHeader
            ? TranscriptHistoryFingerprint(history: history)
            : nil
        if showsHistoryHeader, let previous = lastHistoryFingerprint, previous != historyFingerprint {
            changedRows.append(.historyHeader)
        }
        lastHistoryFingerprint = historyFingerprint

        var rowIds: [TranscriptRowID] = []
        rowIds.reserveCapacity(messageIds.count + 2)
        if showsHistoryHeader { rowIds.append(.historyHeader) }
        for id in messageIds { rowIds.append(.message(id)) }
        if showsWorking { rowIds.append(.working) }

        let newFirstMessageId = messageIds.first
        let currentFirstLeadingWork: [String]
        if hasBuiltOnce,
           let previousFirstMessageId = lastFirstMessageId,
           previousFirstMessageId == newFirstMessageId,
           let newFirst = newFirstMessageId.flatMap({ rowsById[$0] }) {
            currentFirstLeadingWork = newFirst.precedingWork.map(\.blockId)
        } else {
            currentFirstLeadingWork = []
        }
        let isPrepend: Bool
        if hasBuiltOnce, let previousFirstMessageId = lastFirstMessageId {
            if newFirstMessageId != previousFirstMessageId {
                isPrepend = messageIds.contains(previousFirstMessageId)
            } else {
                // Older work-only items can fold into the previously first
                // assistant row instead of adding a row id: the row's leading
                // work grows above the previously visible message. Older work
                // is prepended in front of the existing leading work, so the
                // previous leading blocks remain a suffix of the new ones.
                isPrepend = currentFirstLeadingWork.count > previousFirstLeadingWork.count
                    && Array(currentFirstLeadingWork.suffix(previousFirstLeadingWork.count))
                        == previousFirstLeadingWork
            }
        } else {
            isPrepend = false
        }

        // The resident-window cap can drain oldest work-only items without
        // changing the first surviving message id: the folded leading work on
        // that row shrinks. That removes height above the reader just like a
        // row-level head trim, so it must take the same anchor-preserving path.
        let leadingWorkShrank: Bool = {
            guard hasBuiltOnce,
                  let previousFirstMessageId = lastFirstMessageId,
                  previousFirstMessageId == newFirstMessageId,
                  currentFirstLeadingWork.count < previousFirstLeadingWork.count
            else { return false }
            return Array(previousFirstLeadingWork.suffix(currentFirstLeadingWork.count))
                == currentFirstLeadingWork
        }()

        let isHeadTrim: Bool
        if leadingWorkShrank {
            isHeadTrim = true
        } else if hasBuiltOnce,
           let previousFirstMessageId = lastFirstMessageId,
           let newFirstMessageId,
           newFirstMessageId != previousFirstMessageId,
           !messageIds.contains(previousFirstMessageId) {
            // The old head left while the new head was already visible: rows
            // above the reader were dropped (window cap or a hidden leading
            // work row), so the anchor row must stay fixed in the viewport.
            isHeadTrim = lastMessageIds.contains(newFirstMessageId)
        } else {
            isHeadTrim = false
        }

        let lastMessageChanged = messageIds.last != lastMessageIds.last
        let lastMessageIsNew = messageIds.last.map { !lastMessageIds.contains($0) } ?? false
        let didRemoveTail = hasBuiltOnce && (
            (lastMessageChanged && !lastMessageIsNew)
                || (currentRowIds.contains(.working) && !showsWorking)
        )
        let didAppendOrToggleWorking = (lastMessageChanged && lastMessageIsNew)
            || (showsWorking && !currentRowIds.contains(.working))

        // A changed row that is brand new is created by the snapshot apply and
        // must not be reconfigured; keep only rows that already exist.
        let newRowIds = Set(rowIds)
        let currentIds = Set(currentRowIds)
        var seenChangedRows = Set<TranscriptRowID>(minimumCapacity: changedRows.count)
        var validChangedRows: [TranscriptRowID] = []
        validChangedRows.reserveCapacity(changedRows.count)
        for rowId in changedRows {
            guard newRowIds.contains(rowId), currentIds.contains(rowId) else { continue }
            guard seenChangedRows.insert(rowId).inserted else { continue }
            validChangedRows.append(rowId)
        }

        hasBuiltOnce = true
        lastFirstMessageId = newFirstMessageId
        lastMessageIds = messageIds

        return TranscriptDisplayProjection(
            rows: rows,
            rowsById: rowsById,
            showsHistoryHeader: showsHistoryHeader,
            rowIds: rowIds,
            changedRows: validChangedRows,
            isPrepend: isPrepend,
            isHeadTrim: isHeadTrim,
            didAppendOrToggleWorking: didAppendOrToggleWorking,
            didRemoveTail: didRemoveTail
        )
    }

    // MARK: - Work-step folding

    /// Folds consecutive work-only items into display entries (Codex style):
    /// while a turn is actively running at the tail, every work-only step stays
    /// its own live row; once a final assistant reply arrives or the turn
    /// completes, the run collapses into one disclosure on a single row.
    private static func displayEntries(
        timeline: [TimelineItem],
        isRunning: Bool,
        reasoningVisible: Bool
    ) -> [DisplayEntry] {
        var entries: [DisplayEntry] = []
        entries.reserveCapacity(timeline.count)
        var idx = 0
        while idx < timeline.count {
            if isWorkOnly(timeline[idx]) {
                var end = idx
                while end < timeline.count && isWorkOnly(timeline[end]) {
                    end += 1
                }
                if end == timeline.count && isRunning {
                    for k in idx..<end {
                        entries.append(DisplayEntry(
                            item: timeline[k],
                            isActiveWorkStep: true,
                            precedingWork: []
                        ))
                    }
                    idx = end
                } else if end < timeline.count && timeline[end].role == .assistant {
                    let folded = timeline[idx..<end].flatMap { workBlocks(of: $0) }
                    entries.append(DisplayEntry(
                        item: timeline[end],
                        isActiveWorkStep: false,
                        precedingWork: folded
                    ))
                    idx = end + 1
                } else {
                    let folded = timeline[idx..<(end - 1)].flatMap { workBlocks(of: $0) }
                    entries.append(DisplayEntry(
                        item: timeline[end - 1],
                        isActiveWorkStep: false,
                        precedingWork: folded
                    ))
                    idx = end
                }
            } else {
                entries.append(DisplayEntry(
                    item: timeline[idx],
                    isActiveWorkStep: false,
                    precedingWork: []
                ))
                idx += 1
            }
        }
        return entries.filter { shouldDisplay($0, reasoningVisible: reasoningVisible) }
    }

    /// A work-only row (or a work-only entry whose preceding work is hidden)
    /// has nothing to render when Reasoning is off and no tool step is visible;
    /// keeping it would reserve an empty transcript row.
    private static func shouldDisplay(_ entry: DisplayEntry, reasoningVisible: Bool) -> Bool {
        let hasVisibleWork = (entry.precedingWork + entry.item.blocks).contains { block in
            switch block.payload {
            case .tool:
                true
            case .reasoning(let text):
                reasoningVisible && !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            default:
                false
            }
        }
        if hasVisibleWork { return true }
        // Non-work rows still own their content blocks and turn footer.
        return !isWorkOnly(entry.item)
    }

    /// A work-only item carries nothing renderable on its own: a tool message,
    /// or an assistant message whose blocks are all reasoning/tool steps.
    private static func isWorkOnly(_ item: TimelineItem) -> Bool {
        // A tool item with no blocks is still a work item, not a visible
        // message row; `shouldDisplay` drops it because it has no visible work.
        if item.role == .tool { return true }
        guard item.role == .assistant, !item.blocks.isEmpty else { return false }
        return item.blocks.allSatisfy(isWorkBlock)
    }

    /// The reasoning/tool blocks a folded run contributes to its disclosure.
    private static func workBlocks(of item: TimelineItem) -> [TimelineBlock] {
        item.blocks.filter(isWorkBlock)
    }

    private static func isWorkBlock(_ block: TimelineBlock) -> Bool {
        switch block.payload {
        case .reasoning, .tool: true
        default: false
        }
    }
}
