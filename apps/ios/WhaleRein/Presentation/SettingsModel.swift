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
    case preparing(UInt64)
    case ready(id: UInt64, url: URL)
    case failed(UInt64)

    var fileURL: URL? {
        if case .ready(_, let url) = self { return url }
        return nil
    }

    var isPreparing: Bool {
        if case .preparing = self { return true }
        return false
    }

    var failed: Bool {
        if case .failed = self { return true }
        return false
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
    /// Monotonic id for log-export operations. A preparation and its share
    /// completion/dismissal all carry this id, so a stale result cannot claim a
    /// newer export even if an exporter reuses one staging URL.
    private(set) var logExportSequence: UInt64 = 0

    var isBusy: Bool { state.isBusy }
    var statusKey: L10nKey? { state.statusKey }
    var errorKey: L10nKey? { state.errorKey }
    /// Staging URL for the log snapshot currently offered in the share sheet.
    var logShareURL: URL? { state.logExport.fileURL }
    /// Operation id for the currently prepared log snapshot.
    var logShareID: UInt64? {
        if case .ready(let id, _) = state.logExport { return id }
        return nil
    }
    var isPreparingLogExport: Bool { state.logExport.isPreparing }
    var logExportFailed: Bool { state.logExport.failed }
    let coreRevision: String
    let appVersion: String
    let isStaging: Bool
    let isFixtureBacked: Bool
    let dataPath: String

    private let bridge: AppStateBridge?
    private let appLog: AppLog
    var onDeviceReset: () -> Void
    /// Staged files from superseded exports that arrived while a newer
    /// preparation was still in flight. They are removed once the newer
    /// preparation settles and its own staging path is known, so a shared
    /// path is never deleted from under the active export.
    @ObservationIgnored
    private var pendingLateExportURLs: Set<URL> = []
    #if DEBUG
    var logExportOverride: (() async throws -> URL)?
    #endif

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
        state.statusKey = nil
        state.errorCode = nil
    }

    func cancelConfirmation() {
        guard case .confirming = state.phase else { return }
        state.phase = .idle
    }

    /// A new visit to device management starts without the previous visit's
    /// success or failure outcome.
    func clearOutcome() {
        state.statusKey = nil
        state.errorCode = nil
        if case .finished = state.phase {
            state.phase = .idle
        }
    }

    /// Prepares the redacted log snapshot on demand. Nothing leaves the device
    /// until the user picks a share destination.
    func prepareLogExport() async {
        // Guard only against re-entry while preparing so a failed export or a
        // finished share can be retried from a single tap.
        guard !state.logExport.isPreparing else { return }
        logExportSequence &+= 1
        let id = logExportSequence
        discardStagedLogExport()
        state.logExport = .preparing(id)
        let exported: URL?
        #if DEBUG
        if let logExportOverride {
            exported = try? await logExportOverride()
        } else {
            exported = try? await appLog.exportSnapshot()
        }
        #else
        exported = try? await appLog.exportSnapshot()
        #endif
        // If the view disappeared and dismissed while export was in flight,
        // drop the stale result instead of presenting a share sheet later.
        guard case .preparing(let currentID) = state.logExport, currentID == id else {
            if let url = exported {
                discardLateLogExport(url)
            }
            return
        }
        if let url = exported {
            state.logExport = .ready(id: id, url: url)
            discardSupersededLateExports(keeping: url)
        } else {
            state.logExport = .failed(id)
            discardSupersededLateExports(keeping: nil)
        }
    }

    /// Called when the share sheet reports its outcome; resets the export phase.
    func completeLogShare(completed: Bool, id: UInt64) {
        _ = completed
        guard case .ready(let currentID, _) = state.logExport, currentID == id else { return }
        discardStagedLogExport()
        state.logExport = .idle
    }

    /// Called when the share sheet or Support page is dismissed. A prepared
    /// snapshot is removed with its file; a preparation in flight is cancelled
    /// and its late result is discarded.
    func dismissLogShare() {
        switch state.logExport {
        case .ready:
            discardStagedLogExport()
            state.logExport = .idle
        case .preparing:
            // Cancel preparation without touching the file: its late result
            // sees a non-matching phase and removes the staged snapshot.
            state.logExport = .idle
        case .failed:
            // Failure feedback belongs to the visit that produced it.
            state.logExport = .idle
        case .idle:
            break
        }
    }

    private func discardStagedLogExport() {
        guard let url = state.logExport.fileURL else { return }
        try? FileManager.default.removeItem(at: url)
    }

    private func discardLateLogExport(_ url: URL) {
        switch state.logExport {
        case .ready(_, let currentURL) where currentURL == url:
            return
        case .preparing:
            // The newer preparation's staging path is not known yet; defer
            // removal until it settles so a shared path is preserved.
            pendingLateExportURLs.insert(url)
            return
        case .idle, .failed, .ready:
            break
        }
        try? FileManager.default.removeItem(at: url)
        discardSupersededLateExports(keeping: state.logExport.fileURL)
    }

    private func discardSupersededLateExports(keeping current: URL?) {
        let pending = pendingLateExportURLs
        pendingLateExportURLs.removeAll()
        for url in pending where url != current {
            try? FileManager.default.removeItem(at: url)
        }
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
