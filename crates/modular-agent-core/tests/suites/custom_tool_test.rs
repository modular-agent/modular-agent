extern crate modular_agent_core as ma;

use std::sync::Arc;

use ma::tool::{Tool, get_tool};
use ma::{CancellationToken, Error, InstanceLifetime, ModularAgent, ModuleContext, Value};

use crate::common::modules::{
    CONFIG_DELAY_MS, CounterModule, PORT_COUNT, PORT_IN, PORT_OUT, SlowForwardModule,
};
use crate::common::net::{Net, instance_count, until};

const CUSTOM_TOOL_DEF: &str = "modular_agent_core::tool::CustomToolModule";

const TOOL_IN: &str = "tool_in";
const TOOL_OUT: &str = "tool_out";

/// The port the probe takes values on.
const VALUE: &str = "value";

type ToolHandle = Arc<Box<dyn Tool + Send + Sync>>;

async fn setup() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    ma
}

/// A Custom Tool registering as `name`. Names are unique to a test: the
/// registry is shared by every test of the process.
async fn custom_tool(net: &Net, name: &str, configs: &[(&str, Value)]) -> String {
    let mut all = vec![("name", Value::string(name))];
    all.extend(configs.iter().cloned());
    net.module(CUSTOM_TOOL_DEF, &all).await
}

/// A Custom Tool whose calls a counter in a frame answers: the result of a
/// call is the number of calls the counter of its instance has seen. Returns
/// the frame.
async fn counting_tool(net: &Net, name: &str, configs: &[(&str, Value)]) -> String {
    let tool = custom_tool(net, name, configs).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    net.connect((&tool, TOOL_IN), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&tool, TOOL_OUT)).await;
    net.frame("", &[&counter]).await
}

async fn start(net: &Net, name: &str) -> ToolHandle {
    net.start().await;
    until("the tool is registered", || get_tool(name).is_some()).await;
    get_tool(name).unwrap()
}

async fn call(tool: &ToolHandle, ctx: ModuleContext) -> Value {
    tool.call(ctx, Value::unit()).await.unwrap()
}

#[tokio::test]
async fn calls_at_the_same_time_run_in_instances_of_their_own() {
    let name = "custom_tool_test_concurrent";
    let ma = setup().await;
    let net = Net::new(&ma);
    let tool = custom_tool(&net, name, &[]).await;
    let slow = net
        .module(
            SlowForwardModule::DEF_NAME,
            &[(CONFIG_DELAY_MS, Value::integer(200))],
        )
        .await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    net.connect((&tool, TOOL_IN), (&slow, PORT_IN)).await;
    net.connect((&slow, PORT_OUT), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&tool, TOOL_OUT)).await;
    net.frame("", &[&slow, &counter]).await;
    let tool = start(&net, name).await;

    let calls: Vec<_> = (0..2)
        .map(|_| {
            let tool = tool.clone();
            tokio::spawn(async move { call(&tool, ModuleContext::new()).await })
        })
        .collect();
    until("both calls are under way", || instance_count(&net) == 2).await;
    for instance in ma.get_patch_instances(&net.patch_id).unwrap() {
        assert_eq!(instance.id.lifetime, InstanceLifetime::Scoped);
    }
    // One counter serving both would have counted to 2.
    for call in calls {
        assert_eq!(call.await.unwrap(), Value::integer(1));
    }
    until("the instances are released", || instance_count(&net) == 0).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn calls_from_one_flow_each_get_their_own_result() {
    let name = "custom_tool_test_one_flow";
    let ma = setup().await;
    let net = Net::new(&ma);
    let tool = custom_tool(&net, name, &[]).await;
    let echo = net
        .module(
            SlowForwardModule::DEF_NAME,
            &[(CONFIG_DELAY_MS, Value::integer(100))],
        )
        .await;
    net.connect((&tool, TOOL_IN), (&echo, PORT_IN)).await;
    net.connect((&echo, PORT_OUT), (&tool, TOOL_OUT)).await;
    net.frame("", &[&echo]).await;
    let tool = start(&net, name).await;

    // The way one flow reaches two Call Tool modules.
    let ctx = ModuleContext::new();
    let (one, two) = tokio::join!(
        tool.call(ctx.clone(), Value::integer(1)),
        tool.call(ctx.clone(), Value::integer(2)),
    );
    assert_eq!(one.unwrap(), Value::integer(1));
    assert_eq!(two.unwrap(), Value::integer(2));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_branch_still_running_when_the_result_arrives_runs_to_its_end() {
    let name = "custom_tool_test_branch";
    let ma = setup().await;
    let net = Net::new(&ma);
    let tool = custom_tool(&net, name, &[]).await;
    let answer = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let branch = net
        .module(
            SlowForwardModule::DEF_NAME,
            &[(CONFIG_DELAY_MS, Value::integer(300))],
        )
        .await;
    let probe = net.probe().await;
    net.connect((&tool, TOOL_IN), (&answer, PORT_IN)).await;
    net.connect((&answer, PORT_OUT), (&tool, TOOL_OUT)).await;
    net.connect((&tool, TOOL_IN), (&branch, PORT_IN)).await;
    net.connect((&branch, PORT_OUT), (&probe, VALUE)).await;
    net.frame("", &[&answer, &branch]).await;
    let tool = start(&net, name).await;
    let probe = net.probe_receiver(&probe).await;

    let result = tool.call(ModuleContext::new(), Value::integer(7)).await;
    assert_eq!(result.unwrap(), Value::integer(7));
    let (_, value) = probe.recv().await.unwrap();
    assert_eq!(value, Value::integer(7));
    until("the instance is released", || instance_count(&net) == 0).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_result_that_takes_over_a_minute_answers_the_call_by_default() {
    let name = "custom_tool_test_slow_result";
    let ma = setup().await;
    let net = Net::new(&ma);
    let tool = custom_tool(&net, name, &[]).await;
    let slow = net
        .module(
            SlowForwardModule::DEF_NAME,
            &[(CONFIG_DELAY_MS, Value::integer(300))],
        )
        .await;
    net.connect((&tool, TOOL_IN), (&slow, PORT_IN)).await;
    net.connect((&slow, PORT_OUT), (&tool, TOOL_OUT)).await;
    net.frame("", &[&slow]).await;
    let tool = start(&net, name).await;

    let call =
        tokio::spawn(async move { tool.call(ModuleContext::new(), Value::integer(7)).await });
    until("the call is under way", || instance_count(&net) == 1).await;
    // The call waits on the clock of this runtime; the tool's modules run on core's.
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    tokio::time::resume();

    assert_eq!(call.await.unwrap().unwrap(), Value::integer(7));

    net.stop().await;
    ma.quit();
}

/// A Custom Tool whose calls nothing answers.
async fn unanswered_tool(net: &Net, name: &str, timeout_secs: i64) -> ToolHandle {
    let tool = custom_tool(net, name, &[("timeout_secs", Value::integer(timeout_secs))]).await;
    let sink = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    net.connect((&tool, TOOL_IN), (&sink, PORT_IN)).await;
    net.frame("", &[&sink]).await;
    start(net, name).await
}

#[tokio::test]
async fn the_instance_of_a_call_that_timed_out_is_released() {
    let name = "custom_tool_test_timeout";
    let ma = setup().await;
    let net = Net::new(&ma);
    let tool = unanswered_tool(&net, name, 1).await;

    let result = tool.call(ModuleContext::new(), Value::unit()).await;
    assert!(matches!(result, Err(Error::Timeout(_))));
    until("the instance is released", || instance_count(&net) == 0).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn the_instance_of_a_cancelled_call_is_released() {
    let name = "custom_tool_test_cancel";
    let ma = setup().await;
    let net = Net::new(&ma);
    let tool = unanswered_tool(&net, name, 0).await;

    let token = CancellationToken::new();
    let ctx = ModuleContext::new().with_cancel_token(token.clone());
    let call = tokio::spawn(async move { tool.call(ctx, Value::unit()).await });
    until("the call is under way", || instance_count(&net) == 1).await;
    token.cancel();
    assert!(matches!(call.await.unwrap(), Err(Error::Cancelled)));
    until("the instance is released", || instance_count(&net) == 0).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn inherit_runs_the_calls_of_one_caller_instance_in_one_instance() {
    let name = "custom_tool_test_inherit";
    let ma = setup().await;
    let net = Net::new(&ma);
    let frame = counting_tool(&net, name, &[("instance", Value::string("inherit"))]).await;
    let tool = start(&net, name).await;

    // The patch that calls: its flows come out of an instance for each key.
    let caller = Net::new(&ma);
    let source = caller.source().await;
    let forward = caller.module(SlowForwardModule::DEF_NAME, &[]).await;
    let probe = caller.probe().await;
    caller
        .connect((&source, PORT_OUT), (&forward, PORT_IN))
        .await;
    caller.connect((&forward, PORT_OUT), (&probe, VALUE)).await;
    caller.frame("key", &[&forward]).await;
    caller.start().await;
    let probe = caller.probe_receiver(&probe).await;

    for (key, expected) in [("a", 1), ("a", 2), ("b", 1), ("a", 3)] {
        let keyed = Value::from_json(serde_json::json!({ "key": key })).unwrap();
        caller.emit(&source, keyed).await;
        let (ctx, _) = probe.recv().await.unwrap();
        assert_eq!(call(&tool, ctx).await, Value::integer(expected), "{key}");
    }
    // A result does not end an instance the call did not make.
    let instances = ma.get_patch_instances(&net.patch_id).unwrap();
    assert_eq!(instances.len(), 2);
    for instance in &instances {
        assert_eq!(instance.id.lifetime, InstanceLifetime::Persistent);
    }

    // A caller without a key has none to pass on.
    assert_eq!(call(&tool, ModuleContext::new()).await, Value::integer(1));
    assert_eq!(instance_count(&net), 2);

    // A caller in an instance of the tool's own frame stays in it.
    let scoped = ma
        .create_scoped_instance(&net.patch_id, &frame)
        .await
        .unwrap();
    for expected in 1..=2 {
        let ctx = scoped.enter(&ModuleContext::new());
        assert_eq!(call(&tool, ctx).await, Value::integer(expected));
    }
    assert_eq!(instance_count(&net), 3);

    caller.stop().await;
    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn with_none_every_call_runs_in_the_modules_of_the_spec() {
    let name = "custom_tool_test_none";
    let ma = setup().await;
    let net = Net::new(&ma);
    let frame = counting_tool(&net, name, &[("instance", Value::string("none"))]).await;
    let tool = start(&net, name).await;

    for expected in 1..=2 {
        assert_eq!(
            call(&tool, ModuleContext::new()).await,
            Value::integer(expected)
        );
    }
    assert_eq!(instance_count(&net), 0);

    // Not even a caller in an instance of the tool's own frame moves it.
    let scoped = ma
        .create_scoped_instance(&net.patch_id, &frame)
        .await
        .unwrap();
    let ctx = scoped.enter(&ModuleContext::new());
    assert_eq!(call(&tool, ctx).await, Value::integer(3));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_tool_whose_modules_are_in_no_frame_makes_no_instance_for_a_call() {
    let name = "custom_tool_test_no_frame";
    let ma = setup().await;
    let net = Net::new(&ma);
    let tool = custom_tool(&net, name, &[]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    net.connect((&tool, TOOL_IN), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&tool, TOOL_OUT)).await;
    let tool = start(&net, name).await;

    // One counter takes every call, as with `none`.
    for expected in 1..=2 {
        assert_eq!(
            call(&tool, ModuleContext::new()).await,
            Value::integer(expected)
        );
    }
    assert_eq!(instance_count(&net), 0);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_call_whose_tool_in_leads_into_two_frames_fails() {
    let name = "custom_tool_test_two_frames";
    let ma = setup().await;
    let net = Net::new(&ma);
    let tool = custom_tool(&net, name, &[]).await;
    for _ in 0..2 {
        let counter = net.module(CounterModule::DEF_NAME, &[]).await;
        net.connect((&tool, TOOL_IN), (&counter, PORT_IN)).await;
        net.connect((&counter, PORT_COUNT), (&tool, TOOL_OUT)).await;
        net.frame("", &[&counter]).await;
    }
    let tool = start(&net, name).await;

    let result = tool.call(ModuleContext::new(), Value::unit()).await;
    assert!(matches!(result, Err(Error::AmbiguousFrame(_))));
    assert_eq!(instance_count(&net), 0);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn the_arguments_name_the_instance_of_a_frame_with_a_key() {
    let name = "custom_tool_test_keyed_frame";
    let ma = setup().await;
    let net = Net::new(&ma);
    let tool = custom_tool(&net, name, &[("instance", Value::string("none"))]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    net.connect((&tool, TOOL_IN), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&tool, TOOL_OUT)).await;
    net.frame("thread", &[&counter]).await;
    let tool = start(&net, name).await;

    for (thread, expected) in [("a", 1), ("a", 2), ("b", 1)] {
        let args = Value::from_json(serde_json::json!({ "thread": thread })).unwrap();
        let result = tool.call(ModuleContext::new(), args).await.unwrap();
        assert_eq!(result, Value::integer(expected), "{thread}");
    }
    let instances = ma.get_patch_instances(&net.patch_id).unwrap();
    assert_eq!(instances.len(), 2);
    for instance in &instances {
        assert_eq!(instance.id.lifetime, InstanceLifetime::Persistent);
    }

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_unknown_instance_setting_fails_the_call() {
    let name = "custom_tool_test_unknown";
    let ma = setup().await;
    let net = Net::new(&ma);
    counting_tool(&net, name, &[("instance", Value::string("each"))]).await;
    let tool = start(&net, name).await;

    let result = tool.call(ModuleContext::new(), Value::unit()).await;
    assert!(matches!(result, Err(Error::InvalidConfig(_))));
    assert_eq!(instance_count(&net), 0);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn configs_changed_reregisters_running_tool() {
    // Unique names to avoid clashes in the process-global registry
    // shared with other tests running in parallel.
    let old_name = "custom_tool_test_cfg_old";
    let new_name = "custom_tool_test_cfg_new";

    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();

    let patch_id = ma.new_patch().unwrap();
    let def = ma.get_module_definition(CUSTOM_TOOL_DEF).unwrap();
    let spec = def.to_spec();
    let module_id = ma.add_module(patch_id.clone(), spec).await.unwrap();

    // Drive the module lifecycle directly through its handle so each step is
    // observable synchronously (start_module spawns the start asynchronously).
    let module = ma.get_module(&module_id).unwrap();

    {
        let mut guard = module.lock().await;
        guard
            .set_config("name".into(), Value::string(old_name))
            .unwrap();
        guard
            .set_config("description".into(), Value::string("old description"))
            .unwrap();
    }
    // Config changes before start must not register anything.
    assert!(get_tool(old_name).is_none());

    module.lock().await.start().await.unwrap();
    assert!(get_tool(old_name).is_some());

    let parameters = serde_json::json!({
        "type": "object",
        "properties": { "q": { "type": "string" } },
    });
    {
        let mut guard = module.lock().await;
        guard
            .set_config("description".into(), Value::string("new description"))
            .unwrap();
        guard
            .set_config(
                "parameters".into(),
                Value::from_json(parameters.clone()).unwrap(),
            )
            .unwrap();
        guard
            .set_config("name".into(), Value::string(new_name))
            .unwrap();
    }

    // The rename must drop the old registration and serve the new info.
    assert!(get_tool(old_name).is_none());
    let tool = get_tool(new_name).unwrap();
    assert_eq!(tool.info().name, new_name);
    assert_eq!(tool.info().description, "new description");
    assert_eq!(tool.info().parameters, parameters);

    module.lock().await.stop().await.unwrap();
    assert!(get_tool(new_name).is_none());

    ma.quit();
}
