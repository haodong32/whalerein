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
    /// Receives one staged upload per picked item. Core assigns the draft id.
    @ObservationIgnored var onStaged: (StagedLocalUpload) -> Void = { _ in }

    var isShowingPhotos = false
    var isShowingCamera = false
    var isShowingFiles = false
    var selectedPhotos: [PhotosPickerItem] = []
    private(set) var isStaging = false
    var failure: ComposerAttachmentFailure?

    private var staging: LocalUploadStaging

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
        isStaging = true
        defer {
            selectedPhotos = []
            isStaging = false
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
                onStaged(upload)
            } catch {
                record(error)
            }
        }
    }

    func stageCameraImage(_ image: UIImage) async {
        isStaging = true
        defer { isStaging = false }
        do {
            let staging = self.staging
            let upload = try await stage {
                try staging.stageImage(
                    image,
                    name: Self.cameraName(),
                    kind: .camera
                )
            }
            onStaged(upload)
        } catch {
            record(error)
        }
    }

    /// Handles a clipboard `UIImage` from the text view's paste action.
    func stagePastedImage(_ image: UIImage) async {
        isStaging = true
        defer { isStaging = false }
        do {
            let staging = self.staging
            let upload = try await stage {
                try staging.stageImage(
                    image,
                    name: Self.pastedName(),
                    kind: .photo
                )
            }
            onStaged(upload)
        } catch {
            record(error)
        }
    }

    func stageFileSelection(_ result: Result<[URL], Error>) async {
        switch result {
        case let .success(urls):
            guard !urls.isEmpty else { return }
            isStaging = true
            defer { isStaging = false }
            for url in urls {
                do {
                    let staging = self.staging
                    let upload = try await stage {
                        try staging.stageFile(at: url)
                    }
                    onStaged(upload)
                } catch {
                    record(error)
                }
            }
        case .failure:
            failure = .unreadableFile
        }
    }

    func clearFailure() {
        failure = nil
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
        "Photo-\(index + 1).jpg"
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
