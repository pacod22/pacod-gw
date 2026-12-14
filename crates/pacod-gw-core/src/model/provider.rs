//! Providers and their credentials (concept sections 6.1 and 11.4).

use jiff::Timestamp;
use pacod_gw_dialects::canonical::{
    DEFAULT_CACHE_WRITE_TOKENS_AT, DEFAULT_CACHED_TOKENS_AT, DEFAULT_EXTRA_PARAMS, DEFAULT_REASONING_TOKENS_AT, owned,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Doc, Status};
use crate::crypto::envelope::Sealed;

/// The dialect a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Family {
    /// OpenAI and everything that offers an OpenAI-compatible API.
    Openai,
    Anthropic,
    /// Google's native Gemini API. Proxy mode only in the first release.
    Gemini,
    /// Ollama's native API. Proxy mode only; managed mode uses its OpenAI-compatible endpoint.
    Ollama,
    /// TypeSafe's System One API (`/v1/systemone`): decision models such as Jev, which answer
    /// typed questions about a text, for plugins and for applications granted them
    /// (`docs/plugin-concept.md`, section 5.5).
    Typesafe,
    /// Cohere's API. Rerank models only (`/v2/rerank`); Cohere's chat is reached through its
    /// OpenAI-compatible endpoint as an `openai` provider.
    Cohere,
}

impl Family {
    pub fn as_str(self) -> &'static str {
        match self {
            Family::Openai => "openai",
            Family::Anthropic => "anthropic",
            Family::Gemini => "gemini",
            Family::Ollama => "ollama",
            Family::Typesafe => "typesafe",
            Family::Cohere => "cohere",
        }
    }

    /// How this family's API expects the credential.
    pub fn default_auth(self) -> AuthScheme {
        match self {
            Family::Openai => AuthScheme::Bearer,
            Family::Anthropic => AuthScheme::XApiKey,
            Family::Gemini => AuthScheme::XGoogApiKey,
            Family::Ollama => AuthScheme::None,
            Family::Typesafe => AuthScheme::Bearer,
            Family::Cohere => AuthScheme::Bearer,
        }
    }

    /// Path prefixes proxy mode relays for this family when the provider sets none.
    pub fn default_proxy_paths(self) -> &'static [&'static str] {
        match self {
            Family::Openai => &["/"],
            Family::Anthropic => &["/v1/"],
            Family::Gemini => &["/v1beta/", "/v1/"],
            Family::Ollama => &["/api/", "/v1/"],
            // System One under `/v1/systemone`, and its model list.
            Family::Typesafe => &["/v1/"],
            Family::Cohere => &["/v1/", "/v2/"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthScheme {
    /// `Authorization: Bearer <key>`
    Bearer,
    /// `x-api-key: <key>`
    XApiKey,
    /// `x-goog-api-key: <key>`
    XGoogApiKey,
    /// `api-key: <key>` (Azure OpenAI).
    ApiKey,
    /// A Google service account's JSON key, from which the gateway mints an access token and
    /// sends `Authorization: Bearer <token>` (Vertex AI). Gemini family only.
    GoogleServiceAccount,
    /// No credential, for example a local model server.
    None,
}

/// Where a Gemini model is served: Google's Gemini API (AI Studio) or Vertex AI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    /// The provider's own API at its own address.
    #[default]
    Direct,
    /// Gemini on Vertex AI: the native API below a Google Cloud project and location
    /// (`…/v1/projects/{project}/locations/{location}/publishers/google`), or the project-less
    /// express path (`…/v1/publishers/google`) with an API key.
    Vertex,
}

/// The project and location a Vertex AI provider is bound to, from its base URL. Express mode
/// has neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VertexSite {
    /// The path before the version: empty on Google's hosts (a prefix elsewhere, such as the
    /// mock's `/emulate/vertex`).
    pub prefix: String,
    pub version: String,
    /// `(project, location)`; `None` in express mode.
    pub project: Option<(String, String)>,
}

/// The host suffixes of Azure OpenAI's resources: `<resource>.openai.azure.com`, and the
/// `services.ai.azure.com` and `cognitiveservices.azure.com` hosts of AI Foundry and AI Services
/// resources, which serve the same API under `/openai/v1`.
pub const AZURE_OPENAI_HOST_SUFFIXES: &[&str] =
    &[".openai.azure.com", ".services.ai.azure.com", ".cognitiveservices.azure.com"];

/// Whether `host` is an Azure OpenAI resource's (one of [`AZURE_OPENAI_HOST_SUFFIXES`] with a
/// resource name in front).
pub fn is_azure_openai_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    AZURE_OPENAI_HOST_SUFFIXES.iter().any(|s| host.strip_suffix(s).is_some_and(|name| !name.is_empty()))
}

/// Whether `url` is at an Azure OpenAI resource.
pub fn is_azure_openai_url(url: &str) -> bool {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(is_azure_openai_host)).unwrap_or(false)
}

/// What is wrong with an Azure OpenAI resource's base URL, with the address it should be.
/// Managed mode speaks Azure's v1 API below `/openai/v1`, which takes no `api-version` and names
/// the deployment as the model. `None` for any other URL, and for the resource's other paths
/// (AI Foundry's `/models`, reached through proxy mode).
pub fn azure_base_url_problem(base_url: &str) -> Option<String> {
    let url = url::Url::parse(base_url).ok()?;
    if !url.host_str().is_some_and(is_azure_openai_host) {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    let why = if url.query().is_some() || url.fragment().is_some() {
        "Azure's v1 API takes no api-version or other query"
    } else if path == "/openai/deployments" || path.starts_with("/openai/deployments/") {
        "managed mode names the deployment as the model, so the address stops before /deployments"
    } else if path.is_empty() {
        "Azure OpenAI's API is below /openai/v1"
    } else {
        return None;
    };
    Some(format!("{why}; use {}/openai/v1", url.origin().ascii_serialization()))
}

/// The placeholders preset base URLs carry for what only the installation knows.
pub const PRESET_PLACEHOLDERS: &[&str] = &["YOUR-RESOURCE", "YOUR-PROJECT"];

/// The placeholder a base URL still holds, if any (any case: a host is read in lower case).
pub fn placeholder_in(base_url: &str) -> Option<&'static str> {
    let upper = base_url.to_ascii_uppercase();
    PRESET_PLACEHOLDERS.iter().copied().find(|p| upper.contains(p))
}

/// The model methods proxy mode relays to Vertex AI.
pub const VERTEX_PROXY_METHODS: &[&str] =
    &["generateContent", "streamGenerateContent", "countTokens", "embedContent", "batchEmbedContents", "predict"];

impl VertexSite {
    /// Reads a Vertex AI base URL. The host must belong to the location where it is Google's.
    pub fn of(base_url: &str) -> Option<Self> {
        let url = url::Url::parse(base_url).ok()?;
        let host = url.host_str()?.to_ascii_lowercase();
        let google = host.ends_with("aiplatform.googleapis.com");
        let all: Vec<&str> = url.path().trim_matches('/').split('/').collect();
        let at = all.iter().position(|s| matches!(*s, "v1" | "v1beta1"))?;
        // On Google's hosts the version comes first.
        if google && at != 0 {
            return None;
        }
        let prefix = if at == 0 { String::new() } else { format!("/{}", all[..at].join("/")) };
        let segments = &all[at..];
        let version = segments[0].to_owned();
        let project = match segments[1..] {
            ["projects", p, "locations", l, "publishers", "google"] if !p.is_empty() && !l.is_empty() => {
                Some((p.to_owned(), l.to_owned()))
            }
            ["publishers", "google"] => None,
            _ => return None,
        };
        let token = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if let Some((p, l)) = &project
            && (!token(p) || !token(l))
        {
            return None;
        }
        if google {
            let expected = match &project {
                Some((_, l)) if l != "global" => format!("{l}-aiplatform.googleapis.com"),
                _ => "aiplatform.googleapis.com".to_owned(),
            };
            if host != expected {
                return None;
            }
        }
        Some(Self { prefix, version, project })
    }

    /// Whether proxy mode may relay this call: POST to a model method of the provider's own
    /// project and location (or the express path), nothing encoded, no detours, no query but
    /// `alt=sse`. A service account's token opens the whole project; this keeps the gateway's
    /// part to the models.
    pub fn allows(&self, method: &str, path: &str, query: Option<&str>) -> Result<(), String> {
        if method != "POST" {
            return Err("Vertex AI is relayed for POST calls to its models only".into());
        }
        if path.contains('%') || path.contains("//") || path.split('/').any(|s| s == ".." || s == ".") {
            return Err("the path may not hold encoded characters, empty segments or dot segments".into());
        }
        let path = path.strip_prefix(self.prefix.as_str()).ok_or("the path is not below the provider's base URL")?;
        let rest = path
            .strip_prefix("/v1/")
            .or_else(|| path.strip_prefix("/v1beta1/"))
            .ok_or("the path is not one of Vertex AI's versions (v1, v1beta1)")?;
        let models = match &self.project {
            Some((p, l)) => rest.strip_prefix(&format!("projects/{p}/locations/{l}/publishers/google/models/")),
            None => rest.strip_prefix("publishers/google/models/"),
        }
        .ok_or("the path is not a model of the provider's own project and location")?;
        let (model, action) = models.rsplit_once(':').ok_or("the path names no model method")?;
        if model.is_empty() || model.contains('/') || !VERTEX_PROXY_METHODS.contains(&action) {
            return Err(format!(
                "the model method \"{action}\" is not relayed; these are: {}",
                VERTEX_PROXY_METHODS.join(", ")
            ));
        }
        for pair in query.unwrap_or_default().split('&').filter(|p| !p.is_empty()) {
            if pair != "alt=sse" {
                return Err("the only query parameter relayed to Vertex AI is alt=sse".into());
            }
        }
        Ok(())
    }
}

/// Which of a provider's APIs managed mode speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ManagedApi {
    /// The OpenAI-compatible API (or Anthropic's Messages API for the Anthropic family).
    #[default]
    OpenaiCompatible,
    /// Gemini's own API (`generateContent`), for the Gemini family: Google Search grounding,
    /// code execution, context caches, safety settings and thought summaries.
    Native,
}

/// An LLM provider endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Provider {
    /// Slug. Appears in proxy URLs: `/proxy/{name}/…`.
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    pub family: Family,
    /// Where managed mode sends requests, for example `https://api.openai.com/v1`.
    pub base_url: String,
    /// Where proxy mode sends the path after `/proxy/{name}`. Defaults to the origin of `base_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_base_url: Option<String>,
    /// Defaults to the family's scheme.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthScheme>,
    /// Which API managed mode speaks; `native` only for the Gemini family. Proxy mode relays
    /// both of Gemini's APIs whatever is set here.
    #[serde(default)]
    pub managed_api: ManagedApi,
    /// Path prefixes proxy mode relays. Empty uses the family's defaults.
    #[serde(default)]
    pub proxy_paths: Vec<String>,
    #[serde(default = "default_timeout")]
    pub default_timeout_seconds: u32,
    /// How this endpoint departs from the plain OpenAI-compatible behaviour.
    #[serde(default)]
    pub quirks: Quirks,
    /// The holiday calendar of the settings (`holiday_calendars`) whose days count as
    /// off-peak all day, for a price with off-peak hours: `cn` for DeepSeek.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holidays: Option<String>,
    /// Where a Gemini provider's models are served: `direct` (Gemini's API) or `vertex`.
    #[serde(default)]
    pub platform: Platform,
    #[serde(default)]
    pub status: Status,
    /// The vendor whose entries of a model catalogue are this provider's models, where its
    /// address does not say (a custom endpoint): `openai`, `anthropic`, `google`, … `none` keeps
    /// its models out of the model-data sync. Unset: the vendor of the preset at its address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_vendor: Option<String>,
    /// Multiplies the list prices that the model-data sync, the models file and catalogue
    /// uploads give this provider's models, as its contract has them: 0.85 for 15% off, 1.1 for
    /// an Azure Data Zone deployment. Prices entered by hand, pinned prices and `/prices/import`
    /// are left as they are. Unset: the list prices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0.01, max = 10))]
    pub price_factor: Option<f64>,
}

/// The price factors a provider takes (`Provider::price_factor`).
pub const PRICE_FACTORS: std::ops::RangeInclusive<f64> = 0.01..=10.0;

fn default_timeout() -> u32 {
    180
}

/// The request field that steers a model's reasoning on an OpenAI-compatible endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningParam {
    /// `reasoning_effort: "low" | "medium" | …`
    #[default]
    ReasoningEffort,
    /// `thinking: {"type": "enabled" | "disabled"}`: on or off, without levels.
    ThinkingToggle,
    /// The endpoint has no such field; reasoning settings are not sent.
    None,
}

/// Whether an OpenAI-compatible endpoint wants the reasoning of earlier assistant turns sent
/// back with them (in the field `reasoning_field` names).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EchoReasoning {
    /// Never sent back.
    #[default]
    Never,
    /// When the request has tools, every earlier assistant turn carries its reasoning, empty
    /// where it has none. DeepSeek refuses such a request otherwise.
    WithTools,
    /// Assistant turns carry their reasoning where they have some (Kimi K3 needs it; GLM keeps
    /// it with `thinking.clear_thinking: false`).
    Always,
}

/// How a provider's error codes are read. A `429` whose code means the credential's quota or
/// balance is used up is not retried (the call may still move on to another model); any other
/// `429` is a passing rate limit and is retried.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ErrorRules {
    /// Where the code is in an error body, as dotted paths tried in order. A number there is
    /// read as its decimal text; a leading `0.` addresses the first element of an array body.
    pub code_at: Vec<String>,
    /// Codes that mean the credential's quota or balance is used up.
    pub quota: Vec<String>,
}

impl Default for ErrorRules {
    fn default() -> Self {
        Self {
            code_at: vec!["error.code".into(), "error.type".into()],
            // OpenAI's own code for an exhausted quota.
            quota: vec!["insufficient_quota".into()],
        }
    }
}

impl ErrorRules {
    /// The provider's code in an error body, if it names one.
    pub fn code_of(&self, body: &serde_json::Value) -> Option<String> {
        self.code_at.iter().find_map(|path| {
            let v = path.split('.').try_fold(body, |v, key| match key.parse::<usize>() {
                Ok(i) if v.is_array() => v.get(i),
                _ => v.get(key),
            })?;
            match v {
                serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            }
        })
    }

    /// Whether an error body says the credential's quota or balance is used up.
    pub fn is_quota(&self, body: &[u8]) -> bool {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else { return false };
        self.code_of(&v).is_some_and(|c| self.quota.contains(&c))
    }
}

/// How an OpenAI-compatible endpoint departs from the plain behaviour (concept section 8.2).
/// This is data, so that a new provider needs configuration and no release.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Quirks {
    /// Streams report usage when asked with `stream_options.include_usage`.
    pub stream_usage: bool,
    /// `cache_control` markers on content blocks are accepted. Otherwise managed mode removes them.
    pub cache_control: bool,
    /// An Anthropic-style top-level `thinking` object is accepted as it is. Otherwise managed
    /// mode maps it to `reasoning` and removes it.
    pub thinking_object: bool,
    pub reasoning_param: ReasoningParam,
    /// The provider rejects consecutive turns of one role and a leading assistant turn.
    /// Managed mode merges and drops them before forwarding.
    pub normalise_history: bool,
    /// The field of a message or stream delta that carries reasoning text.
    pub reasoning_field: String,
    /// Top-level request fields the provider rejects. Managed mode removes them.
    pub drop_fields: Vec<String>,
    /// Where `usage` reports cached input tokens: dotted paths, tried in order.
    pub cached_tokens_at: Vec<String>,
    /// Where `usage` reports reasoning tokens: dotted paths, tried in order.
    pub reasoning_tokens_at: Vec<String>,
    /// Where `usage` reports tokens written to the prompt cache (Kimi): dotted paths, tried in
    /// order. They are part of `prompt_tokens`.
    pub cache_write_tokens_at: Vec<String>,
    /// Members an OpenAI-dialect caller may send that managed mode passes on to this provider.
    pub extra_params: Vec<String>,
    /// Whether earlier reasoning is sent back to the provider.
    pub echo_reasoning: EchoReasoning,
    /// Members managed mode adds to every request where the caller did not set them, merged
    /// one level deep: `{"thinking": {"clear_thinking": false}}` keeps GLM's reasoning across
    /// turns, `{"thinking": {"keep": "all"}}` Kimi's.
    pub request_fields: serde_json::Map<String, serde_json::Value>,
    /// How the provider's error codes are read.
    pub error_rules: ErrorRules,
    /// Tool calls carry Gemini 3's thought signatures in `extra_content.google.thought_signature`,
    /// which must come back with the call (Gemini's compatible endpoint).
    pub thought_signatures: bool,
    /// Reasoning tokens are left out of `completion_tokens` and counted only in `total_tokens`;
    /// the difference is billed as output (Gemini's compatible endpoint, recorded 2026-10).
    pub reasoning_outside_completion: bool,
    /// The provider serves OpenAI's Responses API at `responses`. A Responses caller is then
    /// relayed to it in its own dialect; otherwise the call is translated to chat completions,
    /// and the Responses API's built-in tools are refused.
    pub responses_api: bool,
    /// The rerank API an OpenAI-compatible provider serves at `rerank`. A Cohere provider
    /// speaks Cohere's own.
    pub rerank_api: RerankApi,
    /// The provider serves OpenAI's Files and Batches APIs (`files`, `batches`), which the
    /// managed `/v1/files` and `/v1/batches` reach.
    pub openai_objects: bool,
}

/// The shape of a provider's `rerank` endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RerankApi {
    /// Jina's, which vLLM and Infinity serve too: `top_n`, `results`, usage in tokens.
    #[default]
    Jina,
    /// Voyage's: `top_k`, `data`, usage in tokens.
    Voyage,
}

impl Default for Quirks {
    fn default() -> Self {
        Self {
            stream_usage: true,
            cache_control: false,
            thinking_object: false,
            reasoning_param: ReasoningParam::ReasoningEffort,
            normalise_history: false,
            reasoning_field: "reasoning_content".into(),
            drop_fields: Vec::new(),
            cached_tokens_at: owned(DEFAULT_CACHED_TOKENS_AT),
            reasoning_tokens_at: owned(DEFAULT_REASONING_TOKENS_AT),
            cache_write_tokens_at: owned(DEFAULT_CACHE_WRITE_TOKENS_AT),
            extra_params: owned(DEFAULT_EXTRA_PARAMS),
            echo_reasoning: EchoReasoning::Never,
            request_fields: serde_json::Map::new(),
            error_rules: ErrorRules::default(),
            thought_signatures: false,
            reasoning_outside_completion: false,
            responses_api: false,
            rerank_api: RerankApi::Jina,
            openai_objects: false,
        }
    }
}

/// A starting point for one of the providers the gateway knows (concept section 8.1).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProviderPreset {
    pub name: &'static str,
    pub display_name: &'static str,
    pub family: Family,
    pub base_url: &'static str,
    /// Set where the provider takes its credential other than the family does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthScheme>,
    pub managed_api: ManagedApi,
    pub quirks: Quirks,
    /// The holiday calendar the provider bills by, where its off-peak hours include holidays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holidays: Option<&'static str>,
    pub platform: Platform,
    /// What to know when setting the provider up, and what is still to be confirmed.
    pub notes: &'static str,
    /// The vendor whose entries of a model catalogue (pacod-aggregator's, OpenRouter's,
    /// LiteLLM's) are this provider's models. `None`: models no catalogue lists (a local Ollama).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_vendor: Option<&'static str>,
}

/// The built-in provider presets. Base URLs and quirks follow the providers' documentation as
/// of 2026-10 and the recorded fixtures where there are some (`crates/pacod-gw-testkit/fixtures`).
pub fn provider_presets() -> Vec<ProviderPreset> {
    let q = Quirks::default;
    let codes = |code_at: &str, quota: &[&str]| ErrorRules { code_at: vec![code_at.into()], quota: owned(quota) };
    // GLM's business codes for a used-up balance or package (docs.z.ai, error codes); 1302 and
    // 1305 are passing rate limits.
    let glm_quota = [
        "1113", "1308", "1309", "1310", "1311", "1313", "1314", "1315", "1316", "1317", "1318", "1319", "1320", "1321",
    ];
    let glm = Quirks {
        // Models before GLM-5.2 take the switch; later ones get `reasoning_param` from their
        // capability profile.
        reasoning_param: ReasoningParam::ThinkingToggle,
        echo_reasoning: EchoReasoning::Always,
        // Usage comes on the last chunk unasked; `stream_options` is not in GLM's schema.
        stream_usage: false,
        error_rules: codes("error.code", &glm_quota),
        ..q()
    };
    let kimi = Quirks {
        echo_reasoning: EchoReasoning::Always,
        error_rules: codes("error.type", &["exceeded_current_quota_error"]),
        ..q()
    };
    vec![
        ProviderPreset {
            name: "openai",
            display_name: "OpenAI",
            family: Family::Openai,
            base_url: "https://api.openai.com/v1",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: Quirks { responses_api: true, openai_objects: true, ..q() },
            holidays: None,
            platform: Platform::Direct,
            notes: "",
            catalog_vendor: Some("openai"),
        },
        ProviderPreset {
            name: "azure",
            display_name: "Azure OpenAI",
            family: Family::Openai,
            base_url: "https://YOUR-RESOURCE.openai.azure.com/openai/v1",
            auth: Some(AuthScheme::ApiKey),
            managed_api: ManagedApi::OpenaiCompatible,
            // Azure's v1 API serves the Responses API. Its files and batches are left to proxy
            // mode: a batch needs a deployment of the type Global Batch.
            quirks: Quirks { responses_api: true, ..q() },
            holidays: None,
            platform: Platform::Direct,
            notes: "Replace YOUR-RESOURCE with the resource's name (an AI Foundry resource's https://<name>.services.ai.azure.com/openai/v1 works too). Azure's v1 API: no api-version. The key is one of the resource's two keys, sent as api-key. Add models by their deployment name: discovery cannot list deployments. Name each deployment after its model, as the Azure portal does, so that the model's price and capability preset are found. The prices are those of Global Standard deployments; a Data Zone or Regional deployment costs more and is priced by hand. Proxy mode also relays the dated /openai/deployments/... paths. Checked against Azure's documentation and the mock only.",
            catalog_vendor: Some("azure"),
        },
        ProviderPreset {
            name: "anthropic",
            display_name: "Anthropic",
            family: Family::Anthropic,
            base_url: "https://api.anthropic.com",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: Quirks { cache_control: true, thinking_object: true, ..q() },
            holidays: None,
            platform: Platform::Direct,
            notes: "",
            catalog_vendor: Some("anthropic"),
        },
        ProviderPreset {
            name: "gemini",
            display_name: "Google Gemini",
            family: Family::Gemini,
            base_url: "https://generativelanguage.googleapis.com/v1beta",
            auth: None,
            managed_api: ManagedApi::Native,
            quirks: q(),
            holidays: None,
            platform: Platform::Direct,
            notes: "Managed mode speaks Gemini's own API (x-goog-api-key): Google Search, code execution and URL context as provider tools, context caches and safety settings through provider_options.gemini. Proxy mode relays the native API and the compatible endpoint. Gemini 3 needs each tool call's thought signature back; the gateway carries it through every interface.",
            catalog_vendor: Some("google"),
        },
        ProviderPreset {
            name: "gemini-openai",
            display_name: "Google Gemini (OpenAI-compatible)",
            family: Family::Gemini,
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: Quirks {
                normalise_history: true,
                thought_signatures: true,
                reasoning_outside_completion: true,
                // Google's thinking options travel in a member of that name.
                extra_params: owned(DEFAULT_EXTRA_PARAMS).into_iter().chain(["extra_body".to_owned()]).collect(),
                ..q()
            },
            holidays: None,
            platform: Platform::Direct,
            notes: "Managed mode uses Gemini's OpenAI-compatible endpoint (Bearer key); proxy mode relays both APIs. Fewer features than the native API: no Google Search or code execution in managed mode.",
            catalog_vendor: Some("google"),
        },
        ProviderPreset {
            name: "vertex",
            display_name: "Gemini on Vertex AI",
            family: Family::Gemini,
            base_url: "https://europe-west4-aiplatform.googleapis.com/v1/projects/YOUR-PROJECT/locations/europe-west4/publishers/google",
            auth: Some(AuthScheme::GoogleServiceAccount),
            managed_api: ManagedApi::Native,
            quirks: q(),
            holidays: None,
            platform: Platform::Vertex,
            notes: "Replace YOUR-PROJECT and the location (twice) in the base URL; for the global endpoint use https://aiplatform.googleapis.com/v1/projects/YOUR-PROJECT/locations/global/publishers/google. The credential is a service account's JSON key; give the account only the role Vertex AI User on this project. Proxy mode relays POST calls to the model methods of this project only. LiteLLM lists the prices under vertex_ai/.",
            catalog_vendor: Some("google-vertex"),
        },
        ProviderPreset {
            name: "vertex-express",
            display_name: "Gemini on Vertex AI (express mode)",
            family: Family::Gemini,
            base_url: "https://aiplatform.googleapis.com/v1/publishers/google",
            auth: None,
            managed_api: ManagedApi::Native,
            quirks: q(),
            holidays: None,
            platform: Platform::Vertex,
            notes: "Vertex AI's express mode: an API key, no project or location, generate and countTokens only. Checked against Google's documentation and the mock only.",
            catalog_vendor: Some("google-vertex"),
        },
        ProviderPreset {
            name: "glm",
            display_name: "GLM (z.ai)",
            family: Family::Openai,
            base_url: "https://api.z.ai/api/paas/v4",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: glm.clone(),
            holidays: None,
            platform: Platform::Direct,
            notes: "Pay-as-you-go endpoint, prices in USD. The Coding Plan (https://api.z.ai/api/coding/paas/v4) may only be used from the tools z.ai lists. GLM-5.2 and later take reasoning_effort; earlier models the thinking switch: choose the capability preset per model.",
            catalog_vendor: Some("zai"),
        },
        ProviderPreset {
            name: "glm-cn",
            display_name: "GLM (bigmodel.cn)",
            family: Family::Openai,
            base_url: "https://open.bigmodel.cn/api/paas/v4",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: glm,
            holidays: None,
            platform: Platform::Direct,
            notes: "Zhipu's mainland endpoint, prices in CNY with input-length tiers. Needs a CNY exchange rate in the settings for reports in another currency.",
            catalog_vendor: Some("zhipu"),
        },
        ProviderPreset {
            name: "deepseek",
            display_name: "DeepSeek",
            family: Family::Openai,
            base_url: "https://api.deepseek.com",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: Quirks {
                // Thinking is on by default; reasoning_effort `none` switches it off.
                echo_reasoning: EchoReasoning::WithTools,
                ..q()
            },
            // DeepSeek bills Chinese public holidays as off-peak all day.
            holidays: Some("cn"),
            platform: Platform::Direct,
            notes: "Models think by default. With tools, earlier reasoning must go back to the provider; the gateway does this on translated calls. Off-peak hours are billed at half price.",
            catalog_vendor: Some("deepseek"),
        },
        ProviderPreset {
            name: "xai",
            display_name: "xAI (Grok)",
            family: Family::Openai,
            base_url: "https://api.x.ai/v1",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: Quirks {
                // Reasoning tokens are reported apart and left out of completion_tokens
                // (LiteLLM's xai transform); the gateway bills them as output.
                reasoning_outside_completion: true,
                // Errors are `{"code": "…", "error": "…"}`.
                error_rules: ErrorRules { code_at: vec!["code".into(), "error.code".into()], quota: Vec::new() },
                responses_api: true,
                ..q()
            },
            holidays: None,
            platform: Platform::Direct,
            notes: "xAI marks Chat Completions as deprecated in favour of its Responses API, which managed mode serves at /v1/responses (quirk responses_api) and proxy mode relays. Reasoning models return no reasoning text there and refuse stop and the penalties (the xai-reasoning capability preset leaves them out). Checked against xAI's documentation and the mock only.",
            catalog_vendor: Some("xai"),
        },
        ProviderPreset {
            name: "kimi",
            display_name: "Kimi (Moonshot)",
            family: Family::Openai,
            base_url: "https://api.moonshot.ai/v1",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: kimi.clone(),
            holidays: None,
            platform: Platform::Direct,
            notes: "International endpoint; keys are bound to it. Sampling parameters are fixed per model and must be left out.",
            catalog_vendor: Some("moonshot"),
        },
        ProviderPreset {
            name: "kimi-cn",
            display_name: "Kimi (Moonshot, mainland)",
            family: Family::Openai,
            base_url: "https://api.moonshot.cn/v1",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: kimi,
            holidays: None,
            platform: Platform::Direct,
            notes: "Mainland endpoint, prices in CNY; keys are bound to it.",
            catalog_vendor: Some("moonshot-cn"),
        },
        ProviderPreset {
            name: "ollama",
            display_name: "Ollama",
            family: Family::Ollama,
            base_url: "http://localhost:11434/v1",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: Quirks { reasoning_field: "reasoning".into(), ..q() },
            holidays: None,
            platform: Platform::Direct,
            notes: "Managed mode uses the OpenAI-compatible endpoint under /v1; proxy mode relays the native /api paths. Must be reachable only from the gateway: allow its host in PGW_EGRESS_ALLOW_PRIVATE.",
            catalog_vendor: None,
        },
        ProviderPreset {
            name: "ollama-cloud",
            display_name: "Ollama Cloud",
            family: Family::Ollama,
            base_url: "https://ollama.com/v1",
            auth: Some(AuthScheme::Bearer),
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: Quirks { reasoning_field: "reasoning".into(), ..q() },
            holidays: None,
            platform: Platform::Direct,
            notes: "Ollama's hosted models, with an API key from ollama.com. Model names as in https://ollama.com/api/tags.",
            catalog_vendor: None,
        },
        ProviderPreset {
            name: "typesafe",
            display_name: "TypeSafe",
            family: Family::Typesafe,
            base_url: "https://api.typesafe.ai/v1",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: q(),
            holidays: None,
            platform: Platform::Direct,
            notes: "Decision models (Jev) for the intent plugin, and for applications through /v1/systemone or proxy mode where the model is granted. Register a versioned model (jev-1.13.0) of kind decision, priced by input tokens only. Text sent to it leaves the installation: the platform approves the third party typesafe on the plugin's install, and granting the model to a workspace lets its applications send text there.",
            catalog_vendor: None,
        },
        ProviderPreset {
            name: "groq",
            display_name: "Groq",
            family: Family::Openai,
            base_url: "https://api.groq.com/openai/v1",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: q(),
            holidays: None,
            platform: Platform::Direct,
            notes: "Fast hosted open models through an OpenAI-compatible API, and Whisper for transcription (whisper-large-v3, whisper-large-v3-turbo) priced per second of audio: managed mode asks for verbose_json to learn each file's duration. Checked against Groq's documentation and the mock only.",
            catalog_vendor: Some("groq"),
        },
        ProviderPreset {
            name: "jina",
            display_name: "Jina AI",
            family: Family::Openai,
            base_url: "https://api.jina.ai/v1",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: q(),
            holidays: None,
            platform: Platform::Direct,
            notes: "Rerank (jina-reranker-*) at /v1/rerank and embeddings, priced by tokens. A self-hosted vLLM or Infinity server serves the same rerank API: set it up as an openai provider at its own address. Checked against Jina's documentation and the mock only.",
            catalog_vendor: Some("jina"),
        },
        ProviderPreset {
            name: "voyage",
            display_name: "Voyage AI",
            family: Family::Openai,
            base_url: "https://api.voyageai.com/v1",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: Quirks { rerank_api: RerankApi::Voyage, ..q() },
            holidays: None,
            platform: Platform::Direct,
            notes: "Rerank (rerank-2.5, rerank-2.5-lite) and embeddings, priced by tokens. Its rerank API names the result count top_k; the gateway writes it. Checked against Voyage's documentation and the mock only.",
            catalog_vendor: Some("voyage"),
        },
        ProviderPreset {
            name: "cohere",
            display_name: "Cohere",
            family: Family::Cohere,
            base_url: "https://api.cohere.com",
            auth: None,
            managed_api: ManagedApi::OpenaiCompatible,
            quirks: q(),
            holidays: None,
            platform: Platform::Direct,
            notes: "Rerank models (rerank-v3.5) through /v1/rerank, priced per search unit: one query with up to 100 documents. Cohere's chat models are reached through its OpenAI-compatible endpoint (https://api.cohere.ai/compatibility/v1) as a provider of the openai family.",
            catalog_vendor: Some("cohere"),
        },
    ]
}

/// The preset a provider at `base_url` was made from, told by the address's host: names are
/// free, and several presets share a family. Vertex AI's hosts carry the location in front, so
/// any of them is the preset `vertex`; Azure OpenAI's carry the resource's name, so any of them
/// is the preset `azure`. Presets on one host (Gemini's two APIs) share their pages.
pub fn preset_for_base_url(base_url: &str) -> Option<ProviderPreset> {
    let host = |u: &str| url::Url::parse(u).ok()?.host_str().map(str::to_ascii_lowercase);
    let at = host(base_url)?;
    if at == "aiplatform.googleapis.com" || at.ends_with("-aiplatform.googleapis.com") {
        return provider_presets().into_iter().find(|p| p.name == "vertex");
    }
    if is_azure_openai_host(&at) {
        return provider_presets().into_iter().find(|p| p.name == "azure");
    }
    provider_presets().into_iter().find(|p| host(p.base_url).as_deref() == Some(at.as_str()))
}

impl Doc for Provider {
    const KIND: &'static str = "provider";
    const PREFIX: &'static str = "prv";
}

impl Provider {
    pub fn auth_scheme(&self) -> AuthScheme {
        self.set_auth().unwrap_or(self.family.default_auth())
    }

    /// The scheme the provider names, or Azure's `api-key` at an Azure OpenAI resource's
    /// address, where Azure documents its keys.
    fn set_auth(&self) -> Option<AuthScheme> {
        self.auth.or_else(|| is_azure_openai_url(&self.base_url).then_some(AuthScheme::ApiKey))
    }

    /// Whether the provider is an Azure OpenAI resource: at one's address, or reached with
    /// Azure's `api-key` scheme (a resource behind a domain of its own or a private endpoint,
    /// and the mock's emulation).
    pub fn is_azure(&self) -> bool {
        self.auth == Some(AuthScheme::ApiKey) || is_azure_openai_url(&self.base_url)
    }

    /// How proxy mode sends the credential on `path`: Gemini's OpenAI-compatible endpoint
    /// (`/v1beta/openai/…`) takes a Bearer token, its native API `x-goog-api-key`.
    pub fn proxy_auth_scheme(&self, path: &str) -> AuthScheme {
        self.set_auth().unwrap_or(match self.family {
            Family::Gemini if path.starts_with("/v1beta/openai/") => AuthScheme::Bearer,
            f => f.default_auth(),
        })
    }

    /// How managed mode sends the credential. Gemini's OpenAI-compatible endpoint takes a
    /// Bearer token, its native API `x-goog-api-key`.
    pub fn managed_auth_scheme(&self) -> AuthScheme {
        self.set_auth().unwrap_or(match (self.family, self.managed_api) {
            (Family::Gemini, ManagedApi::Native) => AuthScheme::XGoogApiKey,
            (Family::Gemini, ManagedApi::OpenaiCompatible) => AuthScheme::Bearer,
            (f, _) => f.default_auth(),
        })
    }

    /// The URL of an endpoint under `base_url`, for managed mode.
    pub fn managed_url(&self, path: &str) -> String {
        format!("{}/{}", self.base_url.trim_end_matches('/'), path.trim_start_matches('/'))
    }

    /// The URL proxy mode prepends to the relayed path, without a trailing slash.
    pub fn proxy_origin(&self) -> Result<String, url::ParseError> {
        if let Some(p) = &self.proxy_base_url {
            return Ok(p.trim_end_matches('/').to_owned());
        }
        let u = url::Url::parse(&self.base_url)?;
        Ok(u.origin().ascii_serialization())
    }

    /// Whether proxy mode may relay `path` (which starts with `/`).
    pub fn allows_proxy_path(&self, path: &str) -> bool {
        if self.proxy_paths.is_empty() {
            self.family.default_proxy_paths().iter().any(|p| path.starts_with(p))
        } else {
            self.proxy_paths.iter().any(|p| path.starts_with(p.as_str()))
        }
    }
}

/// Who a credential is for.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum CredentialScope {
    /// The default for every workspace.
    Global,
    /// An organisation's own key.
    Organisation(String),
    /// A workspace's own key.
    Workspace(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialState {
    /// Used for new requests.
    #[default]
    Current,
    /// Replaced by a newer credential; kept until `retire_at`.
    Retiring,
    Disabled,
}

/// A provider key. The secret is stored encrypted and never returned by the API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Credential {
    pub provider_id: String,
    pub scope: CredentialScope,
    #[serde(default)]
    pub label: String,
    pub sealed: Sealed,
    /// A label that identifies the secret without revealing it.
    pub fingerprint: String,
    #[serde(default)]
    pub state: CredentialState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retire_at: Option<Timestamp>,
}

impl Doc for Credential {
    const KIND: &'static str = "credential";
    const PREFIX: &'static str = "cred";
}

/// A stored secret, whatever it is for: what re-wrapping its data key after a rotation of the
/// key-encryption key, and disabling it after its grace period, need of it. Provider
/// credentials and the credentials of tool servers are both.
pub trait StoredSecret: Doc {
    fn sealed(&self) -> &Sealed;
    fn sealed_mut(&mut self) -> &mut Sealed;
    fn scope(&self) -> &CredentialScope;
    fn state(&self) -> CredentialState;
    fn set_state(&mut self, state: CredentialState);
    fn retire_at(&self) -> Option<Timestamp>;
}

/// Both kinds of credential have the same fields under the same names.
macro_rules! stored_secret {
    ($t:ty) => {
        impl StoredSecret for $t {
            fn sealed(&self) -> &Sealed {
                &self.sealed
            }
            fn sealed_mut(&mut self) -> &mut Sealed {
                &mut self.sealed
            }
            fn scope(&self) -> &CredentialScope {
                &self.scope
            }
            fn state(&self) -> CredentialState {
                self.state
            }
            fn set_state(&mut self, state: CredentialState) {
                self.state = state;
            }
            fn retire_at(&self) -> Option<Timestamp> {
                self.retire_at
            }
        }
    };
}
stored_secret!(Credential);
stored_secret!(crate::model::ConnectorCredential);

#[cfg(test)]
mod tests {
    use super::*;

    /// A preset names its vendor in the catalogue. A name the catalogue does not know matches no
    /// model, and the provider then gets no data, without anything saying so.
    #[test]
    fn every_preset_names_a_vendor_the_catalogue_knows() {
        let vendors: Vec<&str> = pacod_agg_catalog::vendors::VENDORS.iter().map(|v| v.id).collect();
        for preset in provider_presets() {
            if let Some(vendor) = preset.catalog_vendor {
                assert!(vendors.contains(&vendor), "{}: no vendor {vendor} in {vendors:?}", preset.name);
            }
        }
    }

    fn provider(base: &str, family: Family) -> Provider {
        Provider {
            name: "p".into(),
            display_name: String::new(),
            family,
            base_url: base.into(),
            proxy_base_url: None,
            auth: None,
            managed_api: ManagedApi::default(),
            proxy_paths: vec![],
            default_timeout_seconds: 180,
            quirks: Quirks::default(),
            holidays: None,
            platform: Platform::Direct,
            status: Status::Active,
            catalog_vendor: None,
            price_factor: None,
        }
    }

    #[test]
    fn managed_urls_and_auth() {
        let g = provider("https://generativelanguage.googleapis.com/v1beta/openai/", Family::Gemini);
        assert_eq!(
            g.managed_url("/chat/completions"),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        assert_eq!(g.managed_auth_scheme(), AuthScheme::Bearer);
        assert_eq!(g.auth_scheme(), AuthScheme::XGoogApiKey);
        let native = Provider { managed_api: ManagedApi::Native, ..g.clone() };
        assert_eq!(native.managed_auth_scheme(), AuthScheme::XGoogApiKey);
        assert_eq!(
            provider("https://api.deepseek.com", Family::Openai).managed_url("chat/completions"),
            "https://api.deepseek.com/chat/completions"
        );
        // Presets parse as providers and have distinct names.
        let presets = provider_presets();
        let mut names: Vec<_> = presets.iter().map(|p| p.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), presets.len());
        assert_eq!(presets.len(), 20);
        assert!(presets.iter().all(|p| url::Url::parse(p.base_url).is_ok()));
    }

    #[test]
    fn proxy_origin_is_the_origin_of_the_base_url() {
        assert_eq!(
            provider("https://api.openai.com/v1", Family::Openai).proxy_origin().unwrap(),
            "https://api.openai.com"
        );
        assert_eq!(
            provider("https://api.z.ai/api/paas/v4", Family::Openai).proxy_origin().unwrap(),
            "https://api.z.ai"
        );
        assert_eq!(provider("http://ollama:11434/v1", Family::Ollama).proxy_origin().unwrap(), "http://ollama:11434");
        let mut p = provider("https://api.openai.com/v1", Family::Openai);
        p.proxy_base_url = Some("https://eu.example/".into());
        assert_eq!(p.proxy_origin().unwrap(), "https://eu.example");
    }

    #[test]
    fn proxy_path_allow_list() {
        let a = provider("https://api.anthropic.com", Family::Anthropic);
        assert!(a.allows_proxy_path("/v1/messages"));
        assert!(!a.allows_proxy_path("/admin"));
        let mut o = provider("https://api.openai.com/v1", Family::Openai);
        assert!(o.allows_proxy_path("/v1/chat/completions"));
        o.proxy_paths = vec!["/v1/chat/".into()];
        assert!(o.allows_proxy_path("/v1/chat/completions"));
        assert!(!o.allows_proxy_path("/v1/files"));
    }

    #[test]
    fn error_codes_are_read_where_the_provider_puts_them() {
        let glm = ErrorRules { code_at: vec!["error.code".into()], quota: vec!["1113".into()] };
        assert!(glm.is_quota(br#"{"error":{"code":"1113","message":"balance"}}"#));
        assert!(!glm.is_quota(br#"{"error":{"code":"1302","message":"slow down"}}"#));
        assert!(!glm.is_quota(b"not json"));
        let numeric = ErrorRules { code_at: vec!["code".into()], quota: vec!["1113".into()] };
        assert!(numeric.is_quota(br#"{"code":1113,"message":"x"}"#), "GLM's schema also has a numeric code");
        let wrapped = ErrorRules { code_at: vec!["0.error.status".into()], quota: vec!["RESOURCE_EXHAUSTED".into()] };
        assert!(wrapped.is_quota(br#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED"}}]"#));
        assert!(
            ErrorRules::default().is_quota(br#"{"error":{"type":"insufficient_quota","code":"insufficient_quota"}}"#)
        );
    }

    #[test]
    fn a_provider_finds_its_preset_by_address() {
        let of = |u: &str| preset_for_base_url(u).map(|p| p.name);
        assert_eq!(of("https://api.deepseek.com"), Some("deepseek"));
        assert_eq!(of("https://API.Z.AI/api/paas/v4"), Some("glm"));
        assert_eq!(of("https://open.bigmodel.cn/api/paas/v4"), Some("glm-cn"));
        assert_eq!(
            of("https://us-central1-aiplatform.googleapis.com/v1/projects/a/locations/us-central1/publishers/google"),
            Some("vertex")
        );
        assert_eq!(of("http://gw-mock:9000/v1"), None);
        // Azure OpenAI's hosts carry the resource's name.
        assert_eq!(of("https://acme.openai.azure.com/openai/v1"), Some("azure"));
        assert_eq!(of("https://Acme-EU.services.ai.azure.com/openai/v1"), Some("azure"));
        assert_eq!(of("https://acme.cognitiveservices.azure.com/openai/v1"), Some("azure"));
        assert_eq!(of("https://openai.azure.com/openai/v1"), None, "no resource name");
        assert_eq!(of("https://acme.openai.azure.com.example.org/openai/v1"), None);
        assert_eq!(of("https://evilopenai.azure.com/openai/v1"), None);
        // Seeds are public pages, and the providers billed in another currency have none.
    }

    #[test]
    fn azure_providers_are_told_by_their_host_and_send_api_key() {
        let p = Provider {
            auth: Some(AuthScheme::ApiKey),
            ..provider("https://acme.openai.azure.com/openai/v1", Family::Openai)
        };
        assert!(p.is_azure());
        assert_eq!(p.managed_auth_scheme(), AuthScheme::ApiKey);
        assert_eq!(p.proxy_auth_scheme("/openai/deployments/d/chat/completions"), AuthScheme::ApiKey);
        assert_eq!(p.managed_url("chat/completions"), "https://acme.openai.azure.com/openai/v1/chat/completions");
        assert_eq!(p.proxy_origin().unwrap(), "https://acme.openai.azure.com");
        assert!(!provider("https://api.openai.com/v1", Family::Openai).is_azure());
        // Without a scheme set, a resource's address still sends `api-key`.
        let bare = provider("https://acme.openai.azure.com/openai/v1", Family::Openai);
        assert_eq!((bare.managed_auth_scheme(), bare.auth_scheme()), (AuthScheme::ApiKey, AuthScheme::ApiKey));
        // A resource behind a domain of its own is told by Azure's scheme.
        let own =
            Provider { auth: Some(AuthScheme::ApiKey), ..provider("https://ai.example.org/openai/v1", Family::Openai) };
        assert!(own.is_azure());
        let vendor = |p: &Provider| crate::mgmt::catalog::vendor_of(p);
        assert_eq!(vendor(&p).as_deref(), Some("azure"));
        assert_eq!(vendor(&bare).as_deref(), Some("azure"));
        assert_eq!(vendor(&own).as_deref(), Some("azure"));
        assert_eq!(vendor(&provider("https://api.openai.com/v1", Family::Openai)).as_deref(), Some("openai"));
        let preset = provider_presets().into_iter().find(|p| p.name == "azure").unwrap();
        assert_eq!(placeholder_in(preset.base_url), Some("YOUR-RESOURCE"));
        assert_eq!(placeholder_in("https://your-resource.openai.azure.com/openai/v1"), Some("YOUR-RESOURCE"));
        assert_eq!(placeholder_in("https://acme.openai.azure.com/openai/v1"), None);

        let problem = |u: &str| azure_base_url_problem(u);
        assert_eq!(problem("https://acme.openai.azure.com/openai/v1"), None);
        assert_eq!(problem("https://acme.openai.azure.com/openai/v1/"), None);
        assert_eq!(problem("https://acme.services.ai.azure.com/models"), None, "Foundry's own API, for proxy mode");
        assert_eq!(problem("https://api.openai.com/v1?x=1"), None, "not Azure's");
        for wrong in [
            "https://acme.openai.azure.com",
            "https://acme.openai.azure.com/openai/v1?api-version=2024-10-21",
            "https://acme.openai.azure.com/openai/deployments/gpt-5.6-luna",
            "https://acme.openai.azure.com/openai/deployments",
        ] {
            let why = problem(wrong).unwrap_or_else(|| panic!("{wrong} passes"));
            assert!(why.ends_with("use https://acme.openai.azure.com/openai/v1"), "{why}");
        }
    }

    #[test]
    fn default_auth_per_family() {
        assert_eq!(provider("https://x", Family::Anthropic).auth_scheme(), AuthScheme::XApiKey);
        assert_eq!(provider("http://x", Family::Ollama).auth_scheme(), AuthScheme::None);
    }

    #[test]
    fn vertex_base_urls_are_read_and_bound_to_their_location() {
        let site = VertexSite::of("https://europe-west4-aiplatform.googleapis.com/v1/projects/acme-1/locations/europe-west4/publishers/google").unwrap();
        assert_eq!(site.project, Some(("acme-1".into(), "europe-west4".into())));
        assert!(
            VertexSite::of("https://aiplatform.googleapis.com/v1/projects/acme/locations/global/publishers/google")
                .is_some()
        );
        assert_eq!(VertexSite::of("https://aiplatform.googleapis.com/v1/publishers/google").unwrap().project, None);
        // The host must match the location, the path the shape, and Google's hosts no prefix.
        assert!(
            VertexSite::of(
                "https://us-central1-aiplatform.googleapis.com/v1/projects/a/locations/europe-west4/publishers/google"
            )
            .is_none()
        );
        assert!(VertexSite::of("https://europe-west4-aiplatform.googleapis.com/v1/projects/a/locations/europe-west4/publishers/anthropic").is_none());
        assert!(VertexSite::of("https://aiplatform.googleapis.com/x/v1/publishers/google").is_none());
        assert!(VertexSite::of("https://generativelanguage.googleapis.com/v1beta").is_none());
        // Elsewhere (the mock) a prefix is kept.
        assert_eq!(
            VertexSite::of("http://mock:9000/emulate/vertex/v1/publishers/google").unwrap().prefix,
            "/emulate/vertex"
        );
    }

    #[test]
    fn proxy_mode_reaches_only_the_projects_model_methods() {
        let site = VertexSite::of(
            "https://europe-west4-aiplatform.googleapis.com/v1/projects/acme/locations/europe-west4/publishers/google",
        )
        .unwrap();
        let ok = "/v1/projects/acme/locations/europe-west4/publishers/google/models/gemini-3.8-flash:generateContent";
        assert!(site.allows("POST", ok, None).is_ok());
        assert!(site.allows("POST", &ok.replace("generateContent", "streamGenerateContent"), Some("alt=sse")).is_ok());
        assert!(site.allows("POST", &ok.replace("/v1/", "/v1beta1/"), None).is_ok());
        for (method, path, query) in [
            ("GET", ok, None),
            ("POST", &*ok.replace("acme", "other"), None),
            ("POST", &*ok.replace("europe-west4/publishers", "us-central1/publishers"), None),
            ("POST", &*ok.replace("generateContent", "deleteContent"), None),
            ("POST", &*format!("{ok}/../../../datasets"), None),
            ("POST", &*ok.replace("models/", "models/x%2F..%2F"), None),
            ("POST", &*ok.replace("/models/", "//models/"), None),
            ("POST", "/v1/projects/acme/locations/europe-west4/datasets/d:import", None),
            ("POST", ok, Some("alt=sse&$alt=json")),
            ("POST", ok, Some("key=AIza")),
        ] {
            assert!(site.allows(method, path, query).is_err(), "{method} {path} {query:?}");
        }
        let express = VertexSite::of("https://aiplatform.googleapis.com/v1/publishers/google").unwrap();
        assert!(express.allows("POST", "/v1/publishers/google/models/gemini-3.8-flash:countTokens", None).is_ok());
        assert!(express.allows("POST", ok, None).is_err(), "an express provider reaches no project");
    }
}
