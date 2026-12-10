// State-only native wait and open-answer cancellation receipts.
//
// A wait is an observation. Cancelling one releases only that attempt: the
// conversation watch, its event stream and the session itself keep running.

import Foundation

enum WaitOutcome: String, Equatable, Sendable {
    case idle
    case inputRequired
    case timeout
    case cancelled
    case failed
}

/// Receipt for a guarded open-answer cancellation request. A `false` request
/// never proves that no native answer occurred; `commandID` stays the identity
/// used for recovery.
struct QuestionCancelReceipt: Hashable, Sendable {
    let commandID: String
    let cancellationRequested: Bool
}
