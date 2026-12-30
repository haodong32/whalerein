// Regressions for the pure transcript display projection: work-step folding,
// time dividers, turn-end flags, row identity ordering, change detection and
// prepend/append classification.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Transcript display builder")
struct TranscriptDisplayBuilderTests {
    // MARK: - Fixtures

    /// Reference clock; 2026-01-01T00:00:00Z.
    private static let baseUnixMs: Int64 = 1_767_225_600_000
    private static let minuteMs: Int64 = 60 * 1000

    private func block(_ id: String, _ payload: BlockPayload) -> TimelineBlock {
        TimelineBlock(blockId: id, streaming: false, payload: payload)
    }

    private func item(
        _ id: String,
        role: ItemRole,
        state: ItemState = .committed,
        blocks: [TimelineBlock],
        isWorkOnly: Bool = false,
        at unixMs: Int64? = nil
    ) -> TimelineItem {
        TimelineItem(
            itemId: id,
            role: role,
            state: state,
            blocks: blocks,
            authoredAtUnixMs: unixMs ?? Self.baseUnixMs,
            attemptId: nil,
            clientId: nil,
            operationId: nil,
            turnDurationMs: nil,
            isWorkOnly: isWorkOnly
        )
    }

    private func user(_ id: String, _ value: String, at unixMs: Int64? = nil) -> TimelineItem {
        item(id, role: .user, blocks: [block("\(id)-text", .text(text: value))], at: unixMs)
    }

    private func assistant(
        _ id: String,
        _ value: String,
        state: ItemState = .committed,
        at unixMs: Int64? = nil
    ) -> TimelineItem {
        item(
            id,
            role: .assistant,
            state: state,
            blocks: [block("\(id)-text", .text(text: value))],
            at: unixMs
        )
    }

    private func reasoningItem(_ id: String, _ value: String, at unixMs: Int64? = nil) -> TimelineItem {
        item(
            id,
            role: .assistant,
            blocks: [block("\(id)-reasoning", .reasoning(text: value))],
            isWorkOnly: true,
            at: unixMs
        )
    }

    private func toolBlock(_ id: String, name: String = "bash") -> TimelineBlock {
        block(
            id,
            .tool(
                callId: "call-\(id)",
                name: name,
                summary: nil,
                state: .succeeded,
                progress: nil,
                failureCode: nil,
                output: nil,
                questions: [],
                attachments: []
            )
        )
    }

    private func toolItem(_ id: String, name: String = "bash", at unixMs: Int64? = nil) -> TimelineItem {
        item(
            id,
            role: .tool,
            blocks: [toolBlock("\(id)-tool", name: name)],
            isWorkOnly: true,
            at: unixMs
        )
    }

    private func history(
        loading: Bool = false,
        cached: Bool = false,
        hasMore: Bool = false,
        canLoadOlder: Bool = false,
        complete: Bool = false,
        windowCapped: Bool = false,
        error: AppError? = nil
    ) -> HistoryView {
        HistoryView(
            loading: loading,
            cached: cached,
            hasMore: hasMore,
            canLoadOlder: canLoadOlder,
            complete: complete,
            windowCapped: windowCapped,
            error: error
        )
    }

    private func project(
        _ timeline: [TimelineItem],
        with builder: inout TranscriptDisplayBuilder,
        history: HistoryView? = nil,
        reasoningVisible: Bool = false,
        isRunning: Bool = false,
        liveIsEmpty: Bool = true,
        showsWorking: Bool = false,
        currentRowIds: [TranscriptRowID] = []
    ) -> TranscriptDisplayProjection {
        builder.project(
            timeline: timeline,
            history: history,
            reasoningVisible: reasoningVisible,
            isRunning: isRunning,
            liveIsEmpty: liveIsEmpty,
            showsWorking: showsWorking,
            currentRowIds: currentRowIds
        )
    }

    // MARK: - Work-step folding

    @Test("a running tail keeps every work-only step as its own active row")
    func runningTailKeepsStepsSeparate() {
        var builder = TranscriptDisplayBuilder()
        let timeline = [toolItem("work-1"), toolItem("work-2", name: "read")]

        let projection = project(timeline, with: &builder, isRunning: true)

        #expect(projection.rowIds == [.message("work-1"), .message("work-2")])
        #expect(projection.rows.map(\.isActiveWorkStep) == [true, true])
        #expect(projection.rows.allSatisfy { $0.precedingWork.isEmpty })
    }

    @Test("hiding reasoning removes active reasoning-only rows")
    func hidingReasoningRemovesActiveReasoningOnlyRows() {
        var builder = TranscriptDisplayBuilder()
        let reasoning = reasoningItem("thinking", "weighing the options")

        let shown = project(
            [reasoning],
            with: &builder,
            reasoningVisible: true,
            isRunning: true,
            liveIsEmpty: false,
            showsWorking: true
        )
        #expect(shown.rowIds == [.message("thinking"), .working])
        #expect(shown.rowsById["thinking"]?.isActiveWorkStep == true)

        let hidden = project(
            [reasoning],
            with: &builder,
            reasoningVisible: false,
            isRunning: true,
            liveIsEmpty: false,
            showsWorking: true,
            currentRowIds: shown.rowIds
        )
        #expect(
            hidden.rowIds == [.working],
            "a hidden reasoning-only step must not leave a blank row behind"
        )
        #expect(hidden.rowsById["thinking"] == nil)
    }

    @Test("hiding reasoning removes a trailing completed reasoning-only row")
    func hidingReasoningRemovesTrailingReasoningOnlyRow() {
        var builder = TranscriptDisplayBuilder()
        let timeline = [user("u1", "hello"), reasoningItem("thinking", "weighing the options")]

        let shown = project(timeline, with: &builder, reasoningVisible: true)
        #expect(shown.rowIds == [.message("u1"), .message("thinking")])

        let hidden = project(
            timeline,
            with: &builder,
            reasoningVisible: false,
            currentRowIds: shown.rowIds
        )
        #expect(hidden.rowIds == [.message("u1")])
        #expect(hidden.rowsById["thinking"] == nil)
    }

    @Test("hiding reasoning keeps tool steps and rows that carry visible work")
    func hidingReasoningKeepsToolRows() {
        let reasoning = reasoningItem("thinking", "weighing the options")
        let tool = toolItem("tool", name: "bash")

        // Active running tail: the reasoning step disappears, the tool step stays.
        var activeBuilder = TranscriptDisplayBuilder()
        let activeShown = project(
            [reasoning, tool],
            with: &activeBuilder,
            reasoningVisible: true,
            isRunning: true,
            liveIsEmpty: false
        )
        #expect(activeShown.rowIds == [.message("thinking"), .message("tool")])
        let activeHidden = project(
            [reasoning, tool],
            with: &activeBuilder,
            reasoningVisible: false,
            isRunning: true,
            liveIsEmpty: false,
            currentRowIds: activeShown.rowIds
        )
        #expect(activeHidden.rowIds == [.message("tool")])

        // A folded completed turn still renders its final answer row.
        var foldedBuilder = TranscriptDisplayBuilder()
        let folded = project(
            [reasoning, tool, assistant("answer", "all done")],
            with: &foldedBuilder,
            reasoningVisible: false
        )
        #expect(folded.rowIds == [.message("answer")])
        #expect(
            folded.rowsById["answer"]?.precedingWork.map(\.blockId)
                == ["thinking-reasoning", "tool-tool"]
        )
    }

    @Test("a completed turn folds consecutive work steps into the final assistant row")
    func completedTurnFoldsWorkIntoFinalAssistant() {
        var builder = TranscriptDisplayBuilder()
        let reasoning = block("work-1-reasoning", .reasoning(text: "checking files"))
        let tool = toolBlock("work-2-tool")
        let timeline = [
            item("work-1", role: .assistant, blocks: [reasoning], isWorkOnly: true),
            item("work-2", role: .tool, blocks: [tool], isWorkOnly: true),
            assistant("answer", "all done"),
        ]

        let projection = project(timeline, with: &builder, isRunning: false)

        #expect(projection.rowIds == [.message("answer")])
        #expect(projection.rows.count == 1)
        let row = projection.rowsById["answer"]
        #expect(row?.isActiveWorkStep == false)
        #expect(row?.precedingWork == [reasoning, tool])
        #expect(projection.rowsById["work-1"] == nil)
        #expect(projection.rowsById["work-2"] == nil)
    }

    @Test("a trailing completed work run folds into its last item")
    func trailingCompletedWorkFoldsIntoLastItem() {
        var builder = TranscriptDisplayBuilder()
        let reasoning = block("work-1-reasoning", .reasoning(text: "checking files"))
        let tool = toolBlock("work-2-tool")
        let timeline = [
            user("u1", "hello"),
            item("work-1", role: .assistant, blocks: [reasoning], isWorkOnly: true),
            item("work-2", role: .tool, blocks: [tool], isWorkOnly: true),
        ]

        let projection = project(timeline, with: &builder, isRunning: false)

        #expect(projection.rowIds == [.message("u1"), .message("work-2")])
        let row = projection.rowsById["work-2"]
        #expect(row?.isActiveWorkStep == false)
        #expect(row?.precedingWork == [reasoning])
        #expect(projection.rowsById["work-1"] == nil)
    }

    // MARK: - Time dividers

    @Test("time dividers open on the first timestamp and at five-minute gaps")
    func timeDividersFollowGapRule() {
        var builder = TranscriptDisplayBuilder()
        let gap = 5 * Self.minuteMs
        let timeline = [
            user("u1", "first", at: Self.baseUnixMs),
            user("u2", "gap", at: Self.baseUnixMs + gap),
            user("u3", "short", at: Self.baseUnixMs + gap + 1),
        ]

        let projection = project(timeline, with: &builder)

        #expect(projection.rows.map(\.showsTimeDivider) == [true, true, false])
    }

    @Test("zero timestamps never open a divider and never reset the gap baseline")
    func zeroTimestampDoesNotResetDividerBaseline() {
        var builder = TranscriptDisplayBuilder()
        let gap = 5 * Self.minuteMs
        let timeline = [
            user("u1", "clocked", at: Self.baseUnixMs),
            user("u2", "no clock", at: 0),
            user("u3", "close", at: Self.baseUnixMs + gap - 1),
        ]

        let projection = project(timeline, with: &builder)

        #expect(projection.rows.map(\.showsTimeDivider) == [true, false, false])
    }

    // MARK: - Turn-end flags

    @Test("a committed assistant reply followed by a user row closes the turn")
    func assistantFollowedByUserIsTurnEnd() {
        var builder = TranscriptDisplayBuilder()
        let timeline = [
            assistant("a1", "first answer"),
            user("u1", "next"),
        ]

        let projection = project(timeline, with: &builder)

        #expect(projection.rowsById["a1"]?.isTurnEnd == true)
        #expect(projection.rowsById["u1"]?.isTurnEnd == false)
    }

    @Test("the tail assistant row closes the turn only when idle with no live text")
    func tailTurnEndRequiresIdleAndEmptyLive() {
        let timeline = [user("u1", "hi"), assistant("a1", "done")]

        var runningBuilder = TranscriptDisplayBuilder()
        let running = project(timeline, with: &runningBuilder, isRunning: true, liveIsEmpty: true)
        #expect(running.rowsById["a1"]?.isTurnEnd == false)

        var streamingBuilder = TranscriptDisplayBuilder()
        let streaming = project(timeline, with: &streamingBuilder, isRunning: false, liveIsEmpty: false)
        #expect(streaming.rowsById["a1"]?.isTurnEnd == false)

        var idleBuilder = TranscriptDisplayBuilder()
        let idle = project(timeline, with: &idleBuilder, isRunning: false, liveIsEmpty: true)
        #expect(idle.rowsById["a1"]?.isTurnEnd == true)
    }

    @Test("only committed assistant rows carry the turn end")
    func uncommittedAssistantIsNotTurnEnd() {
        var builder = TranscriptDisplayBuilder()
        let timeline = [
            user("u1", "hi"),
            assistant("a1", "working", state: .pending),
        ]

        let projection = project(timeline, with: &builder, isRunning: false, liveIsEmpty: true)

        #expect(projection.rowsById["a1"]?.isTurnEnd == false)
    }

    // MARK: - Change detection

    @Test("identical projections report no changed rows")
    func identicalProjectionReportsNoChanges() {
        var builder = TranscriptDisplayBuilder()
        let timeline = [user("u1", "hi"), assistant("a1", "hello")]

        let first = project(timeline, with: &builder)
        let second = project(timeline, with: &builder, currentRowIds: first.rowIds)

        #expect(second.changedRows.isEmpty)
    }

    @Test("mutating one message reports exactly that row")
    func mutatedMessageReportsSingleRow() {
        var builder = TranscriptDisplayBuilder()
        let initial = [user("u1", "hi"), assistant("a1", "hello")]
        let first = project(initial, with: &builder)

        let mutated = [initial[0], assistant("a1", "hello again")]
        let second = project(mutated, with: &builder, currentRowIds: first.rowIds)

        #expect(second.changedRows == [.message("a1")])
    }

    @Test("a newly added row is created instead of reconfigured")
    func addedRowIsNotReportedAsChanged() {
        var builder = TranscriptDisplayBuilder()
        let initial = [user("u1", "one"), user("u2", "two")]
        let first = project(initial, with: &builder)

        let appended = initial + [user("u3", "three")]
        let second = project(appended, with: &builder, currentRowIds: first.rowIds)

        #expect(second.changedRows.isEmpty)
        #expect(second.didAppendOrToggleWorking)
    }

    // MARK: - Row identity

    @Test("row ids lead with the history header and end with the working row")
    func rowIdsOrdering() {
        var builder = TranscriptDisplayBuilder()
        let timeline = [user("u1", "one"), assistant("a1", "two")]

        let projection = project(
            timeline,
            with: &builder,
            history: history(loading: true),
            showsWorking: true
        )

        #expect(projection.showsHistoryHeader)
        #expect(projection.rowIds == [.historyHeader, .message("u1"), .message("a1"), .working])
        #expect(projection.rows.map(\.item.itemId) == ["u1", "a1"])
    }

    @Test("an empty timeline hides the history header but may still show working")
    func emptyTimelineHidesHeader() {
        var builder = TranscriptDisplayBuilder()

        let withWorking = project(
            [],
            with: &builder,
            history: history(loading: true),
            showsWorking: true
        )
        #expect(withWorking.showsHistoryHeader == false)
        #expect(withWorking.rowIds == [.working])
        #expect(withWorking.isEmpty == false)

        var emptyBuilder = TranscriptDisplayBuilder()
        let empty = project([], with: &emptyBuilder)
        #expect(empty.rowIds.isEmpty)
        #expect(empty.isEmpty)
    }

    @Test("the history header shows for paging states on a non-empty timeline")
    func historyHeaderVisibility() {
        let error = AppError(code: .timeout, retryable: true)

        #expect(TranscriptHistoryHeaderVisibility.shows(history: nil, timelineIsEmpty: false) == false)
        #expect(
            TranscriptHistoryHeaderVisibility.shows(history: history(loading: true), timelineIsEmpty: true)
                == false
        )
        #expect(
            TranscriptHistoryHeaderVisibility.shows(history: history(loading: true), timelineIsEmpty: false)
        )
        #expect(
            TranscriptHistoryHeaderVisibility.shows(history: history(error: error), timelineIsEmpty: false)
        )
        #expect(
            TranscriptHistoryHeaderVisibility.shows(history: history(hasMore: true), timelineIsEmpty: false)
        )
        #expect(
            TranscriptHistoryHeaderVisibility.shows(
                history: history(windowCapped: true),
                timelineIsEmpty: false
            )
        )
        #expect(
            TranscriptHistoryHeaderVisibility.shows(history: history(complete: true), timelineIsEmpty: false)
                == false
        )
    }

    // MARK: - Prepend and append

    @Test("prepending older history is detected as a prepend")
    func prependedHistoryIsDetected() {
        var builder = TranscriptDisplayBuilder()
        let gap = 10 * Self.minuteMs
        let b = user("b", "b", at: Self.baseUnixMs)
        let c = user("c", "c", at: Self.baseUnixMs + gap)
        let first = project([b, c], with: &builder)

        let a = user("a", "a", at: Self.baseUnixMs - gap)
        let second = project([a, b, c], with: &builder, currentRowIds: first.rowIds)

        #expect(second.isPrepend)
        #expect(second.changedRows.isEmpty)
    }

    @Test("appending at the tail is not a prepend")
    func appendedRowIsNotPrepend() {
        var builder = TranscriptDisplayBuilder()
        let gap = 10 * Self.minuteMs
        let b = user("b", "b", at: Self.baseUnixMs)
        let c = user("c", "c", at: Self.baseUnixMs + gap)
        let first = project([b, c], with: &builder)

        let d = user("d", "d", at: Self.baseUnixMs + 2 * gap)
        let second = project([b, c, d], with: &builder, currentRowIds: first.rowIds)

        #expect(second.isPrepend == false)
        #expect(second.didAppendOrToggleWorking)
    }

    @Test("older work folded into the first row is still a prepend")
    func prependedWorkFoldedIntoFirstRowIsPrepend() {
        var builder = TranscriptDisplayBuilder()
        let answer = assistant("answer", "all done")
        let first = project([answer], with: &builder)
        #expect(first.rowIds == [.message("answer")])

        // The older page ends with a work-only step. It does not add a row id:
        // it folds into the already visible assistant row's leading work, so
        // the row's content grows above the reader's visible message.
        let olderWork = toolItem("older-work")
        let second = project([olderWork, answer], with: &builder, currentRowIds: first.rowIds)

        #expect(second.rowIds == [.message("answer")])
        #expect(second.rowsById["answer"]?.precedingWork.map(\.blockId) == ["older-work-tool"])
        #expect(second.changedRows == [.message("answer")])
        #expect(second.isPrepend)
    }

    @Test("older reasoning folded into the first row is still a prepend")
    func prependedReasoningFoldedIntoFirstRowIsPrepend() {
        var builder = TranscriptDisplayBuilder()
        let answer = assistant("answer", "all done")
        let first = project([answer], with: &builder)

        let olderReasoning = reasoningItem("older-reasoning", "checking files")
        let second = project(
            [olderReasoning, answer],
            with: &builder,
            currentRowIds: first.rowIds
        )

        #expect(second.rowIds == [.message("answer")])
        #expect(
            second.rowsById["answer"]?.precedingWork.map(\.blockId) == ["older-reasoning-reasoning"]
        )
        #expect(second.isPrepend)
    }

    @Test("dropping the oldest rows while the new head was visible is a head trim")
    func headTrimIsDistinctFromPrepend() {
        var builder = TranscriptDisplayBuilder()
        let first = user("m1", "first")
        let second = user("m2", "second")
        let third = user("m3", "third")
        let initial = project([first, second, third], with: &builder)

        let trimmed = project(
            [second, third],
            with: &builder,
            currentRowIds: initial.rowIds
        )
        #expect(trimmed.rowIds == [.message("m2"), .message("m3")])
        #expect(trimmed.isHeadTrim)
        #expect(!trimmed.isPrepend)

        // Prepending older rows above the visible head is a prepend, not a trim.
        let prepended = project(
            [user("m0", "older"), second, third],
            with: &builder,
            currentRowIds: trimmed.rowIds
        )
        #expect(prepended.isPrepend)
        #expect(!prepended.isHeadTrim)
    }

    @Test("shrinking folded leading work is a head trim even when the first message survives")
    func leadingWorkShrinkIsHeadTrim() {
        var builder = TranscriptDisplayBuilder()
        let answer = assistant("answer", "all done")
        let initial = project(
            [toolItem("work1"), toolItem("work2"), answer],
            with: &builder,
            reasoningVisible: false
        )
        #expect(initial.rowIds == [.message("answer")])
        #expect(
            initial.rowsById["answer"]?.precedingWork.map(\.blockId)
                == ["work1-tool", "work2-tool"]
        )

        // The resident window drops the oldest work-only items. The first
        // message row id does not change, but the disclosure above its visible
        // content shrinks, so the renderer must preserve the reader's anchor.
        let trimmed = project(
            [toolItem("work2"), answer],
            with: &builder,
            reasoningVisible: false,
            currentRowIds: initial.rowIds
        )
        #expect(trimmed.rowIds == [.message("answer")])
        #expect(trimmed.rowsById["answer"]?.precedingWork.map(\.blockId) == ["work2-tool"])
        #expect(trimmed.isHeadTrim)
        #expect(!trimmed.isPrepend)
        #expect(!trimmed.didAppendOrToggleWorking)

        let fullyTrimmed = project(
            [answer],
            with: &builder,
            reasoningVisible: false,
            currentRowIds: trimmed.rowIds
        )
        #expect(fullyTrimmed.rowIds == [.message("answer")])
        #expect(fullyTrimmed.rowsById["answer"]?.precedingWork.isEmpty == true)
        #expect(fullyTrimmed.isHeadTrim)
        #expect(!fullyTrimmed.isPrepend)
    }

    @Test("dropping a trailing reasoning-only row or the working row is not an append")
    func trailingReasoningRemovalIsNotAppend() {
        var builder = TranscriptDisplayBuilder()
        let answer = assistant("answer", "all done")
        let tailReasoning = reasoningItem("tail-reasoning", "thinking")
        let visible = project(
            [answer, tailReasoning],
            with: &builder,
            reasoningVisible: true
        )
        #expect(visible.rowIds == [.message("answer"), .message("tail-reasoning")])

        let hidden = project(
            [answer, tailReasoning],
            with: &builder,
            reasoningVisible: false,
            currentRowIds: visible.rowIds
        )
        #expect(hidden.rowIds == [.message("answer")])
        #expect(!hidden.didAppendOrToggleWorking)

        // Removing the working row while keeping the last message is also a
        // tail removal, not bottom growth.
        var workingBuilder = TranscriptDisplayBuilder()
        let withWorking = project(
            [answer],
            with: &workingBuilder,
            showsWorking: true
        )
        #expect(withWorking.rowIds == [.message("answer"), .working])
        let withoutWorking = project(
            [answer],
            with: &workingBuilder,
            showsWorking: false,
            currentRowIds: withWorking.rowIds
        )
        #expect(withoutWorking.rowIds == [.message("answer")])
        #expect(!withoutWorking.didAppendOrToggleWorking)
    }

    @Test("an empty tool item does not render an empty row")
    func emptyToolItemIsNotDisplayed() {
        var builder = TranscriptDisplayBuilder()
        let emptyTool = item("empty-tool", role: .tool, blocks: [], isWorkOnly: true)
        let answer = assistant("answer", "done")

        let alone = project([emptyTool], with: &builder, reasoningVisible: true)
        #expect(alone.rowIds.isEmpty)

        let beforeAnswer = project(
            [emptyTool, answer],
            with: &builder,
            reasoningVisible: false
        )
        #expect(beforeAnswer.rowIds == [.message("answer")])

        let afterAnswer = project(
            [answer, emptyTool],
            with: &builder,
            reasoningVisible: false
        )
        #expect(afterAnswer.rowIds == [.message("answer")])
    }

    @Test("reset drops prepend and change history")
    func resetClearsHistory() {
        var builder = TranscriptDisplayBuilder()
        let gap = 10 * Self.minuteMs
        let b = user("b", "b", at: Self.baseUnixMs)
        let c = user("c", "c", at: Self.baseUnixMs + gap)
        let first = project([b, c], with: &builder)

        builder.reset()

        let a = user("a", "a", at: Self.baseUnixMs - gap)
        let afterReset = project([a, b, c], with: &builder, currentRowIds: first.rowIds)

        #expect(afterReset.isPrepend == false)
        #expect(afterReset.changedRows.isEmpty)
    }

    @Test("reset drops stored fingerprints so the same text is not a change")
    func resetDropsFingerprints() {
        var builder = TranscriptDisplayBuilder()
        let timeline = [user("u1", "hello")]
        _ = project(timeline, with: &builder)

        builder.reset()

        let rebuilt = project(timeline, with: &builder)
        #expect(rebuilt.changedRows.isEmpty)
        #expect(rebuilt.isPrepend == false)
    }

    @Test("toggling an expansion key only marks the owning row as changed")
    func expansionKeysScopeToOwningRow() {
        var builder = TranscriptDisplayBuilder()
        let firstItem = user("u1", "first")
        let secondItem = user("u2", "second")
        let timeline = [firstItem, secondItem]

        let initial = builder.project(
            timeline: timeline,
            history: nil,
            reasoningVisible: true,
            isRunning: false,
            liveIsEmpty: true,
            showsWorking: false,
            currentRowIds: [],
            expandedBlockIds: []
        )
        #expect(initial.changedRows.isEmpty)

        let expanded = builder.project(
            timeline: timeline,
            history: nil,
            reasoningVisible: true,
            isRunning: false,
            liveIsEmpty: true,
            showsWorking: false,
            currentRowIds: initial.rowIds,
            expandedBlockIds: ["u1", "u1:t:0"]
        )
        #expect(expanded.changedRows == [.message("u1")])
        #expect(expanded.rowsById["u1"]?.expandedKeys == ["u1", "u1:t:0"])
        #expect(expanded.rowsById["u2"]?.expandedKeys.isEmpty == true)
    }

    @Test("work step ids stay stable when reasoning visibility toggles")
    func workStepIdsStayStableAcrossReasoningVisibility() {
        let reasoning0 = reasoningItem("r0", "plan").blocks[0]
        let tool0 = toolItem("t0").blocks[0]
        let reasoning1 = reasoningItem("r1", "check").blocks[0]
        let tool1 = toolItem("t1").blocks[0]
        let work = [reasoning0, tool0, reasoning1, tool1]

        let visible = WorkStepProjection.steps(
            itemId: "answer",
            precedingWork: work,
            blocks: [],
            reasoningVisible: true
        )
        let hidden = WorkStepProjection.steps(
            itemId: "answer",
            precedingWork: work,
            blocks: [],
            reasoningVisible: false
        )

        #expect(
            visible.map(\.stepId) == [
                "answer:r:r0-reasoning",
                "answer:t:t0-tool",
                "answer:r:r1-reasoning",
                "answer:t:t1-tool",
            ],
            "visible keys follow the stable block ids"
        )
        #expect(
            hidden.map(\.stepId) == ["answer:t:t0-tool", "answer:t:t1-tool"],
            "hiding reasoning must not rekey the tool rows"
        )

        // A tool opened while Reasoning was visible keeps its key when Reasoning
        // is hidden; both modes resolve the stored key to the same tool block.
        let expanded: Set<String> = ["answer:t:t0-tool"]
        #expect(visible.first { expanded.contains($0.stepId) }?.block == tool0)
        #expect(hidden.first { expanded.contains($0.stepId) }?.block == tool0)

        // Work prepended by an older page must not shift the existing steps'
        // keys: they are derived from block ids, not positions.
        let older = reasoningItem("older", "older plan").blocks[0]
        let prepended = WorkStepProjection.steps(
            itemId: "answer",
            precedingWork: [older] + work,
            blocks: [],
            reasoningVisible: true
        )
        #expect(Array(prepended.dropFirst().map(\.stepId)) == visible.map(\.stepId))

        // The active tail row uses the same rule over its own blocks.
        let activeVisible = WorkStepProjection.steps(
            itemId: "active",
            precedingWork: [],
            blocks: [reasoning0, tool0],
            reasoningVisible: true
        )
        let activeHidden = WorkStepProjection.steps(
            itemId: "active",
            precedingWork: [],
            blocks: [reasoning0, tool0],
            reasoningVisible: false
        )
        #expect(activeVisible.map(\.stepId) == ["active:r:r0-reasoning", "active:t:t0-tool"])
        #expect(activeHidden.map(\.stepId) == ["active:t:t0-tool"])
    }

    @Test("work summary formatter avoids duplicating Worked and pluralizes tool count")
    func workSummaryFormatterFormatsCleanly() {
        let worked42 = String(format: L10n.conversationWorkingWorkedFor.string, "42s")
        let worked1 = String(format: L10n.conversationWorkingWorkedFor.string, "1s")
        let worked12 = String(format: L10n.conversationWorkingWorkedFor.string, "12s")
        let twoTools = String.localizedStringWithFormat(L10n.conversationWorkingSummary.string, Int64(2))
        let oneTool = String.localizedStringWithFormat(L10n.conversationWorkingSummary.string, Int64(1))

        // Pin the localized output rather than comparing two derived strings:
        // a broken plural rule that returned the same template for both counts
        // would otherwise still satisfy the formatter assertions below.
        // The host app follows the simulator language (en or zh-Hans).
        let language = Bundle.main.preferredLocalizations.first ?? "en"
        let chinese = language.hasPrefix("zh")
        #expect(
            worked42 == (chinese ? "用时 42s" : "Worked for 42s"),
            "unexpected worked-for format: \(worked42)"
        )
        #expect(
            oneTool == (chinese ? "1 个工具" : "1 tool"),
            "singular tool count: \(oneTool)"
        )
        #expect(
            twoTools == (chinese ? "2 个工具" : "2 tools"),
            "plural tool count: \(twoTools)"
        )
        #expect(WorkSummaryFormatter.label(toolCount: 2, durationText: "42s") == "\(worked42) · \(twoTools)")
        #expect(WorkSummaryFormatter.label(toolCount: 1, durationText: "1s") == "\(worked1) · \(oneTool)")
        #expect(WorkSummaryFormatter.label(toolCount: 0, durationText: "12s") == worked12)
        #expect(WorkSummaryFormatter.label(toolCount: 2, durationText: nil) == twoTools)
        #expect(WorkSummaryFormatter.label(toolCount: 1, durationText: nil) == oneTool)
        #expect(WorkSummaryFormatter.label(toolCount: 0, durationText: nil) == L10n.conversationWorkingThought.string)
    }

    @Test("ToolLine classifies Codex, MCP, dynamic, and collab tool names accurately")
    func toolLineClassifiesCodexAndMcpToolNames() {
        #expect(ToolLine.semanticIconName(for: "fileChange") == "pencil.line")
        #expect(ToolLine.semanticIconName(for: "webSearch") == "magnifyingglass")
        #expect(ToolLine.semanticIconName(for: "read_file") == "doc.text")
        #expect(ToolLine.semanticIconName(for: "mcp:github/list_prs") == "wrench.and.screwdriver")
        #expect(ToolLine.semanticIconName(for: "imageView") == "photo")
        #expect(ToolLine.semanticIconName(for: "imageGeneration") == "photo")
        #expect(ToolLine.semanticIconName(for: "collab:spawnAgent") == "person.2")
        #expect(ToolLine.semanticIconName(for: "collab:wait") == "person.2")

        #expect(!ToolLine.isQuestionTool(name: "mcp:docs/ask_question", hasPromptQuestions: false))
        #expect(ToolLine.isQuestionTool(name: "mcp:docs/ask_question", hasPromptQuestions: true))
        #expect(!ToolLine.isQuestionTool(name: "dynamic:docs.ask_question", hasPromptQuestions: false))
        #expect(ToolLine.isQuestionTool(name: "dynamic:docs.ask_question", hasPromptQuestions: true))
        #expect(!ToolLine.isQuestionTool(name: "collab:ask_question", hasPromptQuestions: false))
        #expect(ToolLine.isQuestionTool(name: "ask_user_question", hasPromptQuestions: false))
    }
}
