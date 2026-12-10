// Live selected-instance status and default-computer adapter.
//
// The shell snapshot is the authoritative projection: Core reads the persisted
// status and default Host, and the app-state controller applies the user
// intent. A binding call never needs to expose a second status surface.

import Foundation
import WhaleReinMobile

extension LiveSessionService: InstanceStatusService {
    func instanceStatus() async throws -> InstanceStatus {
        let bridge = try requireAppState()
        try await dispatch(bridge, .refreshShell)
        try await settle(bridge)
        return Self.map(status: bridge)
    }

    func defaultHost() async throws -> String? {
        let bridge = try requireAppState()
        try await dispatch(bridge, .refreshShell)
        try await settle(bridge)
        return bridge.shell?.defaultHost
    }

    func selectDefaultHost(hostId: String) async throws {
        let bridge = try requireAppState()
        try await dispatch(bridge, .selectDefaultHost(hostId: hostId))
        try await settle(bridge)
    }

    func currentCloudSessionId() async throws -> String? {
        let bridge = try requireAppState()
        try await dispatch(bridge, .refreshShell)
        try await settle(bridge)
        return bridge.shell?.cloud.currentSessionId
    }

    private func dispatch(_ bridge: AppStateBridge, _ action: AppAction) async throws {
        do {
            try await bridge.dispatch(action)
        } catch let error as FfiError {
            throw SessionServiceError(Self.appErrorCode(error.code))
        }
    }

    /// The observer hop lands on the main actor; refresh once so a caller that
    /// reads the projection immediately sees the action's result.
    private func settle(_ bridge: AppStateBridge) async throws {
        await Task.yield()
        bridge.refreshAll()
    }

    private static func map(status bridge: AppStateBridge) -> InstanceStatus {
        let shell = bridge.shell
        return InstanceStatus(
            service: InstanceServiceKind(rawValue: shell?.service ?? "") ?? .standalone,
            testingEnvironment: shell?.testingEnvironment,
            instanceId: shell?.instanceId,
            accountState: InstanceAccountState(rawValue: shell?.accountState ?? "") ?? .signedOut,
            remoteSignoutPending: shell?.remoteSignoutPending ?? false,
            defaultHost: shell?.defaultHost,
            deviceAccess: InstanceDeviceAccess(rawValue: shell?.deviceAccess ?? "") ?? .unavailable,
            configPath: shell?.configPath ?? "",
            dataDir: shell?.dataDir ?? ""
        )
    }
}
