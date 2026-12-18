package com.whalerein.android.state.access

import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.DiagnosticLevel
import com.whalerein.android.state.core.DiagnosticSink
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.core.Route
import com.whalerein.android.state.core.ScreenModel
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch

data class DirectoryUiState(
    val loading: Boolean = true,
    val hosts: List<DirectoryHostView> = emptyList(),
    val activeHost: HostRef? = null,
    val session: CloudSession? = null,
    val defaultHostId: HostId? = null,
    val destination: Route? = null,
    val error: CoreFailure? = null,
    val deniedHostId: HostId? = null,
    /** A Cloud directory without an account session cannot list Hosts. */
    val needsSignIn: Boolean = false,
) {
    /**
     * Only a signed-out directory offers Standalone setup.
     *
     * A signed-in Cloud account owns the workspace: an empty Host list is a
     * normal authorized state and never reopens the Standalone path. Switching
     * service mode belongs to Profiles, not to this surface.
     */
    val standaloneSetupAvailable: Boolean get() = needsSignIn
}

/**
 * Presents the Cloud directory.
 *
 * Presence, grant readiness and connection state stay separate. Only a Host
 * whose grant Core confirms as ready can set [DirectoryUiState.destination];
 * a denial never silently substitutes another Host.
 */
class DirectoryViewModel(
    instance: InstanceId,
    private val directory: DirectoryPort,
    private val profiles: ProfilePort,
    private val diagnostics: DiagnosticSink,
    private val dispatcher: CoroutineDispatcher = Dispatchers.Default,
) : ScreenModel<DirectoryUiState>(DirectoryUiState()) {

    @Volatile
    private var instance: InstanceId = instance

    /** Set before launch so a second tap cannot start another activation. */
    @Volatile
    private var standaloneRequestInFlight = false

    init {
        scope.launch(dispatcher) {
            loadInternal()
        }
    }

    fun refresh() {
        scope.launch(dispatcher) {
            rebindToActiveProfile()
            loadInternal()
        }
    }

    /**
     * Rebinds this directory to the active profile when it changed underneath.
     *
     * A successful Standalone activation switches the Core instance while this
     * entry is still alive. Returning to it must not keep showing the previous
     * Cloud directory, so a changed active profile clears the old hosts,
     * session, default and pending destination before the next read.
     */
    fun syncActiveProfile() {
        scope.launch(dispatcher) {
            if (rebindToActiveProfile()) loadInternal()
        }
    }

    fun connect(hostId: HostId) {
        scope.launch(dispatcher) {
            val host = state.value.hosts.firstOrNull { it.hostId == hostId }
            if (host == null) {
                deny(hostId, CoreFailure("host_unknown", "That Host is not in the directory."))
                return@launch
            }
            if (!host.connectable) {
                deny(hostId, unavailableFailure(host.availability))
                return@launch
            }
            setState(state.value.copy(error = null, deniedHostId = null))
            val result = guardedPortCall(diagnostics, AccessStage.Transport, "directory_connect", instance) {
                directory.connect(instance, hostId)
            }
            when (result) {
                is Outcome.Success -> {
                    val connection = result.value
                    if (connection.host.availability != HostAvailability.Ready ||
                        !connection.host.connectable ||
                        !connection.host.online
                    ) {
                        deny(hostId, unavailableFailure(connection.host.availability))
                        return@launch
                    }
                    val hostRef = HostRef(instance, hostId)
                    setState(
                        state.value.copy(
                            activeHost = hostRef,
                            session = connection.session,
                            destination = Route.HostSessions(hostRef),
                            error = null,
                            deniedHostId = null,
                        ),
                    )
                    diagnostics.accessEvent(
                        level = DiagnosticLevel.Info,
                        event = "transport_host_opened",
                        stage = AccessStage.Transport,
                        instanceId = instance,
                    )
                }

                else -> {
                    val failure = result.asFailure()
                    deny(hostId, failure)
                    diagnostics.accessEvent(
                        level = DiagnosticLevel.Warn,
                        event = "transport_host_connect_failed",
                        stage = AccessStage.Transport,
                        code = failure.code,
                        instanceId = instance,
                    )
                }
            }
        }
    }

    fun selectDefault(hostId: HostId) {
        scope.launch(dispatcher) {
            val host = state.value.hosts.firstOrNull { it.hostId == hostId }
            if (host == null) {
                setState(
                    state.value.copy(
                        error = CoreFailure("host_unknown", "That Host is not in the directory."),
                    ),
                )
                return@launch
            }
            if (!host.connectable || host.availability != HostAvailability.Ready) {
                setState(
                    state.value.copy(
                        error = CoreFailure(
                            "default_unauthorized",
                            "Choose an authorized Host as the default.",
                        ),
                    ),
                )
                diagnostics.accessEvent(
                    level = DiagnosticLevel.Warn,
                    event = "transport_default_rejected",
                    stage = AccessStage.Transport,
                    code = "default_unauthorized",
                    instanceId = instance,
                )
                return@launch
            }
            val result = guardedPortCall(diagnostics, AccessStage.Transport, "directory_default", instance) {
                directory.selectDefault(instance, hostId)
            }
            when (result) {
                is Outcome.Success -> {
                    setState(
                        state.value.copy(
                            defaultHostId = result.value.hostId,
                            error = null,
                        ),
                    )
                    diagnostics.accessEvent(
                        level = DiagnosticLevel.Info,
                        event = "transport_default_selected",
                        stage = AccessStage.Transport,
                        instanceId = instance,
                    )
                }

                else -> setState(
                    state.value.copy(
                        error = result.asFailure(),
                    ),
                )
            }
        }
    }

    fun clearError() {
        setState(state.value.copy(error = null, deniedHostId = null))
    }

    /**
     * Activates the local Standalone profile, then opens Standalone setup.
     *
     * Pairing is a Standalone-only Core action, so a signed-out directory that
     * still points at the Cloud instance must switch profile first. A failed
     * or missing profile leaves [DirectoryUiState.destination] clear and
     * reports the failure instead of navigating into a rejected pairing.
     */
    fun openStandalone() {
        if (standaloneRequestInFlight) return
        standaloneRequestInFlight = true
        scope.launch(dispatcher) {
            try {
                setState(state.value.copy(error = null, deniedHostId = null))
                val failure = ensureStandaloneProfileActive(profiles, diagnostics)
                if (failure == null) {
                    setState(
                        state.value.copy(
                            destination = Route.StandaloneSetup,
                            error = null,
                        ),
                    )
                } else {
                    diagnostics.accessEvent(
                        level = DiagnosticLevel.Warn,
                        event = "directory_standalone_activation_failed",
                        stage = AccessStage.Profile,
                        code = failure.code,
                    )
                    setState(state.value.copy(destination = null, error = failure))
                }
            } finally {
                standaloneRequestInFlight = false
            }
        }
    }

    /**
     * Clears the pending route once the shell has navigated to it.
     *
     * A retained destination would re-fire when this directory entry re-enters
     * composition after the user presses back.
     */
    fun consumeDestination() {
        setState(state.value.copy(destination = null))
    }

    /** Returns true when the directory was rebound to a different profile. */
    private suspend fun rebindToActiveProfile(): Boolean {
        val active = guardedPortCall(
            diagnostics,
            AccessStage.Profile,
            "directory_active_profile",
            instance,
        ) {
            profiles.active()
        }.valueOrNull() ?: return false
        if (active.instance == instance) return false
        instance = active.instance
        setState(DirectoryUiState(loading = true))
        diagnostics.accessEvent(
            level = DiagnosticLevel.Info,
            event = "directory_instance_rebound",
            stage = AccessStage.Profile,
            instanceId = active.instance,
        )
        return true
    }

    private suspend fun loadInternal() {
        setState(state.value.copy(loading = true, error = null))
        val result = guardedPortCall(diagnostics, AccessStage.Transport, "directory_list", instance) {
            directory.list(instance)
        }
        if (result is Outcome.Failure && isSignedOut(result.failure)) {
            val session = guardedPortCall(
                diagnostics,
                AccessStage.Transport,
                "directory_current_session",
                instance,
            ) {
                directory.currentSession(instance)
            }
            if (session.valueOrNull() == null) {
                diagnostics.accessEvent(
                    level = DiagnosticLevel.Info,
                    event = "directory_sign_in_required",
                    stage = AccessStage.Transport,
                    instanceId = instance,
                )
                setState(
                    state.value.copy(
                        loading = false,
                        hosts = emptyList(),
                        session = null,
                        destination = null,
                        error = null,
                        needsSignIn = true,
                    ),
                )
                return
            }
        }
        when (result) {
            is Outcome.Success -> {
                val session = guardedPortCall(
                    diagnostics,
                    AccessStage.Transport,
                    "directory_current_session",
                    instance,
                ) {
                    directory.currentSession(instance)
                }
                setState(
                    state.value.copy(
                        loading = false,
                        hosts = result.value,
                        session = session.valueOrNull() ?: state.value.session,
                        error = null,
                        needsSignIn = false,
                    ),
                )
            }

            else -> setState(
                state.value.copy(
                    loading = false,
                    error = result.asFailure(),
                ),
            )
        }
    }

    private fun isSignedOut(failure: CoreFailure): Boolean =
        failure.code == "security" || failure.code == "unauthorized"

    private fun deny(hostId: HostId, failure: CoreFailure) {
        setState(
            state.value.copy(
                destination = null,
                deniedHostId = hostId,
                error = failure,
            ),
        )
    }

    private fun unavailableFailure(availability: HostAvailability): CoreFailure = when (availability) {
        HostAvailability.Ready -> CoreFailure("host_unavailable", "The Host is not reachable.")
        HostAvailability.NoGrant -> CoreFailure("host_no_grant", "This device has no grant for that Host.")
        HostAvailability.Offline -> CoreFailure("host_offline", "That Host is offline.")
        HostAvailability.AuthorizationUnavailable -> CoreFailure(
            "host_authorization_unavailable",
            "Authorization for that Host could not be checked.",
        )
        HostAvailability.Unknown -> CoreFailure("host_unknown_state", "The Host state is unknown.")
    }
}
