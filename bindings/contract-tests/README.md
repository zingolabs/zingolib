# Binding contract tests

Tests that compile against the generated Binding Sets, so a change that
breaks either one fails the pull request that makes it.

- **Kotlin**: `kotlin/BindingContractTest.kt`, compiled against the Kotlin
  Binding Set and JUnit 4. The Gradle library under `bindings/android` adds
  this directory as a test source, and the package job of
  `.github/workflows/binding-layer-android.yaml` runs it with
  `testReleaseUnitTest` against the Binding Set the AAR ships. Gradle
  requires the executed test count to equal the number of `@Test` methods.
- **Swift**: `swift/BindingContractTests.swift`, an XCTest in the test-only
  package `Package.swift`, which depends on the shipped package under
  `bindings/swift`. The iOS plan of `build-binding-layer` ends by running it
  on an iOS simulator, so `.github/workflows/binding-layer-ios.yaml` runs it
  on every build. The builder requires the executed test count that
  xcodebuild reports to equal the suite's size. The test binary also links
  `app-personalities/`, a C++ throw and an Objective-C throw, so it carries
  the `__gxx_personality_v0` and `__objc_personality_v0` routines an app
  brings beside the archive's `rust_eh_personality`.
