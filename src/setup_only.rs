//! Explicit private standby before the tenant has release project configuration.

use std::{env, io, net::SocketAddr};

use axum::{
    Json, Router,
    http::{Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde::Serialize;

pub(super) fn enabled_from_env() -> io::Result<bool> {
    match env::var("SYSTEM_SETUP_ONLY") {
        Ok(value) => parse_enabled(Some(&value)),
        Err(env::VarError::NotPresent) => parse_enabled(None),
        Err(env::VarError::NotUnicode(_)) => Err(invalid("SYSTEM_SETUP_ONLY must be 0 or 1")),
    }
}

fn parse_enabled(value: Option<&str>) -> io::Result<bool> {
    match value {
        None | Some("0") => Ok(false),
        Some("1") => Ok(true),
        Some(_) => Err(invalid("SYSTEM_SETUP_ONLY must be 0 or 1")),
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn validate_bind(bind: SocketAddr) -> io::Result<SocketAddr> {
    if !bind.ip().is_loopback() {
        return Err(invalid(
            "setup-only Releases requires a loopback bind address",
        ));
    }
    Ok(bind)
}

#[derive(Serialize)]
struct SetupStatus {
    component: &'static str,
    status: &'static str,
    configured: bool,
    execution_enabled: bool,
}

async fn status(method: Method, uri: Uri) -> Response {
    let healthy = matches!(method, Method::GET | Method::HEAD)
        && matches!(uri.path(), "/" | "/healthz" | "/setup/status");
    let code = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let response = (
        code,
        [(header::CACHE_CONTROL, "no-store")],
        Json(SetupStatus {
            component: "releases",
            status: "setup_required",
            configured: false,
            execution_enabled: false,
        }),
    )
        .into_response();
    if method == Method::HEAD {
        let (parts, _) = response.into_parts();
        Response::from_parts(parts, axum::body::Body::empty())
    } else {
        response
    }
}

pub(super) async fn serve() -> io::Result<()> {
    let value = match env::var("RELEASES_BIND") {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => "127.0.0.1:8082".to_string(),
        Err(env::VarError::NotUnicode(_)) => {
            return Err(invalid("invalid setup-only RELEASES_BIND"));
        }
    };
    let bind = value
        .parse()
        .map_err(|_| invalid("invalid setup-only RELEASES_BIND"))?;
    let bind = validate_bind(bind)?;
    let shutdown = shutdown_signal()?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    // No configured router, database, promotion engine, or sync worker exists here.
    axum::serve(listener, Router::new().fallback(status))
        .with_graceful_shutdown(shutdown)
        .await
}

#[cfg(unix)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()> + Send + 'static> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> io::Result<impl Future<Output = ()> + Send + 'static> {
    Ok(async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("Releases setup-only shutdown signal unavailable: {error}");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[test]
    fn setup_requires_an_explicit_valid_flag() {
        assert!(!parse_enabled(None).unwrap());
        assert!(!parse_enabled(Some("0")).unwrap());
        assert!(parse_enabled(Some("1")).unwrap());
        for value in ["", "true", "false", " 1", "1\n"] {
            assert!(parse_enabled(Some(value)).is_err());
        }
    }

    #[test]
    fn setup_binds_must_be_numeric_loopback_addresses() {
        for value in ["127.0.0.1:17414", "[::1]:17414"] {
            assert!(validate_bind(value.parse().unwrap()).is_ok());
        }
        for value in ["0.0.0.0:0", "[::]:0", "10.0.0.1:17414"] {
            assert!(validate_bind(value.parse().unwrap()).is_err());
        }
    }

    #[tokio::test]
    async fn standby_health_is_truthful_and_never_cacheable() {
        for path in ["/", "/healthz", "/setup/status"] {
            let response = status(Method::GET, path.parse().unwrap()).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["cache-control"], "no-store");
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["component"], "releases");
            assert_eq!(body["status"], "setup_required");
            assert_eq!(body["configured"], false);
            assert_eq!(body["execution_enabled"], false);
            let response = status(Method::HEAD, path.parse().unwrap()).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn all_work_routes_and_health_mutations_are_unavailable() {
        for method in [
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ] {
            for path in [
                "/v1/releases",
                "/v1/previews",
                "/v1/events",
                "/v1/sync/example/retry",
                "/unknown",
            ] {
                assert_eq!(
                    status(method.clone(), path.parse().unwrap()).await.status(),
                    StatusCode::SERVICE_UNAVAILABLE
                );
            }
        }
        for path in ["/", "/healthz", "/setup/status"] {
            assert_eq!(
                status(Method::POST, path.parse().unwrap()).await.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
}
