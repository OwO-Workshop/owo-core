import Foundation
import XCTest

final class HwLeaseFixtureTests: XCTestCase {
    func testSpeakLeaseAcquireFixturePinsPidversionZeroAndMute() throws {
        let fixture = try loadFixture("hw-lease-acquire-speak-overlay.json")
        XCTAssertEqual(fixture["tier"] as? Int, 3)
        XCTAssertEqual(fixture["owner_id"] as? String, "speak")
        XCTAssertEqual(fixture["pidversion"] as? Int, 0)
        XCTAssertEqual(fixture["audio_policy"] as? String, "mute")
        XCTAssertEqual(Set(fixture.keys), Set(["tier", "owner_id", "owner_pid", "pidversion", "ttl_ms", "audio_policy"]))
    }

    func testSpeakLeaseReleaseFixtureUsesCanonicalKeys() throws {
        let fixture = try loadFixture("hw-lease-release-speak.json")
        XCTAssertEqual(fixture["lease_id"] as? String, "lease-3")
        XCTAssertEqual(fixture["owner_id"] as? String, "speak")
        XCTAssertEqual(Set(fixture.keys), Set(["lease_id", "owner_id"]))
    }

    func testDisplayActiveFixturePrefersTerminalConnected() throws {
        let fixture = try loadFixture("hw-display-active-terminal.json")
        XCTAssertEqual(fixture["terminal_connected"] as? Bool, true)
        XCTAssertEqual(fixture["active"] as? Bool, true)
    }

    private func loadFixture(_ name: String) throws -> [String: Any] {
        let root = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let url = root
            .appendingPathComponent("spec/schemas/v2/fixtures/valid")
            .appendingPathComponent(name)
        let data = try Data(contentsOf: url)
        let obj = try JSONSerialization.jsonObject(with: data)
        guard let dict = obj as? [String: Any] else {
            throw NSError(domain: "HwLeaseFixtureTests", code: 1)
        }
        return dict
    }
}
