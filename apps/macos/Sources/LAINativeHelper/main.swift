import Foundation
import LAINativeHelperKit

// LAINativeHelper: the Screen Engine's native helper. Started by the Agent Core only while screen
// capture is on; speaks JSON lines on stdin/stdout (see HelperServer); exits when stdin closes.
// Images stay in this process; only text and hashes are sent to the core. The core also starts a
// second instance for the Account Hub's Keychain operations (Phase 6) and a third for Computer
// Control (Phase 7: activity.idle_seconds and the allowlisted automation.* operations), each
// stopped when idle.

signal(SIGPIPE, SIG_DFL)
HelperServer().start()
RunLoop.main.run()
