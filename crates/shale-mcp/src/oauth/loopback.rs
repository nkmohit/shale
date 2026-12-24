//! Loopback redirect receiver (RFC 8252 §7.3) and response validation.

use std::time::Duration;

use shale_core::SecretKey;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use crate::error::{McpError, McpResult};

const CALLBACK_PATH: &str = "/callback";
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Any local process can connect, so the number of open connections is capped.
const MAX_CONNECTIONS: usize = 16;

/// What the authorization response must match. Recorded before the browser opens.
#[derive(Clone)]
pub(super) struct ExpectedResponse {
    pub(super) state: String,
    pub(super) issuer: String,
    /// The server advertises RFC 9207, so a missing `iss` is an attack signal.
    pub(super) issuer_required: bool,
}

enum Callback {
    /// Not the authorization response; keep waiting.
    Ignored(&'static str),
    Finished(McpResult<SecretKey>),
}

pub(super) struct LoopbackListener {
    listener: TcpListener,
    port: u16,
}

impl LoopbackListener {
    /// Binds `port` on 127.0.0.1, or any free port when `port` is `None`.
    pub(super) async fn bind(port: Option<u16>) -> McpResult<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port.unwrap_or(0))).await?;
        let port = listener.local_addr()?.port();
        Ok(Self { listener, port })
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{CALLBACK_PATH}", self.port)
    }

    /// Serves requests until one carries the expected `state`. Requests with a
    /// wrong `state` are refused without ending the flow, so another local
    /// process cannot abort a sign-in.
    pub(super) async fn wait_for_code(self, expected: &ExpectedResponse) -> McpResult<SecretKey> {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = self.listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                    let (stream, _) = accepted?;
                    connections.spawn(serve(stream, self.port, expected.clone()));
                }
                Some(finished) = connections.join_next() => {
                    if let Ok(Some(outcome)) = finished {
                        return outcome;
                    }
                }
            }
        }
    }
}

async fn serve(
    mut stream: TcpStream,
    port: u16,
    expected: ExpectedResponse,
) -> Option<McpResult<SecretKey>> {
    let mut request = Vec::new();
    let read = async {
        let mut chunk = [0u8; 2048];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 || request.len() + n > MAX_REQUEST_BYTES {
                return None;
            }
            request.extend_from_slice(&chunk[..n]);
        }
        Some(())
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok()??;
    let callback = match std::str::from_utf8(&request) {
        Ok(head) => evaluate(head, port, &expected),
        Err(_) => Callback::Ignored("400 Bad Request"),
    };
    // The page is static: nothing from the request is echoed back.
    let (status, text, outcome) = match callback {
        Callback::Ignored(status) => (status, "This request was not expected.", None),
        Callback::Finished(Ok(code)) => (
            "200 OK",
            "Sign-in received. You can close this tab and return to Shale.",
            Some(Ok(code)),
        ),
        Callback::Finished(Err(err)) => (
            "400 Bad Request",
            "Sign-in did not complete. Return to Shale for details.",
            Some(Err(err)),
        ),
    };
    let body = format!("<!doctype html><meta charset=\"utf-8\"><title>Shale</title><p>{text}</p>");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'\r\nX-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tokio::time::timeout(READ_TIMEOUT, async {
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    })
    .await;
    outcome
}

fn evaluate(head: &str, port: u16, expected: &ExpectedResponse) -> Callback {
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or("").split(' ');
    let (method, target) = (request_line.next(), request_line.next().unwrap_or(""));
    // A page using DNS rebinding reaches this port with its own host name.
    let host_matches = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("host"))
        .is_some_and(|(_, value)| value.trim() == format!("127.0.0.1:{port}"));
    if method != Some("GET") || !host_matches {
        return Callback::Ignored("400 Bad Request");
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != CALLBACK_PATH {
        return Callback::Ignored("404 Not Found");
    }

    let (mut state, mut iss, mut code, mut error) = (None, None, None, None);
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let slot = match name.as_ref() {
            "state" => &mut state,
            "iss" => &mut iss,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if slot.replace(value.into_owned()).is_some() {
            return Callback::Ignored("400 Bad Request");
        }
    }
    if state.as_deref() != Some(expected.state.as_str()) {
        return Callback::Ignored("400 Bad Request");
    }
    // RFC 9207 §2.4: checked before the code is used and before `error` is
    // looked at, with plain string comparison and no URL normalization.
    match iss.as_deref() {
        Some(iss) if iss != expected.issuer => {
            return Callback::Finished(Err(McpError::Auth(
                "the authorization response came from a different issuer".into(),
            )));
        }
        None if expected.issuer_required => {
            return Callback::Finished(Err(McpError::Auth(
                "the authorization response does not name its issuer".into(),
            )));
        }
        _ => {}
    }
    if let Some(error) = error {
        return Callback::Finished(Err(McpError::Auth(format!(
            "the authorization server refused the request ({})",
            super::safe_error_code(&error)
        ))));
    }
    match code.filter(|code| !code.is_empty()) {
        Some(code) => Callback::Finished(Ok(SecretKey::new(code))),
        None => Callback::Finished(Err(McpError::Auth(
            "the authorization response has no code".into(),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSUER: &str = "https://auth.example.com/t1";

    fn run_with_host(target: &str, host: &str, issuer_required: bool) -> Callback {
        let expected = ExpectedResponse {
            state: "good".into(),
            issuer: ISSUER.into(),
            issuer_required,
        };
        let head = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        evaluate(&head, 4000, &expected)
    }

    fn run(target: &str, issuer_required: bool) -> Callback {
        run_with_host(target, "127.0.0.1:4000", issuer_required)
    }

    fn failure(callback: Callback) -> String {
        match callback {
            Callback::Finished(Err(err)) => err.to_string(),
            Callback::Finished(Ok(_)) => panic!("code was accepted"),
            Callback::Ignored(status) => panic!("ignored with {status}"),
        }
    }

    #[test]
    fn accepts_a_matching_response_with_or_without_iss() {
        let encoded = "https%3A%2F%2Fauth.example.com%2Ft1";
        for (target, required) in [
            ("/callback?code=c1&state=good".to_owned(), false),
            (format!("/callback?code=c1&state=good&iss={encoded}"), true),
        ] {
            match run(&target, required) {
                Callback::Finished(Ok(code)) => assert_eq!(code.expose(), "c1"),
                _ => panic!("{target} was refused"),
            }
        }
    }

    #[test]
    fn unexpected_requests_do_not_end_the_flow() {
        for target in [
            "/callback?code=c1&state=bad",
            "/callback?code=c1",
            "/callback?code=c1&state=good&state=good",
            "/callback?code=a&code=b&state=good",
            "/callback/../x?code=c1&state=good",
            "/favicon.ico",
        ] {
            assert!(
                matches!(run(target, false), Callback::Ignored(_)),
                "{target}"
            );
        }
        for host in [
            "evil.test",
            "evil.test:4000",
            "127.0.0.1:4001",
            "localhost:4000",
        ] {
            assert!(
                matches!(
                    run_with_host("/callback?code=c1&state=good", host, false),
                    Callback::Ignored(_)
                ),
                "{host}"
            );
        }
    }

    #[test]
    fn issuer_is_checked_before_code_and_error_without_normalization() {
        for iss in [
            "https%3A%2F%2Fevil.example",
            "https%3A%2F%2Fauth.example.com%2Ft1%2F",
            "https%3A%2F%2FAUTH.example.com%2Ft1",
            "https%3A%2F%2Fauth.example.com%3A443%2Ft1",
        ] {
            let message = failure(run(
                &format!("/callback?code=c1&state=good&iss={iss}"),
                false,
            ));
            assert!(message.contains("different issuer"), "{message}");
        }
        let message = failure(run(
            "/callback?error=server_says_hi&state=good&iss=https%3A%2F%2Fevil.example",
            false,
        ));
        assert!(!message.contains("server_says_hi"), "{message}");
        let message = failure(run("/callback?code=c1&state=good", true));
        assert!(message.contains("does not name its issuer"), "{message}");
    }

    #[test]
    fn error_codes_are_reported_without_markup() {
        assert!(
            failure(run("/callback?error=access_denied&state=good", false))
                .contains("access_denied")
        );
        let message = failure(run("/callback?error=%3Cb%3Ehi&state=good", false));
        assert!(!message.contains('<'), "{message}");
    }
}
