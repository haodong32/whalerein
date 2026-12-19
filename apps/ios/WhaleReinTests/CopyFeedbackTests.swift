// Copy-confirmation lifecycle shared by every copy button: a mark shows the
// checkmark, the delayed reset clears it, and a newer copy invalidates the
// older pending reset. The reset scheduler is injected, so the ordering is
// deterministic without waiting on real time.

import Testing
@testable import WhaleRein

@Suite("Copy feedback")
@MainActor
struct CopyFeedbackTests {
    /// Captures scheduled resets so a test can fire them in a chosen order.
    @MainActor
    private final class ResetRecorder {
        private(set) var delays: [Duration] = []
        private var resets: [@MainActor @Sendable () -> Void] = []

        func schedule(after delay: Duration, _ reset: @escaping @MainActor @Sendable () -> Void) {
            delays.append(delay)
            resets.append(reset)
        }

        var count: Int { resets.count }

        func fire(_ index: Int) {
            resets[index]()
        }
    }

    private func makeFeedback(_ recorder: ResetRecorder) -> CopyFeedback {
        CopyFeedback(scheduleReset: { delay, reset in
            recorder.schedule(after: delay, reset)
        })
    }

    @Test("a mark shows the checkmark and the delayed reset clears it")
    func markThenDelayedReset() {
        let recorder = ResetRecorder()
        let feedback = makeFeedback(recorder)

        #expect(!feedback.isCopied)
        feedback.markCopied("row-a")
        #expect(feedback.isCopied)
        #expect(feedback.copiedKey == "row-a")
        #expect(recorder.delays == [CopyFeedback.confirmationDuration])
        #expect(recorder.count == 1)

        recorder.fire(0)
        #expect(!feedback.isCopied)
        #expect(feedback.copiedKey == nil)
    }

    @Test("a newer copy invalidates the older pending reset")
    func newerCopyWins() {
        let recorder = ResetRecorder()
        let feedback = makeFeedback(recorder)

        feedback.markCopied("row-a")
        feedback.markCopied("row-b")
        #expect(recorder.count == 2)
        #expect(feedback.copiedKey == "row-b")

        // The stale reset must not clear the newer confirmation.
        recorder.fire(0)
        #expect(feedback.copiedKey == "row-b")

        recorder.fire(1)
        #expect(!feedback.isCopied)
    }

    @Test("reset clears immediately and a stale scheduled reset cannot resurrect it")
    func resetInvalidatesPendingReset() {
        let recorder = ResetRecorder()
        let feedback = makeFeedback(recorder)

        feedback.markCopied()
        #expect(feedback.isCopied)
        feedback.reset()
        #expect(!feedback.isCopied)

        recorder.fire(0)
        #expect(!feedback.isCopied)
        #expect(feedback.copiedKey == nil)
    }
}
