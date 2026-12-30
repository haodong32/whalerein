#if DEBUG
// Interactive Debug playground for tuning the iOS file/photo/folder picker UI,
// anchored Liquid Glass (+) popover, clipboard image paste, pre-send preview,
// unified `/` & `@` completion, and remote directory selection.

import PhotosUI
import SwiftUI
import UniformTypeIdentifiers

struct PickerUIShowcaseView: View {
    @Environment(\.dismiss) private var dismiss
    @State private var model = PickerUIShowcaseModel()

    @State private var showsPhotosPicker = false
    @State private var selectedPhotoItems: [PhotosPickerItem] = []
    @State private var showsFileImporter = false
    @State private var showsRemoteBrowser = false
    @State private var showsCreateDirDemo = false

    var body: some View {
        NavigationStack {
            ZStack(alignment: .bottom) {
                VStack(spacing: 0) {
                    controlsStrip
                    transcriptArea
                    composerArea
                }

                if model.isAttachExpanded {
                    Color.black.opacity(0.001)
                        .ignoresSafeArea()
                        .onTapGesture {
                            withAnimation(.spring(response: 0.32, dampingFraction: 0.84)) {
                                model.isAttachExpanded = false
                            }
                        }
                        .zIndex(1)
                }
            }
            .navigationTitle("Picker UI Showcase")
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
                ToolbarItem(placement: .primaryAction) {
                    Button("New Session") { showsCreateDirDemo = true }
                }
            }
            .photosPicker(
                isPresented: $showsPhotosPicker,
                selection: $selectedPhotoItems,
                maxSelectionCount: 5,
                matching: .images
            )
            .onChange(of: selectedPhotoItems) { _, items in
                guard !items.isEmpty else { return }
                model.addPhotoItems(items)
                selectedPhotoItems = []
            }
            .fileImporter(
                isPresented: $showsFileImporter,
                allowedContentTypes: [.item],
                allowsMultipleSelection: true
            ) { result in
                if case let .success(urls) = result {
                    model.addLocalFileURLs(urls)
                }
            }
            .sheet(isPresented: $showsRemoteBrowser) {
                NavigationStack {
                    RemoteFileBrowserView(
                        hostName: PickerUIShowcaseData.hostName,
                        mode: .multiSelectReference,
                        breadcrumbs: RemoteBrowserPath.breadcrumbs(for: model.browserPath),
                        selectedAnchor: model.browserAnchor,
                        loadState: model.isHostOnline
                            ? .loaded()
                            : .offline(message: "Reconnect \(PickerUIShowcaseData.hostName) or enter a path manually."),
                        entries: model.visibleBrowserEntries,
                        searchText: $model.browserSearch,
                        filter: $model.browserFilter,
                        selectedPaths: $model.browserSelectedPaths,
                        onSelectAnchor: model.jumpBrowserAnchor,
                        onNavigatePath: { model.browserPath = $0 },
                        onCreateFolder: nil,
                        onConfirm: {
                            model.applyRemoteSelection()
                            showsRemoteBrowser = false
                        },
                        onCancel: { showsRemoteBrowser = false }
                    )
                }
            }
            .sheet(isPresented: $showsCreateDirDemo) {
                PickerCreateDirShowcaseView(
                    hostName: PickerUIShowcaseData.hostName,
                    selectedCwd: $model.createSessionCwd,
                    remoteTree: $model.remoteTree
                )
            }
            .sheet(item: $model.previewingItem) { item in
                NavigationStack {
                    Form {
                        switch item {
                        case let .localUpload(_, name, sizeText, _, _, _):
                            Section("Local Upload (iPhone)") {
                                LabeledContent("File", value: name)
                                LabeledContent("Size", value: sizeText)
                            }
                        case let .remoteRef(_, hostName, _, fullPath, _):
                            Section("Remote Reference (\(hostName))") {
                                Text(verbatim: fullPath)
                                    .font(.caption.monospaced())
                                    .textSelection(.enabled)
                            }
                        }
                    }
                    .navigationTitle("Pre-Send Preview")
                    .inlineNavigationTitle()
                    .toolbar {
                        ToolbarItem(placement: .confirmationAction) {
                            Button("Done") { model.previewingItem = nil }
                        }
                    }
                }
                .presentationDetents([.medium])
            }
        }
    }

    private var controlsStrip: some View {
        HStack(spacing: 14) {
            Toggle("Host Online", isOn: $model.isHostOnline)
                .font(.caption.weight(.medium))
            Toggle("Clipboard Image", isOn: $model.hasClipboardImage)
                .font(.caption.weight(.medium))
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 8)
        .background(Color(.secondarySystemBackground))
    }

    private var transcriptArea: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 12) {
                ForEach(model.sentMessages) { msg in
                    VStack(alignment: msg.isUser ? .trailing : .leading, spacing: 6) {
                        if !msg.items.isEmpty {
                            ComposerDraftTrayView(
                                items: msg.items,
                                onPreview: { model.previewingItem = $0 },
                                onRemove: { _ in }
                            )
                        }
                        if !msg.text.isEmpty {
                            Text(verbatim: msg.text)
                                .font(.subheadline)
                                .foregroundStyle(msg.isUser ? .white : .primary)
                                .padding(.horizontal, 14)
                                .padding(.vertical, 10)
                                .background(
                                    msg.isUser ? Color.accentColor : Color(.secondarySystemBackground),
                                    in: RoundedRectangle(cornerRadius: 18, style: .continuous)
                                )
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: msg.isUser ? .trailing : .leading)
                }
            }
            .padding(16)
        }
    }

    private var composerArea: some View {
        VStack(spacing: 8) {
            if let active = model.activeCompletion {
                ComposerCompletionPopupView(
                    trigger: active.trigger,
                    title: active.trigger == .slash ? "Commands & Skills" : "\(PickerUIShowcaseData.hostName) · Workspace",
                    query: active.query,
                    items: model.completionItems,
                    offlineMessage: active.trigger == .at && !model.isHostOnline ? "\(PickerUIShowcaseData.hostName) is offline." : nil,
                    footerActionTitle: active.trigger == .at ? "Browse \(PickerUIShowcaseData.hostName)…" : nil,
                    onSelect: { model.applyCompletion($0, range: active.tokenRange, trigger: active.trigger) },
                    onFooterAction: active.trigger == .at ? openRemoteBrowser : nil,
                    onDismiss: { model.draftText.removeSubrange(active.tokenRange) }
                )
            }

            if let activeSkill = model.activeSkill {
                HStack {
                    HStack(spacing: 4) {
                        Text(verbatim: activeSkill).font(.caption.monospaced().weight(.medium))
                        Button { model.activeSkill = nil } label: {
                            Image(systemName: "xmark").font(.caption2.weight(.bold))
                        }
                        .buttonStyle(.plain)
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                    .background(Color.accentColor.opacity(0.14), in: Capsule())
                    Spacer()
                }
            }

            ComposerDraftTrayView(
                items: model.draftItems,
                onPreview: { model.previewingItem = $0 },
                onRemove: { id in model.draftItems.removeAll { $0.id == id } }
            )

            HStack(alignment: .bottom, spacing: 8) {
                ComposerAttachAnchorView(
                    hostName: PickerUIShowcaseData.hostName,
                    isHostOnline: model.isHostOnline,
                    hasClipboardImage: model.hasClipboardImage,
                    isExpanded: $model.isAttachExpanded,
                    onSelectRemoteFiles: openRemoteBrowser,
                    onSelectPhotos: { showsPhotosPicker = true },
                    onSelectCamera: model.addCameraMock,
                    onSelectLocalFiles: { showsFileImporter = true },
                    onPasteClipboardImage: model.addPastedImage
                )
                .zIndex(5)

                HStack(alignment: .bottom, spacing: 8) {
                    TextField("Message, / command, @ file…", text: $model.draftText, axis: .vertical)
                        .lineLimit(1...4)
                        .font(.subheadline)
                        .padding(.leading, 14)
                        .padding(.vertical, 10)
                        .onChange(of: model.draftText) { _, newValue in
                            if !newValue.isEmpty, model.isAttachExpanded { model.isAttachExpanded = false }
                        }

                    Button(action: model.sendMessage) {
                        Image(systemName: "arrow.up")
                            .font(.system(size: 15, weight: .semibold))
                            .foregroundStyle(.white)
                            .frame(width: 34, height: 34)
                            .background(model.canSend ? Color.accentColor : Color(.tertiarySystemFill), in: Circle())
                    }
                    .buttonStyle(.plain)
                    .disabled(!model.canSend)
                    .padding(.trailing, 5)
                    .padding(.bottom, 5)
                }
                .frame(minHeight: 44)
                .liquidGlass(in: RoundedRectangle(cornerRadius: 22, style: .continuous))
            }
        }
        .padding(.horizontal, 14)
        .padding(.top, 6)
        .padding(.bottom, 10)
        .zIndex(3)
    }

    private func openRemoteBrowser() {
        model.prepareRemoteBrowser()
        showsRemoteBrowser = true
    }
}
#endif
