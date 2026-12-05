//! Anthropic's Files and Message Batches through the gateway (concept section 8.3).
//!
//! Anthropic tells files and batches apart by credential only, and credentials are usually
//! shared between workspaces. The gateway therefore records which workspace created each
//! object (`provider_objects`), serves lists from that record, and answers 404 for another
//! workspace's ids. Each batch item goes through the same resolution, merging and filtering
//! as a single message, and the limits are checked when the batch is created. When a batch has
//! ended, [`settle_batches`] reads its results and writes one usage event per item at the batch
//! rate.
//!
//! The provider of a file call, which names no model, is the one `x-gw-provider` names, or
//! else the only Anthropic provider the workspace has a model at. Every object is used with the
//! credential of the scope that created it: the shared one, the organisation's or the
//! workspace's.

use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use http_body_util::BodyExt;
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use super::Gw;
use super::auth::{Caller, authenticate};
use super::client_ip::ClientIp;
use super::common::{self, GatewayParams};
use super::errors::{Envelope, GwError};
use super::files;
use super::managed::{Interface, Wire, plan};
use crate::extract::{Dialect, parse_whole};
use crate::limits::{Applicable, Subjects};
use crate::model::AuditGuarantee;
use crate::model::{AuthScheme, Family, Mode, Status};
use crate::relay::CallRecorder;
use crate::relay::audit;
use crate::snapshot::{CredentialOwner, ProviderRt, Secret, Snapshot, TemplateRt};
use crate::store::objects::{ObjectStore, PendingItem, ProviderObject};
use crate::telemetry::trace::TraceContext;

/// The largest file Anthropic accepts.
const MAX_FILE_BYTES: u64 = 500 << 20;
/// The largest batch Anthropic accepts.
const MAX_BATCH_BYTES: usize = 256 << 20;
/// The most items Anthropic accepts in one batch.
const MAX_BATCH_ITEMS: usize = 100_000;
/// How long one call to the provider about an object may take.
const OBJECT_TIMEOUT: Duration = Duration::from_secs(120);

// --- the common part ----------------------------------------------------------------------

/// The record of objects. A gateway without one does not offer these endpoints; proxy mode
/// reaches the provider's own.
pub(super) fn store(gw: &Gw) -> Result<&dyn ObjectStore, GwError> {
    gw.objects.as_deref().ok_or_else(|| {
        GwError::not_implemented(
            "not_available",
            "this gateway keeps no record of files and batches: call the provider's API through /proxy/<provider>/ instead",
        )
    })
}

/// A call about a file or batch: who makes it, and its record in the usage log.
pub(super) struct ObjectCall {
    pub(super) caller: Caller,
    pub(super) rec: CallRecorder,
}

pub(super) fn error(e: GwError, rec: &CallRecorder) -> Response {
    // Each API's errors in its own envelope, for its SDK.
    let envelope = envelope_of(&rec.event.interface);
    e.response(envelope, &rec.request_id())
}

/// Authenticates the caller and starts the call's usage event.
pub(super) fn begin(
    gw: &Arc<Gw>,
    client: IpAddr,
    parts: &http::request::Parts,
    path: &str,
) -> Result<ObjectCall, Box<Response>> {
    begin_as(gw, client, parts, path, "anthropic")
}

/// As [`begin`], for the provider API `interface` names (`anthropic`, `openai`). Where the
/// workspace has its files and batches recorded, the call's audit record begins here.
pub(super) fn begin_as(
    gw: &Arc<Gw>,
    client: IpAddr,
    parts: &http::request::Parts,
    path: &str,
    interface: &str,
) -> Result<ObjectCall, Box<Response>> {
    let ObjectCall { caller, rec } = begin_unrecorded(gw, client, parts, path, interface)?;
    let rec = if caller.workspace.settings.audit.objects { start_audit(gw, &caller, parts, path, rec)? } else { rec };
    Ok(ObjectCall { caller, rec })
}

/// Begins the call's audit record where the workspace's audit mode applies to it. A call whose
/// record cannot begin is refused.
pub(super) fn start_audit(
    gw: &Arc<Gw>,
    caller: &Caller,
    parts: &http::request::Parts,
    path: &str,
    mut rec: CallRecorder,
) -> Result<CallRecorder, Box<Response>> {
    let headers = &parts.headers;
    let params = GatewayParams { audit: common::audit_asked(headers), ..Default::default() };
    let path_and_query = parts.uri.path_and_query().map_or(path, |p| p.as_str());
    let begun = common::begin_audit(
        gw,
        caller,
        None,
        &params,
        parts.method.as_str(),
        path_and_query,
        headers,
        None,
        "objects",
        &[],
        &mut rec,
    );
    match begun {
        Ok(()) => Ok(rec),
        Err(e) => Err(Box::new(fail(e, rec))),
    }
}

/// As [`begin_as`], for a call audit mode never records: the stored responses of the Responses
/// API, whose content was recorded when it was answered.
pub(super) fn begin_unrecorded(
    gw: &Arc<Gw>,
    client: IpAddr,
    parts: &http::request::Parts,
    path: &str,
    interface: &str,
) -> Result<ObjectCall, Box<Response>> {
    let headers = &parts.headers;
    let trace = TraceContext::from_traceparent(headers.get("traceparent").and_then(|v| v.to_str().ok()));
    let mut rec = CallRecorder::new(gw.clone(), trace);
    let caller = match authenticate(gw, headers, Some(client), Mode::Managed) {
        Ok(c) => c,
        Err(e) => {
            crate::telemetry::metrics::record_rejection(e.kind);
            gw.live.record_rejection(e.kind);
            // As in the other modes, a caller who is not one writes no usage event.
            let envelope = envelope_of(interface);
            let response = e.response(envelope, &rec.request_id());
            rec.discard();
            return Err(Box::new(response));
        }
    };
    rec.event.organisation_id = caller.key.organisation_id.clone();
    rec.event.workspace_id = caller.key.workspace_id.clone();
    rec.event.key_id = caller.key.id.clone();
    rec.set_mode("managed");
    rec.event.interface = interface.into();
    rec.event.path = path.into();
    // These calls carry no tokens; nothing is estimated for them.
    rec.usage_policy = crate::model::UsagePolicy::Require;
    Ok(ObjectCall { caller, rec })
}

/// The error envelope of an object call's API: OpenAI's for its files, batches, stored
/// responses and conversations, Anthropic's otherwise.
fn envelope_of(interface: &str) -> Envelope {
    if matches!(interface, "openai" | "responses" | "conversations") { Envelope::OpenAi } else { Envelope::Anthropic }
}

/// Ends a call that failed before or at the provider.
pub(super) fn fail(e: GwError, mut rec: CallRecorder) -> Response {
    let outcome = if e.source == "upstream" {
        pacod_gw_events::usage::status::ERROR
    } else {
        pacod_gw_events::usage::status::REJECTED
    };
    rec.outcome(outcome, e.status.as_u16(), e.kind, &e.message);
    let envelope = envelope_of(&rec.event.interface);
    let request_id = rec.request_id();
    let body = rec.audit.is_some().then(|| serde_json::to_vec(&e.body(envelope, &request_id)).unwrap_or_default());
    let response = error(e, &rec);
    if let (Some(a), Some(body)) = (rec.audit.as_mut(), body) {
        // The gateway's own answer is what the client was sent.
        a.client_head(response.status().as_u16(), response.headers(), false);
        a.client_chunk(&body);
    }
    response
}

/// Whose credential a scope names, as stored with an object.
pub(super) fn scope_name(owner_scope: Scope) -> &'static str {
    match owner_scope {
        Scope::Shared => "shared",
        Scope::Organisation => "organisation",
        Scope::Workspace => "workspace",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Shared,
    Organisation,
    Workspace,
}

/// The credential a new object is created with, and its scope: the workspace's own, else its
/// organisation's, else the shared one.
pub(super) fn current_credential(p: &ProviderRt, ws: &str, org: &str) -> Option<(Arc<Secret>, Scope)> {
    if let Some(s) = p.credentials.workspaces.get(ws) {
        return Some((s.clone(), Scope::Workspace));
    }
    if let Some(s) = p.credentials.organisations.get(org) {
        return Some((s.clone(), Scope::Organisation));
    }
    p.credentials.global.clone().map(|s| (s, Scope::Shared))
}

/// The credential of the scope that created an object.
pub(super) fn credential_of(p: &ProviderRt, o: &ProviderObject) -> Option<Arc<Secret>> {
    match o.credential_scope.as_str() {
        "workspace" => p.credentials.workspaces.get(&o.workspace_id).cloned(),
        "organisation" => p.credentials.organisations.get(&o.organisation_id).cloned(),
        _ => p.credentials.global.clone(),
    }
}

/// The provider of a call that names no model: of the Anthropic providers the workspace has a
/// model at, the one `x-gw-provider` names, or else the only one.
fn provider_for(caller: &Caller, headers: &HeaderMap) -> Result<Arc<ProviderRt>, GwError> {
    let snap = &caller.snapshot;
    let usable = |p: &ProviderRt| p.doc.family == Family::Anthropic && p.doc.status == Status::Active;
    let mut found: Vec<&Arc<ProviderRt>> = Vec::new();
    for m in crate::resolve::listed_models(snap, &caller.workspace, &caller.key) {
        if let Some(p) = snap.providers.get(&m.doc.provider_id)
            && usable(p)
            && !found.iter().any(|f| f.id == p.id)
        {
            found.push(p);
        }
    }
    if let Some(name) = headers.get("x-gw-provider").and_then(|v| v.to_str().ok()) {
        let name = name.trim();
        return found.iter().find(|p| p.doc.name == name).map(|p| (*p).clone()).ok_or_else(|| {
            GwError::invalid_request(format!("\"{name}\" is not an Anthropic provider this workspace has a model at"))
        });
    }
    match found.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(GwError::invalid_request("this workspace has no model at an Anthropic provider")),
        _ => Err(GwError::invalid_request(
            "this workspace has models at several Anthropic providers: name one with the x-gw-provider header",
        )),
    }
}

/// The headers of a call to the provider about an object.
fn object_headers(
    incoming: &HeaderMap,
    p: &ProviderRt,
    secret: Option<&Secret>,
    snap: &Snapshot,
    body_len: Option<u64>,
) -> Result<HeaderMap, GwError> {
    common::check_anthropic_betas(incoming, snap)?;
    let scheme = p.doc.managed_auth_scheme();
    let auth = match secret {
        Some(s) => common::key_header(scheme, &s.value).map_err(GwError::internal)?,
        None => None,
    };
    let mut h =
        common::managed_headers(incoming, &["anthropic-beta"], &auth, body_len.unwrap_or(0) as usize, false, None);
    if body_len.is_none() {
        h.remove(CONTENT_LENGTH);
    }
    let version = incoming.get("anthropic-version").cloned().unwrap_or(HeaderValue::from_static("2023-06-01"));
    h.insert("anthropic-version", version);
    Ok(h)
}

/// One call to the provider. The response comes back as it is. `sent` is the body when it was
/// read whole, for the audit record; a streamed body is recorded through a [`RequestTap`].
pub(super) async fn send(
    gw: &Gw,
    method: Method,
    url: String,
    headers: HeaderMap,
    body: Body,
    sent: Option<&Bytes>,
    rec: &mut CallRecorder,
) -> Result<(http::response::Parts, hyper::body::Incoming), GwError> {
    if let Some(a) = rec.audit.as_mut() {
        match sent {
            Some(b) => a.attempt_with(method.as_str(), &url, &headers, b),
            None => a.attempt(method.as_str(), &url, &headers, None),
        }
    }
    let mut request = http::Request::builder().method(method).uri(&url).body(body).map_err(GwError::internal)?;
    *request.headers_mut() = headers;
    if let Some(host) = request.uri().authority().map(|a| a.as_str().to_owned())
        && let Ok(v) = HeaderValue::from_str(&host)
    {
        request.headers_mut().insert(http::header::HOST, v);
    }
    rec.timeline.attempt();
    rec.event.attempts = rec.event.attempts.saturating_add(1);
    let sent = gw.upstream.send(request, OBJECT_TIMEOUT).await.map_err(|e| match e {
        crate::upstream::SendError::Timeout(d) => {
            GwError::upstream_timeout(format!("the provider did not answer within {d:?}"))
        }
        crate::upstream::SendError::Egress(m) => GwError::not_allowed(m),
        other => GwError::upstream_error(other.to_string()),
    })?;
    rec.timeline.upstream_head(sent.head_at);
    let (parts, body) = sent.response.into_parts();
    rec.event.http_status = parts.status.as_u16();
    if let Some(a) = rec.audit.as_mut() {
        a.attempt_head(parts.status.as_u16(), &parts.headers);
    }
    if let Some(id) = common::upstream_request_id(&parts.headers) {
        rec.event.upstream_request_id = id.chars().take(128).collect();
    }
    Ok((parts, body))
}

/// A whole provider answer as JSON, at most `limit` bytes.
pub(super) async fn whole(body: hyper::body::Incoming, limit: usize) -> Result<Bytes, GwError> {
    let collected = http_body_util::Limited::new(body, limit)
        .collect()
        .await
        .map_err(|_| GwError::upstream_error("the provider's answer could not be read"))?;
    Ok(collected.to_bytes())
}

/// As [`whole`], for a call's own answer: kept in its audit record.
pub(super) async fn read_answer(
    body: hyper::body::Incoming,
    limit: usize,
    rec: &mut CallRecorder,
) -> Result<Bytes, GwError> {
    let bytes = whole(body, limit).await?;
    if let Some(a) = rec.audit.as_mut() {
        a.upstream_chunk(&bytes);
    }
    Ok(bytes)
}

/// The response to the caller: the provider's status and body, with JSON or the given type.
pub(super) fn reply(status: StatusCode, content_type: &str, body: Body, rec: &CallRecorder) -> Response {
    let mut r = Response::new(body);
    *r.status_mut() = status;
    if let Ok(v) = HeaderValue::from_str(content_type) {
        r.headers_mut().insert(CONTENT_TYPE, v);
    }
    if let Ok(v) = HeaderValue::from_str(&rec.request_id()) {
        r.headers_mut().insert("x-gw-request-id", v);
    }
    r
}

/// Ends a call the provider answered, and passes its answer on.
pub(super) fn relay(status: StatusCode, content_type: &str, body: Body, mut rec: CallRecorder) -> Response {
    if status.is_success() {
        rec.outcome(pacod_gw_events::usage::status::OK, status.as_u16(), "", "");
    } else {
        rec.outcome(
            pacod_gw_events::usage::status::ERROR,
            status.as_u16(),
            "upstream_error",
            "the provider answered with an error",
        );
    }
    let response = reply(status, content_type, body, &rec);
    if let Some(a) = rec.audit.as_mut() {
        a.client_head(status.as_u16(), response.headers(), false);
    }
    rec.finish();
    response
}

/// As [`relay`], for an answer read whole: `upstream` is the provider's, already in the record
/// ([`read_answer`]), and `sent` what the caller gets, recorded apart only where the gateway wrote
/// it itself (a list from its record, a batch with its `results_url`).
pub(super) fn relay_whole(
    status: StatusCode,
    content_type: &str,
    upstream: Option<&Bytes>,
    sent: Bytes,
    mut rec: CallRecorder,
) -> Response {
    if let Some(a) = rec.audit.as_mut()
        && upstream != Some(&sent)
    {
        a.client_chunk(&sent);
    }
    relay(status, content_type, Body::from(sent), rec)
}

/// As [`relay`], for an answer that streams through as it arrives (a file's content, a batch's
/// results). A call that is recorded settles once the stream has ended, with all of it in its
/// record; `content` says the answer is a file's content, which reference mode keeps as its size
/// and hash.
pub(super) fn relay_stream(
    gw: &Gw,
    status: StatusCode,
    content_type: &str,
    incoming: hyper::body::Incoming,
    content: bool,
    mut rec: CallRecorder,
) -> Response {
    if rec.audit.is_none() {
        return relay(status, content_type, Body::new(incoming), rec);
    }
    if status.is_success() {
        rec.outcome(pacod_gw_events::usage::status::OK, status.as_u16(), "", "");
    } else {
        rec.outcome(
            pacod_gw_events::usage::status::ERROR,
            status.as_u16(),
            "upstream_error",
            "the provider answered with an error",
        );
    }
    let head = reply(status, content_type, Body::empty(), &rec);
    if let Some(a) = rec.audit.as_mut() {
        if content {
            a.digest_response();
        }
        a.client_head(status.as_u16(), head.headers(), false);
    }
    let (head, _) = head.into_parts();
    let idle = Duration::from_secs(gw.boot.stream_idle_seconds);
    Response::from_parts(head, Body::new(crate::relay::RelayBody::new(incoming, rec, idle)))
}

/// The caller's object, by id and kind, or 404: another workspace's objects are not confirmed.
pub(super) async fn owned(gw: &Gw, caller: &Caller, id: &str, kind: &str) -> Result<ProviderObject, GwError> {
    owned_of(gw, caller, "anthropic", id, kind).await
}

/// The caller's object of one provider API, by id and kind, or 404.
pub(super) async fn owned_of(
    gw: &Gw,
    caller: &Caller,
    api: &str,
    id: &str,
    kind: &str,
) -> Result<ProviderObject, GwError> {
    let missing = || {
        GwError::not_found(
            if kind == "file" { "file_not_found" } else { "batch_not_found" },
            format!("no {kind} \"{}\" in this workspace", id.chars().take(100).collect::<String>()),
        )
    };
    let o = store(gw)?.object(id).await.map_err(|_| {
        GwError::unavailable("object_check_unavailable", "the gateway could not look up the object's owner")
    })?;
    match o {
        Some(o) if o.api == api && o.kind == kind && o.workspace_id == caller.workspace.id && o.status != "deleted" => {
            Ok(o)
        }
        _ => Err(missing()),
    }
}

/// The provider and credential an object was created with.
pub(super) fn provider_of<'a>(
    snap: &'a Snapshot,
    o: &ProviderObject,
) -> Result<(&'a Arc<ProviderRt>, Option<Arc<Secret>>), GwError> {
    let p =
        snap.providers.get(&o.provider_id).filter(|p| p.doc.status == Status::Active).ok_or_else(|| {
            GwError::unavailable("provider_unavailable", "the provider of this object is not available")
        })?;
    let secret = credential_of(p, o);
    if secret.is_none() && p.doc.managed_auth_scheme() != AuthScheme::None {
        return Err(GwError::unavailable(
            "provider_unavailable",
            "the credential this object was created with is no longer configured",
        ));
    }
    Ok((p, secret))
}

pub(super) fn content_type_of(parts: &http::response::Parts) -> String {
    parts.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("application/json").to_owned()
}

// --- files --------------------------------------------------------------------------------

/// Whether a call to `/v1/files` is for Anthropic's Files API, which its SDK names with the
/// `anthropic-version` header, or for OpenAI's.
fn for_anthropic(headers: &HeaderMap) -> bool {
    headers.contains_key("anthropic-version")
}

/// `POST /v1/files`: the upload is relayed as it arrives, and the new file recorded.
pub async fn files_create(State(gw): State<Arc<Gw>>, ClientIp(client): ClientIp, req: Request) -> Response {
    if !for_anthropic(req.headers()) {
        return super::openai_objects::files_create(gw, client, req).await;
    }
    let (parts, body) = req.into_parts();
    let ObjectCall { caller, mut rec } = match begin(&gw, client, &parts, "/v1/files") {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let length = parts.headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if length.is_some_and(|n| n > MAX_FILE_BYTES) {
        return fail(GwError::invalid_request("the file is larger than 500 MB"), rec);
    }
    let result = async {
        let provider = provider_for(&caller, &parts.headers)?;
        rec.event.provider = provider.doc.name.clone();
        let (secret, scope) = current_credential(&provider, &caller.workspace.id, &caller.workspace.organisation_id)
            .map(|(s, scope)| (Some(s), scope))
            .unwrap_or((None, Scope::Shared));
        if secret.is_none() && provider.doc.managed_auth_scheme() != AuthScheme::None {
            return Err(GwError::unavailable("provider_unavailable", "no credential is configured for this provider"));
        }
        let mut headers = object_headers(&parts.headers, &provider, secret.as_deref(), &caller.snapshot, length)?;
        // The multipart body keeps its type and boundary.
        if let Some(ct) = parts.headers.get(CONTENT_TYPE) {
            headers.insert(CONTENT_TYPE, ct.clone());
        }
        let capped = Body::new(http_body_util::Limited::new(body, MAX_FILE_BYTES as usize));
        // A recorded upload is kept as it streams through.
        let tap = rec.audit.as_ref().map(|a| crate::relay::audit::RequestTap::new(a.plan.max_body_bytes));
        let capped = match &tap {
            Some(t) => t.wrap(capped),
            None => capped,
        };
        let (up, incoming) =
            send(&gw, Method::POST, provider.doc.managed_url("v1/files"), headers, capped, None, &mut rec).await?;
        if let (Some(a), Some(t)) = (rec.audit.as_mut(), &tap) {
            a.tapped_request(t, &parts.headers);
        }
        let bytes = read_answer(incoming, 1 << 20, &mut rec).await?;
        if up.status.is_success() {
            let object: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            if let Some(id) = object["id"].as_str() {
                let record = ProviderObject {
                    id: id.to_owned(),
                    provider_id: provider.id.clone(),
                    api: "anthropic".into(),
                    kind: "file".into(),
                    organisation_id: caller.workspace.organisation_id.clone(),
                    workspace_id: caller.workspace.id.clone(),
                    key_id: caller.key.id.clone(),
                    credential_scope: scope_name(scope).into(),
                    status: "active".into(),
                    object: object.clone(),
                    detail: json!({}),
                    cost: None,
                    currency: String::new(),
                    created_at: Timestamp::now(),
                    updated_at: Timestamp::now(),
                    settled_at: None,
                };
                store(&gw)?.object_insert(&record).await.map_err(|_| {
                    GwError::unavailable("object_record_failed", "the file was uploaded but could not be recorded")
                })?;
            }
        }
        Ok((up.status, content_type_of(&up), bytes))
    }
    .await;
    match result {
        Ok((status, ct, bytes)) => relay_whole(status, &ct, Some(&bytes), bytes.clone(), rec),
        Err(e) => fail(e, rec),
    }
}

#[derive(Default)]
struct ListQuery {
    limit: Option<i64>,
    after_id: Option<String>,
    before_id: Option<String>,
    /// The Files API's cursor: here the id of the last file of the previous page.
    page: Option<String>,
}

/// A list in the shapes both APIs use: `data`, `has_more`, `first_id`, `last_id`, and Files'
/// `next_page`.
async fn list_objects(gw: &Gw, caller: &Caller, kind: &str, uri: &http::Uri) -> Result<Value, GwError> {
    let mut q = ListQuery::default();
    for (k, v) in url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "limit" => {
                q.limit =
                    Some(v.parse().map_err(|_| GwError::invalid_request("limit must be a number from 1 to 1000"))?)
            }
            "after_id" => q.after_id = Some(v.into_owned()),
            "before_id" => q.before_id = Some(v.into_owned()),
            "page" => q.page = Some(v.into_owned()),
            _ => {}
        }
    }
    let limit = q.limit.unwrap_or(20).clamp(1, 1000);
    let after = q.after_id.or(q.page);
    let mut rows = store(gw)?
        .objects_of(
            &caller.workspace.id,
            Some("anthropic"),
            kind,
            limit + 1,
            after.as_deref(),
            q.before_id.as_deref(),
            false,
        )
        .await
        .map_err(|_| GwError::unavailable("object_list_unavailable", "the list could not be read"))?;
    let has_more = rows.len() as i64 > limit;
    if q.before_id.is_some() && after.is_none() {
        // Newest first: the extra row of a page before an id is at the front.
        if has_more {
            rows.remove(0);
        }
    } else {
        rows.truncate(limit as usize);
    }
    let data: Vec<Value> = rows.iter().map(|o| outgoing(&o.object)).collect();
    let first = data.first().map(|o| o["id"].clone()).unwrap_or(Value::Null);
    let last = data.last().map(|o| o["id"].clone()).unwrap_or(Value::Null);
    let next_page = if has_more { last.clone() } else { Value::Null };
    Ok(json!({ "data": data, "has_more": has_more, "first_id": first, "last_id": last, "next_page": next_page }))
}

/// `GET /v1/files`: the workspace's files, from the gateway's record.
pub async fn files_list(State(gw): State<Arc<Gw>>, ClientIp(client): ClientIp, req: Request) -> Response {
    if !for_anthropic(req.headers()) {
        return super::openai_objects::files_list(gw, client, req).await;
    }
    let (parts, _) = req.into_parts();
    let ObjectCall { caller, rec } = match begin(&gw, client, &parts, "/v1/files") {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match list_objects(&gw, &caller, "file", &parts.uri).await {
        Ok(v) => relay_whole(StatusCode::OK, "application/json", None, Bytes::from(v.to_string()), rec),
        Err(e) => fail(e, rec),
    }
}

/// `GET /v1/files/{id}`, `GET /v1/files/{id}/content` and `DELETE /v1/files/{id}`, for the
/// workspace's own files.
async fn file_call(gw: Arc<Gw>, client: IpAddr, req: Request, id: String, content: bool) -> Response {
    if !for_anthropic(req.headers()) {
        return super::openai_objects::file_call(gw, client, req, id, content).await;
    }
    let (parts, _) = req.into_parts();
    let path = if content { "/v1/files/{id}/content" } else { "/v1/files/{id}" };
    let ObjectCall { caller, mut rec } = match begin(&gw, client, &parts, path) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let method = parts.method.clone();
    let result = async {
        let o = owned(&gw, &caller, &id, "file").await?;
        let (provider, secret) = provider_of(&caller.snapshot, &o)?;
        rec.event.provider = provider.doc.name.clone();
        let headers = object_headers(&parts.headers, provider, secret.as_deref(), &caller.snapshot, Some(0))?;
        let suffix = if content { "/content" } else { "" };
        let url = provider.doc.managed_url(&format!("v1/files/{id}{suffix}"));
        let (up, incoming) = send(&gw, method.clone(), url, headers, Body::empty(), None, &mut rec).await?;
        if method == Method::DELETE
            && up.status.is_success()
            && let Some(store) = gw.objects.as_deref()
        {
            let _ = store.object_deleted(&id).await;
        }
        Ok((up, incoming))
    }
    .await;
    match result {
        // The content streams through as it arrives.
        Ok((up, incoming)) => relay_stream(&gw, up.status, &content_type_of(&up), incoming, content, rec),
        Err(e) => fail(e, rec),
    }
}

pub async fn file_get(
    State(gw): State<Arc<Gw>>,
    ClientIp(client): ClientIp,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    file_call(gw, client, req, id, false).await
}

pub async fn file_content(
    State(gw): State<Arc<Gw>>,
    ClientIp(client): ClientIp,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    file_call(gw, client, req, id, true).await
}

// --- audit mode for batch items ----------------------------------------------------------

/// The most bytes of kept requests, and of result lines, settlement holds at once.
const SETTLE_BYTES: usize = 32 << 20;
/// The most result lines settlement reads before it fetches their requests.
const SETTLE_LINES: usize = 500;

/// Audit mode for a batch's items (concept section 14.6): decided once for the batch, its
/// sample drawn once and what its call asked for, and per item for its template's switch.
/// What it keeps is stored before the batch goes to the provider, so that the batch is never
/// there without it.
pub(super) struct ItemAudit {
    asked: Option<bool>,
    draw: f64,
    now: Timestamp,
    plan: Option<audit::AuditPlan>,
    items: Vec<PendingItem>,
}

/// What a batch's record says about its items' audit records.
pub(super) struct Kept {
    pub(super) key: String,
    pub(super) plan: audit::AuditPlan,
    /// The requests were stored: the items' records hold them, and the call's own record need
    /// not. Where they could not be, its record keeps them.
    pub(super) stored: bool,
}

impl ItemAudit {
    /// Where the workspace records files and batches.
    pub(super) fn new(caller: &Caller, headers: &HeaderMap) -> Option<Self> {
        caller.workspace.settings.audit.objects.then(|| Self {
            asked: common::audit_asked(headers),
            draw: common::draw(),
            now: Timestamp::now(),
            plan: None,
            items: Vec::new(),
        })
    }

    /// Keeps one item's request, as the caller sent it and as it goes to the provider, when audit
    /// mode applies to it. Returns whether it does.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn item(
        &mut self,
        caller: &Caller,
        template: Option<&TemplateRt>,
        custom_id: &str,
        end_user: &str,
        received: &[u8],
        sent: &[u8],
        resolution: Value,
    ) -> bool {
        let Some(plan) = audit::plan(&caller.workspace, template, self.asked, false, self.now, self.draw) else {
            return false;
        };
        let (received, received_bytes, received_truncated) = audit::kept_item(&plan, received);
        let (sent, sent_bytes, sent_truncated) = audit::kept_item(&plan, sent);
        self.items.push(PendingItem {
            custom_id: custom_id.to_owned(),
            workspace_id: caller.workspace.id.clone(),
            end_user: end_user.to_owned(),
            received,
            received_bytes,
            received_truncated,
            sent,
            sent_bytes,
            sent_truncated,
            resolution,
            erased: false,
            expires_at: self.now + jiff::SignedDuration::from_hours(24 * (i64::from(plan.retention_days))),
        });
        self.plan.get_or_insert(plan);
        true
    }

    /// Stores what was kept under `key`, the call's request id. A store that cannot take it
    /// refuses the call where records are required; otherwise the items are recorded with their
    /// results only, and the loss is counted.
    pub(super) async fn keep(self, gw: &Gw, key: String) -> Result<Option<Kept>, GwError> {
        let Some(plan) = self.plan else { return Ok(None) };
        let stored = match store(gw)?.items_keep(&key, &self.items).await {
            Ok(true) => true,
            // This gateway keeps no requests of batch items.
            Ok(false) => return Ok(None),
            Err(_) if plan.guarantee == AuditGuarantee::Required => {
                return Err(GwError::unavailable(
                    "audit_unavailable",
                    "this batch's requests must be recorded in full, and they cannot be kept at the moment",
                ));
            }
            Err(e) => {
                tracing::warn!(error = %e, items = self.items.len(), "batch requests could not be kept for their audit records");
                crate::telemetry::metrics::record_dropped(
                    &gw.boot.instance_id,
                    crate::telemetry::metrics::SpoolKind::Audit,
                    self.items.len() as u64,
                );
                false
            }
        };
        Ok(Some(Kept { key, plan, stored }))
    }
}

impl Kept {
    /// What the batch's record holds about it.
    pub(super) fn detail(&self) -> Value {
        json!({ "audit_items": self.key, "audit_plan": self.plan })
    }
}

/// What a batch item's resolution says in its record, as the batch's call decided it.
#[allow(clippy::too_many_arguments)]
pub(super) fn item_resolution(
    gw: &Gw,
    caller: &Caller,
    target: &crate::resolve::Target,
    requested: &str,
    end_user: &str,
    tags: &impl serde::Serialize,
    route: &str,
    limits: &[Applicable],
) -> Value {
    json!({
        "key_id": caller.key.id,
        "workspace": caller.workspace.doc.name,
        "organisation_id": caller.key.organisation_id,
        "end_user": end_user,
        "tags": tags,
        "route": route,
        "template": target.template.as_ref().map(|t| json!({ "name": t.name, "version": t.version })),
        "model_requested": requested,
        "model_served": target.model.doc.name,
        "replaced_model": target.replaced.as_ref().map(|m| m.doc.name.clone()),
        "provider": target.provider.doc.name,
        "credential": common::credential_json(caller, target),
        "limits": gw.limits.state(limits),
    })
}

// --- batches ------------------------------------------------------------------------------

/// A batch object as the caller sees it: `results_url` names the gateway's own path, relative
/// to the address the caller used, so that the SDKs fetch the results through the gateway
/// with the gateway key, and never from the provider.
fn outgoing(object: &Value) -> Value {
    let mut o = object.clone();
    if o["type"] == "message_batch"
        && !o["results_url"].is_null()
        && let Some(id) = o["id"].as_str()
    {
        o["results_url"] = json!(format!("/v1/messages/batches/{id}/results"));
    }
    o
}

#[derive(Deserialize)]
struct BatchItem<'a> {
    custom_id: String,
    #[serde(borrow)]
    params: &'a RawValue,
}

#[derive(Deserialize)]
struct BatchRequest<'a> {
    #[serde(borrow)]
    requests: Vec<BatchItem<'a>>,
}

fn valid_custom_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `POST /v1/messages/batches`: every item is resolved, merged and filtered like a single
/// message, the limits are checked, and the batch goes to the provider.
pub async fn batches_create(State(gw): State<Arc<Gw>>, ClientIp(client): ClientIp, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let ObjectCall { caller, mut rec } = match begin(&gw, client, &parts, "/v1/messages/batches") {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let bytes = match http_body_util::Limited::new(body, MAX_BATCH_BYTES).collect().await {
        Ok(b) => b.to_bytes(),
        Err(_) => return fail(GwError::invalid_request("the batch is larger than 256 MB"), rec),
    };
    if let Some(a) = rec.audit.as_mut() {
        a.request_body(&bytes, &parts.headers);
    }
    let mut admitted: Vec<Vec<Applicable>> = Vec::new();
    let result = create_batch(&gw, &caller, &parts.headers, &bytes, &mut admitted, &mut rec).await;
    match result {
        Ok((status, ct, answer, sent)) => relay_whole(status, &ct, Some(&answer), sent, rec),
        Err(e) => {
            // Nothing was created: the requests counted at admission are taken back.
            for a in admitted.iter().flatten() {
                gw.limits.release(a);
            }
            fail(e, rec)
        }
    }
}

async fn create_batch(
    gw: &Arc<Gw>,
    caller: &Caller,
    headers: &HeaderMap,
    bytes: &Bytes,
    admitted: &mut Vec<Vec<Applicable>>,
    rec: &mut CallRecorder,
) -> Result<(StatusCode, String, Bytes, Bytes), GwError> {
    // A batch's requests are not shown to plugins yet: where one checks every call, batches
    // would pass unchecked (docs/plugin-concept.md, section 3.9).
    if caller.workspace.enforces_plugins() {
        return Err(GwError::not_allowed(
            "this workspace checks every call with a plugin, and batches are not checked yet: send the requests one by one",
        ));
    }
    let request: BatchRequest<'_> = serde_json::from_slice(bytes)
        .map_err(|e| GwError::invalid_request(format!("the batch is not acceptable: {e}")))?;
    if request.requests.is_empty() || request.requests.len() > MAX_BATCH_ITEMS {
        return Err(GwError::invalid_request("a batch holds between 1 and 100,000 requests"));
    }
    let mut seen = HashSet::new();
    let mut provider: Option<Arc<ProviderRt>> = None;
    let mut items = BTreeMap::new();
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(b"{\"requests\":[");
    let now = Timestamp::now();
    let mut audit = ItemAudit::new(caller, headers);
    for (i, item) in request.requests.iter().enumerate() {
        if !valid_custom_id(&item.custom_id) {
            return Err(GwError::invalid_request(format!(
                "requests[{i}].custom_id must be 1 to 64 letters, digits, hyphens or underscores"
            )));
        }
        if !seen.insert(item.custom_id.as_str()) {
            return Err(GwError::invalid_request(format!(
                "requests[{i}].custom_id \"{}\" is used twice",
                item.custom_id
            )));
        }
        let params = Bytes::copy_from_slice(item.params.get().as_bytes());
        let p = plan(caller, Interface::Anthropic, headers, &params, None, None)
            .map_err(|e| GwError::invalid_request(format!("requests[{i}]: {}", e.message)))?;
        if p.shaped.stream {
            return Err(GwError::invalid_request(format!("requests[{i}]: stream is not supported in a batch")));
        }
        if p.wire != Wire::Anthropic {
            return Err(GwError::invalid_request(format!(
                "requests[{i}]: the model \"{}\" is not at an Anthropic provider; a batch goes to one Anthropic provider",
                p.target.model.doc.name
            )));
        }
        match &provider {
            Some(prev) if prev.id != p.target.provider.id => {
                return Err(GwError::invalid_request(format!(
                    "requests[{i}]: the model \"{}\" is at another provider than the batch's first request",
                    p.target.model.doc.name
                )));
            }
            None => provider = Some(p.target.provider.clone()),
            _ => {}
        }
        // The limits, as for a single message; each item counts as a request.
        let subjects = Subjects {
            workspace: &caller.workspace,
            key: &caller.key,
            end_user: p.params.end_user.as_deref().unwrap_or_default(),
            model: &p.target.model.doc.name,
            template: p.target.template.as_ref().map_or("", |t| t.name.as_str()),
            tags: &p.params.tags,
            intent: None,
            internal: false,
            tool: None,
            agent: caller.agent.as_ref().map(|a| a.id.as_str()),
        };
        let mut applicable = gw.limits.applicable(&subjects, now);
        gw.limits.admit(&mut applicable).map_err(|r| GwError::from_refusal(&r))?;

        let end_user = p.params.end_user.clone().unwrap_or_default();
        let id = json!(item.custom_id).to_string();
        let mut sent = Vec::with_capacity(p.shaped.body.len() + id.len() + 24);
        sent.extend_from_slice(b"{\"custom_id\":");
        sent.extend_from_slice(id.as_bytes());
        sent.extend_from_slice(b",\"params\":");
        sent.extend_from_slice(&p.shaped.body);
        sent.push(b'}');
        let audited = audit.as_mut().is_some_and(|a| {
            let received = format!("{{\"custom_id\":{id},\"params\":{}}}", item.params.get());
            let resolution = item_resolution(
                gw,
                caller,
                &p.target,
                &p.model_requested,
                &end_user,
                &p.params.tags,
                "batch",
                &applicable,
            );
            a.item(
                caller,
                p.target.template.as_deref(),
                &item.custom_id,
                &end_user,
                received.as_bytes(),
                &sent,
                resolution,
            )
        });
        admitted.push(applicable);
        let mut summary = json!({
            "model_id": p.target.model.id,
            "model": p.target.model.doc.name,
            "requested": p.model_requested,
            "template": p.target.template.as_ref().map(|t| t.name.clone()).unwrap_or_default(),
            "template_version": p.target.template.as_ref().map_or(0, |t| t.version),
            "end_user": end_user,
            "tags": p.params.tags,
        });
        if audited {
            summary["audited"] = json!(true);
        }
        items.insert(item.custom_id.clone(), summary);
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&sent);
    }
    out.extend_from_slice(b"]}");
    let provider = provider.expect("at least one request");
    rec.event.provider = provider.doc.name.clone();

    let (secret, scope) = current_credential(&provider, &caller.workspace.id, &caller.workspace.organisation_id)
        .map(|(s, scope)| (Some(s), scope))
        .unwrap_or((None, Scope::Shared));
    if secret.is_none() && provider.doc.managed_auth_scheme() != AuthScheme::None {
        return Err(GwError::unavailable("provider_unavailable", "no credential is configured for this provider"));
    }
    let owner = if scope == Scope::Shared { CredentialOwner::Shared } else { CredentialOwner::Own };
    // Files the items name must be this workspace's, as in single messages.
    files::check(gw, caller, owner, &out).await?;

    let headers = object_headers(headers, &provider, secret.as_deref(), &caller.snapshot, Some(out.len() as u64))?;
    // The items' requests are kept before the batch exists, so that it never runs without them.
    let kept = match audit {
        Some(a) => a.keep(gw, rec.request_id()).await?,
        None => None,
    };
    let out = Bytes::from(out);
    let url = provider.doc.managed_url("v1/messages/batches");
    let answered = send(gw, Method::POST, url, headers, Body::from(out.clone()), Some(&out), rec).await;
    let refused = !answered.as_ref().is_ok_and(|(up, _)| up.status.is_success());
    if let (true, Some(k)) = (refused, &kept) {
        let _ = store(gw)?.items_drop(&k.key).await;
    }
    let (up, incoming) = answered?;
    let answer = read_answer(incoming, 1 << 20, rec).await?;
    if !up.status.is_success() {
        return Err(GwError::upstream_refused(
            up.status,
            format!(
                "the provider refused the batch: {}",
                String::from_utf8_lossy(&answer).chars().take(300).collect::<String>()
            ),
        ));
    }
    let object: Value =
        serde_json::from_slice(&answer).map_err(|_| GwError::upstream_error("the provider's batch is not JSON"))?;
    let id = object["id"].as_str().ok_or_else(|| GwError::upstream_error("the provider's batch has no id"))?;
    // Its items' records hold the requests, each naming its end user: this record keeps only
    // what the batch was.
    if let (Some(k), Some(a)) = (&kept, rec.audit.as_mut())
        && k.stored
    {
        let ids: Vec<&str> = request.requests.iter().map(|i| i.custom_id.as_str()).collect();
        let received = audit::batch_summary(bytes, &ids);
        a.batch_requests(received, bytes.len() as u64, audit::batch_summary(&out, &ids), out.len() as u64);
    }
    let record = ProviderObject {
        id: id.to_owned(),
        provider_id: provider.id.clone(),
        api: "anthropic".into(),
        kind: "batch".into(),
        organisation_id: caller.workspace.organisation_id.clone(),
        workspace_id: caller.workspace.id.clone(),
        key_id: caller.key.id.clone(),
        credential_scope: scope_name(scope).into(),
        status: object["processing_status"].as_str().unwrap_or("in_progress").to_owned(),
        object: object.clone(),
        // Priced at creation, as a single call is priced when it starts.
        detail: {
            let mut d = json!({ "items": items, "priced_at": now });
            if let Some(k) = &kept {
                d.as_object_mut().expect("an object").extend(k.detail().as_object().cloned().unwrap_or_default());
            }
            d
        },
        cost: None,
        currency: String::new(),
        created_at: now,
        updated_at: now,
        settled_at: None,
    };
    store(gw)?
        .object_insert(&record)
        .await
        .map_err(|_| GwError::unavailable("object_record_failed", "the batch was created but could not be recorded"))?;
    Ok((up.status, "application/json".into(), answer, Bytes::from(outgoing(&object).to_string())))
}

/// `GET /v1/messages/batches`: the workspace's batches, from the gateway's record.
pub async fn batches_list(State(gw): State<Arc<Gw>>, ClientIp(client): ClientIp, req: Request) -> Response {
    let (parts, _) = req.into_parts();
    let ObjectCall { caller, rec } = match begin(&gw, client, &parts, "/v1/messages/batches") {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match list_objects(&gw, &caller, "batch", &parts.uri).await {
        Ok(v) => relay_whole(StatusCode::OK, "application/json", None, Bytes::from(v.to_string()), rec),
        Err(e) => fail(e, rec),
    }
}

/// What a call about one batch does at the provider.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchAction {
    Get,
    Cancel,
    Delete,
    Results,
}

async fn batch_call(gw: Arc<Gw>, client: IpAddr, req: Request, id: String, action: BatchAction) -> Response {
    let (parts, _) = req.into_parts();
    let path = match action {
        BatchAction::Get | BatchAction::Delete => "/v1/messages/batches/{id}",
        BatchAction::Cancel => "/v1/messages/batches/{id}/cancel",
        BatchAction::Results => "/v1/messages/batches/{id}/results",
    };
    let ObjectCall { caller, mut rec } = match begin(&gw, client, &parts, path) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let result = async {
        let o = owned(&gw, &caller, &id, "batch").await?;
        // Only an accounted batch may go: the record is what settlement reads, and the one
        // kept here can lag the provider's by a minute, so "ended" there is not enough.
        if action == BatchAction::Delete && o.status != "settled" {
            return Err(GwError::conflict(
                "batch_not_settled",
                "a batch can be deleted once it has ended and the gateway has accounted its results, \
                 usually within a minute or two of its end",
            ));
        }
        let (provider, secret) = provider_of(&caller.snapshot, &o)?;
        rec.event.provider = provider.doc.name.clone();
        let (method, suffix) = match action {
            BatchAction::Get => (Method::GET, ""),
            BatchAction::Delete => (Method::DELETE, ""),
            BatchAction::Cancel => (Method::POST, "/cancel"),
            BatchAction::Results => (Method::GET, "/results"),
        };
        let headers = object_headers(&parts.headers, provider, secret.as_deref(), &caller.snapshot, Some(0))?;
        let url = provider.doc.managed_url(&format!("v1/messages/batches/{id}{suffix}"));
        let (up, incoming) = send(&gw, method, url, headers, Body::empty(), None, &mut rec).await?;
        if action == BatchAction::Results || !up.status.is_success() {
            // The results stream through as they arrive.
            return Ok(Answer::Stream(up.status, content_type_of(&up), incoming));
        }
        let answer = read_answer(incoming, 1 << 20, &mut rec).await?;
        if action == BatchAction::Delete {
            if let Some(store) = gw.objects.as_deref() {
                let _ = store.object_deleted(&id).await;
            }
            return Ok(Answer::Whole(up.status, answer.clone(), answer));
        }
        let object: Value = serde_json::from_slice(&answer).unwrap_or(Value::Null);
        if let Some(status) = object["processing_status"].as_str()
            && let Some(store) = gw.objects.as_deref()
        {
            let _ = store.object_update(&id, status, &object).await;
        }
        Ok(Answer::Whole(up.status, answer, Bytes::from(outgoing(&object).to_string())))
    }
    .await;
    match result {
        Ok(Answer::Stream(status, ct, incoming)) => relay_stream(&gw, status, &ct, incoming, false, rec),
        Ok(Answer::Whole(status, upstream, sent)) => {
            relay_whole(status, "application/json", Some(&upstream), sent, rec)
        }
        Err(e) => fail(e, rec),
    }
}

/// What the provider answered a call about one object: a stream passed on as it arrives, or an
/// answer read whole, the provider's and what the caller gets.
pub(super) enum Answer {
    Stream(StatusCode, String, hyper::body::Incoming),
    Whole(StatusCode, Bytes, Bytes),
}

pub async fn batch_get(
    State(gw): State<Arc<Gw>>,
    ClientIp(client): ClientIp,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    batch_call(gw, client, req, id, BatchAction::Get).await
}

pub async fn batch_delete(
    State(gw): State<Arc<Gw>>,
    ClientIp(client): ClientIp,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    batch_call(gw, client, req, id, BatchAction::Delete).await
}

pub async fn batch_cancel(
    State(gw): State<Arc<Gw>>,
    ClientIp(client): ClientIp,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    batch_call(gw, client, req, id, BatchAction::Cancel).await
}

pub async fn batch_results(
    State(gw): State<Arc<Gw>>,
    ClientIp(client): ClientIp,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    batch_call(gw, client, req, id, BatchAction::Results).await
}

/// `DELETE /v1/files/{id}` and the batch actions share their routes with `GET`.
pub async fn file_delete(
    State(gw): State<Arc<Gw>>,
    ClientIp(client): ClientIp,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    file_call(gw, client, req, id, false).await
}

// --- settlement ---------------------------------------------------------------------------

/// A usage event's id for one item of a batch: the same for every run, so that an item
/// settled twice after a crash is stored once.
pub(super) fn item_event_id(batch_id: &str, custom_id: &str) -> uuid::Uuid {
    let digest = crate::crypto::sha256(format!("{batch_id}/{custom_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // A version 8 (custom) UUID of the variant RFC 9562 describes.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

/// Asks the provider about the batches not yet settled, at most `limit`, none asked within
/// `min_seconds`, and settles those that have ended. Run by the management instances' upkeep,
/// one at a time. Returns how many batches were settled.
pub async fn settle_batches(gw: &Arc<Gw>, limit: i64, min_seconds: i64) -> anyhow::Result<usize> {
    let store = gw.objects.as_deref().ok_or_else(|| anyhow::anyhow!("this gateway keeps no record of objects"))?;
    let mut settled = 0;
    for o in store.batches_to_poll(limit, min_seconds).await? {
        let outcome = match o.api.as_str() {
            "openai" => super::openai_objects::settle_one(gw, &o).await,
            _ => settle_one(gw, &o).await,
        };
        match outcome {
            Ok(true) => settled += 1,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(batch = %o.id, error = %e, "a batch could not be settled; it is tried again later")
            }
        }
    }
    Ok(settled)
}

async fn settle_one(gw: &Arc<Gw>, o: &ProviderObject) -> anyhow::Result<bool> {
    let snap = gw.config.snapshot();
    let (provider, secret) = provider_of(&snap, o).map_err(|e| anyhow::anyhow!(e.message))?;
    let headers = object_headers(&HeaderMap::new(), provider, secret.as_deref(), &snap, Some(0))
        .map_err(|e| anyhow::anyhow!(e.message))?;
    let mut rec = CallRecorder::new(gw.clone(), TraceContext::from_traceparent(None));
    rec.event.status = pacod_gw_events::usage::status::OK.into();
    let url = provider.doc.managed_url(&format!("v1/messages/batches/{}", o.id));
    let (up, incoming) = send(gw, Method::GET, url, headers.clone(), Body::empty(), None, &mut rec)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    // The polls are the gateway's own housekeeping, not calls of the workspace.
    rec.discard();
    let answer = whole(incoming, 1 << 20).await.map_err(|e| anyhow::anyhow!(e.message))?;
    if !up.status.is_success() {
        anyhow::bail!("the provider answered {} about the batch", up.status);
    }
    let object: Value = serde_json::from_slice(&answer)?;
    let status = object["processing_status"].as_str().unwrap_or("in_progress");
    let store = gw.objects.as_deref().ok_or_else(|| anyhow::anyhow!("this gateway keeps no record of objects"))?;
    store.object_update(&o.id, status, &object).await?;
    if status != "ended" {
        return Ok(false);
    }
    let recording = Recording::of(o);
    if recording.as_ref().is_some_and(|r| r.must_wait(gw)) {
        return Ok(false);
    }

    // The results, read as they arrive: one event per item.
    let url = provider.doc.managed_url(&format!("v1/messages/batches/{}/results", o.id));
    let mut rec = CallRecorder::new(gw.clone(), TraceContext::from_traceparent(None));
    let (up, mut body) = send(gw, Method::GET, url, headers, Body::empty(), None, &mut rec)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    rec.discard();
    if !up.status.is_success() {
        anyhow::bail!("the provider answered {} for the batch's results", up.status);
    }
    let mut buffer: Vec<u8> = Vec::new();
    let mut total = 0.0;
    // The events are dated when the batch ended, kept between its creation here and now in
    // case the provider's clock disagrees with ours.
    let ended_at = object["ended_at"]
        .as_str()
        .and_then(|t| t.parse::<Timestamp>().ok())
        .unwrap_or_else(Timestamp::now)
        .clamp(o.created_at, Timestamp::now());
    let batch_url = provider.doc.managed_url("v1/messages/batches");
    let settle = |line: &[u8], request: ItemRequest<'_>| {
        let capture = recording.as_ref().and_then(|r| r.capture(o, &batch_url, "/v1/messages", line, request));
        settle_item(gw, &snap, o, provider, line, ended_at, capture)
    };
    let mut lines = Lines::default();
    while let Some(frame) = body.frame().await {
        let frame = frame?;
        if let Some(data) = frame.data_ref() {
            buffer.extend_from_slice(data);
        }
        while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
            if lines.push(buffer.drain(..=end).collect()) {
                total += settle_lines(gw, o, recording.as_ref(), &lines.take(), settle).await?;
            }
        }
    }
    if !buffer.iter().all(u8::is_ascii_whitespace) {
        lines.push(std::mem::take(&mut buffer));
    }
    total += settle_lines(gw, o, recording.as_ref(), &lines.take(), settle).await?;
    let settled = store.batch_settled(&o.id, total, &snap.settings.reporting_currency).await?;
    if settled {
        tracing::info!(batch = %o.id, cost = total, "batch settled");
        // The requests were kept for this batch alone.
        if let Some(r) = &recording {
            let _ = store.items_drop(r.key).await;
        }
    }
    Ok(settled)
}

/// What a batch's record says about its items' audit records, read when it is settled.
pub(super) struct Recording<'a> {
    pub(super) key: &'a str,
    plan: audit::AuditPlan,
}

/// What a settled item's audit record gets of its request.
pub(super) enum ItemRequest<'a> {
    /// The item is not recorded.
    None,
    Kept(&'a PendingItem),
    /// The item is recorded, but its request is no longer kept.
    Lost,
}

impl<'a> Recording<'a> {
    pub(super) fn of(o: &'a ProviderObject) -> Option<Self> {
        let key = o.detail["audit_items"].as_str()?;
        let plan = serde_json::from_value(o.detail["audit_plan"].clone()).ok()?;
        Some(Self { key, plan })
    }

    /// The batch's records are required and cannot be stored now. It is then settled later,
    /// before any of its items counts in the limits: counting first, a retry would count again.
    pub(super) fn must_wait(&self, gw: &Gw) -> bool {
        self.plan.guarantee == AuditGuarantee::Required && !gw.audit_spool.can_take()
    }

    /// The record of an item, from its result `line` (`url` is the item's endpoint).
    pub(super) fn capture(
        &self,
        o: &ProviderObject,
        provider_url: &str,
        url: &str,
        line: &[u8],
        request: ItemRequest<'_>,
    ) -> Option<audit::AuditCapture> {
        let line = line.trim_ascii();
        let custom_id = custom_id_of(line);
        let event_id = item_event_id(&o.id, &custom_id);
        let status = item_status(line);
        let (item, mut resolution) = match request {
            ItemRequest::None => return None,
            ItemRequest::Kept(item) => (Some(item), item.resolution.clone()),
            ItemRequest::Lost => (None, json!({ "request": "no longer kept" })),
        };
        if let Some(r) = resolution.as_object_mut() {
            r.insert("batch".into(), json!(o.id));
            r.insert("custom_id".into(), json!(custom_id));
        }
        Some(audit::item_record(self.plan.clone(), event_id, url, provider_url, item, status, line, resolution))
    }
}

/// A result line's `custom_id`, read from its top-level members only.
pub(super) fn custom_id_of(line: &[u8]) -> String {
    crate::json::scan(line).ok().and_then(|t| t.str(line, "custom_id")).unwrap_or_default()
}

/// The HTTP status a result line stands for: Anthropic's `result.type`, OpenAI's
/// `response.status_code`.
fn item_status(line: &[u8]) -> u16 {
    let v: Value = serde_json::from_slice(line).unwrap_or_default();
    if let Some(code) = v.pointer("/response/status_code").and_then(Value::as_u64) {
        return code as u16;
    }
    match v.pointer("/result/type").and_then(Value::as_str) {
        Some("succeeded") => 200,
        Some("errored") => v.pointer("/result/error/status").and_then(Value::as_u64).unwrap_or(500) as u16,
        _ => 0,
    }
}

/// Result lines read as they arrive, to be settled in groups.
#[derive(Default)]
pub(super) struct Lines {
    lines: Vec<Vec<u8>>,
    bytes: usize,
}

impl Lines {
    /// Adds a line. True when the group is full.
    pub(super) fn push(&mut self, line: Vec<u8>) -> bool {
        self.bytes += line.len();
        self.lines.push(line);
        self.lines.len() >= SETTLE_LINES || self.bytes >= SETTLE_BYTES
    }

    pub(super) fn take(&mut self) -> Vec<Vec<u8>> {
        self.bytes = 0;
        std::mem::take(&mut self.lines)
    }
}

/// Settles a group of result lines with `settle`, each with what its audit record gets of its
/// request. The kept requests are fetched for the group, never more than [`SETTLE_BYTES`] of
/// them at once.
pub(super) async fn settle_lines(
    gw: &Gw,
    o: &ProviderObject,
    recording: Option<&Recording<'_>>,
    lines: &[Vec<u8>],
    mut settle: impl FnMut(&[u8], ItemRequest<'_>) -> anyhow::Result<f64>,
) -> anyhow::Result<f64> {
    let mut total = 0.0;
    let Some(recording) = recording else {
        for line in lines {
            total += settle(line, ItemRequest::None)?;
        }
        return Ok(total);
    };
    let audited = |id: &str| o.detail["items"][id]["audited"] == true;
    let ids: Vec<String> = lines.iter().map(|l| custom_id_of(l.trim_ascii())).collect();
    let mut wanted: Vec<String> = ids.iter().filter(|id| audited(id)).cloned().collect();
    let mut done = vec![false; lines.len()];
    let store = gw.objects.as_deref().ok_or_else(|| anyhow::anyhow!("this gateway keeps no record of objects"))?;
    while !wanted.is_empty() {
        let found = store.items_of(recording.key, &wanted, SETTLE_BYTES as i64).await?;
        if found.is_empty() {
            break;
        }
        for (i, line) in lines.iter().enumerate() {
            if let Some(item) = found.get(&ids[i]).filter(|_| !done[i]) {
                // An end user whose records were erased has the item go unrecorded.
                let request = if item.erased { ItemRequest::None } else { ItemRequest::Kept(item) };
                total += settle(line, request)?;
                done[i] = true;
            }
        }
        wanted.retain(|id| !found.contains_key(id));
    }
    for (i, line) in lines.iter().enumerate() {
        if !done[i] {
            let request = if audited(&ids[i]) { ItemRequest::Lost } else { ItemRequest::None };
            total += settle(line, request)?;
        }
    }
    Ok(total)
}

/// Writes the usage event of one result line and counts it in the limits. Returns its cost in
/// the reporting currency.
fn settle_item(
    gw: &Arc<Gw>,
    snap: &Snapshot,
    o: &ProviderObject,
    provider: &ProviderRt,
    line: &[u8],
    ended_at: Timestamp,
    capture: Option<audit::AuditCapture>,
) -> anyhow::Result<f64> {
    use pacod_gw_events::usage::status;
    let line = line.trim_ascii();
    if line.is_empty() {
        return Ok(0.0);
    }
    let result: Value = serde_json::from_slice(line)?;
    let custom_id = result["custom_id"].as_str().unwrap_or_default();
    let mut e = item_event(gw, o, provider, custom_id, ended_at, "anthropic", "/v1/messages/batches");
    match result["result"]["type"].as_str() {
        Some("succeeded") => {
            e.status = status::OK.into();
            e.http_status = 200;
            let message = result["result"]["message"].to_string();
            let found = parse_whole(Dialect::Anthropic, message.as_bytes(), &provider.usage_fields);
            if let Some(m) = found.model {
                e.model_reported = m;
            }
            if let Some(r) = found.finish_reason {
                e.finish_reason = r;
            }
            if found.has_usage {
                e.usage = found.usage;
                e.usage_source = "provider".into();
            }
        }
        other => {
            e.status = if other == Some("canceled") { status::CANCELLED } else { status::ERROR }.into();
            e.error_type = format!("batch_{}", other.unwrap_or("unknown"));
            e.error_message =
                result["result"]["error"]["error"]["message"].as_str().unwrap_or_default().chars().take(500).collect();
        }
    }
    settle_event(gw, snap, o, custom_id, e, capture)
}

/// The event of one batch item, with what the batch's record says about it: who asked, for
/// which model, through which template.
pub(super) fn item_event(
    gw: &Gw,
    o: &ProviderObject,
    provider: &ProviderRt,
    custom_id: &str,
    ended_at: Timestamp,
    interface: &str,
    path: &str,
) -> pacod_gw_events::UsageEvent {
    let item = &o.detail["items"][custom_id];
    let mut e = pacod_gw_events::UsageEvent::new(item_event_id(&o.id, custom_id), gw.boot.instance_id.clone());
    e.timestamp = ended_at;
    e.organisation_id = o.organisation_id.clone();
    e.workspace_id = o.workspace_id.clone();
    e.key_id = o.key_id.clone();
    e.mode = "managed".into();
    e.interface = interface.into();
    e.path = path.into();
    e.provider = provider.doc.name.clone();
    e.model_requested = item["requested"].as_str().unwrap_or_default().to_owned();
    e.model_served = item["model"].as_str().unwrap_or_default().to_owned();
    e.template = item["template"].as_str().unwrap_or_default().to_owned();
    e.template_version = item["template_version"].as_u64().unwrap_or(0) as u32;
    e.end_user = item["end_user"].as_str().unwrap_or_default().to_owned();
    e.tags = serde_json::from_value(item["tags"].clone()).unwrap_or_default();
    e.trace_id = o.id.clone();
    e.attempts = 1;
    e.upstream_request_id = format!("{}/{custom_id}", o.id).chars().take(128).collect();
    e
}

/// Prices an item's event at the batch rate in effect when the batch was created, counts it in
/// the limits and writes it, with its audit record when it has one. Returns its cost in the
/// reporting currency.
pub(super) fn settle_event(
    gw: &Arc<Gw>,
    snap: &Snapshot,
    o: &ProviderObject,
    custom_id: &str,
    mut e: pacod_gw_events::UsageEvent,
    capture: Option<audit::AuditCapture>,
) -> anyhow::Result<f64> {
    // Checked once per batch before any item; here again before this item counts anything.
    if capture.as_ref().is_some_and(|c| c.plan.guarantee == AuditGuarantee::Required) && !gw.audit_spool.can_take() {
        anyhow::bail!("the audit spool cannot take the item's record");
    }
    let item = &o.detail["items"][custom_id];
    // The price in effect when the batch was created, at its batch rate.
    let priced_at = o.detail["priced_at"].as_str().and_then(|t| t.parse::<Timestamp>().ok()).unwrap_or(o.created_at);
    let model = item["model_id"].as_str().and_then(|id| snap.models.get(id));
    if e.usage_source == "provider" {
        let costed = match model {
            Some(m) if m.doc.free => Some(crate::cost::Costed::free(&snap.settings.reporting_currency)),
            Some(m) => match snap.price_at(&m.id, priced_at) {
                Some(price) => Some(crate::cost::cost(price, &e.usage, "batch")),
                None => Some(crate::cost::Costed::unpriced()),
            },
            None => None,
        };
        if let Some(c) = costed {
            e.cost = c.amount;
            e.currency = c.currency;
            e.price_version = c.price_version;
            e.price_variant = c.variant;
            e.price_missing = c.price_missing;
            if let Some(amount) = e.cost {
                e.reporting_currency = snap.settings.reporting_currency.clone();
                e.cost_reporting = snap.settings.to_reporting(amount, &e.currency);
            }
        }
    } else if e.usage_source.is_empty() {
        e.usage_source = "missing".into();
    }
    // Tokens and spend land in the limits' current windows; the item's request was counted
    // when the batch was created.
    let key = snap.keys.values().find(|k| k.id == o.key_id && k.valid_until.is_none());
    if let (Some(key), Some(ws)) = (key, snap.workspaces.get(&o.workspace_id)) {
        let subjects = Subjects {
            workspace: ws,
            key,
            end_user: &e.end_user,
            model: &e.model_served,
            template: &e.template,
            tags: &e.tags,
            intent: None,
            internal: false,
            tool: None,
            agent: ws.agents.get(&e.agent_id).map(|a| a.id.as_str()),
        };
        let applicable = gw.limits.applicable(&subjects, Timestamp::now());
        gw.limits.settle_counted(applicable, &e.usage, e.cost_reporting.or(e.cost));
    }
    let record = capture.map(|c| c.finish(&e, Value::Null, audit::outcome_of(&e)));
    if !gw.record_event(&mut e, record) {
        anyhow::bail!("the event spool is full");
    }
    Ok(e.cost_reporting.or(e.cost).unwrap_or(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_urls_name_the_gateway() {
        let ended = json!({ "id": "msgbatch_1", "type": "message_batch", "results_url": "https://api.anthropic.com/v1/messages/batches/msgbatch_1/results" });
        assert_eq!(outgoing(&ended)["results_url"], "/v1/messages/batches/msgbatch_1/results");
        let running = json!({ "id": "msgbatch_1", "type": "message_batch", "results_url": null });
        assert_eq!(outgoing(&running)["results_url"], Value::Null);
    }

    #[test]
    fn item_events_have_stable_ids() {
        assert_eq!(item_event_id("b", "x"), item_event_id("b", "x"));
        assert_ne!(item_event_id("b", "x"), item_event_id("b", "y"));
        assert_eq!(item_event_id("b", "x").get_version_num(), 8);
    }

    #[test]
    fn custom_ids_follow_the_providers_rule() {
        assert!(valid_custom_id("item-1_a"));
        assert!(!valid_custom_id(""));
        assert!(!valid_custom_id("with space"));
        assert!(!valid_custom_id(&"x".repeat(65)));
    }
}
