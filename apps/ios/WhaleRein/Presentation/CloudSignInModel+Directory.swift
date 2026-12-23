// Directory browsing, connect and host-open presentation for
// `CloudSignInModel`. Split out of the main file to keep both inside the
// architecture gate's per-file budget; access is module-internal because the
// state machine lives in `CloudSignInModel.swift`.

import Foundation

@MainActor
extension CloudSignInModel {

    /// Cold start seeds from Core's cache-first shell publish instead of
    /// re-reading `/client/me` and the directory: the dispatch that publishes
    /// the cached Hosts carries the retained account and, once the control
    /// branch lands, the Cloud directory in the same projection.
    func applyShellRestore(
        account: CloudAccount?,
        logoutPending: Bool,
        directory hosts: [CloudDirectoryHost],
        allowAutoRoute: Bool
    ) async {
        guard prepareForShellRestore() else { return }
        let epoch = connectionEpoch
        apply(.restored(account: account, logoutPending: logoutPending))
        guard let account else { return }
        if !hosts.isEmpty {
            apply(.directoryLoaded(hosts))
        }
        guard allowAutoRoute, !hasAttemptedAutoRoute, !hosts.isEmpty else { return }
        hasAttemptedAutoRoute = true
        switch Self.landingRoute(for: hosts) {
        case .openAuthorized(let host):
            autoOpenedHostId = host.hostId
            onOpenHost?(host.hostId)
        case .autoConnect(let host):
            let token = autoConnectGeneration
            autoConnectingHostName = host.displayName.isEmpty ? host.hostId : host.displayName
            await connect(host, autoRouteToken: token)
            if connectionIsCurrent(epoch: epoch, account: account) {
                autoConnectingHostName = nil
            }
        case .showPicker:
            break
        }
    }

    /// Apply the Cloud directory from a newer shell publish. A user-initiated
    /// directory read that is already fresh or in flight owns the state.
    func applyShellDirectory(_ hosts: [CloudDirectoryHost]) {
        guard !isSigningOut, phase.isSignedIn else { return }
        guard !hosts.isEmpty, !state.directoryRefreshing, !state.directoryFresh else { return }
        apply(.directoryLoaded(hosts))
    }

    static func isHostOnline(_ host: CloudDirectoryHost) -> Bool {
        switch host.access {
        case .authorized(let online), .eligible(let online):
            return online
        case .unavailable:
            return false
        }
    }

    static func landingRoute(for hosts: [CloudDirectoryHost]) -> CloudLandingRoute {
        let onlineHosts = hosts.filter(isHostOnline)
        guard onlineHosts.count == 1, let sole = onlineHosts.first else {
            return .showPicker
        }
        switch sole.access {
        case .authorized:
            return .openAuthorized(sole)
        case .eligible(online: true):
            return .autoConnect(sole)
        case .eligible, .unavailable:
            return .showPicker
        }
    }

    func showAllHosts() {
        guard !isSigningOut else { return }
        autoConnectingHostName = nil
        autoConnectGeneration &+= 1
    }

    func loadDirectory(allowAutoRoute: Bool = false) async {
        guard !isSigningOut, let account = phase.account else { return }
        let epoch = connectionEpoch
        directoryGeneration &+= 1
        let directory = directoryGeneration
        apply(.directoryStarted)
        do {
            let hosts = try await service.cloudHosts()
            guard stillCurrent(),
                  connectionEpoch == epoch,
                  directoryGeneration == directory,
                  phase.account == account
            else { return }
            apply(.directoryLoaded(hosts))
            if allowAutoRoute && !hasAttemptedAutoRoute {
                hasAttemptedAutoRoute = true
                switch Self.landingRoute(for: hosts) {
                case .openAuthorized(let host):
                    autoOpenedHostId = host.hostId
                    onOpenHost?(host.hostId)
                case .autoConnect(let host):
                    let token = autoConnectGeneration
                    autoConnectingHostName = host.displayName.isEmpty ? host.hostId : host.displayName
                    await connect(host, autoRouteToken: token)
                    if connectionIsCurrent(epoch: epoch, account: account) {
                        autoConnectingHostName = nil
                    }
                case .showPicker:
                    break
                }
            }
        } catch {
            guard stillCurrent(),
                  connectionEpoch == epoch,
                  directoryGeneration == directory,
                  phase.account == account
            else { return }
            let code = Self.code(for: error)
            if Self.isAuthorizationFailure(code) {
                endAuthorizedSession()
            } else {
                apply(.directoryFailed(code))
            }
        }
    }

    /// Opens an authorized computer. An eligible or unavailable row never calls
    /// the open callback; connecting is a separate Core-confirmed action.
    func openHost(_ host: CloudDirectoryHost) {
        guard !isSigningOut,
              state.directoryFresh,
              case .signedIn = phase,
              case .authorized = host.access,
              let current = directory.hosts.first(where: {
                  $0.hostId == host.hostId
              }),
              case .authorized = current.access
        else { return }
        autoConnectGeneration &+= 1
        hostOpenGeneration &+= 1
        autoOpenedHostId = host.hostId
        onOpenHost?(host.hostId)
    }

    /// Connects an eligible computer through Core and opens it as soon as Core
    /// confirms enrollment and the device grant.
    func connect(_ host: CloudDirectoryHost, autoRouteToken: UInt64? = nil) async {
        guard !isSigningOut,
              state.directoryFresh,
              case .signedIn(let account) = phase,
              let current = directory.hosts.first(where: {
                  $0.hostId == host.hostId
              }),
              current.access == .eligible(online: true)
        else { return }
        guard isConnectingHostId == nil else { return }
        let epoch = connectionEpoch
        let openGeneration = hostOpenGeneration
        apply(.connectStarted(host.hostId))
        do {
            let confirmed = try await service.connectCloud(hostId: host.hostId)
            guard connectionIsCurrent(epoch: epoch, account: account) else {
                return
            }
            await loadDirectory(allowAutoRoute: false)
            guard connectionIsCurrent(epoch: epoch, account: account) else {
                return
            }
            apply(.connectFinished)
            guard state.directoryFresh,
                  confirmed.hostId == host.hostId,
                  let current = directory.hosts.first(where: {
                      $0.hostId == confirmed.hostId
                  })
            else {
                return
            }
            if case .unavailable = current.access { return }
            if let autoRouteToken, autoRouteToken != autoConnectGeneration {
                return
            }
            guard openGeneration == hostOpenGeneration else { return }
            if autoRouteToken != nil {
                autoOpenedHostId = host.hostId
            }
            onOpenHost?(host.hostId)
        } catch {
            guard connectionIsCurrent(epoch: epoch, account: account) else {
                return
            }
            let code = Self.code(for: error)
            if Self.isAuthorizationFailure(code) {
                endAuthorizedSession()
            } else {
                apply(.connectFailed(code))
                if code == .deviceQuotaExceeded {
                    pendingConnectHostAfterDeviceRemoval = host
                    isPresentingDevicesSheet = true
                    Task { await loadDevices() }
                }
            }
        }
    }

    func resetDeviceManagementState() {
        devicesGeneration &+= 1
        devices = []
        deviceLimit = 0
        activeDeviceCount = 0
        isLoadingDevices = false
        revokingDeviceId = nil
        devicesErrorCode = nil
        isPresentingDevicesSheet = false
        pendingConnectHostAfterDeviceRemoval = nil
        removingHostId = nil
    }

    /// Active devices shown by the signed-in device sheet.
    var activeDevices: [CloudClientDevice] {
        devices.filter(\.isActive)
    }

    /// What the signed-in device sheet renders for the current read state.
    /// A failed read with no rows is `unavailable`, never `empty`, so an
    /// offline or failing directory does not masquerade as an empty workspace.
    var devicesPresentation: CloudDevicesPresentation {
        if !activeDevices.isEmpty { return .list }
        if let devicesErrorCode { return .unavailable(devicesErrorCode) }
        return isLoadingDevices ? .loading : .empty
    }

    func openDevicesSheet() {
        guard case .signedIn = phase, !isSigningOut else { return }
        isPresentingDevicesSheet = true
        Task { await loadDevices() }
    }

    func loadDevices() async {
        _ = await fetchDevices()
    }

    /// Reads the signed-in device directory and publishes it only while this is
    /// still the newest device read for the current connection and account.
    ///
    /// Returns the read directory when it was applied; a superseded or fenced
    /// read returns nil. Revocation-triggered refreshes use the same fence as
    /// plain refreshes so a slow pre-revoke response can never overwrite a
    /// post-revoke list or clear a newer read's loading state.
    @discardableResult
    private func fetchDevices() async -> CloudDeviceDirectory? {
        guard case .signedIn(let account) = phase, !isSigningOut else { return nil }
        let epoch = connectionEpoch
        devicesGeneration &+= 1
        let generation = devicesGeneration
        isLoadingDevices = true
        devicesErrorCode = nil
        do {
            let directory = try await service.cloudDevices()
            guard connectionIsCurrent(epoch: epoch, account: account),
                  devicesGeneration == generation
            else { return nil }
            devices = directory.devices
            deviceLimit = directory.limit
            activeDeviceCount = directory.activeCount
            isLoadingDevices = false
            return directory
        } catch {
            guard connectionIsCurrent(epoch: epoch, account: account),
                  devicesGeneration == generation
            else { return nil }
            isLoadingDevices = false
            let code = Self.code(for: error)
            if Self.isAuthorizationFailure(code) {
                isPresentingDevicesSheet = false
                endAuthorizedSession()
            } else {
                devicesErrorCode = code
            }
            return nil
        }
    }

    func revokeDevice(_ device: CloudClientDevice) async {
        guard case .signedIn(let account) = phase, !isSigningOut else { return }
        guard revokingDeviceId == nil else { return }
        let epoch = connectionEpoch
        revokingDeviceId = device.clientId
        devicesErrorCode = nil
        defer { revokingDeviceId = nil }
        do {
            try await service.revokeCloudDevice(clientId: device.clientId)
            guard connectionIsCurrent(epoch: epoch, account: account) else { return }
            // The post-revoke list goes through the shared device fence: a
            // slower pre-revoke refresh that returns later is dropped.
            _ = await fetchDevices()
            guard connectionIsCurrent(epoch: epoch, account: account) else { return }
            if let pendingHost = pendingConnectHostAfterDeviceRemoval,
               deviceLimit == 0 || activeDeviceCount < deviceLimit
            {
                pendingConnectHostAfterDeviceRemoval = nil
                isPresentingDevicesSheet = false
                await connect(pendingHost)
            }
        } catch {
            guard connectionIsCurrent(epoch: epoch, account: account) else { return }
            let code = Self.code(for: error)
            if Self.isAuthorizationFailure(code) {
                isPresentingDevicesSheet = false
                endAuthorizedSession()
            } else {
                devicesErrorCode = code
            }
        }
    }

    func removeHost(_ host: CloudDirectoryHost) async {
        guard case .signedIn(let account) = phase, !isSigningOut else { return }
        guard removingHostId == nil else { return }
        let epoch = connectionEpoch
        removingHostId = host.hostId
        defer { removingHostId = nil }
        do {
            try await service.removeCloudHost(hostId: host.hostId)
            guard connectionIsCurrent(epoch: epoch, account: account) else { return }
            await loadDirectory(allowAutoRoute: false)
        } catch {
            guard connectionIsCurrent(epoch: epoch, account: account) else { return }
            let code = Self.code(for: error)
            if Self.isAuthorizationFailure(code) {
                endAuthorizedSession()
            } else {
                apply(.errorRaised(code))
            }
        }
    }
}
