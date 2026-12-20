// Source guardrails for the refactored Settings information architecture:
// removed surfaces stay removed, the main page only links to the three
// secondary pages, and each secondary page uses the contracted wiring.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Settings layout wiring")
struct SettingsLayoutWiringTests {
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

    private func source(_ relativePath: String) throws -> String {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        return try String(contentsOf: root.appendingPathComponent(relativePath), encoding: .utf8)
    }

    private func appFileExists(_ relativePath: String) throws -> Bool {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        return FileManager.default.fileExists(atPath: root.appendingPathComponent(relativePath).path)
    }

    private func lineCount(_ text: String) -> Int {
        let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
        return lines.last?.isEmpty == true ? lines.count - 1 : lines.count
    }

    @Test("app-session and group-extension surfaces are deleted")
    func removedFilesAreGone() throws {
        let appSessionsSection = try appFileExists("Views/SettingsAppSessionsSection.swift")
        let groupsExtension = try appFileExists("Views/SettingsView+Groups.swift")
        #expect(
            !appSessionsSection,
            "App sign-ins are deleted outright; the section file must not come back"
        )
        #expect(
            !groupsExtension,
            "Settings groups are inlined in SettingsView.swift again"
        )
    }

    @Test("main Settings page no longer renders the removed surfaces")
    func mainPageDropsRemovedSurfaces() throws {
        let settings = try source("Views/SettingsView.swift")
        let forbidden = [
            "SettingsAppSessionsSection",
            "ServiceSelectionView(",
            "settingsExportDiagnostics",
            "settingsShareLogs",
            "ShareLink(",
            "settings.requestConfirmation",
            "settingsForget",
            "settingsRevoke",
            "brandFooter",
            "settingsAccountEnvironment",
            "environmentLabel"
        ]
        for marker in forbidden {
            #expect(
                !settings.contains(marker),
                "SettingsView must not contain \(marker); that surface moved to a secondary page or was removed"
            )
        }
    }

    @Test("main Settings page links to the secondary pages and confirms sign-out")
    func mainPageWiresSecondaryPagesAndSignOut() throws {
        let settings = try source("Views/SettingsView.swift")
        let required = [
            "SettingsServiceView(serviceSelection:",
            "SettingsSupportView(diagnostics: diagnostics, settings: settings)",
            "SettingsDeviceManagementView(settings:",
            "confirmSignOut",
            "settingsSignOutConfirmTitle",
            "settingsServiceModeRow",
            "settingsGroupPreferences",
            "onSignOutCloud",
            "loadOverview()"
        ]
        for marker in required {
            #expect(settings.contains(marker), "SettingsView must contain \(marker)")
        }
    }

    @Test("Settings and RootView stay inside the view line budget")
    func viewLineBudgetsHold() throws {
        let settings = try source("Views/SettingsView.swift")
        let rootView = try source("Views/RootView.swift")
        #expect(lineCount(settings) <= 300, "SettingsView.swift is \(lineCount(settings)) lines (max 300)")
        #expect(lineCount(rootView) <= 300, "RootView.swift is \(lineCount(rootView)) lines (max 300)")

        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        let viewsDirectory = root.appendingPathComponent("Views", isDirectory: true)
        let names = try FileManager.default.contentsOfDirectory(atPath: viewsDirectory.path)
        var overBudget: [String] = []
        for name in names where name.hasSuffix("View.swift") {
            let text = try String(
                contentsOf: viewsDirectory.appendingPathComponent(name),
                encoding: .utf8
            )
            let count = lineCount(text)
            if count > 300 {
                overBudget.append("\(name): \(count)")
            }
        }
        #expect(overBudget.isEmpty, "View files over the 300-line gate: \(overBudget.joined(separator: ", "))")
    }

    @Test("RootView passes the service selection into Settings")
    func rootViewPassesServiceSelection() throws {
        let rootView = try source("Views/RootView.swift")
        #expect(
            rootView.contains("serviceSelection: serviceSelection"),
            "The SettingsView call site must forward the ServiceSelectionContext"
        )
    }

    @Test("support page uses single-tap export and a share sheet, never ShareLink")
    func supportPageUsesSingleTapShareSheet() throws {
        let support = try source("Views/SettingsSupportView.swift")
        #expect(support.contains("prepareLogExport"), "Export is one tap through the model")
        #expect(support.contains("ShareSheet(url:"), "The prepared file opens in the system share sheet")
        #expect(support.contains("completeLogShare"), "The sheet reports its outcome back to the model")
        #expect(support.contains("dismissLogShare"), "Sheet dismissal resets the export phase")
        #expect(!support.contains("ShareLink"), "A two-tap ShareLink is not allowed")
    }

    @Test("device-management page routes destructive actions through the model")
    func deviceManagementUsesModelConfirmation() throws {
        let device = try source("Views/SettingsDeviceManagementView.swift")
        #expect(device.contains("settings.requestConfirmation(.forgetDevice)"))
        #expect(device.contains(".revokeDevice"))
        #expect(device.contains("settings.perform(action)"), "Confirming an action must run it through the model")
        #expect(device.contains("settings.cancelConfirmation()"))
        #expect(device.contains("settings.confirm"), "The confirmation alert keeps the settings.confirm id")
    }

    @Test("service page keeps private-CA UI out and filters developer environments")
    func servicePageFiltersEnvironments() throws {
        let service = try source("Views/SettingsServiceView.swift")
        for forbidden in ["standaloneCA", "serviceStandaloneCA", "fileImporter"] {
            #expect(!service.contains(forbidden), "Settings service page must not contain \(forbidden)")
        }
        #expect(!service.contains("ServiceSelectionView"))
        #expect(service.contains(".staging"), "Staging stays developer-only and is filtered out")
        #expect(service.contains(".local"), "Local stays developer-only and is filtered out")
        #expect(service.contains("option.titleKey.key"), "Rows render localized option titles")
    }

    @Test("secondary pages expose the contracted initializers and identifiers")
    func secondaryPagesExposeContractSurface() throws {
        let service = try source("Views/SettingsServiceView.swift")
        for marker in [
            "struct SettingsServiceView",
            "let serviceSelection: ServiceSelectionContext",
            "settings.service.option.",
            "settings.service.confirm",
            "settings.service.switching",
            "settings.service.error"
        ] {
            #expect(service.contains(marker), "SettingsServiceView must contain \(marker)")
        }

        let support = try source("Views/SettingsSupportView.swift")
        for marker in [
            "struct SettingsSupportView",
            "let diagnostics: DiagnosticsModel",
            "let settings: SettingsModel",
            "settings.support.diagnostics",
            "settings.support.exportLogs"
        ] {
            #expect(support.contains(marker), "SettingsSupportView must contain \(marker)")
        }

        let device = try source("Views/SettingsDeviceManagementView.swift")
        for marker in [
            "struct SettingsDeviceManagementView",
            "let settings: SettingsModel",
            "settings.forget",
            "settings.revoke",
            "settings.confirm"
        ] {
            #expect(device.contains(marker), "SettingsDeviceManagementView must contain \(marker)")
        }
    }

    @Test("new settings page keys exist in the catalog in both languages")
    func newSettingsKeysAreTranslated() throws {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        let data = try Data(contentsOf: root.appendingPathComponent("Resources/Localizable.xcstrings"))
        let json = try #require(
            try JSONSerialization.jsonObject(with: data) as? [String: Any],
            "Localizable.xcstrings is not a JSON object"
        )
        let strings = try #require(json["strings"] as? [String: Any])

        let keys: [L10nKey] = [
            .settingsGroupPreferences,
            .settingsServiceModeRow,
            .settingsServiceModeTitle,
            .settingsServiceModeNote,
            .settingsComputersEmpty,
            .settingsSupportTitle,
            .settingsSupportDiagnosticsSection,
            .settingsSupportDiagnosticsNote,
            .settingsSupportLogsSection,
            .settingsSupportLogsNote,
            .settingsSupportExportLogs,
            .settingsExportLogsFailed,
            .settingsDeviceManagement,
            .settingsDeviceManagementResetSection,
            .settingsDeviceManagementRevokeSection,
            .settingsForgetNote,
            .settingsRevokeNote,
            .settingsSignOutConfirmTitle,
            .settingsSignOutConfirmMessage
        ]

        var missing: [String] = []
        for key in keys {
            guard let entry = strings[key.rawValue] as? [String: Any] else {
                missing.append("\(key.rawValue) [entry]")
                continue
            }
            let localizations = entry["localizations"] as? [String: Any] ?? [:]
            for language in ["en", "zh-Hans"] {
                let unit = (localizations[language] as? [String: Any])?["stringUnit"] as? [String: Any]
                let value = (unit?["value"] as? String ?? "")
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                if value.isEmpty {
                    missing.append("\(key.rawValue) [\(language)]")
                }
            }
        }
        #expect(
            missing.isEmpty,
            "New Settings catalog entries missing translations:\n\(missing.joined(separator: "\n"))"
        )
    }

    @Test("removed app-session Settings model code and strings stay removed")
    func appSessionSettingsSurfaceStaysRemoved() throws {
        let account = try source("Presentation/AccountSettingsModel.swift")
        for marker in [
            "AccountAppSession",
            "AccountSessionScope",
            "AccountSessionRevocation",
            "AccountSessionsPresentation",
            "sessionsPresentation",
            "showsAppSessions",
            "loadSessions",
            "revokeAllSessions",
            "revoke(session",
            "onSignedOut",
            "settingsAppSessions"
        ] {
            #expect(
                !account.contains(marker),
                "AccountSettingsModel must not contain removed app-session surface \(marker)"
            )
        }
        #expect(account.contains("func loadOverview()"))
        #expect(account.contains("var statusError"))

        let runtime = try source("App/AppRuntime.swift")
        #expect(
            !runtime.contains("accountSettings?.onSignedOut"),
            "Runtime must not wire removed AccountSettingsModel revocation callbacks"
        )

        let localization = try source("Presentation/L10n.swift")
        #expect(
            !localization.contains("settingsAppSessions"),
            "Removed app-session localization keys must not remain in L10n"
        )
        let catalog = try source("Resources/Localizable.xcstrings")
        #expect(
            !catalog.contains("settings.appSessions."),
            "Removed app-session catalog entries must not remain"
        )
    }
}
