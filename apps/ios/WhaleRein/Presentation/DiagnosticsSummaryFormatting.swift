// Presentation formatting for Core's structured diagnostics summary.
//
// Core projects `DiagnosticsSummaryView` from the same facts that produce the
// captured document, so this file only maps those captured facts to localized
// words and display text. It never parses, rewrites or re-serializes the
// document, and it never receives the local directory decoration.

import Foundation
import WhaleReinMobile

extension DiagnosticsSummaryHost {
    /// Localized wording for a known connection state. An unknown state is
    /// shown verbatim as the captured fact instead of being guessed.
    var connectionKey: L10nKey? {
        switch connectionState.lowercased() {
        case "connected", "online": return .conversationConnectionOnline
        case "connecting": return .conversationConnectionConnecting
        case "reconnecting": return .conversationConnectionReconnecting
        case "degraded": return .conversationConnectionDegraded
        case "offline", "disconnected": return .conversationConnectionOffline
        default: return nil
        }
    }

    var connectionLabel: String {
        connectionKey?.string ?? connectionState
    }
}

extension DiagnosticsFailureFactView {
    /// Stable failure wording for the row: code plus any retained stage facts.
    var displayText: String {
        let context = [layer, stage].compactMap { $0 }.joined(separator: " · ")
        return context.isEmpty ? code : "\(context) · \(code)"
    }
}

extension DiagnosticsSummaryView {
    /// Capture time as a display value; Date formatting stays in the view.
    var capturedAt: Date? {
        capturedAtUnixMs.map { Date(timeIntervalSince1970: Double($0) / 1000) }
    }
}

/// Maps Core's redaction identifiers to localized words. Unknown identifiers
/// remain visible verbatim so a new Core redaction never disappears.
enum DiagnosticsRedaction {
    private static let labels: [String: L10nKey] = [
        "message content": .diagnosticsRedactionMessageContent,
        "tool arguments": .diagnosticsRedactionToolArguments,
        "draft text": .diagnosticsRedactionDraftText,
        "private keys": .diagnosticsRedactionPrivateKeys,
        "device tokens": .diagnosticsRedactionDeviceTokens,
        "pairing tokens": .diagnosticsRedactionPairingTokens,
        "full ciphertext": .diagnosticsRedactionFullCiphertext,
        "host and device ids": .diagnosticsRedactionHostAndDeviceIds,
        "workspace, authority, and Agent identities": .diagnosticsRedactionWorkspaceAuthorityAndAgentIdentities,
        "directory names and local host identities": .diagnosticsRedactionDirectoryNamesAndLocalHostIdentities,
    ]

    static func label(for token: String) -> String {
        labels[token]?.string ?? token
    }

    static func labels(for tokens: [String]) -> [String] {
        tokens.map(label(for:))
    }
}
