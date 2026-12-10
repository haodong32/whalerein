// Draft lifecycle: persistence, isolation and restart durability of the draft
// stores. Conversation-level send retention is covered by the UI journeys.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Draft lifecycle")
@MainActor
struct DraftLifecycleTests {
    @Test("in-memory drafts are isolated per Host and session")
    func isolation() throws {
        let store = InMemoryDraftStore()
        try store.save("alpha", hostId: "studio-mac", sessionId: "s-001")
        try store.save("beta", hostId: "studio-mac", sessionId: "s-002")
        try store.save("gamma", hostId: "travel-laptop", sessionId: "s-001")

        #expect(try store.load(hostId: "studio-mac", sessionId: "s-001") == "alpha")
        #expect(try store.load(hostId: "studio-mac", sessionId: "s-002") == "beta")
        #expect(try store.load(hostId: "travel-laptop", sessionId: "s-001") == "gamma")
    }

    @Test("clearing one draft leaves the others intact")
    func clearOne() throws {
        let store = InMemoryDraftStore()
        try store.save("alpha", hostId: "studio-mac", sessionId: "s-001")
        try store.save("beta", hostId: "studio-mac", sessionId: "s-002")
        try store.clear(hostId: "studio-mac", sessionId: "s-001")

        #expect(try store.load(hostId: "studio-mac", sessionId: "s-001") == nil)
        #expect(try store.load(hostId: "studio-mac", sessionId: "s-002") == "beta")
    }

    @Test("file drafts survive a new store instance and can be cleared")
    func filePersistence() throws {
        let directory = makeTempDirectory()
        let first = try FileDraftStore(dataDirectory: directory)
        try first.save("survive restart", hostId: "studio-mac", sessionId: "s-001")

        let second = try FileDraftStore(dataDirectory: directory)
        #expect(try second.load(hostId: "studio-mac", sessionId: "s-001") == "survive restart")
        #expect(try second.load(hostId: "travel-laptop", sessionId: "s-101") == nil)

        try second.clear(hostId: "studio-mac", sessionId: "s-001")
        #expect(try second.load(hostId: "studio-mac", sessionId: "s-001") == nil)
    }

    @Test("an empty draft removes the stored value")
    func emptyRemoves() throws {
        let store = InMemoryDraftStore()
        try store.save("alpha", hostId: "studio-mac", sessionId: "s-001")
        try store.save("", hostId: "studio-mac", sessionId: "s-001")
        #expect(try store.load(hostId: "studio-mac", sessionId: "s-001") == nil)
    }
}