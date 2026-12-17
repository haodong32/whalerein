// Per-host memory of the last chosen Agent and working directory for quick
// session creation. Cleared on sign-out and device reset.

import Foundation

enum SessionCreateMemory {
    struct Entry: Codable, Equatable {
        let agentId: String?
        let cwd: String?
    }

    enum DirectoryChoice: Equatable {
        case folder(String)
        case agentDefault
    }

    private static let storageKey = "whalerein.sessionCreateMemory.v1"

    static func load(hostId: String) -> Entry? {
        guard let data = UserDefaults.standard.data(forKey: storageKey),
              let map = try? JSONDecoder().decode([String: Entry].self, from: data)
        else { return nil }
        return map[hostId]
    }

    static func save(hostId: String, agentId: String?, cwd: String?) {
        var map: [String: Entry] = [:]
        if let data = UserDefaults.standard.data(forKey: storageKey),
           let existing = try? JSONDecoder().decode([String: Entry].self, from: data) {
            map = existing
        }
        map[hostId] = Entry(agentId: agentId, cwd: cwd?.isEmpty == false ? cwd : nil)
        if let encoded = try? JSONEncoder().encode(map) {
            UserDefaults.standard.set(encoded, forKey: storageKey)
        }
    }

    static func clearAll() {
        UserDefaults.standard.removeObject(forKey: storageKey)
    }

    static func initialTitle(forCwd cwd: String?) -> String {
        if let cwd, !cwd.isEmpty {
            let last = URL(fileURLWithPath: cwd).lastPathComponent
            if !last.isEmpty && last != "/" { return last }
        }
        return L10n.sessionsCreateTitle.string
    }

    /// Resolve the create sheet's directory choice. An explicit choice (a
    /// folder context) wins; otherwise the Host's remembered entry applies,
    /// including an explicit "Use defaults" choice stored as a nil cwd. Only a
    /// Host with no remembered entry falls back to its recent folders.
    static func resolveDirectory(
        remembered: Entry?,
        explicitCwd: String?,
        recentCwds: [String]
    ) -> DirectoryChoice {
        if let explicitCwd, !explicitCwd.isEmpty {
            return .folder(explicitCwd)
        }
        if let remembered {
            if let cwd = remembered.cwd, !cwd.isEmpty {
                return .folder(cwd)
            }
            return .agentDefault
        }
        if let recent = recentCwds.first(where: { !$0.isEmpty }) {
            return .folder(recent)
        }
        return .agentDefault
    }
}
