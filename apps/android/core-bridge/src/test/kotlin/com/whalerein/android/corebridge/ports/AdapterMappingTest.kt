package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.BridgeFailure
import com.whalerein.android.corebridge.BridgeFailure.ProtocolVersionIncompatible
import com.whalerein.android.state.core.CoreFailure
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.DisplayName
import org.junit.jupiter.api.Test

class AdapterMappingTest {
    @Test
    @DisplayName("binding failures map to redacted typed codes")
    fun `failure mapping`() {
        assertEquals("invalid_input", BridgeFailure.InvalidInput("x").toCoreFailure().code)
        assertEquals("host_offline", BridgeFailure.HostOffline("x").toCoreFailure().code)
        assertEquals("timeout", BridgeFailure.Timeout("x").toCoreFailure().code)
        val quota = BridgeFailure.QuotaExhausted("x").toCoreFailure()
        assertEquals("quota_exhausted", quota.code)
        assertTrue(!quota.retryable)
        assertTrue(quota.message.contains("traffic allowance"))
        assertTrue(quota.code != BridgeFailure.Unavailable("x").toCoreFailure().code)
        assertEquals(
            "protocol_incompatible",
            ProtocolVersionIncompatible("x").toCoreFailure().code,
        )
        assertTrue(IllegalStateException("boom").toCoreFailure().code == "internal")
        assertEquals(
            CoreFailure("security", "The operation was blocked for security.").code,
            BridgeFailure.Security("x").toCoreFailure().code,
        )
    }
}
