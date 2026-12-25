package com.whalerein.android.corebridge.appstate

import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.AppRetainedMutation
import com.whalerein.android.corebridge.MutationStatus
import com.whalerein.android.corebridge.RetainedMutationKind
import com.whalerein.android.corebridge.StoreSnapshot
import com.whalerein.android.state.conversation.CreateSessionInput
import com.whalerein.android.state.conversation.CreateSessionUiState
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class SessionCreateControllerImplTest {
    @Test
    fun `create returns the confirmed session identity`() = runBlocking {
        val bridge = AppControllerBridge.scenario("sessions.multi-workspace")
        val controller = SessionCreateControllerImpl(bridge)
        try {
            controller.create(
                HostRef(InstanceId("local"), HostId("host-local")),
                CreateSessionInput(),
            )
            val created = withTimeout(5_000) {
                controller.state.first { it is CreateSessionUiState.Created }
            } as CreateSessionUiState.Created
            assertTrue(created.session.sessionId.value.startsWith("session-created"))
            controller.reset()
            // Any subsequent SessionManagement update (e.g. viewing session details) must not re-emit Created.
            bridge.dispatch(
                com.whalerein.android.corebridge.AppAction.LoadSessionDetails(
                    com.whalerein.android.corebridge.SessionRef("host-local", "session-a"),
                ),
            )
            kotlinx.coroutines.delay(150)
            org.junit.jupiter.api.Assertions.assertEquals(
                CreateSessionUiState.Idle,
                controller.state.value,
                "reset must clear scope so later session management snapshots do not re-emit Created",
            )
        } finally {
            controller.close()
            bridge.close()
        }
    }

    @Test
    fun `create emits the retained identity after a scope change clears the slot`() = runBlocking {
        val bridge = AppControllerBridge.scenario("sessions.multi-workspace")
        val controller = SessionCreateControllerImpl(bridge)
        val entered = CompletableDeferred<Unit>()
        val release = CompletableDeferred<Unit>()
        bridge.dispatchBefore = { action ->
            if (action is AppAction.CreateSession) {
                entered.complete(Unit)
                release.await()
            }
        }
        try {
            controller.create(
                HostRef(InstanceId("local"), HostId("host-local")),
                CreateSessionInput(),
            )
            withTimeout(5_000) { entered.await() }
            val base = bridge.sessionManagementSnapshot()!!
            val retained = AppRetainedMutation(
                kind = "create",
                mutation = RetainedMutationKind.CREATE,
                hostId = "host-local",
                sessionId = "session-created-retained",
            )
            val snapshot = base.copy(
                revision = base.revision + 10uL,
                create = base.create.copy(status = MutationStatus.IDLE, sessionId = null, error = null),
                retainedMutation = retained,
            )
            val field = bridge.javaClass.getDeclaredField("_snapshot").apply { isAccessible = true }
            @Suppress("UNCHECKED_CAST")
            (field.get(bridge) as MutableStateFlow<StoreSnapshot?>).value =
                StoreSnapshot.SessionManagement(snapshot)
            val created = withTimeout(5_000) {
                controller.state.first { it is CreateSessionUiState.Created }
            } as CreateSessionUiState.Created
            assertTrue(created.session.sessionId.value == "session-created-retained")
        } finally {
            bridge.dispatchBefore = null
            release.complete(Unit)
            controller.close()
            bridge.close()
        }
    }
}
