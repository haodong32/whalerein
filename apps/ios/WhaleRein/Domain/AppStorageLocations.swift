// Local storage layout shared by the app and tests. Secrets belong in
// Keychain (or the Debug file store for local development), never UserDefaults.

import CryptoKit
import Foundation

enum AppStorageLocations {
    static let dataDirectoryName = "WhaleRein"
    static let attachmentsDirectoryName = "downloads"
    static let attachmentCacheDirectoryName = "attachments"
    static let diagnosticsDirectoryName = "diagnostics"
    static let clientDirectoryName = "client"
    static let instancesDirectoryName = "instances"
    static let appConfigurationFileName = "app.toml"

    static let keychainService = "com.whalerein.ios.secrets"
    static let stagingKeychainService = "com.whalerein.ios.staging.secrets"

    static func applicationSupportDirectory(fileManager: FileManager = .default) -> URL {
        let base = fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? fileManager.temporaryDirectory
        return base.appendingPathComponent(dataDirectoryName, isDirectory: true)
    }

    static func clientDirectory(in dataDirectory: URL) -> URL {
        dataDirectory.appendingPathComponent(clientDirectoryName, isDirectory: true)
    }

    static func appConfigurationURL(in dataDirectory: URL) -> URL {
        clientDirectory(in: dataDirectory)
            .appendingPathComponent(appConfigurationFileName, isDirectory: false)
    }

    static func instanceDirectory(in dataDirectory: URL, instanceId: String) -> URL {
        clientDirectory(in: dataDirectory)
            .appendingPathComponent(instancesDirectoryName, isDirectory: true)
            .appendingPathComponent(instanceId, isDirectory: true)
    }

    /// Shell-owned per-instance directory beside the Core config, always outside
    /// Core's exclusive `data_dir`.
    static func shellInstanceDirectory(
        for instance: AppInstance?,
        rootDirectory: URL,
        fileManager: FileManager = .default
    ) -> URL {
        let directory = instance?.shellDirectory
            ?? instanceDirectory(in: rootDirectory, instanceId: "unavailable")
        try? fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    /// Shell-owned staging directory for diagnostic exports, always outside Core's
    /// exclusive `data_dir`.
    static func diagnosticsStagingDirectory(
        in rootDirectory: URL,
        instanceId: String? = nil
    ) -> URL {
        let base = rootDirectory.appendingPathComponent(diagnosticsDirectoryName, isDirectory: true)
        guard let instanceId, !instanceId.isEmpty else { return base }
        return base.appendingPathComponent(instanceId, isDirectory: true)
    }

    /// Purgeable per-instance directory Core owns for verified attachment
    /// bytes. Lives under `Library/Caches` so the system may reclaim it, and
    /// outside Core's exclusive `data_dir` so the shell names the path.
    static func attachmentCacheDirectory(
        instanceId: String,
        fileManager: FileManager = .default
    ) -> URL {
        return attachmentCacheBaseDirectory(fileManager: fileManager)
            .appendingPathComponent(instanceId, isDirectory: true)
            .appendingPathComponent(attachmentCacheDirectoryName, isDirectory: true)
    }

    /// Remove cached attachment directories of instances the app document no
    /// longer lists.
    ///
    /// Caches is reclaimable, but a removed instance should not leave verified
    /// user content behind for the system to collect at an arbitrary later
    /// time.
    static func pruneAttachmentCacheDirectories(
        keeping instanceIds: Set<String>,
        fileManager: FileManager = .default
    ) {
        let base = attachmentCacheBaseDirectory(fileManager: fileManager)
        guard let entries = try? fileManager.contentsOfDirectory(
            at: base,
            includingPropertiesForKeys: [.isDirectoryKey]
        ) else { return }
        for entry in entries where !instanceIds.contains(entry.lastPathComponent) {
            try? fileManager.removeItem(at: entry)
        }
    }

    private static func attachmentCacheBaseDirectory(fileManager: FileManager) -> URL {
        let base = fileManager.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? fileManager.temporaryDirectory
        return base.appendingPathComponent(dataDirectoryName, isDirectory: true)
    }

    static func keychainService(instanceId: String, staging: Bool = false) -> String {
        let base = staging ? stagingKeychainService : keychainService
        return "\(base).\(instanceId)"
    }

    #if DEBUG
    static func makeFixtureDataDirectory(
        fileManager: FileManager = .default,
        baseDirectory: URL? = nil
    ) throws -> URL {
        let base = baseDirectory ?? fileManager.temporaryDirectory
            .appendingPathComponent("WhaleReinFixtures", isDirectory: true)
        try fileManager.createDirectory(at: base, withIntermediateDirectories: true)
        let values = try base.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
        guard values.isDirectory == true, values.isSymbolicLink != true else {
            throw CocoaError(.fileWriteNoPermission)
        }
        let directory = base.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: false)
        return directory
    }
    #endif

    /// Create the purgeable attachment cache directory Core writes verified
    /// bytes into.
    ///
    /// The directory carries `FileProtectionType.complete`: files Core creates
    /// inside inherit the class, so cached images are unreadable while the
    /// device is locked even though the directory lives in `Library/Caches`
    /// (which is excluded from backup and reclaimable by the system).
    static func prepareAttachmentCacheDirectory(
        instanceId: String,
        fileManager: FileManager = .default
    ) throws -> URL {
        let directory = attachmentCacheDirectory(instanceId: instanceId, fileManager: fileManager)
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        #if os(iOS)
        try? fileManager.setAttributes(
            [.protectionKey: FileProtectionType.complete],
            ofItemAtPath: directory.path
        )
        #endif
        return directory
    }

    static func sessionKey(hostId: String, sessionId: String) -> String {
        let raw = "\(hostId)\u{1F}\(sessionId)"
        let digest = SHA256.hash(data: Data(raw.utf8))
        return digest.map { String(format: "%02x", $0) }.joined()
    }

}
