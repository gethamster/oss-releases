//! Short-lived source credentials are resolved only in the control service.
use super::{CredentialBroker, MergedRevision, Source};
use reqwest::{blocking::Client, header};
use serde::Deserialize;
use serde_json::json;
use std::{error::Error, io::Read, time::Duration};
use url::Url;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// A broker call that did not succeed. It names the broker's HTTP status, if
/// one came back, and the request path, which never carries a query or any
/// credential, so it can be logged as it is.
#[derive(Debug)]
pub struct BrokerFailure {
    pub status: Option<u16>,
    pub path: String,
    pub reason: &'static str,
}

impl std::fmt::Display for BrokerFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "{} (HTTP {status} from {})", self.reason, self.path),
            None => write!(f, "{} (no response from {})", self.reason, self.path),
        }
    }
}

impl Error for BrokerFailure {}

impl BrokerFailure {
    fn boxed(
        url: &Url,
        status: Option<reqwest::StatusCode>,
        reason: &'static str,
    ) -> Box<dyn Error> {
        Box::new(Self {
            status: status.map(|status| status.as_u16()),
            path: url.path().to_owned(),
            reason,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lease {
    token: String,
    expires_at: chrono::DateTime<chrono::Utc>,
}

impl Source {
    /// Resolve the enrolled read credential for an authorized remote build.
    pub fn build_credential(&self) -> Result<Option<String>> {
        self.credential()
    }

    pub(super) fn credential(&self) -> Result<Option<String>> {
        if self.credential_broker.is_some() && self.credential_env.is_some() {
            return Err("choose one source credential provider".into());
        }
        match &self.credential_broker {
            Some(CredentialBroker::Studio) => {
                let endpoint = std::env::var("RELEASES_SOURCE_BROKER_URL")
                    .map_err(|_| "source credential broker is not configured")?;
                let authorization = std::env::var("RELEASES_API_TOKEN")
                    .map_err(|_| "source credential broker authorization is missing")?;
                request(self, &endpoint, &authorization).map(Some)
            }
            None => self
                .credential_env
                .as_ref()
                .map(|name| {
                    std::env::var(name).map_err(|_| "source credential is unavailable".into())
                })
                .transpose(),
        }
        .and_then(|token| {
            if token.as_ref().is_some_and(|token| {
                token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic())
            }) {
                return Err("source credential is invalid".into());
            }
            Ok(token)
        })
    }
}

fn endpoint(source: &Source, base: &str, authorization: &str, action: &str) -> Result<Url> {
    let mut url = Url::parse(base).map_err(|_| "invalid source credential broker URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || authorization.len() < 32
    {
        return Err("invalid source credential broker configuration".into());
    }
    url.path_segments_mut()
        .map_err(|_| "invalid source credential broker URL")?
        .pop_if_empty()
        .extend([&source.tenant_id, &source.project_id, action]);
    Ok(url)
}

pub(super) fn approved(
    source: &Source,
    revision: &MergedRevision,
    registered_runner: bool,
) -> Result<bool> {
    let base = std::env::var("RELEASES_SOURCE_BROKER_URL")
        .map_err(|_| "source approval broker is not configured")?;
    let authorization = std::env::var("RELEASES_API_TOKEN")
        .map_err(|_| "source approval authorization is missing")?;
    let url = endpoint(source, &base, &authorization, "source-approval")?;
    let mut auth = header::HeaderValue::from_str(&format!("Bearer {authorization}"))?;
    auth.set_sensitive(true);
    let mut request = json!({"repository_id":source.repository_id,"remote":source.remote,"branch":source.branch,"commit_sha":revision.commit_sha,"tree_sha":revision.tree_sha});
    if registered_runner {
        request["registered_runner"] = json!(true);
    }
    let response = Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?
        .post(url.clone())
        .header(header::AUTHORIZATION, auth)
        .json(&request)
        .send()
        .map_err(|_| BrokerFailure::boxed(&url, None, "source approval broker unavailable"))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(BrokerFailure::boxed(
            &url,
            Some(response.status()),
            "source approval broker denied this source",
        ));
    }
    let mut bytes = Vec::new();
    response.take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err("source approval response exceeds limit".into());
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Approval {
        approved: bool,
    }
    Ok(serde_json::from_slice::<Approval>(&bytes)
        .map_err(|_| "invalid source approval response")?
        .approved)
}

fn request(source: &Source, base: &str, authorization: &str) -> Result<String> {
    let url = endpoint(source, base, authorization, "source-credential")?;
    let mut auth = header::HeaderValue::from_str(&format!("Bearer {authorization}"))
        .map_err(|_| "invalid source credential broker authorization")?;
    auth.set_sensitive(true);
    let client = Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    let response=client.post(url.clone()).header(header::AUTHORIZATION,auth)
        .json(&json!({"repository_id":source.repository_id,"remote":source.remote,"branch":source.branch}))
        .send().map_err(|_| BrokerFailure::boxed(&url, None, "source credential broker unavailable"))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(BrokerFailure::boxed(
            &url,
            Some(response.status()),
            "source credential broker denied this source",
        ));
    }
    let mut bytes = Vec::new();
    response.take(65_537).read_to_end(&mut bytes)?;
    if bytes.len() > 65_536 {
        return Err("source credential lease exceeds limit".into());
    }
    let lease: Lease =
        serde_json::from_slice(&bytes).map_err(|_| "invalid source credential lease")?;
    let remaining = lease.expires_at - chrono::Utc::now();
    if remaining <= chrono::Duration::seconds(0) || remaining > chrono::Duration::hours(2) {
        return Err("source credential lease is expired or excessive".into());
    }
    if lease.token.is_empty() || !lease.token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("invalid source credential lease".into());
    }
    Ok(lease.token)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn broker_lease_is_scoped_short_lived_and_not_part_of_source_configuration() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0; 8192];
            let n = stream.read(&mut buffer).unwrap();
            let request = std::str::from_utf8(&buffer[..n]).unwrap();
            assert!(request.starts_with("POST /private/tenant/project/source-credential "));
            let body=json!({"token":"short-lived-repository-token","expires_at":chrono::Utc::now()+chrono::Duration::minutes(30)}).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let source = Source {
            provider: super::super::Provider::Github,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "123".into(),
            remote: "https://github.com/owner/repo.git".into(),
            branch: "main".into(),
            credential_env: None,
            credential_broker: Some(CredentialBroker::Studio),
            aliases: Vec::new(),
        };
        assert_eq!(
            request(
                &source,
                &format!("http://{address}/private"),
                &"x".repeat(40)
            )
            .unwrap(),
            "short-lived-repository-token"
        );
        assert!(
            !serde_json::to_string(&source)
                .unwrap()
                .contains("short-lived-repository-token")
        );
        server.join().unwrap();
    }

    #[test]
    fn a_refused_broker_call_names_its_status_and_path_but_no_credential() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0; 8192];
            let _ = stream.read(&mut buffer).unwrap();
            write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let source = Source {
            provider: super::super::Provider::OurGit,
            tenant_id: "org-uuid".into(),
            project_id: "project-uuid".into(),
            repository_id: "repo".into(),
            remote: "https://git.test/repo.git".into(),
            branch: "main".into(),
            credential_env: None,
            credential_broker: Some(CredentialBroker::Studio),
            aliases: Vec::new(),
        };
        let authorization = "broker-authorization-".repeat(3);
        let error = request(
            &source,
            &format!("http://{address}/private"),
            &authorization,
        )
        .unwrap_err();
        let failure = error.downcast_ref::<BrokerFailure>().unwrap();
        assert_eq!(failure.status, Some(404));
        assert_eq!(
            failure.path,
            "/private/org-uuid/project-uuid/source-credential"
        );
        let text = error.to_string();
        assert_eq!(
            text,
            "source credential broker denied this source \
             (HTTP 404 from /private/org-uuid/project-uuid/source-credential)"
        );
        assert!(!text.contains(&authorization));
        server.join().unwrap();

        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let error =
            request(&source, &format!("http://{closed}/private"), &authorization).unwrap_err();
        let failure = error.downcast_ref::<BrokerFailure>().unwrap();
        assert_eq!(failure.status, None);
        assert!(
            error
                .to_string()
                .starts_with("source credential broker unavailable (no response")
        );
    }
}
