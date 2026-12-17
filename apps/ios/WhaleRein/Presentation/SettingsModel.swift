// Settings presentation: versions, language note, staging/fixture indicators,
// and confirmed forget/revoke actions that clear local state.

import Foundation
import Observation

// Settings is platform UI state: version facts, one destructive-action phase and
// an on-demand log export. The transitions live with the model; no cross-platform
// policy is re-derived here.

/// A destructive device action. Both clear local pairing state when they
/// succeed; they differ in what Core is asked to do.
enum SettingsAction: Equatable, Sendable {
    case forgetDevice
    case revokeDevice
}

/// Where the user is in a destructive action.
enum SettingsPhase: Equatable, Sendable {
    case idle
    /// The confirmation dialog is open for this action.
    case confirming(SettingsAction)
    /// The service call is running for this action.
    case performing(SettingsAction)
    /// The action succeeded; the screen is about to leave the paired root.
    case finished(SettingsAction)
}

/// On-demand log export. Export writes a bounded redacted snapshot to an
/// app-private staging file and then offers the system share sheet.
enum LogExportPhase: Equatable, Sendable {
    case idle
    case preparing
    case ready(URL)
    case failed

    var fileURL: URL? {
        if case .ready(let url) = self { return url }
        return nil
    }
}

struct SettingsState: Equatable, Sendable {
    var phase: SettingsPhase = .idle
    /// Localized status line after a successful action.
    var statusKey: L10nKey?
    var errorCode: AppErrorCode?
    var logExport: LogExportPhase = .idle

    var isBusy: Bool {
        if case .performing = phase { return true }
        return false
    }

    /// The action the confirmation dialog is currently asking about.
    var pendingConfirmation: SettingsAction? {
        if case .confirming(let action) = phase { return action }
        return nil
    }

    var errorKey: L10nKey? {
        errorCode.map { L10nKey.errorKey(for: $0) }
    }
}


@MainActor
@Observable
final class SettingsModel {
    private(set) var state = SettingsState()

    var isBusy: Bool { state.isBusy }
    var statusKey: L10nKey? { state.statusKey }
    var errorKey: L10nKey? { state.errorKey }
    /// Staging URL for the log snapshot currently offered in the share sheet.
    var logShareURL: URL? { state.logExport.fileURL }
    var isPreparingLogExport: Bool { state.logExport == .preparing }
    var logExportFailed: Bool { state.logExport == .failed }
    let coreRevision: String
    let appVersion: String
    let isStaging: Bool
    let isFixtureBacked: Bool
    let dataPath: String

    private let bridge: AppStateBridge?
    private let appLog: AppLog
    var onDeviceReset: () -> Void

    init(
        bridge: AppStateBridge?,
        appVersion: String,
        dataDirectory: URL,
        isStaging: Bool,
        isFixtureBacked: Bool,
        onDeviceReset: @escaping () -> Void,
        appLog: AppLog = AppLog.shared
    ) {
        self.bridge = bridge
        self.appLog = appLog
        self.dataPath = dataDirectory.path
        self.isStaging = isStaging
        self.isFixtureBacked = isFixtureBacked
        self.onDeviceReset = onDeviceReset
        coreRevision = bridge?.coreRevision ?? "unknown"
        self.appVersion = appVersion
    }

    /// Opens the confirmation dialog for `action`.
    func requestConfirmation(_ action: SettingsAction) {
        guard !state.isBusy else { return }
        state.phase = .confirming(action)
        state.errorCode = nil
    }

    func cancelConfirmation() {
        guard case .confirming = state.phase else { return }
        state.phase = .idle
    }

    /// Prepares the redacted log snapshot on demand. Nothing leaves the device
    /// until the user picks a share destination.
    func prepareLogExport() async {
        // Guard only against re-entry while preparing so a failed export or a
        // finished share can be retried from a single tap.
        guard state.logExport != .preparing else { return }
        state.logExport = .preparing
        let exported = try? await appLog.exportSnapshot()
        // If the view disappeared and dismissed while export was in flight,
        // drop the stale result instead of presenting a share sheet later.
        guard state.logExport == .preparing else { return }
        if let url = exported {
            state.logExport = .ready(url)
        } else {
            state.logExport = .failed
        }
    }

    /// Called when the share sheet reports its outcome; resets the export phase.
    func completeLogShare(completed: Bool) {
        _ = completed
        state.logExport = .idle
    }

    /// Called when the share sheet is dismissed; resets the export phase.
    func dismissLogShare() {
        state.logExport = .idle
    }

    func perform(_ action: SettingsAction) async {
        guard !state.isBusy else { return }
        state.phase = .performing(action)
        state.statusKey = nil
        state.errorCode = nil
        do {
            guard let bridge else { throw SessionServiceError(.integrationUnavailable) }
            switch action {
            case .forgetDevice:
                try await bridge.forgetLocalDevice()
            case .revokeDevice:
                try await bridge.revokeDevice()
            }
            state.phase = .finished(action)
            state.statusKey = action == .forgetDevice ? .settingsForgotten : .settingsRevoked
            onDeviceReset()
        } catch {
            let code = (error as? SessionServiceError)?.code ?? .internalError
            state.phase = .idle
            state.errorCode = code
        }
    }
}
