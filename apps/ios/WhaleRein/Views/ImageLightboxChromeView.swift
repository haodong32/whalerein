// Lightbox chrome: page indicator, close control and the save/share/metadata bar.
//
// Split from the viewer so the screen file stays inside the 300-line view
// budget; the model owns every decision, this file only renders it.

import SwiftUI

struct ImageLightboxChromeView: View {
    let model: ImageLightboxModel
    let onClose: () -> Void
    let onOpenSettings: () -> Void

var body: some View {
    VStack(spacing: 0) {
        topBar
        Spacer(minLength: 0)
        bottomBar
    }
    .padding(.horizontal, 20)
    .padding(.top, 8)
    .padding(.bottom, 16)
}

private var topBar: some View {
    ZStack {
        Text(verbatim: model.pageLabel)
            .font(.footnote.monospacedDigit())
            .foregroundStyle(.white.opacity(0.85))
            .accessibilityIdentifier("imageLightbox.pageIndicator")
        HStack {
            Button {
                onClose()
            } label: {
                Image(systemName: "xmark")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 36, height: 36)
                    .background(.black.opacity(0.35), in: Circle())
                    .contentShape(Circle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(Text(verbatim: model.closeAccessibilityLabel))
            .accessibilityIdentifier("imageLightbox.close")
            Spacer(minLength: 0)
        }
    }
}

private var bottomBar: some View {
    VStack(alignment: .leading, spacing: 10) {
        if let status = model.saveStatusMessage {
            Text(verbatim: status)
                .font(.caption)
                .foregroundStyle(model.saveState == .saved ? Color.green : Color.orange)
                .accessibilityIdentifier("imageLightbox.saveStatus")
        }
        if model.saveState == .permissionDenied {
            Button {
                onOpenSettings()
            } label: {
                Text(verbatim: model.openSettingsLabel)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.white)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 7)
                    .background(.white.opacity(0.16), in: Capsule())
                    .contentShape(Capsule())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("imageLightbox.openSettings")
        }
        HStack(alignment: .center, spacing: 16) {
            metadata
            Spacer(minLength: 0)
            saveControl
            shareControl
        }
    }
    .frame(maxWidth: .infinity, alignment: .leading)
    .padding(14)
    .background(
        .black.opacity(0.35),
        in: RoundedRectangle(cornerRadius: 16, style: .continuous)
    )
}

private var metadata: some View {
    VStack(alignment: .leading, spacing: 2) {
        ForEach(Array(model.metadataLines().enumerated()), id: \.offset) { entry in
            Text(verbatim: entry.element)
                .font(entry.offset == 0 ? .caption.weight(.medium) : .caption2)
                .foregroundStyle(.white.opacity(entry.offset == 0 ? 0.9 : 0.6))
                .lineLimit(1)
                .truncationMode(.middle)
        }
    }
    .accessibilityElement(children: .combine)
    .accessibilityIdentifier("imageLightbox.metadata")
}

@ViewBuilder
private var saveControl: some View {
    if model.isSaving {
        ProgressView()
            .tint(.white)
            .frame(width: 38, height: 38)
            .accessibilityLabel(Text(verbatim: L10n.conversationImageLightboxSaving.string))
            .accessibilityIdentifier("imageLightbox.saving")
    } else if model.canSave {
        Button {
            Task { await model.save() }
        } label: {
            controlIcon(saveSymbol)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(verbatim: model.saveAccessibilityLabel))
        .accessibilityIdentifier("imageLightbox.save")
    }
}

@ViewBuilder
private var shareControl: some View {
    if !model.shareItems.isEmpty {
        ShareLink(items: model.shareItems) {
            controlIcon("square.and.arrow.up")
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(verbatim: model.shareAccessibilityLabel))
        .accessibilityIdentifier("imageLightbox.share")
    }
}

private func controlIcon(_ symbol: String) -> some View {
    Image(systemName: symbol)
        .font(.system(size: 16, weight: .medium))
        .foregroundStyle(.white)
        .frame(width: 38, height: 38)
        .background(.white.opacity(0.16), in: Circle())
        .contentShape(Circle())
}

private var saveSymbol: String {
    switch model.saveState {
    case .saved:
        return "checkmark"
    case .failed, .permissionDenied:
        return "exclamationmark.triangle"
    case .idle, .saving:
        return "square.and.arrow.down"
    }
}
}
