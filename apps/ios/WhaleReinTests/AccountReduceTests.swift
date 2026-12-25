// Account transitions: status reads and default-Host selection.

import XCTest
import WhaleReinMobile
@testable import WhaleRein

final class AccountReduceTests: XCTestCase {
    private func status(defaultHost: String? = nil) -> ShellSnapshot {
        ProjectionFixtures.shell(defaultHost: defaultHost)
    }

    func testStatusLoadPhases() {
        var state = AccountState()
        state = AccountReduce.reduce(state, .statusLoadStarted)
        XCTAssertTrue(state.status.isLoading)
        state = AccountReduce.reduce(state, .statusLoaded(status(defaultHost: "studio-mac")))
        XCTAssertEqual(state.status.value?.defaultHost, "studio-mac")
        XCTAssertEqual(state.defaultHostId, "studio-mac")
        state = AccountReduce.reduce(state, .statusFailed(.hostOffline))
        XCTAssertEqual(state.status.error, .hostOffline)
    }

    func testReloadDoesNotFlashLoadingAfterSuccess() {
        var state = AccountState()
        state = AccountReduce.reduce(state, .statusLoaded(status()))
        state = AccountReduce.reduce(state, .statusLoadStarted)
        XCTAssertTrue(state.status.isLoaded)
    }

    func testDefaultHost() {
        var state = AccountState()
        state = AccountReduce.reduce(state, .defaultHostSelected("host-1"))
        XCTAssertEqual(state.defaultHostId, "host-1")
        state = AccountReduce.reduce(state, .defaultHostFailed(.hostOffline))
        XCTAssertEqual(state.defaultHostError, .hostOffline)
        state = AccountReduce.reduce(state, .defaultHostSucceeded)
        XCTAssertNil(state.defaultHostError)
    }

    func testMessageIsClearedByAnEvent() {
        var state = AccountState()
        state = AccountReduce.reduce(state, .message(.settingsDefaultSaved))
        XCTAssertEqual(state.statusKey, .settingsDefaultSaved)
        state = AccountReduce.reduce(state, .message(nil))
        XCTAssertNil(state.statusKey)
    }
}
