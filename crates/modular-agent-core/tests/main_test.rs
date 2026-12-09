#![recursion_limit = "256"]

pub mod common;

mod suites {
    mod call_tools_test;
    mod cancel_test;
    mod channel_test;
    mod connection_spec_test;
    mod counter_test;
    mod custom_tool_test;
    mod delivery_test;
    mod event_test;
    mod external_test;
    mod frame_test;
    mod instance_test;
    mod modular_agent_test;
    mod node_id_test;
    mod patch_name_test;
    mod patch_test;
    mod run_tool_calls_test;
    mod saved_test;
    mod shutdown_test;
    mod start_failure_test;
    mod trace_test;
    mod var_disabled_test;
    mod var_test;
    mod workspace_test;
}
