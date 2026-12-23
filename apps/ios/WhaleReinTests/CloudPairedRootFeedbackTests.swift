// Regressions for post-#176 Cloud wiring gaps on the paired root: a host
// switch started from the host switcher menu had no error surface, stale
// directory rows could be tapped into a silent guard, and concurrent switches
// looked actionable. The error/quota/stale/connecting decisions live in
// `CloudHostSwitcherPresentation` and are tested directly; the remaining wiring
// guards only check that the views consume that presenter and the shared
// devices sheet modifier.

import Foundation
import Testing
@testable import WhaleRein

private func iosProjectRoot() -> URL? {
    var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
    for _ in 0..<5 {
        if FileManager.default.fileExists(
            atPath: directory.appendingPathComponent("WhaleRein.xcodeproj").path
        ) {
            return directory
        }
        directory.deleteLastPathComponent()
    }
    return nil
}

private func iosSource(_ relativePath: String) throws -> String {
    let root = try #require(iosProjectRoot(), "iOS project root not found from #filePath")
    return try String(contentsOf: root.appendingPathComponent(relativePath), encoding: .utf8)
}

@Suite("Cloud host switcher presentation")
@MainActor
struct CloudHostSwitcherPresentationTests {
    private func twoEligibleHostsModel() async throws -> (
        cloud: CloudSignInModel, fake: FakeCloudAccountService
    ) {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        fake.connectGateEnabled = false
        fake.hosts = [
            CloudTestFixtures.host(id: "host-b", access: "none"),
            CloudTestFixtures.host(id: "host-c", access: "none"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        // Two online eligible hosts keep restore on the picker, like a paired
        // root whose directory offers another computer in the switcher.
        await cloud.restore()
        #expect(fake.connectHostIds.isEmpty)
        return (cloud, fake)
    }

    @Test("a failed switch surfaces the error without offering quota recovery")
    func failedSwitchSurfacesError() async throws {
        let (cloud, fake) = try await twoEligibleHostsModel()
        let host = try #require(cloud.directory.hosts.first { $0.hostId == "host-b" })
        var presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.feedback == nil)
        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-b", "host-c"])
        #expect(presentation.statusKey(for: host) == .cloudHostOnline)
        #expect(!presentation.isSwitchDisabled(for: host))

        fake.connectError = SessionServiceError(.timeout)
        await cloud.connect(host)
        presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])

        #expect(fake.connectHostIds == ["host-b"])
        #expect(presentation.feedback?.errorCode == .timeout)
        #expect(presentation.feedback?.errorKey == L10nKey.errorKey(for: .timeout))
        #expect(presentation.feedback?.offersManageDevices == false)
        #expect(presentation.connectingHostId == nil)
        #expect(!presentation.blocksOtherSwitches)
        #expect(cloud.account == CloudTestFixtures.account, "a transient failure keeps the session")
        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-b", "host-c"])
    }

    @Test("a quota failure surfaces the devices-sheet recovery action")
    func quotaFailureOffersDevicesRecovery() async throws {
        let (cloud, fake) = try await twoEligibleHostsModel()
        let host = try #require(cloud.directory.hosts.first { $0.hostId == "host-b" })
        fake.connectError = SessionServiceError(.deviceQuotaExceeded)

        await cloud.connect(host)

        #expect(cloud.isPresentingDevicesSheet, "the paired root presents the shared devices sheet")
        #expect(cloud.pendingConnectHostAfterDeviceRemoval?.hostId == "host-b")
        let presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.feedback?.errorCode == .deviceQuotaExceeded)
        #expect(presentation.feedback?.offersManageDevices == true)
        #expect(
            presentation.feedback?.errorKey == L10nKey.errorKey(for: .deviceQuotaExceeded),
            "the paired banner carries the quota guidance"
        )
    }

    @Test("a stale directory offers no switchable hosts and surfaces the refresh error")
    func staleDirectoryOffersNoHosts() throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        let cloud = CloudTestFixtures.model(fake)
        let hosts = [CloudTestFixtures.host(id: "host-b", access: "none")]
        cloud.apply(.restored(account: CloudTestFixtures.account, logoutPending: false))
        cloud.apply(.directoryLoaded(hosts))

        var presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.feedback == nil)
        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-b"])

        // A failed refresh keeps the rows for context but clears `directoryFresh`.
        cloud.apply(.directoryFailed(.timeout))
        #expect(!cloud.isDirectoryFresh)
        presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(
            presentation.eligibleHosts.isEmpty,
            "stale rows must not be offered: the model's connect guard would make the tap a silent no-op"
        )
        #expect(presentation.feedback?.errorCode == .timeout)
        #expect(presentation.feedback?.offersManageDevices == false)

        cloud.apply(.directoryLoaded(hosts))
        presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.feedback == nil)
        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-b"])
    }

    @Test("the connecting host shows progress and blocks concurrent switches")
    func connectingHostShowsProgressAndBlocksOthers() throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        let cloud = CloudTestFixtures.model(fake)
        let hosts = [
            CloudTestFixtures.host(id: "host-b", access: "none"),
            CloudTestFixtures.host(id: "host-c", access: "none"),
        ]
        cloud.apply(.restored(account: CloudTestFixtures.account, logoutPending: false))
        cloud.apply(.directoryLoaded(hosts))
        cloud.apply(.connectStarted("host-b"))

        let presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        let hostB = try #require(hosts.first { $0.hostId == "host-b" })
        let hostC = try #require(hosts.first { $0.hostId == "host-c" })
        #expect(presentation.connectingHostId == "host-b")
        #expect(presentation.blocksOtherSwitches)
        #expect(presentation.statusKey(for: hostB) == .conversationConnectionConnecting)
        #expect(presentation.statusKey(for: hostC) == .cloudHostOnline)
        #expect(presentation.isSwitchDisabled(for: hostB))
        #expect(presentation.isSwitchDisabled(for: hostC))
        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-b", "host-c"])
    }

    @Test("paired, offline and already-authorized hosts are not offered for switching")
    func onlyUnpairedOnlineEligibleHostsAreOffered() throws {
        let fake = FakeCloudAccountService()
        fake.account = CloudTestFixtures.account
        let cloud = CloudTestFixtures.model(fake)
        let hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-paired", access: "none"),
            CloudTestFixtures.host(id: "host-offline", access: "none", online: false),
            CloudTestFixtures.host(id: "host-ready", access: "ready"),
        ]
        cloud.apply(.restored(account: CloudTestFixtures.account, logoutPending: false))
        cloud.apply(.directoryLoaded(hosts))

        let presentation = CloudHostSwitcherPresentation(
            cloud: cloud,
            pairedHostIds: ["host-paired", "host-ready"]
        )

        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-a"])
        #expect(presentation.feedback == nil)
    }

    @Test("a root with no Cloud model offers no switcher hosts or feedback")
    func missingCloudModelIsEmpty() {
        let presentation = CloudHostSwitcherPresentation(cloud: nil, pairedHostIds: [])
        #expect(presentation.feedback == nil)
        #expect(presentation.eligibleHosts.isEmpty)
        #expect(presentation.connectingHostId == nil)
        #expect(!presentation.blocksOtherSwitches)
    }
}

@Suite("Cloud paired-root wiring guards")
struct CloudPairedRootFeedbackWiringTests {
    // Thin glue only: behavior for error/quota/stale/connecting states is
    // covered above by CloudHostSwitcherPresentationTests. These guards catch a
    // view dropping the presenter or the shared devices-sheet modifier.
    @Test("paired root renders presenter feedback and presents the shared devices sheet")
    func pairedRootConsumesPresenter() throws {
        let list = try iosSource("WhaleRein/Views/SessionListView.swift")
        #expect(list.contains("CloudHostSwitcherPresentation("))
        #expect(list.contains("cloudFeedbackSection"))
        #expect(list.contains(".cloudDevicesSheet(cloud)"))

        let sections = try iosSource("WhaleRein/Views/SessionListView+Sections.swift")
        #expect(sections.contains("cloudSwitcher.feedback"))
        #expect(sections.contains("feedback.offersManageDevices"))
        #expect(sections.contains("cloud.openDevicesSheet()"))

        let toolbar = try iosSource("WhaleRein/Views/SessionListView+Toolbar.swift")
        #expect(toolbar.contains("switcher.eligibleHosts"))
        #expect(toolbar.contains("switcher.statusKey(for: candidate)"))
        #expect(toolbar.contains("switcher.isSwitchDisabled(for: candidate)"))

        let sheet = try iosSource("WhaleRein/Views/CloudDevicesSheet.swift")
        #expect(sheet.contains("func cloudDevicesSheet(_ cloud: CloudSignInModel?)"))
        let directory = try iosSource("WhaleRein/Views/CloudDirectoryView.swift")
        #expect(directory.contains(".cloudDevicesSheet(cloud)"))
    }
}
