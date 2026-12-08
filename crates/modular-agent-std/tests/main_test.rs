#![recursion_limit = "256"]

extern crate modular_agent_std;

use std::time::Duration;

/// Lets `duration` pass on the clock of the test's runtime, which is the one a module
/// reads while the test calls its `process()` itself.
async fn pass_time(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}

mod suites {
    mod array_test;
    mod data_test;
    mod filter_test;
    mod input_test;
    mod log_test;
    mod sequence_test;
    mod string_test;
    mod time_test;
    mod utils_test;
    #[cfg(feature = "watch")]
    mod watch_test;
}
