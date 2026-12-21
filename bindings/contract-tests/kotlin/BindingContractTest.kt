// Binding contract test, Kotlin side.
//
// Execution: this file compiles against the Kotlin Binding Set (uniffi.zingo)
// and JUnit 4. The Gradle library under bindings/android adds this directory
// as a test source, and binding-layer-android.yaml runs it with
// testReleaseUnitTest. A JVM unit test loads no native library, so the test
// reads only what the generated Kotlin declares.

package uniffi.zingo.contract

import org.junit.Assert.assertEquals
import org.junit.Test
import uniffi.zingo.UplinkSeverity
import uniffi.zingo.UplinkStatus

class BindingContractTest {
    @Test
    fun theUplinkEnumsCarryTheExportedVariantsInOrder() {
        assertEquals(
            listOf("GOOD", "WARN", "BAD"),
            UplinkSeverity.values().map { it.name },
        )
        assertEquals(
            listOf(
                "CONNECTING",
                "FAST",
                "CONNECTED",
                "DEGRADED",
                "SLOW",
                "INTERMITTENT",
                "SERVER_OVERLOADED",
                "SERVER_OFFLINE",
                "NO_CONNECTION",
            ),
            UplinkStatus.values().map { it.name },
        )
    }
}
