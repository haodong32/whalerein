// Local storage layout shared by the app and tests. Secrets belong in
// Keychain (or the Debug file store for local development), never UserDefaults.

import CryptoKit
import Foundation

enum AppStorageLocations {
    static let dataDirectoryName = "WhaleRein"
    static let attachmentsDirectoryName = "downloads"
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

    /// App-owned staging directory for verified attachment downloads.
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

    static func sessionKey(hostId: String, sessionId: String) -> String {
        let raw = "\(hostId)\u{1F}\(sessionId)"
        let digest = SHA256.hash(data: Data(raw.utf8))
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    /// One collision-free staging directory per opaque attachment reference.
    /// Sanitizing or truncating the reference itself can map distinct refs to
    /// one directory and let one download overwrite another.
    static func attachmentSlot(for attachmentRef: String) -> String {
        SHA256Digest.hex(Data(attachmentRef.utf8))
    }
}
