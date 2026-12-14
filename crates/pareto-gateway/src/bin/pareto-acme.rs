//! `pareto-acme` obtains and renews one hostname's certificate with the same
//! ACME implementation the gateway serves with, without binding a port.
//!
//! It exists for deployments where a web server owns ports 80 and 443 and the
//! application only needs the certificate files. The HTTP-01 key authorization
//! is written under `GATEWAY_HTTP01_WEBROOT/.well-known/acme-challenge/`, which
//! the web server must serve; nothing is bound and the running gateway is not
//! involved.
//!
//! One run is one decision:
//!
//! * no stored certificate: obtain one,
//! * stored certificate inside the 30-day renewal margin: renew it,
//! * usable stored certificate: print its expiry and do nothing.
//!
//! The caller schedules the run (a systemd timer) and reloads the web server
//! when the files change.
//!
//! Usage:
//!
//! ```text
//! pareto-acme
//! ```
//!
//! Environment:
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `GATEWAY_PUBLIC_DOMAIN` | hostname to certify (required) |
//! | `GATEWAY_HTTP01_WEBROOT` | absolute document root the web server serves (required) |
//! | `GATEWAY_DATA_DIR` | data directory; the certificate lands in `<dir>/tls` (default `./data`) |
//! | `GATEWAY_ACME_EMAIL` | ACME contact address (optional) |
//! | `GATEWAY_ACME_DIRECTORY` | ACME directory URL (default Let's Encrypt production) |

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::Utc;

use pareto_gateway::config::{
    DEFAULT_ACME_DIRECTORY, TlsConfig, TlsMode, data_dir_from_env, is_valid_hostname,
};
use pareto_gateway::tls::RENEW_BEFORE;
use pareto_gateway::tls::provider::{AcmeProvider, CertificateProvider, ChallengePublisher};
use pareto_gateway::tls::store::CertStore;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    run().await
}

/// Runs the single issuance decision described in the module docs.
async fn run() -> Result<()> {
    let domain = parse_domain(env::var("GATEWAY_PUBLIC_DOMAIN").ok())?;
    let webroot = parse_webroot(env::var("GATEWAY_HTTP01_WEBROOT").ok())?;
    let data_dir = data_dir_from_env().context("resolving GATEWAY_DATA_DIR")?;
    let cert_dir = data_dir.join("tls");
    let config = TlsConfig {
        mode: TlsMode::Auto,
        public_domain: Some(domain.clone()),
        acme_email: parse_email(env::var("GATEWAY_ACME_EMAIL").ok()),
        https_port: 443,
        http01_on_demand: true,
        acme_directory: parse_directory(env::var("GATEWAY_ACME_DIRECTORY").ok())?,
        cert_dir: cert_dir.clone(),
    };

    let store = CertStore::new(cert_dir.clone());
    if let Some(stored) = store
        .load()
        .with_context(|| format!("reading the certificate store at {}", cert_dir.display()))?
    {
        if stored.is_usable(Utc::now(), &domain, RENEW_BEFORE) {
            println!(
                "{domain}: certificate is valid until {}; nothing to do",
                stored.not_after
            );
            return Ok(());
        }
        println!(
            "{domain}: stored certificate is due for renewal (expires {})",
            stored.not_after
        );
    }

    let publisher: Arc<dyn ChallengePublisher> = Arc::new(WebrootPublisher::new(webroot));
    let provider = AcmeProvider::new(&config);
    println!(
        "{domain}: requesting a certificate from {}",
        config.acme_directory
    );
    let issued = provider
        .obtain(&domain, publisher)
        .await
        .context("obtaining the certificate")?;
    store
        .save(&issued.chain_pem, &issued.key_pem)
        .with_context(|| format!("saving the certificate to {}", cert_dir.display()))?;

    let stored = store
        .load()
        .context("re-reading the saved certificate")?
        .context("the certificate store is empty after a successful save")?;
    println!(
        "{domain}: issued {}; valid until {}",
        cert_dir.display(),
        stored.not_after
    );
    Ok(())
}

/// Validates `GATEWAY_PUBLIC_DOMAIN`: required, trimmed, lowercased, and a
/// public hostname (the same check startup uses).
fn parse_domain(raw: Option<String>) -> Result<String> {
    let Some(raw) = raw else {
        bail!("GATEWAY_PUBLIC_DOMAIN is required");
    };
    let domain = raw.trim().to_ascii_lowercase();
    if !is_valid_hostname(&domain) {
        bail!("GATEWAY_PUBLIC_DOMAIN is not a public hostname: {raw}");
    }
    Ok(domain)
}

/// Validates `GATEWAY_HTTP01_WEBROOT`: required and absolute, because a
/// relative path would resolve against whatever directory the timer starts in.
fn parse_webroot(raw: Option<String>) -> Result<PathBuf> {
    let Some(raw) = raw else {
        bail!("GATEWAY_HTTP01_WEBROOT is required");
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("GATEWAY_HTTP01_WEBROOT is empty");
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        bail!("GATEWAY_HTTP01_WEBROOT must be an absolute path: {trimmed}");
    }
    Ok(path)
}

/// Reads `GATEWAY_ACME_EMAIL`: absent or blank registers no contact address.
fn parse_email(raw: Option<String>) -> Option<String> {
    raw.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Reads `GATEWAY_ACME_DIRECTORY`: absent or blank keeps Let's Encrypt
/// production; the value must be an http(s) URL.
fn parse_directory(raw: Option<String>) -> Result<String> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_ACME_DIRECTORY.to_string());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_ACME_DIRECTORY.to_string());
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        bail!("GATEWAY_ACME_DIRECTORY must be an http(s) URL: {trimmed}");
    }
    Ok(trimmed.to_string())
}

/// Publishes HTTP-01 key authorizations as files under a webroot.
///
/// The web server must map `/.well-known/acme-challenge/<token>` to
/// `<root>/.well-known/acme-challenge/<token>` and serve the bytes unchanged.
#[derive(Debug, Clone)]
struct WebrootPublisher {
    root: PathBuf,
}

impl WebrootPublisher {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The directory holding one challenge file per token.
    fn challenge_dir(&self) -> PathBuf {
        self.root.join(".well-known").join("acme-challenge")
    }

    /// The file for a token, or `None` when the token could escape the
    /// challenge directory. ACME tokens are base64url; nothing else is valid.
    fn challenge_file(&self, token: &str) -> Option<PathBuf> {
        let safe_length = !token.is_empty() && token.len() <= 255;
        let safe_chars = token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        (safe_length && safe_chars).then(|| self.challenge_dir().join(token))
    }
}

impl ChallengePublisher for WebrootPublisher {
    fn publish(&self, token: &str, key_authorization: &str) {
        let Some(path) = self.challenge_file(token) else {
            tracing::error!(token, "refusing an unsafe ACME challenge token");
            return;
        };
        let dir = self.challenge_dir();
        if let Err(error) = fs::create_dir_all(&dir) {
            tracing::error!(path = %dir.display(), %error, "creating the ACME webroot");
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        }
        if let Err(error) = fs::write(&path, key_authorization) {
            tracing::error!(path = %path.display(), %error, "writing the ACME challenge");
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
        }
        tracing::info!(path = %path.display(), "published the ACME challenge");
    }

    fn clear(&self, token: &str) {
        let Some(path) = self.challenge_file(token) else {
            return;
        };
        match fs::remove_file(&path) {
            Ok(()) => tracing::info!(path = %path.display(), "removed the ACME challenge"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "removing the ACME challenge")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An isolated directory under the system temp path, removed before use.
    fn temp_webroot(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("pareto-acme-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn domain_is_required_and_normalized() {
        assert_eq!(
            parse_domain(Some(" Liria.TOP ".to_string())).expect("valid"),
            "liria.top"
        );
        assert!(parse_domain(None).is_err());
        assert!(parse_domain(Some("localhost".to_string())).is_err());
        assert!(parse_domain(Some("https://liria.top".to_string())).is_err());
    }

    #[test]
    fn webroot_is_required_and_absolute() {
        assert_eq!(
            parse_webroot(Some(" /var/www/acme ".to_string())).expect("absolute"),
            PathBuf::from("/var/www/acme")
        );
        assert!(parse_webroot(None).is_err());
        assert!(parse_webroot(Some("  ".to_string())).is_err());
        assert!(parse_webroot(Some("var/www/acme".to_string())).is_err());
    }

    #[test]
    fn acme_directory_defaults_to_production() {
        assert_eq!(
            parse_directory(None).expect("default"),
            DEFAULT_ACME_DIRECTORY
        );
        assert_eq!(
            parse_directory(Some(String::new())).expect("blank"),
            DEFAULT_ACME_DIRECTORY
        );
        assert!(parse_directory(Some("letsencrypt".to_string())).is_err());
    }

    #[test]
    fn email_is_optional_and_trimmed() {
        assert_eq!(parse_email(None), None);
        assert_eq!(parse_email(Some("  ".to_string())), None);
        assert_eq!(
            parse_email(Some(" ops@example.com ".to_string())),
            Some("ops@example.com".to_string())
        );
    }

    #[test]
    fn webroot_publishes_and_clears_the_challenge() {
        let root = temp_webroot("publish");
        let publisher = WebrootPublisher::new(root.clone());
        publisher.publish("token-1_abc", "token-1_abc.thumbprint");
        let path = root
            .join(".well-known")
            .join("acme-challenge")
            .join("token-1_abc");
        assert_eq!(
            fs::read_to_string(&path).expect("challenge file"),
            "token-1_abc.thumbprint"
        );
        publisher.clear("token-1_abc");
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn webroot_rejects_tokens_that_escape_the_directory() {
        let root = temp_webroot("unsafe");
        let publisher = WebrootPublisher::new(root.clone());
        for token in ["../escape", "a/b", "", "a.b"] {
            publisher.publish(token, "ignored");
        }
        assert!(
            !root.exists(),
            "a rejected token must not create the webroot"
        );
    }
}
