// Horizontally scrollable draft tray distinguishing local phone uploads
// (thumbnail/icon + byte size) from remote Host path references (Host icon +
// filename + parent folder). Tapping a chip opens a pre-send preview.

import SwiftUI
import UIKit

struct ComposerDraftTrayView: View {
    let items: [ComposerDraftItem]
    var isStaging: Bool = false
    let onPreview: (ComposerDraftItem) -> Void
    let onRemove: (String) -> Void

    @ScaledMetric(relativeTo: .caption) private var localTitleMaxWidth: CGFloat = 112
    @ScaledMetric(relativeTo: .caption) private var remoteTitleMaxWidth: CGFloat = 144

    init(
        items: [ComposerDraftItem],
        isStaging: Bool = false,
        onPreview: @escaping (ComposerDraftItem) -> Void = { _ in },
        onRemove: @escaping (String) -> Void
    ) {
        self.items = items
        self.isStaging = isStaging
        self.onPreview = onPreview
        self.onRemove = onRemove
    }

    var body: some View {
        if !items.isEmpty || isStaging {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    ForEach(items) { item in
                        itemChip(item)
                    }
                    if isStaging {
                        stagingChip
                    }
                }
                .padding(.horizontal, 4)
                .padding(.vertical, 2)
            }
            .accessibilityIdentifier("composer.draftTray")
        }
    }

    private var stagingChip: some View {
        HStack(spacing: 8) {
            ProgressView()
                .controlSize(.small)
            Text(L10n.commonLoading.key)
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .accessibilityIdentifier("composer.draftTray.staging")
    }

    @ViewBuilder
    private func itemChip(_ item: ComposerDraftItem) -> some View {
        switch item {
        case let .localUpload(id, name, sizeText, kind, thumbnailPath, stagingPath):
            let resolvedThumbnail = thumbnailPath ?? (kind != .file ? stagingPath : nil)
            HStack(spacing: 6) {
                Button {
                    onPreview(item)
                } label: {
                    HStack(spacing: 8) {
                        localThumbnail(path: resolvedThumbnail, kind: kind)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(verbatim: name)
                                .font(.caption.weight(.medium))
                                .foregroundStyle(.primary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                                .frame(maxWidth: localTitleMaxWidth, alignment: .leading)
                            Text(verbatim: String(
                                format: L10nKey.composerDraftLocalSubtitle.string,
                                UIDevice.current.localizedModel,
                                sizeText
                            ))
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityHint(L10nKey.composerDraftPreviewAttachment.string)

                removeButton(id: id, label: String(
                    format: L10nKey.composerDraftRemove.string,
                    name
                ))
            }
            .padding(.leading, 8)
            .padding(.trailing, 6)
            .padding(.vertical, 6)
            .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 14, style: .continuous))

        case let .remoteRef(id, hostName, displayPath, _, kind):
            let leafName = RemoteBrowserPath.leafName(of: displayPath)
            let parentDir = RemoteBrowserPath.parentPath(of: displayPath) ?? ""
            let subtitle = parentDir.isEmpty ? hostName : "\(hostName) · \(parentDir)"
            HStack(spacing: 6) {
                Button {
                    onPreview(item)
                } label: {
                    HStack(spacing: 8) {
                        Image(systemName: kind == .directory ? "folder.fill" : "laptopcomputer")
                            .font(.system(size: 14, weight: .medium))
                            .foregroundStyle(Color.accentColor)
                            .frame(width: 28, height: 28)
                            .background(Color.accentColor.opacity(0.14), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            .accessibilityHidden(true)

                        VStack(alignment: .leading, spacing: 1) {
                            Text(verbatim: leafName)
                                .font(.caption.weight(.medium))
                                .foregroundStyle(.primary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                                .frame(maxWidth: remoteTitleMaxWidth, alignment: .leading)
                            Text(verbatim: subtitle)
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                                .frame(maxWidth: remoteTitleMaxWidth, alignment: .leading)
                        }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityHint(L10nKey.composerDraftPreviewRemote.string)

                removeButton(id: id, label: String(
                    format: L10nKey.composerDraftRemove.string,
                    leafName
                ))
            }
            .padding(.leading, 8)
            .padding(.trailing, 6)
            .padding(.vertical, 6)
            .background(Color.accentColor.opacity(0.10), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        }
    }

    @ViewBuilder
    private func localThumbnail(path: String?, kind: ComposerLocalUploadKind) -> some View {
        if let path, !path.isEmpty {
            AttachmentThumbnail(url: URL(fileURLWithPath: path), pointSize: 28, cornerRadius: 8)
        } else {
            Image(systemName: kind.symbolName)
                .font(.system(size: 14, weight: .medium))
                .foregroundStyle(.primary)
                .frame(width: 28, height: 28)
                .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .accessibilityHidden(true)
        }
    }

    private func removeButton(id: String, label: String) -> some View {
        Button {
            onRemove(id)
        } label: {
            Image(systemName: "xmark")
                .font(.system(size: 10, weight: .bold))
                .foregroundStyle(.secondary)
                .frame(width: 24, height: 24)
                .background(Color(.tertiarySystemFill), in: Circle())
                .frame(width: 36, height: 36)
                .contentShape(Rectangle())
                .padding(-6)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
    }
}
