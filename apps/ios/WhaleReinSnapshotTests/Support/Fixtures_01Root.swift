// Deterministic fixtures for bucket `01-root`: the root-level blocking screens,
// the conversation-root placeholder, and the root chrome overlays.
//
// The root views are plain SwiftUI views over a thin `AppRuntime` shell. Every
// fixture here builds that shell from the in-memory Debug configuration (no
// Keychain, no Core bridge, no filesystem state beyond a throwaway directory)
// and then assigns the single state field the view reads. The fixed clock and
// locale come from `SnapshotFixtures`; nothing in this file reads the wall clock.
//
// The Rust Core bridge is only created for the `rootContent == .restoring`
// snapshot: that branch is gated on `bridge != nil`. All other root states are
// shell-level projections (`rootState`, `activeInstance`, `bootstrapError`,
// `revocationForgetError`) and render without any bridge.

import Foundation
import WhaleReinMobile

@testable import WhaleRein

@MainActor
enum RootBucketFixtures {
    static let appVersion = "0.1.0"

    // MARK: - Runtime shells

    /// One `AppRuntime` shell for the given active service instance.
    ///
    /// The runtime's data directory is a deterministic temporary directory that
    /// is never rendered; `AppRuntime.init` only resolves paths and models from
    /// it, so reusing one directory across fixtures keeps the snapshots
    /// independent of the test process's sandbox path.
    static func runtime(
        activeInstance: FixtureInstance = .standalone,
        bridge: AppStateBridge? = nil,
        bootstrapError: AppErrorCode? = nil
    ) -> AppRuntime {
        let directory = fixtureDirectory()
        let configuration = AppConfigurationStore(
            fixture: AppConfiguration.fixture(
                documentURL: directory.appendingPathComponent("app.json"),
                activeInstanceID: activeInstance.instanceId
            )
        )
        let environment = AppEnvironment(
            appVersion: appVersion,
            dataDirectory: directory,
            scenario: .normal,
            clock: SystemClock(),
            uuid: { SnapshotFixtures.uuid(0) },
            configuration: configuration,
            activeInstance: configuration.activeInstance,
            usesFixtures: true,
            bridgeFactory: { _ in throw SessionServiceError(.configuration) }
        )
        return AppRuntime(
            environment: environment,
            bridge: bridge,
            bootstrapError: bootstrapError
        )
    }

    static func fixtureDirectory() -> URL {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("whalerein-snapshot-01-root", isDirectory: true)
        try? FileManager.default.createDirectory(
            at: directory, withIntermediateDirectories: true
        )
        return directory
    }

    /// Root shell whose `rootState` is the only non-default field.
    static func state(
        _ rootState: RootState,
        activeInstance: FixtureInstance = .standalone,
        bootstrapError: AppErrorCode? = nil
    ) -> AppRuntime {
        let runtime = runtime(
            activeInstance: activeInstance,
            bootstrapError: bootstrapError
        )
        runtime.rootState = rootState
        return runtime
    }

    /// Root shell for the revoked screen, optionally with a failed Forget result.
    static func revokedRuntime(
        activeInstance: FixtureInstance = .standalone,
        forgetError: AppErrorCode? = nil
    ) -> AppRuntime {
        let runtime = state(.revoked, activeInstance: activeInstance)
        runtime.revocationForgetError = forgetError
        return runtime
    }

    /// Root shell whose computed `rootContent` is `.restoring`.
    ///
    /// `rootContent` only reports `.restoring` while a bridge exists and the
    /// first launch restore has not finished, so this fixture needs a Core
    /// scenario bridge. It is never started: the owning test renders the root
    /// with `settle: .none`, which is enough to lay the restoring surface out
    /// and keeps the async bootstrap from mutating the snapshot.
    static func restoringRuntime() throws -> AppRuntime {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let runtime = runtime(bridge: bridge)
        runtime.rootState = .restoring
        runtime.didFinishLaunchRestore = false
        return runtime
    }

    /// Root shell rendered from the cache-first projection while the
    /// authoritative shell read is still in flight.
    ///
    /// The shell's `loading` flag drives the workbench's lightweight connecting
    /// indicator, so this fixture needs a Core scenario bridge and one
    /// in-memory snapshot override. It is never started, like
    /// `restoringRuntime()`.
    static func connectingRuntime() throws -> AppRuntime {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let runtime = runtime(bridge: bridge)
        runtime.rootState = .ready
        runtime.didFinishLaunchRestore = true
        if var shell = bridge.shell {
            shell.revision += 1
            shell.loading = true
            bridge.apply(.shell(shell))
        }
        return runtime
    }
}
