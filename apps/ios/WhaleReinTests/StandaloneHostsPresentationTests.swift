// Settings self-hosted computer presentation: Core-backed list filtering,
// detail formatting, the one-computer removal confirmation and the
// `RemoveStandaloneHost` dispatch.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Standalone hosts presentation")
@MainActor
struct StandaloneHostsPresentationTests {
    private func host(
        id: String,
        name: String,
        pairedLocally: Bool,
        inCloudDirectory: Bool,
        fingerprint: String = "A4:9F:12:C8",
        accessOrigin: String? = "https://wr.example.com/"
    ) -> HostRow {
        HostRow(
            hostId: id,
            displayName: name,
            fingerprint: fingerprint,
            accessOrigin: accessOrigin,
            online: true,
            protocolVersion: 1,
            agentCount: 0,
            summaryStale: false,
            connectionState: "connected",
            connection: .connected,
            connectionCode: nil,
            authorityLost: false,
            connectionSinceUnixMs: 1_000,
            pairedLocally: pairedLocally,
            inCloudDirectory: inCloudDirectory
        )
    }

    private func makeModel(
        hosts: [HostRow]
    ) throws -> (StandaloneHostsModel, AppStateBridge) {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        var shell = try #require(bridge.shell)
        shell.revision = shell.revision &+ 1_000
        shell.hosts = hosts
        bridge.apply(.shell(shell))
        let model = StandaloneHostsModel(bridge: bridge, hasCA: false)
        model.configure(
            importCA: { _ in nil },
            removeCA: { nil }
        )
        return (model, bridge)
    }

    @Test("only locally paired hosts are listed")
    func filtersPairedHosts() throws {
        let (model, _) = try makeModel(hosts: [
            host(id: "self-hosted-a", name: "Studio Mac", pairedLocally: true, inCloudDirectory: false),
            host(id: "cloud-only", name: "Office PC", pairedLocally: false, inCloudDirectory: true),
        ])
        #expect(model.hosts.map(\.hostId) == ["self-hosted-a"])
        #expect(!model.empty)
    }

    @Test("an empty list reports empty")
    func emptyList() throws {
        let (model, _) = try makeModel(hosts: [
            host(id: "cloud-only", name: "Office PC", pairedLocally: false, inCloudDirectory: true),
        ])
        #expect(model.hosts.isEmpty)
        #expect(model.empty)
    }

    @Test("detail formatting falls back to the opaque Host id and hides empty origins")
    func detailFormatting() throws {
        let (model, _) = try makeModel(hosts: [
            host(id: "self-hosted-a", name: "", pairedLocally: true, inCloudDirectory: false, accessOrigin: nil),
        ])
        let host = try #require(model.host("self-hosted-a"))
        #expect(model.displayName(for: host) == "self-hosted-a")
        #expect(model.accessOrigin(for: host) == nil)
        #expect(model.statusKey(for: host) == .hostsOnline)
    }

    private func makeFixtureModel() throws -> StandaloneHostsModel {
        let bridge = try AppStateBridge.fixture("""
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "sessions": []
        }
        """)
        let model = StandaloneHostsModel(bridge: bridge, hasCA: false)
        model.configure(importCA: { _ in nil }, removeCA: { nil })
        return model
    }

    @Test("removing one host dispatches RemoveStandaloneHost and drops only that computer")
    func removesOneHost() async throws {
        let model = try makeFixtureModel()
        #expect(model.hosts.map(\.hostId) == ["studio-mac"])

        model.requestRemoval(hostId: "studio-mac")
        #expect(model.pendingRemovalHostId == "studio-mac")
        #expect(await model.performRemoval())

        #expect(model.pendingRemovalHostId == nil)
        #expect(model.errorKey == nil)
        #expect(model.hosts.isEmpty, "only the removed computer leaves the list")
    }

    @Test("cancelling the confirmation keeps the computer")
    func cancelRemoval() throws {
        let (model, _) = try makeModel(hosts: [
            host(id: "self-hosted-a", name: "Studio Mac", pairedLocally: true, inCloudDirectory: false),
        ])
        model.requestRemoval(hostId: "self-hosted-a")
        model.cancelRemoval()
        #expect(model.pendingRemovalHostId == nil)
        #expect(model.hosts.count == 1)
    }

    @Test("an unknown Host removal reports an actionable error and changes nothing")
    func removalFailure() async throws {
        let model = try makeFixtureModel()
        model.requestRemoval(hostId: "missing-host")
        #expect(!(await model.performRemoval()))
        #expect(model.errorKey == .errorUnavailable)
        #expect(model.hosts.count == 1)
    }

    @Test("a CA file that cannot be read surfaces the configuration error copy")
    func unreadableCAFileSurfacesError() throws {
        let (model, _) = try makeModel(hosts: [])
        #expect(model.errorKey == nil)

        model.reportCAImportFailure()

        #expect(model.errorKey == .errorConfiguration)
    }
}
