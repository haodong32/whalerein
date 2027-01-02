// Phase 2 picker bridge: remote Host browser, unified `/` and `@` completion,
// and draft attachments.
//
// This file is the only place Core's picker surface meets SwiftUI: every view
// reads the presentation values above and every intent becomes one `AppAction`.
// No browsing, trigger, selection or upload policy is decided here.

import Foundation
import WhaleReinMobile

@MainActor
extension AppStateBridge {
    // MARK: - Projections

    /// Render state of the remote Host browser, or nil when no page is open.
    var remoteBrowserPresentation: RemoteBrowserPresentation? {
        guard let browser = remoteBrowser else { return nil }
        return RemoteBrowserPresentation(
            hostId: browser.hostId,
            hostName: browser.hostName,
            mode: Self.presentation(browser.mode),
            anchor: Self.presentation(browser.anchor),
            currentPath: browser.currentPath,
            breadcrumbs: browser.breadcrumbs.map {
                RemoteBrowserBreadcrumb(name: $0.name, fullPath: $0.fullPath)
            },
            loadState: Self.presentation(browser.loadState),
            entries: browser.entries.map {
                RemoteBrowserEntry(
                    name: $0.name,
                    fullPath: $0.fullPath,
                    relativePath: $0.relativePath,
                    kind: Self.presentation($0.kind),
                    isHidden: $0.isHidden,
                    sizeBytes: $0.sizeBytes
                )
            },
            selectedPaths: browser.selectedPaths,
            searchQuery: browser.searchQuery,
            filter: Self.presentation(browser.filter),
            canCreateFolder: browser.canCreateFolder,
            hasMore: browser.hasMore,
            isLoadingMore: browser.loadingMore,
            isRefreshing: browser.refreshing,
            loadMoreErrorKey: browser.loadMoreError?.errorKey
        )
    }

    /// Remaining local image slots projected by Core so the Photos picker
    /// never hardcodes or drifts from Core's attachment cap.
    var remainingLocalImageQuota: Int {
        Int(conversation?.remainingImageSlots ?? 0)
    }

    /// Draft attachment chips: local uploads first, then remote references.
    var composerDraftItems: [ComposerDraftItem] {
        guard let conversation else { return [] }
        let local = conversation.draftLocalUploads.map { upload in
            ComposerDraftItem.localUpload(
                id: upload.id,
                name: upload.name,
                sizeText: Self.byteText(upload.sizeBytes),
                kind: Self.presentation(upload.kind),
                thumbnailPath: upload.thumbnailPath,
                stagingPath: upload.stagingPath
            )
        }
        let remote = conversation.draftRemoteRefs.map { reference in
            ComposerDraftItem.remoteRef(
                id: reference.id,
                hostName: reference.hostName,
                displayPath: reference.displayPath,
                fullPath: reference.fullPath,
                kind: Self.presentation(reference.kind)
            )
        }
        return local + remote
    }

    /// Core-projected UTF-16 ranges of recognized inline `/command` and `/skill`
    /// tokens inside the current draft.
    var composerInlineTokenRanges: [NSRange] {
        guard let tokens = conversation?.draftInlineTokens, !tokens.isEmpty else { return [] }
        return tokens.compactMap { token in
            let start = Int(token.startUtf16)
            let end = Int(token.endUtf16)
            guard end > start else { return nil }
            return NSRange(location: start, length: end - start)
        }
    }

    /// Render state of the unified completion popup, or nil when none is open.
    var composerCompletionPresentation: ComposerCompletionPresentation? {
        guard let completion = conversation?.completion else { return nil }
        let trigger = Self.presentation(completion.trigger)
        let hostName = openSessionHostName ?? ""
        let anchor: RemoteBrowserAnchor = .workspace
        let status = Self.presentation(completion.status)
        let items = completion.items.map { item -> ComposerCompletionItem in
            let kind = Self.presentation(item.kind)
            return ComposerCompletionItem(
                id: item.id,
                section: ComposerPickerPresentation.sectionTitle(for: kind),
                symbolName: ComposerPickerPresentation.symbolName(for: kind),
                title: ComposerPickerPresentation.completionTitle(
                    for: kind,
                    title: item.title,
                    triggerName: item.triggerName
                ),
                subtitle: item.subtitle,
                accentSymbol: ComposerPickerPresentation.accentSymbol(for: kind)
            )
        }
        return ComposerCompletionPresentation(
            trigger: trigger,
            title: ComposerPickerPresentation.completionTitle(
                trigger: trigger,
                hostName: hostName,
                anchor: anchor
            ),
            query: completion.query,
            status: status,
            items: items,
            offlineMessage: status == .hostOffline
                ? ComposerPickerPresentation.offlineMessage(hostName: hostName)
                : nil,
            footerActionTitle: trigger == .at && completion.canBrowseHost
                ? ComposerPickerPresentation.footerActionTitle(hostName: hostName)
                : nil,
            canBrowseHost: completion.canBrowseHost
        )
    }

    /// Display name of the Host owning the open conversation.
    var openSessionHostName: String? {
        guard let hostId = conversation?.session?.hostId, !hostId.isEmpty else { return nil }
        return host(hostId)?.displayName
    }

    /// Working directory of the open conversation, used as the browser root.
    var openSessionWorkspace: String? {
        guard let session = conversation?.session else { return nil }
        return sessionRows.first {
            $0.hostId == session.hostId && $0.sessionId == session.sessionId
        }?.cwd
    }

    // MARK: - Remote browser intents

    func openRemoteBrowser(
        hostId: String,
        mode: RemoteBrowserMode,
        initialPath: String? = nil,
        workspacePath: String? = nil,
        initialSelectedPaths: [String] = []
    ) {
        remoteBrowserApplyArmed = true
        remoteBrowserEpoch &+= 1
        pendingRemoteBrowserOps.removeAll {
            switch $0 {
            case .search, .close: return true
            case .open, .applySelection: return false
            }
        }
        pendingRemoteBrowserOps.append(.open(
            hostId: hostId,
            mode: Self.core(mode),
            initialPath: initialPath,
            workspacePath: workspacePath,
            initialSelectedPaths: initialSelectedPaths
        ))
        startRemoteBrowserDrainIfNeeded()
    }

    /// Opens the browser for the open conversation.
    ///
    /// `+` → Host Files passes `seedFromDraftCards: true` so existing remote
    /// attachment cards are preselected for management. The `@` completion
    /// footer's "Browse <Host>…" keeps the default `false` so mention browse
    /// starts empty and never re-emits old cards as duplicate inline mentions.
    func openRemoteBrowserForSession(
        mode: RemoteBrowserMode,
        seedFromDraftCards: Bool = false
    ) {
        guard let session = conversation?.session else { return }
        let draftPaths = conversation?.draftRemoteRefs.map(\.fullPath) ?? []
        openRemoteBrowser(
            hostId: session.hostId,
            mode: mode,
            workspacePath: openSessionWorkspace,
            initialSelectedPaths: RemoteBrowserSeed.paths(
                draftRemotePaths: draftPaths,
                mode: mode,
                seedFromDraftCards: seedFromDraftCards
            )
        )
    }

    func refreshRemoteBrowser() async {
        await dispatchBestEffort(.remoteBrowser(action: .refresh))
    }

    func loadMoreRemoteBrowser() {
        dispatchIgnoringFailure(.remoteBrowser(action: .loadMore))
    }

    func navigateRemoteBrowser(to path: String) {
        dispatchIgnoringFailure(.remoteBrowser(action: .navigate(path: path)))
    }

    func selectRemoteBrowserAnchor(_ anchor: RemoteBrowserAnchor) {
        dispatchIgnoringFailure(.remoteBrowser(action: .selectAnchor(anchor: Self.core(anchor))))
    }

    func searchRemoteBrowser(_ query: String) {
        remoteBrowserEpoch &+= 1
        if case .search = pendingRemoteBrowserOps.last {
            pendingRemoteBrowserOps[pendingRemoteBrowserOps.count - 1] = .search(query: query)
        } else {
            pendingRemoteBrowserOps.append(.search(query: query))
        }
        startRemoteBrowserDrainIfNeeded()
    }

    func setRemoteBrowserFilter(_ filter: RemoteBrowserFilter) {
        dispatchIgnoringFailure(.remoteBrowser(action: .setFilter(filter: Self.core(filter))))
    }

    func toggleRemoteBrowserSelection(_ path: String) {
        dispatchIgnoringFailure(.remoteBrowser(action: .toggleSelect(path: path)))
    }

    /// Translates the browser's whole-set binding into ordered Core toggles, so
    /// Core remains the only owner of the cross-directory selection.
    func setRemoteBrowserSelection(_ paths: Set<String>) {
        switch ComposerPickerPresentation.selectionCommands(
            from: remoteBrowser?.selectedPaths ?? [],
            to: paths
        ) {
        case .clear:
            clearRemoteBrowserSelection()
        case let .toggle(paths):
            for path in paths {
                toggleRemoteBrowserSelection(path)
            }
        }
    }

    func clearRemoteBrowserSelection() {
        dispatchIgnoringFailure(.remoteBrowser(action: .clearSelection))
    }

    /// Creates a folder in the browser's current directory.
    ///
    /// Returns `nil` when Core accepted the mutation, or the localized failure
    /// copy when validation or the Host refused it. The caller keeps the New
    /// Folder row open with the draft intact so the user can retry or edit;
    /// Core owns the listing refresh after success.
    @discardableResult
    func createRemoteFolder(named name: String) async -> String? {
        do {
            try await dispatch(.remoteBrowser(action: .createFolder(name: name)))
            return nil
        } catch {
            return Self.localizedBrowserActionError(error)
        }
    }

    /// Maps a refused picker-browser mutation through Core's typed error code to
    /// the same localized vocabulary the browser uses for read failures. Raw
    /// wire tokens never reach the user.
    static func localizedBrowserActionError(_ error: Error) -> String {
        let code = (error as? FfiError)?.code ?? error.coreErrorCode
        return code.errorKey.string
    }

    func applyRemoteBrowserSelection() async {
        // At-most-once for the opened browser: Core's first apply closes the
        // page, so a duplicate dispatch (double tap) would replace the
        // just-applied draft references with an empty selection.
        guard remoteBrowserApplyArmed else { return }
        remoteBrowserApplyArmed = false
        remoteBrowserEpoch &+= 1
        pendingRemoteBrowserOps.removeAll {
            if case .search = $0 { return true }
            return false
        }
        await withCheckedContinuation { continuation in
            pendingRemoteBrowserOps.append(.applySelection(continuation))
            startRemoteBrowserDrainIfNeeded()
        }
        if let projected = conversation?.draft, draftText != projected {
            pendingDraftCursorUTF16 = conversation?.draftCursorUtf16.map(Int.init)
            draftText = projected
        }
    }

    func closeRemoteBrowser() {
        remoteBrowserApplyArmed = false
        remoteBrowserEpoch &+= 1
        pendingRemoteBrowserOps.removeAll {
            switch $0 {
            case .search, .close: return true
            case .open, .applySelection: return false
            }
        }
        pendingRemoteBrowserOps.append(.close(epoch: remoteBrowserEpoch))
        startRemoteBrowserDrainIfNeeded()
    }

    private func startRemoteBrowserDrainIfNeeded() {
        guard remoteBrowserDrainTask == nil else { return }
        remoteBrowserDrainTask = Task { [weak self] in
            guard let self else { return }
            defer { self.remoteBrowserDrainTask = nil }
            while !self.pendingRemoteBrowserOps.isEmpty {
                let op = self.pendingRemoteBrowserOps.removeFirst()
                switch op {
                case let .open(hostId, mode, initialPath, workspacePath, initialSelectedPaths):
                    await self.dispatchBestEffort(.remoteBrowser(action: .open(
                        hostId: hostId,
                        mode: mode,
                        initialPath: initialPath,
                        workspacePath: workspacePath,
                        initialSelectedPaths: initialSelectedPaths
                    )))
                case let .search(query):
                    await self.dispatchBestEffort(.remoteBrowser(action: .search(query: query)))
                case let .applySelection(continuation):
                    await self.dispatchBestEffort(.remoteBrowser(action: .applySelection))
                    continuation.resume()
                case let .close(epoch):
                    guard epoch == self.remoteBrowserEpoch else { continue }
                    await self.dispatchBestEffort(.remoteBrowser(action: .close))
                }
            }
        }
    }

    // MARK: - Completion intents

    /// Forwards the composer text and caret (UTF-16) so Core alone decides which
    /// `/` or `@` trigger is active and performs the `@` workspace search.
    /// Serialized and latest-wins coalesced so rapid typing or clearing never
    /// overtakes a newer cursor position in Core.
    func updateComposerCursor(text: String, cursorUTF16: Int) {
        let cursor = UInt32(clamping: max(0, cursorUTF16))
        composerCompletionEpoch &+= 1
        pendingComposerCompletionOps.removeAll {
            if case .dismiss = $0 { return true }
            return false
        }
        if case .cursor = pendingComposerCompletionOps.last {
            pendingComposerCompletionOps[pendingComposerCompletionOps.count - 1] = .cursor(
                text: text,
                cursor: cursor
            )
        } else {
            pendingComposerCompletionOps.append(.cursor(text: text, cursor: cursor))
        }
        startComposerCompletionDrainIfNeeded()
    }

    func applyComposerCompletion(_ itemID: String) {
        composerCompletionEpoch &+= 1
        pendingComposerCompletionOps.removeAll {
            switch $0 {
            case .cursor, .dismiss: return true
            case .apply: return false
            }
        }
        pendingComposerCompletionOps.append(.apply(itemId: itemID))
        startComposerCompletionDrainIfNeeded()
    }

    func dismissComposerCompletion() {
        composerCompletionEpoch &+= 1
        pendingComposerCompletionOps.removeAll {
            switch $0 {
            case .cursor, .dismiss: return true
            case .apply: return false
            }
        }
        pendingComposerCompletionOps.append(.dismiss(epoch: composerCompletionEpoch))
        startComposerCompletionDrainIfNeeded()
    }

    private func startComposerCompletionDrainIfNeeded() {
        guard composerCompletionDrainTask == nil else { return }
        composerCompletionDrainTask = Task { [weak self] in
            guard let self else { return }
            defer { self.composerCompletionDrainTask = nil }
            while !self.pendingComposerCompletionOps.isEmpty {
                let op = self.pendingComposerCompletionOps.removeFirst()
                switch op {
                case let .cursor(text, cursor):
                    await self.dispatchBestEffort(
                        .updateComposerCursor(text: text, cursorUtf16: cursor)
                    )
                case let .apply(itemId):
                    await self.dispatchBestEffort(.applyComposerCompletion(itemId: itemId))
                    if let projected = self.conversation?.draft, self.draftText != projected {
                        self.pendingDraftCursorUTF16 = self.conversation?.draftCursorUtf16.map(Int.init)
                        self.draftText = projected
                    }
                case let .dismiss(epoch):
                    guard epoch == self.composerCompletionEpoch else { continue }
                    await self.dispatchBestEffort(.dismissComposerCompletion)
                }
            }
        }
    }

    func loadComposerCommands(hostId: String, sessionId: String) {
        guard !hostId.isEmpty, !sessionId.isEmpty else { return }
        dispatchIgnoringFailure(.loadComposerCommands(
            session: SessionRef(hostId: hostId, sessionId: sessionId)
        ))
    }

    // MARK: - Draft attachment intents

    func stageLocalUpload(
        _ upload: StagedLocalUpload,
        in target: ScopedConversationTarget
    ) async -> Bool {
        await dispatchBestEffortAccepted(.stageLocalUpload(
            stagingPath: upload.stagingPath,
            name: upload.name,
            mediaType: upload.mediaType,
            sizeBytes: UInt64(max(0, upload.sizeBytes)),
            kind: Self.core(upload.kind)
        ), in: target)
    }

    func removeDraftItem(_ id: String) {
        dispatchIgnoringFailure(.removeDraftItem(id: id))
    }

    // MARK: - Core → presentation mapping

    static func presentation(_ mode: AppRemoteBrowserMode) -> RemoteBrowserMode {
        switch mode {
        case .multiSelectReference: return .multiSelectReference
        case .singleDirectory: return .singleDirectory
        }
    }

    static func core(_ mode: RemoteBrowserMode) -> AppRemoteBrowserMode {
        switch mode {
        case .multiSelectReference: return .multiSelectReference
        case .singleDirectory: return .singleDirectory
        }
    }

    static func presentation(_ anchor: AppRemoteBrowserAnchor) -> RemoteBrowserAnchor {
        switch anchor {
        case .workspace: return .workspace
        case .home: return .home
        case .recent: return .recent
        }
    }

    static func core(_ anchor: RemoteBrowserAnchor) -> AppRemoteBrowserAnchor {
        switch anchor {
        case .workspace: return .workspace
        case .home: return .home
        case .recent: return .recent
        }
    }

    static func presentation(_ filter: AppRemoteBrowserFilter) -> RemoteBrowserFilter {
        switch filter {
        case .all: return .all
        case .images: return .images
        case .directories: return .directories
        }
    }

    static func core(_ filter: RemoteBrowserFilter) -> AppRemoteBrowserFilter {
        switch filter {
        case .all: return .all
        case .images: return .images
        case .directories: return .directories
        }
    }

    static func presentation(_ state: AppRemoteBrowserLoadState) -> RemoteBrowserLoadState {
        switch state {
        case .idle:
            return .idle
        case .loading:
            return .loading
        case let .loaded(truncatedTotal):
            return .loaded(truncatedTotal: truncatedTotal.map(Int.init))
        case let .offline(message):
            return .offline(message: localizedBrowserError(message))
        case let .permissionDenied(message):
            return .permissionDenied(message: localizedBrowserError(message))
        case let .failed(message):
            return .failed(message: localizedBrowserError(message))
        }
    }

    /// Maps Core's snake_case `ErrorCode` strings to localized user copy while
    /// preserving readable fixture sentences in Debug/Snapshot builds.
    static func localizedBrowserError(_ raw: String) -> String {
        switch raw {
        case "host_offline": return ErrorCode.hostOffline.errorKey.string
        case "unavailable": return ErrorCode.unavailable.errorKey.string
        case "unauthorized": return ErrorCode.unauthorized.errorKey.string
        case "revoked": return ErrorCode.revoked.errorKey.string
        case "not_found": return ErrorCode.notFound.errorKey.string
        case "unsupported", "unsupported_capability": return ErrorCode.unsupported.errorKey.string
        case "timeout": return ErrorCode.timeout.errorKey.string
        case "invalid_input": return ErrorCode.invalidInput.errorKey.string
        case "conflict": return ErrorCode.conflict.errorKey.string
        case "internal": return ErrorCode.internal.errorKey.string
        default: return raw
        }
    }

    static func presentation(_ kind: AppRemoteEntryKind) -> RemoteEntryKind {
        switch kind {
        case .directory: return .directory
        case .file: return .file
        case .image: return .image
        }
    }

    static func presentation(_ kind: AppDraftLocalUploadKind) -> ComposerLocalUploadKind {
        switch kind {
        case .photo: return .photo
        case .camera: return .camera
        case .file: return .file
        }
    }

    static func core(_ kind: LocalUploadKind) -> AppDraftLocalUploadKind {
        switch kind {
        case .photo: return .photo
        case .camera: return .camera
        case .file: return .file
        }
    }

    static func presentation(_ trigger: AppCompletionTrigger) -> ComposerCompletionTrigger {
        switch trigger {
        case .slash: return .slash
        case .at: return .at
        }
    }

    static func presentation(_ status: AppCompletionStatus) -> ComposerCompletionStatusPresentation {
        switch status {
        case .ready: return .ready
        case .loading: return .loading
        case .hostOffline: return .hostOffline
        }
    }

    static func presentation(
        _ kind: AppCompletionItemKind
    ) -> AppCompletionItemKindPresentation {
        switch kind {
        case .command: return .command
        case .skill: return .skill
        case .remoteFile: return .remoteFile
        case .remoteDirectory: return .remoteDirectory
        }
    }

    static func byteText(_ bytes: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(clamping: bytes), countStyle: .file)
    }
}
