import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Operation recovery via AppStateBridge")
@MainActor
struct OperationRecoveryTests {
    @Test("loadRetainedOperations and recoverPendingCommand project into shell snapshot")
    func retainedOperationsLoadAndRecoverThroughBridge() async throws {
        let json = """
        {
          "host_id": "studio-mac",
          "active_session": "s-001",
          "sessions": [
            {
              "session_id": "s-001",
              "title": "Demo",
              "cwd": "/work",
              "created_at_unix_ms": 1,
              "updated_at_unix_ms": 2,
              "running": false,
              "agent_available": true,
              "blank": false,
              "parent_session_id": "",
              "origin": "native",
              "history_cursor": "",
              "source_capabilities": null,
              "queued_prompts": 0,
              "archived": false,
              "instance_id": ""
            }
          ],
          "pending_operations": [
            {
              "operation_id": "op-1",
              "kind": "control",
              "host_id": "studio-mac",
              "session_id": "s-001",
              "status": "pending"
            }
          ]
        }
        """
        let bridge = try AppStateBridge.fixture(json)
        try await bridge.dispatch(.loadRetainedOperations)
        bridge.refresh(.shell)
        let listed = try #require(bridge.shell?.pendingOperations)
        #expect(listed.count == 1)
        #expect(listed[0].operationId == "op-1")

        try await bridge.dispatch(.recoverPendingCommand(operationId: "op-1"))
        bridge.refresh(.shell)
        let recovered = try #require(bridge.shell?.pendingOperations.first { $0.operationId == "op-1" })
        #expect(recovered.status == "confirmed")
    }
}
