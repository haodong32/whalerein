// Native composer attachment intake.
//
// Owns the OS picker presentation flags and turns each raw picker result into a
// staged local upload inside the app sandbox. The staged path is handed to the
// shell's composition seam, which forwards it to Core; this type never decides
// send bounds, draft contents or upload policy.

import AVFoundation
import Observation
import PhotosUI
import SwiftUI
import UIKit

/// Why a local attachment could not be staged. Presentation maps each case to a
/// localized message; no copy lives here.
enum ComposerAttachmentFailure: String, Equatable, Identifiable {
    case fileTooLarge
    case unreadableFile
    case imageEncodingFailed
    case stagingFailed
    case cameraUnavailable
    case cameraDenied

    var id: String { rawValue }
}

/// Main-actor intake for Photos, Camera, Files and clipboard images.
@MainActor
@Observable
final class ComposerAttachmentIntake {
    /// Captures Core's open conversation target (session + generation) before
    /// an async staging job begins, so Core can fence the resulting
    /// `StageLocalUpload` dispatch against session switches or reopens.
    @ObservationIgnored var captureTarget: () -> AppStateBridge.ScopedConversationTarget? = { nil }
    /// Forwards one staged upload to Core under the captured target and
    /// returns whether Core accepted it.
    @ObservationIgnored var onStaged: (StagedLocalUpload, AppStateBridge.ScopedConversationTarget?) async -> Bool = { _, _ in true }

    var isShowingPhotos = false
    var isShowingCamera = false
    var isShowingFiles = false
    var selectedPhotos: [PhotosPickerItem] = []
    /// True while any staging operation is in flight. A counter rather than a
    /// single flag so two concurrent picks cannot clear it for each other.
    private(set) var isStaging = false
    var failure: ComposerAttachmentFailure?

    private var staging: LocalUploadStaging
    @ObservationIgnored private var stagingOperations = 0

    init(staging: LocalUploadStaging = .shared) {
        self.staging = staging
    }

    /// Scopes subsequent uploads to the active instance's shell directory so
    /// identity reset only purges files belonging to that instance.
    func useShellInstanceDirectory(_ directory: URL) {
        let scoped = LocalUploadStaging.forShellInstanceDirectory(directory)
        if staging.rootDirectory != scoped.rootDirectory {
            staging = scoped
        }
    }

    var isCameraAvailable: Bool {
        ComposerCameraPicker.isAvailable
    }

    /// Guards camera presentation: the Simulator and Mac Catalyst never have a
    /// camera, and a denied permission must surface an actionable message
    /// instead of an empty picker.
    func requestCamera() async {
        guard ComposerCameraPicker.isAvailable else {
            failure = .cameraUnavailable
            return
        }
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized:
            isShowingCamera = true
        case .notDetermined:
            if await AVCaptureDevice.requestAccess(for: .video) {
                isShowingCamera = true
            } else {
                failure = .cameraDenied
            }
        default:
            failure = .cameraDenied
        }
    }

    func stagePhotoItems(_ items: [PhotosPickerItem]) async {
        guard !items.isEmpty else { return }
        let target = captureTarget()
        beginStaging()
        defer {
            selectedPhotos = []
            endStaging()
        }
        for (index, item) in items.enumerated() {
            do {
                guard let data = try await item.loadTransferable(type: Data.self) else {
                    throw LocalUploadStagingError.unreadableSource
                }
                let staging = self.staging
                let upload = try await stage {
                    try staging.stageImageData(
                        data,
                        name: Self.photoName(index: index),
                        kind: .photo
                    )
                }
                await deliver(upload, target: target)
            } catch {
                record(error)
            }
        }
    }

    func stageCameraImage(_ image: UIImage) async {
        let target = captureTarget()
        beginStaging()
        defer { endStaging() }
        do {
            let staging = self.staging
            let upload = try await stage {
                try staging.stageImage(
                    image,
                    name: Self.cameraName(),
                    kind: .camera
                )
            }
            await deliver(upload, target: target)
        } catch {
            record(error)
        }
    }

    /// Handles a clipboard `UIImage` from the text view's paste action.
    func stagePastedImage(_ image: UIImage) async {
        let target = captureTarget()
        beginStaging()
        defer { endStaging() }
        do {
            let staging = self.staging
            let upload = try await stage {
                try staging.stageImage(
                    image,
                    name: Self.pastedName(),
                    kind: .photo
                )
            }
            await deliver(upload, target: target)
        } catch {
            record(error)
        }
    }

    func stageFileSelection(_ result: Result<[URL], Error>) async {
        switch result {
        case let .success(urls):
            guard !urls.isEmpty else { return }
            let target = captureTarget()
            beginStaging()
            defer { endStaging() }
            for url in urls {
                do {
                    let staging = self.staging
                    let upload = try await stage {
                        try staging.stageFile(at: url)
                    }
                    await deliver(upload, target: target)
                } catch {
                    record(error)
                }
            }
        case let .failure(error):
            // Dismissing the system document picker reports `NSUserCancelledError`
            // through the same `.failure` channel as a real read error. Cancel is
            // not an attachment failure: return silently like the CA importers do
            // (`CertificatePEMFile.read`). Genuine picker/read errors still map to
            // the unreadable-file alert.
            guard !Self.isUserCancellation(error) else { return }
            failure = .unreadableFile
        }
    }

    func clearFailure() {
        failure = nil
    }

    /// Forwards a finished staging job to Core under the open generation
    /// captured when the pick started. If Core rejects the scoped dispatch
    /// (because the user switched sessions, closed, or reopened the chat),
    /// delete the staged bytes and surface the attachment-failure alert.
    private func deliver(
        _ upload: StagedLocalUpload,
        target: AppStateBridge.ScopedConversationTarget?
    ) async {
        let accepted = await onStaged(upload, target)
        if !accepted {
            staging.remove(upload)
            failure = .stagingFailed
        }
    }

    private func beginStaging() {
        stagingOperations += 1
        isStaging = true
    }

    private func endStaging() {
        stagingOperations = max(0, stagingOperations - 1)
        isStaging = stagingOperations > 0
    }

    /// Runs the blocking sandbox copy/encode off the main actor.
    private func stage(
        _ operation: @escaping @Sendable () throws -> StagedLocalUpload
    ) async throws -> StagedLocalUpload {
        try await Task.detached(priority: .userInitiated) {
            try operation()
        }.value
    }

    private func record(_ error: Error) {
        failure = Self.failure(for: error)
    }

    /// A user cancel through `fileImporter` arrives as `NSUserCancelledError`;
    /// it is not an unreadable-file failure.
    private static func isUserCancellation(_ error: Error) -> Bool {
        (error as NSError).code == NSUserCancelledError
    }

    /// One exhaustive error → presentation mapping. An unexpected staging error
    /// falls back to the generic message instead of leaking a raw error string.
    static func failure(for error: Error) -> ComposerAttachmentFailure {
        guard let stagingError = error as? LocalUploadStagingError else {
            return .stagingFailed
        }
        switch stagingError {
        case .fileTooLarge:
            return .fileTooLarge
        case .unreadableSource:
            return .unreadableFile
        case .imageEncodingFailed:
            return .imageEncodingFailed
        case .storageUnavailable:
            return .stagingFailed
        }
    }

    // Display names shown in the draft tray before Core renames nothing: the
    // staged file keeps the pick timestamp so two picks in a row stay distinct.
    nonisolated private static func photoName(index: Int) -> String {
        "Photo-\(timestamp())-\(index + 1).jpg"
    }

    nonisolated private static func cameraName() -> String {
        "Camera-\(timestamp()).jpg"
    }

    nonisolated private static func pastedName() -> String {
        "Pasted-Image-\(timestamp()).jpg"
    }

    nonisolated private static func timestamp() -> String {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.dateFormat = "yyyyMMdd-HHmmss"
        return formatter.string(from: Date())
    }
}
