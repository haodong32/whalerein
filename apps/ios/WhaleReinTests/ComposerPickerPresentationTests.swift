// Presentation mapping for the composer picker: localized titles, symbol and
// section choices, and the whole-set → ordered Core selection translation.

import Testing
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
}
