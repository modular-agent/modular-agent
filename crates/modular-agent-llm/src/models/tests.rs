use super::*;
use serde_json::json;
use std::fs;

#[test]
fn sample_and_old_metadata_are_accepted() {
    let sample = ModelsFile::parse(include_str!("../../models.json.sample")).unwrap();
    let local = sample.providers["lmstudio"]
        .resolve("lmstudio", "qwen3-30b-a3b", &|_| None)
        .unwrap();
    assert_eq!(
        Value::Object(local.options),
        json!({"temperature":0.7, "top_p":0.8})
    );
    let old = ModelsFile::parse(
        r#"{
        "$schema":"https://example.org/schema.json",
        "providers":{
            "openai":{"apiKey":"${TOKEN}","models":[
                {"id":"m","name":"text /* */ //", "reasoning": true,
                "input":["text","image"],"thinkingLevelMap":{"low":null},
                "contextWindow":1000,"maxTokens":100,
                "cost":{"input":0.1,"output":1,"cacheRead":0,"cacheWrite":0}},
            ]},
            "claude":{},
            "extra":{"api":"anthropic-messages","baseUrl":"http://localhost:8080",},
        }, /* end */
    }"#,
    )
    .unwrap();
    let openai = &old.providers["openai"];
    let model = openai
        .resolve("openai", "m", &|v| (v == "TOKEN").then(|| "secret".into()))
        .unwrap();
    assert!(model.options.is_empty());
    assert_eq!(model.base_url, "https://api.openai.com/v1");
    assert_eq!(model.api_key.as_deref(), Some("secret"));
    assert!(openai.resolve("openai", "m", &|_| None).is_err());
    for name in ["claude", "extra"] {
        assert!(old.providers[name].resolve(name, "m", &|_| None).is_err());
    }
}

#[test]
fn reloads_edits_and_recovers_without_stale_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.json");
    let workspace = dir.path().join("local.json");
    let mut models = Models::default();
    let mut resolve = |s: &str| models.resolve(Some(&user), &workspace, s, &|_| None);
    for invalid in [
        "",
        "/model",
        "openai/",
        "missing",
        "unknown/provider",
        "claude/m",
    ] {
        assert!(resolve(invalid).is_err());
    }
    let model = resolve("openai/org/model").unwrap();
    assert_eq!(model.id, "org/model");
    assert!(model.api_key.is_none());
    fs::write(&user, r#"{"providers":{"openai":{"apiKey":"user"}}}"#).unwrap();
    assert_eq!(
        resolve("openai/m").unwrap().api_key.as_deref(),
        Some("user")
    );
    for key in ["one", "two"] {
        fs::write(
            &workspace,
            json!({"providers":{"openai":{"apiKey":key}}}).to_string(),
        )
        .unwrap();
        assert_eq!(resolve("openai/m").unwrap().api_key.as_deref(), Some(key));
    }
    fs::write(
        &workspace,
        r#"{"providers":{"openai":{"apiKey":"secret","bad":1}}}"#,
    )
    .unwrap();
    for _ in 0..2 {
        let error = resolve("openai/m").err().unwrap().to_string();
        assert!(error.contains("local.json") && !error.contains("secret"));
    }
    fs::write(&workspace, r#"{"providers":{"openai":{}}}"#).unwrap();
    assert!(resolve("openai/m").unwrap().api_key.is_none());
    fs::remove_file(&workspace).unwrap();
    assert_eq!(
        resolve("openai/m").unwrap().api_key.as_deref(),
        Some("user")
    );
}

#[test]
fn rejects_invalid_providers_and_reserved_options() {
    for source in [
        "{,}",
        "{} /*",
        "[]",
        r#"{"providers":{"example":{}}}"#,
        r#"{"providers":{"openai":{"models":[{"id":"m"},{"id":"m"}]}}}"#,
        r#"{"providers":{"openai":{"api":"openai-completions"}}}"#,
    ] {
        assert!(ModelsFile::parse(source).is_err(), "{source}");
    }
    for key in ["model", "messages", "stream"] {
        for entry in [
            json!({"options":{(key):false}}),
            json!({"models":[{"id":"m","options":{(key):false}}]}),
        ] {
            let file = json!({"providers":{"openai":entry}});
            assert!(ModelsFile::parse(&file.to_string()).is_err());
        }
    }
}
