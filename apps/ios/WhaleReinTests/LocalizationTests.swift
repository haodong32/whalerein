// Localization completeness for English and Simplified Chinese, plus localized
// error/status selection used by presentation models.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Localization")
struct LocalizationTests {
    private func bundle(for language: String) -> Bundle? {
        guard let path = Bundle.main.path(forResource: language, ofType: "lproj") else {
            return nil
        }
        return Bundle(path: path)
    }

    private func value(_ key: L10nKey, in bundle: Bundle) -> String {
        bundle.localizedString(forKey: key.rawValue, value: nil, table: nil)
    }

    @Test("the app bundle contains English and Simplified Chinese tables")
    func tablesExist() {
        #expect(bundle(for: "en") != nil, "en.lproj missing from the app bundle")
        #expect(bundle(for: "zh-Hans") != nil, "zh-Hans.lproj missing from the app bundle")
    }

    #if DEBUG
    @Test("developer tools are localized in both supported languages")
    func developerToolsTranslations() throws {
        let keys = [
            "section", "title", "fixture", "exitFixture", "environment", "configurationUnavailable",
            "information", "fixtureError", "switchEnvironment", "fixtureData", "resetFixture",
            "resetFixtureConfirm", "build", "currentScenario", "galleryTitle", "searchScenarios",
            "opensScenario", "stagingBuild", "continueApp", "retryStartup", "startupLoading"
        ]
        for language in ["en", "zh-Hans"] {
            let localized = try #require(bundle(for: language))
            for suffix in keys {
                let key = "developer.\(suffix)"
                let text = localized.localizedString(forKey: key, value: nil, table: "Developer")
                #expect(!text.isEmpty && text != key, "Missing \(language) translation for \(key)")
            }
            for scenario in ScenarioCatalog.all {
                for suffix in ["title", "notes"] {
                    let key = "scenario.\(scenario.id).\(suffix)"
                    let text = localized.localizedString(forKey: key, value: nil, table: "Developer")
                    #expect(!text.isEmpty && text != key, "Missing \(language) translation for \(key)")
                }
            }
            for category in Scenario.Category.allCases {
                let key = "scenario.category.\(category.rawValue)"
                #expect(localized.localizedString(forKey: key, value: nil, table: "Developer") != key)
            }
            for entry in ScenarioEntry.allCases {
                let key = "scenario.entry.\(entry.rawValue)"
                #expect(localized.localizedString(forKey: key, value: nil, table: "Developer") != key)
            }
            let format = localized.localizedString(forKey: "developer.opensScenario", value: nil, table: "Developer")
            #expect(format.contains("%@"))
        }
    }
    #endif

    @Test("every key is translated in both languages")
    func completeness() throws {
        guard let en = bundle(for: "en"), let zh = bundle(for: "zh-Hans") else {
            Issue.record("localization bundles missing")
            return
        }
        #expect(L10nKey.allCases.count >= 150)
        for key in L10nKey.allCases {
            let english = value(key, in: en)
            let chinese = value(key, in: zh)
            #expect(!english.isEmpty, "empty en value for \(key.rawValue)")
            #expect(!chinese.isEmpty, "empty zh-Hans value for \(key.rawValue)")
            #expect(english != key.rawValue, "missing en translation for \(key.rawValue)")
            #expect(chinese != key.rawValue, "missing zh-Hans translation for \(key.rawValue)")
        }
    }

    @Test("Simplified Chinese differs from English where text is translated")
    func chineseDiffers() throws {
        guard let en = bundle(for: "en"), let zh = bundle(for: "zh-Hans") else {
            Issue.record("localization bundles missing")
            return
        }
        #expect(value(.standalonePairingTitle, in: zh) == "自建服务器")
        #expect(value(.pairingConfirm, in: zh) == "确认并配对")
        #expect(value(.standalonePairingTitle, in: en) == "Self-hosted")
        #expect(
            value(.standalonePairingTitle, in: en) != value(.standalonePairingTitle, in: zh)
        )
    }

    @Test("format strings keep their specifiers in both languages")
    func formatSpecifiers() throws {
        guard let en = bundle(for: "en"), let zh = bundle(for: "zh-Hans") else {
            Issue.record("localization bundles missing")
            return
        }
        for key in [L10nKey.sessionsUpdatedMinutes, .sessionsUpdatedHours, .sessionsUpdatedDays, .approvalVersion] {
            #expect(value(key, in: en).contains("%lld"), "en \(key.rawValue) lost %lld")
            #expect(value(key, in: zh).contains("%lld"), "zh \(key.rawValue) lost %lld")
        }
        #expect(value(.diagnosticsLastFailure, in: en).contains("%@"))
        #expect(value(.diagnosticsLastFailure, in: zh).contains("%@"))
        // The inline-image manual-download label reuses this sized format with
        // the size-less verb when the Host reports no byte count.
        #expect(value(.conversationImageDownload, in: en).contains("%@"))
        #expect(value(.conversationImageDownload, in: zh).contains("%@"))
    }

    @Test("Host connection labels are localized and terminal codes are actionable")
    func connectionLabels() {
        let statuses: [HostConnectionStatus] = [
            .unknown, .disconnected, .connecting, .connected, .degraded, .reconnecting, .offline
        ]
        for status in statuses {
            let key = L10nKey.connectionKey(for: status)
            #expect(!key.string.isEmpty)
            #expect(key.string != key.rawValue)
        }
        // "Never opened" must render as connecting, not offline.
        #expect(L10nKey.connectionKey(for: .unknown) == .conversationConnectionConnecting)
        #expect(L10nKey.connectionKey(for: .offline) == .conversationConnectionOffline)
        // Terminal failures stay actionable instead of collapsing to offline.
        #expect(L10nKey.connectionKey(for: .unavailable("revoked")) == .errorRevoked)
        #expect(L10nKey.connectionKey(for: .unavailable("unauthorized")) == .errorUnauthorized)
        #expect(L10nKey.connectionKey(for: .unavailable("not_paired")) == .errorNotPaired)
        #expect(
            L10nKey.connectionKey(for: .unavailable("quota_exhausted"))
                == .errorQuotaExhausted
        )
        #expect(
            L10nKey.connectionKey(for: .unavailable("protocol_version_incompatible"))
                == .errorProtocolIncompatible
        )
    }

    @Test("Host connection failure codes map to actionable reauth errors")
    func connectionErrorCodeMapping() {
        let expected: [(String, L10nKey)] = [
            ("revoked", .errorRevoked),
            ("unauthorized", .errorUnauthorized),
            ("authority_closed", .errorUnauthorized),
            ("forbidden", .errorUnauthorized),
            ("not_paired", .errorNotPaired),
            ("quota_exhausted", .errorQuotaExhausted),
            ("protocol_version_incompatible", .errorProtocolIncompatible),
            ("unmapped_failure", .errorUnavailable),
            ("", .errorUnavailable)
        ]
        for (code, key) in expected {
            #expect(
                L10nKey.hostConnectionErrorKey(for: code) == key,
                "\(code) mapped to \(L10nKey.hostConnectionErrorKey(for: code))"
            )
            #expect(
                L10nKey.hostConnectionErrorKey(for: code.uppercased()) == key,
                "\(code) uppercase must map identically"
            )
        }
        // Both connection surfaces flow through the same code mapping.
        #expect(
            L10nKey.connectionKey(for: .unavailable("authority_closed"))
                == .errorUnauthorized
        )
        #expect(
            HostConnectionStatus(connection: .revoked, code: "forbidden").presenceKey
                == .errorUnauthorized
        )
    }

    /// Every generated Core error code, listed so a new Core variant fails this
    /// suite instead of silently rendering a generic message.
    private static let allErrorCodes: [ErrorCode] = [
        .invalidInput, .notFound, .unauthorized, .authenticationRequired,
        .authorizationExpired, .revoked, .quotaExhausted, .deviceQuotaExceeded,
        .removalReviewRequired, .hostOffline, .hostRejected, .timeout,
        .unknownResult, .conflict, .unsupported, .protocolIncompatible,
        .selectionRequired, .instanceUnavailable, .approvalDigestMismatch,
        .cancelled, .notPaired, .channelMismatch, .payloadTooLarge, .rateLimited,
        .unavailable, .internal, .staleCatalog, .notOpen, .unknownScenario,
        .tlsUntrusted, .localNetworkDenied, .serverMismatch, .invitationExpired,
        .invitationInvalid, .insecureDowngrade, .other,
    ]

    @Test("every error code maps to a localized message")
    func errorLabels() {
        for code in Self.allErrorCodes {
            let key = L10nKey.errorKey(for: code)
            #expect(!key.string.isEmpty)
            #expect(key.string != key.rawValue)
        }
        #expect(L10nKey.errorKey(for: .notPaired) == .errorNotPaired)
        #expect(L10nKey.errorKey(for: .unauthorized) == .errorSecurity)
        #expect(L10nKey.errorKey(for: .quotaExhausted) == .errorQuotaExhausted)
    }

    @Test("keys are unique")
    func uniqueKeys() {
        let rawValues = L10nKey.allCases.map(\.rawValue)
        #expect(Set(rawValues).count == rawValues.count)
    }

    @Test("notice text resolves typed categories, counts, and unknown fallbacks")
    func noticeTextMapping() {
        #expect(
            L10nKey.noticeText(category: "RETRY", state: "SCHEDULED", summary: "raw", count: nil)
                == L10n.conversationNoticeRetryScheduled.string
        )
        #expect(
            L10nKey.noticeText(category: "RETRY", state: "STARTED", summary: "raw", count: 5)
                == String(format: L10n.conversationNoticeRetryStartedCount.string, 5)
        )
        #expect(
            L10nKey.noticeText(category: "TURN", state: "FAILED", summary: "Turn failed", count: nil)
                == L10n.conversationNoticeTurnFailed.string
        )
        #expect(
            L10nKey.noticeText(category: "TURN", state: "FAILED", summary: "Turn blocked", count: nil)
                == L10n.conversationNoticeTurnBlocked.string
        )
        #expect(
            L10nKey.noticeText(category: "TURN", state: "FAILED", summary: "Turn interrupted", count: nil)
                == L10n.conversationNoticeTurnInterrupted.string
        )
        #expect(
            L10nKey.noticeText(category: "TURN", state: "CANCELLED", summary: "Turn cancelled", count: nil)
                == L10n.conversationNoticeTurnCancelled.string
        )
        #expect(
            L10nKey.noticeText(category: "turn", state: "resumed", summary: "Custom summary", count: nil)
                == "Custom summary"
        )
        #expect(L10nKey.isFailureNotice(category: "TURN", state: "FAILED") == true)
        #expect(L10nKey.isFailureNotice(category: "RETRY", state: "STARTED") == false)
        #expect(L10nKey.isFailureNotice(category: "TURN", state: "CANCELLED") == false)
    }
}
