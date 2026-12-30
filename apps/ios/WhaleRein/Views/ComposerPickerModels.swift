// Pure display value types for the Composer attachment picker, unified / and @
// completion popup, draft tray, and remote file/directory browser views.
// Views consume these values directly; Core will project into them once wired.

import Foundation

enum ComposerLocalUploadKind: Equatable, Hashable {
    case photo
    case camera
    case file

    var symbolName: String {
        switch self {
        case .photo: "photo"
        case .camera: "camera"
        case .file: "doc"
        }
    }
}

enum RemoteEntryKind: Equatable, Hashable {
    case directory
    case file
    case image

    var symbolName: String {
        switch self {
        case .directory: "folder.fill"
        case .file: "doc.text"
        case .image: "photo"
        }
    }
}

enum ComposerDraftItem: Identifiable, Equatable, Hashable {
    case localUpload(
        id: String,
        name: String,
        sizeText: String,
        kind: ComposerLocalUploadKind,
        thumbnailPath: String? = nil
    )
    case remoteRef(
        id: String,
        hostName: String,
        displayPath: String,
        fullPath: String,
        kind: RemoteEntryKind
    )

    var id: String {
        switch self {
        case let .localUpload(id, _, _, _, _), let .remoteRef(id, _, _, _, _):
            return id
        }
    }
}

enum ComposerCompletionTrigger: String, Equatable, Hashable {
    case slash = "/"
    case at = "@"
}

struct ComposerCompletionItem: Identifiable, Equatable, Hashable {
    let id: String
    let section: String
    let symbolName: String
    let title: String
    let subtitle: String
    let accentSymbol: Bool

    init(
        id: String,
        section: String,
        symbolName: String,
        title: String,
        subtitle: String,
        accentSymbol: Bool = false
    ) {
        self.id = id
        self.section = section
        self.symbolName = symbolName
        self.title = title
        self.subtitle = subtitle
        self.accentSymbol = accentSymbol
    }
}

enum RemoteBrowserMode: Equatable, Hashable {
    case multiSelectReference
    case singleDirectory
}

enum RemoteBrowserLoadState: Equatable, Hashable {
    case loading
    case loaded(truncatedTotal: Int? = nil)
    case offline(message: String)
    case permissionDenied(message: String)
}

enum RemoteBrowserAnchor: String, CaseIterable, Equatable, Hashable {
    case workspace
    case home
    case recent

    var title: String {
        switch self {
        case .workspace: "Workspace"
        case .home: "Home"
        case .recent: "Recent"
        }
    }
}

enum RemoteBrowserFilter: String, CaseIterable, Equatable, Hashable {
    case all
    case images
    case directories

    var title: String {
        switch self {
        case .all: "All"
        case .images: "Images"
        case .directories: "Folders"
        }
    }

    var next: RemoteBrowserFilter {
        switch self {
        case .all: .images
        case .images: .directories
        case .directories: .all
        }
    }
}

struct RemoteBrowserEntry: Identifiable, Equatable, Hashable {
    let id: String
    let name: String
    let fullPath: String
    let relativePath: String
    let kind: RemoteEntryKind
    let isHidden: Bool

    init(
        name: String,
        fullPath: String,
        relativePath: String,
        kind: RemoteEntryKind,
        isHidden: Bool = false
    ) {
        self.id = fullPath
        self.name = name
        self.fullPath = fullPath
        self.relativePath = relativePath
        self.kind = kind
        self.isHidden = isHidden
    }
}
