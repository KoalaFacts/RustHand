//! Google Cloud (Vertex AI) sign-in. Vertex AI takes no API key: requests carry an access token from the person's
//! Google sign-in (Application Default Credentials: `gcloud auth application-default login`, a service account's
//! file, or the metadata server of a Google machine). Upstream has Google's Python library do this; here the three
//! kinds are read directly.

use crate::auth::{self, AuthError, FormError};
use crate::brand;
use crate::util::{now, read_json, truthy};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::PrivateKeyDer;
use rustls::SignatureScheme;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub const LOGIN: &str = "Not signed in to Google Cloud. Run `gcloud auth application-default login`.";
const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
/// A token this close to its end is not handed out (Google's own library uses the same margin).
const MARGIN_S: f64 = 225.0;

/// Where Application Default Credentials are kept on this machine, when they are; `None` on a Google machine that has
/// only its metadata server.
pub fn credentials_file() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(named) = set("GOOGLE_APPLICATION_CREDENTIALS") {
        return Some(match named.strip_prefix("~") {
            Ok(rest) => brand::user_home().join(rest),
            Err(_) => named,
        });
    }
    let root = set("CLOUDSDK_CONFIG").unwrap_or_else(|| match cfg!(windows) {
        true => set("APPDATA").unwrap_or_else(|| brand::user_home().join("AppData").join("Roaming")).join("gcloud"),
        false => brand::user_home().join(".config").join("gcloud"),
    });
    Some(root.join("application_default_credentials.json")).filter(|f| f.is_file())
}

/// Why there is no Google sign-in to use, in words for the person; `None` when there seems to be one. Reads files
/// only: whether the sign-in still works is learned when a token is asked for.
pub fn problem() -> Option<String> {
    match credentials_file() {
        None => Some(LOGIN.into()),
        Some(file) if !file.is_file() => {
            Some(format!("GOOGLE_APPLICATION_CREDENTIALS names {}, which does not exist.", file.display()))
        }
        Some(_) => None,
    }
}

/// A sign-in and the last token it gave.
pub struct SignIn {
    /// `None`: the metadata server.
    file: Option<PathBuf>,
    metadata: String,
    token: Option<(String, f64)>,
}

impl SignIn {
    pub fn new(file: Option<PathBuf>) -> SignIn {
        let host = std::env::var("GCE_METADATA_HOST").ok().filter(|v| !v.is_empty());
        let host = host.unwrap_or_else(|| "metadata.google.internal".into());
        SignIn { file, metadata: format!("http://{host}"), token: None }
    }

    /// An access token, refreshed when it is about to expire (they last an hour) or when `force_refresh` (the service
    /// refused the last one).
    pub fn token(&mut self, force_refresh: bool) -> Result<String, AuthError> {
        let good = |(_, until): &&(String, f64)| !force_refresh && until - MARGIN_S > now();
        if let Some((token, _)) = self.token.as_ref().filter(good) {
            return Ok(token.clone());
        }
        self.token = None; // a revoked or expired sign-in is read again once the person renews it
        let answer = match &self.file {
            Some(file) => from_file(file)?,
            None => from_metadata(&self.metadata)?,
        };
        let Some(token) = answer["access_token"].as_str() else {
            return Err(AuthError::Failed("Google's sign-in service sent no access token".into()));
        };
        let lasts = answer["expires_in"].as_f64().unwrap_or(3600.0);
        self.token = Some((token.to_string(), now() + lasts));
        Ok(token.to_string())
    }
}

/// An access token from this machine's Google sign-in. `NeedLogin` when there is none to use; `Failed` when Google
/// could not be reached, which is worth retrying.
pub fn token(force_refresh: bool) -> Result<String, AuthError> {
    static CURRENT: Mutex<Option<SignIn>> = Mutex::new(None);
    let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    let file = credentials_file();
    if current.as_ref().is_none_or(|c| c.file != file) {
        *current = Some(SignIn::new(file));
    }
    current.as_mut().expect("just set").token(force_refresh)
}

fn from_file(file: &Path) -> Result<Value, AuthError> {
    let unusable = |why: &str| AuthError::NeedLogin(format!("{} cannot be used ({why}). {LOGIN}", file.display()));
    let creds = match read_json(file) {
        Ok(Some(creds)) => creds,
        Ok(None) => return Err(AuthError::NeedLogin(LOGIN.into())),
        Err(e) => return Err(unusable(&e.to_string())),
    };
    let text = |key: &str| creds[key].as_str().unwrap_or_default();
    let uri = if truthy(&creds["token_uri"]) { text("token_uri") } else { TOKEN_URI };
    match text("type") {
        "authorized_user" => ask(
            uri,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", text("client_id")),
                ("client_secret", text("client_secret")),
                ("refresh_token", text("refresh_token")),
            ],
        ),
        "service_account" => {
            let at = now() as i64;
            let claims = json!({"iss": text("client_email"), "scope": SCOPE, "aud": uri, "iat": at, "exp": at + 3600});
            let header = json!({"alg": "RS256", "typ": "JWT", "kid": creds["private_key_id"]});
            let assertion = sign_jwt(&header, &claims, text("private_key")).map_err(|e| unusable(&e))?;
            ask(uri, &[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &assertion)])
        }
        "" => Err(unusable("it names no type")),
        other => Err(unusable(&format!("credentials of type {other} are not supported"))),
    }
}

fn ask(uri: &str, fields: &[(&str, &str)]) -> Result<Value, AuthError> {
    auth::post_form(uri, fields).map_err(|e| match e {
        FormError::Status(status, _) if status < 500 && status != 429 => AuthError::NeedLogin(format!(
            "The Google sign-in could not be refreshed ({}). Run `gcloud auth application-default login`.",
            e.reason()
        )),
        e => AuthError::Failed(format!("Google's sign-in service could not be reached: {}", e.reason())),
    })
}

fn from_metadata(server: &str) -> Result<Value, AuthError> {
    let url = format!("{server}/computeMetadata/v1/instance/service-accounts/default/token");
    // off Google's machines there is no such address: do not wait long to learn it
    auth::get_json(&url, vec![("Metadata-Flavor".into(), "Google".into())], Duration::from_secs(3))
        .map_err(|_| AuthError::NeedLogin(LOGIN.into()))
}

/// A JSON Web Token signed with an RSA key (RS256), by the same cryptography TLS uses.
fn sign_jwt(header: &Value, claims: &Value, pem: &str) -> Result<String, String> {
    let key = PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|e| format!("private_key: {e}"))?;
    let key = crate::net::crypto_provider().key_provider.load_private_key(key).map_err(|e| e.to_string())?;
    let signer = key.choose_scheme(&[SignatureScheme::RSA_PKCS1_SHA256]).ok_or("private_key is not an RSA key")?;
    let part = |v: &Value| URL_SAFE_NO_PAD.encode(v.to_string());
    let message = format!("{}.{}", part(header), part(claims));
    let signature = signer.sign(message.as_bytes()).map_err(|e| e.to_string())?;
    Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_cannot_be_used_asks_for_a_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("adc.json");
        for (content, word) in [
            (None, "gcloud auth application-default login"),
            (Some("{"), "cannot be used"),
            (Some("{}"), "names no type"),
            (Some(r#"{"type": "external_account"}"#), "external_account are not supported"),
            (Some(r#"{"type": "service_account", "private_key": "x"}"#), "private_key"),
        ] {
            if let Some(content) = content {
                std::fs::write(&file, content).unwrap();
            }
            match SignIn::new(Some(file.clone())).token(false) {
                Err(AuthError::NeedLogin(why)) => assert!(why.contains(word), "{why}"),
                other => panic!("{other:?}"),
            }
        }
    }
}
