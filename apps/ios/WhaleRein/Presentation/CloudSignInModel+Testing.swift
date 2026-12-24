// Debug-only snapshot/test seam for `CloudSignInModel`.
import WhaleReinMobile
//
// Kept out of the model file so the model stays inside its file budget; the
// seam is compiled only in Debug and every flag it stages stays `private` in
// release builds, so production callers cannot reach these states directly.

#if DEBUG
import Foundation

extension CloudSignInModel {
    /// Snapshot-fixture seam: stage a deterministic presentation state without
    /// an OAuth sheet or a Core dispatch.
    ///
    /// Debug builds only. The release surface keeps every presentation flag
    /// private, so a production caller can only reach these states through
    /// `signIn`/`signOut`/the pushed Core projection.
    func testStagePresentation(
        phase: CloudSignInPhase? = nil,
        errorCode: ErrorCode? = nil,
        directoryError: ErrorCode? = nil,
        authPresented: Bool = false,
        isSigningOut: Bool = false,
        signOutErrorCode: ErrorCode? = nil
    ) {
        transientPhase = phase
        self.errorCode = errorCode
        directoryReadErrorCode = directoryError
        self.authPresented = authPresented
        self.isSigningOut = isSigningOut
        self.signOutErrorCode = signOutErrorCode
    }
}
#endif
