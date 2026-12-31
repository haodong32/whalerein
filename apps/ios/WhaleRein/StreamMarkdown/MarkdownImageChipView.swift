// Markdown image references render as compact, inert-by-default chips.
//
// The parser reports an image span as `alt` plus `url`; nothing is ever
// fetched. A remote `https://` reference becomes a tappable link chip that
// hands the URL to the host's link policy, while a local file reference (a Host
// path or `file://` URL) becomes an inert reference chip: the client cannot read
// a Host filesystem path, and silently issuing an external request would be a
// privacy and battery surprise.

import SwiftUI
import WhaleReinMobile

/// Where one Markdown image reference points.
enum MarkdownImageChipTarget: Equatable {
    /// A remote http(s) reference the host may open.
    case external(URL)
    /// A local path the client cannot read on its own.
    case localFile(String)
    /// A relative or scheme-less reference that resolves to nothing usable.
    case unresolved
}

/// One rendered image-reference chip.
struct MarkdownImageChip: Identifiable, Equatable {
    let id: Int
    let label: String
    let target: MarkdownImageChipTarget

    var isExternal: Bool {
        if case .external = target { return true }
        return false
    }
}

/// Pure decisions for image-reference chips, unit-testable without SwiftUI.
enum MarkdownImageChipPresentation {
    /// Chips for a paragraph made only of image references and blank
    /// separators. `nil` means the paragraph has other inline content and must
    /// stay a text run, where images keep their alt text.
    static func chips(
        for inlines: [MarkdownInlineSpan],
        copy: StreamMarkdownCopy
    ) -> [MarkdownImageChip]? {
        var chips: [MarkdownImageChip] = []
        for span in inlines {
            switch span.kind {
            case .image(let alt, let url):
                chips.append(
                    MarkdownImageChip(
                        id: chips.count,
                        label: label(alt: alt, url: url, copy: copy),
                        target: target(for: url)
                    )
                )
            case .softBreak, .hardBreak:
                continue
            case .text(let value):
                // An image-only paragraph may still carry whitespace runs.
                guard value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                    return nil
                }
            case .code, .math, .footnoteRef:
                return nil
            }
        }
        return chips.isEmpty ? nil : chips
    }

    /// Human label: the alt text, then a local filename, then localized copy.
    static func label(alt: String, url: String, copy: StreamMarkdownCopy) -> String {
        let trimmed = alt.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { return trimmed }
        switch target(for: url) {
        case .localFile(let name) where !name.isEmpty:
            return name
        case .external(let url):
            return url.host() ?? copy.image
        case .localFile, .unresolved:
            return copy.image
        }
    }

    /// Classify one image URL. Only http(s) is actionable from the transcript.
    static func target(for url: String) -> MarkdownImageChipTarget {
        let trimmed = url.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return .unresolved }
        if let parsed = URL(string: trimmed), let scheme = parsed.scheme?.lowercased() {
            switch scheme {
            case "http", "https":
                return .external(parsed)
            case "file":
                return .localFile(
                    parsed.lastPathComponent.isEmpty ? trimmed : parsed.lastPathComponent
                )
            default:
                return .unresolved
            }
        }
        if trimmed.hasPrefix("/") {
            return .localFile((trimmed as NSString).lastPathComponent)
        }
        return .unresolved
    }
}

/// Compact chip row for a paragraph that references images.
struct MarkdownImageChipRow: View {
    let chips: [MarkdownImageChip]
    let theme: StreamMarkdownTheme
    let onOpenLink: ((URL) -> Void)?

    @Environment(\.openURL) private var openURL

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(chips) { chip in
                chipView(chip)
            }
        }
        .accessibilityElement(children: .contain)
    }

    private func chipView(_ chip: MarkdownImageChip) -> some View {
        let openable: URL? = {
            if case .external(let url) = chip.target { return url }
            return nil
        }()
        return Button {
            guard let openable else { return }
            if let onOpenLink {
                onOpenLink(openable)
            } else {
                openURL(openable)
            }
        } label: {
            HStack(spacing: 7) {
                Image(systemName: symbol(for: chip))
                    .font(.caption)
                    .foregroundStyle(openable == nil ? theme.secondaryLabel : theme.linkColor)
                Text(verbatim: chip.label)
                    .font(theme.captionFont)
                    .foregroundStyle(openable == nil ? theme.label : theme.linkColor)
                    .lineLimit(1)
                    .truncationMode(.middle)
                if openable != nil {
                    Image(systemName: "arrow.up.forward.app")
                        .font(.caption2)
                        .foregroundStyle(theme.linkColor)
                }
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 6)
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color(.secondarySystemBackground))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .strokeBorder(Color(.separator).opacity(0.35), lineWidth: 0.5)
            )
        }
        .buttonStyle(.plain)
        .disabled(openable == nil)
        .accessibilityIdentifier("markdown.image.\(chip.id)")
        .accessibilityLabel(Text(chip.label))
        .accessibilityHint(Text(accessibilityHint(for: chip)))
    }

    private func symbol(for chip: MarkdownImageChip) -> String {
        switch chip.target {
        case .external: return "photo"
        case .localFile: return "doc"
        case .unresolved: return "photo"
        }
    }

    private func accessibilityHint(for chip: MarkdownImageChip) -> String {
        switch chip.target {
        case .external: return ""
        case .localFile: return chip.label
        case .unresolved: return chip.label
        }
    }
}
