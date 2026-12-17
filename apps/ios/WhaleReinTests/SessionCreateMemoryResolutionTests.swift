// Regressions for remembered session-create working directories.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Session create memory resolution")
struct SessionCreateMemoryResolutionTests {
    @Test("an explicit folder choice beats remembered and recent folders")
    func explicitFolderWins() {
        let remembered = SessionCreateMemory.Entry(agentId: "dsh", cwd: "/work/remembered")

        let choice = SessionCreateMemory.resolveDirectory(
            remembered: remembered,
            explicitCwd: "/work/explicit",
            recentCwds: ["/work/recent"]
        )

        #expect(choice == .folder("/work/explicit"))
    }

    @Test("a remembered folder beats recent folders when no explicit choice was made")
    func rememberedFolderWins() {
        let remembered = SessionCreateMemory.Entry(agentId: "dsh", cwd: "/work/remembered")

        let choice = SessionCreateMemory.resolveDirectory(
            remembered: remembered,
            explicitCwd: nil,
            recentCwds: ["/work/recent"]
        )

        #expect(choice == .folder("/work/remembered"))
    }

    @Test("remembered Use defaults is distinct from no memory")
    func rememberedDefaultsIsDistinctFromNoMemory() {
        let rememberedDefaults = SessionCreateMemory.Entry(agentId: "dsh", cwd: nil)

        let choice = SessionCreateMemory.resolveDirectory(
            remembered: rememberedDefaults,
            explicitCwd: nil,
            recentCwds: ["/work/recent"]
        )

        #expect(choice == .agentDefault)
    }

    @Test("no memory falls back to the first recent folder")
    func noMemoryFallsBackToRecentFolder() {
        let choice = SessionCreateMemory.resolveDirectory(
            remembered: nil,
            explicitCwd: nil,
            recentCwds: ["/work/recent", "/work/older"]
        )

        #expect(choice == .folder("/work/recent"))
    }

    @Test("no memory and no recent folders uses agent defaults")
    func noMemoryNoRecentUsesDefaults() {
        let choice = SessionCreateMemory.resolveDirectory(
            remembered: nil,
            explicitCwd: nil,
            recentCwds: []
        )

        #expect(choice == .agentDefault)
    }

    @Test("saved Use defaults remains a remembered entry")
    func savedDefaultsRemainsRemembered() {
        SessionCreateMemory.clearAll()
        defer { SessionCreateMemory.clearAll() }

        SessionCreateMemory.save(hostId: "host-a", agentId: "dsh", cwd: nil)

        let remembered = SessionCreateMemory.load(hostId: "host-a")
        #expect(remembered == SessionCreateMemory.Entry(agentId: "dsh", cwd: nil))
    }
}
