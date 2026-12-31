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
        thumbnailPath: String?,
        stagingPath: String?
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
        case let .localUpload(id, _, _, _, _, _), let .remoteRef(id, _, _, _, _):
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
    /// The browser page exists but its first read has not started yet.
    case idle
    case loading
    case loaded(truncatedTotal: Int? = nil)
    case offline(message: String)
    case permissionDenied(message: String)
    /// The Host answered with a typed failure (for example an unsupported remote
    /// filesystem capability). The browser still offers manual path entry.
    case failed(message: String)
}

enum RemoteBrowserAnchor: String, CaseIterable, Equatable, Hashable {
    case workspace
    case home
    case recent

    var titleKey: L10nKey {
        switch self {
        case .workspace: .remoteBrowserAnchorWorkspace
        case .home: .remoteBrowserAnchorHome
        case .recent: .remoteBrowserAnchorRecent
        }
    }

    var title: String { titleKey.string }
}

enum RemoteBrowserFilter: String, CaseIterable, Equatable, Hashable {
    case all
    case images
    case directories

    var titleKey: L10nKey {
        switch self {
        case .all: .remoteBrowserFilterAll
        case .images: .remoteBrowserFilterImages
        case .directories: .remoteBrowserFilterDirectories
        }
    }

    var title: String { titleKey.string }

    var next: RemoteBrowserFilter {
        switch self {
        case .all: .images
        case .images: .directories
        case .directories: .all
        }
    }
}

/// One segment of Core's projected breadcrumb trail. Core derives the trail
/// from the Host's canonical path, so Windows drive letters and `\` separators
/// render exactly like POSIX `/` without the shell ever splitting the path.
struct RemoteBrowserBreadcrumb: Identifiable, Equatable, Hashable, Sendable {
    let name: String
    let fullPath: String

    var id: String { fullPath }
}

/// Path presentation helpers shared by the browser, the selected pill strip and
/// the draft tray. They accept both POSIX `/` and Windows `\` separators; the
/// authoritative trail still comes from Core.
enum RemoteBrowserPath {
    /// Last segment of a Host path; the separator style is detected from the
    /// path itself. An empty path is its own display leaf.
    static func leafName(of path: String) -> String {
        let components = segments(of: path)
        return components.last?.name ?? path
    }

    /// Directory holding the final segment, or nil when the path has no parent.
    static func parentPath(of path: String) -> String? {
        let breadcrumbs = breadcrumbs(for: path)
        guard breadcrumbs.count >= 2 else { return nil }
        return breadcrumbs[breadcrumbs.count - 2].fullPath
    }

    /// Separator rendered between breadcrumb segments for a Host path.
    static func displaySeparator(for breadcrumbs: [RemoteBrowserBreadcrumb]) -> String {
        guard let first = breadcrumbs.first else { return "/" }
        return first.fullPath.contains("\\") && !first.fullPath.contains("/") ? "\\" : "/"
    }

    /// Best-effort trail used by the Debug showcase and snapshot fixtures. The
    /// production browser always renders Core's projected `breadcrumbs`.
    static func breadcrumbs(for path: String) -> [RemoteBrowserBreadcrumb] {
        segments(of: path).map { segment in
            RemoteBrowserBreadcrumb(name: segment.name, fullPath: segment.fullPath)
        }
    }

    private struct Segment {
        let name: String
        let fullPath: String
    }

    private static func segments(of path: String) -> [Segment] {
        let trimmed = path.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return [] }
        let windowsStyle = trimmed.contains("\\") || trimmed.contains(":")
        let relativePosix = !windowsStyle && !trimmed.hasPrefix("/")
        let separator: Character = windowsStyle ? "\\" : "/"
        let rawParts = trimmed.split(separator: separator, omittingEmptySubsequences: true)
        guard !rawParts.isEmpty else {
            return [Segment(name: String(separator), fullPath: String(separator))]
        }
        var result: [Segment] = []
        if windowsStyle, let first = rawParts.first, first.hasSuffix(":") {
            result.append(Segment(name: String(first), fullPath: String(first) + String(separator)))
            for part in rawParts.dropFirst() {
                let parent = result[result.count - 1].fullPath
                let fullPath = parent.hasSuffix(String(separator))
                    ? parent + part
                    : parent + String(separator) + part
                result.append(Segment(name: String(part), fullPath: fullPath))
            }
            return result
        }
        for part in rawParts {
            let parent = result.last?.fullPath ?? (windowsStyle || relativePosix ? "" : "/")
            let fullPath: String
            if parent.isEmpty {
                fullPath = String(part)
            } else if parent.hasSuffix(String(separator)) {
                fullPath = parent + part
            } else {
                fullPath = parent + String(separator) + part
            }
            result.append(Segment(name: String(part), fullPath: fullPath))
        }
        return result
    }
}

struct RemoteBrowserEntry: Identifiable, Equatable, Hashable {
    let id: String
    let name: String
    let fullPath: String
    let relativePath: String
    let kind: RemoteEntryKind
    let isHidden: Bool
    let sizeBytes: UInt64

    init(
        name: String,
        fullPath: String,
        relativePath: String,
        kind: RemoteEntryKind,
        isHidden: Bool = false,
        sizeBytes: UInt64 = 0
    ) {
        self.id = fullPath
        self.name = name
        self.fullPath = fullPath
        self.relativePath = relativePath
        self.kind = kind
        self.isHidden = isHidden
        self.sizeBytes = sizeBytes
    }
}
