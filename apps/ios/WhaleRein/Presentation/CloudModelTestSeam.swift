// Debug-only snapshot/test seam for the Cloud sign-in presentation.
//
// A distinct helper rather than an extension on `CloudSignInModel`: an
// extension file would count toward the model's file-group budget, and the
// flags this stages are fixture-only presentation state rather than model
// behavior. The seam is compiled only in Debug, so the release surface keeps
// every presentation flag private and a production caller can only reach these
// states through `signIn`/`signOut`/the pushed Core projection.

#if DEBUG
import Foundation
import WhaleReinMobile

/// Snapshot-fixture seam: stage a deterministic presentation state without an
/// OAuth sheet or a Core dispatch.
@MainActor
enum CloudModelTestSeam {
    static func stagePresentation(
        _ model: CloudSignInModel,
        phase: CloudSignInPhase? = nil,
        errorCode: ErrorCode? = nil,
        directoryError: ErrorCode? = nil,
        authPresented: Bool = false,
        isSigningOut: Bool = false,
        signOutErrorCode: ErrorCode? = nil
    ) {
        model.transientPhase = phase
        model.errorCode = errorCode
        model.directory.readErrorCode = directoryError
        model.authPresented = authPresented
        model.isSigningOut = isSigningOut
        model.signOutErrorCode = signOutErrorCode
    }
}
#endif
