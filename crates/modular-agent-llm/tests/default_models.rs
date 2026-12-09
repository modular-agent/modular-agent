#![recursion_limit = "256"]

use modular_agent_core::{AsModule, ModularAgent, ModuleContext, Value};
use modular_agent_llm::{
    chat::ChatModule, completion::CompletionModule, embeddings::EmbeddingsModule,
};

#[tokio::test]
async fn defaults_and_explicit_models_survive_module_creation() {
    let ma = ModularAgent::init().unwrap();
    let patch = ma.new_patch().unwrap();
    #[allow(unused_mut)]
    let mut cases = vec![
        (ChatModule::DEF_NAME, "openai/gpt-6-luna"),
        (CompletionModule::DEF_NAME, ""),
        (EmbeddingsModule::DEF_NAME, "openai/text-embedding-3-small"),
    ];
    #[cfg(feature = "openai")]
    cases.push((
        modular_agent_llm::responses::ResponsesModule::DEF_NAME,
        "openai/gpt-6.1-terra",
    ));
    for (name, expected) in cases {
        let definition = ma.get_module_definition(name).unwrap();
        let id = ma
            .add_module(patch.clone(), definition.to_spec())
            .await
            .unwrap();
        let module = ma.get_module(&id).unwrap();
        assert_eq!(
            module
                .lock()
                .await
                .configs()
                .unwrap()
                .get_string_or_default("model"),
            expected
        );

        let mut spec = definition.to_spec();
        spec.configs = Some(
            [("model".into(), Value::string("custom/existing-model"))]
                .into_iter()
                .collect(),
        );
        let id = ma.add_module(patch.clone(), spec).await.unwrap();
        let module = ma.get_module(&id).unwrap();
        assert_eq!(
            module
                .lock()
                .await
                .configs()
                .unwrap()
                .get_string_or_default("model"),
            "custom/existing-model"
        );
    }
}

#[tokio::test]
async fn completion_requires_a_model_instead_of_silently_dropping_input() {
    let ma = ModularAgent::init().unwrap();
    let patch = ma.new_patch().unwrap();
    let definition = ma
        .get_module_definition(CompletionModule::DEF_NAME)
        .unwrap();
    let id = ma.add_module(patch, definition.to_spec()).await.unwrap();
    let module = ma.get_module(&id).unwrap();
    let mut guard = module.lock().await;
    let completion = guard.as_module_mut::<CompletionModule>().unwrap();
    let error = completion
        .process(
            ModuleContext::new(),
            "prompt".into(),
            Value::string("hello"),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("explicit model"));
}
