// Unified trigger completion popup shared by `/` (Commands & Skills) and `@`
// (Remote Workspace Files & Directories). Renders above the composer without
// dismissing the keyboard.

import SwiftUI

struct ComposerCompletionPopupView: View {
    let trigger: ComposerCompletionTrigger
    let title: String
    let query: String
    var status: ComposerCompletionStatusPresentation = .ready
    let items: [ComposerCompletionItem]
    let offlineMessage: String?
    let footerActionTitle: String?
    let onSelect: (ComposerCompletionItem) -> Void
    let onFooterAction: (() -> Void)?
    let onDismiss: () -> Void

    /// The trigger badge is a colored square around the scaled caption2 glyph.
    /// Scale the frame and corner radius with the same text style so the glyph
    /// never outgrows its background at accessibility sizes.
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    @ScaledMetric(relativeTo: .caption2) private var triggerBadgeSize: CGFloat = 17
    @ScaledMetric(relativeTo: .caption2) private var triggerBadgeCornerRadius: CGFloat = 5

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            content
            if let footerActionTitle, let onFooterAction, offlineMessage == nil {
                Divider()
                footer(title: footerActionTitle, action: onFooterAction)
            }
        }
        .liquidGlass(in: RoundedRectangle(cornerRadius: 20, style: .continuous))
        .accessibilityIdentifier("composer.completion.popup")
    }

    private var header: some View {
        HStack(spacing: 6) {
            Text(verbatim: trigger.rawValue)
                .font(.caption2.weight(.bold).monospaced())
                .foregroundStyle(Color.accentColor)
                .frame(width: triggerBadgeSize, height: triggerBadgeSize)
                .background(
                    Color.accentColor.opacity(0.14),
                    in: RoundedRectangle(cornerRadius: triggerBadgeCornerRadius, style: .continuous)
                )
                .accessibilityHidden(true)

            Text(verbatim: title)
                .font(.footnote.weight(.semibold))
                .foregroundStyle(.secondary)
                .lineLimit(dynamicTypeSize.isAccessibilitySize ? 2 : 1)

            if status.isLoading && !items.isEmpty {
                ProgressView()
                    .controlSize(.mini)
            }

            Spacer(minLength: 8)

            Button(L10n.commonDone.key, action: onDismiss)
                .font(.footnote.weight(.medium))
                .foregroundStyle(.secondary)
                .buttonStyle(.plain)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
    }

    @ViewBuilder
    private var content: some View {
        if let offlineMessage {
            HStack(spacing: 8) {
                Image(systemName: "wifi.slash")
                    .foregroundStyle(.red)
                Text(verbatim: offlineMessage)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 0)
            }
            .padding(14)
        } else if status.isLoading && items.isEmpty {
            HStack(spacing: 8) {
                ProgressView()
                    .controlSize(.small)
                Text(L10n.commonLoading.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 0)
            }
            .padding(14)
        } else if items.isEmpty {
            HStack {
                Text(verbatim: query.isEmpty
                    ? L10nKey.composerCompletionNoMatches.string
                    : String(
                        format: L10nKey.composerCompletionNoMatchesQuery.string,
                        query
                    )
                )
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 0)
            }
            .padding(14)
        } else {
            ViewThatFits(in: .vertical) {
                rowsStack
                ScrollView {
                    rowsStack
                }
                .frame(maxHeight: 216)
            }
        }
    }

    private var rowsStack: some View {
        LazyVStack(spacing: 0) {
            ForEach(Array(items.enumerated()), id: \.element.id) { index, item in
                row(item)
                if index < items.count - 1 {
                    Divider().padding(.leading, 46)
                }
            }
        }
    }

    private func row(_ item: ComposerCompletionItem) -> some View {
        Button {
            onSelect(item)
        } label: {
            HStack(spacing: 10) {
                Image(systemName: item.symbolName)
                    .font(.system(size: 14, weight: .medium))
                    .foregroundStyle(item.accentSymbol ? Color.accentColor : Color.secondary)
                    .frame(width: 24)
                    .accessibilityHidden(true)

                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: item.title)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                    Text(verbatim: item.subtitle)
                        .font(trigger == .at ? .caption.monospaced() : .caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(trigger == .at ? .middle : .tail)
                }

                Spacer(minLength: 8)

                HStack(spacing: 4) {
                    Text(verbatim: item.section)
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 3)
                        .background(Color(.tertiarySystemFill), in: Capsule())

                    if trigger == .at, item.symbolName == "folder.fill" {
                        Image(systemName: "chevron.right")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.tertiary)
                            .accessibilityHidden(true)
                    }
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)
            .contentShape(Rectangle())
        }
        .buttonStyle(CompletionRowButtonStyle())
    }

    private func footer(title: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 6) {
                Image(systemName: "folder")
                    .font(.caption.weight(.semibold))
                Text(verbatim: title)
                    .font(.caption.weight(.semibold))
                Spacer(minLength: 4)
                Image(systemName: "chevron.right")
                    .font(.caption2.weight(.bold))
            }
            .foregroundStyle(Color.accentColor)
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .contentShape(Rectangle())
        }
        .buttonStyle(CompletionRowButtonStyle())
    }
}

private struct CompletionRowButtonStyle: ButtonStyle {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .background(configuration.isPressed ? Color(.quaternarySystemFill) : Color.clear)
            .animation(reduceMotion ? nil : .easeOut(duration: 0.12), value: configuration.isPressed)
    }
}
