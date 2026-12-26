// The single deep-link codec used by notifications, live activities and the app
// router. Ids are validated here and are never logged.

import Foundation

struct DeepLinkRoute: Equatable, Hashable, Sendable {
    enum Focus: String, Equatable, Hashable, Sendable {
        case approval
        case question
    }

    enum Target: Equatable, Hashable, Sendable {
        case session(hostId: String, sessionId: String, focus: Focus? = nil)
    }

    static let scheme = "whalerein"
    static let sessionHost = "session"
    /// Longer ids are rejected instead of transported.
    static let maximumIdentifierBytes = 512

    private static let hostQueryItem = "host"
    private static let sessionQueryItem = "session"
    private static let focusQueryItem = "focus"
    private static let fallbackURL = URL(string: "\(scheme)://\(sessionHost)")!

    var target: Target

    init(target: Target) {
        self.target = target
    }

    /// Destination URL for a Live Activity tap, focusing pending input when the
    /// activity is awaiting approval or a question answer.
    static func liveActivityURL(
        hostId: String,
        sessionId: String,
        phase: SessionActivityPhaseValue
    ) -> URL {
        let focus: Focus? = switch phase {
        case .awaitingApproval:
            .approval
        case .awaitingQuestion:
            .question
        case .running, .completed, .failed:
            nil
        }
        return DeepLinkRoute(
            target: .session(hostId: hostId, sessionId: sessionId, focus: focus)
        ).url
    }

    /// Parses `whalerein://session?host=<id>&session=<id>[&focus=approval|question]`.
    /// Rejects unknown scheme/path/host, duplicate or missing query items,
    /// unknown focus values, and oversized ids.
    init?(url: URL) {
        guard let components = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
            return nil
        }
        guard components.scheme?.lowercased() == Self.scheme else { return nil }
        guard components.host?.lowercased() == Self.sessionHost else { return nil }
        guard components.fragment == nil else { return nil }
        let path = components.path
        guard path.isEmpty || path == "/" else { return nil }
        guard let queryItems = components.queryItems,
              queryItems.count == 2 || queryItems.count == 3
        else {
            return nil
        }

        var hostId: String?
        var sessionId: String?
        var focus: Focus?
        for item in queryItems {
            guard let value = item.value, !value.isEmpty else { return nil }
            switch item.name {
            case Self.hostQueryItem:
                guard hostId == nil else { return nil }
                hostId = value
            case Self.sessionQueryItem:
                guard sessionId == nil else { return nil }
                sessionId = value
            case Self.focusQueryItem:
                guard focus == nil, let parsedFocus = Focus(rawValue: value) else { return nil }
                focus = parsedFocus
            default:
                return nil
            }
        }
        guard let hostId, let sessionId,
              hostId.utf8.count <= Self.maximumIdentifierBytes,
              sessionId.utf8.count <= Self.maximumIdentifierBytes
        else {
            return nil
        }
        self.target = .session(hostId: hostId, sessionId: sessionId, focus: focus)
    }

    var url: URL {
        switch target {
        case let .session(hostId, sessionId, focus):
            var components = URLComponents()
            components.scheme = Self.scheme
            components.host = Self.sessionHost
            var items = [
                URLQueryItem(name: Self.hostQueryItem, value: hostId),
                URLQueryItem(name: Self.sessionQueryItem, value: sessionId),
            ]
            if let focus {
                items.append(URLQueryItem(name: Self.focusQueryItem, value: focus.rawValue))
            }
            components.queryItems = items
            // The components above are always valid; the static fallback only
            // keeps the accessor total.
            return components.url ?? Self.fallbackURL
        }
    }
}
