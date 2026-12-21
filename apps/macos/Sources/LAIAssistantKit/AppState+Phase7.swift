import Foundation
import LAICoreClient

extension AppState {
    // MARK: Task Scheduler (`scheduler.*`)

    public func refreshScheduler() async {
        do {
            let listed = try await connection.call(Phase7Requests.SchedulerList.self)
            schedulerTasks = listed.tasks
            schedulerKinds = listed.kinds
        } catch ConnectionError.notConnected {
            // shown through `phase`
        } catch {
            lastError = Self.describe(error)
        }
    }

    /// Execution slots, newest first (`taskID` nil: every task).
    public func fetchSchedulerRuns(taskID: UUID? = nil, limit: Int = 50) async -> [TaskRun] {
        do {
            return try await connection.call(
                Phase7Requests.SchedulerRuns.self, SchedulerRunsPayload(taskID: taskID, limit: limit)
            ).runs
        } catch ConnectionError.notConnected {
            return []
        } catch {
            lastError = Self.describe(error)
            return []
        }
    }

    @discardableResult
    public func createScheduledTask(_ spec: TaskSpec) async -> ScheduledTask? {
        let result = await run { [connection] in
            try await connection.call(Phase7Requests.SchedulerCreate.self, spec)
        }
        await refreshScheduler()
        return result?.task
    }

    @discardableResult
    public func updateScheduledTask(_ update: TaskUpdate) async -> ScheduledTask? {
        let result = await run { [connection] in
            try await connection.call(Phase7Requests.SchedulerUpdate.self, update)
        }
        await refreshScheduler()
        return result?.task
    }

    @discardableResult
    public func setScheduledTaskPaused(_ task: ScheduledTask, paused: Bool) async -> ScheduledTask? {
        await updateScheduledTask(TaskUpdate(taskID: task.id, paused: paused))
    }

    @discardableResult
    public func cancelScheduledTask(_ id: UUID) async -> ScheduledTask? {
        let result = await run { [connection] in
            try await connection.call(Phase7Requests.SchedulerCancel.self, SchedulerTaskRefPayload(taskID: id))
        }
        await refreshScheduler()
        return result?.task
    }

    // MARK: Computer Control (`automation.*`)

    public func refreshAutomation() async {
        do {
            automationStatus = try await connection.call(Phase7Requests.AutomationStatus.self).status
            if automationAdapters.isEmpty {
                automationAdapters = try await connection.call(Phase7Requests.AutomationAdapters.self).adapters
            }
        } catch ConnectionError.notConnected {
            // shown through `phase`
        } catch {
            lastError = Self.describe(error)
        }
    }

    public func refreshAutomationAdapters() async {
        do {
            automationAdapters = try await connection.call(Phase7Requests.AutomationAdapters.self).adapters
        } catch ConnectionError.notConnected {
        } catch {
            lastError = Self.describe(error)
        }
    }

    /// Ask macOS for `accessibility` or an app's automation permission (e.g. `com.apple.Notes`).
    @discardableResult
    public func requestAutomationPermission(_ target: String) async -> AutomationPermissionState? {
        let result = await run { [connection] in
            try await connection.call(
                Phase7Requests.AutomationRequestPermission.self,
                AutomationRequestPermissionPayload(target: target)
            )
        }
        await refreshAutomation()
        return result?.state
    }
}
