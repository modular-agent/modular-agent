extern crate modular_agent_core as ma;

use ma::{ChannelKey, ModuleContext, Value, test_utils};
use serial_test::serial;

#[serial(external_group)]
#[tokio::test]
async fn test_external_routing() {
    let ma = test_utils::setup_modular_agent().await;

    // load external patches
    test_utils::open_and_start_patch(&ma, "tests/patches/Core_External1.json")
        .await
        .unwrap();
    test_utils::open_and_start_patch(&ma, "tests/patches/Core_External2.json")
        .await
        .unwrap();

    ma.write_channel(
        &ChannelKey::global("channel1"),
        ModuleContext::new(),
        Value::string("hello"),
    )
    .await;

    test_utils::expect_channel_update(&ChannelKey::global("channel1"), &Value::string("hello"))
        .await
        .unwrap();

    test_utils::expect_channel_update(&ChannelKey::global("channel2"), &Value::string("hello"))
        .await
        .unwrap();

    test_utils::expect_channel_update(&ChannelKey::global("out"), &Value::string("hello"))
        .await
        .unwrap();

    ma.quit();
}
