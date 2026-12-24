// Cloud host directory, landing, connect and device-sheet presentation.
//
// `CloudSignInModel` is the parent: it owns the sign-in state machine, the
// projection sync and the OAuth system-sheet glue. This child model owns the
// directory and device-management presentation that the signed-in screens read,
// so the parent file stays inside the architecture gate's model-group budget.
//
// Core owns the landing rule (`CloudSnapshot.landing`), directory freshness,
// the confirmed connect, the device list, the quota and the held retry. This
// model performs Core's landing decision, renders the device-management sheet
// and dispatches user intents; it never sequences a retry or derives a Host
// decision.

import Foundation
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class CloudDirectoryModel {
    /// The sign-in model that composes this presentation. The parent owns the
    /// child strongly, so the back-reference is weak to avoid a retain cycle;
    /// it is assigned once, immediately after construction.
    @ObservationIgnored private weak var owner: CloudSignInModel?

    /// Presentation-only spinner for a directory dispatch. Core owns the read
    /// and the freshness; the controller publishes its completion in one
    /// transition, so this never gates a decision.
    var isRefreshing = false
    /// A directory read failed while no rows were retained. The unavailable
    /// surface renders this code; the banner stays reserved for a failed
    /// refresh that kept rows, matching the previous single-message surface.
    var readErrorCode: ErrorCode?
    /// Presentation-only connect marker: Core publishes the connect result in
    /// one transition, so the row progress is local UI.
    private(set) var connectingHostId: String?

    // MARK: Device-management sheet presentation
    //
    // Which sheet is open, which row is busy and the last scoped error are UI.
    // The device list, the quota and the retry sequence are Core's.

    var isLoadingDevices = false
    var revokingDeviceId: String?
    var devicesErrorCode: ErrorCode?
    var devicesErrorKey: L10nKey? {
        devicesErrorCode.map { $0.errorKey(surface: .cloudService) }
    }
    var isPresentingDevicesSheet = false
    var removingHostId: String?

    /// Presentation-only fence for the auto-route callback: opening another
    /// computer or asking for the full picker invalidates a completion that is
    /// still in flight. Core keeps owning the connect itself.
    private var autoRouteFence: UInt64 = 0
    /// Presentation-only fence for device-list reads: a slower pre-revoke list
    /// must not replace the post-revoke one.
    private var devicesFence: UInt64 = 0

    /// Bind the parent after both objects exist.
    func attach(owner: CloudSignInModel) {
        self.owner = owner
    }

    // MARK: - Projection

    /// Directory rows and load state. Core projects the rows and the freshness;
    /// the presentation only decides which surface to render.
    var state: CloudDirectoryState {
        guard let owner, owner.projection.phase == .signedIn else { return .idle }
        if !owner.projection.directory.isEmpty { return .loaded(owner.projection.directory) }
        if isRefreshing { return .loading }
        if let readErrorCode { return .unavailable(readErrorCode) }
        if let errorCode = owner.errorCode { return .unavailable(errorCode) }
        return owner.projection.directoryFresh ? .empty : .loading
    }

    var errorKey: L10nKey? {
        owner?.errorCode.map { $0.errorKey }
    }

    /// Core decides whether the visible rows may be acted on.
    var isFresh: Bool { owner?.projection.directoryFresh ?? false }

    var isConnectingHostId: String? {
        connectingHostId ?? owner?.projection.connectingHostId
    }
    /// Computer whose device-quota connect Core will retry after a removal.
    var removalRetryHostId: String? { owner?.projection.removalRetry?.hostId }

    var devices: [CloudClientDeviceInfo] { owner?.projection.devices ?? [] }
    var deviceLimit: UInt32 { owner?.projection.deviceLimit ?? 0 }
    var activeDeviceCount: UInt32 { owner?.projection.activeDeviceCount ?? 0 }
    var activeDevices: [CloudClientDeviceInfo] { devices.filter(\.isActive) }

    /// What the signed-in device sheet renders for the current read state.
    /// A failed read with no rows is `unavailable`, never `empty`, so an
    /// offline or failing directory does not masquerade as an empty workspace.
    var devicesPresentation: CloudDevicesPresentation {
        if !activeDevices.isEmpty { return .list }
        if let devicesErrorCode { return .unavailable(devicesErrorCode) }
        return isLoadingDevices ? .loading : .empty
    }

    // MARK: - Session presentation

    /// Reset every directory/device presentation flag after Core ended the
    /// signed-in account. The parent keeps the sign-in and routing flags.
    func clearSessionPresentation() {
        readErrorCode = nil
        connectingHostId = nil
        isPresentingDevicesSheet = false
        revokingDeviceId = nil
        removingHostId = nil
        isLoadingDevices = false
        devicesErrorCode = nil
    }

    // MARK: - Landing and directory

    /// Perform Core's landing decision once for the current projection.
    ///
    /// A completed directory read is the only landing trigger, so a failed
    /// connect cannot loop: Core decides, the presentation acts once.
    func land() async {
        guard let owner,
              owner.projection.phase == .signedIn,
              owner.projection.directoryFresh
        else { return }
        switch owner.projection.landing {
        case .showPicker:
            return
        case .openAuthorized(let hostId):
            guard let host = owner.projection.directory.first(where: { $0.hostId == hostId }) else {
                return
            }
            open(hostId: host.hostId)
        case .autoConnect(let hostId):
            guard let host = owner.projection.directory.first(where: { $0.hostId == hostId }) else {
                return
            }
            let token = autoRouteFence
            owner.autoConnectingHostName = Self.displayLabel(for: host)
            await connect(host)
            guard owner.stillCurrent(), autoRouteFence == token else { return }
            owner.autoConnectingHostName = nil
        }
    }

    /// Refresh Core's Cloud directory.
    ///
    /// `allowAutoRoute` is set only by the launch/sign-in entry points: they act
    /// on the projection the read publishes. A pushed projection
    /// (`applyShellDirectory`) never routes on its own.
    func loadDirectory(allowAutoRoute: Bool = false) async {
        guard let owner, !owner.isSigningOut, owner.projection.phase == .signedIn else { return }
        isRefreshing = true
        defer { isRefreshing = false }
        do {
            try await owner.bridge.cloudHosts()
            guard owner.stillCurrent() else { return }
            if owner.syncProjection() {
                owner.onSignedOut?()
                return
            }
            owner.errorCode = nil
            readErrorCode = nil
            guard allowAutoRoute, owner.projection.phase == .signedIn else { return }
            await land()
        } catch {
            guard owner.stillCurrent() else { return }
            if owner.syncProjection() {
                owner.onSignedOut?()
                return
            }
            guard owner.projection.phase == .signedIn else { return }
            let code = CloudSignInModel.code(for: error)
            if owner.projection.directory.isEmpty {
                // No usable rows: the unavailable surface owns the message.
                readErrorCode = code
                owner.errorCode = nil
            } else {
                // Retained rows stay visible; the banner reports the failure.
                readErrorCode = nil
                owner.errorCode = code
            }
        }
    }

    /// Explicit refresh of the directory. Never changes the signed-in account.
    func refreshDirectory() async {
        await loadDirectory()
    }

    /// Opens an authorized computer. An eligible or unavailable row never calls
    /// the open callback; connecting is a separate Core-confirmed action.
    func openHost(_ host: CloudDirectoryHostEntry) {
        guard let owner,
              !owner.isSigningOut,
              owner.projection.phase == .signedIn,
              owner.projection.directoryFresh,
              case .authorized = Self.access(of: host.hostId, in: owner.projection.directory)
        else { return }
        open(hostId: host.hostId)
    }

    /// The user asked for the full picker: stop rendering auto-connect progress
    /// and invalidate its open callback. Core still owns the connect.
    func showAllHosts() {
        guard let owner, !owner.isSigningOut else { return }
        autoRouteFence &+= 1
        owner.autoConnectingHostName = nil
    }

    /// Connects an eligible computer through Core and opens it once Core's
    /// projection reports the confirmed grant.
    func connect(_ host: CloudDirectoryHostEntry) async {
        guard let owner,
              !owner.isSigningOut,
              owner.projection.phase == .signedIn,
              owner.projection.directoryFresh,
              isConnectingHostId == nil,
              Self.access(of: host.hostId, in: owner.projection.directory) == .eligible(online: true)
        else { return }
        let epoch = autoRouteFence
        connectingHostId = host.hostId
        owner.errorCode = nil
        defer { connectingHostId = nil }
        do {
            try await owner.bridge.connectCloud(hostId: host.hostId)
            guard owner.stillCurrent() else { return }
            if owner.syncProjection() {
                owner.onSignedOut?()
                return
            }
            // Core refreshed the directory after the confirmed grant; opening
            // is the same landing rule over the new projection.
            guard autoRouteFence == epoch,
                  case .openAuthorized(let hostId) = owner.projection.landing,
                  hostId == host.hostId
            else { return }
            open(hostId: hostId)
        } catch {
            guard owner.stillCurrent() else { return }
            if owner.syncProjection() {
                owner.onSignedOut?()
                return
            }
            let code = CloudSignInModel.code(for: error)
            owner.errorCode = code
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
        guard let owner, owner.projection.phase == .signedIn, !owner.isSigningOut else {
            return
        }
        isPresentingDevicesSheet = true
        Task { await loadDevices() }
    }

    func loadDevices() async {
        guard let owner, owner.projection.phase == .signedIn, !owner.isSigningOut else {
            return
        }
        devicesFence &+= 1
        let fence = devicesFence
        isLoadingDevices = true
        devicesErrorCode = nil
        do {
            try await owner.bridge.cloudDevices()
            guard owner.stillCurrent(), devicesFence == fence else { return }
            isLoadingDevices = false
            if owner.syncProjection() {
                isPresentingDevicesSheet = false
                owner.onSignedOut?()
            }
        } catch {
            guard owner.stillCurrent(), devicesFence == fence else { return }
            isLoadingDevices = false
            if owner.syncProjection() {
                isPresentingDevicesSheet = false
                owner.onSignedOut?()
                return
            }
            guard owner.projection.phase == .signedIn else { return }
            devicesErrorCode = CloudSignInModel.code(for: error)
        }
    }

    /// Revoke one signed-in device.
    ///
    /// When Core holds a device-quota connect retry, this dispatch is the whole
    /// recovery: Core retries the connect inside the confirmed removal and
    /// publishes the result. The presentation only renders progress and acts on
    /// the resulting landing projection.
    func revokeDevice(_ device: CloudClientDeviceInfo) async {
        guard let owner,
              owner.projection.phase == .signedIn,
              !owner.isSigningOut,
              revokingDeviceId == nil
        else { return }
        revokingDeviceId = device.clientId
        devicesErrorCode = nil
        // Core performs the held retry inside the confirmed removal. Capture
        // the computer it will reconnect so this can open the result.
        let retryHostId = owner.projection.removalRetry?.hostId
        if let retryHostId {
            // Show the held retry as an in-progress connect while the removal
            // and Core's retry run. The sequence itself stays in Core.
            owner.autoConnectingHostName = Self.displayLabel(
                forHostId: retryHostId,
                in: owner.projection.directory
            )
        }
        defer {
            revokingDeviceId = nil
            owner.autoConnectingHostName = nil
        }
        devicesFence &+= 1
        let fence = devicesFence
        do {
            try await owner.bridge.revokeCloudDevice(clientId: device.clientId)
            guard owner.stillCurrent() else { return }
            if owner.syncProjection() {
                isPresentingDevicesSheet = false
                owner.onSignedOut?()
                return
            }
            guard devicesFence == fence else { return }
            _ = await refreshDevicesQuietly(owner: owner)
            isLoadingDevices = false
            guard owner.stillCurrent(), devicesFence == fence else { return }
            guard let retryHostId, owner.projection.removalRetry == nil else { return }
            isPresentingDevicesSheet = false
            // Core retried the held connect; open exactly that computer once
            // Core reports it confirmed.
            if owner.projection.lastConnect?.hostId == retryHostId,
               owner.projection.directoryFresh,
               case .authorized = Self.access(of: retryHostId, in: owner.projection.directory) {
                open(hostId: retryHostId)
            }
        } catch {
            guard owner.stillCurrent(), devicesFence == fence else { return }
            if owner.syncProjection() {
                isPresentingDevicesSheet = false
                owner.onSignedOut?()
                return
            }
            guard owner.projection.phase == .signedIn else { return }
            devicesErrorCode = CloudSignInModel.code(for: error)
        }
    }

    func removeHost(_ host: CloudDirectoryHostEntry) async {
        guard let owner,
              owner.projection.phase == .signedIn,
              !owner.isSigningOut,
              removingHostId == nil
        else { return }
        removingHostId = host.hostId
        defer { removingHostId = nil }
        do {
            try await owner.bridge.removeCloudHost(hostId: host.hostId)
            guard owner.stillCurrent() else { return }
            if owner.syncProjection() {
                owner.onSignedOut?()
                return
            }
            await loadDirectory()
        } catch {
            guard owner.stillCurrent() else { return }
            if owner.syncProjection() {
                owner.onSignedOut?()
                return
            }
            guard owner.projection.phase == .signedIn else { return }
            owner.errorCode = CloudSignInModel.code(for: error)
        }
    }

    // MARK: - Internals

    /// Called by `land`/`connect` after Core confirms the grant.
    private func open(hostId: String) {
        autoRouteFence &+= 1
        owner?.autoOpenedHostId = hostId
        owner?.onOpenHost?(hostId)
    }

    /// Refresh the device list for the recovery flow without surfacing a second
    /// error over the removal result.
    private func refreshDevicesQuietly(owner: CloudSignInModel) async -> Bool {
        do {
            try await owner.bridge.cloudDevices()
            guard owner.stillCurrent() else { return false }
            if owner.syncProjection() { owner.onSignedOut?() }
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
