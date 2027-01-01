// Regressions for the paired root's Cloud host switcher: the error / quota /
// stale / connecting decisions live in `CloudHostSwitcherPresentation` and are
// tested here through Core's projected Cloud state. The wiring guards only
// check that the views consume that presenter and the shared devices sheet.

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
    /// A signed-in model whose directory offers two eligible computers. The
    /// explicit picker landing keeps restore from auto-connecting one of them.
    private func twoEligibleHostsModel() async throws -> (
        cloud: CloudSignInModel, fake: ScriptedCloud
    ) {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.connectGateEnabled = false
        fake.landingOverride = .showPicker
        fake.hosts = [
            CloudTestFixtures.host(id: "host-b", access: "none"),
            CloudTestFixtures.host(id: "host-c", access: "none"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        #expect(fake.connectHostIds.isEmpty)
        return (cloud, fake)
    }

    @Test("a failed switch surfaces the error without offering quota recovery")
    func failedSwitchSurfacesError() async throws {
        let (cloud, fake) = try await twoEligibleHostsModel()
        let host = try #require(cloud.directory.state.hosts.first { $0.hostId == "host-b" })
        var presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.feedback == nil)
        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-b", "host-c"])
        #expect(presentation.statusKey(for: host) == .cloudHostOnline)
        #expect(!presentation.isSwitchDisabled(for: host))

        fake.connectError = ShellError(.timeout)
        await cloud.directory.connect(host)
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
        let host = try #require(cloud.directory.state.hosts.first { $0.hostId == "host-b" })
        fake.connectError = ShellError(.deviceQuotaExceeded)

        await cloud.directory.connect(host)

        #expect(cloud.directory.isPresentingDevicesSheet, "the paired root presents the shared devices sheet")
        #expect(
            cloud.directory.removalRetryHostId == "host-b",
            "Core holds the retry and projects the blocked computer"
        )
        let presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.feedback?.errorCode == .deviceQuotaExceeded)
        #expect(presentation.feedback?.offersManageDevices == true)
        #expect(
            presentation.feedback?.errorKey == L10nKey.errorKey(for: .deviceQuotaExceeded),
            "the paired banner carries the quota guidance"
        )
    }

    @Test("a stale directory offers no switchable hosts and surfaces the refresh error")
    func staleDirectoryOffersNoHosts() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.hosts = [CloudTestFixtures.host(id: "host-b", access: "none")]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

        var presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.feedback == nil)
        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-b"])

        // A failed refresh keeps the rows for context but clears Core's
        // `directory_fresh`, so the switcher stops offering them.
        fake.hostsError = ShellError(.timeout)
        await cloud.directory.refreshDirectory()
        #expect(!cloud.directory.isFresh)

        presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(
            presentation.eligibleHosts.isEmpty,
            "stale rows must not be offered: the model's connect guard would make the tap a silent no-op"
        )
        #expect(presentation.feedback?.errorCode == .timeout)
        #expect(presentation.feedback?.offersManageDevices == false)

        fake.hostsError = nil
        await cloud.directory.refreshDirectory()
        presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.feedback == nil)
        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-b"])
    }

    @Test("a failed empty-directory read still surfaces on the paired root via Core's scoped error")
    func emptyDirectoryReadFailureSurfacesOnPairedRoot() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = []
        fake.hostsError = ShellError(.timeout)
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

        #expect(cloud.errorCode == nil, "empty-directory failures stay off the retained-rows banner")
        #expect(cloud.directoryFailureCode == .timeout)

        let presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.eligibleHosts.isEmpty)
        #expect(presentation.feedback?.errorCode == .timeout)
        #expect(presentation.feedback?.offersManageDevices == false)
    }

    @Test("the connecting host shows progress and blocks concurrent switches")
    func connectingHostShowsProgressAndBlocksOthers() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.connectGateEnabled = true
        let hosts = [
            CloudTestFixtures.host(id: "host-b", access: "none"),
            CloudTestFixtures.host(id: "host-c", access: "none"),
        ]
        fake.hosts = hosts
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

        let hostB = try #require(hosts.first { $0.hostId == "host-b" })
        let hostC = try #require(hosts.first { $0.hostId == "host-c" })
        let connect = Task { await cloud.directory.connect(hostB) }
        await fake.waitForConnectStart()

        let presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.connectingHostId == "host-b")
        #expect(presentation.blocksOtherSwitches)
        #expect(presentation.statusKey(for: hostB) == .conversationConnectionConnecting)
        #expect(presentation.statusKey(for: hostC) == .cloudHostOnline)
        #expect(presentation.isSwitchDisabled(for: hostB))
        #expect(presentation.isSwitchDisabled(for: hostC))
        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-b", "host-c"])

        fake.releaseConnect(hostId: "host-b")
        await connect.value
    }

    @Test("connecting a host opens it even when multiple online hosts keep landing as showPicker")
    func connectingHostOpensWithMultipleOnlineHosts() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.connectGateEnabled = false
        let hosts = [
            CloudTestFixtures.host(id: "host-b", access: "none"),
            CloudTestFixtures.host(id: "host-c", access: "none"),
        ]
        fake.hosts = hosts
        fake.onConnectCloud = { hostId in
            fake.hosts = fake.hosts.map { entry in
                entry.hostId == hostId
                    ? CloudTestFixtures.host(id: hostId, access: "ready")
                    : entry
            }
        }
        var opened: [String] = []
        let cloud = CloudTestFixtures.model(fake)
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()

        let hostB = try #require(hosts.first { $0.hostId == "host-b" })
        await cloud.directory.connect(hostB)

        #expect(opened == ["host-b"])
        #expect(cloud.errorCode == nil)
    }

    @Test("connecting a host surfaces unavailable when directory does not report authorized")
    func connectingHostSurfacesUnavailableWhenUnconfirmed() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.connectGateEnabled = false
        fake.promoteOnConnect = false
        let host = CloudTestFixtures.host(id: "host-b", access: "none")
        fake.hosts = [host]
        var opened: [String] = []
        let cloud = CloudTestFixtures.model(fake)
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()

        await cloud.directory.connect(host)

        #expect(opened.isEmpty)
        #expect(cloud.errorCode == .unavailable)
    }

    @Test("paired, offline and already-authorized hosts are not offered for switching")
    func onlyUnpairedOnlineEligibleHostsAreOffered() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.hosts = [
            CloudTestFixtures.host(id: "host-a", access: "none"),
            CloudTestFixtures.host(id: "host-paired", access: "none"),
            CloudTestFixtures.host(id: "host-offline", access: "none", online: false),
            CloudTestFixtures.host(id: "host-ready", access: "ready"),
        ]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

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

    @Test("switcher hosts follow projected presence, not raw Cloud online or access.online")
    func switcherHostsFollowProjectedPresence() async throws {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.connectGateEnabled = false
        fake.landingOverride = .showPicker
        fake.hosts = [
            CloudTestFixtures.host(
                id: "host-stale-online",
                access: "none",
                online: true,
                displayState: .connectionError(code: "host_offline"),
                displayedOnline: false,
                canRemove: true
            ),
            CloudTestFixtures.host(
                id: "host-raw-offline-connected",
                access: "none",
                online: false,
                displayState: .online,
                displayedOnline: true,
                canRemove: false
            ),
            CloudTestFixtures.host(
                id: "host-connecting",
                access: "none",
                online: true,
                displayState: .connecting,
                displayedOnline: false,
                canRemove: true
            ),
        ]
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()

        let presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])

        #expect(presentation.eligibleHosts.map(\.hostId) == ["host-raw-offline-connected"])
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
        #expect(list.contains("SessionListCloudFeedbackSection("))
        #expect(list.contains(".cloudDevicesSheet(cloud)"))
        #expect(list.contains("cloud?.directory.openDevicesSheet()"))

        let feedback = try iosSource("WhaleRein/Views/SessionListHeaderView.swift")
        #expect(feedback.contains("feedback.offersManageDevices"))
        #expect(feedback.contains("onManageDevices()"))

        let toolbar = try iosSource("WhaleRein/Views/SessionListToolbar.swift")
        #expect(toolbar.contains("switcher.eligibleHosts"))
        #expect(toolbar.contains("switcher.statusKey(for: candidate)"))
        #expect(toolbar.contains("switcher.isSwitchDisabled(for: candidate)"))

        let sheet = try iosSource("WhaleRein/Views/CloudDevicesSheet.swift")
        #expect(sheet.contains("func cloudDevicesSheet(_ cloud: CloudSignInModel?)"))
        let directory = try iosSource("WhaleRein/Views/CloudDirectoryView.swift")
        #expect(directory.contains(".cloudDevicesSheet(cloud)"))
    }
}
