// Source guardrails for exposing Cloud app-session management from Settings.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Settings app-session wiring")
struct SettingsAppSessionsWiringTests {
    private static func appSourceRoot() -> URL? {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("WhaleRein", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return candidate
            }
            directory.deleteLastPathComponent()
        }
        return nil
    }

    @Test("Settings mounts the Cloud app-session section and loads the account model")
    func settingsMountsAppSessions() throws {
        let root = try #require(Self.appSourceRoot())
        let settings = try String(
            contentsOf: root.appendingPathComponent("Views/SettingsView.swift"),
            encoding: .utf8
        )
        #expect(
            settings.contains("SettingsAppSessionsSection(model: account)"),
            "Settings must render the Cloud app-session list/revocation section"
        )
        #expect(
            settings.contains("await account?.load()"),
            "Settings must start AccountSettingsModel.load() when it appears"
        )
        #expect(
            settings.contains("account.showsAppSessions"),
            "The section is scoped to a signed-in Cloud account"
        )
    }

    @Test("app-session section uses loading, error/retry, and real revoke actions")
    func sectionUsesRealModelActions() throws {
        let root = try #require(Self.appSourceRoot())
        let section = try String(
            contentsOf: root.appendingPathComponent("Views/SettingsAppSessionsSection.swift"),
            encoding: .utf8
        )
        #expect(section.contains("model.sessionsPresentation"))
        #expect(section.contains("settings.appSessions.loading"))
        #expect(section.contains("settings.appSessions.retry"))
        #expect(section.contains("await model.loadSessions()"))
        #expect(section.contains("await model.revoke(session:"))
        #expect(section.contains("await model.revokeAllSessions()"))
    }

    @Test("Settings and Invitation keep Cloud environment inside Developer Tools")
    func cloudEnvironmentIsDeveloperOnly() throws {
        let root = try #require(Self.appSourceRoot())
        let settings = try String(
            contentsOf: root.appendingPathComponent("Views/SettingsView.swift"),
            encoding: .utf8
        )
        #expect(
            !settings.contains("ServiceSelectionView"),
            "ServiceSelectionView belongs to Developer Tools only"
        )
        #expect(
            !settings.contains("settingsAccountEnvironment"),
            "The account Environment row must be removed from Settings"
        )
        #expect(
            settings.contains("settingsConnectedComputersFooter"),
            "Connected Computers must explain default-Host selection"
        )
        #expect(
            settings.contains("WhaleReinMarkView(size: 18)")
                && settings.contains("settingsBrandFooter"),
            "Settings must end with the restrained brand footer and app version"
        )

        let invitation = try String(
            contentsOf: root.appendingPathComponent("Views/InvitationView.swift"),
            encoding: .utf8
        )
        #expect(!invitation.contains("ServiceSelectionView"))
        #expect(!invitation.contains("onboardingConnectSelfHosted"))
    }
}
