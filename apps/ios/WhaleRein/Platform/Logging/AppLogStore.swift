// Bounded, persistent, redacted app log storage.
//
// One store per live or fixture log scope. Records are appended off the main thread, flushed
// periodically and on background, and pruned on launch. The store never
// uploads anything: export writes an app-private snapshot and the Settings
// screen opens the system share sheet for it.
//
// Bounds:
//   - 2 MB in-memory ring buffer, oldest records dropped with a counter
//   - app-log.jsonl (5 MB) plus app-log.1.jsonl (5 MB), 10 MB total
//   - 7-day age bound
// A failed append (including a locked device) drops the record, increments a
// visible counter and never crashes.

import Foundation

final class AppLogStore: @unchecked Sendable {
    struct Bounds: Equatable, Sendable {
        var memoryBytes: Int = 2 * 1024 * 1024
        var segmentBytes: Int = 5 * 1024 * 1024
        var retainedAge: TimeInterval = 7 * 24 * 60 * 60

        static let `default` = Bounds()
    }

    enum StoreError: Error, Equatable {
        case ioFailure
    }

    static let currentFileName = "app-log.jsonl"
    static let rotatedFileName = "app-log.1.jsonl"
    /// Writing options for the exported redacted snapshot. Kept as a helper so
    /// the complete-protection contract is testable even on Simulator, where
    /// the filesystem does not report file-protection attributes back.
    static var exportFileWritingOptions: Data.WritingOptions {
        var options: Data.WritingOptions = [.atomic]
        #if os(iOS)
        options.insert(.completeFileProtection)
        #endif
        return options
    }

    private let directory: URL
    private let bounds: Bounds
    private let fileManager: FileManager
    private let exportDirectory: URL
    private let now: @Sendable () -> Date
    private let lock = NSLock()
    private let writer: DispatchQueue

    private var buffer: [String] = []
    private var bufferBytes = 0
    private var currentBytes = 0
    private var droppedRecords = 0
    private var writeFailures = 0
    private var lastPrune: Date
    private var isClosed = false

    init(
        directory: URL,
        bounds: Bounds = .default,
        fileManager: FileManager = .default,
        exportDirectory: URL? = nil,
        now: @escaping @Sendable () -> Date = { Date() },
        writer: DispatchQueue = DispatchQueue(label: "whalerein.applog.writer", qos: .utility)
    ) {
        self.directory = directory
        self.bounds = bounds
        self.fileManager = fileManager
        self.exportDirectory = exportDirectory ?? fileManager.temporaryDirectory
            .appendingPathComponent("WhaleReinLogExport", isDirectory: true)
        self.now = now
        self.writer = writer
        self.lastPrune = .distantPast
        prepareDirectory()
        currentBytes = fileSize(at: currentURL)
        pruneIfNeeded()
    }

    var currentURL: URL { directory.appendingPathComponent(Self.currentFileName) }
    var rotatedURL: URL { directory.appendingPathComponent(Self.rotatedFileName) }

    /// Number of records dropped by the memory bound or a failed write.
    var droppedCount: Int {
        lock.locked { droppedRecords + writeFailures }
    }

    /// Appends one record. Never blocks the caller on disk IO.
    func append(_ record: AppLogRecord) {
        guard record.level >= AppLogRecord.Level.floor else { return }
        guard var line = try? JSONEncoder().encode(record) else { return }
        line.append(0x0A)
        let text = String(decoding: line, as: UTF8.self)

        lock.lock()
        guard !isClosed else {
            lock.unlock()
            return
        }
        buffer.append(text)
        bufferBytes += line.count
        var dropped = 0
        while bufferBytes > bounds.memoryBytes, !buffer.isEmpty {
            let removed = buffer.removeFirst()
            bufferBytes -= removed.utf8.count
            dropped += 1
        }
        droppedRecords += dropped
        lock.unlock()

        writer.async { [weak self] in
            self?.drain()
        }
    }

    /// Synchronous drain for fixture teardown and tests.
    func flush() {
        writer.sync { [weak self] in
            self?.drain()
        }
    }

    /// Stop accepting records before an isolated fixture root is removed.
    func close() {
        lock.locked { isClosed = true }
        flush()
    }

    /// Awaits the writer without blocking the caller's executor.
    func flushPending() async {
        await withCheckedContinuation { continuation in
            writer.async {
                self.drain()
                continuation.resume()
            }
        }
    }

    /// Waits for pending writes before removing an isolated fixture root.
    func finish() async {
        lock.locked { isClosed = true }
        await flushPending()
    }

    /// Enqueues deletion of every segment and clears the in-memory buffer.
    func reset() {
        writer.async {
            self.lock.locked {
                self.buffer.removeAll()
                self.bufferBytes = 0
            }
            try? self.fileManager.removeItem(at: self.currentURL)
            try? self.fileManager.removeItem(at: self.rotatedURL)
            try? self.fileManager.removeItem(at: self.exportDirectory)
            self.currentBytes = 0
        }
    }

    /// Writes the bounded, redacted snapshot to a unique app-private staging
    /// file and returns its URL. Older snapshots are swept so a late result can
    /// only ever own the file it created.
    func exportSnapshot() async throws -> URL {
        try await withCheckedThrowingContinuation { continuation in
            writer.async {
                continuation.resume(with: Result {
                    guard !self.lock.locked({ self.isClosed }) else { throw StoreError.ioFailure }
                    self.drain()
                    let staging = self.exportDirectory
                    try self.prepareExportDirectory()
                    let target = staging.appendingPathComponent(
                        "whalerein-log-\(UUID().uuidString).jsonl"
                    )
                    // The bounded store keeps the previous segment in
                    // `rotatedURL`; a support export must include both or the
                    // events before the last rotation (often the ones leading
                    // up to a failure) are silently lost.
                    var snapshot = try self.segmentData(at: self.rotatedURL)
                    snapshot.append(try self.segmentData(at: self.currentURL))
                    try snapshot.write(to: target, options: Self.exportFileWritingOptions)
                    try? self.fileManager.setAttributes(
                        [.posixPermissions: 0o600],
                        ofItemAtPath: target.path
                    )
                    self.protect(target)
                    self.removeExportSnapshots(except: target)
                    return target
                })
            }
        }
    }

    /// Segment bytes, or empty data when the segment has not been created yet
    /// (a reset or a first export before any record).
    private func segmentData(at url: URL) throws -> Data {
        guard fileManager.fileExists(atPath: url.path) else { return Data() }
        return try Data(contentsOf: url)
    }

    private func removeExportSnapshots(except target: URL) {
        let contents = (try? fileManager.contentsOfDirectory(
            at: exportDirectory,
            includingPropertiesForKeys: nil
        )) ?? []
        for url in contents
        where url != target
            && url.lastPathComponent.hasPrefix("whalerein-log")
            && url.pathExtension == "jsonl"
        {
            try? fileManager.removeItem(at: url)
        }
    }

    // MARK: - Writer

    private func drain() {
        lock.lock()
        let lines = buffer
        buffer.removeAll(keepingCapacity: true)
        let bytes = bufferBytes
        bufferBytes = 0
        lock.unlock()
        guard !lines.isEmpty else {
            pruneIfNeeded()
            return
        }
        do {
            try appendToFile(lines.joined(), byteCount: bytes)
        } catch {
            lock.locked { writeFailures += lines.count }
        }
        pruneIfNeeded()
    }

    private func appendToFile(_ text: String, byteCount: Int) throws {
        if !fileManager.fileExists(atPath: currentURL.path) {
            guard fileManager.createFile(atPath: currentURL.path, contents: nil) else {
                throw StoreError.ioFailure
            }
            protect(currentURL)
        }
        if currentBytes + byteCount > bounds.segmentBytes {
            try rotate()
        }
        let handle = try FileHandle(forWritingTo: currentURL)
        defer { try? handle.close() }
        try handle.seekToEnd()
        try handle.write(contentsOf: Data(text.utf8))
        currentBytes += byteCount
    }

    private func rotate() throws {
        try? fileManager.removeItem(at: rotatedURL)
        if fileManager.fileExists(atPath: currentURL.path) {
            try fileManager.moveItem(at: currentURL, to: rotatedURL)
            protect(rotatedURL)
        }
        guard fileManager.createFile(atPath: currentURL.path, contents: nil) else {
            throw StoreError.ioFailure
        }
        protect(currentURL)
        currentBytes = 0
    }

    private func pruneIfNeeded() {
        let now = now()
        // Prune at most once an hour; the age bound is coarse by design.
        guard now.timeIntervalSince(lastPrune) > 3600 else { return }
        lastPrune = now
        let cutoff = now.addingTimeInterval(-bounds.retainedAge)
        for url in [rotatedURL, currentURL] {
            guard let attributes = try? fileManager.attributesOfItem(atPath: url.path),
                  let modified = attributes[.modificationDate] as? Date,
                  modified < cutoff else { continue }
            try? fileManager.removeItem(at: url)
            if url == currentURL { currentBytes = 0 }
        }
        // Enforce the total bound even if timestamps look recent.
        var total = fileSize(at: currentURL) + fileSize(at: rotatedURL)
        if total > bounds.segmentBytes * 2, fileManager.fileExists(atPath: rotatedURL.path) {
            try? fileManager.removeItem(at: rotatedURL)
            total = fileSize(at: currentURL)
        }
        _ = total
    }

    private func prepareDirectory() {
        guard !fileManager.fileExists(atPath: directory.path) else { return }
        try? fileManager.createDirectory(
            at: directory,
            withIntermediateDirectories: true,
            attributes: [.protectionKey: FileProtectionType.complete]
        )
        protect(directory)
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        var mutable = directory
        try? mutable.setResourceValues(values)
    }

    /// Export staging mirrors diagnostics: owner-only directory and snapshot,
    /// complete file protection where available, and no backup inclusion.
    private func prepareExportDirectory() throws {
        try fileManager.createDirectory(
            at: exportDirectory,
            withIntermediateDirectories: true
        )
        try? fileManager.setAttributes(
            [.posixPermissions: 0o700],
            ofItemAtPath: exportDirectory.path
        )
        protect(exportDirectory)
    }

    private func protect(_ url: URL) {
        #if os(iOS)
        try? fileManager.setAttributes(
            [.protectionKey: FileProtectionType.complete],
            ofItemAtPath: url.path
        )
        #endif
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        var mutable = url
        try? mutable.setResourceValues(values)
    }

    private func fileSize(at url: URL) -> Int {
        (try? fileManager.attributesOfItem(atPath: url.path)[.size] as? Int) ?? 0
    }
}

private extension NSLock {
    func locked<T>(_ body: () throws -> T) rethrows -> T {
        lock()
        defer { unlock() }
        return try body()
    }
}
