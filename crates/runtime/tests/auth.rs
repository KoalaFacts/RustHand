//! Sign in with ChatGPT against a fake OpenAI auth server; the browser is simulated by following the redirect. And
//! the Google sign-in, against a fake token service.

mod common;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use common::auth::{signed_in_store, FakeAuth};
use common::server::{unquote, Server};
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use rsa::Pkcs1v15Sign;
use rusthand_runtime::auth::{self, AuthError, Listed, LoginOptions, Store};
use rusthand_runtime::google::SignIn;
use rusthand_runtime::http;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(20);

fn store(home: &Path, fake: &FakeAuth) -> Store {
    Store { auth_base: fake.server.url.clone(), ..Store::new(home) }
}

fn query(url: &str) -> BTreeMap<String, String> {
    let (_, query) = url.split_once('?').unwrap();
    query.split('&').map(|p| p.split_once('=').unwrap()).map(|(k, v)| (unquote(k), unquote(v))).collect()
}

/// Plays the user's browser: lands on the redirect URI. Returns the page's status.
fn browse(fake: &FakeAuth, url: &str, client_id: Option<&str>, state: Option<&str>) -> u16 {
    let q = query(url);
    fake.state().nonce = q["nonce"].clone();
    let mut params = vec![("code", "code-1"), ("state", state.unwrap_or(&q["state"]))];
    params.extend(client_id.map(|id| ("client_id", id)));
    let page = format!("{}?{}", q["redirect_uri"], auth::urlencode(&params));
    http::get(&page, vec![], LIMIT).unwrap().status
}

fn sign_in(store: &Store, open_browser: &dyn Fn(&str)) -> Result<(Value, bool), AuthError> {
    auth::login(store, &LoginOptions { port: 0, open_browser, notify: &|_| {}, timeout: LIMIT, new_account: false })
}

#[test]
fn first_sign_in_registers_and_stores_credentials_privately() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    let store = store(&dir.path().join("home"), &fake);
    let seen = RefCell::new(String::new());
    let (account, first) = sign_in(&store, &|url| {
        *seen.borrow_mut() = url.to_string();
        assert_eq!(browse(&fake, url, Some("oaiapp_test"), None), 200);
    })
    .unwrap();
    assert!(first && store.has_login());
    assert_eq!((&account["client_id"], &account["email"]), (&json!("oaiapp_test"), &json!("dev@example.com")));
    assert_eq!(account["plan_usage"], true);
    let url = seen.borrow().clone();
    assert!(url.starts_with(&format!("{}/api/accounts/authorize?", fake.server.url)));
    let seen = query(&url);
    assert_eq!((seen["client_id"].as_str(), seen["agent_name_hint"].as_str()), ("dynamic_agent_client", "RustHand"));
    assert!(seen["ext_agent_host_id"].starts_with("urn:uuid:"));
    assert_eq!(seen["ext_agent_host_id"], store.host_id().unwrap());
    let scopes = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
    assert_eq!((seen["scope"].as_str(), seen["code_challenge_method"].as_str()), (scopes, "S256"));
    assert_eq!(seen["resource"], "https://api.openai.com/v1");
    assert!(seen["redirect_uri"].starts_with("http://127.0.0.1:") && seen["redirect_uri"].ends_with("/auth/callback"));

    let form = fake.state().forms[0].clone();
    assert_eq!((form["grant_type"].as_str(), form["client_id"].as_str()), ("authorization_code", "oaiapp_test"));
    assert_eq!((&form["redirect_uri"], &form["resource"]), (&seen["redirect_uri"], &seen["resource"]));
    let digest = <sha2::Sha256 as sha2::Digest>::digest(form["code_verifier"].as_bytes());
    assert_eq!(URL_SAFE_NO_PAD.encode(digest), seen["code_challenge"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&store.path), mode(&store.root)), (0o600, 0o700));
    }
    let saved = store.load().unwrap();
    assert_eq!(saved["active"], "user-1");
    assert_eq!(saved["accounts"]["user-1"]["refresh_token"], "refresh-1");
}

#[test]
fn wrong_state_is_ignored_and_the_real_callback_still_completes() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    let (account, _) = sign_in(&store(dir.path(), &fake), &|url| {
        assert_eq!(browse(&fake, url, Some("oaiapp_test"), Some("forged")), 400); // sign-in keeps waiting
        assert_eq!(browse(&fake, url, Some("oaiapp_test"), None), 200);
    })
    .unwrap();
    assert_eq!((&account["client_id"], fake.state().forms.len()), (&json!("oaiapp_test"), 1));
}

#[test]
fn registration_without_issued_client_id_is_incomplete() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    let error = sign_in(&store(dir.path(), &fake), &|url| {
        browse(&fake, url, None, None);
    })
    .unwrap_err();
    assert!(error.to_string().contains("registration incomplete"));
    assert!(fake.state().forms.is_empty());
}

#[test]
fn later_sign_in_reuses_the_issued_client_id() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    let store = store(dir.path(), &fake);
    sign_in(&store, &|url| assert_eq!(browse(&fake, url, Some("oaiapp_test"), None), 200)).unwrap();
    assert!(auth::logout(&store).unwrap());
    let seen = RefCell::new(String::new());
    let (account, first) = sign_in(&store, &|url| {
        *seen.borrow_mut() = url.to_string();
        browse(&fake, url, None, None);
    })
    .unwrap();
    assert!(!first && account["client_id"] == "oaiapp_test");
    let seen = query(&seen.borrow());
    assert_eq!((seen["client_id"].as_str(), seen["login_hint"].as_str()), ("oaiapp_test", "dev@example.com"));
    assert!(!seen.contains_key("agent_name_hint"));
    assert_eq!(seen["ext_agent_host_id"], store.host_id().unwrap());
}

#[test]
fn nonce_mismatch_is_rejected() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    let store = store(dir.path(), &fake);
    let error = sign_in(&store, &|url| {
        // the ID token will answer a different sign-in
        browse(&fake, &(url.to_string() + "&nonce=another"), Some("oaiapp_test"), None);
    })
    .unwrap_err();
    assert!(error.to_string().contains("nonce"), "{error}");
    assert_eq!(store.active().unwrap(), None);
}

#[test]
fn grant_without_plan_scope_disables_plan_usage() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    fake.state().scope = "openid profile email offline_access".into();
    let store = store(dir.path(), &fake);
    let (account, _) = sign_in(&store, &|url| assert_eq!(browse(&fake, url, Some("oaiapp_test"), None), 200)).unwrap();
    assert!(account["plan_usage"] == false && !store.has_login());
}

#[test]
fn refresh_rotates_tokens_without_sending_scope() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    signed_in_store(dir.path(), 10.0); // inside the refresh margin
    let store = store(dir.path(), &fake);
    assert_eq!(store.access_token(false).unwrap(), "access-1");
    let form = json!(fake.state().forms[0]);
    assert_eq!(
        form,
        json!({"grant_type": "refresh_token", "client_id": "oaiapp_test", "refresh_token": "refresh-0",
            "resource": "https://api.openai.com/v1"})
    );
    assert_eq!(store.active().unwrap().unwrap()["refresh_token"], "refresh-1");
    assert_eq!(store.access_token(false).unwrap(), "access-1"); // still valid: no second refresh
    assert_eq!(fake.state().forms.len(), 1);
    assert_eq!(store.access_token(true).unwrap(), "access-2");
}

#[test]
fn refreshes_at_the_same_time_use_each_refresh_token_once() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    signed_in_store(dir.path(), 10.0);
    {
        let mut state = fake.state();
        state.rotate = true;
        state.delay = Duration::from_millis(100);
    }
    let store = store(dir.path(), &fake);
    let tokens: Vec<String> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..4).map(|_| s.spawn(|| store.access_token(false).unwrap())).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(tokens, ["access-1"; 4]);
    assert_eq!(fake.state().forms.len(), 1);
}

#[test]
fn terminal_refresh_error_clears_tokens_but_keeps_the_registration() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    signed_in_store(dir.path(), 10.0);
    fake.state().refresh_error = Some("refresh_token_reused".into());
    let store = store(dir.path(), &fake);
    let error = store.access_token(false).unwrap_err();
    assert!(matches!(&error, AuthError::NeedLogin(m) if m.contains("rusthand login")), "{error}");
    let account = store.active().unwrap().unwrap();
    assert!(account.get("refresh_token").is_none() && account.get("access_token").is_none());
    assert_eq!(account["client_id"], "oaiapp_test");
    assert!(matches!(store.access_token(false), Err(AuthError::NeedLogin(_))));
}

#[test]
fn a_refresh_that_may_pass_keeps_the_sign_in() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    signed_in_store(dir.path(), 10.0);
    fake.state().refresh_error = Some("temporarily_unavailable".into());
    let store = store(dir.path(), &fake);
    let error = store.access_token(false).unwrap_err();
    assert_eq!(error, AuthError::Failed("token refresh failed (HTTP 400, temporarily_unavailable)".into()));
    assert!(store.has_login());
}

#[test]
fn logout_revokes_the_refresh_token() {
    let (fake, dir) = (FakeAuth::new(), tempfile::tempdir().unwrap());
    signed_in_store(dir.path(), 3600.0);
    let store = store(dir.path(), &fake);
    let host = store.host_id().unwrap();
    assert!(auth::logout(&store).unwrap());
    let revoked = json!(fake.state().revoked);
    let want = json!([{"token": "refresh-0", "token_type_hint": "refresh_token", "client_id": "oaiapp_test"}]);
    assert_eq!(revoked, want);
    let account = store.active().unwrap().unwrap();
    assert!(account.get("refresh_token").is_none() && account["client_id"] == "oaiapp_test");
    assert_eq!(store.host_id().unwrap(), host);
    assert!(auth::logout(&store).unwrap()); // nothing left to revoke
}

#[test]
fn list_models_shows_only_listed_plan_models_and_reads_api_key_lists() {
    let fake = FakeAuth::new();
    let list = |base: &str| auth::list_models("t", &format!("{}{base}", fake.server.url), LIMIT).unwrap();
    assert_eq!(list("/v1/"), [Listed { slug: "gpt-6.1-sol".into(), name: "GPT-6.1 Sol".into() }]);
    assert_eq!(list("/v1-key"), [Listed { slug: "gpt-x".into(), name: "gpt-x".into() }]);
    assert_eq!(fake.server.requests()[0].header("authorization"), Some("Bearer t"));
}

// ---- Google ------------------------------------------------------------------------------------------------------- //
fn google_service() -> Server {
    Server::start(|k, request, conn| {
        if request.json().is_null() && request.form().iter().any(|(k, v)| k == "refresh_token" && v == "revoked") {
            return conn.json(400, &json!({"error": "invalid_grant"}));
        }
        if request.form().iter().any(|(k, v)| k == "refresh_token" && v == "busy") {
            return conn.json(503, &json!({"error": "busy"}));
        }
        conn.json(200, &json!({"access_token": format!("token-{}", k + 1), "expires_in": 3599}));
    })
}

fn credentials(dir: &Path, content: Value) -> SignIn {
    let file = dir.join("application_default_credentials.json");
    std::fs::write(&file, content.to_string()).unwrap();
    SignIn::new(Some(file))
}

#[test]
fn a_google_token_is_kept_until_it_is_refused() {
    let (google, dir) = (google_service(), tempfile::tempdir().unwrap());
    let user = |refresh: &str| {
        json!({"type": "authorized_user", "client_id": "c", "client_secret": "s", "refresh_token": refresh,
            "token_uri": google.url})
    };
    let mut sign_in = credentials(dir.path(), user("r"));
    assert_eq!(sign_in.token(false).unwrap(), "token-1");
    assert_eq!(sign_in.token(false).unwrap(), "token-1");
    assert_eq!(sign_in.token(true).unwrap(), "token-2");
    let form: BTreeMap<_, _> = google.requests()[0].form().into_iter().collect();
    assert_eq!((form["grant_type"].as_str(), form["client_secret"].as_str()), ("refresh_token", "s"));
    let error = credentials(dir.path(), user("revoked")).token(false).unwrap_err();
    assert!(matches!(&error, AuthError::NeedLogin(m) if m.contains("invalid_grant")), "{error}");
    assert!(matches!(credentials(dir.path(), user("busy")).token(false), Err(AuthError::Failed(_))));
}

#[test]
fn a_service_account_signs_its_request() {
    let (google, dir) = (google_service(), tempfile::tempdir().unwrap());
    let key = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
    let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
    let account = json!({"type": "service_account", "client_email": "a@b.iam", "private_key_id": "k1",
        "private_key": pem.as_str(), "token_uri": google.url});
    assert_eq!(credentials(dir.path(), account).token(false).unwrap(), "token-1");
    let form: BTreeMap<_, _> = google.requests()[0].form().into_iter().collect();
    assert_eq!(form["grant_type"], "urn:ietf:params:oauth:grant-type:jwt-bearer");
    let parts: Vec<Vec<u8>> = form["assertion"].split('.').map(|p| URL_SAFE_NO_PAD.decode(p).unwrap()).collect();
    let header: Value = serde_json::from_slice(&parts[0]).unwrap();
    let claims: Value = serde_json::from_slice(&parts[1]).unwrap();
    assert_eq!((&header["alg"], &header["kid"]), (&json!("RS256"), &json!("k1")));
    assert_eq!((&claims["iss"], &claims["aud"]), (&json!("a@b.iam"), &json!(google.url)));
    let (message, _) = form["assertion"].rsplit_once('.').unwrap();
    let digest = <sha2::Sha256 as sha2::Digest>::digest(message);
    key.to_public_key().verify(Pkcs1v15Sign::new::<sha2::Sha256>(), &digest, &parts[2]).unwrap();
}
