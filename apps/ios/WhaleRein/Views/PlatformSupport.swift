// Small platform shims for controls whose SwiftUI/UIKit spelling is not
// available on every supported SDK. Each shim keeps the existing iOS behavior
// and degrades gracefully on Mac Catalyst instead of removing the feature.

import SwiftUI

#if canImport(UIKit)
import UIKit
#endif

#if canImport(AppKit) && !targetEnvironment(macCatalyst)
import AppKit
#endif

extension View {
    /// Inline navigation titles on iOS/iPadOS. The modifier is not available
    /// on Mac Catalyst, where the platform supplies its own window title bar.
    @ViewBuilder
    func inlineNavigationTitle() -> some View {
        #if targetEnvironment(macCatalyst)
        self
        #else
        self.navigationBarTitleDisplayMode(.inline)
        #endif
    }

    /// Large navigation titles on top-level iOS list screens.
    @ViewBuilder
    func largeNavigationTitle() -> some View {
        #if targetEnvironment(macCatalyst)
        self
        #else
        self.navigationBarTitleDisplayMode(.large)
        #endif
    }

    /// Native navigation subtitle on iOS 26+; falls back to a quiet floating
    /// capsule on earlier OS versions so we never stack a heavy bar under the
    /// Liquid Glass navigation chrome.
    ///
    /// On iOS 26+, `.navigationSubtitle` is always applied with `subtitle ?? ""`
    /// rather than branched in `@ViewBuilder` `if/else`: switching between two
    /// concrete `View` types tears down and recreates the entire wrapped view
    /// subtree (including `TranscriptCollectionView` and its scroll anchor)
    /// whenever the subtitle appears or disappears.
    @ViewBuilder
    func navigationSubtitleIfPresent(_ subtitle: String?) -> some View {
        #if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            self.navigationSubtitle(subtitle ?? "")
        } else {
            self.safeAreaInset(edge: .top, spacing: 0) {
                if let subtitle, !subtitle.isEmpty {
                    Text(verbatim: subtitle)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 5)
                        .background(.regularMaterial, in: Capsule())
                        .padding(.top, 4)
                        .accessibilityIdentifier("conversation.subtitle")
                }
            }
        }
        #else
        self.safeAreaInset(edge: .top, spacing: 0) {
            if let subtitle, !subtitle.isEmpty {
                Text(verbatim: subtitle)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 5)
                    .background(.regularMaterial, in: Capsule())
                    .padding(.top, 4)
                    .accessibilityIdentifier("conversation.subtitle")
            }
        }
        #endif
    }
}

/// Clipboard access used by invitation paste and code-block copy. Catalyst and
/// iOS use UIKit; a future plain-macOS target falls back to AppKit.
enum PlatformPasteboard {
    /// Whether the pasteboard holds anything. Checking the count does not
    /// display the iOS paste prompt; reading `string` does, so callers show a
    /// quick action from this flag and read the contents only on an explicit tap.
    static var hasStrings: Bool {
        #if canImport(UIKit)
        UIPasteboard.general.hasStrings
        #elseif canImport(AppKit)
        NSPasteboard.general.canReadObject(forClasses: [NSString.self], options: nil)
        #else
        false
        #endif
    }

    /// Whether the pasteboard holds an image. Like `hasStrings`, this probe does
    /// not raise the iOS paste banner; the image is read only on an explicit
    /// paste action.
    static var hasImages: Bool {
        #if canImport(UIKit)
        UIPasteboard.general.hasImages
        #else
        false
        #endif
    }

    #if canImport(UIKit)
    /// The clipboard image, read only from an explicit user paste action.
    static var image: UIImage? {
        UIPasteboard.general.image
    }
    #endif

    static var string: String? {
        #if canImport(UIKit)
        return UIPasteboard.general.string
        #elseif canImport(AppKit)
        return NSPasteboard.general.string(forType: .string)
        #else
        return nil
        #endif
    }

    static func setString(_ value: String) {
        #if canImport(UIKit)
        UIPasteboard.general.string = value
        #elseif canImport(AppKit)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(value, forType: .string)
        #endif
    }
}


extension View {
    /// iOS 26 Liquid Glass for floating controls and composer surfaces, with a
    /// native material fallback on the iOS 18 deployment target and Catalyst
    /// versions that predate the glass APIs.
    @ViewBuilder
    func liquidGlass<S: Shape>(in shape: S) -> some View {
#if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            self.glassEffect(.regular.interactive(), in: shape)
        } else {
            self.background(.regularMaterial, in: shape)
        }
#else
        self.background(.regularMaterial, in: shape)
#endif
    }

    /// Native glass button styles on iOS 26; bordered styles keep the same
    /// hierarchy on older systems.
    @ViewBuilder
    func glassButtonStyle(prominent: Bool = false, controlSize: ControlSize = .regular) -> some View {
#if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            if prominent {
                self.buttonStyle(.glassProminent).controlSize(controlSize)
            } else {
                self.buttonStyle(.glass).controlSize(controlSize)
            }
        } else {
            if prominent {
                self.buttonStyle(.borderedProminent).controlSize(controlSize)
            } else {
                self.buttonStyle(.bordered).controlSize(controlSize)
            }
        }
#else
        if prominent {
            self.buttonStyle(.borderedProminent).controlSize(controlSize)
        } else {
            self.buttonStyle(.bordered).controlSize(controlSize)
        }
#endif
    }
}
