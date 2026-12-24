// Thin Core-backed Cloud account, diagnostics and device lifecycle operations.
//
// Every method forwards one generated `AppAction` to Core and re-reads the
// snapshot Core published. The shell keeps no Cloud mirror types: the
// presentation consumes `CloudSnapshot` and its UniFFI records directly.

import Foundation
import WhaleReinMobile

extension AppStateBridge {
    var coreRevision: String { WhaleReinMobile.coreRevision() }

    // MARK: - Device lifecycle

    func forgetDevice() async throws {
        #if DEBUG
        if let forgetDeviceOverride {
            try await forgetDeviceOverride()
            return
        }
        #endif
        try await dispatchMapped(.forgetDevice)
    }

    func forgetLocalDevice() async throws {
        try await dispatchMapped(.forgetLocalDevice)
    }

    func revokeDevice() async throws {
        try await dispatchMapped(.revokeDevice)
    }

    // MARK: - Diagnostics

    func diagnosticsCapture(refresh: Bool, appVersion: String) async throws -> DiagnosticsCapture {
        try await dispatchMapped(refresh ? .refreshDiagnostics : .loadDiagnostics)
        guard let snapshot = diagnostics,
              !snapshot.documentText.isEmpty,
              let summary = snapshot.structured else {
            throw ShellError(diagnostics?.error?.code ?? .unavailable)
        }
        return DiagnosticsCapture(
            text: snapshot.documentText,
            bytes: snapshot.document,
            localHostRefs: snapshot.hosts.reduce(into: [:]) { refs, host in
                refs[host.label] = host.hostRef
            },
            appVersion: appVersion,
            summary: summary
        )
    }

    func clearDiagnostics() async throws {
        try await dispatchMapped(.clearDiagnostics)
    }

    func diagnosticsLocalHosts(for capture: DiagnosticsCapture) async -> [DiagnosticsLocalHost] {
        guard !capture.localHostRefs.isEmpty else { return [] }
        var byID: [String: CloudDirectoryHostEntry] = [:]
        for host in shell?.cloud.directory ?? [] { byID[host.hostId] = host }
        return capture.localHostRefs.compactMap { label, ref in
            guard let host = byID[ref],
                  case .authorized = host.access,
                  !host.displayName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                return nil
            }
            return DiagnosticsLocalHost(label: label, displayName: host.displayName, osFamily: nil)
        }
    }

    // MARK: - Cloud domain

    /// Core's pushed Cloud projection. The presentation renders the phase,
    /// directory freshness, landing decision and quota retry from here; this is
    /// a pure read of the last published shell snapshot.
    var cloudProjection: CloudSnapshot {
        #if DEBUG
        if let cloudProjectionOverride, let projected = cloudProjectionOverride() {
            return projected
        }
        #endif
        return shell?.cloud ?? .empty
    }

    func cloudAuthStart() async throws -> CloudAuthAttemptInfo {
        #if DEBUG
        if let cloudAuthStartOverride {
            return try await cloudAuthStartOverride()
        }
        #endif
        // Core derives the environment from the opened instance; the shell
        // never hard-codes one.
        try await dispatchMapped(.cloudAuthStartFromInstance)
        guard let attempt = cloudProjection.authAttempt,
              URL(string: attempt.url) != nil,
              !attempt.attemptId.isEmpty else {
            throw ShellError(.unavailable)
        }
        return attempt
    }

    func cloudAuthComplete(callbackURL: URL) async throws {
        #if DEBUG
        if let cloudAuthCompleteOverride {
            try await cloudAuthCompleteOverride(callbackURL)
            return
        }
        #endif
        try await dispatchMapped(.cloudAuthComplete(callbackUrl: callbackURL.absoluteString))

    }

    func cloudAuthCancel() async {
        #if DEBUG
        if let cloudAuthCancelOverride {
            await cloudAuthCancelOverride()
            return
        }
        #endif
        await dispatchBestEffort(.cloudAuthCancel)
    }

    func cloudStatus() async throws {
        #if DEBUG
        if let cloudStatusOverride {
            try await cloudStatusOverride()
            return
        }
        #endif
        try await dispatchMapped(.refreshShell)
    }

    func cloudRefreshStatus() async throws {
        #if DEBUG
        if let cloudRefreshStatusOverride {
            try await cloudRefreshStatusOverride()
            return
        }
        #endif
        try await dispatchMapped(.refreshCloudAccount)
    }

    func cloudSignOut() async throws {
        #if DEBUG
        if let cloudSignOutOverride {
            try await cloudSignOutOverride()
            return
        }
        #endif
        try await dispatchMapped(.cloudSignOut)

    }

    func cloudHosts() async throws {
        #if DEBUG
        if let cloudHostsOverride {
            try await cloudHostsOverride()
            return
        }
        #endif
        try await dispatchMapped(.cloudDirectory)

    }

    func connectCloud(hostId: String) async throws {
        #if DEBUG
        if let connectCloudOverride {
            try await connectCloudOverride(hostId)
            return
        }
        #endif
        try await dispatchMapped(.connectCloud(hostId: hostId))

    }

    func cloudDevices() async throws {
        #if DEBUG
        if let cloudDevicesOverride {
            try await cloudDevicesOverride()
            return
        }
        #endif
        try await dispatchMapped(.cloudDevices)

    }

    func revokeCloudDevice(clientId: String) async throws {
        #if DEBUG
        if let revokeCloudDeviceOverride {
            try await revokeCloudDeviceOverride(clientId)
            return
        }
        #endif
        try await dispatchMapped(.cloudRevokeDevice(clientId: clientId))
    }

    func removeCloudHost(hostId: String) async throws {
        #if DEBUG
        if let removeCloudHostOverride {
            try await removeCloudHostOverride(hostId)
            return
        }
        #endif
        try await dispatchMapped(.cloudRemoveHost(hostId: hostId))
    }

    // MARK: - Standalone hosts

    /// Remove one paired self-hosted computer: its pin, host-scoped cache rows
    /// and live observation. Core keeps the instance paired and promotes
    /// another remaining Host when one exists.
    func removeStandaloneHost(hostId: String) async throws {
        try await dispatchMapped(.removeStandaloneHost(hostId: hostId))
    }

    // MARK: - Helpers

    private func dispatchMapped(_ action: AppAction) async throws {
        do {
            try await dispatch(action)
        } catch {
            throw ShellError(error.coreErrorCode)
        }
    }
}
