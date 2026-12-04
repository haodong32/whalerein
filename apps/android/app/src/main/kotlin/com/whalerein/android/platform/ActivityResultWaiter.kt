package com.whalerein.android.platform

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** One Activity Result launcher, serialized on the main thread. */
internal class ActivityResultWaiter<T> {
    private var awaitingResult = false
    private var pending: CompletableDeferred<T>? = null

    fun complete(value: T) {
        awaitingResult = false
        pending?.complete(value)
    }

    suspend fun launch(block: () -> Unit): T? = withContext(Dispatchers.Main.immediate) {
        if (awaitingResult || pending != null) return@withContext null
        val deferred = CompletableDeferred<T>()
        pending = deferred
        try {
            awaitingResult = true
            try {
                block()
            } catch (error: Exception) {
                awaitingResult = false
                throw error
            }
            deferred.await()
        } finally {
            // A canceled caller no longer owns the result. The platform
            // launch stays outstanding until its callback arrives, so an
            // old result cannot be delivered to a new request.
            pending = null
        }
    }
}
