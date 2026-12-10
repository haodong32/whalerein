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
        #if DEBUG
        instance.isLocal
        #else
        false
        #endif
    }

    static func secretsDirectory(for instance: AppInstance) -> URL {
        instance.dataDirectory
            .deletingLastPathComponent()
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
                diagnosticSink: diagnosticSink
            ) {
                if let fileSecrets {
                    return try FileSecretStore(directory: fileSecrets)
                }
                let keychain = KeychainSecretStore(service: keychainNamespace)
                guard keychain.availability() == .available else {
                    throw SessionServiceError(.keychainUnavailable)
                }
                return keychain
            }
            bridge.dataDirectory = instance.dataDirectory
            return bridge
        } catch let error as SessionServiceError {
            throw error
        } catch {
            throw SessionServiceError(.internalError)
        }
    }

    #if DEBUG
    static func makeScenarioBridge(for scenario: Scenario) -> AppStateBridge? {
        return (try? AppStateBridge.scenario(scenario.id))
            ?? (try? AppStateBridge.scenario("conversation.idle-ready"))
    }
    #endif
}
