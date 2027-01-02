// Push update capability and persistence for tracked Live Activity activations.
//
// `LiveActivityPushMode` captures whether an activity can receive remote APNs
// updates or is local-only. `LiveActivityPushModeStore` persists the mode per
// ActivityKit activity ID in `UserDefaults` so cold relaunch can distinguish a
// newly requested `.token` activity awaiting its first push token from a
// `.localOnly` activity eligible for a foreground upgrade.

import Foundation

/// Push update capability for a tracked Live Activity activation.
///
/// Transitions are one-way within an activation:
/// - `.localOnly`: started while remote push was not eligible; eligible for
///   a one-time foreground upgrade to a `.token` activity once Cloud push
///   registration is ready.
/// - `.remoteRequested`: started with `pushType: .token`, but the provider
///   fell back to a tokenless local activity; stays local for the rest of
///   this activation instead of restart-looping on every projection.
/// - `.remoteActive`: started with `pushType: .token` and accepted by the
///   OS, so APNs updates keep the card fresh under the remote stale window.
enum LiveActivityPushMode: String, Equatable, Sendable {
    case localOnly
    case remoteRequested
    case remoteActive

    var usesRemoteStaleWindow: Bool {
        self == .remoteActive
    }

    var canUpgradeToRemote: Bool {
        self == .localOnly
    }

    var logValue: String {
        switch self {
        case .remoteActive: return "active"
        case .localOnly, .remoteRequested: return "local"
        }
    }
}

/// Lightweight `UserDefaults`-backed store mapping ActivityKit activity IDs to
/// their creation push mode so cold relaunch can distinguish a newly requested
/// `.token` activity awaiting its first APNs push token from a `.localOnly`
/// activity that should be upgraded on foreground.
@MainActor
final class LiveActivityPushModeStore {
    enum Key {
        static let pushModes = "whalerein.liveActivity.pushModes"
    }

    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

    func mode(for activityId: String) -> LiveActivityPushMode? {
        guard let raw = readMap()[activityId] else { return nil }
        return LiveActivityPushMode(rawValue: raw)
    }

    func set(_ mode: LiveActivityPushMode, for activityId: String) {
        var map = readMap()
        guard map[activityId] != mode.rawValue else { return }
        map[activityId] = mode.rawValue
        writeMap(map)
    }

    func remove(activityId: String) {
        var map = readMap()
        guard map.removeValue(forKey: activityId) != nil else { return }
        writeMap(map)
    }

    func prune(keeping activeIds: Set<String>) {
        let map = readMap()
        guard !map.isEmpty else { return }
        let filtered = map.filter { activeIds.contains($0.key) }
        guard filtered.count != map.count else { return }
        writeMap(filtered)
    }

    func removeAll() {
        defaults.removeObject(forKey: Key.pushModes)
    }

    private func readMap() -> [String: String] {
        defaults.dictionary(forKey: Key.pushModes) as? [String: String] ?? [:]
    }

    private func writeMap(_ map: [String: String]) {
        if map.isEmpty {
            defaults.removeObject(forKey: Key.pushModes)
        } else {
            defaults.set(map, forKey: Key.pushModes)
        }
    }
}
