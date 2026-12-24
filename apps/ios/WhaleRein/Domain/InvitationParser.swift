// Pairing link routing and canonical link building.
//
// The invitation grammar itself lives in Core (`parse_invitation`): a scan, a
// paste or a deep link is forwarded to `PairingSubmit` and Core publishes the
// typed parse result in the shell projection. The shell only keeps the parts
// that are genuinely platform-local: deciding whether an incoming URL targets
// the pairing route (deep-link routing) and building canonical links for
// fixtures and the paste affordance.

import Foundation

enum InvitationParser {
    /// Returns true when `url` targets the Standalone pairing route (as opposed
    /// to an unrelated deep link). Malformed parameters on a pairing route still
    /// return true so the pairing surface can hand the raw link to Core and show
    /// its typed parse outcome.
    static func isPairingRoute(_ url: URL) -> Bool {
        guard let components = URLComponents(url: url, resolvingAgainstBaseURL: false),
              let scheme = components.scheme?.lowercased() else {
            return false
        }
        switch scheme {
        case "whalerein":
            let host = components.host?.lowercased()
            let path = components.path.lowercased()
            return host == "pair" || path == "/pair" || path == "pair"
        case "https", "http":
            return components.path.lowercased().contains("pair")
        default:
            return false
        }
    }

    /// Builds a canonical invitation link for fixtures and the paste affordance.
    ///
    /// Core's preflight requires the versioned wire format; the shell treats the
    /// link as opaque input and lets Core parse it.
    static func makeLink(accessURL: URL, token: String, hostId: String, expiresAt: Date? = nil) -> String {
        var components = URLComponents()
        components.scheme = "whalerein"
        components.host = "pair"
        var items = [
            URLQueryItem(name: "v", value: "1"),
            URLQueryItem(name: "access", value: accessURL.absoluteString),
            URLQueryItem(name: "token", value: token),
            URLQueryItem(name: "host", value: hostId),
        ]
        if let expiresAt {
            items.append(URLQueryItem(name: "exp", value: String(Int(expiresAt.timeIntervalSince1970))))
        }
        components.queryItems = items
        return components.url?.absoluteString ?? ""
    }
}
