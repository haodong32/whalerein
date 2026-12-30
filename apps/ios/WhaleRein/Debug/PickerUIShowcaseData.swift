#if DEBUG
// Deterministic mock Host filesystem, commands/skills catalog, and trigger
// matcher used exclusively by PickerUIShowcaseView while tuning UI feel.

import Foundation

enum PickerUIShowcaseData {
    static let hostName = "MacBook Pro"
    static let workspaceRoot = "/Users/haodong/workspace/whalerein"
    static let homeRoot = "/Users/haodong"
    static let recentRoot = "/Users/haodong/workspace/whalerein/apps/ios"

    static func defaultRemoteTree() -> [String: [RemoteBrowserEntry]] {
        [
            "/Users/haodong": [
                entry("workspace", "/Users/haodong/workspace", .directory),
                entry("Desktop", "/Users/haodong/Desktop", .directory),
                entry("Downloads", "/Users/haodong/Downloads", .directory),
            ],
            "/Users/haodong/Desktop": [
                entry("crash-screenshot.png", "/Users/haodong/Desktop/crash-screenshot.png", .image),
                entry("ui-reference.png", "/Users/haodong/Desktop/ui-reference.png", .image),
                entry("notes.md", "/Users/haodong/Desktop/notes.md", .file),
            ],
            "/Users/haodong/Downloads": [
                entry("trace-2026.log", "/Users/haodong/Downloads/trace-2026.log", .file),
            ],
            "/Users/haodong/workspace": [
                entry("whalerein", "/Users/haodong/workspace/whalerein", .directory),
                entry("docs-site", "/Users/haodong/workspace/docs-site", .directory),
                entry("sandbox-lab", "/Users/haodong/workspace/sandbox-lab", .directory),
            ],
            "/Users/haodong/workspace/docs-site": [
                entry("src", "/Users/haodong/workspace/docs-site/src", .directory),
                entry("package.json", "/Users/haodong/workspace/docs-site/package.json", .file),
            ],
            "/Users/haodong/workspace/whalerein": [
                entry("apps", "/Users/haodong/workspace/whalerein/apps", .directory),
                entry("crates", "/Users/haodong/workspace/whalerein/crates", .directory),
                entry("docs", "/Users/haodong/workspace/whalerein/docs", .directory),
                entry("AGENTS.md", "/Users/haodong/workspace/whalerein/AGENTS.md", .file),
            ],
            "/Users/haodong/workspace/whalerein/apps": [
                entry("ios", "/Users/haodong/workspace/whalerein/apps/ios", .directory),
                entry("cli", "/Users/haodong/workspace/whalerein/apps/cli", .directory),
            ],
            "/Users/haodong/workspace/whalerein/apps/ios": [
                entry("ComposerView.swift", "/Users/haodong/workspace/whalerein/apps/ios/ComposerView.swift", .file),
                entry("ComposerAttachAnchorView.swift", "/Users/haodong/workspace/whalerein/apps/ios/ComposerAttachAnchorView.swift", .file),
                entry("composer-golden.png", "/Users/haodong/workspace/whalerein/apps/ios/composer-golden.png", .image),
            ],
            "/Users/haodong/workspace/whalerein/crates": [
                entry("core", "/Users/haodong/workspace/whalerein/crates/core", .directory),
            ],
            "/Users/haodong/workspace/whalerein/crates/core": [
                entry("app_state", "/Users/haodong/workspace/whalerein/crates/core/app_state", .directory),
                entry("Cargo.toml", "/Users/haodong/workspace/whalerein/crates/core/Cargo.toml", .file),
            ],
            "/Users/haodong/workspace/whalerein/crates/core/app_state": [
                entry("action.rs", "/Users/haodong/workspace/whalerein/crates/core/app_state/action.rs", .file),
                entry("timeline.rs", "/Users/haodong/workspace/whalerein/crates/core/app_state/timeline.rs", .file),
            ],
            "/Users/haodong/workspace/whalerein/docs": [
                entry("architecture.md", "/Users/haodong/workspace/whalerein/docs/architecture.md", .file),
                entry("ios.md", "/Users/haodong/workspace/whalerein/docs/ios.md", .file),
            ],
        ]
    }

    static let slashCatalog: [ComposerCompletionItem] = [
        ComposerCompletionItem(id: "cmd:review", section: "Command", symbolName: "command", title: "/review", subtitle: "Review uncommitted changes in workspace"),
        ComposerCompletionItem(id: "cmd:plan", section: "Command", symbolName: "command", title: "/plan", subtitle: "Draft step-by-step plan before editing"),
        ComposerCompletionItem(id: "cmd:compact", section: "Command", symbolName: "command", title: "/compact", subtitle: "Compact current conversation context"),
        ComposerCompletionItem(id: "skill:bug-patrol", section: "Skill", symbolName: "sparkles", title: "/bug-patrol", subtitle: "Top-down user-journey bug sweep", accentSymbol: true),
        ComposerCompletionItem(id: "skill:whalerein-repo", section: "Skill", symbolName: "sparkles", title: "/whalerein-repo", subtitle: "Run repo build, lint, and test tasks", accentSymbol: true),
    ]

    static func relativePath(for fullPath: String) -> String {
        if fullPath == workspaceRoot { return "." }
        if fullPath.hasPrefix(workspaceRoot + "/") {
            return String(fullPath.dropFirst(workspaceRoot.count + 1))
        }
        return fullPath.replacingOccurrences(of: homeRoot, with: "~")
    }

    static func allEntries(
        under root: String,
        in tree: [String: [RemoteBrowserEntry]]
    ) -> [RemoteBrowserEntry] {
        tree.keys
            .filter { $0 == root || $0.hasPrefix(root + "/") }
            .sorted()
            .flatMap { tree[$0] ?? [] }
    }

    static func activeTrigger(in text: String) -> (trigger: ComposerCompletionTrigger, query: String, tokenRange: Range<String.Index>)? {
        if text.hasPrefix("/"), !text.contains(" "), !text.contains("\n") {
            let query = String(text.dropFirst())
            return (.slash, query, text.startIndex..<text.endIndex)
        }
        if let atIndex = text.lastIndex(of: "@") {
            let validBoundary = atIndex == text.startIndex || text[text.index(before: atIndex)].isWhitespace
            let afterAt = text[text.index(after: atIndex)...]
            if validBoundary, !afterAt.contains(where: { $0.isWhitespace }) {
                return (.at, String(afterAt), atIndex..<text.endIndex)
            }
        }
        return nil
    }

    private static func entry(_ name: String, _ path: String, _ kind: RemoteEntryKind) -> RemoteBrowserEntry {
        RemoteBrowserEntry(
            name: name,
            fullPath: path,
            relativePath: relativePath(for: path),
            kind: kind
        )
    }
}
#endif
