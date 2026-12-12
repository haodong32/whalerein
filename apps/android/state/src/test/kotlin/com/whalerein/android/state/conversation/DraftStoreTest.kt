package com.whalerein.android.state.conversation

import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.core.SessionRef
import com.whalerein.android.state.fixtures.conversation.ConversationFixtures
import com.whalerein.android.state.fixtures.conversation.FakeDraftPort
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.DisplayName
import org.junit.jupiter.api.Test

@OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)
class DraftStoreTest {
    private val session = ConversationFixtures.session()

    @Test
    @DisplayName("AC-27.draft-store claim flush and replacement fencing")
    fun claimFlushAndReplacement() = runTest {
        val port = FakeDraftPort()
        val store = DraftStore(port)
        val first = (store.claim(session) as Outcome.Success).value
        assertEquals(null, first.text)

        val firstRevision = store.update(first.lease, "first draft")
        assertTrueSuccess(store.setAndFlush(first.lease, "first draft", firstRevision))
        assertEquals("first draft", port.drafts[session])

        val second = (store.claim(session) as Outcome.Success).value
        assertEquals("first draft", second.text)

        // The old lease can no longer overwrite the replacement.
        val staleRevision = store.update(first.lease, "stale")
        assertTrueSuccess(store.setAndFlush(first.lease, "stale", staleRevision))
        assertEquals("first draft", port.drafts[session])

        val nextRevision = store.update(second.lease, "second draft")
        assertTrueSuccess(store.setAndFlush(second.lease, "second draft", nextRevision))
        assertEquals("second draft", port.drafts[session])
    }

    @Test
    @DisplayName("AC-27.draft-store conditional clear keeps newer text")
    fun conditionalClearKeepsNewerText() = runTest {
        val port = FakeDraftPort()
        val store = DraftStore(port)
        val claim = (store.claim(session) as Outcome.Success).value
        val revision = store.update(claim.lease, "newer")
        assertTrueSuccess(store.setAndFlush(claim.lease, "newer", revision))

        assertTrueSuccess(store.clearIfCurrent(claim.lease, matching = "submitted"))
        assertEquals("newer", port.drafts[session])
    }

    @Test
    @DisplayName("AC-27.draft-store a clear waits for the in-flight save")
    fun clearWaitsForInFlightSave() = runTest {
        val port = FakeDraftPort()
        val gate = CompletableDeferred<Unit>()
        port.saveGate = gate
        val store = DraftStore(port)
        val claim = (store.claim(session) as Outcome.Success).value
        val revision = store.update(claim.lease, "submitted")
        val save = launch { store.setAndFlush(claim.lease, "submitted", revision) }
        advanceUntilIdle()
        assertEquals(listOf("save-start"), port.writeOrder)

        val clear = launch { store.clearIfCurrent(claim.lease, matching = "submitted") }
        advanceUntilIdle()
        assertEquals(listOf("save-start"), port.writeOrder)

        gate.complete(Unit)
        advanceUntilIdle()
        save.join()
        clear.join()
        assertEquals(listOf("save-start", "save-finish", "clear"), port.writeOrder)
        assertNull(port.drafts[session])
    }

    @Test
    @DisplayName("clearIfCurrent does not erase newer text typed while port.clear is suspended")
    fun clearIfCurrentKeepsTextTypedDuringSuspendedClear() = runTest {
        val backing = FakeDraftPort()
        val clearEntered = CompletableDeferred<Unit>()
        val clearRelease = CompletableDeferred<Unit>()
        val gatedPort = object : DraftPort by backing {
            override suspend fun clear(scope: SessionRef): Outcome<Unit> {
                clearEntered.complete(Unit)
                clearRelease.await()
                return backing.clear(scope)
            }
        }
        val store = DraftStore(gatedPort)
        val claim = (store.claim(session) as Outcome.Success).value
        store.update(claim.lease, "submitted")

        val clearing = launch { store.clearIfCurrent(claim.lease, matching = "submitted") }
        clearEntered.await()

        // User starts typing a new draft while the previous send's clear is in flight.
        store.update(claim.lease, "new draft")
        clearRelease.complete(Unit)
        clearing.join()
        backing.drafts[session] = "new draft"

        // entry.text must still be "new draft", NOT overwritten to "" by the stale clear.
        // Therefore clearIfCurrent(matching = "new draft") must match and clear it.
        val secondClear = launch { store.clearIfCurrent(claim.lease, matching = "new draft") }
        advanceUntilIdle()
        secondClear.join()
        assertNull(
            backing.drafts[session],
            "stale clearIfCurrent overwrote in-memory draft text with empty string",
        )
    }

    private fun assertTrueSuccess(outcome: Outcome<Unit>) {
        check(outcome is Outcome.Success) { "expected success, got $outcome" }
    }
}
