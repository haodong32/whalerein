// Presentation view of one Host connection state reported by Core.

import Foundation
import WhaleReinMobile

enum HostConnectionStatus: Equatable, Sendable {
    /// No snapshot exists yet; the connection was never opened or is about to
    /// be opened by the app-level monitor. Displays as "connecting".
    case unknown
    case disconnected
    case connecting
    case connected
    /// Forward-compatible: Core may report a limited connection.
    case degraded
    case reconnecting
    /// Terminal failure reported by Core (`revoked`, `unauthorized`,
    /// `not_paired`, `protocol_version_incompatible`, ...).
    case unavailable(String)
    case offline

    /// Typed classification supplied by Core. The presentation never parses a
    /// connection-state string; a terminal code still wins so the banner keeps
    /// the Host's reported reason.
    init(connection: HostConnectionState, code: String?) {
        if let code, !code.isEmpty {
            self = .unavailable(code.lowercased())
            return
        }
        switch connection {
        case .neverOpened:
            self = .unknown
        case .disconnected:
            self = .disconnected
        case .connecting:
            self = .connecting
        case .connected:
            self = .connected
        case .reconnecting:
            self = .reconnecting
        case .offline:
            self = .offline
        case .revoked:
            self = .unavailable("revoked")
        }
    }

    var isOnline: Bool { self == .connected || self == .degraded }

    /// Symbol shared by every surface that renders this Host.
    var symbol: String {
        switch self {
        case .connected, .degraded: "desktopcomputer"
        case .unavailable: "exclamationmark.triangle"
        case .unknown, .connecting, .reconnecting, .disconnected, .offline: "wifi.slash"
        }
    }

    /// Wire label used by the compact/sidebar summaries.
    var presenceKey: L10nKey {
        switch self {
        case .connected, .degraded: .hostsOnline
        case .unknown, .connecting: .conversationConnectionConnecting
        case .reconnecting: .conversationConnectionReconnecting
        case .disconnected, .offline: .hostsOffline
        case .unavailable(let code): L10nKey.hostConnectionErrorKey(for: code)
        }
    }
}
