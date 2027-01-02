// Presentation consumption of Core's Cloud directory classification.
//
// Core owns the truth table (`CloudHostAccess::classify`, covered by a
// table-driven Rust test) and projects the typed value on every snapshot. The
// shell now renders that generated value directly, so this suite pins the
// projection passthrough and the landing rule's consumer instead of a mapping.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Cloud directory access")
@MainActor
struct CloudDirectoryAccessTests {
    @Test("Core's typed access classification reaches the Cloud projection verbatim")
    func carriesTheCoreClassification() throws {
        func projection(deviceAccess: String, enrollmentState: String, enrolled: Bool) throws
            -> CloudDirectoryHostEntry {
            let bridge = try AppStateBridge.fixture("""
            {
              "host_id": "studio-mac",
              "active_session": "",
              "cloud_signed_in": true,
              "sessions": [],
              "cloud_directory": [{
                "host_id": "host",
                "display_name": "Host",
                "agent_count": 0,
                "connected_clients": 0,
                "summary_observed_at_unix_ms": 0,
                "summary_stale": false,
                "enrolled": \(enrolled),
                "online": true,
                "presence": "online",
                "observation": "observed",
                "enrollment_state": "\(enrollmentState)",
                "pairing_eligible": true,
                "device_access": "\(deviceAccess)"
              }]
            }
            """)
            return try #require(bridge.cloudProjection.directory.first)
        }

        // A confirmed grant opens directly and keeps the online bit.
        #expect(try projection(deviceAccess: "ready", enrollmentState: "enrolled", enrolled: true)
            .access == .authorized(online: true))
        // An absent grant on a pairing-eligible computer requires connect.
        #expect(try projection(deviceAccess: "absent", enrollmentState: "enrolled", enrolled: true)
            .access == .eligible(online: true))
        // Enrollment disabled: Core projects unavailable regardless of the grant.
        #expect(
            try projection(
                deviceAccess: "granted",
                enrollmentState: "enrollment_disabled",
                enrolled: true
            ).access == .unavailable
        )
        // A revoked grant cannot be opened.
        #expect(try projection(deviceAccess: "revoked", enrollmentState: "enrolled", enrolled: true)
            .access == .unavailable)
    }

    @MainActor
    @Test("an unavailable directory row never opens a computer")
    func unavailableRowsDoNotOpen() {
        let host = CloudTestFixtures.host(id: "host-a", access: "revoked")
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [host]
        fake.directoryFresh = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        cloud.directory.openHost(host)

        #expect(opened.isEmpty, "only an authorized row may open a computer")
    }
}

/// The landing decision is Core's. These tests script each `CloudLandingAction`
/// the projection can carry and assert the presentation performs exactly that
/// action — and nothing when Core says the picker.
@Suite("Cloud landing projection")
@MainActor
struct CloudLandingProjectionTests {
    private func model(
        landing: CloudLandingAction,
        hosts: [CloudDirectoryHostEntry]
    ) -> (cloud: CloudSignInModel, fake: ScriptedCloud) {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = landing
        fake.connectGateEnabled = false
        fake.hosts = hosts
        let cloud = CloudTestFixtures.model(fake)
        return (cloud, fake)
    }

    @Test("Core's openAuthorized landing opens that computer without a connect")
    func openAuthorizedLandingOpens() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready")
        let (cloud, fake) = model(landing: .openAuthorized(hostId: "host-a"), hosts: [host])
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(opened == ["host-a"])
        #expect(cloud.autoOpenedHostId == "host-a")
        #expect(fake.connectHostIds.isEmpty)
    }

    @Test("Core's autoConnect landing connects that computer and opens the confirmed row")
    func autoConnectLandingConnects() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "none")
        let (cloud, fake) = model(landing: .autoConnect(hostId: "host-a"), hosts: [host])
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(fake.connectHostIds == ["host-a"])
        #expect(opened == ["host-a"])
    }

    @Test("Core's showPicker landing performs no action")
    func showPickerLandingDoesNothing() async throws {
        let hosts = [
            CloudTestFixtures.host(id: "host-a", access: "ready"),
            CloudTestFixtures.host(id: "host-b", access: "none"),
        ]
        let (cloud, fake) = model(landing: .showPicker, hosts: hosts)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(opened.isEmpty)
        #expect(fake.connectHostIds.isEmpty)
        #expect(cloud.directory.state.hosts.count == 2)
    }

    @Test("a stale directory never acts on a landing action")
    func staleDirectoryDoesNotLand() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready")
        let (cloud, fake) = model(landing: .openAuthorized(hostId: "host-a"), hosts: [host])
        fake.directoryFresh = false
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.applyShellRestore(allowAutoRoute: true)

        #expect(opened.isEmpty, "Core marks a stale directory not fresh; the shell must not land")
    }
}

/// CC-3 / BUG-042: Cloud presence (`online`) and `CloudHostAccess`'s associated
/// `online` bit are raw Cloud summary values. Core resolves
/// `displayed_online`/`display_state`/`can_remove` once by joining them with
/// this device's Host connection. Sections and action gates must follow the
/// projected fields, not the raw presence bits.
@Suite("Cloud directory projected presence")
@MainActor
struct CloudDirectoryProjectedPresenceTests {
    private func makeCloud(
        hosts: [CloudDirectoryHostEntry],
        landing: CloudLandingAction? = nil
    ) -> (cloud: CloudSignInModel, fake: ScriptedCloud) {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.connectGateEnabled = false
        fake.landingOverride = landing
        fake.hosts = hosts
        let cloud = CloudTestFixtures.model(fake)
        return (cloud, fake)
    }

    /// Cloud summary says online, but this device's connection snapshot says
    /// the Host is unreachable.
    private func staleOnline(id: String, access: String = "ready") -> CloudDirectoryHostEntry {
        CloudTestFixtures.host(
            id: id,
            access: access,
            online: true,
            displayState: .connectionError(code: "host_offline"),
            displayedOnline: false,
            canRemove: true
        )
    }

    /// Cloud summary says offline/stale, but this device is connected.
    private func connectedOfflineSummary(id: String, access: String = "ready") -> CloudDirectoryHostEntry {
        CloudTestFixtures.host(
            id: id,
            access: access,
            online: false,
            displayState: .online,
            displayedOnline: true,
            canRemove: false
        )
    }

    @Test("sections follow projected presence for online, offline and transient states")
    func sectionsFollowProjectedPresence() {
        let hosts = [
            staleOnline(id: "raw-online-error"),
            connectedOfflineSummary(id: "raw-offline-connected"),
            CloudTestFixtures.host(
                id: "raw-online-connecting",
                access: "none",
                online: true,
                displayState: .connecting,
                displayedOnline: false,
                canRemove: true
            ),
            CloudTestFixtures.host(
                id: "raw-online-reconnecting",
                access: "ready",
                online: true,
                displayState: .reconnecting,
                displayedOnline: false,
                canRemove: true
            ),
            CloudTestFixtures.host(id: "offline", access: "none", online: false),
        ]

        let sections = CloudDirectoryRowPresentation.sections(hosts)

        #expect(sections.online.map(\.hostId) == ["raw-offline-connected"])
        #expect(sections.offline.map(\.hostId) == [
            "raw-online-error", "raw-online-connecting", "raw-online-reconnecting", "offline",
        ])
        #expect(sections.onlineCount == 1)
        #expect(sections.offlineCount == 4)
    }

    @Test("connect and row activation follow projected presence, never raw access.online")
    func actionGatesFollowProjectedPresence() {
        let eligibleStaleOnline = staleOnline(id: "eligible-stale", access: "none")
        let eligibleConnected = connectedOfflineSummary(id: "eligible-connected", access: "none")
        let eligibleConnecting = CloudTestFixtures.host(
            id: "eligible-connecting",
            access: "none",
            online: true,
            displayState: .connecting,
            displayedOnline: false,
            canRemove: true
        )
        let eligibleOnline = CloudTestFixtures.host(id: "eligible-online", access: "none")
        let unavailable = CloudTestFixtures.host(
            id: "unavailable",
            access: "revoked",
            online: true,
            displayState: .unavailable,
            displayedOnline: false,
            canRemove: true
        )
        let authorizedStaleOnline = staleOnline(id: "authorized-stale", access: "ready")
        let authorizedConnected = connectedOfflineSummary(id: "authorized-connected", access: "ready")

        // Eligible rows may connect only while Core projects them online.
        #expect(!CloudDirectoryRowPresentation.canConnect(eligibleStaleOnline))
        #expect(!CloudDirectoryRowPresentation.canActivate(eligibleStaleOnline))
        #expect(!CloudDirectoryRowPresentation.canAutoConnect(eligibleStaleOnline))
        #expect(CloudDirectoryRowPresentation.canConnect(eligibleConnected))
        #expect(CloudDirectoryRowPresentation.canActivate(eligibleConnected))
        #expect(CloudDirectoryRowPresentation.canAutoConnect(eligibleConnected))
        #expect(!CloudDirectoryRowPresentation.canConnect(eligibleConnecting))
        #expect(!CloudDirectoryRowPresentation.canActivate(eligibleConnecting))
        #expect(CloudDirectoryRowPresentation.canConnect(eligibleOnline))
        #expect(CloudDirectoryRowPresentation.canActivate(eligibleOnline))
        #expect(!CloudDirectoryRowPresentation.canConnect(unavailable))
        #expect(!CloudDirectoryRowPresentation.canActivate(unavailable))
        #expect(!CloudDirectoryRowPresentation.canAutoOpen(unavailable))

        // An authorized row stays explicitly openable for an offline retry,
        // but Core-driven auto-open/auto-connect requires projected online.
        #expect(CloudDirectoryRowPresentation.canActivate(authorizedStaleOnline))
        #expect(CloudDirectoryRowPresentation.canActivate(authorizedConnected))
        #expect(!CloudDirectoryRowPresentation.canAutoOpen(authorizedStaleOnline))
        #expect(CloudDirectoryRowPresentation.canAutoOpen(authorizedConnected))
        #expect(!CloudDirectoryRowPresentation.canAutoConnect(authorizedStaleOnline))
    }

    @Test("an eligible raw-online row projected offline does not start a connect")
    func projectedOfflineEligibleHostDoesNotConnect() async throws {
        let stale = staleOnline(id: "host-eligible-stale", access: "none")
        let (cloud, fake) = makeCloud(hosts: [stale], landing: .showPicker)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()

        let host = try #require(cloud.directory.state.hosts.first)
        #expect(host.online, "fixture must keep the raw Cloud presence online")
        #expect(!host.displayedOnline)
        await cloud.directory.connect(host)

        #expect(fake.connectHostIds.isEmpty, "Core projects this computer unreachable; connect must not run")
        #expect(opened.isEmpty)
        #expect(cloud.directory.isConnectingHostId == nil)
    }

    @Test("an eligible raw-offline row projected online can still connect")
    func projectedOnlineEligibleHostConnectsDespiteRawOffline() async throws {
        let connected = connectedOfflineSummary(id: "host-eligible-connected", access: "none")
        let (cloud, fake) = makeCloud(hosts: [connected], landing: .showPicker)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()

        let host = try #require(cloud.directory.state.hosts.first)
        #expect(!host.online, "fixture must keep the raw Cloud summary offline")
        #expect(host.displayedOnline)
        await cloud.directory.connect(host)

        #expect(fake.connectHostIds == ["host-eligible-connected"])
        #expect(opened == ["host-eligible-connected"])
    }

    @Test("Core landing does not auto-open an authorized row projected offline")
    func landingSkipsProjectedOfflineAuthorizedHost() async throws {
        let stale = staleOnline(id: "host-authorized-stale", access: "ready")
        let (cloud, fake) = makeCloud(
            hosts: [stale],
            landing: .openAuthorized(hostId: stale.hostId)
        )
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(opened.isEmpty, "an auto-route must not open a computer Core paints as unreachable")
        #expect(cloud.autoOpenedHostId == nil)
        #expect(cloud.directory.state.hosts.map(\.hostId) == [stale.hostId])
        #expect(fake.connectHostIds.isEmpty)
    }

    @Test("Core landing does not auto-connect an eligible row projected offline")
    func landingSkipsProjectedOfflineEligibleHost() async throws {
        let stale = staleOnline(id: "host-eligible-stale", access: "none")
        let (cloud, fake) = makeCloud(
            hosts: [stale],
            landing: .autoConnect(hostId: stale.hostId)
        )
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(fake.connectHostIds.isEmpty, "auto-connect must not run for a projected-offline row")
        #expect(opened.isEmpty)
        #expect(cloud.autoConnectingHostName == nil)
    }

    @Test("Core landing may auto-open an authorized row projected online despite raw offline presence")
    func landingOpensProjectedOnlineAuthorizedHost() async throws {
        let connected = connectedOfflineSummary(id: "host-authorized-connected", access: "ready")
        let (cloud, fake) = makeCloud(
            hosts: [connected],
            landing: .openAuthorized(hostId: connected.hostId)
        )
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(opened == ["host-authorized-connected"])
        #expect(fake.connectHostIds.isEmpty)
        #expect(cloud.autoOpenedHostId == "host-authorized-connected")
    }

    @Test("an authorized row projected offline remains explicitly openable for retry")
    func explicitOpenOfProjectedOfflineAuthorizedRowRemainsAvailable() async throws {
        let stale = staleOnline(id: "host-authorized-stale", access: "ready")
        let (cloud, fake) = makeCloud(hosts: [stale], landing: .showPicker)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }
        await cloud.restore()
        #expect(fake.hosts.map(\.hostId) == ["host-authorized-stale"])

        let host = try #require(cloud.directory.state.hosts.first)
        #expect(!host.displayedOnline)
        cloud.directory.openHost(host)

        #expect(opened == ["host-authorized-stale"], "explicit authorized open is the retry path")
    }
}

/// Cloud directory reads are fenced per call. Core drops a superseded read's
/// commit and still projects the newest outcome; the shell must mirror that so
/// an older success cannot clear a newer failure banner, stop the newest
/// spinner, or land a second time.
@Suite("Cloud directory read fence")
@MainActor
struct CloudDirectoryReadFenceTests {
    private func makeCloud(
        hosts: [CloudDirectoryHostEntry]
    ) async -> (cloud: CloudSignInModel, fake: ScriptedCloud) {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = .showPicker
        fake.hosts = hosts
        let cloud = CloudTestFixtures.model(fake)
        await cloud.restore()
        return (cloud, fake)
    }

    @Test("a stale success after a newer failure keeps the error banner and stale state")
    func staleSuccessAfterNewerFailureKeepsError() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready")
        let (cloud, fake) = await makeCloud(hosts: [host])
        #expect(cloud.directory.errorKey == nil)
        #expect(cloud.directory.isFresh)
        fake.hostsGateEnabled = true

        let older = Task { await cloud.directory.loadDirectory() }
        await fake.waitForHostsRequest(2)
        let newer = Task { await cloud.directory.loadDirectory() }
        await fake.waitForHostsRequest(3)
        #expect(cloud.directory.isRefreshing)

        // Newer read B fails first: Core records the directory failure and
        // clears freshness while keeping the retained rows visible.
        fake.releaseHosts(1, with: .failure(ShellError(.timeout)))
        await newer.value
        let failureKey = try #require(cloud.directory.errorKey)
        #expect(
            cloud.errorCode == .timeout,
            "the newer failure is recorded as the local dispatch error"
        )
        #expect(!cloud.directory.isFresh)
        #expect(cloud.directory.state.hosts.map(\.hostId) == ["host-a"])
        #expect(!cloud.directory.isRefreshing)
        #expect(
            CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: []).feedback?.errorCode
                == .timeout
        )

        // Older read A now completes successfully; Core drops the stale data
        // and keeps the failure/freshness projection.
        fake.releaseHosts(0, with: .success([host]))
        await older.value

        #expect(
            cloud.directory.errorKey == failureKey,
            "a stale success must not clear the newer failure banner"
        )
        // the local dispatch error is owned by the newer failure. Core
        // keeps its scoped failure for the retained rows either way, so only
        // this local value proves the shell's success fence (not Core's
        // fallback) kept the banner truthful.
        #expect(
            cloud.errorCode == .timeout,
            "a stale success must not clear the local dispatch error owned by the newer failure"
        )
        #expect(
            !cloud.directory.isFresh,
            "retained rows stay stale until the newest read succeeds"
        )
        #expect(cloud.directory.state.hosts.map(\.hostId) == ["host-a"])
        #expect(!cloud.directory.isRefreshing)
        #expect(
            CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: []).feedback?.errorCode
                == .timeout
        )
    }

    @Test("an older completion cannot stop the newest refresh spinner")
    func olderCompletionKeepsNewestRefreshing() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready")
        let (cloud, fake) = await makeCloud(hosts: [host])
        fake.hostsGateEnabled = true

        let older = Task { await cloud.directory.loadDirectory() }
        await fake.waitForHostsRequest(2)
        let newer = Task { await cloud.directory.loadDirectory() }
        await fake.waitForHostsRequest(3)
        #expect(cloud.directory.isRefreshing)

        // The older read returns first while the newest read is still in flight.
        fake.releaseHosts(0, with: .success([host]))
        await older.value
        #expect(
            cloud.directory.isRefreshing,
            "the refresh spinner belongs to the newest read until it finishes"
        )
        #expect(cloud.directory.errorKey == nil)
        #expect(cloud.directory.isFresh)

        fake.releaseHosts(0, with: .success([host]))
        await newer.value
        #expect(!cloud.directory.isRefreshing)
        #expect(cloud.directory.isFresh)
        #expect(cloud.directory.errorKey == nil)
    }

    @Test("a stale success does not land again after the newer read landed")
    func staleSuccessDoesNotLandAgain() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready", online: true)
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [host]
        fake.landingOverride = .openAuthorized(hostId: "host-a")
        fake.hostsGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        let older = Task { await cloud.directory.loadDirectory(allowAutoRoute: true) }
        await fake.waitForHostsRequest(1)
        let newer = Task { await cloud.directory.loadDirectory(allowAutoRoute: true) }
        await fake.waitForHostsRequest(2)

        fake.releaseHosts(1, with: .success([host]))
        await newer.value
        #expect(opened == ["host-a"])
        #expect(cloud.autoOpenedHostId == "host-a")
        #expect(!cloud.directory.isRefreshing)

        fake.releaseHosts(0, with: .success([host]))
        await older.value

        #expect(
            opened == ["host-a"],
            "a superseded read must not land the same computer a second time"
        )
        #expect(!cloud.directory.isRefreshing)
    }

    @Test("a stale failure after a newer success neither raises an error nor lands again")
    func staleFailureAfterNewerSuccessIsIgnored() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready", online: true)
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [host]
        fake.landingOverride = .openAuthorized(hostId: "host-a")
        fake.hostsGateEnabled = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        let older = Task { await cloud.directory.loadDirectory(allowAutoRoute: true) }
        await fake.waitForHostsRequest(1)
        let newer = Task { await cloud.directory.loadDirectory(allowAutoRoute: true) }
        await fake.waitForHostsRequest(2)

        // The newer read succeeds and lands once; Core keeps its projection
        // when the older read later reports a failure.
        fake.releaseHosts(1, with: .success([host]))
        await newer.value
        #expect(opened == ["host-a"])
        #expect(cloud.directory.errorKey == nil)
        #expect(cloud.directory.isFresh)

        fake.releaseHosts(0, with: .failure(ShellError(.timeout)))
        await older.value

        #expect(cloud.directory.errorKey == nil, "a stale failure must not raise an error")
        #expect(cloud.directory.isFresh)
        #expect(
            opened == ["host-a"],
            "a stale failure must not trigger another landing"
        )
        #expect(!cloud.directory.isRefreshing)
        #expect(
            CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: []).feedback == nil
        )
    }

    @Test("a stale thrown failure after a newer success reaches the catch fence without raising a local error")
    func staleThrownFailureAfterNewerSuccessIsIgnoredByCatchFence() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready", online: true)
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [host]
        fake.landingOverride = .openAuthorized(hostId: "host-a")
        fake.hostsGateEnabled = true
        // superseded failures throw straight to the shell without Core
        // mutating its projection, so only the model's catch fence ignores them.
        fake.hostsThrowsStaleFailures = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        let older = Task { await cloud.directory.loadDirectory(allowAutoRoute: true) }
        await fake.waitForHostsRequest(1)
        let newer = Task { await cloud.directory.loadDirectory(allowAutoRoute: true) }
        await fake.waitForHostsRequest(2)

        // The newer read succeeds and lands once.
        fake.releaseHosts(1, with: .success([host]))
        await newer.value
        #expect(opened == ["host-a"])
        #expect(cloud.errorCode == nil)
        #expect(cloud.directory.errorKey == nil)
        #expect(cloud.directory.isFresh)
        #expect(!cloud.directory.isRefreshing)

        // The older read now throws a stale timeout into the shell's catch.
        fake.releaseHosts(0, with: .failure(ShellError(.timeout)))
        await older.value

        #expect(
            cloud.errorCode == nil,
            "a stale thrown failure must not become the local dispatch error after a newer success"
        )
        #expect(cloud.directory.errorKey == nil)
        #expect(cloud.directory.isFresh)
        #expect(
            opened == ["host-a"],
            "a stale thrown failure must not trigger another landing"
        )
        #expect(!cloud.directory.isRefreshing)
        #expect(
            CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: []).feedback == nil
        )
    }

    @Test("a stale thrown failure while the newest read is pending keeps the spinner and local error clear")
    func staleThrownFailureWhileNewerPendingIsIgnoredByCatchFence() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready")
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [host]
        fake.landingOverride = .showPicker
        fake.directoryFresh = true
        fake.hostsGateEnabled = true
        fake.hostsThrowsStaleFailures = true
        let cloud = CloudTestFixtures.model(fake)
        #expect(cloud.directory.isFresh)

        let older = Task { await cloud.directory.loadDirectory() }
        await fake.waitForHostsRequest(1)
        let newer = Task { await cloud.directory.loadDirectory() }
        await fake.waitForHostsRequest(2)
        #expect(cloud.directory.isRefreshing)

        // The older read throws while the newest read is still gated: the
        // shell's catch fence must not stop the newer spinner or raise an error.
        fake.releaseHosts(0, with: .failure(ShellError(.timeout)))
        await older.value
        #expect(
            cloud.directory.isRefreshing,
            "a stale thrown failure must not stop the newest read's spinner"
        )
        #expect(
            cloud.errorCode == nil,
            "a stale thrown failure must not raise a local error over the pending newest read"
        )
        #expect(cloud.directory.errorKey == nil)
        #expect(cloud.directory.isFresh)

        // The newest read succeeds; the stale throw left no residue.
        fake.releaseHosts(0, with: .success([host]))
        await newer.value
        #expect(!cloud.directory.isRefreshing)
        #expect(cloud.directory.isFresh)
        #expect(cloud.errorCode == nil)
        #expect(cloud.directory.errorKey == nil)
    }

    @Test("Core's retained directory failure explains stale rows without a local dispatch error")
    func retainedRowsShowCoreDirectoryFailure() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready")
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [host]
        fake.directoryFresh = true
        fake.landingOverride = .showPicker
        fake.recordDirectoryFailure(ShellError(.timeout))
        let cloud = CloudTestFixtures.model(fake)

        #expect(!cloud.directory.isFresh)
        #expect(cloud.directory.state.hosts.map(\.hostId) == ["host-a"])
        #expect(cloud.errorCode == nil, "no local dispatch error is present")
        #expect(
            cloud.directory.errorKey == ErrorCode.timeout.errorKey,
            "retained rows whose actions are disabled must still explain Core's failure"
        )
        let presentation = CloudHostSwitcherPresentation(cloud: cloud, pairedHostIds: [])
        #expect(presentation.feedback?.errorCode == .timeout)
    }
}
