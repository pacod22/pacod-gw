//! Azure OpenAI's v1 API, under `/emulate/azure/openai/v1/…`, as Azure's documentation
//! describes it (nothing recorded).
//!
//! What sets it apart from OpenAI's own API:
//!
//! - **The key** comes in `api-key`. A call without one is refused with 401, Azure's message
//!   and code `401`.
//! - **Deployments.** A call names a deployment of the resource as its model. The mock's are
//!   [`DEPLOYMENTS`]; any other name answers 404 `DeploymentNotFound`. Azure routes a call to its
//!   deployment before it reads the body, so a known deployment refuses an empty request with 400
//!   (the gateway's activation probe relies on that).
//! - **The model list** (`GET …/models`) names the models the resource could deploy, not its
//!   deployments.
//! - **Content filters.** A stream opens with a chunk of the prompt filters' results alone: no
//!   choices, an empty id and model. Each choice carries its content filters' results. A
//!   scripted `stop=content_filter` ends an answer as a filtered one, and a scripted
//!   `status=400,code=content_filter` refuses the prompt as Azure does.
//! - **The dated API** below `/openai/deployments/{deployment}/…?api-version=…`, which the
//!   gateway relays in proxy mode only: the path names the deployment, and the body's `model`
//!   is ignored.

use axum::http::{HeaderMap, Method};
use bytes::Bytes;
use serde_json::{Value, json};

use super::flavour::Flavour;
use super::server::{ApiError, Call, Reply};

/// The deployments of the mock's resource: each named after its model, as the Azure portal
/// names them.
pub const DEPLOYMENTS: &[&str] = &["gpt-5.6-luna", "gpt-5.6-sol", "text-embedding-3-small"];

/// The models the resource could deploy, as `GET /openai/v1/models` lists them: versions, not
/// deployments.
const BASE_MODELS: &[&str] = &["gpt-5.6-luna-2026-10-01", "gpt-5.6-sol-2026-10-01", "text-embedding-3-small"];

/// Routes a call below the emulation prefix.
pub(super) fn route(method: &Method, headers: &HeaderMap, call: &Call<'_>) -> Result<Reply, ApiError> {
    authorize(headers)?;
    if let Some(rest) = call.path.strip_prefix("/openai/deployments/") {
        return dated(method, rest, call);
    }
    let Some(rest) = call.path.strip_prefix("/openai/v1/") else {
        return Err(ApiError::new(404, "Resource not found").with_code("404"));
    };
    serve(method, rest, call)
}

/// The dated API: the deployment comes from the path and takes the body's place as the model.
fn dated(method: &Method, rest: &str, call: &Call<'_>) -> Result<Reply, ApiError> {
    if !call.query.split('&').any(|pair| pair.starts_with("api-version=")) {
        return Err(ApiError::new(404, "Resource not found").with_code("404"));
    }
    let (deployment, operation) = rest.split_once('/').unwrap_or((rest, ""));
    let mut request = call.json_object()?;
    request["model"] = json!(deployment);
    let body = Bytes::from(request.to_string());
    serve(method, operation, &Call { body: &body, ..*call })
}

/// One operation of the v1 API, `operation` below `/openai/v1/`.
fn serve(method: &Method, operation: &str, call: &Call<'_>) -> Result<Reply, ApiError> {
    match (method.as_str(), operation) {
        ("GET", "models") => Ok(models()),
        ("POST", "chat/completions") => {
            let request = deployment(call)?;
            if request.get("messages").and_then(Value::as_array).is_some_and(Vec::is_empty) {
                return Err(ApiError::bad_request("[] is too short - 'messages'"));
            }
            super::openai::chat_completions(call, Flavour::Azure)
        }
        ("POST", "responses") => {
            deployment(call)?;
            super::responses::create(call)
        }
        ("POST", "embeddings") => {
            let request = deployment(call)?;
            if request.get("input").is_some_and(|i| i.as_array().is_some_and(Vec::is_empty) || i == "") {
                return Err(ApiError::bad_request("'$.input' is invalid"));
            }
            super::openai::embeddings(call)
        }
        _ => Err(ApiError::new(404, "Resource not found").with_code("404")),
    }
}

/// The resource's key, in `api-key`. Azure takes a Microsoft Entra token as a Bearer token too;
/// the mock takes nothing but the key, so that a test sees which header was sent.
fn authorize(headers: &HeaderMap) -> Result<(), ApiError> {
    match headers.get("api-key").and_then(|v| v.to_str().ok()) {
        Some(key) if !key.is_empty() => Ok(()),
        _ => Err(ApiError::new(
            401,
            "Access denied due to invalid subscription key or wrong API endpoint. Make sure to provide a valid key for an active subscription and use a correct regional API endpoint for your resource.",
        )
        .with_code("401")),
    }
}

/// The request's body, once its model names one of the resource's deployments.
fn deployment(call: &Call<'_>) -> Result<Value, ApiError> {
    let request: Value =
        serde_json::from_slice(call.body).map_err(|_| ApiError::bad_request("the body is not JSON"))?;
    let model = request.get("model").and_then(Value::as_str).unwrap_or_default();
    if !DEPLOYMENTS.contains(&model) {
        return Err(ApiError::new(
            404,
            "The API deployment for this resource does not exist. If you created the deployment within the last 5 minutes, please wait a moment and try again.",
        )
        .with_code("DeploymentNotFound"));
    }
    Ok(request)
}

fn models() -> Reply {
    let data: Vec<Value> = BASE_MODELS
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created_at": super::reply::CREATED,
                "status": "succeeded",
                "capabilities": { "chat_completion": !id.contains("embedding"), "embeddings": id.contains("embedding") },
                "lifecycle_status": "generally-available",
            })
        })
        .collect();
    Reply::Json(json!({ "object": "list", "data": data }))
}

/// One content filter's verdict on every category Azure filters.
pub(super) fn filter_results(filtered: bool) -> Value {
    let severity = |f: bool| json!({ "filtered": f, "severity": if f { "high" } else { "safe" } });
    json!({
        "hate": severity(filtered),
        "self_harm": severity(false),
        "sexual": severity(false),
        "violence": severity(false),
    })
}

/// The prompt filters' results, at the top of an answer and in a stream's first chunk.
pub(super) fn prompt_filter_results() -> Value {
    json!([{ "prompt_index": 0, "content_filter_results": filter_results(false) }])
}

/// The chunk a stream opens with: the prompt filters' results alone.
pub(super) fn prompt_filter_chunk(null_usage: bool) -> Value {
    let mut chunk = json!({
        "choices": [],
        "created": 0,
        "id": "",
        "model": "",
        "object": "",
        "prompt_filter_results": prompt_filter_results(),
    });
    if null_usage {
        chunk["usage"] = Value::Null;
    }
    chunk
}
