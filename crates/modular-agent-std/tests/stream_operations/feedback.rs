//! Section 4. Ordinary Core wires carry both the initial input and the feedback.
use super::numbers;
use super::patch::{Event::*, *};
use super::properties::{MAX_STREAMS, MAX_VALUES, run};
use modular_agent_core::{
    AsModule, ModularAgent, ModuleContext, ModuleData, ModuleOutput, ModuleSpec, Result, Value,
    async_trait, modular_agent,
};
use proptest::{collection::vec, prelude::*};
use serde_json::{Value as Json, json};

// Collect delays the side branch until the original stream has ended.
#[modular_agent(title = "Feedback", category = "Tests", inputs = ["array"], outputs = ["value"])]
struct Feedback {
    data: ModuleData,
}

#[async_trait]
impl AsModule for Feedback {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        for item in value.as_array().unwrap() {
            match item.as_i64().unwrap() {
                -1 => self.output(ctx.clone(), "value", Value::integer(1)).await?,
                -2 => {
                    self.open_sequence(ctx.clone(), "value")
                        .await?
                        .finish()
                        .await?
                }
                _ => {}
            }
        }
        Ok(())
    }
}

async fn number_patch(values: &[i64], connected: bool) -> Vec<(usize, Event)> {
    let p = Patch::new().await;
    let (relay, mut arrivals) = p.probe(&p.input, "value", Operation::Forward, None).await;
    let mut output = p.record(&relay, "value").await;
    let collect = p.add(COLLECT, None).await;
    let feedback = p.add(Feedback::DEF_NAME, None).await;
    p.wire(&relay, "value", &collect, "value", None).await;
    p.wire(&collect, "array", &feedback, "array", None).await;
    if connected {
        p.wire(&feedback, "value", &relay, "value", None).await;
    }
    p.start().await;
    let mut input = p.open().await;
    for value in numbers(values) {
        input.write(value).await.unwrap();
    }
    input.finish().await.unwrap();
    settle().await;
    p.stop().await;
    let events = output.drain();
    assert_eq!(arrivals.drain(), events);
    events
}

fn expected(streams: &[&[i64]]) -> Vec<(usize, Event)> {
    streams
        .iter()
        .enumerate()
        .flat_map(|(i, values)| framed(numbers(values)).into_iter().map(move |e| (i, e)))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn the_return_wire_is_live_but_does_not_split_the_forward_stream() {
    assert_eq!(number_patch(&[1, 2], true).await, expected(&[&[1, 2]]));
    assert_eq!(number_patch(&[-1], false).await, expected(&[&[-1]]));
    assert_eq!(number_patch(&[-1], true).await, expected(&[&[-1], &[1]]));
    assert_eq!(number_patch(&[-2], true).await, expected(&[&[-2], &[]]));
}

fn question(to: &str, city: &str) -> Json {
    json!({"to": to, "messages": [{"question": city}]})
}

enum Action {
    Call(Json),
    Answer(String),
}

// The model only sees messages. It cannot route a reply or identify the sender.
fn model(messages: &[Json]) -> Action {
    match messages {
        [question] => Action::Call(json!({
            "id": "x", "tool": "weather", "city": question["question"]
        })),
        [question, _, _] if question["question"] == "Kyoto" => Action::Call(json!({
            "id": "y", "tool": "rain", "city": "Kyoto"
        })),
        [.., last] if last.get("result").is_some() => {
            let answers: Vec<_> = messages
                .iter()
                .filter_map(|m| m["result"].as_str())
                .collect();
            Action::Answer(answers.join(", "))
        }
        _ => panic!("unexpected history: {messages:?}"),
    }
}

#[modular_agent(title = "Inference", category = "Tests", inputs = ["conversation"], outputs = ["request", "reply"])]
struct Inference {
    data: ModuleData,
}

#[async_trait]
impl AsModule for Inference {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let mut conversation = value.to_json();
        match model(conversation["messages"].as_array().unwrap()) {
            Action::Call(call) => {
                conversation["call"] = call;
                self.output(ctx, "request", Value::from_json(conversation)?)
                    .await
            }
            Action::Answer(text) => {
                let reply = json!({"to": conversation["to"], "text": text});
                self.output(ctx, "reply", Value::from_json(reply)?).await
            }
        }
    }
}

#[modular_agent(title = "Tools", category = "Tests", inputs = ["request", "finish"], outputs = ["conversation"])]
struct Tools {
    data: ModuleData,
    pending: Vec<(ModuleContext, Json)>,
}

#[async_trait]
impl AsModule for Tools {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            pending: Vec::new(),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        if port == "request" {
            self.pending.push((ctx, value.to_json()));
            return Ok(());
        }
        // The driver picks an invocation by position, never a recipient or call ID.
        let (ctx, mut conversation) = self.pending.remove(value.as_i64().unwrap() as usize);
        let call = conversation
            .as_object_mut()
            .unwrap()
            .remove("call")
            .unwrap();
        let text = match (
            call["tool"].as_str().unwrap(),
            call["city"].as_str().unwrap(),
        ) {
            ("weather", "Kyoto") => "Sunny in Kyoto",
            ("weather", "Sapporo") => "Snow in Sapporo",
            ("rain", "Kyoto") => "20% chance of rain",
            _ => panic!("unexpected call: {call}"),
        };
        let result = json!({"id": call["id"], "result": text});
        conversation["messages"]
            .as_array_mut()
            .unwrap()
            .extend([call, result]);
        self.output(ctx, "conversation", Value::from_json(conversation)?)
            .await
    }
}

// Reject even an empty stream on an inactive port.
fn singles(log: &mut Log) -> Vec<Json> {
    log.drain()
        .chunks(3)
        .map(|chunk| match chunk {
            [(i, Start), (j, Item(value)), (k, End)] if i == j && j == k => value.to_json(),
            _ => panic!("expected a complete singleton stream, got {chunk:?}"),
        })
        .collect()
}

struct Agent {
    p: Patch,
    control: String,
    tools: String,
    requests: Log,
    returns: Log,
    replies: Log,
}

async fn inference(p: &Patch) -> (String, Log, Log) {
    let infer = p.add(Inference::DEF_NAME, None).await;
    p.wire(&p.input, "value", &infer, "conversation", None)
        .await;
    let requests = p.record(&infer, "request").await;
    let replies = p.record(&infer, "reply").await;
    (infer, requests, replies)
}

impl Agent {
    async fn new() -> Self {
        let p = Patch::new().await;
        let (infer, requests, replies) = inference(&p).await;
        let control = p.add(EXT_IN, None).await;
        let tools = p.add(Tools::DEF_NAME, None).await;
        p.wire(&control, "value", &tools, "finish", None).await;
        p.wire(&infer, "request", &tools, "request", None).await;
        p.wire(&tools, "conversation", &infer, "conversation", None)
            .await;
        let returns = p.record(&tools, "conversation").await;
        p.start().await;
        Self {
            p,
            control,
            tools,
            requests,
            returns,
            replies,
        }
    }

    async fn pending(&self) -> usize {
        let tools = self.p.ma.get_module(&self.tools).unwrap();
        let module = tools.lock().await;
        module.as_module::<Tools>().unwrap().pending.len()
    }

    async fn finish(&self, index: usize) {
        self.p
            .single_from(&self.control, Value::integer(index as i64))
            .await;
        settle().await;
    }

    async fn stop(mut self) {
        settle().await;
        assert_eq!(self.pending().await, 0);
        self.p.stop().await;
        self.requests.assert_empty();
        self.returns.assert_empty();
        self.replies.assert_empty();
    }
}

#[tokio::test(start_paused = true)]
async fn reverse_completion_preserves_both_histories_and_reply_destinations() {
    let mut agent = Agent::new().await;
    let mut input = agent.p.open().await;
    for q in [question("A", "Kyoto"), question("B", "Sapporo")] {
        input.write(Value::from_json(q).unwrap()).await.unwrap();
    }
    settle().await;
    let kyoto = json!({"id": "x", "tool": "weather", "city": "Kyoto"});
    let sapporo = json!({"id": "x", "tool": "weather", "city": "Sapporo"});
    let rain = json!({"id": "y", "tool": "rain", "city": "Kyoto"});
    assert_eq!(agent.pending().await, 2);
    assert_eq!(
        singles(&mut agent.requests),
        [
            json!({"to": "A", "messages": [{"question": "Kyoto"}], "call": kyoto}),
            json!({"to": "B", "messages": [{"question": "Sapporo"}], "call": sapporo}),
        ]
    );
    agent.returns.assert_empty();
    agent.replies.assert_empty();

    agent.finish(1).await;
    assert_eq!(agent.pending().await, 1);
    assert_eq!(
        singles(&mut agent.returns),
        [json!({"to": "B", "messages": [
            {"question": "Sapporo"}, sapporo, {"id": "x", "result": "Snow in Sapporo"}
        ]})]
    );
    assert_eq!(
        singles(&mut agent.replies),
        [json!({"to": "B", "text": "Snow in Sapporo"})]
    );
    agent.requests.assert_empty();

    agent.finish(0).await;
    let mut history = vec![
        json!({"question": "Kyoto"}),
        kyoto,
        json!({"id": "x", "result": "Sunny in Kyoto"}),
    ];
    assert_eq!(agent.pending().await, 1);
    assert_eq!(
        singles(&mut agent.returns),
        [json!({"to": "A", "messages": history})]
    );
    assert_eq!(
        singles(&mut agent.requests),
        [json!({"to": "A", "messages": history, "call": rain})]
    );
    agent.replies.assert_empty();

    agent.finish(0).await;
    history.extend([rain, json!({"id": "y", "result": "20% chance of rain"})]);
    assert_eq!(agent.pending().await, 0);
    assert_eq!(
        singles(&mut agent.returns),
        [json!({"to": "A", "messages": history})]
    );
    assert_eq!(
        singles(&mut agent.replies),
        [json!({"to": "A", "text": "Sunny in Kyoto, 20% chance of rain"})]
    );
    input.finish().await.unwrap();
    agent.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_final_answer_starts_no_tool_stream_with_or_without_feedback() {
    let mut agent = Agent::new().await;
    agent
        .p
        .single(Value::from_json(question("B", "Sapporo")).unwrap())
        .await;
    settle().await;
    assert_eq!(singles(&mut agent.requests).len(), 1);
    agent.finish(0).await;
    let [history] = singles(&mut agent.returns).try_into().unwrap();
    let replies = singles(&mut agent.replies);
    assert_eq!(replies, [json!({"to": "B", "text": "Snow in Sapporo"})]);
    agent.stop().await;

    // Replay the returned conversation with only a recorder on the tool output.
    let p = Patch::new().await;
    let (_, mut requests, mut direct) = inference(&p).await;
    p.start().await;
    p.single(Value::from_json(history).unwrap()).await;
    settle().await;
    p.stop().await;
    requests.assert_empty();
    assert_eq!(singles(&mut direct), replies);
}

#[derive(Debug, PartialEq)]
struct Trace {
    requests: Vec<Json>,
    returns: Vec<Json>,
    replies: Vec<Json>,
}

impl Trace {
    fn for_recipient(&self, to: &Json) -> Self {
        let select = |values: &[Json]| values.iter().filter(|v| v["to"] == *to).cloned().collect();
        Self {
            requests: select(&self.requests),
            returns: select(&self.returns),
            replies: select(&self.replies),
        }
    }
}

async fn conversations(inputs: &[Json], openings: usize, choices: &[usize]) -> Trace {
    let mut agent = Agent::new().await;
    let mut sources = Vec::new();
    for _ in 0..openings {
        sources.push(agent.p.open().await);
    }
    for (i, q) in inputs.iter().enumerate() {
        sources[i % openings]
            .write(Value::from_json(q.clone()).unwrap())
            .await
            .unwrap();
    }
    settle().await;
    assert_eq!(agent.pending().await, inputs.len());
    agent.replies.assert_empty();
    agent.returns.assert_empty();

    for choice in choices {
        let pending = agent.pending().await;
        if pending == 0 {
            break;
        }
        agent.finish(choice % pending).await;
    }
    assert_eq!(agent.pending().await, 0);
    let trace = Trace {
        requests: singles(&mut agent.requests),
        returns: singles(&mut agent.returns),
        replies: singles(&mut agent.replies),
    };
    let calls = inputs.len()
        + inputs
            .iter()
            .filter(|q| q["messages"][0]["question"] == "Kyoto")
            .count();
    assert_eq!(trace.requests.len(), calls);
    assert_eq!(trace.returns.len(), calls);
    assert_eq!(trace.replies.len(), inputs.len());
    for source in sources {
        source.finish().await.unwrap();
    }
    agent.stop().await;
    trace
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(proptest::test_runner::FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn overlapping_calls_match_each_conversation_run_alone(
        questions in vec(any::<bool>(), 2..=MAX_STREAMS),
        openings in 1..=MAX_STREAMS,
        choices in vec(0usize..MAX_STREAMS, 2 * MAX_STREAMS),
    ) {
        let inputs: Vec<_> = questions.iter().enumerate().map(|(i, &kyoto)| {
            let to = char::from(b'A' + i as u8).to_string();
            question(&to, if kyoto { "Kyoto" } else { "Sapporo" })
        }).collect();
        run(async {
            let combined = conversations(&inputs, openings, &choices).await;
            for input in &inputs {
                let solo = conversations(std::slice::from_ref(input), 1, &[0, 0]).await;
                assert_eq!(combined.for_recipient(&input["to"]), solo);
            }
        });
    }

    #[test]
    fn dormant_feedback_preserves_boundaries(values in vec(0i64..=8, 0..=MAX_VALUES)) {
        run(async {
            let direct = number_patch(&values, false).await;
            let connected = number_patch(&values, true).await;
            assert_eq!(connected, direct);
            assert_eq!(connected, expected(&[&values]));
        });
    }
}
