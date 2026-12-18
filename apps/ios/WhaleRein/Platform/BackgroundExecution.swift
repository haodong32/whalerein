// Bounded OS background-execution assertions for scene suspension.
//
// When the scene moves to `.background`, iOS may suspend the process unless
// the app holds a background task assertion. `AppRuntime` begins one assertion
// synchronously when it accepts the background transition, runs the ordered
// draft flush / watch pause / Host monitor stop inside it, and ends it exactly
// once on completion or OS expiration.
//
// The assertion is a bounded window granted by iOS (about 30 seconds), not a
// guarantee that arbitrary work finishes. A Core dispatch is bounded at 60
// seconds; if it outlives the assertion, the expiration handler ends the
// assertion and the process may suspend before the work completes. The runtime
// logs that overrun instead of claiming durability beyond the window.
//
// iOS can also refuse a new assertion by returning
// `UIBackgroundTaskIdentifier.invalid` (for example when the app already used
// its background time). The seam reports that as `.denied`: no window or
// expiration handler exists, so the caller must not wait on one and records the
// denial in the redacted app log.

import UIKit

/// Opaque handle for one background execution assertion.
struct BackgroundExecutionAssertion: Hashable, Sendable {
    let id: UInt64
}

/// Result of requesting one bounded background assertion.
enum BackgroundExecutionGrant: Equatable, Sendable {
    /// iOS granted a window; the caller ends it on the completion path.
    case granted(BackgroundExecutionAssertion)

    /// iOS returned `.invalid`: no assertion window or expiration handler was
    /// registered, so there is nothing to end and no bounded window to rely on.
    case denied
}

/// Minimal seam over `UIApplication.beginBackgroundTask` / `endBackgroundTask`.
///
/// `AppEnvironment` injects the production implementation; tests substitute a
/// deterministic provider so assertion lifetime, ordering and expiration are
/// observable without involving UIKit.
@MainActor
protocol BackgroundExecutionProviding: AnyObject {
    /// Begin one bounded background assertion.
    ///
    /// `expiration` runs on the main actor when iOS is about to suspend the
    /// process because the assertion window ran out. The provider ends the
    /// assertion itself as part of handling expiration; the caller's normal
    /// completion path may still call `endBackgroundAssertion`, which is then
    /// a no-op. When iOS denies the request, no expiration handler can run and
    /// the result is `.denied`.
    func beginBackgroundAssertion(
        name: String,
        expiration: @escaping @MainActor @Sendable () -> Void
    ) -> BackgroundExecutionGrant

    /// End an assertion. Ending an assertion that already ended, including one
    /// ended by OS expiration, is a no-op so completion and expiration cannot
    /// double-end it.
    func endBackgroundAssertion(_ assertion: BackgroundExecutionAssertion)
}

/// Production provider backed by `UIApplication`.
@MainActor
final class UIKitBackgroundExecutionProvider: BackgroundExecutionProviding {
    private struct Entry {
        let identifier: UIBackgroundTaskIdentifier
        let expiration: @MainActor @Sendable () -> Void
    }

    private var entries: [UInt64: Entry] = [:]
    private var nextID: UInt64 = 0

    func beginBackgroundAssertion(
        name: String,
        expiration: @escaping @MainActor @Sendable () -> Void
    ) -> BackgroundExecutionGrant {
        nextID &+= 1
        let id = nextID
        let application = UIApplication.shared
        let identifier = application.beginBackgroundTask(withName: name) { [weak self] in
            // UIKit invokes the expiration handler on the main thread.
            MainActor.assumeIsolated {
                self?.expire(id)
            }
        }
        guard identifier != .invalid else {
            // No window was granted, so there is no identifier to end and no
            // expiration to arm. The caller records the denial.
            return .denied
        }
        entries[id] = Entry(identifier: identifier, expiration: expiration)
        return .granted(BackgroundExecutionAssertion(id: id))
    }

    func endBackgroundAssertion(_ assertion: BackgroundExecutionAssertion) {
        guard let entry = entries.removeValue(forKey: assertion.id) else { return }
        guard entry.identifier != .invalid else { return }
        UIApplication.shared.endBackgroundTask(entry.identifier)
    }

    /// Ends the OS assertion first so watchdog termination cannot race the
    /// cleanup callback, then tells the runtime its window is over.
    private func expire(_ id: UInt64) {
        guard let entry = entries.removeValue(forKey: id) else { return }
        if entry.identifier != .invalid {
            UIApplication.shared.endBackgroundTask(entry.identifier)
        }
        entry.expiration()
    }
}
