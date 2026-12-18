// Scene lifecycle: the ordered owner that separates a brief inactive
// interruption from a real background suspension. A repeated notification
// coalesces, a brief inactive between background and foreground does not erase
// the pending resume, and an older transition cannot reveal content after a
// newer phase has arrived.

import Testing
@testable import WhaleRein

@Suite("Scene lifecycle")
struct SceneLifecycleTests {
    @Test("repeated notifications coalesce into one transition")
    func repeatedNotificationsCoalesce() {
        var scene = AppSceneLifecycle()
        #expect(scene.accept(.active) == nil)

        let inactive = scene.accept(.inactive)
        #expect(inactive?.generation == 1)
        #expect(scene.accept(.inactive) == nil)

        let background = scene.accept(.background)
        #expect(background?.generation == 2)
        #expect(background?.resumesObservation == false)
        #expect(scene.accept(.background) == nil)
        #expect(scene.observationSuspended)

        let active = scene.accept(.active)
        #expect(active?.generation == 3)
        #expect(active?.resumesObservation == true)
        #expect(scene.accept(.active) == nil)
        #expect(scene.observationSuspended)
        #expect(!scene.isActiveAndResumed)

        // A newer notification invalidates the older transition.
        #expect(!scene.isCurrent(background!))
        scene.observationDidResume()
        #expect(!scene.observationSuspended)
        #expect(scene.isActiveAndResumed)
    }

    @Test("a brief inactive notification preserves the pending background resume")
    func briefInactiveKeepsPendingResume() {
        var scene = AppSceneLifecycle()
        _ = scene.accept(.background)
        let inactive = scene.accept(.inactive)
        #expect(inactive?.resumesObservation == false)
        #expect(scene.observationSuspended)

        let active = scene.accept(.active)
        #expect(active?.resumesObservation == true)
        #expect(!scene.isActiveAndResumed)
        #expect(scene.isCurrent(active!))
    }

    @Test("a stale transition is no longer current after a newer phase arrives")
    func staleTransitionIsNotCurrent() {
        var scene = AppSceneLifecycle()
        _ = scene.accept(.background)
        let resume = scene.accept(.active)
        let backgroundAgain = scene.accept(.background)

        #expect(!scene.isCurrent(resume!))
        #expect(scene.isCurrent(backgroundAgain!))
        #expect(scene.observationSuspended)
        #expect(!scene.isActiveAndResumed)
    }

    @Test("a runtime replacement resolves only an active foreground suspension")
    func replacementReconcilesOnlyActiveSuspension() {
        var scene = AppSceneLifecycle()
        _ = scene.accept(.background)
        let backgroundReconciled = scene.reconcileAfterRuntimeReplacement()
        #expect(!backgroundReconciled)
        #expect(scene.observationSuspended)

        _ = scene.accept(.inactive)
        let inactiveReconciled = scene.reconcileAfterRuntimeReplacement()
        #expect(!inactiveReconciled)
        #expect(scene.observationSuspended)

        _ = scene.accept(.active)
        let activeReconciled = scene.reconcileAfterRuntimeReplacement()
        #expect(activeReconciled)
        #expect(!scene.observationSuspended)
        #expect(scene.isActiveAndResumed)
    }

    @Test("a suspended runtime rebuild defers starting its watch until active")
    func suspendedRuntimeDefersObservationStart() {
        var scene = AppSceneLifecycle()
        #expect(!scene.defersObservationStart)

        _ = scene.accept(.background)
        #expect(scene.defersObservationStart)

        // A brief inactive notification between background and active keeps
        // the deferral: the pending resume, not the rebuild, owns the watch.
        _ = scene.accept(.inactive)
        #expect(scene.defersObservationStart)

        let resume = scene.accept(.active)
        #expect(resume?.resumesObservation == true)
        #expect(!scene.defersObservationStart)
    }
}
