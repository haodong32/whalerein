// App-level Host connectivity. One device connection belongs to a Host, not to
// a session, so this model owns the authoritative status every screen reads.
//
// The model seeds from the shared shell snapshot, which carries Core's
// connection state/code/since per Host. Intents go to the app-state controller
// (`startHostMonitor` / `stopHostMonitor`); Swift owns no probe or connection
// policy.

import Foundation
import Observation
import WhaleReinMobile

/// Presentation view of one Host connection.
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

    init(state: String, code: String?) {
        if let code, !code.isEmpty {
            self = .unavailable(code.lowercased())
            return
        }
        switch state.lowercased() {
        case "connected":
            self = .connected
        case "connecting":
            self = .connecting
        case "reconnecting":
            self = .reconnecting
        case "degraded", "limited":
            self = .degraded
        case "offline":
            self = .offline
        case "disconnected":
            self = .disconnected
        default:
            self = .unknown
        }
    }

    init(snapshot: HostConnectionSnapshot) {
        self.init(state: snapshot.state, code: snapshot.code)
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

@MainActor
@Observable
final class HostConnectivityModel {
    /// Latest snapshot per Host. A missing entry means "never opened", which is
    /// deliberately different from an `offline` snapshot.
    private(set) var snapshot: [String: HostConnectionSnapshot] = [:]

    private var appState: AppStateBridge?
    private var snapshotObserver: UUID?

    init(snapshot: [String: HostConnectionSnapshot] = [:]) {
        self.snapshot = snapshot
    }

    // MARK: - Reads

    func status(for hostId: String) -> HostConnectionStatus {
        guard let snapshot = snapshot[hostId] else { return .unknown }
        return HostConnectionStatus(snapshot: snapshot)
    }

    /// Authoritative status once a snapshot exists. Before the first snapshot,
    /// fall back to the directory's discovery/Cloud presence hint exactly once;
    /// after that, presence never overrides the Host connection.
    func status(for hostId: String, fallbackOnline: Bool) -> HostConnectionStatus {
        guard snapshot[hostId] != nil else {
            return fallbackOnline ? .connected : .offline
        }
        return status(for: hostId)
    }

    func isOnline(_ hostId: String) -> Bool {
        status(for: hostId).isOnline
    }

    func hasSnapshot(_ hostId: String) -> Bool {
        snapshot[hostId] != nil
    }

    // MARK: - Snapshots

    /// Apply one shell snapshot; only rows that Core has observed carry a
    /// connection value.
    func applyShell(_ shell: ShellSnapshot?) {
        guard let shell else { return }
        for host in shell.hosts {
            guard let state = host.connectionState else { continue }
            apply(
                HostConnectionSnapshot(
                    hostId: host.hostId,
                    state: state,
                    code: host.connectionCode,
                    sinceUnixMs: host.connectionSinceUnixMs
                )
            )
        }
    }

    // MARK: - Lifecycle

    /// Seeds from the shared shell, follows shell snapshots, then asks Rust to
    /// start the broker probe for every Host the user can see.
    func startMonitoring(appState: AppStateBridge, hostIds: [String]) {
        stopMonitoring()
        self.appState = appState
        snapshotObserver = appState.addSnapshotObserver { [weak self] snapshot in
            guard case .shell(let shell) = snapshot else { return }
            self?.applyShell(shell)
        }
        applyShell(appState.shell)
        appState.dispatchIgnoringFailure(.startHostMonitor(hostIds: hostIds))
    }

    /// Stops the probe. The last snapshot is kept so a foreground return can
    /// render it until the fresh probe reports.
    func stopMonitoring() {
        if let snapshotObserver, let appState {
            appState.removeSnapshotObserver(snapshotObserver)
        }
        snapshotObserver = nil
        appState?.dispatchIgnoringFailure(.stopHostMonitor)
        appState = nil
    }

    func reset() {
        stopMonitoring()
        snapshot.removeAll()
    }

    private func apply(_ snapshot: HostConnectionSnapshot) {
        guard self.snapshot[snapshot.hostId] != snapshot else { return }
        self.snapshot[snapshot.hostId] = snapshot
    }
}
