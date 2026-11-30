// Local storage layout shared by the app and tests. Secrets do not belong in
// UserDefaults; the Keychain service names are recorded here for the adapter the
// mobile-bindings agent will add.

import CryptoKit
import Darwin
import Foundation

enum AppStorageLocations {
    static let dataDirectoryName = "WhaleRein"
    static let draftsDirectoryName = "drafts"
    static let attachmentsDirectoryName = "downloads"
    static let preferencesFileName = "preferences.json"

    /// New authoritative layout. Legacy root `preferences.json`/`core/` are
    /// never read, migrated or deleted.
    static let clientDirectoryName = "client"
    static let appConfigurationFileName = "app.toml"
    static let instancesDirectoryName = "instances"

    static let keychainService = "com.whalerein.ios.secrets"
    static let stagingKeychainService = "com.whalerein.ios.staging.secrets"

    static func applicationSupportDirectory(fileManager: FileManager = .default) -> URL {
        let base = fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? fileManager.temporaryDirectory
        return base.appendingPathComponent(dataDirectoryName, isDirectory: true)
    }

    /// `Application Support/WhaleRein/client`.
    static func clientDirectory(in dataDirectory: URL) -> URL {
        dataDirectory.appendingPathComponent(clientDirectoryName, isDirectory: true)
    }

    /// `Application Support/WhaleRein/client/app.toml`.
    static func appConfigurationURL(in dataDirectory: URL) -> URL {
        clientDirectory(in: dataDirectory)
            .appendingPathComponent(appConfigurationFileName, isDirectory: false)
    }

    /// `.../client/instances/<id>`.
    static func instanceDirectory(in dataDirectory: URL, instanceId: String) -> URL {
        clientDirectory(in: dataDirectory)
            .appendingPathComponent(instancesDirectoryName, isDirectory: true)
            .appendingPathComponent(instanceId, isDirectory: true)
    }

    /// Stable per-instance Keychain namespace. The staging app keeps its
    /// existing `.staging` service suffix and adds the instance id.
    static func keychainService(instanceId: String, staging: Bool = false) -> String {
        let base = staging ? stagingKeychainService : keychainService
        return "\(base).\(instanceId)"
    }

    /// Creates the app data directory with complete file protection and returns it.
    @discardableResult
    static func prepareDataDirectory(fileManager: FileManager = .default) throws -> URL {
        let directory = applicationSupportDirectory(fileManager: fileManager)
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        #if os(iOS)
        try? fileManager.setAttributes(
            [.protectionKey: FileProtectionType.complete],
            ofItemAtPath: directory.path
        )
        #endif
        return directory
    }

    #if DEBUG
    /// A fixture activation owns a fresh root outside the live client directory.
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
        do {
            try String(ProcessInfo.processInfo.processIdentifier)
                .write(to: directory.appendingPathComponent(".owner"), atomically: true, encoding: .utf8)
        } catch {
            try? fileManager.removeItem(at: directory)
            throw error
        }
        return directory
    }

    static func removeFixtureDataDirectory(_ directory: URL, fileManager: FileManager = .default) throws {
        let base = fileManager.temporaryDirectory
            .appendingPathComponent("WhaleReinFixtures", isDirectory: true).standardizedFileURL
        let target = directory.standardizedFileURL
        let baseValues = try base.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
        let targetValues = try target.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
        guard baseValues.isDirectory == true, baseValues.isSymbolicLink != true,
              target.deletingLastPathComponent() == base,
              UUID(uuidString: target.lastPathComponent) != nil,
              targetValues.isDirectory == true, targetValues.isSymbolicLink != true,
              fixtureOwner(at: target) == ProcessInfo.processInfo.processIdentifier else {
            throw CocoaError(.fileWriteNoPermission)
        }
        try fileManager.removeItem(at: target)
    }

    /// Remove only old fixture roots. Never traverse a symbolic link.
    static func cleanupStaleFixtureDirectories(
        fileManager: FileManager = .default,
        baseDirectory: URL? = nil,
        olderThan: Date = Date().addingTimeInterval(-7 * 24 * 60 * 60)
    ) {
        let base = baseDirectory ?? fileManager.temporaryDirectory
            .appendingPathComponent("WhaleReinFixtures", isDirectory: true)
        let keys: Set<URLResourceKey> = [.isDirectoryKey, .isSymbolicLinkKey, .contentModificationDateKey]
        guard let baseValues = try? base.resourceValues(forKeys: keys),
              baseValues.isDirectory == true, baseValues.isSymbolicLink != true,
              let children = try? fileManager.contentsOfDirectory(
                at: base, includingPropertiesForKeys: Array(keys), options: [.skipsHiddenFiles]
              ) else { return }
        for child in children {
            guard UUID(uuidString: child.lastPathComponent) != nil,
                  let values = try? child.resourceValues(forKeys: keys),
                  values.isDirectory == true, values.isSymbolicLink != true,
                  let modified = values.contentModificationDate, modified < olderThan,
                  let pid = fixtureOwner(at: child), pid > 0,
                  kill(pid, 0) == -1, errno == ESRCH else { continue }
            try? fileManager.removeItem(at: child)
        }
    }

    private static func fixtureOwner(at directory: URL) -> Int32? {
        let marker = directory.appendingPathComponent(".owner")
        guard let values = try? marker.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey]),
              values.isRegularFile == true, values.isSymbolicLink != true,
              let text = try? String(contentsOf: marker, encoding: .utf8) else { return nil }
        return Int32(text)
    }
    #endif

    static func draftsDirectory(in dataDirectory: URL, fileManager: FileManager = .default) throws -> URL {
        let directory = dataDirectory.appendingPathComponent(draftsDirectoryName, isDirectory: true)
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        #if os(iOS)
        try? fileManager.setAttributes(
            [.protectionKey: FileProtectionType.complete],
            ofItemAtPath: directory.path
        )
        #endif
        return directory
    }

    /// App-owned staging directory for verified attachment downloads. Only
    /// this directory is offered to Core as a destination, and no conversation
    /// content is ever written outside it.
    static func attachmentStagingDirectory(
        in dataDirectory: URL = applicationSupportDirectory(),
        hostId: String,
        sessionId: String,
        fileManager: FileManager = .default
    ) throws -> URL {
        let directory = dataDirectory
            .appendingPathComponent(attachmentsDirectoryName, isDirectory: true)
            .appendingPathComponent(
                sessionKey(hostId: hostId, sessionId: sessionId),
                isDirectory: true
            )
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        #if os(iOS)
        try? fileManager.setAttributes(
            [.protectionKey: FileProtectionType.complete],
            ofItemAtPath: directory.path
        )
        #endif
        return directory
    }

    /// Stable, filesystem-safe key for a Host-qualified session.
    static func sessionKey(hostId: String, sessionId: String) -> String {
        let raw = "\(hostId)\u{1F}\(sessionId)"
        let digest = SHA256.hash(data: Data(raw.utf8))
        return digest.map { String(format: "%02x", $0) }.joined()
    }
}
