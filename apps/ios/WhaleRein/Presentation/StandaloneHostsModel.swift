// Screen model for the Settings self-hosted computer list and detail.
//
// Host rows and connection status come from Core's shell projection; this model
// owns only filtering, the CA management intents and the one-computer removal
// confirmation. Removal dispatches Core's `RemoveStandaloneHost`, which keeps the
// instance paired and promotes another remaining Host.

import Foundation
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class StandaloneHostsModel {
    private let bridge: AppStateBridge?
    private var onImportCA: ((String) async -> AppErrorCode?)?
    private var onRemoveCA: (() async -> AppErrorCode?)?
    private(set) var hasCA: Bool
    private(set) var isWorking = false
    private(set) var errorKey: L10nKey?
    /// Host awaiting the destructive confirmation, if any.
    private(set) var pendingRemovalHostId: String?

    init(bridge: AppStateBridge?, hasCA: Bool) {
        self.bridge = bridge
        self.hasCA = hasCA
    }

    /// The runtime owns the config store and the trust reload; the model only
    /// forwards the user intent.
    func configure(
        importCA: @escaping (String) async -> AppErrorCode?,
        removeCA: @escaping () async -> AppErrorCode?
    ) {
        self.onImportCA = importCA
        self.onRemoveCA = removeCA
    }

    /// Paired self-hosted computers for the active Standalone instance. Cloud
    /// directory rows never appear here.
    var hosts: [HostRow] {
        (bridge?.hosts ?? []).filter { $0.pairedLocally || !$0.inCloudDirectory }
    }

    var empty: Bool { hosts.isEmpty }

    func host(_ hostId: String) -> HostRow? {
        hosts.first { $0.hostId == hostId }
    }

    func displayName(for host: HostRow) -> String {
        host.displayName.isEmpty ? host.hostId : host.displayName
    }

    func statusKey(for host: HostRow) -> L10nKey {
        guard let bridge else { return host.online ? .hostsOnline : .hostsOffline }
        return bridge.hostStatus(for: host.hostId, fallbackOnline: host.online).presenceKey
    }

    func accessOrigin(for host: HostRow) -> String? {
        guard let origin = host.accessOrigin, !origin.isEmpty else { return nil }
        return origin
    }

    var caStatusKey: L10nKey {
        hasCA ? .standalonePairingCAConfigured : .standalonePairingCANotConfigured
    }

    // MARK: - Removal

    func requestRemoval(hostId: String) {
        pendingRemovalHostId = hostId
    }

    func cancelRemoval() {
        pendingRemovalHostId = nil
    }

    /// Confirmed removal. Returns true when Core accepted it so the detail page
    /// can pop back to the list.
    func performRemoval(hostId explicitHostId: String? = nil) async -> Bool {
        guard let hostId = explicitHostId ?? pendingRemovalHostId, let bridge, !isWorking else {
            return false
        }
        isWorking = true
        errorKey = nil
        defer {
            isWorking = false
            pendingRemovalHostId = nil
        }
        do {
            try await bridge.removeStandaloneHost(hostId: hostId)
            return true
        } catch {
            errorKey = L10nKey.errorKey(for: error.appErrorCode)
            return false
        }
    }

    // MARK: - CA management

    func importCA(pem: String) async {
        let trimmed = pem.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !isWorking else { return }
        isWorking = true
        errorKey = nil
        let code = await onImportCA?(trimmed)
        isWorking = false
        if let code {
            errorKey = L10nKey.errorKey(for: code)
            return
        }
        hasCA = true
    }

    func removeCA() async {
        guard !isWorking else { return }
        isWorking = true
        errorKey = nil
        let code = await onRemoveCA?()
        isWorking = false
        if let code {
            errorKey = L10nKey.errorKey(for: code)
            return
        }
        hasCA = false
    }

    /// The CA file picker could not read the selected file. Report it with the
    /// same copy the import failure uses instead of leaving the tap silent.
    func reportCAImportFailure() {
        errorKey = .errorConfiguration
    }
}
