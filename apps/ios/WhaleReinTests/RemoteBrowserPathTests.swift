// Remote browser path presentation: Core projects the breadcrumb trail, but the
// shell still resolves leaves and parents for chips, search subtitles and the
// permission-denied fallback. Both POSIX `/` and Windows `\` Host paths must
// behave identically.

import Testing
@testable import WhaleRein

@Suite("Remote browser path presentation")
struct RemoteBrowserPathTests {
    @Test func posixBreadcrumbsCarryCumulativePaths() {
        let breadcrumbs = RemoteBrowserPath.breadcrumbs(
            for: "/Users/haodong/workspace/whalerein"
        )

        #expect(breadcrumbs.map(\.name) == ["Users", "haodong", "workspace", "whalerein"])
        #expect(breadcrumbs.map(\.fullPath) == [
            "/Users",
            "/Users/haodong",
            "/Users/haodong/workspace",
            "/Users/haodong/workspace/whalerein",
        ])
        #expect(RemoteBrowserPath.displaySeparator(for: breadcrumbs) == "/")
    }

    @Test func windowsBreadcrumbsKeepTheDriveRootAndBackslashSeparator() {
        let breadcrumbs = RemoteBrowserPath.breadcrumbs(
            for: "C:\\Users\\haodong\\workspace"
        )

        #expect(breadcrumbs.map(\.name) == ["C:", "Users", "haodong", "workspace"])
        #expect(breadcrumbs.first?.fullPath == "C:\\")
        #expect(breadcrumbs.last?.fullPath == "C:\\Users\\haodong\\workspace")
        #expect(RemoteBrowserPath.displaySeparator(for: breadcrumbs) == "\\")
    }

    @Test func leafAndParentFollowTheHostSeparator() {
        #expect(
            RemoteBrowserPath.leafName(of: "/Users/haodong/notes.md") == "notes.md"
        )
        #expect(
            RemoteBrowserPath.parentPath(of: "/Users/haodong/notes.md")
                == "/Users/haodong"
        )
        #expect(
            RemoteBrowserPath.leafName(of: "C:\\Users\\haodong\\notes.md") == "notes.md"
        )
        #expect(
            RemoteBrowserPath.parentPath(of: "C:\\Users\\haodong\\notes.md")
                == "C:\\Users\\haodong"
        )
    }

    @Test func relativeDisplayPathsDoNotGainALeadingSeparator() {
        #expect(RemoteBrowserPath.leafName(of: "apps/ios/ComposerView.swift") == "ComposerView.swift")
        #expect(
            RemoteBrowserPath.parentPath(of: "apps/ios/ComposerView.swift")
                == "apps/ios",
            "workspace-relative draft chips must not render as absolute paths"
        )
        #expect(
            RemoteBrowserPath.breadcrumbs(for: "apps/ios").map(\.fullPath) == ["apps", "apps/ios"]
        )
    }

    @Test func rootHasNoParent() {
        #expect(RemoteBrowserPath.leafName(of: "/") == "/")
        #expect(RemoteBrowserPath.parentPath(of: "/") == nil)
        #expect(RemoteBrowserPath.parentPath(of: "C:\\") == nil)
    }

    @Test func emptyTrailFallsBackToPosixSeparator() {
        #expect(RemoteBrowserPath.displaySeparator(for: []) == "/")
    }

    @Test func breadcrumbIdentityUsesTheFullPath() {
        let breadcrumbs = RemoteBrowserPath.breadcrumbs(for: "/a/b")

        #expect(breadcrumbs.map(\.id) == ["/a", "/a/b"])
    }
}
