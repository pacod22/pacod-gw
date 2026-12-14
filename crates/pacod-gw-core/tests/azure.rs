//! Azure OpenAI against the mock's emulation of its v1 API: the key in `api-key`, models by
//! their deployment name, the probe that finds a deployment, the content filters' empty first
//! chunk, and proxy mode on Azure's dated paths, whose deployment is in the path.

mod common;

use common::{Fixture, IngestSink, PROVIDER_SECRET, TestGw};
use pacod_gw_testkit::mock::MockProvider;
use serde_json::{Value, json};

struct World {
    gw: TestGw,
    mock: MockProvider,
    sink: IngestSink,
    fx: Fixture,
    provider: String,
}

/// A gateway with an `azure` provider made from the preset at the mock's resource, the
/// deployments `gpt-5.6-luna` (as `azure/luna`) and `text-embedding-3-small` (as
/// `azure/embed`) activated through the probe and granted to the fixture.
async fn setup() -> World {
    let sink = IngestSink::start().await;
    let mock = MockProvider::spawn().await;
    let gw = TestGw::start(Some(&sink)).await;
    let fx = gw.fixture("openai", &format!("{}/v1", mock.base_url())).await;
    let (st, presets) = gw.api("GET", "/provider-presets", None).await;
    assert_eq!(st, 200);
    let preset = presets.as_array().unwrap().iter().find(|p| p["name"] == "azure").expect("the azure preset").clone();
    assert_eq!((preset["auth"].as_str(), preset["catalog_vendor"].as_str()), (Some("api_key"), Some("azure")));
    let base = mock.base_url();
    let provider = gw
        .create(
            "/providers",
            json!({ "name": "azure", "display_name": preset["display_name"], "family": preset["family"],
                    "auth": preset["auth"], "quirks": preset["quirks"],
                    "base_url": format!("{base}/emulate/azure/openai/v1"),
                    // Proxy mode's paths start at the resource's root, as on Azure.
                    "proxy_base_url": format!("{base}/emulate/azure") }),
        )
        .await
        .id;
    gw.create(&format!("/providers/{provider}/credentials"), json!({ "secret": PROVIDER_SECRET })).await;
    for (name, deployment, extra) in [
        ("azure/luna", "gpt-5.6-luna", json!({ "free": true, "capability_preset": "openai-gpt-5-6" })),
        (
            "azure/embed",
            "text-embedding-3-small",
            json!({ "free": true, "kind": "embedding", "capability_preset": "embedding" }),
        ),
    ] {
        let id = gw.draft_model(&provider, name, deployment, extra).await;
        let (st, v) = gw.api("POST", &format!("/models/{id}/transition"), Some(json!({ "to": "active" }))).await;
        assert_eq!(st, 200, "the probe finds {deployment}: {v}");
        gw.create(&format!("/orgs/{}/grants", fx.org), json!({ "model_id": id })).await;
    }
    World { gw, mock, sink, fx, provider }
}

fn hello(model: &str) -> Value {
    json!({ "model": model, "messages": [{ "role": "user", "content": "hello" }] })
}

fn data(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .map(|d| serde_json::from_str(d).unwrap_or_else(|e| panic!("{e}: {d}")))
        .collect()
}

impl World {
    async fn post(&self, path: &str, body: Value) -> (u16, String) {
        let r = self.gw.http.post(format!("{}{path}", self.gw.data)).bearer_auth(&self.fx.key).json(&body).send();
        let r = r.await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    /// The last request the mock received whose path ends with `end`.
    fn sent(&self, end: &str) -> pacod_gw_testkit::mock::CapturedRequest {
        let captured = self.mock.captured();
        captured.into_iter().rev().find(|c| c.path.ends_with(end)).unwrap_or_else(|| panic!("nothing sent to {end}"))
    }
}

#[tokio::test]
async fn the_probe_finds_deployments_by_name_with_the_key_in_api_key() {
    let w = setup().await;
    // Activation asked each deployment with an empty request, which Azure refuses after
    // finding the deployment.
    let chat = w.sent("/emulate/azure/openai/v1/chat/completions");
    assert_eq!(chat.json().unwrap(), json!({ "model": "gpt-5.6-luna", "messages": [] }));
    assert_eq!(chat.header("api-key"), Some(PROVIDER_SECRET));
    assert!(chat.header("authorization").is_none());
    let embed = w.sent("/emulate/azure/openai/v1/embeddings");
    assert_eq!(embed.json().unwrap(), json!({ "model": "text-embedding-3-small", "input": [] }));

    // A name the resource has no deployment for stays a draft.
    let id = w.gw.draft_model(&w.provider, "azure/nova", "gpt-5.6-nova", json!({ "free": true })).await;
    let (st, v) = w.gw.api("POST", &format!("/models/{id}/transition"), Some(json!({ "to": "active" }))).await;
    assert_ne!(st, 200, "{v}");
    assert!(v.to_string().contains("no deployment named \\\"gpt-5.6-nova\\\""), "{v}");

    // The provider's own probe asks the resource with the key and names no models: its list
    // holds what the resource could deploy.
    let (st, v) = w.gw.api("POST", &format!("/providers/{}/probe", w.provider), Some(json!({}))).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["ok"], true, "{v}");
    assert!(v["models"].is_null(), "{v}");
    // Discovery cannot list deployments.
    let (st, v) = w.gw.api("GET", &format!("/providers/{}/discovery", w.provider), None).await;
    assert_eq!(st, 409, "{v}");
}

#[tokio::test]
async fn managed_calls_reach_the_deployment_with_the_resources_key() {
    let w = setup().await;
    // A caller's own `api-key` header is never relayed.
    let r =
        w.gw.http
            .post(format!("{}/v1/chat/completions", w.gw.data))
            .bearer_auth(&w.fx.key)
            .header("api-key", "the-callers-own-key")
            .json(&hello("azure/luna"))
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get("x-gw-upstream-request-id").is_some(), "Azure's request id is kept");
    let answer: Value = r.json().await.unwrap();
    assert!(answer["choices"][0]["message"]["content"].is_string(), "{answer}");
    let sent = w.sent("/emulate/azure/openai/v1/chat/completions");
    assert_eq!(sent.json().unwrap()["model"], "gpt-5.6-luna", "the deployment's name");
    assert_eq!(sent.header("api-key"), Some(PROVIDER_SECRET));
    assert!(sent.header("authorization").is_none());

    // The same dialect: the chunk of the prompt filters' results alone never reaches the
    // caller, who may read `choices[0]` of every chunk.
    let mut body = hello("azure/luna");
    body["stream"] = json!(true);
    body["stream_options"] = json!({ "include_usage": true });
    let (st, text) = w.post("/v1/chat/completions", body).await;
    assert_eq!(st, 200, "{text}");
    let chunks = data(&text);
    assert!(!chunks[0]["id"].as_str().unwrap_or_default().is_empty(), "{}", chunks[0]);
    assert!(chunks.iter().all(|c| c.get("prompt_filter_results").is_none()), "{text}");
    let last = chunks.last().unwrap();
    assert!(last["usage"]["completion_tokens"].as_u64().is_some_and(|n| n > 0), "{last}");

    // Translated: the message has an id.
    let r =
        w.gw.http
            .post(format!("{}/v1/messages", w.gw.data))
            .header("x-api-key", &w.fx.key)
            .header("anthropic-version", "2023-06-01")
            .json(&json!({ "model": "azure/luna", "max_tokens": 100, "stream": true,
                       "messages": [{ "role": "user", "content": "hello" }] }))
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 200);
    let events = data(&r.text().await.unwrap());
    let start = events.iter().find(|e| e["type"] == "message_start").expect("message_start");
    assert!(!start["message"]["id"].as_str().unwrap_or_default().is_empty(), "{start}");
    assert!(events.iter().any(|e| e["type"] == "message_stop"));

    // Responses, relayed to Azure's own.
    let (st, text) = w.post("/v1/responses", json!({ "model": "azure/luna", "input": "hello" })).await;
    assert_eq!(st, 200, "{text}");
    assert_eq!(w.sent("/emulate/azure/openai/v1/responses").json().unwrap()["model"], "gpt-5.6-luna");

    // Embeddings.
    let (st, text) = w.post("/v1/embeddings", json!({ "model": "azure/embed", "input": "hello" })).await;
    assert_eq!(st, 200, "{text}");
    let sent = w.sent("/emulate/azure/openai/v1/embeddings");
    assert_eq!(sent.json().unwrap()["model"], "text-embedding-3-small");
    assert_eq!(sent.header("api-key"), Some(PROVIDER_SECRET));
}

#[tokio::test]
async fn a_filtered_answer_and_a_refused_prompt_reach_the_caller() {
    let w = setup().await;
    w.mock.set_script(pacod_gw_testkit::mock::Behavior::parse_all(["stop=content_filter"]).unwrap());
    let (st, text) = w.post("/v1/chat/completions", hello("azure/luna")).await;
    assert_eq!(st, 200, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer["choices"][0]["finish_reason"], "content_filter");

    w.mock.set_script(pacod_gw_testkit::mock::Behavior::parse_all(["status=400,code=content_filter"]).unwrap());
    let (st, text) = w.post("/v1/chat/completions", hello("azure/luna")).await;
    assert_eq!(st, 400, "{text}");
    assert!(text.contains("content_filter"), "{text}");
}

#[tokio::test]
async fn proxy_mode_relays_the_dated_api_for_the_deployment_in_the_path() {
    let w = setup().await;
    w.gw.api(
        "PUT",
        &format!("/orgs/{}/workspaces/{}", w.fx.org, w.fx.ws),
        Some(json!({ "name": "prod", "tag_keys": ["purpose", "site"], "settings": { "audit": { "mode": "on" } } })),
    )
    .await;
    // The AzureOpenAI SDKs present the gateway's key in `api-key`.
    let proxy = |path: &str, body: Value| {
        w.gw.http.post(format!("{}/proxy/azure{path}", w.gw.data)).header("api-key", &w.fx.key).json(&body).send()
    };
    let dated = "/openai/deployments/gpt-5.6-luna/chat/completions?api-version=2024-10-21";
    let r = proxy(dated, hello("gpt-5.6-luna")).await.unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let sent = w.sent("chat/completions?api-version=2024-10-21");
    assert_eq!(sent.path, format!("/emulate/azure{dated}"));
    assert_eq!(sent.header("api-key"), Some(PROVIDER_SECRET), "the resource's key in place of the gateway's");

    // Credentials are kept out of the record, the gateway's key named by its id.
    let record = w.sink.wait_audit(1).await.remove(0);
    let text = serde_json::to_string(&record).unwrap();
    assert!(!text.contains(&w.fx.key) && !text.contains(PROVIDER_SECRET), "{text}");
    let c = &record.client_request;
    assert!(c.headers.iter().any(|(n, v)| n == "api-key" && *v == format!("[gateway key {}]", w.fx.key_id)));
    assert!(record.provider_requests[0].headers.iter().any(|(n, v)| n == "api-key" && v == "[removed]"));

    // The v1 API names the deployment in the body.
    let r = proxy("/openai/v1/chat/completions", hello("gpt-5.6-luna")).await.unwrap();
    assert_eq!(r.status(), 200);

    // Azure serves the path's deployment whatever the body says: that is the one checked, and
    // a path that would name another once normalised is refused.
    let reached = w.mock.captured().len();
    for path in [
        "/openai/deployments/gpt-5.6-sol/chat/completions?api-version=2024-10-21",
        "/openai/deployments/gpt-5.6-luna/..%2Fgpt-5.6-sol/chat/completions?api-version=2024-10-21",
        "/openai/deployments/gpt-5.6-luna/%2e%2e/gpt-5.6-sol/chat/completions?api-version=2024-10-21",
        "/openai/deployments/gpt-5.6-luna%2F..%2Fgpt-5.6-sol/chat/completions?api-version=2024-10-21",
    ] {
        let r = proxy(path, hello("gpt-5.6-luna")).await.unwrap();
        assert!(r.status().is_client_error(), "{path}: {}", r.status());
    }
    assert_eq!(w.mock.captured().len(), reached, "nothing refused reached the resource");
}

#[tokio::test]
async fn azure_addresses_are_checked_when_a_provider_is_made() {
    let gw = TestGw::start(None).await;
    let make = |url: &str| json!({ "name": "az", "family": "openai", "auth": "api_key", "base_url": url });
    for (url, says) in [
        ("https://YOUR-RESOURCE.openai.azure.com/openai/v1", "replace YOUR-RESOURCE"),
        ("https://acme.openai.azure.com", "use https://acme.openai.azure.com/openai/v1"),
        ("https://acme.openai.azure.com/openai/v1?api-version=2024-10-21", "api-version"),
        (
            "https://acme.openai.azure.com/openai/deployments/gpt-5.6-luna",
            "use https://acme.openai.azure.com/openai/v1",
        ),
    ] {
        let (st, v) = gw.api("POST", "/providers", Some(make(url))).await;
        assert_eq!(st, 422, "{url}: {v}");
        assert!(v.to_string().contains(says), "{url}: {v}");
    }
    // AI Foundry's own inference API, for proxy mode.
    let (st, v) = gw.api("POST", "/providers", Some(make("https://acme.services.ai.azure.com/models"))).await;
    assert_eq!(st, 201, "{v}");
    // Azure's scheme is for the OpenAI family.
    let (st, v) = gw
        .api(
            "POST",
            "/providers",
            Some(json!({ "name": "anth", "family": "anthropic", "auth": "api_key", "base_url": "https://x.example" })),
        )
        .await;
    assert_eq!(st, 422, "{v}");
}
