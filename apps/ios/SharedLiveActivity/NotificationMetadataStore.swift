// App Group JSON index of the local display metadata for one app instance.
//
// Phase 1's app runtime writes it so a notification can be enriched without
// reading session content; Phase 2's Notification Service Extension reads it.
// The file holds labels only: no message content, tool parameters or tokens.

import Foundation

struct NotificationMetadataEntry: Codable, Equatable, Sendable {
    var hostId: String
    var sessionId: String
    var title: String
    var workspaceLabel: String?
    var hostLabel: String
    var agentLabel: String?
    /// Seconds since the Unix epoch; used for the bounded LRU trim.
    var updatedAt: TimeInterval
}

/// Per-instance JSON index stored in the App Group container.
///
/// The schema is `{ schemaVersion, hidesTitleOnLockScreen, instances: {
/// [instanceId]: { [routeKey]: entry } } }`. Each instance is scoped separately
/// so switching the debug channel never leaks metadata between channels. Writes
/// are atomic, file-protected with `.completeUntilFirstUserAuthentication`, and
/// trim each instance to `maximumEntriesPerInstance` by `updatedAt`.
///
/// An injected `containerURL` is used verbatim (unit tests pass a temporary
/// directory; the app runtime passes the channel-specific App Group container).
/// When `containerURL` is nil (missing App Group container or Mac Catalyst),
/// reads are empty and writes are no-ops so one build channel never falls back
/// into another channel's container.
final class NotificationMetadataStore {
    static let schemaVersion = 1
    static let maximumEntriesPerInstance = 200
    static let fileName = "whalerein-notification-metadata-v1.json"
    /// Default App Group when the caller does not inject a container. The app
    /// runtime injects the channel-specific container instead.
    static let appGroupIdentifier = "group.com.whalerein.ios"

    private struct Document: Codable {
        var schemaVersion: Int
        var hidesTitleOnLockScreen: Bool
        /// Instance id that most recently wrote metadata, preferred by the
        /// Notification Service Extension during cross-bucket lookup.
        var activeInstanceId: String?
        var instances: [String: [String: NotificationMetadataEntry]]

        static let empty = Document(
            schemaVersion: NotificationMetadataStore.schemaVersion,
            hidesTitleOnLockScreen: false,
            activeInstanceId: nil,
            instances: [:]
        )
    }

    private let fileManager: FileManager
    private let instanceId: String
    private let clock: () -> Date
    private let directoryURL: URL?
    private let lock = NSLock()

    init(
        containerURL: URL?,
        instanceId: String,
        fileManager: FileManager = .default,
        clock: @escaping () -> Date = Date.init
    ) {
        self.fileManager = fileManager
        self.instanceId = instanceId
        self.clock = clock
        self.directoryURL = containerURL
    }

    /// Absolute JSON path, or nil when no container is available.
    var fileURL: URL? {
        directoryURL?.appendingPathComponent(Self.fileName)
    }

    // MARK: - Entries

    /// Every entry for this instance keyed by `routeKey`. A missing, corrupt or
    /// foreign-version file loads as empty and is replaced by the next write.
    func load() throws -> [String: NotificationMetadataEntry] {
        try withLock {
            try readDocument().instances[instanceId] ?? [:]
        }
    }

    func entry(for routeKey: String) throws -> NotificationMetadataEntry? {
        try load()[routeKey]
    }

    /// Route-key lookup across instance buckets.
    ///
    /// Prefers the current store's `instanceId`, then the document's recorded
    /// `activeInstanceId` (used by the Notification Service Extension), and
    /// finally the most recently updated match across remaining buckets so
    /// resolution is deterministic.
    func entry(forRouteKey routeKey: String) throws -> NotificationMetadataEntry? {
        try withLock {
            let document = try readDocument()
            if let entry = document.instances[instanceId]?[routeKey] {
                return entry
            }
            if let active = document.activeInstanceId,
               active != instanceId,
               let entry = document.instances[active]?[routeKey] {
                return entry
            }
            return document.instances
                .compactMap { $0.value[routeKey] }
                .max { lhs, rhs in lhs.updatedAt < rhs.updatedAt }
        }
    }

    /// Convenience write for the app runtime: stamps `updatedAt` with the clock.
    func upsert(
        routeKey: String,
        hostId: String,
        sessionId: String,
        title: String,
        workspaceLabel: String?,
        hostLabel: String,
        agentLabel: String?
    ) throws {
        let entry = NotificationMetadataEntry(
            hostId: hostId,
            sessionId: sessionId,
            title: title,
            workspaceLabel: workspaceLabel,
            hostLabel: hostLabel,
            agentLabel: agentLabel,
            updatedAt: clock().timeIntervalSince1970
        )
        try upsert(entry, for: routeKey)
    }

    func upsert(_ entry: NotificationMetadataEntry, for routeKey: String) throws {
        try mutateDocument { document in
            var entries = document.instances[instanceId] ?? [:]
            var merged = entry
            if merged.workspaceLabel == nil, let existing = entries[routeKey] {
                merged.workspaceLabel = existing.workspaceLabel
            }
            entries[routeKey] = merged
            document.instances[instanceId] = Self.trim(entries)
            document.activeInstanceId = instanceId
        }
    }

    /// Merges a batch of session display entries in one atomic write, skipping
    /// disk I/O when nothing in the stored document changed.
    func syncBatch(
        _ batch: [String: NotificationMetadataEntry],
        evictingRouteKeys: Set<String> = [],
        activeHostIds: Set<String>? = nil
    ) throws {
        if batch.isEmpty
            && evictingRouteKeys.isEmpty
            && (activeHostIds == nil || activeHostIds?.isEmpty == true) {
            return
        }
        try withLock {
            var document = try readDocument()
            var entries = document.instances[instanceId] ?? [:]
            var changed = document.activeInstanceId != instanceId
            if let activeHostIds, !activeHostIds.isEmpty {
                let staleHostKeys = entries.compactMap { key, value in
                    activeHostIds.contains(value.hostId) ? nil : key
                }
                for key in staleHostKeys {
                    entries.removeValue(forKey: key)
                    changed = true
                }
            }
            for staleKey in evictingRouteKeys where batch[staleKey] == nil {
                if entries.removeValue(forKey: staleKey) != nil {
                    changed = true
                }
            }
            for (routeKey, incoming) in batch {
                var merged = incoming
                if let existing = entries[routeKey] {
                    merged.updatedAt = max(existing.updatedAt, incoming.updatedAt)
                    if merged.workspaceLabel == nil {
                        merged.workspaceLabel = existing.workspaceLabel
                    }
                    if existing == merged {
                        continue
                    }
                }
                entries[routeKey] = merged
                changed = true
            }
            guard changed else { return }
            document.instances[instanceId] = Self.trim(entries)
            document.activeInstanceId = instanceId
            try write(document)
        }
    }

    func remove(routeKey: String) throws {
        try mutateDocument { document in
            var entries = document.instances[instanceId] ?? [:]
            guard entries.removeValue(forKey: routeKey) != nil else { return }
            document.instances[instanceId] = entries
        }
    }

    /// Removes every route for this instance. Other instances and the
    /// lock-screen privacy preference are untouched.
    func removeAll() throws {
        try mutateDocument { document in
            document.instances.removeValue(forKey: instanceId)
        }
    }

    // MARK: - Privacy preference

    var hidesTitleOnLockScreen: Bool {
        get {
            (try? withLock { try readDocument().hidesTitleOnLockScreen }) ?? false
        }
        set {
            try? withLock {
                var document = try readDocument()
                guard document.hidesTitleOnLockScreen != newValue else { return }
                document.hidesTitleOnLockScreen = newValue
                try write(document)
            }
        }
    }

    // MARK: - Persistence

    private func withLock<T>(_ body: () throws -> T) rethrows -> T {
        lock.lock()
        defer { lock.unlock() }
        return try body()
    }

    private func mutateDocument(
        _ mutate: (inout Document) throws -> Void
    ) throws {
        try withLock {
            var document = try readDocument()
            try mutate(&document)
            try write(document)
        }
    }

    private func readDocument() throws -> Document {
        guard let fileURL, fileManager.fileExists(atPath: fileURL.path) else {
            return .empty
        }
        let data = try Data(contentsOf: fileURL)
        guard let document = try? JSONDecoder().decode(Document.self, from: data),
              document.schemaVersion == Self.schemaVersion
        else {
            // Corrupt or foreign-schema file: recover as empty; the next write
            // replaces it atomically.
            return .empty
        }
        return document
    }

    private func write(_ document: Document) throws {
        guard let directoryURL, let fileURL else { return }
        try fileManager.createDirectory(
            at: directoryURL,
            withIntermediateDirectories: true
        )
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        let data = try encoder.encode(document)
        try data.write(
            to: fileURL,
            options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication]
        )
        // Re-assert the protection class in case the container overrides the
        // writing option; failures here are not actionable for the caller.
        try? fileManager.setAttributes(
            [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
            ofItemAtPath: fileURL.path
        )
    }

    private static func trim(
        _ entries: [String: NotificationMetadataEntry]
    ) -> [String: NotificationMetadataEntry] {
        guard entries.count > maximumEntriesPerInstance else { return entries }
        let kept = entries
            .sorted { lhs, rhs in
                if lhs.value.updatedAt != rhs.value.updatedAt {
                    return lhs.value.updatedAt > rhs.value.updatedAt
                }
                return lhs.key < rhs.key
            }
            .prefix(maximumEntriesPerInstance)
        return Dictionary(uniqueKeysWithValues: kept.map { ($0.key, $0.value) })
    }
}
