// src/http.rs — minimal blocking HTTP client for the CLI (issue C2)
//
// The `xazz` CLI deliberately stays free of Tokio/Polars (see CONTRIBUTING), so a
// small blocking client is enough for the registry/policy commands, which issue a
// single `GET`/`PUT`/`POST`/`DELETE` request. We use `ureq` with the rustls (ring)
// backend so both `http://` and `https://` origins work natively — a remote server
// can be reached over TLS without a reverse proxy in front.
//
// Scope: one request per call, non-2xx responses are returned (not treated as
// errors) so callers can inspect the status code and body themselves.

use std::time::Duration;

use ureq::{Agent, RequestBuilder};

/// A parsed HTTP response — the status code and decoded body.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

/// Per-request timeout, matching the previous std-only client.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Builds a one-shot agent that returns non-2xx responses instead of erroring, so
/// callers see the status code and body (e.g. a policy conflict message) rather
/// than a bare transport error.
fn agent() -> Agent {
    Agent::new_with_config(
        Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            .build(),
    )
}

/// Applies extra headers, rejecting values that could inject a new header line.
fn apply_headers<B>(
    mut request: RequestBuilder<B>,
    headers: &[(&str, String)],
) -> Result<RequestBuilder<B>, String> {
    for (name, value) in headers {
        if value.contains('\r') || value.contains('\n') {
            return Err(format!(
                "refusing header '{name}': value contains a newline"
            ));
        }
        request = request.header(*name, value.as_str());
    }
    Ok(request)
}

/// Runs the request and reads the response status and body.
fn finish(
    result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<Response, String> {
    // The caller prefixes its own context (e.g. "request failed — "), so return
    // the transport error as-is rather than duplicating that wording.
    let mut response = result.map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("failed to read response — {e}"))?;
    Ok(Response { status, body })
}

/// Sends `GET <url>` with the given extra headers, returning the response.
///
/// Used by the read-only policy queries (`xazz policy-status`, issue C2).
pub fn get_json(url: &str, headers: &[(&str, String)]) -> Result<Response, String> {
    let request = apply_headers(agent().get(url), headers)?;
    finish(request.call())
}

/// Sends `PUT <url>` with a JSON `body` and the given extra headers, returning the
/// response.
pub fn put_json(url: &str, headers: &[(&str, String)], body: &str) -> Result<Response, String> {
    let request = apply_headers(agent().put(url), headers)?.content_type("application/json");
    finish(request.send(body))
}

/// Sends `DELETE <url>` with the given extra headers, returning the response.
///
/// Used by `xazz registry undeploy` to remove a tenant's policy pack
/// (`DELETE /security/policy`, issue C2).
pub fn delete_json(url: &str, headers: &[(&str, String)]) -> Result<Response, String> {
    let request = apply_headers(agent().delete(url), headers)?;
    finish(request.call())
}

/// Sends `POST <url>` with no body and the given extra headers, returning the
/// response.
///
/// Used by `xazz dp reset` to clear a tenant's DP ledger
/// (`POST /dp/budget/reset`, issue C2).
pub fn post_json(url: &str, headers: &[(&str, String)]) -> Result<Response, String> {
    let request = apply_headers(agent().post(url), headers)?;
    finish(request.send_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// One-shot HTTP server that replies with the given status line/body.
    fn spawn_server(status_line: &str, response_body: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let addr = listener.local_addr().expect("local addr");
        let status_line = status_line.to_string();
        let response_body = response_body.to_string();

        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).expect("read request");
            let response = format!(
                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
            stream.flush().expect("flush response");
        });

        format!("http://{addr}")
    }

    #[test]
    fn parses_status_and_body_from_http_origin() {
        let server = spawn_server("HTTP/1.1 400 Bad Request", r#"{"error":"bad"}"#);
        let resp = get_json(&format!("{server}/security/policy"), &[]).unwrap();
        assert_eq!(resp.status, 400);
        assert_eq!(resp.body, r#"{"error":"bad"}"#);
    }

    #[test]
    fn put_sends_headers_and_returns_response() {
        let server = spawn_server("HTTP/1.1 200 OK", r#"{"tenant":"acme"}"#);
        let resp = put_json(
            &format!("{server}/security/policy"),
            &[("Authorization", "Bearer secret".to_string())],
            r#"{"name":"healthcare"}"#,
        )
        .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, r#"{"tenant":"acme"}"#);
    }

    #[test]
    fn rejects_header_injection() {
        let err = put_json(
            "http://127.0.0.1:1/",
            &[("X-Test", "ok\r\nInjected: yes".to_string())],
            "{}",
        )
        .unwrap_err();
        assert!(err.contains("contains a newline"), "{err}");
    }

    #[test]
    fn rejects_unsupported_scheme() {
        let err = get_json("ftp://example.test/", &[]).unwrap_err();
        assert!(err.contains("scheme"), "{err}");
    }
}
