// Scenario bridge helpers for SwiftUI previews and Debug tools.
#if DEBUG
import Foundation

@MainActor
enum ScenarioBuilder {
    static func bridge(for scenario: Scenario) -> AppStateBridge? {
        AppComposition.makeScenarioBridge(for: scenario)
    }

    static func temporaryDirectory(fileManager: FileManager = .default) -> URL {
        let url = fileManager.temporaryDirectory
            .appendingPathComponent("WhaleReinScenario-\(UUID().uuidString)", isDirectory: true)
        try? fileManager.createDirectory(at: url, withIntermediateDirectories: true)
        return url
    }
}
#endif
