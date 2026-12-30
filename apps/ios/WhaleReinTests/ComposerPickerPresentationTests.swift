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
}
