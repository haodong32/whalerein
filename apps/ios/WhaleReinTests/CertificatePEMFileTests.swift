// CA file-picker reading: the importers must surface a readable error instead
// of returning silently when the picked file cannot be read or decoded.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Certificate PEM file reader")
struct CertificatePEMFileTests {
    private func temporaryFile(bytes: [UInt8]) throws -> URL {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinCA-\(UUID().uuidString).pem")
        try Data(bytes).write(to: url)
        return url
    }

    @Test("a UTF-8 PEM file is returned as text")
    func readablePEMIsReturned() throws {
        let text = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"
        let url = try temporaryFile(bytes: Array(text.utf8))
        defer { try? FileManager.default.removeItem(at: url) }

        #expect(CertificatePEMFile.read(.success([url])) == .pem(text))
    }

    @Test("an unreadable file is reported invalid instead of being ignored")
    func unreadableFileIsInvalid() {
        let missing = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinCA-missing-\(UUID().uuidString).pem")
        #expect(CertificatePEMFile.read(.success([missing])) == .invalid)
    }

    @Test("a non-UTF8 file is reported invalid instead of being ignored")
    func nonUTF8FileIsInvalid() throws {
        let url = try temporaryFile(bytes: [0xFF, 0xFE, 0x00, 0x01])
        defer { try? FileManager.default.removeItem(at: url) }

        #expect(CertificatePEMFile.read(.success([url])) == .invalid)
    }

    @Test("an empty file is reported invalid instead of being ignored")
    func emptyFileIsInvalid() throws {
        let url = try temporaryFile(bytes: Array("   \n\t".utf8))
        defer { try? FileManager.default.removeItem(at: url) }

        #expect(CertificatePEMFile.read(.success([url])) == .invalid)
    }

    @Test("a cancelled file picker shows no error")
    func cancelledPickerIsNotAnError() {
        let cancelled = NSError(domain: NSCocoaErrorDomain, code: NSUserCancelledError)

        #expect(CertificatePEMFile.read(.failure(cancelled)) == .cancelled)
    }

    @Test("any other picker failure is reported invalid")
    func pickerFailureIsInvalid() {
        let failure = NSError(domain: NSCocoaErrorDomain, code: NSFileReadUnknownError)

        #expect(CertificatePEMFile.read(.failure(failure)) == .invalid)
    }

    @Test("an empty selection is reported invalid")
    func emptySelectionIsInvalid() {
        #expect(CertificatePEMFile.read(.success([])) == .invalid)
    }
}
