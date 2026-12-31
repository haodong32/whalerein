// App-private staging for local uploads picked on the phone.
//
// Photos, camera captures, clipboard images and `.fileImporter` URLs are copied
// into `Application Support/<shell>/UploadStaging/` before Core ever sees them,
// so a draft keeps its attachment bytes while iOS is free to purge the temporary
// picker copy. The directory is excluded from iCloud backup and files carry
// complete protection; staged files are transient by design and are swept on
// launch when no Core draft references them any more.
//
// This file owns OS resource handling only. Byte bounds for a send and the
// per-item upload state stay in Core; the constants here are the picker's own
// guards against copying an unbounded user file into the sandbox.

import Foundation
import UniformTypeIdentifiers
import UIKit

/// Which picker produced a staged local upload. Core owns the equivalent enum
/// (`AppDraftLocalUploadKind`); the bridge maps one to the other.
enum LocalUploadKind: String, Sendable, Equatable, CaseIterable {
    case photo
    case camera
    case file
}

/// One file that now lives in the app's private staging directory.
struct StagedLocalUpload: Sendable, Equatable {
    let fileURL: URL
    let name: String
    let mediaType: String
    let sizeBytes: Int
    let kind: LocalUploadKind

    var stagingPath: String { fileURL.path }
}

enum LocalUploadStagingError: Error, Equatable {
    /// The source is larger than the picker's sandbox copy guard.
    case fileTooLarge(limitBytes: Int)
    /// The picked source could not be read (moved, revoked, not a file).
    case unreadableSource
    /// An image could not be re-encoded under the image byte bound.
    case imageEncodingFailed
    /// The staging directory could not be created or written.
    case storageUnavailable
}

/// Copies picked local bytes into the app-private upload staging directory.
///
/// Immutable apart from the filesystem it owns, so staging can run off the main
/// actor while the picker sheet stays responsive.
final class LocalUploadStaging: @unchecked Sendable {
    static let directoryName = "UploadStaging"
    /// Largest image the picker will stage. Core re-checks the wire bound; this
    /// is the OS-side guard that keeps a sandbox copy bounded.
    static let maxImageBytes = 4 * 1024 * 1024
    /// Largest general file the picker will copy into the sandbox. Core applies
    /// the deployment-specific upload bound afterwards.
    static let maxFileBytes = 25 * 1024 * 1024
    /// Longest file name the staging directory keeps after sanitizing.
    static let maxNameLength = 96
    /// Abandoned staging files older than this are swept on launch. A live draft
    /// reconciles a missing staged file on load instead of failing the send.
    static let orphanRetention: TimeInterval = 7 * 24 * 60 * 60

    static let shared = LocalUploadStaging()

    /// Staging store scoped to one shell instance directory so forgetting,
    /// revoking or switching one identity never deletes another instance's
    /// active draft uploads.
    static func forShellInstanceDirectory(
        _ directory: URL,
        fileManager: FileManager = .default
    ) -> LocalUploadStaging {
        LocalUploadStaging(
            rootDirectory: directory.appendingPathComponent(Self.directoryName, isDirectory: true),
            fileManager: fileManager
        )
    }

    /// Sweeps abandoned staging files across all per-instance staging
    /// directories as well as the legacy unscoped root.
    @discardableResult
    static func sweepAllAbandoned(
        in dataDirectory: URL = AppStorageLocations.applicationSupportDirectory(),
        olderThan maxAge: TimeInterval = orphanRetention,
        fileManager: FileManager = .default
    ) -> Int {
        var removed = LocalUploadStaging(
            rootDirectory: dataDirectory.appendingPathComponent(Self.directoryName, isDirectory: true),
            fileManager: fileManager
        ).sweepOrphans(referencedPaths: [], olderThan: maxAge)
        let instancesRoot = AppStorageLocations.clientDirectory(in: dataDirectory)
            .appendingPathComponent(AppStorageLocations.instancesDirectoryName, isDirectory: true)
        let instanceDirs = (try? fileManager.contentsOfDirectory(
            at: instancesRoot,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        )) ?? []
        for instanceDir in instanceDirs {
            removed += forShellInstanceDirectory(instanceDir, fileManager: fileManager)
                .sweepOrphans(referencedPaths: [], olderThan: maxAge)
        }
        return removed
    }

    let rootDirectory: URL
    let maxImageBytes: Int
    let maxFileBytes: Int

    private let fileManager: FileManager
    private let uuid: @Sendable () -> UUID
    private let now: @Sendable () -> Date
    private let pipeline: (Data?, UIImage?, Int) -> Data?

    init(
        rootDirectory: URL? = nil,
        maxImageBytes: Int = LocalUploadStaging.maxImageBytes,
        maxFileBytes: Int = LocalUploadStaging.maxFileBytes,
        fileManager: FileManager = .default,
        uuid: @escaping @Sendable () -> UUID = { UUID() },
        now: @escaping @Sendable () -> Date = { Date() },
        encodeJPEG: @escaping (Data?, UIImage?, Int) -> Data? = { data, image, maxBytes in
            if let image {
                return ImagePipeline.uploadJPEGData(for: image, maxBytes: maxBytes)
            }
            if let data {
                return ImagePipeline.uploadJPEGData(forEncodedData: data, maxBytes: maxBytes)
            }
            return nil
        }
    ) {
        let directory = rootDirectory ?? AppStorageLocations.applicationSupportDirectory()
            .appendingPathComponent(Self.directoryName, isDirectory: true)
        self.rootDirectory = directory
        self.maxImageBytes = maxImageBytes
        self.maxFileBytes = maxFileBytes
        self.fileManager = fileManager
        self.uuid = uuid
        self.now = now
        self.pipeline = encodeJPEG
    }

    /// Creates the staging directory with backup exclusion before any pick runs.
    @discardableResult
    func prepare() throws -> URL {
        do {
            try fileManager.createDirectory(
                at: rootDirectory,
                withIntermediateDirectories: true
            )
            excludeFromBackup(rootDirectory)
            return rootDirectory
        } catch {
            throw LocalUploadStagingError.storageUnavailable
        }
    }

    // MARK: - Staging entry points

    /// Stages a photos-picker / clipboard encoded image, re-encoding through the
    /// image pipeline so the payload stays inside `maxImageBytes`.
    func stageImageData(
        _ data: Data,
        name: String,
        kind: LocalUploadKind
    ) throws -> StagedLocalUpload {
        guard !data.isEmpty else { throw LocalUploadStagingError.unreadableSource }
        guard let encoded = pipeline(data, nil, maxImageBytes) else {
            throw LocalUploadStagingError.imageEncodingFailed
        }
        return try write(
            encoded,
            name: Self.jpegName(for: name),
            mediaType: "image/jpeg",
            kind: kind
        )
    }

    /// Stages a camera capture or clipboard `UIImage`.
    func stageImage(
        _ image: UIImage,
        name: String,
        kind: LocalUploadKind
    ) throws -> StagedLocalUpload {
        guard let encoded = pipeline(nil, image, maxImageBytes) else {
            throw LocalUploadStagingError.imageEncodingFailed
        }
        return try write(
            encoded,
            name: Self.jpegName(for: name),
            mediaType: "image/jpeg",
            kind: kind
        )
    }

    /// Copies a `.fileImporter` / Files app URL into the staging directory. The
    /// caller must pass the security-scoped URL as returned by the picker; this
    /// method balances its own access call.
    func stageFile(at url: URL, kind: LocalUploadKind = .file) throws -> StagedLocalUpload {
        let scoped = url.startAccessingSecurityScopedResource()
        defer {
            if scoped { url.stopAccessingSecurityScopedResource() }
        }
        let values = try? url.resourceValues(forKeys: [.fileSizeKey, .isRegularFileKey])
        guard values?.isRegularFile == true else {
            throw LocalUploadStagingError.unreadableSource
        }
        let size = values?.fileSize ?? 0
        guard size > 0 else { throw LocalUploadStagingError.unreadableSource }
        guard size <= maxFileBytes else {
            throw LocalUploadStagingError.fileTooLarge(limitBytes: maxFileBytes)
        }
        let name = Self.sanitizedName(url.lastPathComponent)
        // Raster images picked from the Files app are subject to Core's image
        // byte limit, so re-encode oversized ones through the image pipeline.
        if size > maxImageBytes, Self.isCompressibleRasterImage(url: url) {
            do {
                let data = try Data(contentsOf: url)
                return try stageImageData(data, name: name, kind: kind)
            } catch let error as LocalUploadStagingError {
                throw error
            } catch {
                throw LocalUploadStagingError.unreadableSource
            }
        }
        do {
            try prepare()
            let destination = uniqueDestination(for: name)
            try fileManager.copyItem(at: url, to: destination)
            applyPrivateAttributes(to: destination)
            return StagedLocalUpload(
                fileURL: destination,
                name: name,
                mediaType: Self.mediaType(for: url),
                sizeBytes: size,
                kind: kind
            )
        } catch let error as LocalUploadStagingError {
            throw error
        } catch {
            throw LocalUploadStagingError.unreadableSource
        }
    }

    // MARK: - Cleanup

    func remove(_ upload: StagedLocalUpload) {
        try? fileManager.removeItem(at: upload.fileURL)
    }

    func remove(stagingPath: String) {
        try? fileManager.removeItem(atPath: stagingPath)
    }

    /// Removes every staged upload, including files a live draft still
    /// references.
    ///
    /// Identity reset uses this: picked attachment bytes are private user
    /// content, and a forgotten/revoked/signed-out identity must not leave them
    /// in the sandbox until the weekly orphan sweep. Core reconciles a draft
    /// whose staged file disappeared, so clearing a sibling draft's staging
    /// bytes only drops its chip.
    @discardableResult
    func purgeAll() -> Bool {
        (try? fileManager.removeItem(at: rootDirectory)) != nil
    }

    /// Deletes staged files that no Core draft references any more.
    ///
    /// `olderThan` keeps recently staged files even when the current projection
    /// does not reference them (another session's draft, a pick in flight). The
    /// launch sweep passes `orphanRetention`; tests pass `0` to remove every
    /// unreferenced file.
    @discardableResult
    func sweepOrphans(referencedPaths: Set<String>, olderThan maxAge: TimeInterval = 0) -> Int {
        let entries = (try? fileManager.contentsOfDirectory(
            at: rootDirectory,
            includingPropertiesForKeys: [.isRegularFileKey, .contentModificationDateKey],
            options: [.skipsHiddenFiles]
        )) ?? []
        let cutoff = now().addingTimeInterval(-max(0, maxAge))
        var removed = 0
        for entry in entries {
            let path = entry.standardizedFileURL.path
            guard !referencedPaths.contains(path) else { continue }
            if maxAge > 0 {
                let modified = (try? entry.resourceValues(forKeys: [.contentModificationDateKey]))?
                    .contentModificationDate
                if let modified, modified >= cutoff { continue }
            }
            if (try? fileManager.removeItem(at: entry)) != nil {
                removed += 1
            }
        }
        return removed
    }

    // MARK: - Writing

    private func write(
        _ data: Data,
        name: String,
        mediaType: String,
        kind: LocalUploadKind
    ) throws -> StagedLocalUpload {
        guard !data.isEmpty else { throw LocalUploadStagingError.unreadableSource }
        do {
            try prepare()
            let destination = uniqueDestination(for: name)
            try data.write(to: destination, options: [.atomic])
            applyPrivateAttributes(to: destination)
            return StagedLocalUpload(
                fileURL: destination,
                name: name,
                mediaType: mediaType,
                sizeBytes: data.count,
                kind: kind
            )
        } catch let error as LocalUploadStagingError {
            throw error
        } catch {
            throw LocalUploadStagingError.storageUnavailable
        }
    }

    private func uniqueDestination(for name: String) -> URL {
        let prefix = String(uuid().uuidString.prefix(8)).lowercased()
        return rootDirectory.appendingPathComponent("\(prefix)-\(name)", isDirectory: false)
    }

    private func applyPrivateAttributes(to url: URL) {
        excludeFromBackup(url)
        #if os(iOS) && !targetEnvironment(macCatalyst)
        try? fileManager.setAttributes(
            [.protectionKey: FileProtectionType.complete],
            ofItemAtPath: url.path
        )
        #endif
    }

    private func excludeFromBackup(_ url: URL) {
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        var target = url
        try? target.setResourceValues(values)
    }

    // MARK: - Names & media types

    /// Replaces path-unsafe runes and bounds the length while keeping the
    /// extension so QuickLook and the preview sheet still recognize the file.
    static func sanitizedName(_ rawName: String) -> String {
        let fallback = "attachment"
        let trimmed = rawName.trimmingCharacters(in: .whitespacesAndNewlines)
        let base = trimmed.isEmpty ? fallback : trimmed
        let allowed = CharacterSet.alphanumerics
            .union(CharacterSet(charactersIn: "-_. "))
        var scalars = String.UnicodeScalarView()
        for scalar in base.unicodeScalars {
            scalars.append(allowed.contains(scalar) ? scalar : "_")
        }
        var safe = String(scalars)
        while safe.contains("  ") {
            safe = safe.replacingOccurrences(of: "  ", with: " ")
        }
        guard safe.count > maxNameLength else { return safe }
        let extensionPart = (safe as NSString).pathExtension
        let stem = (safe as NSString).deletingPathExtension
        let reserved = extensionPart.isEmpty ? 0 : extensionPart.count + 1
        let bound = max(1, maxNameLength - reserved)
        let clipped = String(stem.prefix(bound))
        return extensionPart.isEmpty ? clipped : "\(clipped).\(extensionPart)"
    }

    /// Upload images travel as JPEG, so the staged display name follows the
    /// encoded format instead of keeping a misleading `.png`/`.heic` suffix.
    static func jpegName(for rawName: String) -> String {
        let safe = sanitizedName(rawName)
        let stem = (safe as NSString).deletingPathExtension
        return "\(stem.isEmpty ? "image" : stem).jpg"
    }

    static func mediaType(for url: URL) -> String {
        guard let type = UTType(filenameExtension: url.pathExtension),
              let mime = type.preferredMIMEType
        else { return "application/octet-stream" }
        return mime
    }

    private static func isCompressibleRasterImage(url: URL) -> Bool {
        guard let type = UTType(filenameExtension: url.pathExtension) else { return false }
        return type.conforms(to: .image) && !type.conforms(to: .svg)
    }
}
