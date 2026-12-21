import Foundation
import IOKit

/// GPU activity for the Resource Governor (`system.pressure`), read from the IOKit registry.
///
/// macOS has no documented, supported API for GPU utilization. What the IOKit registry exposes,
/// read here with public IOKit calls only:
///
/// * `IOAccelerator` → `PerformanceStatistics` → `Device Utilization %` and `In use system memory`
///   (device-wide). Present on Apple silicon and most Intel GPUs, but the keys are not a documented
///   contract and can change with a macOS release.
/// * The accelerator's user clients (one per process that uses the GPU): `IOUserClientCreator`
///   (`"pid 123, Name"`) and `AppUsage` → `accumulatedGPUTime` (nanoseconds). Summing the time of
///   the processes that are *not* the assistant's own, between two readings, gives the GPU share
///   of other apps.
///
/// Whatever cannot be read is reported as `nil`; no value is ever estimated or made up. The core
/// then falls back as `PressureSample` documents (no GPU signal, or the device total while the
/// assistant itself runs no inference).
public final class GPUActivity: @unchecked Sendable {
    public struct Reading: Equatable, Sendable {
        public var utilization: Double?
        public var otherUtilization: Double?
        public var memoryInUseBytes: Int64?
    }

    private let lock = NSLock()
    private var previous: (at: UInt64, byPid: [Int32: UInt64])?

    public init() {}

    /// One reading; `excluding` are the assistant's own processes (core, engine workers, helper).
    public func read(excluding own: Set<Int32>) -> Reading {
        let device = Self.deviceStatistics()
        let usage = Self.gpuTimeByPid()
        let now = DispatchTime.now().uptimeNanoseconds
        lock.lock()
        defer { lock.unlock() }
        var other: Double?
        if let usage, let prev = previous, now > prev.at {
            var busy: UInt64 = 0
            for (pid, total) in usage where !own.contains(pid) {
                // A process that is new since the last reading counts from zero; a restarted pid
                // (total went down) counts from zero too.
                let before = prev.byPid[pid] ?? 0
                busy &+= total >= before ? total - before : total
            }
            other = Self.fraction(busy, over: now - prev.at)
        }
        previous = usage.map { (now, $0) }
        return Reading(utilization: device.utilization, otherUtilization: other, memoryInUseBytes: device.memory)
    }

    static func fraction(_ busy: UInt64, over elapsed: UInt64) -> Double? {
        guard elapsed > 0 else { return nil }
        return Swift.min(1, Swift.max(0, Double(busy) / Double(elapsed)))
    }

    /// `Device Utilization %` (the busiest accelerator) and `In use system memory` (summed).
    static func deviceStatistics() -> (utilization: Double?, memory: Int64?) {
        var utilization: Double?
        var memory: Int64?
        forEachAccelerator { entry in
            guard let stats = IORegistryEntryCreateCFProperty(entry, "PerformanceStatistics" as CFString,
                                                              kCFAllocatorDefault, 0)?
                .takeRetainedValue() as? [String: Any] else { return }
            if let percent = (stats["Device Utilization %"] as? NSNumber)?.doubleValue, percent.isFinite {
                utilization = Swift.max(utilization ?? 0, Swift.min(100, Swift.max(0, percent)) / 100)
            }
            if let bytes = (stats["In use system memory"] as? NSNumber)?.int64Value, bytes >= 0 {
                memory = (memory ?? 0) + bytes
            }
        }
        return (utilization, memory)
    }

    /// Accumulated GPU time (ns) per process, from the accelerators' user clients; `nil` when no
    /// client reports it (then the other apps' share cannot be told).
    static func gpuTimeByPid() -> [Int32: UInt64]? {
        var byPid: [Int32: UInt64] = [:]
        var reported = false
        forEachAccelerator { accelerator in
            var children: io_iterator_t = 0
            guard IORegistryEntryCreateIterator(accelerator, kIOServicePlane,
                                                IOOptionBits(kIORegistryIterateRecursively),
                                                &children) == KERN_SUCCESS else { return }
            defer { IOObjectRelease(children) }
            while true {
                let child = IOIteratorNext(children)
                if child == 0 { break }
                defer { IOObjectRelease(child) }
                guard let creator = IORegistryEntryCreateCFProperty(child, "IOUserClientCreator" as CFString,
                                                                    kCFAllocatorDefault, 0)?
                        .takeRetainedValue() as? String,
                      let pid = pid(fromCreator: creator),
                      let usage = IORegistryEntryCreateCFProperty(child, "AppUsage" as CFString,
                                                                  kCFAllocatorDefault, 0)?
                        .takeRetainedValue() as? [[String: Any]] else { continue }
                for entry in usage {
                    if let ns = (entry["accumulatedGPUTime"] as? NSNumber)?.uint64Value {
                        byPid[pid, default: 0] &+= ns
                        reported = true
                    }
                }
            }
        }
        return reported ? byPid : nil
    }

    /// `"pid 123, Name"` → 123.
    static func pid(fromCreator creator: String) -> Int32? {
        guard creator.hasPrefix("pid ") else { return nil }
        let digits = creator.dropFirst(4).prefix { $0.isNumber }
        return Int32(digits)
    }

    private static func forEachAccelerator(_ body: (io_registry_entry_t) -> Void) {
        var iterator: io_iterator_t = 0
        guard IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("IOAccelerator"),
                                           &iterator) == KERN_SUCCESS else { return }
        defer { IOObjectRelease(iterator) }
        while true {
            let entry = IOIteratorNext(iterator)
            if entry == 0 { break }
            body(entry)
            IOObjectRelease(entry)
        }
    }
}
