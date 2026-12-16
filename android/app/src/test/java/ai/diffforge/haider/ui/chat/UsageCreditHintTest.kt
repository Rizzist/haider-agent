package ai.diffforge.haider.ui.chat

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class UsageCreditHintTest {
    @Test
    fun offeredCreditPointsToNativeAccounts() {
        val hint = usageCreditHint(true)
        assertTrue(hint.contains("Accounts screen"))
        assertTrue(hint.contains("approval required"))
        assertFalse(hint.contains("/usage"))
    }

    @Test
    fun noOfferAddsNoCreditRemedy() {
        assertEquals("", usageCreditHint(false))
    }
}
