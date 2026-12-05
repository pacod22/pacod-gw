//! Builds a snapshot from the rows of `config_objects`.

use std::collections::HashMap;
use std::sync::Arc;

use zeroize::Zeroizing;

use super::{
    CatalogueRt, Credentials, KeyRt, LimitRt, ModelRt, OrgRt, ProviderRt, Secret, Snapshot, TemplateRt, WorkspaceRt,
};
use crate::crypto::envelope::{self, Kek};
use crate::model::settings::{GLOBAL_SETTINGS_ID, ResolvedSettings};
use crate::model::{
    AdminToken, ApiKey, Credential, CredentialScope, CredentialState, Doc, EndUserOverride, GlobalSettings, Model, Obj,
    OrgGrant, OrgIntentCatalogue, OrgLimit, OrgPluginBinding, OrgTemplate, Organisation, PluginInstall, Price,
    PriceStatus, Provider, ResponseCacheClear, RoleBinding, RouteSource, RoutingScheme, Status, Template, TemplateSpec,
    User, Workspace, WorkspaceGrant, WorkspaceIntentCatalogue, WorkspaceLimit, WorkspacePluginBinding,
};
use crate::model::{Enforcement, LimitSpec, LimitSubject, Metric, RateClass, Window};
use crate::routing::{self, PoolMember, RouteRegistry, stable_hash};
use crate::store::Row;

fn decode_hmac(hex_str: &str) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex_str, &mut out).ok()?;
    Some(out)
}

fn typed<T: Doc>(rows: Vec<Row>, problems: &mut Vec<String>) -> Vec<Obj<T>> {
    rows.into_iter()
        .filter_map(|r| match r.into_obj::<T>() {
            Ok(o) => Some(o),
            Err(e) => {
                problems.push(e.to_string());
                None
            }
        })
        .collect()
}

/// Groups objects by their parent.
type ConnectorCredentials = HashMap<String, Vec<Obj<crate::model::ConnectorCredential>>>;

/// The current credentials of tool servers and remote agents, by the id of what they are for.
fn connector_credentials(credentials: Vec<Obj<crate::model::ConnectorCredential>>) -> ConnectorCredentials {
    let mut map: ConnectorCredentials = HashMap::new();
    for c in credentials.into_iter().filter(|c| c.doc.state == CredentialState::Current) {
        map.entry(c.doc.owner_id.clone()).or_default().push(c);
    }
    map
}

/// The opened credentials of one tool server or remote agent: the organisation's, and
/// workspaces' own. Ids sort by creation time and rows arrive ordered by id, so with several
/// current credentials in one scope the newest wins, as for providers.
fn open_connector(
    credentials: Vec<Obj<crate::model::ConnectorCredential>>,
    keks: &[Kek],
    problems: &mut Vec<String>,
) -> (Option<Arc<Secret>>, HashMap<String, Arc<Secret>>) {
    let (mut org, mut workspaces) = (None, HashMap::new());
    for c in credentials {
        let value = match envelope::open(keks, &c.id, &c.doc.sealed).map(|b| String::from_utf8(b.to_vec())) {
            Ok(Ok(s)) => Zeroizing::new(s),
            Ok(Err(_)) => {
                problems.push(format!("credential {} is not text", c.id));
                continue;
            }
            Err(e) => {
                problems.push(format!("credential {}: {e}", c.id));
                continue;
            }
        };
        let secret = Arc::new(Secret { id: c.id.clone(), value });
        match c.doc.scope {
            CredentialScope::Workspace(ws) => {
                workspaces.insert(ws, secret);
            }
            _ => org = Some(secret),
        }
    }
    (org, workspaces)
}

/// The active tool servers of each organisation, by organisation id and name, with their
/// current credentials opened and their approved pins.
fn tool_servers(
    servers: Vec<Obj<crate::model::ToolServer>>,
    credentials: &mut ConnectorCredentials,
    pins: Vec<Obj<crate::model::ToolPin>>,
    keks: &[Kek],
    problems: &mut Vec<String>,
) -> HashMap<String, HashMap<String, Arc<super::ToolServerRt>>> {
    let mut pins = by_parent(pins);
    let mut out: HashMap<String, HashMap<String, Arc<super::ToolServerRt>>> = HashMap::new();
    for o in servers {
        let Some(org) = o.parent.clone() else { continue };
        if o.doc.status != Status::Active {
            continue;
        }
        let (credential, workspace_credentials) =
            open_connector(credentials.remove(&o.id).unwrap_or_default(), keks, problems);
        let tools = pins
            .remove(&o.id)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.doc.state == crate::model::PinState::Approved)
            .map(|p| (p.doc.exposed_name.clone(), p.doc))
            .collect();
        let rt = super::ToolServerRt {
            id: o.id,
            organisation_id: org.clone(),
            doc: o.doc,
            credential,
            workspace_credentials,
            tools,
        };
        out.entry(org).or_default().insert(rt.doc.name.clone(), Arc::new(rt));
    }
    out
}

/// The active remote agents of each organisation, by organisation id and name, with their
/// current credentials opened and their card as approved, if it is and is not held.
fn remote_agents(
    agents: Vec<Obj<crate::model::RemoteAgent>>,
    credentials: &mut ConnectorCredentials,
    cards: Vec<Obj<crate::model::AgentCardPin>>,
    keks: &[Kek],
    problems: &mut Vec<String>,
) -> HashMap<String, HashMap<String, Arc<super::RemoteAgentRt>>> {
    let mut cards = by_parent(cards);
    let mut out: HashMap<String, HashMap<String, Arc<super::RemoteAgentRt>>> = HashMap::new();
    for o in agents {
        let Some(org) = o.parent.clone() else { continue };
        if o.doc.status != Status::Active {
            continue;
        }
        let (credential, workspace_credentials) =
            open_connector(credentials.remove(&o.id).unwrap_or_default(), keks, problems);
        let card = cards
            .remove(&o.id)
            .unwrap_or_default()
            .into_iter()
            .map(|c| c.doc)
            .find(|c| c.state == crate::model::PinState::Approved);
        let rt = super::RemoteAgentRt {
            id: o.id,
            organisation_id: org.clone(),
            doc: o.doc,
            credential,
            workspace_credentials,
            card,
        };
        out.entry(org).or_default().insert(rt.doc.name.clone(), Arc::new(rt));
    }
    out
}

fn by_parent<T>(objs: Vec<Obj<T>>) -> HashMap<String, Vec<Obj<T>>> {
    let mut map: HashMap<String, Vec<Obj<T>>> = HashMap::new();
    for o in objs {
        map.entry(o.parent.clone().unwrap_or_default()).or_default().push(o);
    }
    map
}

/// Builds the snapshot for `version` from all configuration rows.
///
/// A row that cannot be used (a document that no longer matches its type, a credential that
/// does not decrypt, a template whose model is gone) is left out and reported in `problems`.
/// One bad object must not stop the rest of the configuration from loading.
pub fn build(version: i64, rows: Vec<Row>, keks: &[Kek]) -> Snapshot {
    build_with(version, rows, keks, &RouteRegistry::default())
}

/// [`build`], with the routing state that outlives snapshots: templates of the new snapshot
/// refer to the same per-model state as those of the old one.
pub fn build_with(version: i64, rows: Vec<Row>, keks: &[Kek], registry: &RouteRegistry) -> Snapshot {
    let mut snap = Snapshot { version, ..Default::default() };
    let mut by_kind: HashMap<String, Vec<Row>> = HashMap::new();
    for row in rows {
        by_kind.entry(row.kind.clone()).or_default().push(row);
    }
    let mut problems = Vec::new();
    let mut take = |kind: &str| by_kind.remove(kind).unwrap_or_default();

    // settings
    for o in typed::<GlobalSettings>(take(GlobalSettings::KIND), &mut problems) {
        if o.id == GLOBAL_SETTINGS_ID {
            snap.settings = o.doc;
        }
    }

    // the price job
    for o in typed::<crate::model::PriceJob>(take(crate::model::PriceJob::KIND), &mut problems) {
        if o.id == crate::model::PRICE_JOB_ID {
            snap.price_job = o.doc;
        }
    }

    // models
    for o in typed::<Model>(take(Model::KIND), &mut problems) {
        snap.model_names.insert(o.doc.name.clone(), o.id.clone());
        snap.models.insert(o.id.clone(), Arc::new(ModelRt { id: o.id, doc: o.doc }));
    }

    // prices: active versions per model, newest first
    for o in typed::<Price>(take(Price::KIND), &mut problems) {
        if o.doc.status == PriceStatus::Active {
            snap.prices.entry(o.doc.model_id.clone()).or_default().push(Arc::new(o.doc));
        }
    }
    for versions in snap.prices.values_mut() {
        versions.sort_by_key(|v| std::cmp::Reverse(v.version));
    }

    // providers with their credentials
    let mut creds: HashMap<String, Credentials> = HashMap::new();
    for o in typed::<Credential>(take(Credential::KIND), &mut problems) {
        if o.doc.state != CredentialState::Current {
            continue;
        }
        let value = match envelope::open(keks, &o.id, &o.doc.sealed) {
            Ok(bytes) => match String::from_utf8(bytes.to_vec()) {
                Ok(s) => Zeroizing::new(s),
                Err(_) => {
                    problems.push(format!("credential {} is not text", o.id));
                    continue;
                }
            },
            Err(e) => {
                problems.push(format!("credential {}: {e}", o.id));
                continue;
            }
        };
        let secret = Arc::new(Secret { id: o.id.clone(), value });
        let set = creds.entry(o.doc.provider_id.clone()).or_default();
        // Ids sort by creation time and rows arrive ordered by id, so with several current
        // credentials in one scope the newest wins.
        match o.doc.scope {
            CredentialScope::Global => set.global = Some(secret),
            CredentialScope::Organisation(id) => {
                set.organisations.insert(id, secret);
            }
            CredentialScope::Workspace(id) => {
                set.workspaces.insert(id, secret);
            }
        }
    }
    for o in typed::<Provider>(take(Provider::KIND), &mut problems) {
        let proxy_origin = match o.doc.proxy_origin() {
            Ok(u) => u,
            Err(e) => {
                problems.push(format!("provider {} has an invalid base URL: {e}", o.doc.name));
                continue;
            }
        };
        snap.provider_names.insert(o.doc.name.clone(), o.id.clone());
        let credentials = creds.remove(&o.id).unwrap_or_default();
        let usage_fields = Arc::new(crate::extract::UsageFields {
            cached: o.doc.quirks.cached_tokens_at.clone(),
            reasoning: o.doc.quirks.reasoning_tokens_at.clone(),
            cache_write: o.doc.quirks.cache_write_tokens_at.clone(),
            reasoning_outside_completion: o.doc.quirks.reasoning_outside_completion,
        });
        let holidays = o.doc.holidays.as_deref().and_then(|name| {
            let dates = snap.settings.holiday_calendars.get(name).and_then(|c| crate::model::HolidayDates::of(name, c));
            if dates.is_none() {
                problems.push(format!(
                    "provider {} names the holiday calendar {name}, which the settings lack",
                    o.doc.name
                ));
            }
            dates.map(Arc::new)
        });
        let vertex = (o.doc.platform == crate::model::Platform::Vertex)
            .then(|| crate::model::VertexSite::of(&o.doc.base_url))
            .flatten();
        if o.doc.platform == crate::model::Platform::Vertex && vertex.is_none() {
            problems.push(format!("provider {} is on Vertex AI but its base URL is not a Vertex AI one", o.doc.name));
            continue;
        }
        snap.providers.insert(
            o.id.clone(),
            Arc::new(ProviderRt { id: o.id, doc: o.doc, proxy_origin, credentials, usage_fields, holidays, vertex }),
        );
    }

    // plugins: installed for the platform, bound to organisations and workspaces
    let installs: HashMap<String, PluginInstall> = typed::<PluginInstall>(take(PluginInstall::KIND), &mut problems)
        .into_iter()
        .map(|o| (o.doc.plugin.clone(), o.doc))
        .collect();
    let org_bindings = by_parent(typed::<OrgPluginBinding>(take(OrgPluginBinding::KIND), &mut problems));
    let mut ws_bindings = by_parent(typed::<WorkspacePluginBinding>(take(WorkspacePluginBinding::KIND), &mut problems));
    let mut plugin_problems = std::collections::BTreeSet::new();
    let catalogue_rt = |id: String, version: i32, c: &crate::model::Catalogue| CatalogueRt {
        id,
        version,
        doc: serde_json::to_value(c).unwrap_or_default(),
    };
    let org_catalogues = by_parent(typed::<OrgIntentCatalogue>(take(OrgIntentCatalogue::KIND), &mut problems));
    let mut ws_catalogues =
        by_parent(typed::<WorkspaceIntentCatalogue>(take(WorkspaceIntentCatalogue::KIND), &mut problems));
    let mut ws_bundles =
        by_parent(typed::<crate::model::ToolBundle>(take(crate::model::ToolBundle::KIND), &mut problems));
    let mut ws_agents = by_parent(typed::<crate::model::Agent>(take(crate::model::Agent::KIND), &mut problems));

    // organisations with their grants, limits and routing schemes
    let mut org_grants = by_parent(typed::<OrgGrant>(take(OrgGrant::KIND), &mut problems));
    let mut org_limits = by_parent(typed::<OrgLimit>(take(OrgLimit::KIND), &mut problems));
    let mut connectors = connector_credentials(typed::<crate::model::ConnectorCredential>(
        take(crate::model::ConnectorCredential::KIND),
        &mut problems,
    ));
    let mut org_tool_servers = tool_servers(
        typed::<crate::model::ToolServer>(take(crate::model::ToolServer::KIND), &mut problems),
        &mut connectors,
        typed::<crate::model::ToolPin>(take(crate::model::ToolPin::KIND), &mut problems),
        keks,
        &mut problems,
    );
    let mut org_remote_agents = remote_agents(
        typed::<crate::model::RemoteAgent>(take(crate::model::RemoteAgent::KIND), &mut problems),
        &mut connectors,
        typed::<crate::model::AgentCardPin>(take(crate::model::AgentCardPin::KIND), &mut problems),
        keks,
        &mut problems,
    );
    let mut org_schemes = by_parent(typed::<RoutingScheme>(take(RoutingScheme::KIND), &mut problems));
    let mut org_limit_rts: HashMap<String, Vec<Arc<LimitRt>>> = HashMap::new();
    for o in typed::<Organisation>(take(Organisation::KIND), &mut problems) {
        let mut grants: HashMap<String, OrgGrant> =
            org_grants.remove(&o.id).unwrap_or_default().into_iter().map(|g| (g.doc.model_id.clone(), g.doc)).collect();
        // The gateway's own calls may use every model in service.
        if o.id == crate::model::SYSTEM_ORG_ID {
            for m in snap.models.values().filter(|m| {
                matches!(m.doc.state, crate::model::ModelState::Active | crate::model::ModelState::Deprecated)
            }) {
                grants.entry(m.id.clone()).or_insert_with(|| OrgGrant {
                    model_id: m.id.clone(),
                    follow_successor: true,
                    max_output_tokens: None,
                    max_reasoning_tokens: None,
                    max_timeout_seconds: None,
                    broker_offer: None,
                });
            }
        }
        let limits: Vec<Arc<LimitRt>> = org_limits
            .remove(&o.id)
            .unwrap_or_default()
            .into_iter()
            .filter(|l| l.doc.0.status == Status::Active)
            .map(|l| Arc::new(LimitRt { id: l.id, spec: l.doc.0, owner_id: o.id.clone() }))
            .collect();
        org_limit_rts.insert(o.id.clone(), limits.clone());
        let mut schemes = HashMap::new();
        for r in org_schemes.remove(&o.id).unwrap_or_default() {
            match routing::compile(&r.id, r.version, &r.doc) {
                Ok(c) => {
                    schemes.insert(r.doc.name.clone(), Arc::new(c));
                }
                Err(e) => problems.push(format!("routing scheme {}: {e}", r.doc.name)),
            }
        }
        let plugin_bindings = org_bindings
            .get(&o.id)
            .map(|v| v.iter().map(|b| (b.doc.0.plugin.clone(), b.doc.0.clone())).collect())
            .unwrap_or_default();
        let catalogues = org_catalogues
            .get(&o.id)
            .map(|v| {
                v.iter().map(|c| (c.doc.0.name.clone(), catalogue_rt(c.id.clone(), c.version, &c.doc.0))).collect()
            })
            .unwrap_or_default();
        snap.organisations.insert(
            o.id.clone(),
            Arc::new(OrgRt {
                tool_servers: org_tool_servers.remove(&o.id).unwrap_or_default(),
                remote_agents: org_remote_agents.remove(&o.id).unwrap_or_default(),
                id: o.id,
                doc: o.doc,
                grants,
                limits,
                schemes,
                plugin_bindings,
                catalogues,
            }),
        );
    }

    // when the response cache was cleared: the platform's has no parent, an organisation's or
    // a workspace's has it as its parent
    for o in typed::<ResponseCacheClear>(take(ResponseCacheClear::KIND), &mut problems) {
        let clear = super::ClearRt { at: o.doc.cleared_at, by: o.doc.by, by_kind: o.doc.by_kind };
        let clears = &mut snap.answer_clears;
        match o.parent {
            None => clears.platform = Some(clear),
            Some(p) if snap.organisations.contains_key(&p) => {
                clears.organisations.insert(p, clear);
            }
            Some(p) => {
                clears.workspaces.insert(p, clear);
            }
        }
    }

    // workspaces with their grants, templates, limits, end-user overrides and plugins
    let mut ws_grants = by_parent(typed::<WorkspaceGrant>(take(WorkspaceGrant::KIND), &mut problems));
    let mut ws_templates = by_parent(typed::<Template>(take(Template::KIND), &mut problems));
    // An organisation's templates are compiled into each of its workspaces: credentials and
    // the routing assignment are the workspace's.
    let org_templates = by_parent(typed::<OrgTemplate>(take(OrgTemplate::KIND), &mut problems));
    // What templates' pools from pacod-broker resolved to, by template id.
    snap.broker_pools = typed::<crate::model::BrokerPool>(take(crate::model::BrokerPool::KIND), &mut problems)
        .into_iter()
        .map(|o| (o.doc.template_id.clone(), o))
        .collect();
    let mut ws_limits = by_parent(typed::<WorkspaceLimit>(take(WorkspaceLimit::KIND), &mut problems));
    let mut ws_overrides = by_parent(typed::<EndUserOverride>(take(EndUserOverride::KIND), &mut problems));
    for o in typed::<Workspace>(take(Workspace::KIND), &mut problems) {
        let Some(org) = o.parent.as_ref().and_then(|p| snap.organisations.get(p)) else {
            problems.push(format!("workspace {} has no organisation", o.id));
            continue;
        };
        let settings = ResolvedSettings::resolve(&snap.settings, &org.doc.settings, &o.doc.settings, &o.doc.tag_keys);
        let enabled = o.doc.status == Status::Active && org.doc.status == Status::Active;

        let grants = ws_grants.remove(&o.id).map(|v| v.into_iter().map(|g| (g.doc.model_id.clone(), g.doc)).collect());

        let mut templates = HashMap::new();
        let own = ws_templates.remove(&o.id).unwrap_or_default().into_iter().map(|t| (t.id, t.doc, false));
        let inherited = org_templates.get(&org.id).into_iter().flatten().map(|t| (t.id.clone(), t.doc.0.clone(), true));
        for (id, t, inherited) in own.chain(inherited) {
            // A workspace's own template hides the organisation's of the same name, even while
            // it is disabled or unusable: the name is taken before anything else is looked at.
            if templates.contains_key(&t.name) {
                continue;
            }
            if !inherited {
                templates.insert(t.name.clone(), None);
            }
            if t.status != Status::Active {
                continue;
            }
            let Some(current) = t.current() else {
                problems.push(format!("template {} has no current version", t.name));
                continue;
            };
            // Members from the broker join only a template that still asks for them. An
            // organisation's template has one record for all its workspaces; each workspace's
            // grants still apply on the call.
            let extra = match current.spec.pool_from {
                Some(_) => snap.broker_pools.get(&id).map(|p| p.doc.current.clone()).unwrap_or_default(),
                None => Vec::new(),
            };
            let Some(mut tpl) = template_rt(
                &snap,
                registry,
                org,
                &o.id,
                &o.doc.settings,
                &extra,
                id,
                &t.name,
                current.version,
                &current.spec,
                &mut problems,
            ) else {
                continue;
            };
            tpl.inherited = inherited;
            templates.insert(t.name.clone(), Some(Arc::new(tpl)));
        }
        let templates: HashMap<String, Arc<TemplateRt>> =
            templates.into_iter().filter_map(|(name, t)| Some((name, t?))).collect();

        let mut limits: Vec<Arc<LimitRt>> = ws_limits
            .remove(&o.id)
            .unwrap_or_default()
            .into_iter()
            .filter(|l| l.doc.0.status == Status::Active)
            .map(|l| Arc::new(LimitRt { id: l.id, spec: l.doc.0, owner_id: o.id.clone() }))
            .collect();
        limits.extend(org_limit_rts.get(&org.id).cloned().unwrap_or_default());

        let overrides = ws_overrides
            .remove(&o.id)
            .unwrap_or_default()
            .into_iter()
            .map(|ov| ((ov.doc.limit_id.clone(), ov.doc.end_user.clone()), ov.doc))
            .collect();

        let catalogues: HashMap<String, CatalogueRt> = ws_catalogues
            .remove(&o.id)
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.doc.0.name.clone(), catalogue_rt(c.id, c.version, &c.doc.0)))
            .collect();
        let lookup = |name: &str| catalogues.get(name).or_else(|| org.catalogues.get(name)).map(CatalogueRt::view);
        let scope = crate::plugins::Scope {
            organisation_id: &org.id,
            workspace_id: &o.id,
            catalogue: &lookup,
            models: crate::plugins::ModelScope {
                models: &snap.models,
                names: &snap.model_names,
                org_grants: &org.grants,
                ws_grants: grants.as_ref(),
                templates: Some(&templates),
            },
        };
        let plugins = crate::plugins::bind_workspace(
            &installs,
            org_bindings.get(&org.id).map_or(&[][..], Vec::as_slice),
            &ws_bindings.remove(&o.id).unwrap_or_default(),
            &scope,
            &settings,
            &mut plugin_problems,
        );

        let answers_cleared_at =
            snap.answer_clears.effective(&org.id, &o.id).map(|at| u64::try_from(at.as_second()).unwrap_or(0));
        let tool_bundles = ws_bundles
            .remove(&o.id)
            .unwrap_or_default()
            .into_iter()
            .filter(|b| b.doc.status == Status::Active)
            .map(|b| (b.doc.name.clone(), Arc::new(b.doc)))
            .collect();
        let agents = ws_agents
            .remove(&o.id)
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.doc.name.clone(), Arc::new(super::AgentRt { id: a.id, doc: a.doc })))
            .collect();
        snap.workspaces.insert(
            o.id.clone(),
            Arc::new(WorkspaceRt {
                agents,
                tool_bundles,
                id: o.id,
                organisation_id: org.id.clone(),
                doc: o.doc,
                settings,
                enabled,
                grants,
                templates,
                limits,
                overrides,
                plugins,
                catalogues,
                answers_cleared_at,
            }),
        );
    }
    problems.extend(plugin_problems);
    snap.plugin_installs = installs;

    // rate classes, with the per-minute limits each key in them gets
    let mut class_limits: HashMap<String, Vec<Arc<LimitRt>>> = HashMap::new();
    for o in typed::<RateClass>(take(RateClass::KIND), &mut problems) {
        if o.doc.status != Status::Active {
            continue;
        }
        let limit = |suffix: &str, metric: Metric, amount: f64| {
            Arc::new(LimitRt {
                // Stable, so that the counters survive a reload.
                id: format!("{}_{suffix}", o.id),
                spec: LimitSpec {
                    name: format!("rate class {} ({suffix})", o.doc.name),
                    description: String::new(),
                    subject: LimitSubject::Key,
                    metric,
                    window: Window::Minute,
                    amount,
                    enforcement: Enforcement::Request,
                    filter: Default::default(),
                    alert_thresholds: Vec::new(),
                    status: Status::Active,
                },
                owner_id: String::new(),
            })
        };
        let mut limits = Vec::new();
        if let Some(n) = o.doc.requests_per_minute {
            limits.push(limit("rpm", Metric::Requests, f64::from(n)));
        }
        if let Some(n) = o.doc.tokens_per_minute {
            limits.push(limit("tpm", Metric::Tokens, n as f64));
        }
        class_limits.insert(o.doc.name.clone(), limits);
        snap.rate_classes.insert(o.doc.name.clone(), Arc::new(o.doc));
    }

    // API keys
    for o in typed::<ApiKey>(take(ApiKey::KIND), &mut problems) {
        let Some(ws) = o.parent.as_ref().and_then(|p| snap.workspaces.get(p)) else {
            problems.push(format!("API key {} has no workspace", o.id));
            continue;
        };
        let Some(hmac) = decode_hmac(&o.doc.secret_hmac) else {
            problems.push(format!("API key {} has a malformed hash", o.id));
            continue;
        };
        let prev = o.doc.prev_hmac.as_deref().and_then(decode_hmac).zip(o.doc.prev_valid_until);
        let class = o.doc.rate_class.as_deref();
        if class.is_some_and(|c| !snap.rate_classes.contains_key(c)) {
            problems.push(format!("API key {} names a rate class that does not exist or is disabled", o.id));
        }
        let limits = class.and_then(|c| class_limits.get(c)).cloned().unwrap_or_default();
        let class_max = class.and_then(|c| snap.rate_classes.get(c)).and_then(|c| c.max_concurrency);
        let entry = |valid_until| {
            Arc::new(KeyRt {
                id: o.id.clone(),
                workspace_id: ws.id.clone(),
                organisation_id: ws.organisation_id.clone(),
                doc: o.doc.clone(),
                valid_until,
                class_limits: limits.clone(),
                class_max_concurrency: class_max,
            })
        };
        snap.keys.insert(hmac, entry(None));
        if let Some((prev_hmac, until)) = prev {
            snap.keys.insert(prev_hmac, entry(Some(until)));
        }
    }

    // access
    for o in typed::<User>(take(User::KIND), &mut problems) {
        snap.user_emails.insert(o.doc.email.to_lowercase(), o.id.clone());
        snap.users.insert(o.id.clone(), Arc::new(o));
    }
    for o in typed::<AdminToken>(take(AdminToken::KIND), &mut problems) {
        match decode_hmac(&o.doc.secret_hmac) {
            Some(h) => {
                snap.admin_tokens.insert(h, Arc::new(o));
            }
            None => problems.push(format!("admin token {} has a malformed hash", o.id)),
        }
    }
    snap.role_bindings = typed::<RoleBinding>(take(RoleBinding::KIND), &mut problems);

    // An organisation's template is compiled once per workspace and would report the same
    // problem in each.
    let mut seen = std::collections::HashSet::new();
    problems.retain(|p| seen.insert(p.clone()));
    snap.problems = problems;
    routing::live::configure(&snap.settings.breaker);
    registry.prune();
    snap
}

/// The template's pool and routing. `None` when none of its models exist.
#[allow(clippy::too_many_arguments)]
fn template_rt(
    snap: &Snapshot,
    registry: &RouteRegistry,
    org: &OrgRt,
    ws_id: &str,
    ws_settings: &crate::model::ScopeSettings,
    from_broker: &[crate::model::PoolEntry],
    id: String,
    name: &str,
    version: u32,
    spec: &TemplateSpec,
    problems: &mut Vec<String>,
) -> Option<TemplateRt> {
    let now = jiff::Timestamp::now();
    let mut pool = Vec::new();
    for entry in spec.pool_with(from_broker).iter() {
        // The spec names a model by its id or by its object id.
        let Some(model) = snap
            .model_names
            .get(&entry.model)
            .and_then(|id| snap.models.get(id))
            .or_else(|| snap.models.get(&entry.model))
        else {
            problems.push(format!("template {name} names the unknown model {}", entry.model));
            continue;
        };
        let credential = snap
            .providers
            .get(&model.doc.provider_id)
            .and_then(|p| p.credential(ws_id, &org.id))
            .map_or_else(|| "-".to_owned(), |(s, _)| s.id.clone());
        let price = if model.doc.free {
            Some(0.0)
        } else {
            snap.price_at(&model.id, now).map(|p| p.rates.input.unwrap_or(0.0) + p.rates.output.unwrap_or(0.0))
        };
        let mut entry = entry.clone();
        entry.model = model.id.clone();
        pool.push(PoolMember {
            state: registry.get(&credential, &model.id),
            id_hash: stable_hash(&model.id),
            model: model.clone(),
            entry,
            price,
        });
    }
    if pool.is_empty() {
        return None;
    }
    let model_id = pool
        .iter()
        .filter(|m| m.entry.weight > 0)
        .min_by_key(|m| m.entry.priority)
        .unwrap_or(&pool[0])
        .model
        .id
        .clone();

    // The most specific assignment of an existing, active scheme; an organisation that locks
    // the setting decides for its workspaces and templates.
    let locked = org.doc.settings.locked.iter().any(|l| l == "routing_scheme");
    let assigned = [
        (spec.routing_scheme.as_ref().filter(|_| !locked), RouteSource::Template),
        (ws_settings.routing_scheme.as_ref().filter(|_| !locked), RouteSource::Workspace),
        (org.doc.settings.routing_scheme.as_ref(), RouteSource::Organisation),
    ];
    let mut scheme = None;
    for (n, source) in assigned {
        let Some(n) = n else { continue };
        match org.schemes.get(n) {
            Some(s) if s.enabled => {
                scheme = Some((s.clone(), source));
                break;
            }
            Some(_) => {}
            None => {
                problems.push(format!("template {name}: the routing scheme {n} ({}) does not exist", source.name()))
            }
        }
    }
    let route = routing::bind(scheme, &pool, name, problems);
    Some(TemplateRt {
        id,
        name: name.to_owned(),
        version,
        spec: spec.clone(),
        model_id,
        pool: pool.into(),
        route,
        inherited: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Family, KeyStatus, tenancy::all_modes};
    use jiff::Timestamp;
    use serde_json::json;

    fn row(kind: &str, id: &str, parent: Option<&str>, doc: serde_json::Value) -> Row {
        Row {
            id: id.into(),
            kind: kind.into(),
            parent: parent.map(Into::into),
            name: None,
            doc,
            version: 1,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        }
    }

    fn kek() -> Kek {
        Kek::new("k1", [3u8; 32])
    }

    fn base_rows() -> Vec<Row> {
        vec![
            row("organisation", "org_1", None, json!({"name": "acme"})),
            row("workspace", "ws_1", Some("org_1"), json!({"name": "prod"})),
        ]
    }

    #[test]
    fn keys_resolve_to_workspace_and_organisation() {
        let hmac = hex::encode([7u8; 32]);
        let mut rows = base_rows();
        rows.push(row("api_key", "key_1", Some("ws_1"), json!({"name": "svc", "secret_hmac": hmac})));
        let snap = build(5, rows, &[kek()]);
        assert_eq!(snap.version, 5);
        assert!(snap.problems.is_empty(), "{:?}", snap.problems);
        let k = snap.key(&[7u8; 32], Timestamp::now()).unwrap();
        assert_eq!((k.workspace_id.as_str(), k.organisation_id.as_str()), ("ws_1", "org_1"));
        assert_eq!(k.doc.allowed_modes, all_modes());
        assert!(snap.workspace_of(k).is_some());
    }

    #[test]
    fn revoked_expired_and_rotated_keys() {
        let now = Timestamp::now();
        let mut rows = base_rows();
        let key = |id: &str, hmac: u8, extra: serde_json::Value| {
            let mut doc = json!({"name": id, "secret_hmac": hex::encode([hmac; 32])});
            doc.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            row("api_key", id, Some("ws_1"), doc)
        };
        rows.push(key("key_revoked", 1, json!({"status": "revoked"})));
        rows.push(key("key_expired", 2, json!({"expires_at": now - jiff::SignedDuration::from_hours(1)})));
        rows.push(key(
            "key_rotated",
            3,
            json!({"prev_hmac": hex::encode([4u8; 32]), "prev_valid_until": now + jiff::SignedDuration::from_hours(1)}),
        ));
        rows.push(key(
            "key_rotated_old",
            5,
            json!({"prev_hmac": hex::encode([6u8; 32]), "prev_valid_until": now - jiff::SignedDuration::from_hours(1)}),
        ));
        let snap = build(1, rows, &[kek()]);
        assert!(snap.key(&[1u8; 32], now).is_none(), "revoked");
        assert!(snap.key(&[2u8; 32], now).is_none(), "expired");
        assert!(snap.key(&[3u8; 32], now).is_some(), "new secret");
        assert_eq!(snap.key(&[4u8; 32], now).unwrap().id, "key_rotated", "old secret within grace");
        assert!(snap.key(&[6u8; 32], now).is_none(), "old secret after grace");
        assert_eq!(snap.keys.get(&[1u8; 32]).unwrap().doc.status, KeyStatus::Revoked);
    }

    #[test]
    fn a_clear_reaches_the_workspaces_of_its_scope_and_the_latest_counts() {
        let at = |s: i64| jiff::Timestamp::from_second(s).unwrap();
        let clear = |id: &str, parent: Option<&str>, s: i64| {
            row("response_cache_clear", id, parent, json!({"cleared_at": at(s), "by": "usr_1"}))
        };
        let mut rows = base_rows();
        rows.push(row("workspace", "ws_2", Some("org_1"), json!({"name": "test"})));
        rows.push(row("organisation", "org_2", None, json!({"name": "other"})));
        rows.push(row("workspace", "ws_3", Some("org_2"), json!({"name": "prod"})));
        let snap = build(1, rows.clone(), &[kek()]);
        assert!(snap.workspaces.values().all(|w| w.answers_cleared_at.is_none()));

        rows.push(clear("rcc_platform", None, 1_000));
        rows.push(clear("rcc_org_1", Some("org_1"), 2_000));
        rows.push(clear("rcc_ws_1", Some("ws_1"), 3_000));
        let snap = build(2, rows, &[kek()]);
        assert!(snap.problems.is_empty(), "{:?}", snap.problems);
        let cleared = |ws: &str| snap.workspaces[ws].answers_cleared_at;
        assert_eq!(cleared("ws_1"), Some(3_000), "its own clear is the latest");
        assert_eq!(cleared("ws_2"), Some(2_000), "its organisation's, not its sibling's");
        assert_eq!(cleared("ws_3"), Some(1_000), "only the platform's reaches another organisation");
        assert_eq!(snap.answer_clears.organisations["org_1"].by, "usr_1");
        assert_eq!(snap.answer_clears.workspaces.len(), 1);
    }

    #[test]
    fn the_audit_rule_forbid_switches_the_response_cache_off() {
        let install = row(
            "plugin_install",
            "pin_response_cache",
            None,
            json!({ "plugin": "response_cache", "enabled": true,
                    "default_binding": { "plugin": "response_cache", "mode": "shadow", "settings": {} } }),
        );
        let cached = |rows: Vec<Row>| {
            let snap = build(1, rows, &[kek()]);
            assert!(snap.problems.is_empty(), "{:?}", snap.problems);
            let mut on: Vec<String> =
                snap.workspaces.values().filter(|w| w.answering().is_some()).map(|w| w.id.clone()).collect();
            on.sort();
            on
        };
        let mut rows = base_rows();
        rows.push(install);
        rows.push(row("organisation", "org_2", None, json!({ "name": "other" })));
        rows.push(row("workspace", "ws_2", Some("org_2"), json!({ "name": "prod" })));
        assert_eq!(cached(rows.clone()), ["ws_1", "ws_2"], "on everywhere, in shadow mode too");

        let mut by_org = rows.clone();
        by_org[0] = row(
            "organisation",
            "org_1",
            None,
            json!({ "name": "acme", "settings": { "audit": { "rule": "forbid" } } }),
        );
        assert_eq!(cached(by_org.clone()), ["ws_2"], "off for the organisation that forbids");

        // The platform's rule comes before the organisation's, both ways.
        let global = |rule: &str| row("settings", "settings_global", None, json!({ "audit_rule": rule }));
        let mut forced = by_org;
        forced.push(global("force"));
        assert_eq!(cached(forced), ["ws_1", "ws_2"]);
        let mut everywhere = rows;
        everywhere.push(global("forbid"));
        assert!(cached(everywhere).is_empty(), "off everywhere");
    }

    #[test]
    fn disabled_organisation_disables_its_workspaces() {
        let rows = vec![
            row("organisation", "org_1", None, json!({"name": "acme", "status": "disabled"})),
            row("workspace", "ws_1", Some("org_1"), json!({"name": "prod"})),
            row("api_key", "key_1", Some("ws_1"), json!({"name": "k", "secret_hmac": hex::encode([9u8; 32])})),
        ];
        let snap = build(1, rows, &[kek()]);
        let k = snap.key(&[9u8; 32], Timestamp::now()).unwrap();
        assert!(snap.workspace_of(k).is_none());
    }

    #[test]
    fn credential_precedence_workspace_then_organisation_then_shared() {
        let k = kek();
        let cred = |id: &str, scope: serde_json::Value, secret: &str| {
            let sealed = envelope::seal(&k, id, secret.as_bytes());
            row(
                "credential",
                id,
                Some("prv_1"),
                json!({"provider_id": "prv_1", "scope": scope, "sealed": sealed, "fingerprint": "f"}),
            )
        };
        let mut rows = base_rows();
        rows.push(row(
            "provider",
            "prv_1",
            None,
            json!({"name": "openai", "family": "openai", "base_url": "https://api.openai.com/v1"}),
        ));
        rows.push(cred("cred_1", json!({"type": "global"}), "shared"));
        rows.push(cred("cred_2", json!({"type": "organisation", "id": "org_1"}), "org-own"));
        rows.push(cred("cred_3", json!({"type": "workspace", "id": "ws_9"}), "ws-own"));
        let snap = build(1, rows, &[k]);
        assert!(snap.problems.is_empty(), "{:?}", snap.problems);
        let p = snap.provider_by_name("openai").unwrap();
        assert_eq!(p.doc.family, Family::Openai);
        assert_eq!(p.proxy_origin, "https://api.openai.com");
        let (s, owner) = p.credential("ws_9", "org_1").unwrap();
        assert_eq!((s.value.as_str(), owner), ("ws-own", super::super::CredentialOwner::Own));
        let (s, owner) = p.credential("ws_1", "org_1").unwrap();
        assert_eq!((s.value.as_str(), owner), ("org-own", super::super::CredentialOwner::Own));
        let (s, owner) = p.credential("ws_x", "org_x").unwrap();
        assert_eq!((s.value.as_str(), owner), ("shared", super::super::CredentialOwner::Shared));
    }

    #[test]
    fn bad_objects_are_reported_not_fatal() {
        let k = kek();
        let other = Kek::new("k1", [4u8; 32]);
        let sealed = envelope::seal(&other, "cred_1", b"x");
        let mut rows = base_rows();
        rows.push(row("provider", "prv_1", None, json!({"name": "a", "family": "anthropic", "base_url": "https://a"})));
        rows.push(row(
            "credential",
            "cred_1",
            Some("prv_1"),
            json!({"provider_id": "prv_1", "scope": {"type": "global"}, "sealed": sealed, "fingerprint": "f"}),
        ));
        rows.push(row("provider", "prv_2", None, json!({"name": "broken"}))); // missing fields
        rows.push(row("some_future_kind", "x_1", None, json!({})));
        let snap = build(1, rows, &[k]);
        assert_eq!(snap.problems.len(), 2, "{:?}", snap.problems);
        assert!(snap.provider_by_name("a").unwrap().credential("ws_1", "org_1").is_none());
        assert!(snap.provider_by_name("broken").is_none());
        assert_eq!(snap.workspaces.len(), 1, "the rest of the configuration still loads");
    }

    fn model_row(id: &str, name: &str, extra: serde_json::Value) -> Row {
        let mut doc = json!({ "name": name, "provider_id": "prv_1", "upstream_id": name, "state": "active" });
        doc.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        row("model", id, None, doc)
    }

    #[test]
    fn grants_intersect_and_ceilings_take_the_minimum() {
        let mut rows = base_rows();
        rows.push(row("workspace", "ws_2", Some("org_1"), json!({"name": "restricted"})));
        rows.push(model_row("mdl_a", "a", json!({})));
        rows.push(model_row("mdl_b", "b", json!({})));
        rows.push(model_row("mdl_c", "c", json!({})));
        rows.push(row("org_grant", "ogr_a", Some("org_1"), json!({"model_id": "mdl_a", "max_output_tokens": 4000})));
        rows.push(row("org_grant", "ogr_b", Some("org_1"), json!({"model_id": "mdl_b", "follow_successor": false})));
        // ws_2 restricts itself to model a, with a lower ceiling; and names model c, which the
        // organisation does not have.
        rows.push(row("ws_grant", "wgr_a", Some("ws_2"), json!({"model_id": "mdl_a", "max_output_tokens": 1000})));
        rows.push(row("ws_grant", "wgr_c", Some("ws_2"), json!({"model_id": "mdl_c"})));
        let snap = build(1, rows, &[kek()]);
        assert!(snap.problems.is_empty(), "{:?}", snap.problems);
        let ws1 = &snap.workspaces["ws_1"];
        let ws2 = &snap.workspaces["ws_2"];

        // A workspace without grants of its own may use everything its organisation has.
        let t = snap.grant_terms(ws1, "mdl_a").unwrap();
        assert_eq!((t.follow_successor, t.max_output_tokens), (true, Some(4000)));
        assert!(!snap.grant_terms(ws1, "mdl_b").unwrap().follow_successor);
        assert!(snap.grant_terms(ws1, "mdl_c").is_none(), "not granted to the organisation");

        // A workspace with grants is restricted to them, within the organisation's.
        assert_eq!(snap.grant_terms(ws2, "mdl_a").unwrap().max_output_tokens, Some(1000));
        assert!(snap.grant_terms(ws2, "mdl_b").is_none(), "not in the workspace's own list");
        assert!(snap.grant_terms(ws2, "mdl_c").is_none(), "a workspace cannot grant what its organisation lacks");
    }

    #[test]
    fn templates_resolve_their_model_and_use_the_current_version() {
        let mut rows = base_rows();
        rows.push(model_row("mdl_a", "anthropic/claude-haiku-4-5", json!({})));
        let version = |n: u32, max: u32, model: &str| json!({"version": n, "spec": {"model": model, "max_output_tokens": max}, "created_at": "2026-10-01T00:00:00Z"});
        rows.push(row(
            "template",
            "tpl_1",
            Some("ws_1"),
            json!({"name": "planner", "current_version": 2, "versions": [
                version(1, 100, "anthropic/claude-haiku-4-5"),
                version(2, 400, "mdl_a"),
                version(3, 900, "anthropic/claude-haiku-4-5"),
            ]}),
        ));
        rows.push(row(
            "template",
            "tpl_2",
            Some("ws_1"),
            json!({"name": "orphan", "current_version": 1, "versions": [version(1, 1, "no/such-model")]}),
        ));
        rows.push(row(
            "template",
            "tpl_3",
            Some("ws_1"),
            json!({"name": "off", "status": "disabled", "current_version": 1, "versions": [version(1, 1, "mdl_a")]}),
        ));
        let snap = build(1, rows, &[kek()]);
        let ws = &snap.workspaces["ws_1"];
        let t = &ws.templates["planner"];
        assert_eq!((t.version, t.spec.max_output_tokens, t.model_id.as_str()), (2, Some(400), "mdl_a"));
        assert!(!ws.templates.contains_key("orphan") && !ws.templates.contains_key("off"));
        assert_eq!(snap.problems.len(), 1);
        assert!(snap.problems[0].contains("no/such-model"));
        assert_eq!(snap.model_by_name("anthropic/claude-haiku-4-5").unwrap().id, "mdl_a");
    }

    #[test]
    fn workspaces_inherit_their_organisations_templates_unless_their_own_hide_them() {
        let mut rows = base_rows();
        rows.push(row("workspace", "ws_2", Some("org_1"), json!({"name": "dev"})));
        rows.push(row("workspace", "ws_4", Some("org_1"), json!({"name": "test"})));
        rows.push(row("organisation", "org_2", None, json!({"name": "other"})));
        rows.push(row("workspace", "ws_3", Some("org_2"), json!({"name": "elsewhere"})));
        rows.push(model_row("mdl_a", "anthropic/claude-haiku-4-5", json!({})));
        let tpl = |max: u32, model: &str, status: &str| {
            json!({"name": "", "status": status, "current_version": 1, "versions": [
                {"version": 1, "spec": {"model": model, "max_output_tokens": max}, "created_at": "2026-10-01T00:00:00Z"}
            ]})
        };
        let named = |name: &str, mut doc: serde_json::Value| {
            doc["name"] = json!(name);
            doc
        };
        rows.push(row("org_template", "otp_1", Some("org_1"), named("planner", tpl(100, "mdl_a", "active"))));
        rows.push(row("org_template", "otp_2", Some("org_1"), named("judge", tpl(200, "mdl_a", "active"))));
        rows.push(row("org_template", "otp_3", Some("org_1"), named("broken", tpl(1, "no/such-model", "active"))));
        rows.push(row("org_template", "otp_4", Some("org_1"), named("paused", tpl(1, "mdl_a", "disabled"))));
        // ws_1 has a planner of its own, ws_2 a disabled judge of its own.
        rows.push(row("template", "tpl_1", Some("ws_1"), named("planner", tpl(400, "mdl_a", "active"))));
        rows.push(row("template", "tpl_2", Some("ws_2"), named("judge", tpl(1, "mdl_a", "disabled"))));
        rows.push(row("template", "tpl_3", Some("ws_4"), named("planner", tpl(1, "gone/model", "active"))));
        let snap = build(1, rows, &[kek()]);

        let ws1 = &snap.workspaces["ws_1"];
        let (planner, judge) = (&ws1.templates["planner"], &ws1.templates["judge"]);
        assert_eq!(
            (planner.id.as_str(), planner.inherited, planner.spec.max_output_tokens),
            ("tpl_1", false, Some(400))
        );
        assert_eq!((judge.id.as_str(), judge.inherited, judge.model_id.as_str()), ("otp_2", true, "mdl_a"));
        assert!(!ws1.templates.contains_key("broken") && !ws1.templates.contains_key("paused"));

        let ws2 = &snap.workspaces["ws_2"];
        assert_eq!(ws2.templates["planner"].id, "otp_1");
        assert!(!ws2.templates.contains_key("judge"), "a disabled template of its own still hides the organisation's");
        assert!(!snap.workspaces["ws_4"].templates.contains_key("planner"), "so does one whose model is gone");
        assert!(snap.workspaces["ws_3"].templates.is_empty(), "another organisation's templates are not inherited");
        // Workspaces are built in no particular order; each problem is reported once.
        let mut problems = snap.problems.clone();
        problems.sort();
        assert_eq!(
            problems,
            [
                "template broken names the unknown model no/such-model",
                "template planner names the unknown model gone/model"
            ]
        );
    }

    #[test]
    fn limits_of_the_workspace_and_its_organisation_both_apply() {
        let mut rows = base_rows();
        let limit = |name: &str, subject: &str, status: &str| json!({"name": name, "subject": subject, "metric": "tokens", "window": "day", "amount": 100.0, "status": status});
        rows.push(row("org_limit", "olm_1", Some("org_1"), limit("org-cap", "organisation", "active")));
        rows.push(row("limit", "lim_1", Some("ws_1"), limit("per-user", "end_user", "active")));
        rows.push(row("limit", "lim_2", Some("ws_1"), limit("paused", "workspace", "disabled")));
        rows.push(row(
            "end_user_override",
            "euo_1",
            Some("ws_1"),
            json!({"limit_id": "lim_1", "end_user": "u1", "exempt": true}),
        ));
        let snap = build(1, rows, &[kek()]);
        assert!(snap.problems.is_empty(), "{:?}", snap.problems);
        let ws = &snap.workspaces["ws_1"];
        let names: Vec<&str> = ws.limits.iter().map(|l| l.spec.name.as_str()).collect();
        assert_eq!(names, ["per-user", "org-cap"], "disabled limits are left out");
        assert_eq!(ws.limits[1].owner_id, "org_1");
        assert!(ws.overrides[&("lim_1".to_owned(), "u1".to_owned())].exempt);
    }

    #[test]
    fn the_price_in_effect_is_the_newest_active_version_already_valid() {
        let mut rows = base_rows();
        let price = |v: u32, status: &str, from: &str, input: f64| {
            row(
                "price",
                &format!("prc_{v}"),
                Some("mdl_a"),
                json!({"model_id": "mdl_a", "version": v, "currency": "USD", "input": input, "output": 10.0,
                       "effective_from": from, "status": status}),
            )
        };
        rows.push(price(1, "superseded", "2026-01-01T00:00:00Z", 3.0));
        rows.push(price(2, "active", "2026-06-01T00:00:00Z", 2.0));
        rows.push(price(3, "proposed", "2026-09-01T00:00:00Z", 9.0));
        rows.push(price(4, "active", "2027-01-01T00:00:00Z", 1.0));
        let snap = build(1, rows, &[kek()]);
        let at = |s: &str| s.parse::<jiff::Timestamp>().unwrap();
        assert_eq!(snap.price_at("mdl_a", at("2026-10-04T00:00:00Z")).unwrap().version, 2);
        assert_eq!(snap.price_at("mdl_a", at("2027-02-01T00:00:00Z")).unwrap().version, 4);
        assert!(snap.price_at("mdl_a", at("2026-03-01T00:00:00Z")).is_none(), "the superseded version is not used");
        assert!(snap.price_at("mdl_x", at("2026-10-04T00:00:00Z")).is_none());
    }
}
