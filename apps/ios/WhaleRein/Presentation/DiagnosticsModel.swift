// Diagnostics presentation: one immutable redacted capture from Core, the
// structured summary Core projected from the same capture facts, an
// always-available full report rendered from the captured bytes, and one
// explicit Share tap that stages a protected copy and opens the system picker
// once. The shell never parses the captured document.
//
// Local directory names and OS families are decoration resolved separately from
// the capture. They never enter the document, the shared file, logs or metrics.

import Foundation
import Observation
import WhaleReinMobile

struct DiagnosticsShareFile: Identifiable, Hashable {
    let url: URL

    /// The file URL is the identity so a redraw cannot restart the sheet.
    var id: URL { url }
}

@MainActor
@Observable
final class DiagnosticsModel {
    private(set) var state = DiagnosticsState()

    /// The exact immutable capture. The summary is Core's structured
    /// projection of it, the full report renders `capture.text`, and share
    /// writes `capture.bytes`; nothing else is serialized.
    private(set) var capture: DiagnosticsCapture?
    /// Core's structured summary of the retained capture, exposed verbatim.
    var summary: DiagnosticsSummaryView? { capture?.summary }
    /// Local-only decoration keyed by the capture's anonymous label.
    private(set) var localHosts: [String: DiagnosticsLocalHost] = [:]

    var errorKey: L10nKey? {
        (state.loadError ?? state.shareError).map { L10nKey.errorKey(for: $0) }
    }

    var statusKey: L10nKey? {
        switch state.share {
        case .finished(true): return .diagnosticsExported
        case .finished(false): return .diagnosticsCancelled
        default: return nil
        }
    }

    var shareFile: DiagnosticsShareFile? {
        state.share.fileURL.map(DiagnosticsShareFile.init(url:))
    }

    var shareCount: Int { state.shareCount }

    /// Always the captured document, verbatim.
    var fullReport: String { capture?.text ?? "" }

    var canShare: Bool {
        capture != nil && state.isLoaded && state.share.allowsNewShare
    }

    private let bridge: AppStateBridge?
    private let appVersion: String
    private let fileManager: FileManager
    /// App-owned staging directory for the protected temporary copy.
    private let stagingDirectory: URL
    #if DEBUG
    /// Test seam: replaces the bridge capture wholesale so a render can hold
    /// the initial `.loading` frame (or inject a fixed capture) without a live
    /// Core bridge. Release compiles it out; production always takes the
    /// bridge path below.
    @ObservationIgnored
    var captureOverride: (@MainActor (_ refresh: Bool) async throws -> DiagnosticsCapture)?
    #endif

    private static let fileNamePrefix = "WhaleRein-diagnostics-"
    /// A staged report older than this cannot belong to an active share.
    private static let stagedFileRetention: TimeInterval = 48 * 60 * 60

    init(
        bridge: AppStateBridge?,
        appVersion: String = "0.1.0",
        stagingDirectory: URL? = nil,
        fileManager: FileManager = .default
    ) {
        self.bridge = bridge
        self.appVersion = appVersion
        self.fileManager = fileManager
        self.stagingDirectory = stagingDirectory
            ?? fileManager.temporaryDirectory
                .appendingPathComponent("WhaleRein/diagnostics", isDirectory: true)
        removeStaleStagedFiles()
    }

    func localHost(for label: String) -> DiagnosticsLocalHost? { localHosts[label] }

    // MARK: - Capture

    /// Initial load. An existing capture is kept until the user refreshes, so a
    /// reappearing sheet does not silently replace the inspected document.
    func load() async {
        clearTerminalShareFeedback()
        guard state.load == .idle || state.loadError != nil else { return }
        await captureNow(refresh: false)
    }

    /// Failure and completion feedback belongs to the visit that produced it.
    private func clearTerminalShareFeedback() {
        switch state.share {
        case .failed, .finished:
            state.share = .none
        case .none, .staging, .presented:
            break
        }
    }

    /// Explicit refresh: always produces a new capture. The previous document
    /// and any prepared share file are discarded first.
    func refresh() async {
        guard state.load != .loading else { return }
        await captureNow(refresh: true)
    }

    private func captureNow(refresh: Bool) async {
        discardPreparedFile()
        removeStagedFiles()
        state = DiagnosticsReduce.reduce(state, .loadStarted)
        let generation = state.captureGeneration
        capture = nil
        localHosts = [:]
        #if DEBUG
        if let captureOverride {
            let fresh: DiagnosticsCapture
            do {
                fresh = try await captureOverride(refresh)
            } catch {
                // A held snapshot load is cancelled when the sheet goes away.
                // Cancellation publishes neither a loaded frame nor a stale
                // failure, so the captured loading state is never overwritten.
                guard !Task.isCancelled else { return }
                publishFailure(error, generation: generation)
                return
            }
            await publish(fresh, generation: generation)
            return
        }
        #endif
        do {
            guard let bridge else { throw ShellError(.unavailable) }
            let fresh = try await bridge.diagnosticsCapture(refresh: refresh, appVersion: appVersion)
            await publish(fresh, generation: generation)
        } catch {
            publishFailure(error, generation: generation)
        }
    }

    /// Publishes a fresh capture and its local decoration. The report is
    /// inspectable immediately; decoration resolves separately and never
    /// delays or alters the captured bytes.
    private func publish(_ fresh: DiagnosticsCapture, generation: Int) async {
        guard generation == state.captureGeneration else { return }
        capture = fresh
        state = DiagnosticsReduce.reduce(state, .loadSucceeded)
        let decoration = Self.uniqueLocalHosts(
            await bridge?.diagnosticsLocalHosts(for: fresh) ?? [],
            for: fresh.summary.hosts.map(\.label)
        )
        guard generation == state.captureGeneration else { return }
        localHosts = decoration
    }

    private func publishFailure(_ error: Error, generation: Int) {
        guard generation == state.captureGeneration else { return }
        let code = error.coreErrorCode
        capture = nil
        localHosts = [:]
        state = DiagnosticsReduce.reduce(state, .loadFailed(code))
    }

    // MARK: - Local decoration

    static func uniqueLocalHosts(
        _ candidates: [DiagnosticsLocalHost],
        for labels: [String]
    ) -> [String: DiagnosticsLocalHost] {
        let known = Set(labels)
        var counts: [String: Int] = [:]
        for candidate in candidates {
            counts[candidate.label, default: 0] += 1
        }
        var result: [String: DiagnosticsLocalHost] = [:]
        for candidate in candidates {
            let name = candidate.displayName.trimmingCharacters(in: .whitespacesAndNewlines)
            guard known.contains(candidate.label),
                  counts[candidate.label] == 1,
                  !name.isEmpty else {
                continue
            }
            let os = candidate.osFamily?.trimmingCharacters(in: .whitespacesAndNewlines)
            result[candidate.label] = DiagnosticsLocalHost(
                label: candidate.label,
                displayName: name,
                osFamily: (os?.isEmpty ?? true) ? nil : os
            )
        }
        return result
    }

    // MARK: - Share

    /// One explicit Share tap. Stages a unique protected copy of the inspected
    /// bytes and presents the system sheet once. A write failure opens nothing.
    func share() async {
        guard let capture, canShare else { return }
        state = DiagnosticsReduce.reduce(state, .shareStarted)
        do {
            let url = try stage(bytes: capture.bytes)
            state = DiagnosticsReduce.reduce(state, .shareStaged(url))
        } catch {
            state = DiagnosticsReduce.reduce(state, .shareFailed(.internal))
        }
    }

    /// The system sheet finished (or was cancelled). Cleanup is idempotent.
    func shareCompleted(completed: Bool, for url: URL? = nil) {
        guard case .presented(let current) = state.share else { return }
        if let url, url != current { return }
        discardPreparedFile()
        state = DiagnosticsReduce.reduce(state, .shareFinished(completed: completed))
    }

    /// The sheet was dismissed without a completion callback.
    func dismissShare() {
        guard state.share.isPresented else { return }
        discardPreparedFile()
        state = DiagnosticsReduce.reduce(state, .shareDismissed)
    }

    private func stage(bytes: Data) throws -> URL {
        try prepareStagingDirectory()
        removeStagedFiles()
        let url = stagingDirectory.appendingPathComponent(
            Self.fileNamePrefix + UUID().uuidString + ".json"
        )
        do {
            try bytes.write(
                to: url,
                options: [.atomic, .completeFileProtection]
            )
            try? fileManager.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
            return url
        } catch {
            try? fileManager.removeItem(at: url)
            throw error
        }
    }

    private func prepareStagingDirectory() throws {
        try fileManager.createDirectory(
            at: stagingDirectory,
            withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700]
        )
        try? fileManager.setAttributes(
            [.posixPermissions: 0o700],
            ofItemAtPath: stagingDirectory.path
        )
    }

    private func discardPreparedFile() {
        guard let url = state.share.fileURL else { return }
        try? fileManager.removeItem(at: url)
    }

    /// Removes staged copies left by an earlier capture or launch. Only files
    /// this model created are touched.
    private func removeStagedFiles() {
        let contents = (try? fileManager.contentsOfDirectory(
            at: stagingDirectory,
            includingPropertiesForKeys: nil
        )) ?? []
        for url in contents where url.lastPathComponent.hasPrefix(Self.fileNamePrefix) {
            try? fileManager.removeItem(at: url)
        }
    }

    /// Bounded startup sweep: drop reports left by a killed process while
    /// keeping recent files that an active model may still be sharing.
    private func removeStaleStagedFiles() {
        let cutoff = Date().addingTimeInterval(-Self.stagedFileRetention)
        let contents = (try? fileManager.contentsOfDirectory(
            at: stagingDirectory,
            includingPropertiesForKeys: [.contentModificationDateKey]
        )) ?? []
        for url in contents where url.lastPathComponent.hasPrefix(Self.fileNamePrefix) {
            let modified = (try? url.resourceValues(forKeys: [.contentModificationDateKey]))?
                .contentModificationDate
            guard let modified, modified < cutoff else { continue }
            try? fileManager.removeItem(at: url)
        }
    }
}

// MARK: - Screen state (platform UI flow)

struct DiagnosticsState: Equatable, Sendable {
    var load: DiagnosticsLoad = .idle
    var share: DiagnosticsShare = .none
    var shareCount = 0
    /// Identity of the capture the share was staged from. A new capture never
    /// reuses a prepared file.
    var captureGeneration = 0

    var isLoaded: Bool {
        if case .loaded = load { return true }
        return false
    }

    var loadError: ErrorCode? {
        if case .failed(let code) = load { return code }
        return nil
    }

    var shareError: ErrorCode? {
        if case .failed(let code) = share { return code }
        return nil
    }
}

enum DiagnosticsLoad: Equatable, Sendable {
    case idle
    case loading
    case loaded
    case failed(ErrorCode)
}

enum DiagnosticsShare: Equatable, Sendable {
    case none
    /// The protected temporary copy is being written. No picker is open.
    case staging
    /// Exactly one system share sheet is presenting this file.
    case presented(URL)
    /// The sheet ended; `completed` distinguishes a destination from a cancel.
    case finished(completed: Bool)
    case failed(ErrorCode)

    var fileURL: URL? {
        if case .presented(let url) = self { return url }
        return nil
    }

    /// A second tap while staging or presenting must not open a second sheet.
    var allowsNewShare: Bool {
        switch self {
        case .none, .finished, .failed: return true
        case .staging, .presented: return false
        }
    }

    var isPresented: Bool {
        if case .presented = self { return true }
        return false
    }
}

enum DiagnosticsEvent: Equatable, Sendable {
    case loadStarted
    case loadSucceeded
    case loadFailed(ErrorCode)
    case shareStarted
    case shareStaged(URL)
    case shareFailed(ErrorCode)
    case shareFinished(completed: Bool)
    case shareDismissed
}

enum DiagnosticsReduce {
    static func reduce(_ state: DiagnosticsState, _ event: DiagnosticsEvent) -> DiagnosticsState {
        var state = state
        switch event {
        case .loadStarted:
            state.load = .loading
            // A new capture invalidates any prepared file and its picker.
            state.share = .none
            state.captureGeneration += 1

        case .loadSucceeded:
            state.load = .loaded

        case .loadFailed(let code):
            state.load = .failed(code)
            state.share = .none

        case .shareStarted:
            guard state.isLoaded, state.share.allowsNewShare else { break }
            state.share = .staging

        case .shareStaged(let url):
            guard state.share == .staging else { break }
            state.share = .presented(url)
            state.shareCount += 1

        case .shareFailed(let code):
            guard state.share == .staging else { break }
            state.share = .failed(code)

        case .shareFinished(let completed):
            guard state.share.isPresented else { break }
            state.share = .finished(completed: completed)

        case .shareDismissed:
            // Only a dismissal of the presented file returns to idle; a status
            // recorded by `shareFinished` survives the sheet teardown.
            guard state.share.isPresented else { break }
            state.share = .none
        }
        return state
    }
}
