//! Whom a call is made for (catalogue MCP-06; runbook section 21.8).
//!
//! A tool server is called with the organisation's credential and cannot tell the people behind
//! the calls apart. Where it must, an application that signs people in with pacod-id sends the
//! person's access token with a tool call, in `x-gw-user-token`, beside its own key. The gateway
//!
//! 1. takes it from keys alone that may send one, for the audiences their setting
//!    `user_token_audiences` names, and refuses the call otherwise;
//! 2. checks it: pacod-id's signature, issuer, audience and time, that it is a person's, that
//!    the session it belongs to has not ended, and that the account is not disabled;
//! 3. tells the tool server who it is, when the server's setting `identify_users` is on, in a
//!    statement of its own in `x-gw-user-statement`.
//!
//! The person's token goes no further than the gateway. The statement is good for a minute, at
//! the tool server it names, with the credential it was sent with: a server that passes it on,
//! or an organisation that gives its own credential to another server, gains nothing. Without a
//! token a call is made as ever, for nobody.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderName};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use pacod_id_client::{AuthzCache, IdClient, IdConfig, Verifier, VerifyError};
use parking_lot::Mutex;
use ring::digest;
use serde_json::{Value, json};

use crate::bootstrap::IdSettings;
use crate::crypto::envelope::Kek;
use crate::crypto::statement::{Signer, key_set};
use crate::dataplane::errors::GwError;

/// The header an application sends a person's access token in.
pub const TOKEN_HEADER: HeaderName = HeaderName::from_static("x-gw-user-token");
/// The header a tool server gets the gateway's statement in.
pub const STATEMENT_HEADER: HeaderName = HeaderName::from_static("x-gw-user-statement");
/// Who signs a statement.
const ISSUER: &str = "pacod-gw";
/// How long a statement is good for, in seconds.
const GOOD_FOR: i64 = 60;

/// A person, as pacod-id vouched for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    /// Their id at pacod-id (`usr_…`).
    pub sub: String,
}

/// What a statement says besides who it is.
pub struct Said<'a> {
    /// The tool server's address: the only place the statement is good at.
    pub server: &'a str,
    /// The credential the call carries: the only one the statement is good with.
    pub credential: &'a str,
    pub organisation: &'a str,
    pub workspace: &'a str,
    /// The registered agent the call is made as.
    pub agent: Option<&'a str>,
}

/// Checks people's tokens and makes the statements. One per process that serves the data plane
/// with pacod-id.
pub struct People {
    settings: IdSettings,
    cache: Arc<AuthzCache>,
    /// A verifier checks one audience: one for each a key names.
    verifiers: Mutex<HashMap<String, Verifier>>,
    signer: Signer,
    keys: Value,
}

impl People {
    /// `None` without a key-encryption key, which the statements are signed with.
    pub fn new(settings: IdSettings, cache: Arc<AuthzCache>, keks: &[Kek]) -> Option<Arc<Self>> {
        let signer = Signer::new(keks.first()?);
        Some(Arc::new(Self { settings, cache, verifiers: Mutex::default(), signer, keys: key_set(keks) }))
    }

    /// The public keys of the statements (`/.well-known/jwks.json`).
    pub fn keys(&self) -> &Value {
        &self.keys
    }

    fn verifier(&self, audience: &str) -> Verifier {
        let mut all = self.verifiers.lock();
        if let Some(v) = all.get(audience) {
            return v.clone();
        }
        let verifier = Verifier::new(IdClient::new(IdConfig {
            issuers: self.settings.issuers.clone(),
            internal_url: self.settings.internal_url.clone(),
            client_id: self.settings.client_id.clone(),
            client_secret: self.settings.client_secret.clone(),
            product: "gw".into(),
            audience: audience.to_owned(),
        }));
        all.insert(audience.to_owned(), verifier.clone());
        verifier
    }

    /// Whether the copy of pacod-id's sessions and accounts is recent enough to trust.
    fn fresh(&self) -> bool {
        let max = Duration::from_secs(self.settings.max_staleness_seconds);
        self.cache.is_ready() && self.cache.feed_age().is_some_and(|age| age <= max)
    }

    /// The person whose access token this is, when it is for one of `audiences`.
    pub async fn verify(&self, token: &str, audiences: &[String]) -> Result<Person, GwError> {
        let mut why = "it is for no audience this key may send".to_owned();
        for audience in audiences {
            let claims = match self.verifier(audience).verify(token).await {
                Ok(claims) => claims,
                Err(VerifyError::Expired) => return Err(GwError::user_token_expired()),
                Err(VerifyError::Unavailable(e)) => {
                    tracing::warn!(error = %e, "a user token could not be checked");
                    return Err(GwError::identity_unavailable());
                }
                // It may be for the next one.
                Err(VerifyError::Invalid(e)) => {
                    why = e;
                    continue;
                }
            };
            let Some(sid) = claims.sid.as_deref().filter(|_| claims.kind == "user") else {
                why = "it is not a person's".into();
                break;
            };
            // Signing out must count now, not once the token expires: without a recent copy of
            // what ended, nobody can tell.
            if !self.fresh() {
                return Err(GwError::identity_unavailable());
            }
            if self.cache.sid_revoked(sid) || self.cache.is_disabled(&claims.sub) {
                why = "the session has ended, or the account is disabled".into();
                break;
            }
            return Ok(Person { sub: claims.sub });
        }
        tracing::info!(%why, "a user token was refused");
        Err(GwError::user_token_invalid())
    }

    /// The statement for one call.
    pub fn statement(&self, person: &Person, said: &Said<'_>) -> String {
        let now = jiff::Timestamp::now().as_second();
        let credential = digest::digest(&digest::SHA256, said.credential.as_bytes());
        let mut claims = json!({
            "iss": ISSUER,
            "aud": said.server,
            "sub": person.sub,
            "iat": now,
            "exp": now + GOOD_FOR,
            "jti": uuid::Uuid::new_v4().to_string(),
            // The hash of the credential, named as RFC 9449 names an access token's.
            "ath": B64.encode(credential.as_ref()),
            "organisation": said.organisation,
            "workspace": said.workspace,
        });
        if let Some(agent) = said.agent {
            claims["agent"] = json!(agent);
        }
        self.signer.sign(&claims)
    }
}

/// The person a request is made for: the one whose token it carries. `None` without a token.
/// `audiences`: those the request's key may send tokens for.
pub async fn of_request(
    people: Option<&People>,
    headers: &HeaderMap,
    audiences: &[String],
) -> Result<Option<Person>, GwError> {
    let mut sent = headers.get_all(TOKEN_HEADER).iter();
    let token = match (sent.next(), sent.next()) {
        (None, _) => return Ok(None),
        (Some(one), None) => one.to_str().map(str::trim).unwrap_or_default(),
        (Some(_), Some(_)) => "",
    };
    if audiences.is_empty() {
        return Err(GwError::not_allowed(
            "this key may not say whom a call is made for: its setting user_token_audiences is empty",
        ));
    }
    let Some(people) = people else {
        return Err(GwError::not_implemented(
            "not_available",
            "this gateway has no pacod-id to check a user token with",
        ));
    };
    people.verify(token, audiences).await.map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_token_is_taken_from_keys_that_may_send_one() {
        let mut headers = HeaderMap::new();
        assert_eq!(of_request(None, &headers, &[]).await.unwrap(), None);
        headers.insert(TOKEN_HEADER, "x".parse().unwrap());
        let refused = of_request(None, &headers, &[]).await.unwrap_err();
        assert_eq!((refused.status.as_u16(), refused.kind), (403, "not_allowed"));
        let refused = of_request(None, &headers, &["pacod-api".into()]).await.unwrap_err();
        assert_eq!(refused.status.as_u16(), 501, "a gateway without pacod-id does not pass it over");
    }
}
