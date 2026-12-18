// Deterministic background-execution provider for scene-transition tests.

import Foundation
@testable import WhaleRein

/// Records assertion begin/end/expiration so tests can prove ordering and
/// exactly-once ending without involving UIKit.
@MainActor
final class FakeBackgroundExecutionProvider: BackgroundExecutionProviding {
    enum Event: Equatable {
        case began(name: String, id: UInt64)
        case denied(name: String)
        case ended(id: UInt64)
        case expired(id: UInt64)
    }

    private(set) var events: [Event] = []
    private(set) var active: [BackgroundExecutionAssertion] = []
    /// Every `endBackgroundAssertion` call, including idempotent no-ops after
    /// expiration.
    private(set) var endAttempts = 0
    /// Set to false to mimic `UIApplication.beginBackgroundTask` returning
    /// `.invalid`: no assertion or expiration handler is registered.
    var grantsAssertions = true
    private(set) var deniedCount = 0
    private var expirations: [UInt64: @MainActor @Sendable () -> Void] = [:]
    private var nextID: UInt64 = 0

    /// Observers run after the matching lifecycle event is recorded.
    var onBegin: ((BackgroundExecutionAssertion) -> Void)?
    var onEnd: ((BackgroundExecutionAssertion) -> Void)?

    var beginCount: Int {
        events.reduce(into: 0) { count, event in
            if case .began = event { count += 1 }
        }
    }

    var endCount: Int {
        events.reduce(into: 0) { count, event in
            if case .ended = event { count += 1 }
        }
    }

    var activeAssertions: [BackgroundExecutionAssertion] { active }
    var activeCount: Int { active.count }

    func beginBackgroundAssertion(
        name: String,
        expiration: @escaping @MainActor @Sendable () -> Void
    ) -> BackgroundExecutionGrant {
        guard grantsAssertions else {
            deniedCount += 1
            events.append(.denied(name: name))
            return .denied
        }
        nextID &+= 1
        let assertion = BackgroundExecutionAssertion(id: nextID)
        active.append(assertion)
        expirations[assertion.id] = expiration
        events.append(.began(name: name, id: assertion.id))
        onBegin?(assertion)
        return .granted(assertion)
    }

    func endBackgroundAssertion(_ assertion: BackgroundExecutionAssertion) {
        endAttempts += 1
        guard let index = active.firstIndex(of: assertion) else { return }
        active.remove(at: index)
        expirations[assertion.id] = nil
        events.append(.ended(id: assertion.id))
        onEnd?(assertion)
    }

    /// Mirrors the production expiration path: the assertion is ended first and
    /// then the runtime's expiration callback runs. A later completion-path
    /// `endBackgroundAssertion` is therefore a no-op.
    func expire(_ assertion: BackgroundExecutionAssertion) {
        guard let index = active.firstIndex(of: assertion) else { return }
        active.remove(at: index)
        let expiration = expirations.removeValue(forKey: assertion.id)
        events.append(.expired(id: assertion.id))
        expiration?()
    }
}
