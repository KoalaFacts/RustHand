//! OpenAI's sign-in endpoints as far as they are used: token (code exchange and refresh), OIDC discovery,
//! revocation, and the plan's model list. Records every form it receives.

use super::server::Server;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rusthand_runtime::util::{now, write_json};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type Form = BTreeMap<String, String>;

pub struct State {
    pub scope: String,
    pub forms: Vec<Form>,
    pub revoked: Vec<Form>,
    /// Set by the test from the authorize URL.
    pub nonce: String,
    pub client_id: String,
    /// E.g. "invalid_grant" to make refreshes fail terminally.
    pub refresh_error: Option<String>,
    pub issued: u32,
    /// Retire each refresh token when it is accepted; reuse then answers refresh_token_reused, as the real one does.
    pub rotate: bool,
    /// How long a refresh takes to answer, as over a slow network.
    pub delay: Duration,
    valid_refresh: String,
}

pub struct FakeAuth {
    pub server: Server,
    state: Arc<Mutex<State>>,
}

pub fn fake_jwt(claims: &Value) -> String {
    let enc = |v: &Value| URL_SAFE_NO_PAD.encode(v.to_string());
    format!("{}.{}.sig", enc(&json!({"alg": "none"})), enc(claims))
}

impl FakeAuth {
    pub fn new() -> FakeAuth {
        let state = Arc::new(Mutex::new(State {
            scope: "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct".into(),
            forms: Vec::new(),
            revoked: Vec::new(),
            nonce: String::new(),
            client_id: "oaiapp_test".into(),
            refresh_error: None,
            issued: 0,
            rotate: false,
            delay: Duration::ZERO,
            valid_refresh: "refresh-0".into(), // what signed_in_store writes
        }));
        let shared = state.clone();
        let server = Server::start(move |_, request, conn| {
            let url = format!("http://{}", request.header("Host").unwrap());
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/.well-known/openid-configuration") => {
                    return conn.json(200, &json!({"revocation_endpoint": url + "/oauth/revoke"}));
                }
                ("GET", "/v1/models") => {
                    return conn.json(
                        200,
                        &json!({"models": [
                            {"slug": "gpt-6.1-sol", "display_name": "GPT-6.1 Sol", "visibility": "list"},
                            {"slug": "internal-x", "display_name": "X", "visibility": "hide"}]}),
                    );
                }
                ("GET", "/v1-key/models") => {
                    return conn.json(200, &json!({"data": [{"id": "gpt-x"}, {"object": "model"}]}));
                }
                ("GET", _) => return conn.json(404, &json!({"error": "not found"})),
                _ => {}
            }
            let form: Form = request.form().into_iter().collect();
            let mut s = shared.lock().unwrap();
            if request.path == "/oauth/revoke" {
                s.revoked.push(form);
                return conn.respond(200, "text/plain", b"", &[]);
            }
            let refresh = form.get("grant_type").is_some_and(|g| g == "refresh_token");
            let reused = s.rotate && form.get("refresh_token") != Some(&s.valid_refresh);
            s.forms.push(form);
            if refresh && (s.refresh_error.is_some() || reused) {
                let error = s.refresh_error.clone().unwrap_or("refresh_token_reused".into());
                return conn.json(400, &json!({ "error": error }));
            }
            s.issued += 1;
            s.valid_refresh = format!("refresh-{}", s.issued); // retired before the answer leaves the server
            let claims = json!({"iss": url, "aud": s.client_id, "sub": "user-1", "email": "dev@example.com",
                "nonce": s.nonce, "exp": now() + 3600.0});
            let answer = json!({"access_token": format!("access-{}", s.issued), "refresh_token": s.valid_refresh,
                "id_token": fake_jwt(&claims), "token_type": "Bearer", "expires_in": 3600, "scope": s.scope});
            let delay = s.delay;
            drop(s);
            if refresh {
                std::thread::sleep(delay);
            }
            conn.json(200, &answer);
        });
        FakeAuth { server, state }
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

/// Write an auth.json for an already signed-in account.
pub fn signed_in_store(home: &Path, expires_in: f64) -> PathBuf {
    std::fs::create_dir_all(home).unwrap();
    let path = home.join("auth.json");
    let record = json!({"subject": "user-1", "email": "dev@example.com", "client_id": "oaiapp_test",
        "access_token": "access-0", "refresh_token": "refresh-0", "expires_at": now() + expires_in,
        "plan_usage": true, "scopes": ["chatgpt.tokens.use.direct"]});
    write_json(&path, &json!({"active": "user-1", "accounts": {"user-1": record}})).unwrap();
    path
}
