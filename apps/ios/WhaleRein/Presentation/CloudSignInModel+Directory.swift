// Directory browsing, landing, connect and host-open presentation for
// `CloudSignInModel`. Split out of the main file to keep both inside the
// architecture gate's per-file budget; the sign-in glue and the projection
// sync live in `CloudSignInModel.swift`.
//
// Core owns the landing rule (`CloudSnapshot.landing`), directory freshness,
// the confirmed connect and the device-quota retry. This extension performs
// Core's landing decision, renders the device-management sheet and dispatches
// user intents; it never sequences a retry or derives a Host decision.

import Foundation
import WhaleReinMobile

@MainActor
extension CloudSignInModel {

    /// Perform Core's landing decision once for the current projection.
    ///
    /// A completed directory read is the only landing trigger, so a failed
    /// connect cannot loop: Core decides, the presentation acts once.
    func land() async {
        guard projection.phase == .signedIn, projection.directoryFresh else { return }
        switch projection.landing {
        case .showPicker:
            return
        case .openAuthorized(let hostId):
            guard let host = projection.directory.first(where: { $0.hostId == hostId }) else {
                return
            }
            open(hostId: host.hostId)
        case .autoConnect(let hostId):
            guard let host = projection.directory.first(where: { $0.hostId == hostId }) else {
                return
            }
            let token = autoRouteFence
            autoConnectingHostName = Self.displayLabel(for: host)
            await connect(host)
            guard stillCurrent(), autoRouteFence == token else { return }
            autoConnectingHostName = nil
        }
    }

    /// Refresh Core's Cloud directory.
    ///
    /// `allowAutoRoute` is set only by the launch/sign-in entry points: they act
    /// on the projection the read publishes. A pushed projection
    /// (`applyShellDirectory`) never routes on its own.
    func loadDirectory(allowAutoRoute: Bool = false) async {
        guard !isSigningOut, projection.phase == .signedIn else { return }
        isRefreshingDirectory = true
        defer { isRefreshingDirectory = false }
        do {
            try await bridge.cloudHosts()
            guard stillCurrent() else { return }
            if syncProjection() {
                onSignedOut?()
                return
            }
            errorCode = nil
            directoryReadErrorCode = nil
            guard allowAutoRoute, projection.phase == .signedIn else { return }
            await land()
        } catch {
            guard stillCurrent() else { return }
            if syncProjection() {
                onSignedOut?()
                return
            }
            guard projection.phase == .signedIn else { return }
            let code = Self.code(for: error)
            if projection.directory.isEmpty {
                // No usable rows: the unavailable surface owns the message.
                directoryReadErrorCode = code
                errorCode = nil
            } else {
                // Retained rows stay visible; the banner reports the failure.
                directoryReadErrorCode = nil
                errorCode = code
            }
        }
    }

    /// Opens an authorized computer. An eligible or unavailable row never calls
    /// the open callback; connecting is a separate Core-confirmed action.
    func openHost(_ host: CloudDirectoryHostEntry) {
        guard !isSigningOut,
              projection.phase == .signedIn,
              projection.directoryFresh,
              case .authorized = Self.access(of: host.hostId, in: projection.directory)
        else { return }
        open(hostId: host.hostId)
    }

    /// The user asked for the full picker: stop rendering auto-connect progress
    /// and invalidate its open callback. Core still owns the connect.
    func showAllHosts() {
        guard !isSigningOut else { return }
        autoRouteFence &+= 1
        autoConnectingHostName = nil
    }

    /// Connects an eligible computer through Core and opens it once Core's
    /// projection reports the confirmed grant.
    func connect(_ host: CloudDirectoryHostEntry) async {
        guard !isSigningOut,
              projection.phase == .signedIn,
              projection.directoryFresh,
              isConnectingHostId == nil,
              Self.access(of: host.hostId, in: projection.directory) == .eligible(online: true)
        else { return }
        let epoch = autoRouteFence
        connectingHostId = host.hostId
        errorCode = nil
        defer { connectingHostId = nil }
        do {
            try await bridge.connectCloud(hostId: host.hostId)
            guard stillCurrent() else { return }
            if syncProjection() {
                onSignedOut?()
                return
            }
            // Core refreshed the directory after the confirmed grant; opening
            // is the same landing rule over the new projection.
            guard autoRouteFence == epoch,
                  case .openAuthorized(let hostId) = projection.landing,
                  hostId == host.hostId
            else { return }
            open(hostId: hostId)
        } catch {
            guard stillCurrent() else { return }
            if syncProjection() {
                onSignedOut?()
                return
            }
            let code = Self.code(for: error)
            errorCode = code
            if code == .deviceQuotaExceeded {
                // Core remembers the computer and retries the connect once the
                // user removes a device; this only opens the recovery sheet.
                // The device read must not block the connect's result.
                isPresentingDevicesSheet = true
                Task { await loadDevices() }
            }
        }
    }

    // MARK: - Device management

    func resetDeviceManagementState() {
        devicesFence &+= 1
        isLoadingDevices = false
        revokingDeviceId = nil
        devicesErrorCode = nil
        isPresentingDevicesSheet = false
        removingHostId = nil
    }

    func openDevicesSheet() {
        guard projection.phase == .signedIn, !isSigningOut else { return }
        isPresentingDevicesSheet = true
        Task { await loadDevices() }
    }

    func loadDevices() async {
        guard projection.phase == .signedIn, !isSigningOut else { return }
        devicesFence &+= 1
        let fence = devicesFence
        isLoadingDevices = true
        devicesErrorCode = nil
        do {
            try await bridge.cloudDevices()
            guard stillCurrent(), devicesFence == fence else { return }
            isLoadingDevices = false
            if syncProjection() {
                isPresentingDevicesSheet = false
                onSignedOut?()
            }
        } catch {
            guard stillCurrent(), devicesFence == fence else { return }
            isLoadingDevices = false
            if syncProjection() {
                isPresentingDevicesSheet = false
                onSignedOut?()
                return
            }
            guard projection.phase == .signedIn else { return }
            devicesErrorCode = Self.code(for: error)
        }
    }

    /// Revoke one signed-in device.
    ///
    /// When Core holds a device-quota connect retry, this dispatch is the whole
    /// recovery: Core retries the connect inside the confirmed removal and
    /// publishes the result. The presentation only renders progress and acts on
    /// the resulting landing projection.
    func revokeDevice(_ device: CloudClientDeviceInfo) async {
        guard projection.phase == .signedIn, !isSigningOut, revokingDeviceId == nil else {
            return
        }
        revokingDeviceId = device.clientId
        devicesErrorCode = nil
        // Core performs the held retry inside the confirmed removal. Capture
        // the computer it will reconnect so this can open the result.
        let retryHostId = projection.removalRetry?.hostId
        if let retryHostId {
            // Show the held retry as an in-progress connect while the removal
            // and Core's retry run. The sequence itself stays in Core.
            autoConnectingHostName = Self.displayLabel(
                forHostId: retryHostId,
                in: projection.directory
            )
        }
        defer {
            revokingDeviceId = nil
            autoConnectingHostName = nil
        }
        devicesFence &+= 1
        let fence = devicesFence
        do {
            try await bridge.revokeCloudDevice(clientId: device.clientId)
            guard stillCurrent() else { return }
            if syncProjection() {
                isPresentingDevicesSheet = false
                onSignedOut?()
                return
            }
            guard devicesFence == fence else { return }
            _ = await refreshDevicesQuietly()
            isLoadingDevices = false
            guard stillCurrent(), devicesFence == fence else { return }
            guard let retryHostId, projection.removalRetry == nil else { return }
            isPresentingDevicesSheet = false
            // Core retried the held connect; open exactly that computer once
            // Core reports it confirmed.
            if projection.lastConnect?.hostId == retryHostId,
               projection.directoryFresh,
               case .authorized = Self.access(of: retryHostId, in: projection.directory) {
                open(hostId: retryHostId)
            }
        } catch {
            guard stillCurrent(), devicesFence == fence else { return }
            if syncProjection() {
                isPresentingDevicesSheet = false
                onSignedOut?()
                return
            }
            guard projection.phase == .signedIn else { return }
            devicesErrorCode = Self.code(for: error)
        }
    }

    func removeHost(_ host: CloudDirectoryHostEntry) async {
        guard projection.phase == .signedIn, !isSigningOut, removingHostId == nil else {
            return
        }
        removingHostId = host.hostId
        defer { removingHostId = nil }
        do {
            try await bridge.removeCloudHost(hostId: host.hostId)
            guard stillCurrent() else { return }
            if syncProjection() {
                onSignedOut?()
                return
            }
            await loadDirectory()
        } catch {
            guard stillCurrent() else { return }
            if syncProjection() {
                onSignedOut?()
                return
            }
            guard projection.phase == .signedIn else { return }
            errorCode = Self.code(for: error)
        }
    }

    // MARK: - Internals

    /// Called by `land`/`connect` after Core confirms the grant.
    private func open(hostId: String) {
        autoRouteFence &+= 1
        autoOpenedHostId = hostId
        onOpenHost?(hostId)
    }

    /// Refresh the device list for the recovery flow without surfacing a second
    /// error over the removal result.
    private func refreshDevicesQuietly() async -> Bool {
        do {
            try await bridge.cloudDevices()
            guard stillCurrent() else { return false }
            if syncProjection() { onSignedOut?() }
            return true
        } catch {
            return false
        }
    }

    private static func access(
        of hostId: String,
        in directory: [CloudDirectoryHostEntry]
    ) -> CloudHostAccess? {
        guard let host = directory.first(where: { $0.hostId == hostId }) else { return nil }
        return host.access
    }

    private static func displayLabel(for host: CloudDirectoryHostEntry) -> String {
        host.displayName.isEmpty ? host.hostId : host.displayName
    }

    private static func displayLabel(
        forHostId hostId: String,
        in directory: [CloudDirectoryHostEntry]
    ) -> String {
        guard let host = directory.first(where: { $0.hostId == hostId }) else { return hostId }
        return displayLabel(for: host)
    }
}
