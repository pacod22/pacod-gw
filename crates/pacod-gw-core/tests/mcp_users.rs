//! Whom a tool call is made for (runbook section 21.8): an application sends the token of the
//! person it acts for, and a tool server that is told gets a statement of the gateway's.

mod common;
#[path = "common/id.rs"]
mod id;

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use common::{Fixture, IngestSink, TestGw, TestNode};
use id::Id;
use pacod_gw_core::bootstrap::AuthMode;
use pacod_gw_testkit::mcp::{Era, MockToolServer, SeenRequest};
use ring::digest;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::{Value, json};

const MODERN: &str = "2026-07-28";
const CREDENTIAL: &str = "tok-of-the-tool-server";

/// A gateway with pacod-id, the mock as a tool server that is told whom calls are made for, and
/// a key that may say so.
struct Setup {
    id: Id,
    gw: TestGw,
    fx: Fixture,
    mock: MockToolServer,
    sink: IngestSink,
    /// The tool server's path in the API.
    server: String,
    key: String,
}

async fn setup(era: Era) -> Setup {
    let id = Id::start().await;
    let sink = IngestSink::start().await;
    let mut gw = id::gateway(&id, |b| b.analytics_url = Some(sink.url.clone())).await;
    id.wait_for_gw_catalog().await;
    let ada = id.account("ada@example.com").await;
    id.bind(&ada, "gw.platform_admin", pacod_id_authz::ScopeRef::platform()).await;
    gw.token = token(&id, "ada@example.com").await;
    within("ada's role reaches the gateway", async || gw.api("GET", "/users", None).await.0 == 200).await;

    let fx = gw.fixture("openai", "http://127.0.0.1:9/v1").await;
    let mock = MockToolServer::spawn(era).await;
    mock.require("authorization", &format!("Bearer {CREDENTIAL}"));
    let server = gw
        .create(
            &format!("/orgs/{}/tool-servers", fx.org),
            json!({ "name": "mock", "url": mock.url(), "identify_users": true }),
        )
        .await;
    let server = format!("/orgs/{}/tool-servers/{}", fx.org, server.id);
    gw.api("POST", &format!("{server}/credentials"), Some(json!({ "secret": CREDENTIAL }))).await;
    let (_, view) = gw.api("POST", &format!("{server}/probe"), None).await;
    let echo = view["tools"].as_array().unwrap().iter().find(|t| t["tool"] == "echo").unwrap();
    let approved = json!({ "hash": echo["seen"]["hash"] });
    assert_eq!(gw.api("POST", &format!("{server}/tools/echo/approve"), Some(approved)).await.0, 200);
    gw.create(
        &format!("/orgs/{}/workspaces/{}/tool-bundles", fx.org, fx.ws),
        json!({ "name": "main", "allow": ["mcp:mock/*"] }),
    )
    .await;
    let key =
        gw.key(&fx, json!({ "name": "app", "tool_bundles": ["main"], "user_token_audiences": ["pacod-gw"] })).await;
    Setup { id, gw, fx, mock, sink, server, key }
}

impl Setup {
    async fn stop(self) {
        self.gw.app.shutdown().await;
        self.id.running.stop().await;
    }
}

async fn within(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..100 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("not within five seconds: {what}");
}

async fn token(id: &Id, email: &str) -> String {
    id.sign_in(email).await["access_token"].as_str().expect("an access token").to_owned()
}

/// Calls the tool `echo` at the data plane `data`, in the revision `era`, with these user tokens.
async fn echo(data: &str, era: Era, key: &str, tokens: &[&str], text: &str) -> (u16, Value) {
    let mut params = json!({ "name": "mock__echo", "arguments": { "text": text } });
    let mut r = reqwest::Client::new().post(format!("{data}/mcp")).bearer_auth(key);
    if era == Era::Modern {
        params["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": MODERN });
        r = r
            .header("mcp-protocol-version", MODERN)
            .header("mcp-method", "tools/call")
            .header("mcp-name", "mock__echo");
    }
    for token in tokens {
        r = r.header("x-gw-user-token", *token);
    }
    let body = json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": params });
    let resp = r.json(&body).send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or_default())
}

fn part(token: &str, n: usize) -> Value {
    serde_json::from_slice(&B64.decode(token.split('.').nth(n).unwrap()).unwrap()).unwrap()
}

/// What the statement a tool server got says, checked as a tool server would: the signature
/// against the keys the gateway serves.
async fn said(data: &str, request: &SeenRequest) -> Value {
    let statement = request.headers.get("x-gw-user-statement").expect("a statement").to_str().unwrap();
    let keys: Value = reqwest::get(format!("{data}/.well-known/jwks.json")).await.unwrap().json().await.unwrap();
    let header = part(statement, 0);
    assert_eq!((header["alg"].as_str(), header["typ"].as_str()), (Some("EdDSA"), Some("pacod-gw-user+jwt")));
    let key = keys["keys"].as_array().unwrap().iter().find(|k| k["kid"] == header["kid"]).expect("a known key");
    let (signed, signature) = statement.rsplit_once('.').unwrap();
    UnparsedPublicKey::new(&ED25519, B64.decode(key["x"].as_str().unwrap()).unwrap())
        .verify(signed.as_bytes(), &B64.decode(signature).unwrap())
        .expect("the gateway's signature");
    part(statement, 1)
}

#[tokio::test]
async fn a_tool_server_that_is_told_learns_whom_a_call_is_made_for() {
    for upstream in [Era::Modern, Era::Legacy] {
        let s = setup(upstream).await;
        let bob = s.id.account("bob@example.com").await;
        let bob_t = token(&s.id, "bob@example.com").await;
        for (n, caller) in [Era::Modern, Era::Legacy].into_iter().enumerate() {
            let (st, v) = echo(&s.gw.data, caller, &s.key, &[&bob_t], "hi").await;
            assert_eq!((st, v["result"]["content"][0]["text"].as_str()), (200, Some("hi")), "{v}");
            let seen = s.mock.calls();
            assert_eq!(seen.len(), n + 1);
            let claims = said(&s.gw.data, &seen[n]).await;
            assert_eq!(claims["sub"], json!(bob));
            assert_eq!((claims["iss"].as_str(), claims["aud"].as_str()), (Some("pacod-gw"), Some(&*s.mock.url())));
            assert_eq!(claims["organisation"], json!(s.fx.org));
            assert_eq!(claims["workspace"], json!(s.fx.ws));
            assert_eq!(claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(), 60);
            let credential = B64.encode(digest::digest(&digest::SHA256, CREDENTIAL.as_bytes()).as_ref());
            assert_eq!(claims["ath"], json!(credential), "good with this credential alone");
            let mut known: Vec<&str> = claims.as_object().unwrap().keys().map(String::as_str).collect();
            known.sort_unstable();
            assert_eq!(
                known,
                ["ath", "aud", "exp", "iat", "iss", "jti", "organisation", "sub", "workspace"],
                "no name and no address: {claims}"
            );
        }
        // The person's own token goes no further than the gateway, and a statement goes with a
        // call alone: not where the gateway asks who the server is, or what it offers.
        for request in s.mock.requests() {
            assert!(!format!("{request:?}").contains(&bob_t), "{request:?}");
            let is_call = request.body["method"] == "tools/call";
            assert_eq!(request.headers.contains_key("x-gw-user-statement"), is_call, "{request:?}");
        }
        for record in s.sink.wait_tool_calls(2).await {
            assert_eq!(record.user_id, bob, "the record says whom it was for");
        }
        s.stop().await;
    }
}

#[tokio::test]
async fn nobody_is_named_unasked() {
    let s = setup(Era::Modern).await;
    s.id.account("bob@example.com").await;
    let bob_t = token(&s.id, "bob@example.com").await;
    // A call without a token is made for nobody, as ever.
    assert_eq!(echo(&s.gw.data, Era::Modern, &s.key, &[], "hi").await.0, 200);
    // A server that is not told learns nothing.
    let (_, mut server) = s.gw.api("GET", &s.server, None).await;
    server["identify_users"] = json!(false);
    assert_eq!(s.gw.api("PUT", &s.server, Some(server)).await.0, 200);
    assert_eq!(echo(&s.gw.data, Era::Modern, &s.key, &[&bob_t], "hi").await.0, 200);
    let seen = s.mock.calls();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|r| !r.headers.contains_key("x-gw-user-statement")));
    s.stop().await;
}

/// An access token as pacod-id would make it, with some of its claims changed.
fn minted(id: &Id, like: &str, change: Value) -> String {
    let mut claims = part(like, 1);
    claims.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
    pacod_id::oidc::sign(&id.running.state, pacod_id_jose::Alg::RS256, "at+jwt", &claims).expect("signed")
}

#[tokio::test]
async fn a_call_with_a_token_that_is_no_good_is_refused() {
    let s = setup(Era::Modern).await;
    s.id.account("bob@example.com").await;
    let bob_t = token(&s.id, "bob@example.com").await;
    let now = jiff::Timestamp::now().as_second();
    let expired = minted(&s.id, &bob_t, json!({ "exp": now - 40 }));
    let elsewhere = minted(&s.id, &bob_t, json!({ "aud": "pacod-api" }));
    let service = minted(&s.id, &bob_t, json!({ "pid_kind": "service" }));
    let no_session = minted(&s.id, &bob_t, json!({ "sid": null }));
    let other_issuer = minted(&s.id, &bob_t, json!({ "iss": "http://127.0.0.1:1" }));
    let id_token = s.id.sign_in("bob@example.com").await["id_token"].as_str().unwrap().to_owned();
    // Somebody else's claims under bob's signature.
    let mut parts: Vec<&str> = bob_t.split('.').collect();
    let mut claims = part(&bob_t, 1);
    claims["sub"] = json!("usr_somebody_else");
    let forged = B64.encode(claims.to_string());
    parts[1] = &forged;
    let forged = parts.join(".");

    for (what, tokens, status, kind) in [
        ("expired", vec![expired.as_str()], 401, "user_token_expired"),
        ("for another product", vec![&elsewhere], 401, "user_token_invalid"),
        ("a service account's", vec![&service], 401, "user_token_invalid"),
        ("without a session", vec![&no_session], 401, "user_token_invalid"),
        ("another issuer's", vec![&other_issuer], 401, "user_token_invalid"),
        ("not an access token", vec![&id_token], 401, "user_token_invalid"),
        ("forged", vec![&forged], 401, "user_token_invalid"),
        ("not a token", vec!["nonsense"], 401, "user_token_invalid"),
        ("the gateway's own key", vec![&s.key], 401, "user_token_invalid"),
        ("empty", vec![""], 401, "user_token_invalid"),
        ("two of them", vec![&bob_t, &bob_t], 401, "user_token_invalid"),
    ] {
        for era in [Era::Modern, Era::Legacy] {
            let (st, v) = echo(&s.gw.data, era, &s.key, &tokens, "hi").await;
            assert_eq!((st, v["error"]["type"].as_str()), (status, Some(kind)), "{what}: {v}");
            assert!(tokens.iter().all(|t| t.is_empty() || !v.to_string().contains(*t)), "{what}: {v}");
        }
    }
    // The key's setting decides, whatever the token.
    let plain = s.gw.key(&s.fx, json!({ "name": "plain", "tool_bundles": ["main"] })).await;
    let (st, v) = echo(&s.gw.data, Era::Modern, &plain, &[&bob_t], "hi").await;
    assert_eq!((st, v["error"]["type"].as_str()), (403, Some("not_allowed")), "{v}");
    let other = json!({ "name": "other", "tool_bundles": ["main"], "user_token_audiences": ["pacod-api", "pacod-x"] });
    let other = s.gw.key(&s.fx, other).await;
    let (st, v) = echo(&s.gw.data, Era::Modern, &other, &[&bob_t], "hi").await;
    assert_eq!((st, v["error"]["type"].as_str()), (401, Some("user_token_invalid")), "{v}");
    assert_eq!(s.mock.calls().len(), 0, "none of them reached the server");
    // One that may send several kinds sends either.
    assert_eq!(echo(&s.gw.data, Era::Modern, &other, &[&elsewhere], "hi").await.0, 200);
    s.stop().await;
}

#[tokio::test]
async fn signing_out_counts_at_once() {
    let s = setup(Era::Modern).await;
    let eve = s.id.account("eve@example.com").await;
    s.id.account("bob@example.com").await;
    let (eve_t, bob_t) = (token(&s.id, "eve@example.com").await, token(&s.id, "bob@example.com").await);
    for t in [&eve_t, &bob_t] {
        assert_eq!(echo(&s.gw.data, Era::Modern, &s.key, &[t], "hi").await.0, 200);
    }
    // Bob signs out at the gateway's console, which ends the session at pacod-id.
    assert_eq!(s.gw.api_as(&bob_t, "DELETE", "/session", None).await.0, 204);
    // Eve's account is disabled.
    let st = &s.id.running.state;
    let mut tx = st.store.begin().await.unwrap();
    pacod_id::store::authz::lock_head(&mut tx).await.unwrap();
    pacod_id::store::accounts::account_set_status(&mut tx, &eve, "disabled").await.unwrap();
    pacod_id::store::changes::record(&mut tx, "principal.disabled", None, Some(&eve), json!({ "sub": eve }))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for t in [&eve_t, &bob_t] {
        within("refused", async || {
            let (st, v) = echo(&s.gw.data, Era::Modern, &s.key, &[t], "hi").await;
            st == 401 && v["error"]["type"] == "user_token_invalid"
        })
        .await;
    }
    s.stop().await;
}

/// Calls of one workspace share a connection to a tool server, and in the earlier revision a
/// session: what names a person must not be shared with it.
#[tokio::test]
async fn people_who_call_at_the_same_time_are_never_mixed_up() {
    for upstream in [Era::Modern, Era::Legacy] {
        let s = setup(upstream).await;
        let mut people = Vec::new();
        for name in ["bob", "cid", "dan", "eve"] {
            let email = format!("{name}@example.com");
            let sub = s.id.account(&email).await;
            people.push((sub, Some(token(&s.id, &email).await)));
        }
        people.push(("nobody".into(), None));
        let mut calls = tokio::task::JoinSet::new();
        for n in 0..100 {
            let (sub, token) = people[n % people.len()].clone();
            let (data, key) = (s.gw.data.clone(), s.key.clone());
            let era = if n / people.len() % 2 == 0 { Era::Modern } else { Era::Legacy };
            calls.spawn(async move {
                let tokens: Vec<&str> = token.iter().map(String::as_str).collect();
                let (st, v) = echo(&data, era, &key, &tokens, &sub).await;
                assert_eq!((st, v["result"]["content"][0]["text"].as_str()), (200, Some(&*sub)), "{v}");
            });
        }
        calls.join_all().await;
        let seen = s.mock.calls();
        assert_eq!(seen.len(), 100);
        for request in &seen {
            let whom = request.body["params"]["arguments"]["text"].as_str().unwrap();
            if whom == "nobody" {
                assert!(!request.headers.contains_key("x-gw-user-statement"));
            } else {
                assert_eq!(said(&s.gw.data, request).await["sub"], whom);
            }
        }
        s.stop().await;
    }
}

#[tokio::test]
async fn an_instance_of_the_data_plane_alone_checks_tokens_too() {
    let s = setup(Era::Modern).await;
    let bob = s.id.account("bob@example.com").await;
    let bob_t = token(&s.id, "bob@example.com").await;
    let settings = s.id.settings();
    let node = TestNode::start(&s.gw.database_url, |b| b.auth = AuthMode::Oidc(settings.clone())).await;
    within("the node has pacod-id's feed", async || {
        echo(&node.data, Era::Modern, &s.key, &[&bob_t], "hi").await.0 == 200
    })
    .await;
    assert_eq!(said(&s.gw.data, s.mock.calls().last().unwrap()).await["sub"], json!(bob), "the same key signs");

    // Without the means to check a token it refuses it, and never passes it over.
    let mut blind = settings.clone();
    blind.client_secret.clear();
    let node = TestNode::start(&s.gw.database_url, |b| b.auth = AuthMode::Oidc(blind)).await;
    let (st, v) = echo(&node.data, Era::Modern, &s.key, &[&bob_t], "hi").await;
    assert_eq!((st, v["error"]["type"].as_str()), (501, Some("not_available")), "{v}");
    assert_eq!(echo(&node.data, Era::Modern, &s.key, &[], "hi").await.0, 200);
    assert_eq!(reqwest::get(format!("{}/.well-known/jwks.json", node.data)).await.unwrap().status(), 404);

    // Nor with an old copy of who has signed out.
    let mut stale = settings;
    stale.max_staleness_seconds = 0;
    let node = TestNode::start(&s.gw.database_url, |b| b.auth = AuthMode::Oidc(stale)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = s.mock.calls().len();
    let (st, v) = echo(&node.data, Era::Modern, &s.key, &[&bob_t], "hi").await;
    assert_eq!((st, v["error"]["type"].as_str()), (503, Some("identity_unavailable")), "{v}");
    assert_eq!(s.mock.calls().len(), before);
    s.stop().await;
}

#[tokio::test]
async fn the_settings() {
    let s = setup(Era::Modern).await;
    let keys = format!("/orgs/{}/workspaces/{}/keys", s.fx.org, s.fx.ws);
    for wrong in [json!([""]), json!(["two words"]), json!(["a", "b", "c", "d", "e"])] {
        let body = json!({ "name": "wrong", "user_token_audiences": wrong });
        assert_eq!(s.gw.api("POST", &keys, Some(body)).await.0, 422, "{wrong}");
    }
    // A key keeps its audiences, and loses them when it is saved without.
    let made = s.gw.create(&keys, json!({ "name": "one", "user_token_audiences": ["pacod-api"] })).await;
    let path = format!("{keys}/{}", made.id);
    let (_, key) = s.gw.api("GET", &path, None).await;
    assert_eq!(key["user_token_audiences"], json!(["pacod-api"]));
    let (st, key) = s.gw.api("PUT", &path, Some(json!({ "name": "one", "version": key["version"] }))).await;
    assert_eq!((st, &key["user_token_audiences"]), (200, &json!([])));
    // A credential cannot be sent as a statement.
    let servers = format!("/orgs/{}/tool-servers", s.fx.org);
    let body = json!({ "name": "other", "url": s.mock.url(), "auth": { "header": "X-GW-User-Statement" } });
    assert_eq!(s.gw.api("POST", &servers, Some(body)).await.0, 422);
    s.stop().await;
}
