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
    /// Presentation-only connect marker: Core publishes the connect result in
    /// one transition, so the row progress is local UI.
    private(set) var connectingHostId: String?

    // MARK: Device-management sheet presentation
    //
    // Which sheet is open and which row is busy are UI. The device list, the
    // quota, the retry sequence and the scoped failure record are Core's.

    var isLoadingDevices = false
    var revokingDeviceId: String?
    /// Fallback when a device dispatch throws before Core records a scoped
    /// `devices` failure in `CloudSnapshot`.
    private var fallbackDevicesErrorCode: ErrorCode?
    var devicesErrorCode: ErrorCode? {
        owner?.coreFailure(for: .devices) ?? fallbackDevicesErrorCode
    }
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
    /// Presentation-only fence for directory reads: a slower older read must
    /// not clear a newer read's failure, stop its spinner, or land again.
    private var directoryFence: UInt64 = 0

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
        if let errorCode = owner.directoryFailureCode { return .unavailable(errorCode) }
        return owner.projection.directoryFresh ? .empty : .loading
    }

    /// The directory banner reads the local dispatch error, or Core's retained
    /// directory-scoped failure when rows are still visible but stale. That
    /// keeps the banner and the paired-root switcher feedback on one failure.
    var errorKey: L10nKey? {
        guard let owner else { return nil }
        if let errorCode = owner.errorCode { return errorCode.errorKey }
        // With no retained rows the unavailable surface already renders Core's
        // failure; the banner is only for stale rows that stay actionable-less.
        guard !owner.projection.directory.isEmpty else { return nil }
        return owner.coreFailure(for: .directory)?.errorKey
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
        connectingHostId = nil
        isPresentingDevicesSheet = false
        revokingDeviceId = nil
        removingHostId = nil
        isLoadingDevices = false
        fallbackDevicesErrorCode = nil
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
            // Core's base landing can still reflect raw Cloud presence; never
            // auto-open a row the projected Host connection says is unreachable
            // (CC-2 remains the Core owner of the landing rule itself).
            guard CloudDirectoryRowPresentation.canAutoOpen(host) else { return }
            open(hostId: host.hostId)
        case .autoConnect(let hostId):
            guard let host = owner.projection.directory.first(where: { $0.hostId == hostId }) else {
                return
            }
            guard CloudDirectoryRowPresentation.canAutoConnect(host) else { return }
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
        directoryFence &+= 1
        let fence = directoryFence
        isRefreshing = true
        do {
            try await owner.bridge.cloudHosts()
            // A newer read owns the spinner, error and landing decision. Core
            // already drops a superseded commit; never let the older call's
            // success clear the newer outcome or land a second time.
            guard owner.stillCurrent(), directoryFence == fence else { return }
            isRefreshing = false
            if owner.reconcileAccountReset() { return }
            owner.errorCode = nil
            guard allowAutoRoute, owner.projection.phase == .signedIn else { return }
            await land()
        } catch {
            guard owner.stillCurrent(), directoryFence == fence else { return }
            isRefreshing = false
            if owner.reconcileAccountReset() { return }
            guard owner.projection.phase == .signedIn else { return }
            let code = CloudSignInModel.code(for: error)
            if owner.projection.directory.isEmpty {
                // No usable rows: the unavailable surface reads Core's
                // directory-scoped record; keep the retained-rows banner clear
                // unless Core did not record the failure itself.
                owner.errorCode = owner.coreFailure(for: .directory) == nil ? code : nil
            } else {
                // Retained rows stay visible; the banner reports the failure.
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
              let current = owner.projection.directory.first(where: { $0.hostId == host.hostId }),
              CloudDirectoryRowPresentation.canConnect(current)
        else { return }
        let epoch = autoRouteFence
        connectingHostId = host.hostId
        owner.errorCode = nil
        defer { connectingHostId = nil }
        do {
            try await owner.bridge.connectCloud(hostId: host.hostId)
            guard owner.stillCurrent() else { return }
            if owner.reconcileAccountReset() { return }
            // Core refreshed the directory after the confirmed grant; open this
            // computer whenever Core reports it authorized (even when other
            // computers are online so `landing` remains `.showPicker`). If
            // Central's directory has not converged yet, surface an actionable
            // error rather than silently bouncing back to the picker.
            guard autoRouteFence == epoch else { return }
            if owner.projection.directoryFresh,
               case .authorized = Self.access(of: host.hostId, in: owner.projection.directory) {
                open(hostId: host.hostId)
            } else {
                owner.errorCode = .unavailable
            }
        } catch {
            guard owner.stillCurrent() else { return }
            if owner.reconcileAccountReset() { return }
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
        fallbackDevicesErrorCode = nil
        do {
            try await owner.bridge.cloudDevices()
            guard owner.stillCurrent(), devicesFence == fence else { return }
            isLoadingDevices = false
            _ = owner.reconcileAccountReset(dismissDevicesSheet: true)
        } catch {
            guard owner.stillCurrent(), devicesFence == fence else { return }
            isLoadingDevices = false
            if owner.reconcileAccountReset(dismissDevicesSheet: true) { return }
            guard owner.projection.phase == .signedIn else { return }
            if owner.coreFailure(for: .devices) == nil {
                fallbackDevicesErrorCode = CloudSignInModel.code(for: error)
            }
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
        fallbackDevicesErrorCode = nil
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
            if owner.reconcileAccountReset(dismissDevicesSheet: true) { return }
            // Core already refreshes `CloudSnapshot.devices` before returning
            // from `CloudRevokeDevice`; no second round-trip is needed.
            isLoadingDevices = false
            guard devicesFence == fence else { return }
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
            if owner.reconcileAccountReset(dismissDevicesSheet: true) { return }
            guard owner.projection.phase == .signedIn else { return }
            if owner.coreFailure(for: .devices) == nil {
                fallbackDevicesErrorCode = CloudSignInModel.code(for: error)
            }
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
            if owner.reconcileAccountReset() { return }
            await loadDirectory()
        } catch {
            guard owner.stillCurrent() else { return }
            if owner.reconcileAccountReset() { return }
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

/// Projected sections for the Cloud computer directory.
struct CloudDirectorySections: Equatable {
    let online: [CloudDirectoryHostEntry]
    let offline: [CloudDirectoryHostEntry]

    var onlineCount: Int { online.count }
    var offlineCount: Int { offline.count }
}

/// Grouping and action eligibility for one Cloud-directory row.
///
/// Core resolves `displayed_online`, `display_state` and `can_remove` once by
/// joining Cloud presence with this device's Host connection; the raw `online`
/// and `CloudHostAccess` associated `online` bits are Cloud summary presence
/// only and can disagree with the device's reachability. Sections and action
/// gates therefore read the projected fields.
enum CloudDirectoryRowPresentation {
    static func sections(_ hosts: [CloudDirectoryHostEntry]) -> CloudDirectorySections {
        CloudDirectorySections(
            online: hosts.filter(\.displayedOnline),
            offline: hosts.filter { !$0.displayedOnline }
        )
    }

    static func canConnect(_ host: CloudDirectoryHostEntry) -> Bool {
        guard case .eligible = host.access else { return false }
        return host.displayedOnline
    }

    static func canActivate(_ host: CloudDirectoryHostEntry) -> Bool {
        switch host.access {
        case .authorized: return true
        case .eligible: return host.displayedOnline
        case .unavailable: return false
        }
    }

    static func canAutoOpen(_ host: CloudDirectoryHostEntry) -> Bool {
        guard case .authorized = host.access else { return false }
        return host.displayedOnline
    }

    static func canAutoConnect(_ host: CloudDirectoryHostEntry) -> Bool {
        canConnect(host)
    }
}
