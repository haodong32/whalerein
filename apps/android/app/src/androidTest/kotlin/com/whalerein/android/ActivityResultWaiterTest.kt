package com.whalerein.android

import androidx.test.ext.junit.runners.AndroidJUnit4
import com.whalerein.android.platform.ActivityResultWaiter
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class ActivityResultWaiterTest {
    @Test
    fun failedLaunchReleasesTheWaiter() = runBlocking {
        val waiter = ActivityResultWaiter<Int>()
        val failure = IllegalStateException("fixture launch failure")
        val thrown = runCatching { waiter.launch { throw failure } }.exceptionOrNull()
        assertEquals(failure, thrown)

        val result = withTimeout(5_000) { waiter.launch { waiter.complete(1) } }
        assertEquals(1, result)
    }

    @Test
    fun cancelledCallerCannotDeliverItsResultToTheNextRequest() = runBlocking {
        withTimeout(5_000) {
            val waiter = ActivityResultWaiter<Int>()
            val launched = CompletableDeferred<Unit>()
            val first = launch {
                waiter.launch { launched.complete(Unit) }
            }
            launched.await()
            first.cancelAndJoin()

            assertNull(waiter.launch { error("The previous platform result is outstanding") })
            withContext(Dispatchers.Main) { waiter.complete(1) }

            val result = waiter.launch { waiter.complete(2) }
            assertEquals(2, result)
        }
    }
}
