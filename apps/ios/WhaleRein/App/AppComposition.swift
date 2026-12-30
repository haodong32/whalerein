// App composition: one authoritative document, one AppStateBridge per active
// instance, and the per-instance Keychain/data scope.

import Foundation
import WhaleReinMobile

@MainActor
enum AppComposition {
    static func makeConfigurationStore(
        dataDirectory: URL
    ) throws -> AppConfigurationStore {
        let document = AppStorageLocations.appConfigurationURL(in: dataDirectory)
        return try AppConfigurationStore(documentPath: document.path)
    }

    #if DEBUG
    static func makeFixtureConfigurationStore(
        dataDirectory: URL,
        activeInstance: FixtureInstance = .standalone
    ) -> AppConfigurationStore {
        let document = AppStorageLocations.appConfigurationURL(in: dataDirectory)
        return AppConfigurationStore(
            fixture: .fixture(
                documentURL: document,
                activeInstanceID: activeInstance.instanceId
            )
        )
    }
    #endif

    static func keychainService(
        for instance: AppInstance,
        options: LaunchOptions
    ) -> String {
        AppStorageLocations.keychainService(
            instanceId: instance.id,
            staging: options.staging || instance.environment == .staging
        )
    }

    static func usesFileSecrets(for instance: AppInstance) -> Bool {
        #if ENABLE_DEV_TOOLS && targetEnvironment(simulator)
        instance.isLocal || instance.environment == .staging
        #elseif ENABLE_DEV_TOOLS
        instance.isLocal
        #else
        false
        #endif
    }

    static func secretsDirectory(for instance: AppInstance) -> URL {
        instance.shellDirectory
            .appendingPathComponent("secrets", isDirectory: true)
    }

    static func makeLiveBridge(
        for instance: AppInstance,
        options: LaunchOptions,
        diagnosticSink: (any CoreDiagnosticSink)? = nil
    ) async throws -> AppStateBridge {
        let fileSecrets = usesFileSecrets(for: instance)
            ? secretsDirectory(for: instance)
            : nil
        let keychainNamespace = keychainService(for: instance, options: options)
        do {
            let bridge = try await AppStateBridge.open(
                configPath: instance.configPath,
                diagnosticSink: diagnosticSink,
                attachmentCacheDir: try AppStorageLocations.prepareAttachmentCacheDirectory(
                    instanceId: instance.id
                )
            ) {
                if let fileSecrets {
                    return try FileSecretStore(directory: fileSecrets)
                }
                let keychain = KeychainSecretStore(service: keychainNamespace)
                guard keychain.availability() == .available else {
                    throw BootstrapError.keychainUnavailable
                }
                return keychain
            }
            bridge.shellInstanceDirectory = instance.shellDirectory
            return bridge
        } catch let error as BootstrapError {
            throw error
        } catch let error as ShellError {
            throw BootstrapError.bridgeUnavailable(error.code)
        } catch {
            throw BootstrapError.bridgeUnavailable(.internal)
        }
    }

    #if DEBUG
    /// Debug scenario bridge. A scenario Core cannot construct is an explicit
    /// failure: callers must surface `nil` instead of silently rendering a
    /// different scenario, which used to hide a broken scenario id behind a
    /// fake `conversation.idle-ready` conversation.
    static func makeScenarioBridge(for scenario: Scenario) -> AppStateBridge? {
        if scenario.id == Scenario.uiInlineImagesID,
           let directory = try? AppStorageLocations.prepareAttachmentCacheDirectory(
               instanceId: Scenario.uiInlineImagesID
           ) {
            return try? AppStateBridge.scenario(
                scenario.id,
                attachmentCacheDirectory: directory
            )
        }
        return try? AppStateBridge.scenario(scenario.id)
    }
    #endif
}
