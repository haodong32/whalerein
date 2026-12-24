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
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectError = SessionServiceError(.deviceQuotaExceeded)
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
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        await cloud.connect(eligible)

        #expect(cloud.errorCode == .deviceQuotaExceeded)
        #expect(cloud.isPresentingDevicesSheet)
        #expect(cloud.removalRetryHostId == "host-a")
        await fake.waitForDevicesRequest(1)
        #expect(cloud.isLoadingDevices)
        #expect(cloud.devicesPresentation == .loading)

        fake.releaseDevices(
            0,
            with: .success(CloudDeviceDirectory(
                devices: listedDevices,
                limit: 2,
                activeCount: 2
            ))
        )
        await waitUntil { !cloud.isLoadingDevices }

        #expect(cloud.devicesPresentation == .list)
        #expect(cloud.activeDevices.map(\.clientId) == ["client-current", "client-old"])
    }

    @Test("revoking a device frees the quota and auto-connects the pending host")
    func revokeFreesSlotAndAutoConnects() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectError = SessionServiceError(.deviceQuotaExceeded)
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
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })
        await cloud.connect(eligible)
        await fake.waitForDevicesRequest(1)
        fake.releaseDevices(
            0,
            with: .success(CloudDeviceDirectory(
                devices: fake.devices,
                limit: 2,
                activeCount: 2
            ))
        )
        await waitUntil { !cloud.isLoadingDevices }
        #expect(cloud.devicesPresentation == .list)

        fake.connectError = nil
        fake.connectGateEnabled = false
        fake.onRevokeCloudDevice = { [weak fake] id in
            fake?.devices.removeAll { $0.clientId == id }
            fake?.activeDeviceCount = 1
        }
        let old = try #require(cloud.activeDevices.first { !$0.isCurrent })
        let revoke = Task { await cloud.revokeDevice(old) }
        await fake.waitForDevicesRequest(2)
        #expect(cloud.revokingDeviceId == "client-old")
        fake.releaseDevices(
            0,
            with: .success(CloudDeviceDirectory(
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
        #expect(!cloud.isPresentingDevicesSheet)
        #expect(cloud.removalRetryHostId == nil)
        #expect(cloud.activeDeviceCount == 1)
        #expect(cloud.activeDevices.map(\.clientId) == ["client-current"])
        #expect(cloud.isConnectingHostId == nil)
    }

    @Test("revoking a device without a pending connect keeps the sheet open")
    func revokeWithoutPendingConnectKeepsSheet() async throws {
        let fake = FakeCloudAccountService()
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

        cloud.openDevicesSheet()
        await fake.waitForDevicesRequest(1)
        fake.releaseDevices(
            0,
            with: .success(CloudDeviceDirectory(
                devices: fake.devices,
                limit: 2,
                activeCount: 2
            ))
        )
        await waitUntil { !cloud.isLoadingDevices }

        fake.onRevokeCloudDevice = { id in
            fake.devices.removeAll { $0.clientId == id }
            fake.activeDeviceCount = 1
        }
        let old = try #require(cloud.activeDevices.first { !$0.isCurrent })
        let revoke = Task { await cloud.revokeDevice(old) }
        await fake.waitForDevicesRequest(2)
        fake.releaseDevices(
            0,
            with: .success(CloudDeviceDirectory(
                devices: [CloudTestFixtures.device(id: "client-current", isCurrent: true)],
                limit: 2,
                activeCount: 1
            ))
        )
        await revoke.value

        #expect(fake.revokedDeviceIds == ["client-old"])
        #expect(fake.connectHostIds.isEmpty, "no pending host, so no automatic connect")
        #expect(cloud.isPresentingDevicesSheet)
        #expect(cloud.activeDeviceCount == 1)
        #expect(cloud.activeDevices.map(\.clientId) == ["client-current"])
    }

    @Test("quota recovery is one Core revocation call; Core owns the retry sequence")
    func quotaRecoveryIsOneCoreCall() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        // Two online computers keep restore on the picker.
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectError = SessionServiceError(.deviceQuotaExceeded)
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
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })

        await cloud.connect(eligible)
        #expect(cloud.removalRetryHostId == "host-a")
        #expect(fake.connectHostIds == ["host-a"])

        fake.connectError = nil
        fake.connectGateEnabled = false
        let old = try #require(cloud.activeDevices.first { !$0.isCurrent })
        // The shell dispatches the removal once and renders Core's projection;
        // it never issues a second connect of its own.
        await cloud.revokeDevice(old)

        #expect(fake.revokedDeviceIds == ["client-old"])
        #expect(
            fake.connectHostIds == ["host-a", "host-a"],
            "exactly one retry, performed by Core after the confirmed removal"
        )
        #expect(opened == ["host-a"])
        #expect(cloud.removalRetryHostId == nil)
        #expect(!cloud.isPresentingDevicesSheet)
    }

    @Test("a failed device read with no rows is unavailable, never the empty state")
    func failedReadIsUnavailableNotEmpty() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

        fake.devicesError = SessionServiceError(.unavailable)
        await cloud.loadDevices()
        #expect(cloud.devicesPresentation == .unavailable(.unavailable))
        #expect(cloud.devicesErrorCode == .unavailable)
        #expect(cloud.activeDevices.isEmpty)
        #expect(!cloud.isLoadingDevices)

        // Only a successful empty read may present the empty state.
        fake.devicesError = nil
        await cloud.loadDevices()
        #expect(cloud.devicesPresentation == .empty)
        #expect(cloud.devicesErrorCode == nil)

        // Inactive rows alone are not an active-device list; a failure on top of
        // them is still an error, not "No active devices".
        let revoked = CloudTestFixtures.device(id: "client-revoked", state: .revoked)
        fake.devices = [revoked]
        await cloud.loadDevices()
        #expect(cloud.devicesPresentation == .empty)
        fake.devicesError = SessionServiceError(.timeout)
        await cloud.loadDevices()
        #expect(cloud.devicesPresentation == .unavailable(.timeout))

        // A failed refresh keeps already loaded rows and surfaces the error.
        fake.devices = [
            CloudTestFixtures.device(id: "client-current", isCurrent: true),
            revoked,
        ]
        fake.deviceLimit = 2
        fake.activeDeviceCount = 1
        fake.devicesError = nil
        await cloud.loadDevices()
        #expect(cloud.devicesPresentation == .list)
        fake.devicesError = SessionServiceError(.timeout)
        await cloud.loadDevices()
        #expect(cloud.devicesPresentation == .list)
        #expect(cloud.devicesErrorCode == .timeout)
        #expect(cloud.activeDevices.map(\.clientId) == ["client-current"])
    }

    @Test("a slow pre-revoke read cannot overwrite the post-revoke device list")
    func slowPreRevokeReadCannotOverwrite() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-b", access: "ready"),
        ]
        fake.connectError = SessionServiceError(.deviceQuotaExceeded)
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
        let eligible = try #require(cloud.directory.hosts.first { $0.hostId == "host-a" })
        await cloud.connect(eligible)
        await fake.waitForDevicesRequest(1)
        fake.releaseDevices(
            0,
            with: .success(CloudDeviceDirectory(devices: [current, old], limit: 2, activeCount: 2))
        )
        await waitUntil { !cloud.isLoadingDevices }
        #expect(cloud.devicesPresentation == .list)

        // Pull-to-refresh (request 2) starts before the revocation and is slow.
        let slow = Task { await cloud.loadDevices() }
        await fake.waitForDevicesRequest(2)
        #expect(cloud.isLoadingDevices)

        fake.connectError = nil
        fake.connectGateEnabled = false
        fake.onRevokeCloudDevice = { [weak fake] id in
            fake?.devices.removeAll { $0.clientId == id }
            fake?.activeDeviceCount = 1
        }
        let revoke = Task { await cloud.revokeDevice(old) }
        await fake.waitForDevicesRequest(3)

        // The revocation's post-revoke read finishes first (request 3).
        fake.releaseDevices(
            1,
            with: .success(CloudDeviceDirectory(devices: [current], limit: 2, activeCount: 1))
        )
        await revoke.value
        #expect(cloud.activeDevices.map(\.clientId) == ["client-current"])
        #expect(cloud.activeDeviceCount == 1)
        #expect(opened == ["host-a"])
        #expect(!cloud.isLoadingDevices)

        // The slow pre-revoke list now returns; it must be ignored.
        fake.releaseDevices(
            0,
            with: .success(CloudDeviceDirectory(devices: [current, old], limit: 2, activeCount: 2))
        )
        await slow.value

        #expect(
            cloud.activeDevices.map(\.clientId) == ["client-current"],
            "a pre-revoke read must not resurrect a revoked device"
        )
        #expect(cloud.activeDeviceCount == 1)
        #expect(cloud.deviceLimit == 2)
        #expect(cloud.devicesErrorCode == nil)
        #expect(!cloud.isLoadingDevices)
    }

    @Test("a stale device-read failure cannot set an error after a newer success")
    func staleFailureCannotSetErrorAfterNewerSuccess() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let current = CloudTestFixtures.device(id: "client-current", isCurrent: true)
        fake.devices = [current]
        fake.deviceLimit = 3
        fake.activeDeviceCount = 1
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        await cloud.loadDevices()
        #expect(cloud.devicesPresentation == .list)

        fake.devicesGateEnabled = true
        let older = Task { await cloud.loadDevices() }
        await fake.waitForDevicesRequest(2)
        let newer = Task { await cloud.loadDevices() }
        await fake.waitForDevicesRequest(3)

        // The newer read succeeds first; the older read then fails.
        fake.releaseDevices(
            1,
            with: .success(CloudDeviceDirectory(devices: [current], limit: 3, activeCount: 1))
        )
        await newer.value
        #expect(cloud.devicesErrorCode == nil)
        #expect(!cloud.isLoadingDevices)

        fake.releaseDevices(0, with: .failure(SessionServiceError(.unavailable)))
        await older.value

        #expect(cloud.devicesErrorCode == nil, "a stale failure must not raise an error")
        #expect(cloud.devicesPresentation == .list)
        #expect(cloud.activeDevices.map(\.clientId) == ["client-current"])
        #expect(!cloud.isLoadingDevices)
    }

    @Test("a revoked session clears device management state and dismisses the sheet")
    func revokedSessionClearsDeviceManagementState() async throws {
        let fake = FakeCloudAccountService()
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
        cloud.openDevicesSheet()
        await fake.waitForDevicesRequest(1)
        await waitUntil { cloud.activeDevices.count == 2 }
        #expect(cloud.isPresentingDevicesSheet)

        fake.devicesError = SessionServiceError(.security)
        await cloud.loadDevices()

        #expect(cloud.phase == .signedOut)
        #expect(!cloud.isPresentingDevicesSheet)
        #expect(cloud.removalRetryHostId == nil)
        #expect(cloud.devices.isEmpty)
        #expect(cloud.devicesErrorCode == nil)
        #expect(cloud.devicesPresentation == .empty)
    }

    @Test("signing out clears device management state and dismisses the sheet")
    func signOutClearsDeviceManagementState() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        fake.devices = [CloudTestFixtures.device(id: "client-current", isCurrent: true)]
        fake.deviceLimit = 2
        fake.activeDeviceCount = 1
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        cloud.openDevicesSheet()
        await fake.waitForDevicesRequest(1)
        await waitUntil { cloud.activeDevices.count == 1 }

        await cloud.signOut()

        #expect(cloud.phase == .signedOut)
        #expect(!cloud.isPresentingDevicesSheet)
        #expect(cloud.removalRetryHostId == nil)
        #expect(cloud.devices.isEmpty)
        #expect(cloud.devicesErrorCode == nil)
        #expect(cloud.isLoadingDevices == false)
    }

    @Test("offline host removal refreshes the directory and surfaces failures")
    func removeHostRefreshesDirectoryAndSurfacesFailure() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "ready", online: false)]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        let offline = try #require(cloud.directory.hosts.first)
        fake.onRemoveCloudHost = { _ in
            fake.hosts = [CloudTestFixtures.host(id: "host-b", access: "ready")]
        }

        await cloud.removeHost(offline)

        #expect(fake.removedHostIds == ["host-a"])
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-b"])
        #expect(cloud.removingHostId == nil)
        #expect(cloud.errorCode == nil)

        fake.removeHostError = SessionServiceError(.unavailable)
        let remaining = try #require(cloud.directory.hosts.first)
        await cloud.removeHost(remaining)

        #expect(fake.removedHostIds == ["host-a", "host-b"])
        #expect(cloud.errorCode == .unavailable)
        #expect(cloud.directory.hosts.map(\.hostId) == ["host-b"])
        #expect(cloud.removingHostId == nil)
    }

    @Test("a refused removal target explains the console review instead of generic conflict copy")
    func removeHostConflictShowsReviewGuidance() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = [CloudTestFixtures.host(id: "host-a", access: "ready", online: false)]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        let offline = try #require(cloud.directory.hosts.first)

        // Core classifies target_verification_required / binding_mismatch /
        // target_mismatch as `.removalReviewRequired`, so iOS renders the Cloud
        // console review guidance directly from the error code without a
        // separate boolean flag.
        fake.removeHostError = SessionServiceError(.removalReviewRequired)
        await cloud.removeHost(offline)

        #expect(cloud.errorCode == .removalReviewRequired)
        #expect(cloud.directoryErrorKey == .cloudHostRemoveReview)
        #expect(
            cloud.directory.hosts.map(\.hostId) == ["host-a"],
            "the row stays visible until a fresh directory read confirms removal"
        )

        // A directory refresh clears the review guidance for the new read.
        await cloud.refreshDirectory()
        #expect(cloud.directoryErrorKey == nil)

        // Other removal failures keep their normal error mapping.
        fake.removeHostError = SessionServiceError(.timeout)
        await cloud.removeHost(offline)
        #expect(cloud.errorCode == .timeout)
        #expect(cloud.directoryErrorKey == .errorTimeout)
    }

    @Test("a failed device read uses Cloud reachability copy, not Host wording")
    func failedDeviceReadUsesCloudWording() async throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

        fake.devicesError = SessionServiceError(.timeout)
        await cloud.loadDevices()
        #expect(cloud.devicesErrorCode == .timeout)
        #expect(
            cloud.devicesErrorKey == .cloudUnavailable,
            "a Cloud device read timeout must not say 'The Host did not respond in time.'"
        )

        fake.devicesError = SessionServiceError(.unavailable)
        await cloud.loadDevices()
        #expect(cloud.devicesErrorCode == .unavailable)
        #expect(
            cloud.devicesErrorKey == .cloudUnavailable,
            "a Cloud device read outage must not say 'This feature is not available yet.'"
        )

        fake.devicesError = SessionServiceError(.hostOffline)
        await cloud.loadDevices()
        #expect(cloud.devicesErrorKey == .cloudUnavailable)

        // Errors whose shared copy already fits keep it.
        fake.devicesError = SessionServiceError(.conflict)
        await cloud.loadDevices()
        #expect(cloud.devicesErrorKey == .errorConflict)
        fake.devicesError = SessionServiceError(.internalError)
        await cloud.loadDevices()
        #expect(cloud.devicesErrorKey == .errorInternal)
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
        #expect(sheet.contains("cloud.devicesPresentation"))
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
                && sheet.contains("cloud.devicesErrorKey"),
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
        let calls = view.components(separatedBy: "await cloud.removeHost(").count - 1
        #expect(calls == 1, "removal must have exactly one call site: the alert's confirm button")
        let call = try #require(view.range(of: "await cloud.removeHost("))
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
            view.contains("cloud.directoryErrorKey"),
            "the directory banner must use the removal-aware error mapping"
        )
        #expect(
            !view.contains("cloud.errorCode.map({ L10nKey.errorKey(for: $0) })"),
            "a refused removal must not fall back to the generic conflict banner copy"
        )
    }
}
