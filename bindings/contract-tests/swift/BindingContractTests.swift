// Binding contract tests, Swift side.
//
// Execution: compiles against the Swift Binding Set through the test-only
// package beside this directory, which depends on the shipped package under
// bindings/swift. The iOS plan of build-binding-layer runs it on an iOS
// simulator as its last step.

import AppPersonalities
import XCTest
import ZingoBindings

final class BindingContractTests: XCTestCase {
    func testTheAppsPersonalityRoutinesLinkBesideTheBindings() {
        XCTAssertTrue(app_personalities_cxx_catches())
        XCTAssertTrue(app_personalities_objc_catches())
    }

    func testTheNetworkStatusIsAbsentBeforeAnyWalletIsOpen() {
        XCTAssertThrowsError(try networkStatus())
    }
}
