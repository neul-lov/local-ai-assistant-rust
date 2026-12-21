import Darwin
import Foundation
import IOKit.ps

/// Phase 8: one reading of the machine's state for the core's Resource Governor (`system.pressure`).
/// Field names and values match `PressureSample` in `lai-contracts` (`components/governor.rs`).
public struct PressureReading: Codable, Sendable, Equatable {
    /// `normal` / `warning` / `critical` (the kernel's memory pressure level).
    public var memoryPressure: String
    public var memoryTotalBytes: Int64
    /// Free + inactive + purgeable + speculative pages: what can be had without swapping.
    public var memoryAvailableBytes: Int64
    /// One-minute load average per active processor (1.0 = every core busy).
    public var cpuLoad: Double
    /// `nominal` / `fair` / `serious` / `critical` (`ProcessInfo.thermalState`).
    public var thermalState: String
    /// `ac` / `battery` / `unknown`.
    public var powerSource: String
    public var batteryPercent: Int?
    public var lowPowerMode: Bool
    /// Device-wide GPU busy fraction (0...1), nil when it could not be read (see `GPUActivity`).
    public var gpuUtilization: Double?
    /// GPU busy fraction of other processes (0...1), nil when it could not be told apart.
    public var gpuOtherUtilization: Double?
    public var gpuMemoryInUseBytes: Int64?

    public init(memoryPressure: String, memoryTotalBytes: Int64, memoryAvailableBytes: Int64,
                cpuLoad: Double, thermalState: String, powerSource: String, batteryPercent: Int?,
                lowPowerMode: Bool, gpuUtilization: Double? = nil, gpuOtherUtilization: Double? = nil,
                gpuMemoryInUseBytes: Int64? = nil) {
        self.memoryPressure = memoryPressure
        self.memoryTotalBytes = memoryTotalBytes
        self.memoryAvailableBytes = memoryAvailableBytes
        self.cpuLoad = cpuLoad
        self.thermalState = thermalState
        self.powerSource = powerSource
        self.batteryPercent = batteryPercent
        self.lowPowerMode = lowPowerMode
        self.gpuUtilization = gpuUtilization
        self.gpuOtherUtilization = gpuOtherUtilization
        self.gpuMemoryInUseBytes = gpuMemoryInUseBytes
    }

    enum CodingKeys: String, CodingKey {
        case memoryPressure = "memory_pressure"
        case memoryTotalBytes = "memory_total_bytes"
        case memoryAvailableBytes = "memory_available_bytes"
        case cpuLoad = "cpu_load"
        case thermalState = "thermal_state"
        case powerSource = "power_source"
        case batteryPercent = "battery_percent"
        case lowPowerMode = "low_power_mode"
        case gpuUtilization = "gpu_utilization"
        case gpuOtherUtilization = "gpu_other_utilization"
        case gpuMemoryInUseBytes = "gpu_memory_in_use_bytes"
    }

    /// `battery_percent` is always present (null without a battery), as the core expects.
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(memoryPressure, forKey: .memoryPressure)
        try c.encode(memoryTotalBytes, forKey: .memoryTotalBytes)
        try c.encode(memoryAvailableBytes, forKey: .memoryAvailableBytes)
        try c.encode(cpuLoad, forKey: .cpuLoad)
        try c.encode(thermalState, forKey: .thermalState)
        try c.encode(powerSource, forKey: .powerSource)
        try c.encode(batteryPercent, forKey: .batteryPercent)
        try c.encode(lowPowerMode, forKey: .lowPowerMode)
        try c.encode(gpuUtilization, forKey: .gpuUtilization)
        try c.encode(gpuOtherUtilization, forKey: .gpuOtherUtilization)
        try c.encode(gpuMemoryInUseBytes, forKey: .gpuMemoryInUseBytes)
    }
}

/// Reads memory pressure (sysctl `kern.memorystatus_vm_pressure_level`), available memory
/// (`host_statistics64`), CPU load (`getloadavg` per active processor), the thermal state
/// (`ProcessInfo.thermalState`) and the power source / battery (IOKit power sources). Every read
/// is a cheap system call; nothing is kept between readings and nothing needs a permission.
public enum SystemPressure {
    /// Kept for the helper's lifetime: the other apps' GPU share is a difference between readings.
    public static let gpu = GPUActivity()

    /// `excluding`: the assistant's own processes, left out of the other apps' GPU share (this
    /// helper is always left out too).
    public static func read(excluding own: Set<Int32> = []) -> PressureReading {
        let info = ProcessInfo.processInfo
        let (source, percent) = power()
        let gpuReading = gpu.read(excluding: own.union([getpid()]))
        return PressureReading(
            memoryPressure: memoryPressure(),
            memoryTotalBytes: Int64(clamping: info.physicalMemory),
            memoryAvailableBytes: availableMemory() ?? Int64(clamping: info.physicalMemory),
            cpuLoad: cpuLoad(processors: info.activeProcessorCount),
            thermalState: thermalName(info.thermalState),
            powerSource: source,
            batteryPercent: percent,
            lowPowerMode: info.isLowPowerModeEnabled,
            gpuUtilization: gpuReading.utilization,
            gpuOtherUtilization: gpuReading.otherUtilization,
            gpuMemoryInUseBytes: gpuReading.memoryInUseBytes
        )
    }

    /// 1 normal, 2 warning, 4 critical (`DISPATCH_MEMORYPRESSURE_*`).
    public static func memoryPressure() -> String {
        var level: Int32 = 0
        var size = MemoryLayout<Int32>.size
        guard sysctlbyname("kern.memorystatus_vm_pressure_level", &level, &size, nil, 0) == 0 else {
            return "normal"
        }
        return pressureName(Int(level))
    }

    public static func pressureName(_ level: Int) -> String {
        switch level {
        case 4...: return "critical"
        case 2...3: return "warning"
        default: return "normal"
        }
    }

    public static func availableMemory() -> Int64? {
        var stats = vm_statistics64()
        var count = mach_msg_type_number_t(MemoryLayout<vm_statistics64_data_t>.size / MemoryLayout<integer_t>.size)
        let result = withUnsafeMutablePointer(to: &stats) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                host_statistics64(mach_host_self(), HOST_VM_INFO64, $0, &count)
            }
        }
        guard result == KERN_SUCCESS else { return nil }
        var pageSize: vm_size_t = 0
        guard host_page_size(mach_host_self(), &pageSize) == KERN_SUCCESS else { return nil }
        let pages = UInt64(stats.free_count) + UInt64(stats.inactive_count)
            + UInt64(stats.purgeable_count) + UInt64(stats.speculative_count)
        return Int64(clamping: pages * UInt64(pageSize))
    }

    public static func cpuLoad(processors: Int) -> Double {
        var load = [Double](repeating: 0, count: 3)
        guard getloadavg(&load, 3) >= 1 else { return 0 }
        return load[0] / Double(max(processors, 1))
    }

    public static func thermalName(_ state: ProcessInfo.ThermalState) -> String {
        switch state {
        case .nominal: return "nominal"
        case .fair: return "fair"
        case .serious: return "serious"
        case .critical: return "critical"
        @unknown default: return "critical"
        }
    }

    /// (`ac` / `battery` / `unknown`, battery percent when there is an internal battery).
    public static func power() -> (String, Int?) {
        guard let blob = IOPSCopyPowerSourcesInfo()?.takeRetainedValue() else { return ("unknown", nil) }
        let providing = IOPSGetProvidingPowerSourceType(blob)?.takeUnretainedValue() as String?
        var percent: Int?
        if let list = IOPSCopyPowerSourcesList(blob)?.takeRetainedValue() as? [CFTypeRef] {
            for ps in list {
                guard let d = IOPSGetPowerSourceDescription(blob, ps)?.takeUnretainedValue() as? [String: Any],
                      (d[kIOPSTypeKey] as? String) == kIOPSInternalBatteryType,
                      let current = d[kIOPSCurrentCapacityKey] as? Int,
                      let max = d[kIOPSMaxCapacityKey] as? Int, max > 0 else { continue }
                percent = Swift.min(100, Swift.max(0, current * 100 / max))
            }
        }
        switch providing {
        case kIOPMACPowerKey: return ("ac", percent)
        case kIOPMBatteryPowerKey: return ("battery", percent)
        default: return ("unknown", percent)
        }
    }
}
