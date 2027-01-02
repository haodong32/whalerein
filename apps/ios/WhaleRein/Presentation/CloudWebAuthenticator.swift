// Native system authentication sheet for the hosted Cloud page.
//
// ASWebAuthenticationSession keeps the credential experience in an isolated
// system browser and returns the exact callback URL to the app. The model only
// sees completion; it never builds credential UI.

import AuthenticationServices
import UIKit

@MainActor
protocol CloudWebAuthenticator: AnyObject {
    /// `ephemeral` ignores the shared browser session so the next sign-in can
    /// choose a different account. The shared session is kept for the ordinary
    /// path, which lets an already signed-in provider account return in one tap.
    func authenticate(
        url: URL,
        callbackURLScheme: String,
        ephemeral: Bool,
        completion: @escaping @MainActor (URL?, Error?) -> Void
    )
    func cancel()
}

func cloudAuthenticationWasCancelled(_ error: Error) -> Bool {
    let error = error as NSError
    return error.domain == ASWebAuthenticationSessionErrorDomain
        && error.code == ASWebAuthenticationSessionError.canceledLogin.rawValue
}

@MainActor
protocol WebAuthenticationSessionControlling: AnyObject {
    var presentationContextProvider: (any ASWebAuthenticationPresentationContextProviding)? { get set }
    var prefersEphemeralWebBrowserSession: Bool { get set }
    @discardableResult func start() -> Bool
    func cancel()
}

extension ASWebAuthenticationSession: WebAuthenticationSessionControlling {}

@MainActor
final class WebAuthenticationSessionRunner: NSObject, CloudWebAuthenticator,
    ASWebAuthenticationPresentationContextProviding
{
    typealias SessionFactory = @MainActor (
        _ url: URL,
        _ callbackURLScheme: String,
        _ completionHandler: @escaping ASWebAuthenticationSession.CompletionHandler
    ) -> any WebAuthenticationSessionControlling

    private let makeSession: SessionFactory
    private var session: (any WebAuthenticationSessionControlling)?

    init(
        makeSession: @escaping SessionFactory = { url, callbackURLScheme, completionHandler in
            ASWebAuthenticationSession(
                url: url,
                callbackURLScheme: callbackURLScheme,
                completionHandler: completionHandler
            )
        }
    ) {
        self.makeSession = makeSession
    }

    @MainActor
    private final class OneShotCompletion {
        private var didComplete = false
        private var completion: (@MainActor (URL?, Error?) -> Void)?

        init(_ completion: @escaping @MainActor (URL?, Error?) -> Void) {
            self.completion = completion
        }

        func complete(callbackURL: URL?, error: Error?) {
            guard !didComplete else { return }
            didComplete = true
            let handler = completion
            completion = nil
            handler?(callbackURL, error)
        }
    }

    func authenticate(
        url: URL,
        callbackURLScheme: String,
        ephemeral: Bool,
        completion: @escaping @MainActor (URL?, Error?) -> Void
    ) {
        session?.cancel()
        weak var createdSession: (any WebAuthenticationSessionControlling)?
        let oneShot = OneShotCompletion(completion)
        let session = makeSession(url, callbackURLScheme) { [weak self] callbackURL, error in
            Task { @MainActor [weak self] in
                if let self, self.session === createdSession {
                    self.session = nil
                }
                oneShot.complete(callbackURL: callbackURL, error: error)
            }
        }
        createdSession = session
        session.presentationContextProvider = self
        // The shared session resumes the provider's signed-in account. An
        // explicit "use another account" request starts from a clean sheet.
        session.prefersEphemeralWebBrowserSession = ephemeral
        self.session = session
        if !session.start() {
            self.session = nil
            let error = NSError(
                domain: ASWebAuthenticationSessionErrorDomain,
                code: ASWebAuthenticationSessionError.presentationContextNotProvided.rawValue
            )
            oneShot.complete(callbackURL: nil, error: error)
        }
    }

    func cancel() {
        session?.cancel()
        session = nil
    }

    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let windows = scenes.flatMap(\.windows)
        if let key = windows.first(where: \.isKeyWindow) {
            return key
        }
        return scenes.first?.windows.first ?? ASPresentationAnchor()
    }
}
