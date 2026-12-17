package com.whalerein.android.state.access

import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.DiagnosticLevel
import com.whalerein.android.state.core.DiagnosticSink
import com.whalerein.android.state.core.InstanceKind
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.core.Route
import com.whalerein.android.state.core.ScreenModel
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch

data class WelcomeUiState(
    val loading: Boolean = true,
    val freshInstall: Boolean = false,
    val activeProfile: Profile? = null,
    val profiles: List<Profile> = emptyList(),
    val defaultRoute: Route = Route.SignIn,
    val choices: List<Route> = listOf(Route.SignIn, Route.StandaloneSetup),
    val destination: Route? = null,
    val error: CoreFailure? = null,
)

/**
 * Chooses the first screen for the current installation.
 *
 * A fresh install defaults to official Cloud, never to a device-code or local
 * credential form. A signed-out, unpaired or expired profile keeps an explicit
 * route choice instead of silently reusing stale authorization.
 */
class WelcomeViewModel(
    private val profiles: ProfilePort,
    private val startup: StartupPort,
    private val diagnostics: DiagnosticSink,
    private val dispatcher: CoroutineDispatcher = Dispatchers.Default,
) : ScreenModel<WelcomeUiState>(WelcomeUiState()) {

    /** Set before launch so a second tap cannot start another activation. */
    @Volatile
    private var standaloneActivationInFlight = false

    init {
        scope.launch(dispatcher) {
            loadInternal()
        }
    }

    fun choose(route: Route) {
        if (route !in state.value.choices) {
            setState(
                state.value.copy(
                    error = CoreFailure("route_not_available", "That entry is not available."),
                ),
            )
            return
        }
        // Pairing only works on the Standalone instance, so the choice must
        // activate that profile before the route is allowed to open.
        if (route == Route.StandaloneSetup &&
            state.value.activeProfile?.kind != InstanceKind.Standalone
        ) {
            if (standaloneActivationInFlight) return
            standaloneActivationInFlight = true
            scope.launch(dispatcher) {
                try {
                    val failure = activateStandaloneProfile()
                    if (failure == null) {
                        applyChoice(route)
                    } else {
                        diagnostics.accessEvent(
                            level = DiagnosticLevel.Warn,
                            event = "startup_standalone_activation_failed",
                            stage = AccessStage.Startup,
                            code = failure.code,
                        )
                        setState(state.value.copy(destination = null, error = failure))
                    }
                } finally {
                    standaloneActivationInFlight = false
                }
            }
            return
        }
        applyChoice(route)
    }

    private fun applyChoice(route: Route) {
        setState(state.value.copy(destination = route, error = null))
        diagnostics.accessEvent(
            level = DiagnosticLevel.Info,
            event = "startup_welcome_choice",
            stage = AccessStage.Startup,
            code = routeCode(route),
        )
    }

    private suspend fun activateStandaloneProfile(): CoreFailure? =
        ensureStandaloneProfileActive(
            profiles = profiles,
            diagnostics = diagnostics,
            knownProfiles = state.value.profiles,
        )

    fun continueWithCloud() {
        choose(state.value.defaultRoute)
    }

    /**
     * Clears the pending route once the shell has navigated to it.
     *
     * A retained destination would re-fire and bounce the user forward again
     * when this entry re-enters composition after a back press.
     */
    fun consumeDestination() {
        setState(state.value.copy(destination = null))
    }

    private suspend fun loadInternal() {
        setState(state.value.copy(loading = true, error = null))
        val listed = guardedPortCall(diagnostics, AccessStage.Startup, "welcome_profiles") {
            profiles.list()
        }
        val activeResult = guardedPortCall(diagnostics, AccessStage.Startup, "welcome_active_profile") {
            profiles.active()
        }
        if (listed !is Outcome.Success || activeResult !is Outcome.Success) {
            val failure = if (listed !is Outcome.Success) listed.asFailure() else activeResult.asFailure()
            setState(
                state.value.copy(
                    loading = false,
                    freshInstall = false,
                    error = failure,
                ),
            )
            diagnostics.accessEvent(
                level = DiagnosticLevel.Warn,
                event = "startup_welcome_unavailable",
                stage = AccessStage.Startup,
                code = failure.code,
            )
            return
        }
        val allProfiles = listed.value
        val active = activeResult.value
        val freshInstall = allProfiles.isEmpty() && active == null
        val route = decideRoute(active, freshInstall)
        val choices = buildList {
            add(route)
            if (route != Route.SignIn) add(Route.SignIn)
            if (route != Route.StandaloneSetup) add(Route.StandaloneSetup)
            if (!freshInstall) add(Route.Profiles)
        }.distinct()
        setState(
            state.value.copy(
                loading = false,
                freshInstall = freshInstall,
                activeProfile = active,
                profiles = allProfiles,
                defaultRoute = route,
                choices = choices,
                destination = null,
                error = null,
            ),
        )
        diagnostics.accessEvent(
            level = DiagnosticLevel.Info,
            event = "startup_welcome_ready",
            stage = AccessStage.Startup,
            code = when {
                freshInstall -> "fresh_install"
                route == Route.SignIn -> "signed_out"
                route == Route.StandaloneSetup -> "unpaired_standalone"
                else -> "authorized"
            },
        )
    }

    private suspend fun decideRoute(active: Profile?, freshInstall: Boolean): Route {
        if (freshInstall || active == null) return Route.SignIn
        return when (active.kind) {
            InstanceKind.Cloud -> {
                val snapshot = guardedPortCall(diagnostics, AccessStage.Startup, "welcome_restore") {
                    startup.restore(active.instance)
                }.valueOrNull()
                when (snapshot?.authorization) {
                    StartupAuthorization.Authorized,
                    null -> Route.Directory

                    StartupAuthorization.SignedOut,
                    StartupAuthorization.Expired,
                    StartupAuthorization.Revoked,
                    StartupAuthorization.Unavailable -> Route.SignIn

                    StartupAuthorization.Unpaired -> Route.StandaloneSetup
                }
            }

            InstanceKind.Standalone -> {
                val snapshot = guardedPortCall(diagnostics, AccessStage.Startup, "welcome_restore") {
                    startup.restore(active.instance)
                }.valueOrNull()
                if (snapshot?.authorization == StartupAuthorization.Unpaired) {
                    Route.StandaloneSetup
                } else {
                    Route.Directory
                }
            }
        }
    }

    private fun routeCode(route: Route): String = when (route) {
        Route.SignIn -> "sign_in"
        Route.Directory -> "directory"
        Route.StandaloneSetup -> "standalone_setup"
        Route.Profiles -> "profiles"
        else -> "other"
    }
}
