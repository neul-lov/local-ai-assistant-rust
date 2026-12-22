//! The cloud adapter against a fake server on 127.0.0.1.

mod fake_cloud;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::json;

use fake_cloud::{Answer, FakeCloud};
use lai_contracts::components::accounts::Secret;
use lai_contracts::components::llm::{CompleteOptions, LanguageModel};
use lai_contracts::components::model_runtime::{ChatMessage, SamplingOverrides};
use lai_contracts::components::routing::{
    CloudEndpoint, CloudEndpointSource, CloudFailure, CloudModel, RETRY_AFTER_DETAIL,
};
use lai_contracts::errors::LaiResult;
use lai_infra_cloud::{CloudLanguageModel, ToolDefinition};

const KEY: &str = "test-key-never-shown";

struct Fixed(Option<String>);

#[async_trait]
impl CloudEndpointSource for Fixed {
    async fn endpoint(&self) -> LaiResult<Option<CloudEndpoint>> {
        Ok(self.0.clone().map(|base_url| CloudEndpoint {
            provider: "groq".into(),
            base_url,
            model: "free-model".into(),
            key: Some(Secret::new(KEY)),
            context_length: 8000,
        }))
    }

    fn describe(&self) -> (String, i64) {
        ("free-model".into(), 8000)
    }
}

fn model(base_url: &str) -> CloudLanguageModel {
    CloudLanguageModel::new(
        Arc::new(Fixed(Some(base_url.into()))),
        Arc::new(|| Duration::from_millis(400)),
    )
    .unwrap()
}

fn hi() -> Vec<ChatMessage> {
    vec![ChatMessage::user("안녕")]
}

fn with_schema() -> CompleteOptions {
    CompleteOptions {
        json_schema: Some(r#"{"type":"object"}"#.into()),
        max_tokens: Some(24),
        ..CompleteOptions::new("t", "t")
    }
}

#[tokio::test]
async fn an_answer_is_streamed_and_counted() {
    let cloud = FakeCloud::start().await;
    cloud.push(Answer::text("안녕하세요!"));
    let m = model(&cloud.base_url);
    let chunks: Vec<_> = m
        .stream(hi(), SamplingOverrides::default(), None)
        .await
        .unwrap()
        .map(|c| c.unwrap())
        .collect()
        .await;
    assert!(chunks.len() >= 3);
    let text: String = chunks.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(text, "안녕하세요!");
    let last = chunks.last().unwrap();
    assert!(last.finished);
    assert_eq!(
        (last.prompt_tokens, last.completion_tokens),
        (Some(11), Some(7))
    );
    let seen = &cloud.seen()[0];
    assert_eq!(seen.path, "/v1/chat/completions");
    assert_eq!(
        seen.authorization.as_deref(),
        Some("Bearer test-key-never-shown")
    );
    assert_eq!(seen.body["model"], "free-model");
    assert_eq!(
        seen.body["messages"][0],
        json!({"role": "user", "content": "안녕"})
    );
}

#[tokio::test]
async fn failures_are_typed_and_hold_nothing_private() {
    let cloud = FakeCloud::start().await;
    let secret_body = format!(r#"{{"error":{{"message":"bad {KEY} 안녕","code":"x"}}}}"#);
    for (status, expected) in [
        (429, CloudFailure::RateLimited),
        (500, CloudFailure::Server),
        (503, CloudFailure::Server),
        (401, CloudFailure::Auth),
        (413, CloudFailure::TooLarge),
    ] {
        cloud.push(Answer::Status(status, Some(17), secret_body.clone()));
        let err = model(&cloud.base_url)
            .complete(hi(), CompleteOptions::default())
            .await
            .unwrap_err();
        assert_eq!(CloudFailure::of(&err), Some(expected), "{status}");
        assert_eq!(err.details[RETRY_AFTER_DETAIL], 17);
        let shown = format!("{err:?} {err}");
        for private in [KEY, "안녕", "127.0.0.1"] {
            assert!(!shown.contains(private), "{status}: {shown}");
        }
    }
}

#[tokio::test]
async fn no_connection_no_answer_and_a_broken_stream_are_told_apart() {
    let gone = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/v1", listener.local_addr().unwrap())
    };
    let failed = |m: CloudLanguageModel| async move {
        let err = m
            .complete(hi(), CompleteOptions::default())
            .await
            .unwrap_err();
        CloudFailure::of(&err).unwrap()
    };
    assert_eq!(failed(model(&gone)).await, CloudFailure::Offline);
    let cloud = FakeCloud::start().await;
    cloud
        .push(Answer::Silent)
        .push(Answer::Broken(vec!["half an ans".into()]))
        .push(Answer::StreamError(vec!["half".into()], 429))
        .push(Answer::Text(vec![]));
    assert_eq!(failed(model(&cloud.base_url)).await, CloudFailure::Timeout);
    assert_eq!(
        failed(model(&cloud.base_url)).await,
        CloudFailure::BadResponse
    );
    assert_eq!(
        failed(model(&cloud.base_url)).await,
        CloudFailure::RateLimited
    );
    assert_eq!(
        failed(model(&cloud.base_url)).await,
        CloudFailure::BadResponse
    );
}

#[tokio::test]
async fn a_schema_steps_down_to_a_function_call_and_is_remembered() {
    let cloud = FakeCloud::start().await;
    cloud
        .push(Answer::status(400))
        .push(Answer::status(400))
        .push(Answer::Call(
            "answer".into(),
            vec!["{\"use_".into(), "tools\":true}".into()],
        ))
        .push(Answer::Call("answer".into(), vec!["{}".into()]));
    let m = model(&cloud.base_url);
    let answer = m.complete(hi(), with_schema()).await.unwrap();
    assert_eq!(answer.text, r#"{"use_tools":true}"#);
    assert_eq!(cloud.count(), 3);
    assert!(cloud.seen()[0].body.get("response_format").is_some());
    // The next one starts with the way that worked.
    let chunks: Vec<_> = m
        .stream(
            hi(),
            SamplingOverrides::default(),
            with_schema().json_schema,
        )
        .await
        .unwrap()
        .map(|c| c.unwrap().text)
        .collect()
        .await;
    assert_eq!(chunks.concat(), "{}");
    assert_eq!(cloud.count(), 4);
    assert!(cloud.seen()[3].body.get("tools").is_some());
}

#[tokio::test]
async fn tools_can_be_called() {
    let cloud = FakeCloud::start().await;
    cloud.push(Answer::Call(
        "web_search".into(),
        vec!["{\"query\":".into(), "\"rust\"}".into()],
    ));
    let tools = [ToolDefinition {
        name: "web_search".into(),
        description: "Search the web.".into(),
        parameters: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
    }];
    let reply = model(&cloud.base_url)
        .complete_with_tools(hi(), &tools, &CompleteOptions::default())
        .await
        .unwrap();
    assert_eq!(reply.tool_calls.len(), 1);
    assert_eq!(reply.tool_calls[0].id, "call_1");
    assert_eq!(reply.tool_calls[0].name, "web_search");
    assert_eq!(reply.tool_calls[0].arguments, r#"{"query":"rust"}"#);
    assert_eq!(cloud.seen()[0].body["tool_choice"], "auto");
}

#[tokio::test]
async fn an_unsafe_address_or_a_missing_key_sends_nothing() {
    let err = model("http://example.com/v1")
        .complete(hi(), CompleteOptions::default())
        .await
        .unwrap_err();
    assert_eq!(CloudFailure::of(&err), Some(CloudFailure::Rejected));
    let none = CloudLanguageModel::new(Arc::new(Fixed(None)), Arc::new(|| Duration::from_secs(1)))
        .unwrap();
    assert!(!none.configured().await);
    let err = none
        .complete(hi(), CompleteOptions::default())
        .await
        .unwrap_err();
    assert_eq!(CloudFailure::of(&err), Some(CloudFailure::Auth));
}
