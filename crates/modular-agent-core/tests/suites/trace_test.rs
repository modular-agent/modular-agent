extern crate modular_agent_core as ma;

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use ma::tool::get_tool;
use ma::trace::TARGET;
use ma::{ModularAgent, ModuleContext, Value};
use tokio_util::sync::CancellationToken;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record as SpanRecord};
use tracing::subscriber::DefaultGuard;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{Layer, Registry};

use crate::common::modules::{AddModule, CONFIG_ADD, PORT_IN, PORT_OUT};
use crate::common::net::{Net, instance_count, until};

const CUSTOM_TOOL_DEF: &str = "modular_agent_core::tool::CustomToolModule";
const TOOL_IN: &str = "tool_in";
const TOOL_OUT: &str = "tool_out";

type Fields = HashMap<String, String>;

/// A span, once it has closed, or an event.
#[derive(Clone, Debug)]
struct Entry {
    /// The span's name, or the event's message.
    name: String,

    /// The fields of the span or event. An event also has the fields of the
    /// spans it happened in, its own taking precedence.
    fields: Fields,
}

impl Entry {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }
}

/// Keeps what the patch reports under [`TARGET`].
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<Entry>>>);

impl Capture {
    /// Installs the capture for the current thread, which under
    /// `#[tokio::test]` runs every task of the test.
    fn install() -> (Self, DefaultGuard) {
        let capture = Capture::default();
        let guard = tracing::subscriber::set_default(Registry::default().with(capture.clone()));
        (capture, guard)
    }

    fn entries(&self, name: &str) -> Vec<Entry> {
        let entries = self.0.lock().unwrap();
        entries.iter().filter(|e| e.name == name).cloned().collect()
    }

    fn find(&self, name: &str, matches: impl Fn(&Entry) -> bool) -> Option<Entry> {
        self.entries(name).into_iter().find(|e| matches(e))
    }
}

#[derive(Default)]
struct FieldVisitor(Fields);

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
}

impl<S> Layer<S> for Capture
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut visitor = FieldVisitor::default();
        attrs.record(&mut visitor);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(visitor.0);
        }
    }

    fn on_record(&self, id: &Id, values: &SpanRecord<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut extensions = span.extensions_mut();
        if let Some(fields) = extensions.get_mut::<Fields>() {
            let mut visitor = FieldVisitor(std::mem::take(fields));
            values.record(&mut visitor);
            *fields = visitor.0;
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if event.metadata().target() != TARGET {
            return;
        }
        let mut fields = Fields::new();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                if let Some(of_span) = span.extensions().get::<Fields>() {
                    fields.extend(of_span.clone());
                }
            }
        }
        let mut visitor = FieldVisitor(fields);
        event.record(&mut visitor);
        let mut fields = visitor.0;
        let name = fields.remove("message").unwrap_or_default();
        self.0.lock().unwrap().push(Entry { name, fields });
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        if span.metadata().target() != TARGET {
            return;
        }
        let fields = span
            .extensions()
            .get::<Fields>()
            .cloned()
            .unwrap_or_default();
        self.0.lock().unwrap().push(Entry {
            name: span.name().to_string(),
            fields,
        });
    }
}

async fn setup() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    ma
}

async fn node_id(ma: &ModularAgent, module_id: &str) -> String {
    ma.get_module_spec(module_id).await.unwrap().node_id
}

#[tokio::test]
async fn a_processed_value_is_reported_with_its_node_and_values() {
    let (capture, _guard) = Capture::install();
    let ma = setup().await;
    let net = Net::new(&ma);
    let source = net.source().await;
    let add = net
        .module(AddModule::DEF_NAME, &[(CONFIG_ADD, Value::integer(1))])
        .await;
    let probe = net.probe().await;
    net.chain(&source, &add, &probe).await;
    let rx = net.probe_receiver(&probe).await;
    net.start().await;

    net.emit(&source, Value::integer(1)).await;
    rx.recv().await.unwrap();
    let add_node = node_id(&ma, &add).await;
    let of_add = |e: &Entry| e.field("node") == Some(&add_node);
    until("the span has closed", || {
        capture.find("module.process", of_add).is_some()
    })
    .await;

    let span = capture.find("module.process", of_add).unwrap();
    assert_eq!(span.field("patch"), Some(net.patch_id.as_str()));
    assert_eq!(span.field("module"), Some(add.as_str()));
    assert_eq!(span.field("def"), Some(AddModule::DEF_NAME));
    assert_eq!(span.field("port"), Some(PORT_IN));
    assert_eq!(span.field("instance"), None);

    let input = capture.find("in", of_add).unwrap();
    assert_eq!(input.field("value"), Some("1"));
    let output = capture.find("out", of_add).unwrap();
    assert_eq!(output.field("value"), Some("2"));
    assert_eq!(output.field("port"), Some(PORT_OUT));
    // Sent by the test, outside any span: the event names its own node.
    let source_node = node_id(&ma, &source).await;
    let emitted = capture
        .find("out", |e| e.field("node") == Some(&source_node))
        .unwrap();
    assert_eq!(emitted.field("value"), Some("1"));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_process_error_is_reported_with_its_node() {
    let (capture, _guard) = Capture::install();
    let ma = setup().await;
    let net = Net::new(&ma);
    let source = net.source().await;
    let add = net.module(AddModule::DEF_NAME, &[]).await;
    net.connect((&source, PORT_OUT), (&add, PORT_IN)).await;
    net.start().await;

    net.emit(&source, Value::string("not a number")).await;
    until("the error is reported", || {
        !capture.entries("process failed").is_empty()
    })
    .await;

    let failed = &capture.entries("process failed")[0];
    assert_eq!(
        failed.field("node"),
        Some(node_id(&ma, &add).await.as_str())
    );
    assert!(
        failed
            .field("error")
            .unwrap()
            .contains("expected an integer")
    );

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_call_cancelled_before_it_starts_is_reported() {
    let name = "trace_test_cancelled_before";
    let (capture, _guard) = Capture::install();

    let token = CancellationToken::new();
    token.cancel();
    let ctx = ModuleContext::new().with_cancel_token(token);
    let result = ma::tool::call_tool(ctx, name, Value::unit()).await;
    assert!(matches!(result, Err(ma::Error::Cancelled)));

    let of_call = |e: &Entry| e.field("tool") == Some(name);
    assert!(capture.find("cancelled", of_call).is_some());
    assert!(capture.find("tool failed", of_call).is_none());
}

/// A Custom Tool answered by an Add module, which fails on anything but an
/// integer and so leaves such a call to its timeout.
async fn adding_tool(net: &Net, name: &str) -> String {
    let tool = net
        .module(
            CUSTOM_TOOL_DEF,
            &[
                ("name", Value::string(name)),
                ("timeout_secs", Value::integer(1)),
            ],
        )
        .await;
    let add = net
        .module(AddModule::DEF_NAME, &[(CONFIG_ADD, Value::integer(1))])
        .await;
    net.connect((&tool, TOOL_IN), (&add, PORT_IN)).await;
    net.connect((&add, PORT_OUT), (&tool, TOOL_OUT)).await;
    net.start().await;
    until("the tool is registered", || get_tool(name).is_some()).await;
    add
}

#[tokio::test]
async fn a_released_call_instance_leaves_its_values_and_errors() {
    let name = "trace_test_per_call";
    let (capture, _guard) = Capture::install();
    let ma = setup().await;
    let net = Net::new(&ma);
    let add = adding_tool(&net, name).await;
    let add_node = node_id(&ma, &add).await;

    let result = ma::tool::call_tool(ModuleContext::new(), name, Value::integer(1)).await;
    assert_eq!(result.unwrap(), Value::integer(2));
    let failed = ma::tool::call_tool(ModuleContext::new(), name, Value::string("x")).await;
    assert!(failed.is_err());
    until("the instances are released", || instance_count(&net) == 0).await;
    until("both releases are reported", || {
        capture.entries("instance released").len() == 2
    })
    .await;

    let calls = capture.entries("tool.call");
    assert_eq!(calls.len(), 2);
    let instances: Vec<&str> = calls
        .iter()
        .map(|call| call.field("call_instance").unwrap())
        .collect();
    assert!(instances.iter().all(|i| i.starts_with("scoped:")));
    assert_ne!(instances[0], instances[1]);

    // The copies are gone; what they did is found by node and instance.
    let in_instance = |instance: &str| {
        let instance = instance.to_string();
        let add_node = add_node.clone();
        move |e: &Entry| {
            e.field("node") == Some(&add_node) && e.field("instance") == Some(&instance)
        }
    };
    let input = capture.find("in", in_instance(instances[0])).unwrap();
    assert_eq!(input.field("value"), Some("1"));
    let output = capture.find("out", in_instance(instances[0])).unwrap();
    assert_eq!(output.field("value"), Some("2"));
    assert!(
        capture
            .find("process failed", in_instance(instances[0]))
            .is_none()
    );

    let input = capture.find("in", in_instance(instances[1])).unwrap();
    assert_eq!(input.field("value"), Some("\"x\""));
    let error = capture
        .find("process failed", in_instance(instances[1]))
        .unwrap();
    assert!(
        error
            .field("error")
            .unwrap()
            .contains("expected an integer")
    );
    assert!(capture.find("tool failed", |_| true).is_some());

    net.stop().await;
    ma.quit();
}
