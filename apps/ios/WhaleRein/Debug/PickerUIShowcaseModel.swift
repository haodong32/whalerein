#if DEBUG
// Debug-only observable state driving PickerUIShowcaseView so the view itself
// stays compact and strictly under the 300-line view budget.

import Observation
import PhotosUI
import SwiftUI

struct ShowcaseChatMessage: Identifiable {
    let id = UUID()
    let text: String
    let items: [ComposerDraftItem]
    let isUser: Bool
}

@MainActor
@Observable
final class PickerUIShowcaseModel {
    var isHostOnline = true
    var hasClipboardImage = true
    var isAttachExpanded = false
    var draftText = ""
    var activeSkill: String?
    var draftItems: [ComposerDraftItem] = []
    var previewingItem: ComposerDraftItem?
    var sentMessages: [ShowcaseChatMessage] = [
        ShowcaseChatMessage(
            text: "Tap + to test Host Files, Paste Image, Photos, or Local Files, or type / or @ in the composer.",
            items: [],
            isUser: false
        ),
    ]

    var remoteTree = PickerUIShowcaseData.defaultRemoteTree()
    var browserPath = PickerUIShowcaseData.workspaceRoot
    var browserAnchor: RemoteBrowserAnchor = .workspace
    var browserSearch = ""
    var browserFilter: RemoteBrowserFilter = .all
    var browserSelectedPaths: Set<String> = []
    var createSessionCwd = PickerUIShowcaseData.workspaceRoot

    var activeCompletion: (trigger: ComposerCompletionTrigger, query: String, tokenRange: Range<String.Index>)? {
        PickerUIShowcaseData.activeTrigger(in: draftText)
    }

    var completionItems: [ComposerCompletionItem] {
        guard let active = activeCompletion else { return [] }
        let q = active.query.lowercased()
        switch active.trigger {
        case .slash:
            return PickerUIShowcaseData.slashCatalog.filter {
                q.isEmpty || $0.title.lowercased().contains(q) || $0.subtitle.lowercased().contains(q)
            }
        case .at:
            guard isHostOnline else { return [] }
            return PickerUIShowcaseData.allEntries(under: PickerUIShowcaseData.workspaceRoot, in: remoteTree)
                .filter { q.isEmpty || $0.relativePath.lowercased().contains(q) }
                .prefix(8)
                .map {
                    ComposerCompletionItem(
                        id: $0.fullPath,
                        section: $0.kind == .directory ? "Folder" : "File",
                        symbolName: $0.kind.symbolName,
                        title: $0.name,
                        subtitle: $0.relativePath,
                        accentSymbol: $0.kind == .directory
                    )
                }
        }
    }

    var visibleBrowserEntries: [RemoteBrowserEntry] {
        let q = browserSearch.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let base = q.isEmpty
            ? (remoteTree[browserPath] ?? [])
            : PickerUIShowcaseData.allEntries(under: browserPath, in: remoteTree)
                .filter { $0.name.lowercased().contains(q) || $0.relativePath.lowercased().contains(q) }
        return base.filter { entry in
            switch browserFilter {
            case .all: true
            case .images: entry.kind == .image
            case .directories: entry.kind == .directory
            }
        }
    }

    var canSend: Bool {
        !draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !draftItems.isEmpty || activeSkill != nil
    }

    func prepareRemoteBrowser() {
        browserSelectedPaths = Set(draftItems.compactMap {
            if case let .remoteRef(_, _, _, fullPath, _) = $0 { return fullPath }
            return nil
        })
    }

    func jumpBrowserAnchor(_ anchor: RemoteBrowserAnchor) {
        browserAnchor = anchor
        switch anchor {
        case .workspace: browserPath = PickerUIShowcaseData.workspaceRoot
        case .home: browserPath = PickerUIShowcaseData.homeRoot
        case .recent: browserPath = PickerUIShowcaseData.recentRoot
        }
    }

    func applyRemoteSelection() {
        draftItems.removeAll { if case .remoteRef = $0 { return true }; return false }
        let all = PickerUIShowcaseData.allEntries(under: PickerUIShowcaseData.homeRoot, in: remoteTree)
        for path in browserSelectedPaths.sorted() {
            let entry = all.first { $0.fullPath == path }
            draftItems.append(.remoteRef(
                id: "ref-\(path)",
                hostName: PickerUIShowcaseData.hostName,
                displayPath: PickerUIShowcaseData.relativePath(for: path),
                fullPath: path,
                kind: entry?.kind ?? .file
            ))
        }
    }

    func addPhotoItems(_ items: [PhotosPickerItem]) {
        for (index, item) in items.enumerated() {
            let id = "photo-\(UUID().uuidString)"
            let name = item.itemIdentifier.map { "Photo_\($0.prefix(6)).jpg" } ?? "Photo_\(index + 1).jpg"
            draftItems.append(.localUpload(id: id, name: name, sizeText: "1.4 MB", kind: .photo, thumbnailPath: nil, stagingPath: nil))
        }
    }

    func addPastedImage() {
        draftItems.append(.localUpload(
            id: "paste-\(UUID().uuidString)",
            name: "Screenshot_\(Int.random(in: 1000...9999)).png",
            sizeText: "1.1 MB",
            kind: .photo,
            thumbnailPath: nil,
            stagingPath: nil
        ))
    }

    func addCameraMock() {
        draftItems.append(.localUpload(
            id: "cam-\(UUID().uuidString)",
            name: "Camera_\(Int.random(in: 1000...9999)).jpg",
            sizeText: "2.3 MB",
            kind: .camera,
            thumbnailPath: nil,
            stagingPath: nil
        ))
    }

    func addLocalFileURLs(_ urls: [URL]) {
        for url in urls {
            draftItems.append(.localUpload(
                id: "file-\(UUID().uuidString)",
                name: url.lastPathComponent,
                sizeText: "Local",
                kind: .file,
                thumbnailPath: nil,
                stagingPath: nil
            ))
        }
    }

    /// Replaces the `@query` token with the short display name (so mid-sentence
    /// phrasing stays intact) while attaching a structured RemoteFileRef pill.
    func applyCompletion(_ item: ComposerCompletionItem, range: Range<String.Index>, trigger: ComposerCompletionTrigger) {
        if trigger == .slash {
            draftText.replaceSubrange(range, with: "\(item.title) ")
            activeSkill = nil
        } else {
            draftText.replaceSubrange(range, with: "\(item.title) ")
            if !draftItems.contains(where: { $0.id == "ref-\(item.id)" }) {
                draftItems.append(.remoteRef(
                    id: "ref-\(item.id)",
                    hostName: PickerUIShowcaseData.hostName,
                    displayPath: item.subtitle,
                    fullPath: item.id,
                    kind: item.section == "Folder" ? .directory : .file
                ))
            }
        }
    }

    func sendMessage() {
        let prefix = activeSkill.map { "\($0) " } ?? ""
        let trimmed = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        sentMessages.append(ShowcaseChatMessage(text: prefix + trimmed, items: draftItems, isUser: true))
        draftText = ""
        draftItems = []
        activeSkill = nil
    }
}
#endif
