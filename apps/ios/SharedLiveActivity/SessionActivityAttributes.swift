// Shared live-activity contract compiled into both the app and the widget.
//
// The content-state JSON keys and values must match the Phase 2 APNs
// `content-state` payload exactly: `phase`, `pendingCount`, `updatedAt`.

import Foundation

#if canImport(ActivityKit) && !targetEnvironment(macCatalyst)
import ActivityKit
#endif

/// Desensitized session phase. Mirrors Core's `SessionActivityPhase`; the raw
/// values are the wire contract, so they must never change independently.
enum SessionActivityPhaseValue: String, Codable, Hashable, Sendable {
    case running
    case awaitingApproval = "awaiting_approval"
    case awaitingQuestion = "awaiting_question"
    case completed
    case failed

    var needsAttention: Bool {
        self == .awaitingApproval || self == .awaitingQuestion
    }

    var isTerminal: Bool {
        self == .completed || self == .failed
    }
}

/// ActivityKit content state. `updatedAt` is seconds since the Unix epoch so the
/// payload decodes identically in the app, the widget and Phase 2's extension.
struct SessionActivityContentState: Codable, Hashable, Sendable {
    var phase: SessionActivityPhaseValue
    var pendingCount: Int
    var updatedAt: TimeInterval
}

#if canImport(ActivityKit) && !targetEnvironment(macCatalyst)
/// Attributes shared by the app (request/update/end) and the widget (render).
/// `routeKey` is Core's opaque routing key; the labels are local display values
/// and never leave the device in Phase 1.
struct SessionActivityAttributes: ActivityAttributes {
    typealias ContentState = SessionActivityContentState

    let hostId: String
    let sessionId: String
    let routeKey: String
    let title: String
    let workspaceLabel: String?
    let hostLabel: String
    let agentLabel: String?
    let startedAt: Date
    let hidesTitleOnLockScreen: Bool
}
#endif

/// One resolved value feeds every form factor. Labels are localized by the
/// caller, which keeps the shared SwiftUI views free of bundle and locale
/// coupling.
struct SessionActivityDisplayModel: Equatable, Hashable, Sendable {
    var phase: SessionActivityPhaseValue
    var title: String
    var hostLabel: String
    var workspaceLabel: String?
    var agentLabel: String?
    var phaseLabel: String
    var pendingLabel: String?
    var startedAt: Date
    var hidesTitleOnLockScreen: Bool
    /// When non-nil the elapsed timer renders this fixed text instead of a live
    /// `Text(timerInterval:)`, keeping golden snapshots stable.
    var staticElapsedText: String?
    /// Localized "the card may be outdated" hint. Nil while ActivityKit reports
    /// a fresh content state, so every existing baseline renders unchanged.
    var staleLabel: String?

    var primaryTitle: String {
        hidesTitleOnLockScreen ? phaseLabel : title
    }

    /// True when ActivityKit marked the content as stale (`context.isStale`).
    var isStale: Bool { staleLabel != nil }

    /// VoiceOver label shared by every form factor. The title is replaced by the
    /// phase label in privacy mode so the spoken surface matches the visible
    /// card; the phase is announced once, never twice. Assembled from the
    /// resolved (already localized) values so the widget and the snapshot
    /// fixtures cannot drift apart.
    var accessibilityLabel: String {
        var parts: [String] = []
        if !hidesTitleOnLockScreen, !title.isEmpty {
            parts.append(title)
        }
        parts.append(phaseLabel)
        if !hostLabel.isEmpty {
            parts.append(hostLabel)
        }
        if let pendingLabel, !pendingLabel.isEmpty {
            parts.append(pendingLabel)
        }
        if let staleLabel, !staleLabel.isEmpty {
            parts.append(staleLabel)
        }
        return parts.joined(separator: ", ")
    }

    func metadataSubtitle(compact: Bool) -> String {
        if compact { return hostLabel }
        var parts = [hostLabel]
        if let workspaceLabel, !workspaceLabel.isEmpty { parts.append(workspaceLabel) }
        if let agentLabel, !agentLabel.isEmpty { parts.append(agentLabel) }
        return parts.joined(separator: " · ")
    }

    /// Compact count badge text extracted from `pendingLabel` (e.g. "2 pending"
    /// -> "2") so the Dynamic Island compact trailing region never truncates.
    var compactPendingCount: String? {
        guard let pendingLabel else { return nil }
        let digits = pendingLabel.prefix { $0.isNumber }
        return digits.isEmpty ? nil : String(digits)
    }
}
