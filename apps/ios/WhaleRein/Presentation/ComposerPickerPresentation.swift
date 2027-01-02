// Presentation projections for the composer picker surface.
//
// Bridge extensions map Core's `App*` records into these value types; views read
// only these values and never see a Core type. Keeping the shape here also makes
// the mapping unit-testable without a live bridge.

import Foundation

/// Immutable render state of one remote Host browser page.
struct RemoteBrowserPresentation: Equatable {
    let hostId: String
    let hostName: String
    let mode: RemoteBrowserMode
    let anchor: RemoteBrowserAnchor
    let currentPath: String
    let breadcrumbs: [RemoteBrowserBreadcrumb]
    let loadState: RemoteBrowserLoadState
    let entries: [RemoteBrowserEntry]
    let selectedPaths: [String]
    let searchQuery: String
    let filter: RemoteBrowserFilter
    let canCreateFolder: Bool
    var hasMore: Bool = false
    var isLoadingMore: Bool = false
    var isRefreshing: Bool = false
    var loadMoreErrorKey: L10nKey? = nil

    var isSingleDirectory: Bool { mode == .singleDirectory }

    /// Directory the create sheet applies in single-directory mode. Core keeps
    /// `current_path` readable after the browser closes.
    var appliedDirectory: String? {
        isSingleDirectory ? (selectedPaths.first ?? currentPath) : nil
    }
}

/// Availability of the completion source, projected from Core.
enum ComposerCompletionStatusPresentation: Equatable {
    case ready
    case loading
    case hostOffline

    /// Core loads `/` commands only when asked; a slash popup that is ready but
    /// still empty may simply not have its catalog yet.
    var isLoading: Bool { self == .loading }
}

/// Immutable render state of the unified `/` and `@` completion popup.
struct ComposerCompletionPresentation: Equatable {
    let trigger: ComposerCompletionTrigger
    let title: String
    let query: String
    let status: ComposerCompletionStatusPresentation
    let items: [ComposerCompletionItem]
    let offlineMessage: String?
    let footerActionTitle: String?
    let canBrowseHost: Bool
}

/// Pure translation from one Core remote-browser snapshot into a presentation
/// value plus the small amount of text formatting the views need.
enum ComposerPickerPresentation {
    /// Localized title for the completion popup: a fixed label for `/` and the
    /// Host plus anchor for `@`.
    static func completionTitle(
        trigger: ComposerCompletionTrigger,
        hostName: String,
        anchor: RemoteBrowserAnchor
    ) -> String {
        switch trigger {
        case .slash:
            return L10nKey.composerCompletionTitleSlash.string
        case .at:
            return String(
                format: L10nKey.composerCompletionTitleAt.string,
                hostName.isEmpty ? L10nKey.composerAttachHostFiles.string : hostName,
                anchor.title
            )
        }
    }

    static func offlineMessage(hostName: String) -> String {
        String(
            format: L10nKey.composerCompletionOffline.string,
            hostName.isEmpty ? L10nKey.composerAttachHostFiles.string : hostName
        )
    }

    static func footerActionTitle(hostName: String) -> String {
        String(
            format: L10nKey.composerCompletionBrowseFooter.string,
            hostName.isEmpty ? L10nKey.composerAttachHostFiles.string : hostName
        )
    }

    /// Section label for one completion row.
    static func sectionTitle(for kind: AppCompletionItemKindPresentation) -> String {
        switch kind {
        case .command:
            return L10nKey.composerCompletionSectionCommand.string
        case .skill:
            return L10nKey.composerCompletionSectionSkill.string
        case .remoteFile:
            return L10nKey.composerCompletionSectionFile.string
        case .remoteDirectory:
            return L10nKey.composerCompletionSectionFolder.string
        }
    }

    /// Display title for one completion row. Core stores command trigger names
    /// without the leading slash; the popup renders the slash the user types.
    static func completionTitle(
        for kind: AppCompletionItemKindPresentation,
        title: String,
        triggerName: String
    ) -> String {
        switch kind {
        case .command, .skill:
            if title.hasPrefix("/") { return title }
            let base = triggerName.isEmpty ? title : triggerName
            return base.hasPrefix("/") ? base : "/" + base
        case .remoteFile, .remoteDirectory:
            return title
        }
    }

    static func symbolName(for kind: AppCompletionItemKindPresentation) -> String {
        switch kind {
        case .command: return "command"
        case .skill: return "sparkles"
        case .remoteFile: return "doc.text"
        case .remoteDirectory: return "folder.fill"
        }
    }

    /// Row accent: skills and folders carry the accent symbol in Phase 1.
    static func accentSymbol(for kind: AppCompletionItemKindPresentation) -> Bool {
        switch kind {
        case .skill, .remoteDirectory: return true
        case .command, .remoteFile: return false
        }
    }

    /// Diff two selections into the Core toggle/clear intents that reproduce the
    /// new value. The browser view still uses a `Set` binding, so this is the one
    /// place that turns a whole-set write into ordered Core actions.
    static func selectionCommands(
        from current: [String],
        to updated: Set<String>
    ) -> SelectionCommands {
        let next = Set(updated)
        let previous = Set(current)
        if next.isEmpty && !previous.isEmpty {
            return .clear
        }
        let added = next.subtracting(previous)
        let removed = previous.subtracting(next)
        return .toggle(paths: Array(added).sorted() + Array(removed).sorted())
    }

    enum SelectionCommands: Equatable {
        case clear
        case toggle(paths: [String])
    }
}

/// Pure VoiceOver projection of one remote-browser row.
///
/// Files use one row button whose `.isSelected` trait applies in multi-select
/// mode. Directories in multi-select mode split into a selection button
/// (localized Select/Deselect label plus `.isSelected` when selected) and a
/// separate navigate button. The decorative navigation chevron is hidden in
/// every mode and entry kind.
struct RemoteBrowserRowAccessibility: Equatable, Sendable {
    /// Whether selection and navigation render as two separate controls
    /// (multi-select directory rows only).
    let usesSeparateSelectionControl: Bool
    /// Localized label of the selection-toggling control. Non-nil only for the
    /// separate multi-select directory selection button; file rows and
    /// single-directory rows use their row content as the label.
    let selectionLabel: String?
    /// Whether the selection-toggling control (or the single file row button)
    /// exposes the `.isSelected` VoiceOver trait for the current selection.
    let announcesSelected: Bool
    /// Whether the decorative directory chevron is hidden from VoiceOver.
    let hidesDecorativeChevron: Bool

    init(mode: RemoteBrowserMode, kind: RemoteEntryKind, name: String, isSelected: Bool) {
        let isDirectory = kind == .directory
        let isMultiSelect = mode == .multiSelectReference
        usesSeparateSelectionControl = isMultiSelect && isDirectory
        if usesSeparateSelectionControl {
            selectionLabel = isSelected
                ? String(format: L10nKey.remoteBrowserDeselect.string, name)
                : String(format: L10nKey.remoteBrowserSelectEntry.string, name)
        } else {
            selectionLabel = nil
        }
        announcesSelected = isMultiSelect && isSelected
        hidesDecorativeChevron = true
    }
}

/// Core-independent kind of one completion row, used by presentation helpers.
enum AppCompletionItemKindPresentation: Equatable {
    case command
    case skill
    case remoteFile
    case remoteDirectory
}

/// Shell seed policy for the composer's remote Host file browser.
///
/// The two entry points have different commit contracts in Core:
/// `+` → Host Files manages the draft's remote attachment cards, so the browser
/// opens with those cards selected and confirming an empty selection clears
/// them; the `@` completion footer's "Browse <Host>…" only inserts the picked
/// mentions at the caret, so it must start empty and must never treat existing
/// cards as part of the mention insertion.
enum RemoteBrowserSeed {
    /// Paths Core should seed into the browser's selection for this entry.
    static func paths(
        draftRemotePaths: [String],
        mode: RemoteBrowserMode,
        seedFromDraftCards: Bool
    ) -> [String] {
        guard seedFromDraftCards, mode == .multiSelectReference else { return [] }
        return draftRemotePaths
    }

    /// Empty confirm is allowed only when the browser was actually seeded with
    /// existing cards (the `+` → Host Files replacement contract).
    static func allowsEmptyConfirm(seedPaths: [String]) -> Bool {
        !seedPaths.isEmpty
    }
}

/// Section-order policy for the composer model-options sheet.
enum ComposerModelOptionsPresentation {
    /// Partial provider failures are shown before the provider/model groups so
    /// the warning and its Reload action stay readable above the fold in the
    /// medium-detent sheet. The default-effect disclosure footer stays on the
    /// last provider group and remains reachable by scrolling.
    static func showsFailuresBeforeGroups(failureCount: Int) -> Bool {
        failureCount > 0
    }

    /// True when no catalog groups or provider failures are available to render
    /// while either the catalog or session-model read is still in flight.
    static func isModelLoading(
        hasContent: Bool,
        isCatalogLoading: Bool,
        isSessionModelLoading: Bool
    ) -> Bool {
        guard !hasContent else { return false }
        return isCatalogLoading || isSessionModelLoading
    }
}
