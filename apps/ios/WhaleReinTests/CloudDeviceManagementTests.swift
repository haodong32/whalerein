// Regressions for #176's signed-in device management and offline host removal:
// device-read fencing, quota recovery, error/empty presentation and destructive
// action confirmations.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Cloud device management")
@MainActor
struct CloudDeviceManagementTests {
    private func waitUntil(_ condition: @MainActor () -> Bool) async {
        for _ in 0..<50 {
            if condition() { return }
            await Task.yield()
            try? await Task.sleep(for: .milliseconds(10))
        }
    }

    @Test("device quota failure opens the devices sheet and loads the directory")
    func quotaFailurePresentsDevicesSheet() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectError = ShellError(.deviceQuotaExceeded)
        let listedDevices = [
            CloudTestFixtures.device(id: "client-current", isCurrent: true),
            CloudTestFixtures.device(id: "client-old", name: "Old iPhone"),
        ]
        // The first device read is Core's, so the projection starts empty.
        fake.devices = []
        fake.deviceLimit = 0
        fake.activeDeviceCount = 0
        fake.devicesGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        let eligible = try #require(cloud.directory.state.hosts.first { $0.hostId == "host-a" })

        await cloud.directory.connect(eligible)

        #expect(cloud.errorCode == .deviceQuotaExceeded)
        #expect(cloud.directory.isPresentingDevicesSheet)
        #expect(cloud.directory.removalRetryHostId == "host-a")
        await fake.waitForDevicesRequest(1)
        #expect(cloud.directory.isLoadingDevices)
        #expect(cloud.directory.devicesPresentation == .loading)

        fake.releaseDevices(
            0,
            with: .success(ScriptedDeviceDirectory(
                devices: listedDevices,
                limit: 2,
                activeCount: 2
            ))
        )
        await waitUntil { !cloud.directory.isLoadingDevices }

        #expect(cloud.directory.devicesPresentation == .list)
        #expect(cloud.directory.activeDevices.map(\.clientId) == ["client-current", "client-old"])
    }

    @Test("revoking a device frees the quota and auto-connects the pending host")
    func revokeFreesSlotAndAutoConnects() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectError = ShellError(.deviceQuotaExceeded)
        fake.devices = [
            CloudTestFixtures.device(id: "client-current", isCurrent: true),
            CloudTestFixtures.device(id: "client-old", name: "Old iPhone"),
        ]
        fake.deviceLimit = 2
        fake.activeDeviceCount = 2
        fake.devicesGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let eligible = try #require(cloud.directory.state.hosts.first { $0.hostId == "host-a" })
        await cloud.directory.connect(eligible)
        await fake.waitForDevicesRequest(1)
        fake.releaseDevices(
            0,
            with: .success(ScriptedDeviceDirectory(
                devices: fake.devices,
                limit: 2,
                activeCount: 2
            ))
        )
        await waitUntil { !cloud.directory.isLoadingDevices }
        #expect(cloud.directory.devicesPresentation == .list)

        fake.connectError = nil
        fake.connectGateEnabled = false
        fake.onRevokeCloudDevice = { [weak fake] id in
            fake?.devices.removeAll { $0.clientId == id }
            fake?.activeDeviceCount = 1
        }
        let old = try #require(cloud.directory.activeDevices.first { !$0.isCurrent })
        let revoke = Task { await cloud.directory.revokeDevice(old) }
        await fake.waitForDevicesRequest(2)
        #expect(cloud.directory.revokingDeviceId == "client-old")
        fake.releaseDevices(
            0,
            with: .success(ScriptedDeviceDirectory(
                devices: [CloudTestFixtures.device(id: "client-current", isCurrent: true)],
                limit: 2,
                activeCount: 1
            ))
        )
        await revoke.value

        #expect(fake.revokedDeviceIds == ["client-old"])
        #expect(
            fake.connectHostIds == ["host-a", "host-a"],
            "Core retries the held connect inside the confirmed removal"
        )
        #expect(opened == ["host-a"])
        #expect(!cloud.directory.isPresentingDevicesSheet)
        #expect(cloud.directory.removalRetryHostId == nil)
        #expect(cloud.directory.activeDeviceCount == 1)
        #expect(cloud.directory.activeDevices.map(\.clientId) == ["client-current"])
        #expect(cloud.directory.isConnectingHostId == nil)
    }

    @Test("revoking a device without a pending connect keeps the sheet open")
    func revokeWithoutPendingConnectKeepsSheet() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        fake.devices = [
            CloudTestFixtures.device(id: "client-current", isCurrent: true),
            CloudTestFixtures.device(id: "client-old", name: "Old iPhone"),
        ]
        fake.deviceLimit = 2
        fake.activeDeviceCount = 2
        fake.devicesGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

        cloud.directory.openDevicesSheet()
        await fake.waitForDevicesRequest(1)
        fake.releaseDevices(
            0,
            with: .success(ScriptedDeviceDirectory(
                devices: fake.devices,
                limit: 2,
                activeCount: 2
            ))
        )
        await waitUntil { !cloud.directory.isLoadingDevices }

        fake.onRevokeCloudDevice = { id in
            fake.devices.removeAll { $0.clientId == id }
            fake.activeDeviceCount = 1
        }
        let old = try #require(cloud.directory.activeDevices.first { !$0.isCurrent })
        let revoke = Task { await cloud.directory.revokeDevice(old) }
        await fake.waitForDevicesRequest(2)
        fake.releaseDevices(
            0,
            with: .success(ScriptedDeviceDirectory(
                devices: [CloudTestFixtures.device(id: "client-current", isCurrent: true)],
                limit: 2,
                activeCount: 1
            ))
        )
        await revoke.value

        #expect(fake.revokedDeviceIds == ["client-old"])
        #expect(fake.connectHostIds.isEmpty, "no pending host, so no automatic connect")
        #expect(cloud.directory.isPresentingDevicesSheet)
        #expect(cloud.directory.activeDeviceCount == 1)
        #expect(cloud.directory.activeDevices.map(\.clientId) == ["client-current"])
    }

    @Test("quota recovery is one Core revocation call; Core owns the retry sequence")
    func quotaRecoveryIsOneCoreCall() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        // Two online computers keep restore on the picker.
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectError = ShellError(.deviceQuotaExceeded)
        fake.devices = [
            CloudTestFixtures.device(id: "client-current", isCurrent: true),
            CloudTestFixtures.device(id: "client-old", name: "Old iPhone"),
        ]
        fake.deviceLimit = 2
        fake.activeDeviceCount = 2
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let eligible = try #require(cloud.directory.state.hosts.first { $0.hostId == "host-a" })

        await cloud.directory.connect(eligible)
        #expect(cloud.directory.removalRetryHostId == "host-a")
        #expect(fake.connectHostIds == ["host-a"])

        fake.connectError = nil
        fake.connectGateEnabled = false
        let old = try #require(cloud.directory.activeDevices.first { !$0.isCurrent })
        // The shell dispatches the removal once and renders Core's projection;
        // it never issues a second connect of its own.
        await cloud.directory.revokeDevice(old)

        #expect(fake.revokedDeviceIds == ["client-old"])
        #expect(
            fake.connectHostIds == ["host-a", "host-a"],
            "exactly one retry, performed by Core after the confirmed removal"
        )
        #expect(opened == ["host-a"])
        #expect(cloud.directory.removalRetryHostId == nil)
        #expect(!cloud.directory.isPresentingDevicesSheet)
    }

    @Test("a failed device read with no rows is unavailable, never the empty state")
    func failedReadIsUnavailableNotEmpty() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

        fake.devicesError = ShellError(.unavailable)
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesPresentation == .unavailable(.unavailable))
        #expect(cloud.directory.devicesErrorCode == .unavailable)
        #expect(cloud.directory.activeDevices.isEmpty)
        #expect(!cloud.directory.isLoadingDevices)

        // Only a successful empty read may present the empty state.
        fake.devicesError = nil
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesPresentation == .empty)
        #expect(cloud.directory.devicesErrorCode == nil)

        // Inactive rows alone are not an active-device list; a failure on top of
        // them is still an error, not "No active devices".
        let revoked = CloudTestFixtures.device(id: "client-revoked", state: .revoked)
        fake.devices = [revoked]
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesPresentation == .empty)
        fake.devicesError = ShellError(.timeout)
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesPresentation == .unavailable(.timeout))

        // A failed refresh keeps already loaded rows and surfaces the error.
        fake.devices = [
            CloudTestFixtures.device(id: "client-current", isCurrent: true),
            revoked,
        ]
        fake.deviceLimit = 2
        fake.activeDeviceCount = 1
        fake.devicesError = nil
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesPresentation == .list)
        fake.devicesError = ShellError(.timeout)
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesPresentation == .list)
        #expect(cloud.directory.devicesErrorCode == .timeout)
        #expect(cloud.directory.activeDevices.map(\.clientId) == ["client-current"])
    }

    @Test("a slow pre-revoke read cannot overwrite the post-revoke device list")
    func slowPreRevokeReadCannotOverwrite() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectError = ShellError(.deviceQuotaExceeded)
        let current = CloudTestFixtures.device(id: "client-current", isCurrent: true)
        let old = CloudTestFixtures.device(id: "client-old", name: "Old iPhone")
        fake.devices = [current, old]
        fake.deviceLimit = 2
        fake.activeDeviceCount = 2
        fake.devicesGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        let eligible = try #require(cloud.directory.state.hosts.first { $0.hostId == "host-a" })
        await cloud.directory.connect(eligible)
        await fake.waitForDevicesRequest(1)
        fake.releaseDevices(
            0,
            with: .success(ScriptedDeviceDirectory(devices: [current, old], limit: 2, activeCount: 2))
        )
        await waitUntil { !cloud.directory.isLoadingDevices }
        #expect(cloud.directory.devicesPresentation == .list)

        // Pull-to-refresh (request 2) starts before the revocation and is slow.
        let slow = Task { await cloud.directory.loadDevices() }
        await fake.waitForDevicesRequest(2)
        #expect(cloud.directory.isLoadingDevices)

        fake.connectError = nil
        fake.connectGateEnabled = false
        fake.onRevokeCloudDevice = { [weak fake] id in
            fake?.devices.removeAll { $0.clientId == id }
            fake?.activeDeviceCount = 1
        }
        let revoke = Task { await cloud.directory.revokeDevice(old) }
        await fake.waitForDevicesRequest(3)

        // The revocation's post-revoke read finishes first (request 3).
        fake.releaseDevices(
            1,
            with: .success(ScriptedDeviceDirectory(devices: [current], limit: 2, activeCount: 1))
        )
        await revoke.value
        #expect(cloud.directory.activeDevices.map(\.clientId) == ["client-current"])
        #expect(cloud.directory.activeDeviceCount == 1)
        #expect(opened == ["host-a"])
        #expect(!cloud.directory.isLoadingDevices)

        // The slow pre-revoke list now returns; it must be ignored.
        fake.releaseDevices(
            0,
            with: .success(ScriptedDeviceDirectory(devices: [current, old], limit: 2, activeCount: 2))
        )
        await slow.value

        #expect(
            cloud.directory.activeDevices.map(\.clientId) == ["client-current"],
            "a pre-revoke read must not resurrect a revoked device"
        )
        #expect(cloud.directory.activeDeviceCount == 1)
        #expect(cloud.directory.deviceLimit == 2)
        #expect(cloud.directory.devicesErrorCode == nil)
        #expect(!cloud.directory.isLoadingDevices)
    }

    @Test("a stale device-read failure cannot set an error after a newer success")
    func staleFailureCannotSetErrorAfterNewerSuccess() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let current = CloudTestFixtures.device(id: "client-current", isCurrent: true)
        fake.devices = [current]
        fake.deviceLimit = 3
        fake.activeDeviceCount = 1
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesPresentation == .list)

        fake.devicesGateEnabled = true
        let older = Task { await cloud.directory.loadDevices() }
        await fake.waitForDevicesRequest(2)
        let newer = Task { await cloud.directory.loadDevices() }
        await fake.waitForDevicesRequest(3)

        // The newer read succeeds first; the older read then fails.
        fake.releaseDevices(
            1,
            with: .success(ScriptedDeviceDirectory(devices: [current], limit: 3, activeCount: 1))
        )
        await newer.value
        #expect(cloud.directory.devicesErrorCode == nil)
        #expect(!cloud.directory.isLoadingDevices)

        fake.releaseDevices(0, with: .failure(ShellError(.unavailable)))
        await older.value

        #expect(cloud.directory.devicesErrorCode == nil, "a stale failure must not raise an error")
        #expect(cloud.directory.devicesPresentation == .list)
        #expect(cloud.directory.activeDevices.map(\.clientId) == ["client-current"])
        #expect(!cloud.directory.isLoadingDevices)
    }

    @Test("a revoked session clears device management state and dismisses the sheet")
    func revokedSessionClearsDeviceManagementState() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        fake.devices = [
            CloudTestFixtures.device(id: "client-current", isCurrent: true),
            CloudTestFixtures.device(id: "client-old", name: "Old iPhone"),
        ]
        fake.deviceLimit = 2
        fake.activeDeviceCount = 2
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        cloud.directory.openDevicesSheet()
        await fake.waitForDevicesRequest(1)
        await waitUntil { cloud.directory.activeDevices.count == 2 }
        #expect(cloud.directory.isPresentingDevicesSheet)

        fake.devicesError = ShellError(.unauthorized)
        await cloud.directory.loadDevices()

        #expect(cloud.phase == .signedOut)
        #expect(!cloud.directory.isPresentingDevicesSheet)
        #expect(cloud.directory.removalRetryHostId == nil)
        #expect(cloud.directory.devices.isEmpty)
        #expect(cloud.directory.devicesErrorCode == nil)
        #expect(cloud.directory.devicesPresentation == .empty)
    }

    @Test("signing out clears device management state and dismisses the sheet")
    func signOutClearsDeviceManagementState() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        fake.devices = [CloudTestFixtures.device(id: "client-current", isCurrent: true)]
        fake.deviceLimit = 2
        fake.activeDeviceCount = 1
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        cloud.directory.openDevicesSheet()
        await fake.waitForDevicesRequest(1)
        await waitUntil { cloud.directory.activeDevices.count == 1 }

        await cloud.signOut()

        #expect(cloud.phase == .signedOut)
        #expect(!cloud.directory.isPresentingDevicesSheet)
        #expect(cloud.directory.removalRetryHostId == nil)
        #expect(cloud.directory.devices.isEmpty)
        #expect(cloud.directory.devicesErrorCode == nil)
        #expect(cloud.directory.isLoadingDevices == false)
    }

    @Test("offline host removal refreshes the directory and surfaces failures")
    func removeHostRefreshesDirectoryAndSurfacesFailure() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "ready", online: false)]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        let offline = try #require(cloud.directory.state.hosts.first)
        fake.onRemoveCloudHost = { _ in
            fake.hosts = [CloudTestFixtures.host(id: "host-b", access: "ready")]
        }

        await cloud.directory.removeHost(offline)

        #expect(fake.removedHostIds == ["host-a"])
        #expect(cloud.directory.state.hosts.map(\.hostId) == ["host-b"])
        #expect(cloud.directory.removingHostId == nil)
        #expect(cloud.errorCode == nil)

        fake.removeHostError = ShellError(.unavailable)
        let remaining = try #require(cloud.directory.state.hosts.first)
        await cloud.directory.removeHost(remaining)

        #expect(fake.removedHostIds == ["host-a", "host-b"])
        #expect(cloud.errorCode == .unavailable)
        #expect(cloud.directory.state.hosts.map(\.hostId) == ["host-b"])
        #expect(cloud.directory.removingHostId == nil)
    }

    @Test("a refused removal target explains the console review instead of generic conflict copy")
    func removeHostConflictShowsReviewGuidance() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "ready", online: false)]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        let offline = try #require(cloud.directory.state.hosts.first)

        // Core classifies target_verification_required / binding_mismatch /
        // target_mismatch as `.removalReviewRequired`, so iOS renders the Cloud
        // console review guidance directly from the error code without a
        // separate boolean flag.
        fake.removeHostError = ShellError(.removalReviewRequired)
        await cloud.directory.removeHost(offline)

        #expect(cloud.errorCode == .removalReviewRequired)
        #expect(cloud.directory.errorKey == .cloudHostRemoveReview)
        #expect(
            cloud.directory.state.hosts.map(\.hostId) == ["host-a"],
            "the row stays visible until a fresh directory read confirms removal"
        )

        // A directory refresh clears the review guidance for the new read.
        await cloud.directory.refreshDirectory()
        #expect(cloud.directory.errorKey == nil)

        // Other removal failures keep their normal error mapping.
        fake.removeHostError = ShellError(.timeout)
        await cloud.directory.removeHost(offline)
        #expect(cloud.errorCode == .timeout)
        #expect(cloud.directory.errorKey == .errorTimeout)
    }

    @Test("a failed device read uses Cloud reachability copy, not Host wording")
    func failedDeviceReadUsesCloudWording() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

        fake.devicesError = ShellError(.timeout)
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesErrorCode == .timeout)
        #expect(
            cloud.directory.devicesErrorKey == .cloudUnavailable,
            "a Cloud device read timeout must not say 'The Host did not respond in time.'"
        )

        fake.devicesError = ShellError(.unavailable)
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesErrorCode == .unavailable)
        #expect(
            cloud.directory.devicesErrorKey == .cloudUnavailable,
            "a Cloud device read outage must not say 'This feature is not available yet.'"
        )

        fake.devicesError = ShellError(.hostOffline)
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesErrorKey == .cloudUnavailable)

        // Errors whose shared copy already fits keep it.
        fake.devicesError = ShellError(.conflict)
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesErrorKey == .errorConflict)
        fake.devicesError = ShellError(.internal)
        await cloud.directory.loadDevices()
        #expect(cloud.directory.devicesErrorKey == .errorInternal)
    }
}

@Suite("Cloud device management wiring")
struct CloudDeviceManagementWiringTests {
    private static func appSourceRoot() -> URL? {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("WhaleRein", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return candidate
            }
            directory.deleteLastPathComponent()
        }
        return nil
    }

    private func source(_ relativePath: String) throws -> String {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        return try String(contentsOf: root.appendingPathComponent(relativePath), encoding: .utf8)
    }

    @Test("the Cloud directory sign-out menu asks for confirmation before signing out")
    func directorySignOutRequiresConfirmation() throws {
        let view = try source("Views/CloudDirectoryView.swift")
        let arm = try #require(
            view.range(of: "prompt = .signOut"),
            "the account-menu sign-out action must arm the confirmation"
        )
        let menuIdentifier = try #require(
            view.range(of: "accessibilityIdentifier(\"cloud.signOut\")"),
            "the account-menu sign-out button must stay addressable"
        )
        #expect(
            arm.lowerBound < menuIdentifier.lowerBound,
            "the menu action must raise the confirmation, not sign out directly"
        )
        let alert = try #require(
            view.range(of: "settingsSignOutConfirmTitle"),
            "the directory sign-out must reuse the Settings confirmation copy"
        )
        #expect(view.contains("settingsSignOutConfirmMessage"))
        let calls = view.components(separatedBy: "await cloud.signOut()").count - 1
        #expect(calls == 1, "sign-out must have exactly one call site: the alert's confirm button")
        let call = try #require(view.range(of: "await cloud.signOut()"))
        #expect(
            call.lowerBound > alert.lowerBound,
            "the single sign-out call belongs to the confirmation alert"
        )
        #expect(
            view.components(separatedBy: ".alert(").count - 1 == 1,
            "both destructive prompts must share one alert presentation"
        )
    }

    @Test("the devices sheet renders an error with retry instead of the empty state")
    func devicesSheetRendersUnavailableState() throws {
        let sheet = try source("Views/CloudDevicesSheet.swift")
        #expect(sheet.contains("cloud.directory.devicesPresentation"))
        #expect(sheet.contains("case .unavailable(let code):"))
        #expect(sheet.contains("cloudDevicesUnavailableTitle"))
        #expect(sheet.contains("cloud.devices.retry"))
        #expect(sheet.contains("cloud.devices.unavailable"))
        #expect(
            sheet.contains("cloud.devices.empty"),
            "the genuine empty state stays reachable for a successful empty read"
        )
        #expect(
            sheet.contains("surface: .cloudService")
                && sheet.contains("cloud.directory.devicesErrorKey"),
            "both device-sheet error surfaces must use Cloud wording"
        )
        #expect(
            !sheet.contains("L10nKey.errorKey(for: code).key"),
            "the Cloud device sheet must not render the shared Host error copy"
        )
    }

    @Test("offline host removal asks for confirmation before requesting removal")
    func hostRemovalRequiresConfirmation() throws {
        let view = try source("Views/CloudDirectoryView.swift")
        #expect(
            view.contains("prompt = .removeHost($0)"),
            "the row context menu must arm the confirmation, not remove directly"
        )
        #expect(
            view.contains("prompt = .removeHost(host)"),
            "the swipe action must arm the confirmation, not remove directly"
        )
        #expect(view.contains("onRequestRemove:"))
        let alert = try #require(
            view.range(of: "cloudHostRemoveConfirmTitle"),
            "host removal must present a confirmation"
        )
        #expect(view.contains("cloudHostRemoveConfirmMessage"))
        let calls = view.components(separatedBy: "await cloud.directory.removeHost(").count - 1
        #expect(calls == 1, "removal must have exactly one call site: the alert's confirm button")
        let call = try #require(view.range(of: "await cloud.directory.removeHost("))
        #expect(
            call.lowerBound > alert.lowerBound,
            "the single removal call belongs to the confirmation alert"
        )
        #expect(
            view.components(separatedBy: ".alert(").count - 1 == 1,
            "host removal and sign-out must share one alert presentation"
        )

        let row = try source("Views/CloudDirectoryHostRow.swift")
        #expect(
            row.contains("onRequestRemove(host)"),
            "the row's remove action must route through the confirmation callback"
        )
        #expect(
            !row.contains("removeHost"),
            "the host row must never request removal directly"
        )
        #expect(
            view.contains("cloud.directory.errorKey"),
            "the directory banner must use the removal-aware error mapping"
        )
        #expect(
            !view.contains("cloud.errorCode.map({ L10nKey.errorKey(for: $0) })"),
            "a refused removal must not fall back to the generic conflict banner copy"
        )
    }
}
