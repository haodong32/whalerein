// Deterministic generated-record fixtures for presentation model tests.
//
// Core's UniFFI records are constructible values, so a model test builds the
// exact projection Core would publish instead of re-deriving it through a
// hand-written service double.

import Foundation
import WhaleReinMobile
@testable import WhaleRein

enum ProjectionFixtures {
    static func shell(
        revision: UInt64 = 1,
        push: PushSnapshot = PushSnapshot(
            registration: nil,
            syncPending: false,
            lastErrorCode: nil,
            liveActivity: nil,
            registrationReady: false
        ),
        auth: AuthState = .paired,
        access: AccessState = .none,
        hosts: [HostRow] = [],
        activeHost: String? = nil,
        defaultHost: String? = nil,
        lastSession: LastSessionRef? = nil,
        landing: ShellLandingState = .unpaired,
        loading: Bool = false,
        service: InstanceServiceKind = .cloud,
        configPath: String = "/tmp/config.toml",
        dataDir: String = "/tmp",
        testingEnvironment: String? = nil,
        instanceId: String? = "cloud-production",
        accountPhase: InstanceAccountState = .signedIn,
        remoteSignoutPending: Bool = false,
        deviceAccessState: InstanceDeviceAccess = .ready,
        cloud: CloudSnapshot = .empty,
        pairing: PairingSnapshot = PairingSnapshot(loading: false, prompt: nil, outcome: nil),
        sessionAlerts: [SessionAlertEvent] = [],
        activeActivity: ActivityProjection? = nil
    ) -> ShellSnapshot {
        ShellSnapshot(
            revision: revision,
            push: push,
            auth: auth,
            access: access,
            hosts: hosts,
            activeHost: activeHost,
            defaultHost: defaultHost,
            defaultHostResetReason: nil,
            lastSession: lastSession,
            landing: landing,
            loading: loading,
            error: nil,
            recovery: [],
            service: service == .cloud ? "whalerein_cloud" : "standalone",
            serviceKind: service,
            configPath: configPath,
            dataDir: dataDir,
            testingEnvironment: testingEnvironment,
            instanceId: instanceId,
            accountState: accountPhase == .signedIn
                ? "signed_in"
                : (accountPhase == .signedOut ? "signed_out" : "not_applicable"),
            accountPhase: accountPhase,
            remoteSignoutPending: remoteSignoutPending,
            deviceAccess: "ready",
            deviceAccessState: deviceAccessState,
            lastRevocationState: nil,
            cloud: cloud,
            pairing: pairing,
            retainedOperations: [],
            pendingOperations: [],
            cachedMessage: nil,
            lastReadMessage: nil,
            sessionAlerts: sessionAlerts,
            activeActivity: activeActivity
        )
    }

    static func cloud(
        phase: CloudPhase = .signedOut,
        account: CloudAccountProfile? = nil,
        logoutPending: Bool = false,
        environment: String = "production",
        directory: [CloudDirectoryHostEntry] = [],
        directoryFresh: Bool = false,
        landing: CloudLandingAction = .showPicker,
        devices: [CloudClientDeviceInfo] = [],
        deviceLimit: UInt32 = 0,
        activeDeviceCount: UInt32 = 0,
        connectingHostId: String? = nil,
        lastConnect: CloudConnectOutcome? = nil,
        removalRetry: CloudDeviceRemovalRetry? = nil,
        authAttempt: CloudAuthAttemptInfo? = nil
    ) -> CloudSnapshot {
        CloudSnapshot(
            loading: false,
            platform: "ios",
            environment: environment,
            phase: phase,
            authAttempt: authAttempt,
            account: account,
            logoutPending: logoutPending,
            currentSessionId: nil,
            sessions: [],
            directory: directory,
            directoryFresh: directoryFresh,
            landing: landing,
            devices: devices,
            deviceLimit: deviceLimit,
            activeDeviceCount: activeDeviceCount,
            connectingHostId: connectingHostId,
            lastConnect: lastConnect,
            removalRetry: removalRetry,
            lastRevocationState: nil,
            error: nil,
            errorScope: nil
        )
    }
}
