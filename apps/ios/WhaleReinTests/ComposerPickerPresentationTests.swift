// Presentation mapping for the composer picker: localized titles, symbol and
// section choices, and the whole-set → ordered Core selection translation.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Composer picker presentation")
struct ComposerPickerPresentationTests {
    @Test func slashTitleIsTheFixedCatalogLabel() {
        #expect(
            ComposerPickerPresentation.completionTitle(
                trigger: .slash,
                hostName: "MacBook Pro",
                anchor: .workspace
            ) == L10nKey.composerCompletionTitleSlash.string
        )
    }

    @Test func atTitleNamesTheHostAndAnchor() {
        let title = ComposerPickerPresentation.completionTitle(
            trigger: .at,
            hostName: "MacBook Pro",
            anchor: .workspace
        )

        #expect(title.contains("MacBook Pro"))
        #expect(title.contains(RemoteBrowserAnchor.workspace.title))
    }

    @Test func atTitleFallsBackToTheGenericHostLabel() {
        let title = ComposerPickerPresentation.completionTitle(
            trigger: .at,
            hostName: "",
            anchor: .home
        )

        #expect(title.contains(L10nKey.composerAttachHostFiles.string))
    }

    @Test func sectionTitlesCoverEveryItemKind() {
        #expect(
            ComposerPickerPresentation.sectionTitle(for: .command)
                == L10nKey.composerCompletionSectionCommand.string
        )
        #expect(
            ComposerPickerPresentation.sectionTitle(for: .skill)
                == L10nKey.composerCompletionSectionSkill.string
        )
        #expect(
            ComposerPickerPresentation.sectionTitle(for: .remoteFile)
                == L10nKey.composerCompletionSectionFile.string
        )
        #expect(
            ComposerPickerPresentation.sectionTitle(for: .remoteDirectory)
                == L10nKey.composerCompletionSectionFolder.string
        )
    }

    @Test func commandTitlesRenderTheLeadingSlash() {
        #expect(
            ComposerPickerPresentation.completionTitle(
                for: .command,
                title: "review",
                triggerName: "review"
            ) == "/review"
        )
        #expect(
            ComposerPickerPresentation.completionTitle(
                for: .skill,
                title: "/bug-patrol",
                triggerName: "bug-patrol"
            ) == "/bug-patrol"
        )
        #expect(
            ComposerPickerPresentation.completionTitle(
                for: .remoteFile,
                title: "notes.md",
                triggerName: ""
            ) == "notes.md"
        )
    }

    @Test func symbolsAndAccentsFollowThePhaseOneDesign() {
        #expect(ComposerPickerPresentation.symbolName(for: .command) == "command")
        #expect(ComposerPickerPresentation.symbolName(for: .skill) == "sparkles")
        #expect(ComposerPickerPresentation.symbolName(for: .remoteFile) == "doc.text")
        #expect(
            ComposerPickerPresentation.symbolName(for: .remoteDirectory) == "folder.fill"
        )
        #expect(!ComposerPickerPresentation.accentSymbol(for: .command))
        #expect(ComposerPickerPresentation.accentSymbol(for: .skill))
        #expect(!ComposerPickerPresentation.accentSymbol(for: .remoteFile))
        #expect(ComposerPickerPresentation.accentSymbol(for: .remoteDirectory))
    }

    @Test func clearingAMultiSelectionEmitsOneClearIntent() {
        let commands = ComposerPickerPresentation.selectionCommands(
            from: ["/a", "/b"],
            to: []
        )

        #expect(commands == .clear)
    }

    @Test func togglingEmitsOnlyTheChangedPaths() {
        let commands = ComposerPickerPresentation.selectionCommands(
            from: ["/a", "/b"],
            to: ["/b", "/c"]
        )

        #expect(commands == .toggle(paths: ["/c", "/a"]))
    }

    @Test func anUnchangedSelectionEmitsNothing() {
        let commands = ComposerPickerPresentation.selectionCommands(
            from: ["/a"],
            to: ["/a"]
        )

        #expect(commands == .toggle(paths: []))
    }

    @Test func appliedDirectoryOnlyExistsForSingleDirectoryMode() {
        let base = RemoteBrowserPresentation(
            hostId: "host",
            hostName: "MacBook Pro",
            mode: .singleDirectory,
            anchor: .workspace,
            currentPath: "/Users/me/work",
            breadcrumbs: RemoteBrowserPath.breadcrumbs(for: "/Users/me/work"),
            loadState: .loaded(),
            entries: [],
            selectedPaths: [],
            searchQuery: "",
            filter: .all,
            canCreateFolder: false
        )

        #expect(base.appliedDirectory == "/Users/me/work")
        #expect(base.isSingleDirectory)

        let multi = RemoteBrowserPresentation(
            hostId: base.hostId,
            hostName: base.hostName,
            mode: .multiSelectReference,
            anchor: base.anchor,
            currentPath: base.currentPath,
            breadcrumbs: base.breadcrumbs,
            loadState: base.loadState,
            entries: base.entries,
            selectedPaths: ["/Users/me/work/a.txt"],
            searchQuery: base.searchQuery,
            filter: base.filter,
            canCreateFolder: base.canCreateFolder
        )

        #expect(multi.appliedDirectory == nil)
    }

    @Test func offlineAndFooterCopyNameTheHost() {
        #expect(
            ComposerPickerPresentation.offlineMessage(hostName: "MacBook Pro")
                .contains("MacBook Pro")
        )
        #expect(
            ComposerPickerPresentation.footerActionTitle(hostName: "MacBook Pro")
                .contains("MacBook Pro")
        )
    }

    @Test func partialProviderFailuresLeadTheModelOptionsList() {
        #expect(
            ComposerModelOptionsPresentation.showsFailuresBeforeGroups(failureCount: 1),
            "the partial-provider warning and Reload must stay above the model groups and disclosure footer"
        )
        #expect(!ComposerModelOptionsPresentation.showsFailuresBeforeGroups(failureCount: 0))
    }
}

@Suite("Remote browser session seeding")
@MainActor
struct RemoteBrowserSessionSeedingTests {
    private func waitUntil(
        _ condition: @MainActor () -> Bool,
        timeout: Duration = .seconds(2)
    ) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if condition() { return true }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return condition()
    }

    private let draftCardPath = "/Users/me/whalerein/README.md"

    @Test("mention browse from the @ footer starts empty and leaves existing draft cards untouched")
    func mentionBrowseStartsEmptyAndKeepsDraftCards() async throws {
        let bridge = try AppStateBridge.scenario("picker.draft-mixed-attachments")
        let draftPaths = bridge.conversation?.draftRemoteRefs.map(\.fullPath) ?? []
        #expect(draftPaths == [draftCardPath], "scenario must carry an existing remote attachment card")

        // The @ completion footer's "Browse <Host>…" action.
        bridge.openRemoteBrowserForSession(mode: .multiSelectReference)
        let opened = await waitUntil {
            guard let presentation = bridge.remoteBrowserPresentation else { return false }
            return presentation.hostId == "host-local" && !presentation.entries.isEmpty
        }
        #expect(opened, "the remote browser must open and load the Host workspace")
        let presentation = try #require(bridge.remoteBrowserPresentation)

        #expect(presentation.selectedPaths.isEmpty, "mention browse must not seed existing attachment cards")
        #expect(
            bridge.conversation?.draftRemoteRefs.map(\.fullPath) == draftPaths,
            "opening mention browse must leave existing cards untouched"
        )
    }

    @Test("Host Files from + keeps existing draft cards preselected")
    func hostFilesSeedsDraftCards() async throws {
        let bridge = try AppStateBridge.scenario("picker.draft-mixed-attachments")
        let draftPaths = bridge.conversation?.draftRemoteRefs.map(\.fullPath) ?? []
        #expect(draftPaths == [draftCardPath])

        // The composer `+` → Host Files action.
        bridge.openRemoteBrowserForSession(
            mode: .multiSelectReference,
            seedFromDraftCards: true
        )
        let opened = await waitUntil {
            guard let presentation = bridge.remoteBrowserPresentation else { return false }
            return presentation.hostId == "host-local" && !presentation.entries.isEmpty
        }
        #expect(opened, "the remote browser must open and load the Host workspace")
        let presentation = try #require(bridge.remoteBrowserPresentation)

        #expect(presentation.selectedPaths == draftPaths.sorted(), "Host Files must keep existing cards selected")
        #expect(bridge.conversation?.draftRemoteRefs.map(\.fullPath) == draftPaths)
    }

    @Test("empty confirm is allowed only when the browser was seeded with draft cards")
    func emptyConfirmDerivesFromActualSeed() {
        let draftPaths = [draftCardPath]
        let hostFilesSeed = RemoteBrowserSeed.paths(
            draftRemotePaths: draftPaths,
            mode: .multiSelectReference,
            seedFromDraftCards: true
        )
        #expect(hostFilesSeed == draftPaths)
        #expect(RemoteBrowserSeed.allowsEmptyConfirm(seedPaths: hostFilesSeed))

        let mentionSeed = RemoteBrowserSeed.paths(
            draftRemotePaths: draftPaths,
            mode: .multiSelectReference,
            seedFromDraftCards: false
        )
        #expect(mentionSeed.isEmpty)
        #expect(!RemoteBrowserSeed.allowsEmptyConfirm(seedPaths: mentionSeed))

        // Single-directory browsing and a first-time Host Files open with no
        // cards never seed a replaceable selection.
        let directorySeed = RemoteBrowserSeed.paths(
            draftRemotePaths: draftPaths,
            mode: .singleDirectory,
            seedFromDraftCards: true
        )
        #expect(directorySeed.isEmpty)
        #expect(!RemoteBrowserSeed.allowsEmptyConfirm(seedPaths: directorySeed))
        let emptyHostFilesSeed = RemoteBrowserSeed.paths(
            draftRemotePaths: [],
            mode: .multiSelectReference,
            seedFromDraftCards: true
        )
        #expect(!RemoteBrowserSeed.allowsEmptyConfirm(seedPaths: emptyHostFilesSeed))
    }

    @Test("unsupported_capability maps to localized unsupported copy")
    func unsupportedCapabilityCodeIsLocalized() {
        let localized = AppStateBridge.localizedBrowserError("unsupported_capability")
        #expect(
            localized == AppStateBridge.localizedBrowserError("unsupported"),
            "the Core wire code for a Host without remote browsing must use the same copy as the short spelling"
        )
        #expect(localized == ErrorCode.unsupported.errorKey.string)
        #expect(localized != "unsupported_capability", "raw wire tokens must never reach the picker")
        // Transient probe failures keep their typed localized copy.
        #expect(AppStateBridge.localizedBrowserError("timeout") == ErrorCode.timeout.errorKey.string)
        #expect(AppStateBridge.localizedBrowserError("host_offline") == ErrorCode.hostOffline.errorKey.string)
        #expect(AppStateBridge.localizedBrowserError("unavailable") == ErrorCode.unavailable.errorKey.string)
    }
}

/// the remote-browser row's selection label, selected trait and hidden
/// decorative chevron are now a pure projection tested for every mode, entry
/// kind and selection state; the view only applies those values. The remaining
/// source guard only checks that the view consumes the projection (no exact
/// modifier ordering or branch-shape pinning).
@Suite("Remote browser row accessibility")
struct RemoteBrowserRowAccessibilityTests {
    private func appSource(_ relativePath: String) throws -> String {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("WhaleRein", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return try String(
                    contentsOf: candidate.appendingPathComponent(relativePath),
                    encoding: .utf8
                )
            }
            directory.deleteLastPathComponent()
        }
        Issue.record("app source root not found from #filePath")
        return ""
    }

    @Test("multi-select directory rows split selection from navigation and announce selected state")
    func multiSelectDirectoryRowProjection() {
        let selected = RemoteBrowserRowAccessibility(
            mode: .multiSelectReference,
            kind: .directory,
            name: "Notes",
            isSelected: true
        )
        #expect(selected.usesSeparateSelectionControl)
        #expect(
            selected.selectionLabel
                == String(format: L10nKey.remoteBrowserDeselect.string, "Notes")
        )
        #expect(selected.announcesSelected)
        #expect(selected.hidesDecorativeChevron)

        let unselected = RemoteBrowserRowAccessibility(
            mode: .multiSelectReference,
            kind: .directory,
            name: "Notes",
            isSelected: false
        )
        #expect(unselected.usesSeparateSelectionControl)
        #expect(
            unselected.selectionLabel
                == String(format: L10nKey.remoteBrowserSelectEntry.string, "Notes")
        )
        #expect(
            !unselected.announcesSelected,
            "an unselected directory must not expose the selected trait"
        )
        #expect(unselected.hidesDecorativeChevron)
    }

    @Test("multi-select file rows stay one control and announce the selected trait")
    func multiSelectFileRowProjection() {
        for kind in [RemoteEntryKind.file, .image] {
            let selected = RemoteBrowserRowAccessibility(
                mode: .multiSelectReference,
                kind: kind,
                name: "photo.png",
                isSelected: true
            )
            #expect(!selected.usesSeparateSelectionControl, "file rows keep one row button")
            #expect(selected.selectionLabel == nil, "file rows use their row content as the label")
            #expect(selected.announcesSelected)
            #expect(selected.hidesDecorativeChevron)

            let unselected = RemoteBrowserRowAccessibility(
                mode: .multiSelectReference,
                kind: kind,
                name: "photo.png",
                isSelected: false
            )
            #expect(!unselected.usesSeparateSelectionControl)
            #expect(unselected.selectionLabel == nil)
            #expect(!unselected.announcesSelected)
            #expect(unselected.hidesDecorativeChevron)
        }
    }

    @Test("single-directory rows never announce a selected trait or selection label")
    func singleDirectoryRowProjection() {
        for kind in [RemoteEntryKind.directory, .file, .image] {
            for isSelected in [true, false] {
                let row = RemoteBrowserRowAccessibility(
                    mode: .singleDirectory,
                    kind: kind,
                    name: "Notes",
                    isSelected: isSelected
                )
                #expect(!row.usesSeparateSelectionControl)
                #expect(row.selectionLabel == nil)
                #expect(!row.announcesSelected)
                #expect(row.hidesDecorativeChevron)
            }
        }
    }

    @Test("the row view applies the pure projection to its label, traits and chevron")
    func rowViewAppliesPureProjection() throws {
        let row = try appSource("Views/RemoteFileBrowserEntryRow.swift")
        #expect(row.contains("RemoteBrowserRowAccessibility("))
        #expect(row.contains(".accessibilityLabel(rowAccessibility.selectionLabel ?? entry.name)"))
        #expect(
            row.contains(
                ".accessibilityAddTraits(rowAccessibility.announcesSelected ? .isSelected : [])"
            )
        )
        #expect(row.contains(".accessibilityHidden(rowAccessibility.hidesDecorativeChevron)"))
    }
}

@Suite("Remote browser apply guard")
@MainActor
struct RemoteBrowserApplyGuardTests {
    @Test("a duplicate apply for the same opened browser cannot wipe just-applied draft refs")
    func repeatedApplyDoesNotWipeAppliedRefs() async throws {
        let bridge = try AppStateBridge.scenario("picker.remote-browser-workspace")
        let before = bridge.conversation?.draftRemoteRefs.map(\.fullPath) ?? []
        #expect(before.isEmpty, "precondition: the draft starts without remote attachment cards")

        await bridge.applyRemoteBrowserSelection()
        let applied = bridge.conversation?.draftRemoteRefs.map(\.fullPath) ?? []
        #expect(
            applied == ["/Users/me/whalerein/README.md"],
            "the first apply must commit the selected Host reference"
        )

        // A duplicate activation (double tap before the sheet dismisses) runs
        // ApplySelection again after Core closed the page for the first apply.
        await bridge.applyRemoteBrowserSelection()

        #expect(
            bridge.conversation?.draftRemoteRefs.map(\.fullPath) == applied,
            "a repeated apply must not replace the just-applied remote refs with an empty selection"
        )
    }

    @Test("a rapid second confirmation is ignored and only one apply is dispatched")
    func doubleConfirmDispatchesOneApply() async {
        let model = RemoteBrowserSheetModel()
        model.prepare(
            draftRemotePaths: ["/Users/me/whalerein/README.md"],
            mode: .multiSelectReference,
            seedFromDraftCards: true
        )
        let gate = ApplyGate()
        var applyCount = 0
        var dismissCount = 0
        let apply: @MainActor () async -> Void = {
            applyCount += 1
            await gate.wait()
        }
        let dismiss: @MainActor () -> Void = { dismissCount += 1 }

        model.confirm(apply: apply, dismiss: dismiss)
        #expect(await gate.waitUntilEntered(), "the first apply must reach the gate")
        #expect(model.isApplying)
        #expect(model.disablesConfirm, "the toolbar confirm must disable on the first tap")
        #expect(applyCount == 1)

        // The second activation arrives while the first apply is still in flight.
        model.confirm(apply: apply, dismiss: dismiss)
        for _ in 0..<20 { await Task.yield() }
        #expect(applyCount == 1, "a double tap must not dispatch a second ApplySelection")
        #expect(model.disablesConfirm)

        gate.release()
        #expect(await waitUntil({ dismissCount == 1 }), "the first confirmation must dismiss the sheet")
        for _ in 0..<20 { await Task.yield() }
        #expect(applyCount == 1)
        #expect(dismissCount == 1)
        #expect(!model.isApplying)
        #expect(model.disablesConfirm, "confirm stays disabled until the sheet is dismissed")
        #expect(!model.closesBrowserOnDisappear, "a confirmed sheet lets Core's apply own the browser close")
    }

    @Test("a cancel or offline-path decision resolves the sheet and blocks a later confirm apply")
    func resolvedSheetNeverAppliesAgain() async {
        let model = RemoteBrowserSheetModel()
        model.prepare(
            draftRemotePaths: ["/Users/me/whalerein/README.md"],
            mode: .multiSelectReference,
            seedFromDraftCards: true
        )
        var applyCount = 0
        var dismissCount = 0

        model.markResolved()
        #expect(!model.closesBrowserOnDisappear, "cancel/offline closes the browser itself, not onDisappear")
        #expect(model.disablesConfirm)

        model.confirm(
            apply: { applyCount += 1 },
            dismiss: { dismissCount += 1 }
        )
        for _ in 0..<20 { await Task.yield() }

        #expect(applyCount == 0, "a resolved sheet must not dispatch a late apply")
        #expect(dismissCount == 0)
        #expect(model.disablesConfirm)
    }

    @Test("interactive dismissal closes the browser and empty confirm still follows the actual seed")
    func emptyConfirmAndDismissalContract() {
        let model = RemoteBrowserSheetModel()
        #expect(model.closesBrowserOnDisappear, "a swipe-down dismissal must close the browser")
        #expect(!model.disablesConfirm, "the first tap must remain available")

        model.prepare(
            draftRemotePaths: ["/Users/me/whalerein/README.md"],
            mode: .multiSelectReference,
            seedFromDraftCards: true
        )
        #expect(model.allowsEmptyConfirm, "Host Files with existing cards allows clearing them all")

        model.prepare(
            draftRemotePaths: ["/Users/me/whalerein/README.md"],
            mode: .multiSelectReference,
            seedFromDraftCards: false
        )
        #expect(!model.allowsEmptyConfirm, "mention browse must not allow an empty replacement")

        model.prepare(
            draftRemotePaths: [],
            mode: .multiSelectReference,
            seedFromDraftCards: true
        )
        #expect(!model.allowsEmptyConfirm, "a first-time Host Files open has no cards to clear")

        model.prepare(
            draftRemotePaths: ["/Users/me/whalerein/README.md"],
            mode: .singleDirectory,
            seedFromDraftCards: true
        )
        #expect(!model.allowsEmptyConfirm, "single-directory browsing never replaces draft cards")
    }

    private func waitUntil(
        _ condition: @MainActor () -> Bool,
        timeout: Duration = .seconds(5)
    ) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if condition() { return true }
            try? await Task.sleep(for: .milliseconds(5))
        }
        return condition()
    }
}

/// One-shot async gate for the sheet confirmation re-entry test.
@MainActor
private final class ApplyGate {
    private var continuations: [CheckedContinuation<Void, Never>] = []
    private var released = false
    private(set) var entered = false

    func wait() async {
        entered = true
        if released { return }
        await withCheckedContinuation { continuation in
            continuations.append(continuation)
        }
    }

    func waitUntilEntered(timeout: Duration = .seconds(5)) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if entered { return true }
            await Task.yield()
        }
        return entered
    }

    func release() {
        released = true
        let waiting = continuations
        continuations = []
        for continuation in waiting {
            continuation.resume()
        }
    }
}
