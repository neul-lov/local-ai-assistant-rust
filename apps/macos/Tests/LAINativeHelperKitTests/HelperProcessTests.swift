import Foundation
import Testing
@testable import LAINativeHelperKit

// The built LAINativeHelper executable as the core runs it: JSON lines over pipes. Checks the
// handshake and that the process ends on `shutdown` and when its stdin closes (the core died),
// so no helper is ever left behind. Needs no TCC permission (no frame is captured).

@Suite("LAINativeHelper process", .serialized, .enabled(if: HelperRepo.helperAvailable, "LAINativeHelper not built (swift build)"))
struct HelperProcessTests {
    final class Running {
        let process = Process()
        let input = Pipe()
        let output = Pipe()
        var buffer = Data()

        init() throws {
            process.executableURL = HelperRepo.helperBinary!
            process.standardInput = input
            process.standardOutput = output
            process.standardError = FileHandle.nullDevice
            try process.run()
        }

        func send(_ line: String) throws {
            try input.fileHandleForWriting.write(contentsOf: Data((line + "\n").utf8))
        }

        func receive(timeout: TimeInterval = 10) throws -> [String: Any] {
            let deadline = Date().addingTimeInterval(timeout)
            while Date() < deadline {
                if let newline = buffer.firstIndex(of: 0x0A) {
                    let line = buffer[..<newline]
                    buffer = Data(buffer[buffer.index(after: newline)...])
                    return try JSONSerialization.jsonObject(with: line) as! [String: Any]
                }
                let chunk = output.fileHandleForReading.availableData
                if chunk.isEmpty { break }
                buffer.append(chunk)
            }
            throw HelperError("timeout", "no reply")
        }

        func waitForExit(_ timeout: TimeInterval = 5) -> Bool {
            let deadline = Date().addingTimeInterval(timeout)
            while process.isRunning && Date() < deadline { usleep(20_000) }
            return !process.isRunning && kill(process.processIdentifier, 0) != 0
        }
    }

    @Test func handshakeAndShutdown() throws {
        let helper = try Running()
        try helper.send(#"{"id":1,"op":"hello","args":{}}"#)
        let hello = try helper.receive()
        let result = try #require(hello["result"] as? [String: Any])
        #expect(result["protocol"] as? Int == 1)
        #expect(result["pid"] as? Int == Int(helper.process.processIdentifier))
        try helper.send(#"{"id":2,"op":"permissions","args":{}}"#)
        let permissions = try #require(try helper.receive()["result"] as? [String: Any])
        #expect(Set(permissions.keys) == ["screen_recording", "accessibility"])
        try helper.send(#"{"id":3,"op":"frontmost","args":{}}"#)
        let front = try helper.receive()
        #expect(front["ok"] as? Bool == true)
        try helper.send(#"{"id":4,"op":"shutdown","args":{}}"#)
        #expect(try helper.receive()["ok"] as? Bool == true)
        #expect(helper.waitForExit())
    }

    @Test func exitsWhenTheCoreGoesAway() throws {
        let helper = try Running()
        try helper.send(#"{"id":1,"op":"hello","args":{}}"#)
        _ = try helper.receive()
        try helper.input.fileHandleForWriting.close()
        #expect(helper.waitForExit(), "helper outlived its stdin")
    }

    @Test func excludedFrontmostAppNeedsNoPermission() throws {
        // Whatever app is in front, excluding it makes the capture stop before any pixel is read,
        // so this works without Screen Recording permission.
        let helper = try Running()
        try helper.send(#"{"id":1,"op":"frontmost","args":{}}"#)
        let front = try #require(try helper.receive()["result"] as? [String: Any])
        guard let bundle = front["bundle_id"] as? String else { return }  // no frontmost app (headless CI)
        let request = #"{"id":2,"op":"capture","args":{"excluded_bundle_ids":["\#(bundle)"],"redact_secure_fields":true,"extract_text":true,"previous_hash":null,"unchanged_distance":4,"max_text_chars":100}}"#
        try helper.send(request)
        let reply = try helper.receive()
        let result = try #require(reply["result"] as? [String: Any], "\(reply)")
        #expect(result["outcome"] as? String == "excluded")
        #expect(result["text"] == nil)
        try helper.input.fileHandleForWriting.close()
        #expect(helper.waitForExit())
    }

    @Test func systemPressureReportsThisMac() throws {
        // Phase 8: the live reading the core's Resource Governor samples. Needs no permission.
        let helper = try Running()
        try helper.send(#"{"id":1,"op":"system.pressure","args":{}}"#)
        let reply = try helper.receive()
        let r = try #require(reply["result"] as? [String: Any], "\(reply)")
        #expect(Set(r.keys) == ["memory_pressure", "memory_total_bytes", "memory_available_bytes", "cpu_load",
                                "thermal_state", "power_source", "battery_percent", "low_power_mode",
                                "gpu_utilization", "gpu_other_utilization", "gpu_memory_in_use_bytes"])
        #expect(["normal", "warning", "critical"].contains(r["memory_pressure"] as? String ?? ""))
        #expect(["nominal", "fair", "serious", "critical"].contains(r["thermal_state"] as? String ?? ""))
        #expect(["ac", "battery", "unknown"].contains(r["power_source"] as? String ?? ""))
        let total = try #require(r["memory_total_bytes"] as? Int64)
        let available = try #require(r["memory_available_bytes"] as? Int64)
        #expect(total == Int64(ProcessInfo.processInfo.physicalMemory))
        #expect(available > 0 && available <= total)
        #expect((r["cpu_load"] as? Double ?? -1) >= 0)
        if let percent = r["battery_percent"] as? Int { #expect((0...100).contains(percent)) }
        #expect(r["low_power_mode"] as? Bool == ProcessInfo.processInfo.isLowPowerModeEnabled)
        try helper.input.fileHandleForWriting.close()
        #expect(helper.waitForExit())
    }
}
