import Foundation
import Testing
@testable import WhaleRein

@Suite("Session switcher cache")
@MainActor
struct SwitcherCacheTests {
    private func preferences() -> PreferencesStore {
        PreferencesStore(directory: makeTempDirectory())
    }

    @Test("Host refresh keeps the last list visible and reset clears it")
    func hostRefresh() async {
        let service = StubSessionService()
        let model = HostListModel(service: service, preferences: preferences())
        await model.load()
        let gate = SuspendedResponse<[HostSummary]>()
        service.hostsHandler = { try await gate.wait() }
        let refresh = Task { await model.load() }
        await gate.waitUntilStarted()
        #expect(model.loadState == .loading)
        #expect(model.hosts.map(\.hostId) == ["studio-mac", "travel-laptop"])
        model.select("travel-laptop")
        #expect(model.selectedHostId == "travel-laptop")
        model.reset()
        gate.resume(with: FixtureCatalog.hosts)
        await refresh.value
        #expect(model.hosts.isEmpty)
        #expect(model.loadState == .idle)
    }

    @Test("session snapshots are scoped to their Host and survive refresh failures")
    func hostScopedSnapshots() async {
        let service = StubSessionService()
        let model = SessionListModel(service: service, preferences: preferences())
        await model.load(hostId: "studio-mac")
        await model.load(hostId: "travel-laptop")
        #expect(model.restoreSnapshot(hostId: "studio-mac"))
        #expect(model.sessions.map(\.sessionId) == ["s-001", "s-002", "s-003", "s-legacy"])
        service.sessionsHandler = { _ in throw SessionServiceError(.unavailable) }
        await model.load(hostId: "studio-mac")
        #expect(model.loadState == .failed(.unavailable))
        #expect(model.isShowingCached)
        #expect(model.sessions.first?.sessionId == "s-001")
        #expect(model.restoreSnapshot(hostId: "travel-laptop"))
        #expect(model.sessions.map(\.sessionId) == ["s-101", "s-102"])
        model.reset()
        #expect(!model.restoreSnapshot(hostId: "studio-mac"))
        #expect(model.sessions.isEmpty)
    }

    @Test("an older Host response cannot replace a restored snapshot")
    func lateResponse() async {
        let service = StubSessionService()
        let model = SessionListModel(service: service, preferences: preferences())
        await model.load(hostId: "studio-mac")
        let gate = SuspendedResponse<[SessionSummary]>()
        service.sessionsHandler = { _ in try await gate.wait() }
        let otherHost = Task { await model.load(hostId: "travel-laptop") }
        await gate.waitUntilStarted()
        #expect(model.restoreSnapshot(hostId: "studio-mac"))
        gate.resume(with: FixtureCatalog.sessions(hostId: "travel-laptop"))
        await otherHost.value
        #expect(model.hostId == "studio-mac")
        #expect(model.sessions.first?.sessionId == "s-001")
        #expect(model.restoreSnapshot(hostId: "travel-laptop"))
        #expect(model.sessions.first?.sessionId == "s-101")
    }

    @Test("reset discards an in-flight session response")
    func resetDuringRefresh() async {
        let service = StubSessionService()
        let model = SessionListModel(service: service, preferences: preferences())
        let gate = SuspendedResponse<[SessionSummary]>()
        service.sessionsHandler = { _ in try await gate.wait() }
        let refresh = Task { await model.load(hostId: "studio-mac") }
        await gate.waitUntilStarted()
        model.reset()
        gate.resume(with: FixtureCatalog.sessions(hostId: "studio-mac"))
        await refresh.value
        #expect(model.loadState == .idle)
        #expect(!model.restoreSnapshot(hostId: "studio-mac"))
    }
}
