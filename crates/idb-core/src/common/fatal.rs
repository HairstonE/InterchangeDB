//! Stop the process after a failed durability step (Q-54, Q-69).

use std::io::Write;
use std::time::Duration;

/// Longest the fatal exit waits for its stderr line before aborting anyway.
const FATAL_PRINT_LIMIT: Duration = Duration::from_secs(1);

/// Print `fatal: {message}` and abort. After a failed fsync or write the
/// durable state is unknown, and a retry could report success for data that
/// is not on disk. The print can block (stderr is a full pipe), so a watchdog
/// thread aborts after `FATAL_PRINT_LIMIT` regardless; if it cannot be
/// spawned we abort at once without printing. `writeln!` into a discarded
/// result, because `eprintln!` panics on an unwritable stderr and the abort
/// would be skipped.
pub fn fatal_exit(message: &dyn std::fmt::Display) -> ! {
    let watchdog = std::thread::Builder::new().spawn(|| {
        std::thread::sleep(FATAL_PRINT_LIMIT);
        std::process::abort()
    });
    if watchdog.is_ok() {
        let _ = writeln!(std::io::stderr(), "fatal: {message}");
    }
    std::process::abort()
}
