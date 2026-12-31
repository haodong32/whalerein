// Native picker presentation attached to the composer surface.
//
// One modifier owns the Photos sheet, the Files importer and the camera cover so
// `ComposerView` stays a layout view and the intake keeps the async staging
// work. Clipboard image paste arrives through `ComposerTextView`, not here.

import PhotosUI
import SwiftUI
import UniformTypeIdentifiers

struct ComposerAttachmentPickerModifier: ViewModifier {
    @Bindable var intake: ComposerAttachmentIntake
    var maxPhotoSelectionCount: Int = 5

    func body(content: Content) -> some View {
        content
            .photosPicker(
                isPresented: $intake.isShowingPhotos,
                selection: $intake.selectedPhotos,
                maxSelectionCount: max(1, maxPhotoSelectionCount),
                matching: .images
            )
            .onChange(of: intake.selectedPhotos) { _, items in
                guard !items.isEmpty else { return }
                Task { @MainActor in
                    await intake.stagePhotoItems(items)
                }
            }
            .fileImporter(
                isPresented: $intake.isShowingFiles,
                allowedContentTypes: [.item],
                allowsMultipleSelection: true
            ) { result in
                Task { @MainActor in
                    await intake.stageFileSelection(result)
                }
            }
            .fullScreenCover(isPresented: $intake.isShowingCamera) {
                ComposerCameraPicker(
                    onCapture: { image in
                        intake.isShowingCamera = false
                        Task { @MainActor in
                            await intake.stageCameraImage(image)
                        }
                    },
                    onCancel: { intake.isShowingCamera = false }
                )
                .ignoresSafeArea()
            }
            .alert(
                L10nKey.composerAttachmentErrorTitle.string,
                isPresented: Binding(
                    get: { intake.failure != nil },
                    set: { if !$0 { intake.clearFailure() } }
                ),
                presenting: intake.failure
            ) { _ in
                Button(L10n.commonDone.key) {
                    intake.clearFailure()
                }
            } message: { failure in
                Text(verbatim: L10nKey.composerAttachmentFailureKey(for: failure).string)
            }
    }
}

extension View {
    /// Attaches the Photos, Files and Camera pickers for one composer intake.
    func composerAttachmentPickers(
        _ intake: ComposerAttachmentIntake,
        maxPhotoSelectionCount: Int = 5
    ) -> some View {
        modifier(ComposerAttachmentPickerModifier(
            intake: intake,
            maxPhotoSelectionCount: maxPhotoSelectionCount
        ))
    }
}
