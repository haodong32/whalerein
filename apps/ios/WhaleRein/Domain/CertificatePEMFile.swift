// Reads a user-picked PEM certificate file for the self-signed-CA importers.
//
// `fileImporter` hands back a security-scoped URL; the importers previously
// returned silently when the file could not be read or decoded, so a failed
// pick looked identical to a no-op. The decision lives here (not in the views)
// so both the pairing CA sheet and the Settings CA section surface the same
// error copy and the rule is unit-testable without a file picker.

import Foundation

enum CertificatePEMFile {
    enum ReadResult: Equatable {
        case pem(String)
        /// The file could not be read, decoded or is empty; the caller shows the
        /// existing configuration error copy instead of returning silently.
        case invalid
        /// The user dismissed the system file picker; no error is shown.
        case cancelled
    }

    static func read(_ result: Result<[URL], Error>) -> ReadResult {
        switch result {
        case .failure(let error):
            if (error as NSError).code == NSUserCancelledError { return .cancelled }
            return .invalid
        case .success(let urls):
            guard let url = urls.first else { return .invalid }
            return read(url)
        }
    }

    static func read(_ url: URL) -> ReadResult {
        let access = url.startAccessingSecurityScopedResource()
        defer {
            if access { url.stopAccessingSecurityScopedResource() }
        }
        guard let data = try? Data(contentsOf: url),
              let text = String(data: data, encoding: .utf8) else {
            return .invalid
        }
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return .invalid
        }
        return .pem(text)
    }
}
