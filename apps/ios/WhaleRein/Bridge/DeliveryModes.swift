// Capability-aware delivery modes.
//
// The rule (queue when advertised, start-if-idle only while idle, steer when
// advertised) lives in Core's `app_state` module; this file only maps the returned
// labels onto the view enum.

import Foundation
import WhaleReinMobile

enum DeliveryModes {
    static func choices(for capabilities: SessionCapabilities) -> [DeliveryChoice] {
        WhaleReinMobile.deliveryModes(
            supportsQueue: capabilities.supportsQueue,
            supportsStartIfIdle: capabilities.supportsStartIfIdle,
            supportsSteer: capabilities.supportsSteer,
            running: capabilities.running
        ).compactMap(DeliveryChoice.init(rawValue:))
    }

    static func defaultChoice(for capabilities: SessionCapabilities) -> DeliveryChoice? {
        choices(for: capabilities).first
    }

    static func isSupported(_ choice: DeliveryChoice, for capabilities: SessionCapabilities) -> Bool {
        choices(for: capabilities).contains(choice)
    }

    /// Returns the choice to submit, or throws a localized unsupported-mode
    /// error so the composer keeps the draft.
    static func resolve(
        _ requested: DeliveryChoice,
        for capabilities: SessionCapabilities
    ) throws -> DeliveryChoice {
        guard isSupported(requested, for: capabilities) else {
            throw SessionServiceError(.unsupportedDelivery)
        }
        return requested
    }
}
