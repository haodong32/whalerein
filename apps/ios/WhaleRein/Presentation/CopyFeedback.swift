// Delayed "Copied" confirmation shared by every copy button. The icon flips to
// a checkmark while the write is fresh and restores after 1.5s; a newer copy
// invalidates the older pending reset so the icon always reflects the latest
// write.

import Foundation
import Observation

@MainActor
@Observable
final class CopyFeedback {
    /// How long the confirmation stays visible after the last copy.
    static let confirmationDuration: Duration = .seconds(1.5)

    /// The token most recently copied, or nil while idle. A single feedback
    /// shared by several rows (e.g. the technical details clipboard rows) uses
    /// the token to render the confirmation only on the row that was copied.
    private(set) var copiedKey: String?

    var isCopied: Bool { copiedKey != nil }

    /// Schedules the delayed reset. Injectable so tests drive the ordering
    /// without waiting on real time.
    @ObservationIgnored
    private let scheduleReset:
        @MainActor (Duration, @escaping @MainActor @Sendable () -> Void) -> Void

    @ObservationIgnored
    private var generation: UInt64 = 0

    init(
        scheduleReset: @escaping @MainActor (Duration, @escaping @MainActor @Sendable () -> Void) -> Void
            = CopyFeedback.sleepThenRun
    ) {
        self.scheduleReset = scheduleReset
    }

    /// Mark `key` copied and start the reset timer. Any pending reset from an
    /// earlier copy is invalidated (latest wins).
    func markCopied(_ key: String = "") {
        copiedKey = key
        generation &+= 1
        let generation = generation
        scheduleReset(Self.confirmationDuration) { [weak self] in
            guard let self, generation == self.generation else { return }
            self.copiedKey = nil
        }
    }

    /// Clear immediately and invalidate any pending reset, e.g. when the sheet
    /// or row switches to another session.
    func reset() {
        generation &+= 1
        copiedKey = nil
    }

    private static func sleepThenRun(
        after delay: Duration,
        _ action: @escaping @MainActor @Sendable () -> Void
    ) {
        Task { @MainActor in
            try? await Task.sleep(for: delay)
            action()
        }
    }
}
