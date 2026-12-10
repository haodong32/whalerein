// Capability-aware delivery selection for idle, running, queue and unsupported
// cases. Ordinary Send uses the native queue; steer and start-if-idle are
// explicit alternatives.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Delivery policy")
struct DeliveryPolicyTests {
    @Test("idle work defaults to the native queue and offers explicit alternatives")
    func idle() {
        #expect(DeliveryModes.choices(for: .idle) == [.queue, .send, .steer])
        #expect(DeliveryModes.defaultChoice(for: .idle) == .queue)
    }

    @Test("running work defaults to the native queue")
    func runningDefaultsToQueue() {
        let capabilities = SessionCapabilities(running: true, supportsSteer: true, supportsQueue: true)
        #expect(DeliveryModes.defaultChoice(for: capabilities) == .queue)
        #expect(DeliveryModes.choices(for: capabilities) == [.queue, .steer])
    }

    @Test("a running Source without Queue falls back to Steer")
    func runningWithoutQueue() {
        let capabilities = SessionCapabilities(running: true, supportsSteer: true, supportsQueue: false)
        #expect(DeliveryModes.choices(for: capabilities) == [.steer])
        #expect(DeliveryModes.defaultChoice(for: capabilities) == .steer)
    }

    @Test("an idle Source without Queue falls back to start-if-idle")
    func idleWithoutQueue() {
        let capabilities = SessionCapabilities(running: false, supportsSteer: false, supportsQueue: false)
        #expect(DeliveryModes.choices(for: capabilities) == [.send])
        #expect(DeliveryModes.defaultChoice(for: capabilities) == .send)
    }

    @Test("running work with no supported mode offers nothing")
    func runningWithoutModes() {
        let capabilities = SessionCapabilities(running: true, supportsSteer: false, supportsQueue: false)
        #expect(DeliveryModes.choices(for: capabilities).isEmpty)
        #expect(DeliveryModes.defaultChoice(for: capabilities) == nil)
    }

    @Test("unsupported explicitly selected modes throw a localized error")
    func unsupportedMode() {
        let noModes = SessionCapabilities(running: false, supportsSteer: false, supportsQueue: false)
        #expect(throws: SessionServiceError(.unsupportedDelivery)) {
            _ = try DeliveryModes.resolve(.steer, for: noModes)
        }
        #expect(throws: SessionServiceError(.unsupportedDelivery)) {
            _ = try DeliveryModes.resolve(.queue, for: noModes)
        }
        let running = SessionCapabilities(running: true, supportsSteer: true, supportsQueue: true)
        #expect(throws: SessionServiceError(.unsupportedDelivery)) {
            _ = try DeliveryModes.resolve(.send, for: running)
        }
    }

    @Test("supported modes are returned unchanged")
    func supportedModes() throws {
        let capabilities = SessionCapabilities(running: true, supportsSteer: true, supportsQueue: true)
        #expect(try DeliveryModes.resolve(.steer, for: capabilities) == .steer)
        #expect(try DeliveryModes.resolve(.queue, for: capabilities) == .queue)
        #expect(try DeliveryModes.resolve(.send, for: .idle) == .send)
    }

    @Test("localized delivery labels exist for every choice")
    func deliveryLabels() {
        for choice in DeliveryChoice.allCases {
            let key = L10nKey.deliveryKey(for: choice)
            #expect(!key.string.isEmpty)
        }
    }
}
