//! Runs the real broker binary with a fake `pass-cli` and exercises the
//! optional TCP listener, its bearer authentication, and the shutdown logout.

use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const AUTH_TOKEN: &str = "k8s-edge-token-0123456789abcdef-0123456789abcdef";
const OTHER_TOKEN: &str = "other-edge-token-0123456789abcdef-0123456789abcd";
const REQUEST: &str = r#"{"reference":"proton://vault/item/FIELD","reason":"network test"}"#;

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    port: u16,
    child: Option<Child>,
}

struct Reply {
    status: u16,
    headers: String,
    body: String,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        fs::write(
            root.join("pass-cli"),
            format!(
                r#"#!/bin/sh
set -eu
state="{root}/state"
log="{root}/commands.log"
case "$1" in
  info)
    printf 'probe\n' >> "$log"
    if [ -f "{root}/pause-probe" ]; then
      printf 'probe waiting\n' >> "$log"
      while [ ! -f "{root}/release-probe" ]; do sleep 0.02; done
    fi
    test -f "$state"
    ;;
  login)
    if [ -f "{root}/login-fails" ]; then
      printf 'attempt start\n' >> "$log"
      sleep 1
      printf 'attempt failed\n' >> "$log"
      exit 1
    fi
    printf 'login\n' >> "$log"
    : > "$state"
    ;;
  item)
    test -f "$state"
    if [ -f "{root}/invalidate-on-lookup" ]; then
      rm -f "$state" "{root}/invalidate-on-lookup"
      exit 1
    fi
    if [ "$8" = "MISSING" ]; then exit 1; fi
    if [ -f "{root}/slow" ]; then sleep 1; fi
    printf 'item view %s reason=%s\n' "$3 $4 $5 $6 $7 $8" "$PROTON_PASS_AGENT_REASON" >> "$log"
    printf 'edge-secret\n'
    ;;
  logout)
    printf 'logout %s\n' "$2" >> "$log"
    rm -f "$state"
    ;;
  *)
    exit 1
    ;;
esac
"#,
                root = root.display()
            ),
        )
        .unwrap();
        fs::set_permissions(root.join("pass-cli"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.join("agent-token"), "pst_example::key\n").unwrap();
        fs::set_permissions(root.join("agent-token"), fs::Permissions::from_mode(0o400)).unwrap();
        fs::create_dir(root.join("run")).unwrap();
        fs::create_dir(root.join("session")).unwrap();

        let fixture = Self {
            _directory: directory,
            root,
            port,
            child: None,
        };
        fixture.write_auth_token(AUTH_TOKEN, 0o400);
        fixture
    }

    fn write_auth_token(&self, content: &str, mode: u32) {
        let path = self.root.join("auth-token");
        let _ = fs::remove_file(&path);
        fs::write(&path, format!("{content}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn socket(&self) -> PathBuf {
        self.root.join("run/broker.sock")
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root.join("commands.log")).unwrap_or_default()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_proton-pass-broker"));
        command
            .env_clear()
            .env("PROTON_PASS_SOCKET", self.socket())
            .env("PROTON_PASS_SESSION_DIR", self.root.join("session"))
            .env("PROTON_PASS_TOKEN_FILE", self.root.join("agent-token"))
            .env("PROTON_PASS_CLI", self.root.join("pass-cli"))
            .env("PROTON_PASS_COMMAND_TIMEOUT_SECONDS", "5")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn tcp_command(&self) -> Command {
        let mut command = self.command();
        command
            .env(
                "PROTON_PASS_LISTEN_ADDR",
                format!("127.0.0.1:{}", self.port),
            )
            .env("PROTON_PASS_AUTH_TOKEN_FILE", self.root.join("auth-token"));
        command
    }

    fn start(&mut self, mut command: Command) {
        self.child = Some(command.spawn().unwrap());
        self.wait_until(|| self.socket().exists() && self.healthy());
    }

    fn wait_until(&self, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            sleep(Duration::from_millis(25));
        }
        panic!("condition not reached in time");
    }

    fn healthy(&self) -> bool {
        UnixStream::connect(self.socket())
            .ok()
            .and_then(|stream| exchange(stream, "GET", "/healthz", &[], ""))
            .is_some_and(|reply| reply.status == 200)
    }

    fn tcp(&self, method: &str, path: &str, headers: &[String], body: &str) -> Reply {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        exchange(stream, method, path, headers, body).expect("reply from the TCP listener")
    }

    fn unix(&self, method: &str, path: &str, body: &str) -> Reply {
        let stream = UnixStream::connect(self.socket()).unwrap();
        exchange(stream, method, path, &[], body).expect("reply from the Unix socket")
    }

    fn bearer(token: &str) -> Vec<String> {
        vec![format!("Authorization: Bearer {token}")]
    }

    fn terminate(&mut self) -> std::process::ExitStatus {
        let mut child = self.child.take().unwrap();
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "broker did not stop on SIGTERM");
            sleep(Duration::from_millis(25));
        }
    }

    fn exit_status_of(&self, mut command: Command) -> std::process::ExitStatus {
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("broker kept running although it must refuse to start");
            }
            sleep(Duration::from_millis(25));
        }
    }

    fn tcp_is_closed(&self) -> bool {
        TcpStream::connect(("127.0.0.1", self.port)).is_err()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn exchange<S: Read + Write>(
    mut stream: S,
    method: &str,
    path: &str,
    headers: &[String],
    body: &str,
) -> Option<Reply> {
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(request.as_bytes()).ok()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    Some(Reply {
        status,
        headers: lines.collect::<Vec<_>>().join("\n").to_ascii_lowercase(),
        body: body.to_string(),
    })
}

fn assert_denied(reply: &Reply) {
    assert_eq!(reply.status, 401, "{}", reply.body);
    assert!(reply.headers.contains("www-authenticate: bearer"));
    assert!(!reply.body.contains("edge-secret"));
}

#[test]
fn tcp_listener_requires_a_valid_bearer_token() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.tcp_command());

    // Missing token.
    assert_denied(&fixture.tcp("POST", "/v1/resolve", &[], REQUEST));
    // Wrong token, same length and different length.
    assert_denied(&fixture.tcp(
        "POST",
        "/v1/resolve",
        &Fixture::bearer(OTHER_TOKEN),
        REQUEST,
    ));
    assert_denied(&fixture.tcp("POST", "/v1/resolve", &Fixture::bearer("short"), REQUEST));
    // Right token with another scheme, an empty token and a duplicate header.
    assert_denied(&fixture.tcp(
        "POST",
        "/v1/resolve",
        &[format!("Authorization: Basic {AUTH_TOKEN}")],
        REQUEST,
    ));
    assert_denied(&fixture.tcp(
        "POST",
        "/v1/resolve",
        &["Authorization: Bearer ".into()],
        REQUEST,
    ));
    assert_denied(&fixture.tcp(
        "POST",
        "/v1/resolve",
        &[
            format!("Authorization: Bearer {AUTH_TOKEN}"),
            format!("Authorization: Bearer {AUTH_TOKEN}"),
        ],
        REQUEST,
    ));
    // The agent token of the Proton session is not a broker credential.
    assert_denied(&fixture.tcp(
        "POST",
        "/v1/resolve",
        &Fixture::bearer("pst_example::key"),
        REQUEST,
    ));
    // Health and unknown paths need the token too.
    assert_denied(&fixture.tcp("GET", "/healthz", &[], ""));
    assert_denied(&fixture.tcp("GET", "/livez", &[], ""));
    assert_denied(&fixture.tcp("GET", "/anything", &[], ""));
    assert!(
        !fixture.log().contains("item view"),
        "a denied request reached pass-cli"
    );

    // Correct token.
    let reply = fixture.tcp("POST", "/v1/resolve", &Fixture::bearer(AUTH_TOKEN), REQUEST);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.body, r#"{"value":"edge-secret"}"#);
    assert!(fixture.log().contains("reason=network test"));
    assert_eq!(
        fixture
            .tcp("GET", "/healthz", &Fixture::bearer(AUTH_TOKEN), "")
            .status,
        200
    );
    assert_eq!(
        fixture
            .tcp("POST", "/v1/resolve", &Fixture::bearer(AUTH_TOKEN), "{}")
            .status,
        400
    );
}

#[test]
fn tcp_listener_applies_a_rotated_token_without_restart() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.tcp_command());
    let ok = |token: &str| {
        fixture
            .tcp("POST", "/v1/resolve", &Fixture::bearer(token), REQUEST)
            .status
    };
    assert_eq!(ok(AUTH_TOKEN), 200);

    // Overlap: both tokens work.
    fixture.write_auth_token(&format!("{OTHER_TOKEN}\n{AUTH_TOKEN}"), 0o400);
    assert_eq!(ok(AUTH_TOKEN), 200);
    assert_eq!(ok(OTHER_TOKEN), 200);

    // Retired token stops working.
    fixture.write_auth_token(OTHER_TOKEN, 0o400);
    assert_eq!(ok(AUTH_TOKEN), 401);
    assert_eq!(ok(OTHER_TOKEN), 200);
}

#[test]
fn tcp_listener_denies_every_request_when_the_token_file_becomes_unusable() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.tcp_command());
    let status = |fixture: &Fixture| {
        fixture
            .tcp("POST", "/v1/resolve", &Fixture::bearer(AUTH_TOKEN), REQUEST)
            .status
    };
    assert_eq!(status(&fixture), 200);

    fixture.write_auth_token(AUTH_TOKEN, 0o644);
    assert_eq!(status(&fixture), 503);
    fixture.write_auth_token("", 0o400);
    assert_eq!(status(&fixture), 503);
    fs::remove_file(fixture.root.join("auth-token")).unwrap();
    assert_eq!(status(&fixture), 503);

    // The Unix socket does not depend on the network token.
    assert_eq!(fixture.unix("POST", "/v1/resolve", REQUEST).status, 200);
}

#[test]
fn broker_refuses_to_start_a_network_listener_without_a_usable_token() {
    let fixture = Fixture::new();

    // No token file configured at all.
    let mut command = fixture.command();
    command.env(
        "PROTON_PASS_LISTEN_ADDR",
        format!("127.0.0.1:{}", fixture.port),
    );
    assert!(!fixture.exit_status_of(command).success());
    assert!(fixture.tcp_is_closed());

    // Empty variable counts as not configured.
    let mut command = fixture.command();
    command
        .env(
            "PROTON_PASS_LISTEN_ADDR",
            format!("127.0.0.1:{}", fixture.port),
        )
        .env("PROTON_PASS_AUTH_TOKEN_FILE", "");
    assert!(!fixture.exit_status_of(command).success());
    assert!(fixture.tcp_is_closed());

    for (label, content, mode) in [
        ("empty file", "", 0o400),
        ("short token", "short", 0o400),
        ("world readable", AUTH_TOKEN, 0o644),
        ("group readable", AUTH_TOKEN, 0o440),
        (
            "Proton agent token",
            "pst_agent-token-that-is-long-enough::0123456789abcdef",
            0o400,
        ),
    ] {
        fixture.write_auth_token(content, mode);
        assert!(
            !fixture.exit_status_of(fixture.tcp_command()).success(),
            "{label}"
        );
        assert!(fixture.tcp_is_closed(), "{label}");
    }

    // Missing file.
    fs::remove_file(fixture.root.join("auth-token")).unwrap();
    assert!(!fixture.exit_status_of(fixture.tcp_command()).success());
    assert!(fixture.tcp_is_closed());

    // A malformed address is an error, not a silent fallback to Unix only.
    fixture.write_auth_token(AUTH_TOKEN, 0o400);
    let mut command = fixture.tcp_command();
    command.env("PROTON_PASS_LISTEN_ADDR", "not-an-address");
    assert!(!fixture.exit_status_of(command).success());

    // An unbounded backoff is a configuration error.
    let mut command = fixture.tcp_command();
    command.env("PROTON_PASS_LOGIN_BACKOFF_MAX_SECONDS", "86401");
    assert!(!fixture.exit_status_of(command).success());
    assert!(fixture.tcp_is_closed());
}

#[test]
fn broker_refuses_a_backoff_maximum_below_the_initial_delay() {
    let fixture = Fixture::new();

    for maximum in ["0", "10"] {
        let mut command = fixture.command();
        command
            .env("PROTON_PASS_LOGIN_BACKOFF_SECONDS", "20")
            .env("PROTON_PASS_LOGIN_BACKOFF_MAX_SECONDS", maximum);

        assert!(
            !fixture.exit_status_of(command).success(),
            "maximum {maximum}"
        );
        assert!(!fixture.socket().exists(), "maximum {maximum}");
        assert!(fixture.log().is_empty(), "maximum {maximum}");
    }
}

#[test]
fn group_readable_token_file_needs_the_explicit_opt_in() {
    let mut fixture = Fixture::new();
    fixture.write_auth_token(AUTH_TOKEN, 0o440);

    let mut command = fixture.tcp_command();
    command.env("PROTON_PASS_ALLOW_GROUP_READABLE_SECRETS", "true");
    fixture.start(command);
    assert_eq!(
        fixture
            .tcp("POST", "/v1/resolve", &Fixture::bearer(AUTH_TOKEN), REQUEST)
            .status,
        200
    );

    // Group write stays forbidden even with the opt-in.
    fixture.write_auth_token(AUTH_TOKEN, 0o460);
    assert_eq!(
        fixture
            .tcp("POST", "/v1/resolve", &Fixture::bearer(AUTH_TOKEN), REQUEST)
            .status,
        503
    );
}

#[test]
fn default_configuration_stays_unix_socket_only_and_unauthenticated() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.command());

    assert!(fixture.tcp_is_closed());
    let reply = fixture.unix("POST", "/v1/resolve", REQUEST);
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, r#"{"value":"edge-secret"}"#);
    assert_eq!(fixture.unix("GET", "/livez", "").status, 200);

    // A token file without a listen address does not open a port.
    fixture.terminate();
    let mut command = fixture.command();
    command.env(
        "PROTON_PASS_AUTH_TOKEN_FILE",
        fixture.root.join("auth-token"),
    );
    fixture.start(command);
    assert!(fixture.tcp_is_closed());
}

#[test]
fn unix_socket_stays_open_beside_the_authenticated_tcp_listener() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.tcp_command());

    // The local socket has its own filesystem boundary; probes use it.
    assert_eq!(fixture.unix("POST", "/v1/resolve", REQUEST).status, 200);
    let healthcheck = |arguments: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_proton-pass-broker"))
            .env_clear()
            .env("PROTON_PASS_SOCKET", fixture.socket())
            .arg("healthcheck")
            .args(arguments)
            .status()
            .unwrap()
    };
    assert!(healthcheck(&[]).success());
    assert!(healthcheck(&["--live"]).success());
}

#[test]
fn liveness_check_passes_while_the_session_is_unhealthy() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.command());
    // Break the session and the login so that the broker turns unhealthy.
    fs::remove_file(fixture.root.join("agent-token")).unwrap();
    fs::write(fixture.root.join("agent-token"), "invalid\n").unwrap();
    fs::set_permissions(
        fixture.root.join("agent-token"),
        fs::Permissions::from_mode(0o400),
    )
    .unwrap();
    fs::remove_file(fixture.root.join("state")).unwrap();
    assert_ne!(
        fixture.unix("POST", "/v1/resolve", REQUEST).status,
        200,
        "resolve must fail without a session"
    );
    fixture.wait_until(|| !fixture.healthy());

    let run = |arguments: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_proton-pass-broker"))
            .env_clear()
            .env("PROTON_PASS_SOCKET", fixture.socket())
            .arg("healthcheck")
            .args(arguments)
            .status()
            .unwrap()
    };
    assert!(
        !run(&[]).success(),
        "readiness must report the broken session"
    );
    assert!(
        run(&["--live"]).success(),
        "liveness must not depend on the session"
    );
}

#[test]
fn unix_socket_authenticates_at_startup_with_periodic_checks_disabled() {
    let mut fixture = Fixture::new();
    let mut command = fixture.command();
    command
        .env("PROTON_PASS_SESSION_CHECK_SECONDS", "0")
        .env("PROTON_PASS_LOGIN_BACKOFF_MAX_SECONDS", "0");
    fixture.start(command);

    let log = fixture.log();
    assert_eq!(count(&log, "login"), 1);
    assert_eq!(count(&log, "probe\n"), 2);
    assert_eq!(fixture.unix("POST", "/v1/resolve", REQUEST).status, 200);
}

#[test]
fn periodic_session_checks_continue_during_a_login_backoff() {
    let mut fixture = Fixture::new();
    fs::write(fixture.root.join("login-fails"), "").unwrap();
    let mut command = fixture.tcp_command();
    command
        .env("PROTON_PASS_LOGIN_BACKOFF_SECONDS", "300")
        .env("PROTON_PASS_SESSION_CHECK_SECONDS", "1");
    fixture.child = Some(command.spawn().unwrap());

    fixture.wait_until(|| fixture.log().contains("attempt failed"));
    fixture.wait_until(|| count(&fixture.log(), "probe\n") >= 2);
    assert!(!fixture.healthy());

    // A session that becomes usable can restore readiness during the delay
    // without initiating a second login.
    fs::write(fixture.root.join("state"), "").unwrap();
    fixture.wait_until(|| fixture.healthy());
    let log = fixture.log();
    assert_eq!(count(&log, "attempt start"), 1, "{log}");
    assert_eq!(count(&log, "login\n"), 0, "{log}");
}

#[test]
fn background_authentication_retries_before_the_next_session_check() {
    let mut fixture = Fixture::new();
    let fail_login = fixture.root.join("login-fails");
    fs::write(&fail_login, "").unwrap();
    let mut command = fixture.tcp_command();
    command
        .env("PROTON_PASS_LOGIN_BACKOFF_SECONDS", "1")
        .env("PROTON_PASS_SESSION_CHECK_SECONDS", "300");
    fixture.child = Some(command.spawn().unwrap());
    fixture.wait_until(|| fixture.log().contains("attempt failed"));
    assert!(!fixture.healthy());
    fs::remove_file(fail_login).unwrap();
    fixture.wait_until(|| fixture.healthy());
    assert_eq!(count(&fixture.log(), "login"), 1);
}

#[test]
fn background_authentication_retries_a_failed_request_recovery() {
    let mut fixture = Fixture::new();
    let mut command = fixture.tcp_command();
    command
        .env("PROTON_PASS_LOGIN_BACKOFF_SECONDS", "1")
        .env("PROTON_PASS_SESSION_CHECK_SECONDS", "300");
    fixture.start(command);

    let fail_login = fixture.root.join("login-fails");
    fs::write(&fail_login, "").unwrap();
    fs::remove_file(fixture.root.join("state")).unwrap();
    assert_eq!(
        fixture
            .tcp("POST", "/v1/resolve", &Fixture::bearer(AUTH_TOKEN), REQUEST)
            .status,
        502
    );
    assert!(!fixture.healthy());
    fs::remove_file(fail_login).unwrap();
    fixture.wait_until(|| fixture.healthy());
    assert_eq!(count(&fixture.log(), "attempt failed"), 1);
    assert_eq!(count(&fixture.log(), "login"), 2);
}

#[test]
fn background_authentication_retries_when_the_recovered_session_fails_again() {
    let mut fixture = Fixture::new();
    let mut command = fixture.tcp_command();
    command
        .env("PROTON_PASS_LOGIN_BACKOFF_SECONDS", "1")
        .env("PROTON_PASS_SESSION_CHECK_SECONDS", "300");
    fixture.start(command);

    // Invalidate the current session, then lose the new one on the retried
    // lookup. A Service won't direct a second request to an unready pod.
    fs::remove_file(fixture.root.join("state")).unwrap();
    fs::write(fixture.root.join("invalidate-on-lookup"), "").unwrap();
    let reply = fixture.tcp("POST", "/v1/resolve", &Fixture::bearer(AUTH_TOKEN), REQUEST);

    assert_eq!(reply.status, 502);
    assert_eq!(count(&fixture.log(), "login\n"), 2);
    assert!(!fixture.healthy());
    fixture.wait_until(|| fixture.healthy());
    assert_eq!(count(&fixture.log(), "login\n"), 3);
    assert_eq!(fixture.unix("POST", "/v1/resolve", REQUEST).status, 200);
}

#[test]
fn tcp_resolve_times_out_an_incomplete_request_body() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.tcp_command());
    let mut stream = TcpStream::connect(("127.0.0.1", fixture.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    let request = format!(
        "POST /v1/resolve HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {AUTH_TOKEN}\r\nContent-Length: {}\r\n\r\n",
        REQUEST.len()
    );
    stream.write_all(request.as_bytes()).unwrap();

    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 408 "), "unexpected HTTP status");
    assert!(!fixture.log().contains("item view"));
}

#[test]
fn unix_socket_can_finish_a_request_body_after_the_tcp_deadline() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.tcp_command());
    let mut stream = UnixStream::connect(fixture.socket()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(11)))
        .unwrap();
    let request = format!(
        "POST /v1/resolve HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nExpect: 100-continue\r\nContent-Length: {}\r\n\r\n",
        REQUEST.len()
    );
    stream.write_all(request.as_bytes()).unwrap();

    // Wait until the broker starts reading the body before withholding it.
    let mut interim = [0; b"HTTP/1.1 100 Continue\r\n\r\n".len()];
    stream.read_exact(&mut interim).unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    let mut byte = [0];
    let error = stream
        .read(&mut byte)
        .expect_err("reply before the Unix body arrived");
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ));

    stream.write_all(REQUEST.as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200 "), "unexpected HTTP status");
    assert!(reply.ends_with(r#"{"value":"edge-secret"}"#));
}

#[test]
fn missing_item_does_not_make_a_valid_session_unready() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.tcp_command());
    fs::write(fixture.root.join("pause-probe"), "").unwrap();
    let socket = fixture.socket();
    let lookup = std::thread::spawn(move || {
        let stream = UnixStream::connect(socket).unwrap();
        let missing = REQUEST.replace("/FIELD", "/MISSING");
        exchange(stream, "POST", "/v1/resolve", &[], &missing).unwrap()
    });
    fixture.wait_until(|| fixture.log().contains("probe waiting"));
    let healthy_during_probe = fixture.healthy();
    fs::write(fixture.root.join("release-probe"), "").unwrap();
    assert_eq!(lookup.join().unwrap().status, 502);
    assert!(healthy_during_probe);
    assert!(fixture.healthy());
}

#[test]
fn missing_item_after_recovery_keeps_the_new_session_ready() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.tcp_command());
    fs::remove_file(fixture.root.join("state")).unwrap();

    let missing = REQUEST.replace("/FIELD", "/MISSING");
    let reply = fixture.tcp(
        "POST",
        "/v1/resolve",
        &Fixture::bearer(AUTH_TOKEN),
        &missing,
    );
    assert_eq!(reply.status, 502);
    assert_eq!(count(&fixture.log(), "login"), 2);
    assert!(fixture.healthy(), "the recovered session is usable");
}

fn count(log: &str, needle: &str) -> usize {
    log.matches(needle).count()
}

#[test]
fn sigterm_logs_out_only_when_configured_and_removes_the_socket() {
    let mut fixture = Fixture::new();
    let mut command = fixture.tcp_command();
    command.env("PROTON_PASS_LOGOUT_ON_SHUTDOWN", "true");
    fixture.start(command);
    assert_eq!(count(&fixture.log(), "login"), 1);

    let status = fixture.terminate();
    assert!(status.success(), "{status:?}");
    assert_eq!(count(&fixture.log(), "logout --force"), 1);
    assert!(!fixture.socket().exists());
    assert!(fixture.tcp_is_closed());

    // Default: shutdown keeps the session (Unix-socket users keep theirs).
    let mut fixture = Fixture::new();
    fixture.start(fixture.command());
    let status = fixture.terminate();
    assert!(status.success(), "{status:?}");
    assert_eq!(count(&fixture.log(), "logout"), 0);
    assert!(Path::new(&fixture.root.join("state")).exists());
}

#[test]
fn sigterm_lets_an_in_flight_request_finish() {
    let mut fixture = Fixture::new();
    fixture.start(fixture.tcp_command());
    fs::write(fixture.root.join("slow"), "").unwrap();

    let port = fixture.port;
    let request = std::thread::spawn(move || {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        exchange(
            stream,
            "POST",
            "/v1/resolve",
            &Fixture::bearer(AUTH_TOKEN),
            REQUEST,
        )
    });
    fixture.wait_until(|| fixture.log().contains("item view"));

    let status = fixture.terminate();
    assert!(status.success(), "{status:?}");
    let reply = request.join().unwrap().expect("reply before shutdown");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.body, r#"{"value":"edge-secret"}"#);
}

#[test]
fn client_disconnect_does_not_cancel_session_recovery_or_its_backoff() {
    let mut fixture = Fixture::new();
    let mut command = fixture.command();
    command.env("PROTON_PASS_LOGIN_BACKOFF_SECONDS", "300");
    fixture.start(command);

    // The session is lost and every login takes 1 s, then fails.
    fs::write(fixture.root.join("login-fails"), "").unwrap();
    fs::remove_file(fixture.root.join("state")).unwrap();

    // Each client gives up long before the login ends, like an ESO timeout.
    for _ in 0..3 {
        let mut stream = UnixStream::connect(fixture.socket()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let request = format!(
            "POST /v1/resolve HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{REQUEST}",
            REQUEST.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut buffer = [0u8; 256];
        assert!(
            stream.read(&mut buffer).is_err(),
            "reply before the login ended"
        );
    }
    fixture.wait_until(|| fixture.log().contains("attempt failed"));
    sleep(Duration::from_millis(1500));

    // The first recovery runs to its end and starts the backoff; the other
    // requests do not start another login.
    let log = fixture.log();
    assert_eq!(count(&log, "attempt start"), 1, "{log}");
    assert_eq!(count(&log, "attempt failed"), 1, "{log}");
}

#[test]
fn second_signal_ends_the_drain_at_once() {
    let mut fixture = Fixture::new();
    let mut command = fixture.command();
    command.env("PROTON_PASS_LOGOUT_ON_SHUTDOWN", "true");
    fixture.start(command);
    fs::write(fixture.root.join("slow"), "").unwrap();

    let socket = fixture.socket();
    let request = std::thread::spawn(move || {
        let stream = UnixStream::connect(socket).unwrap();
        exchange(stream, "POST", "/v1/resolve", &[], REQUEST)
    });
    // Let the lookup start; the fake pass-cli sleeps 1 s before it answers.
    sleep(Duration::from_millis(200));

    let child = fixture.child.take().unwrap();
    let pid = child.id().to_string();
    let started = Instant::now();
    for _ in 0..2 {
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        sleep(Duration::from_millis(50));
    }
    fixture.child = Some(child);
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = fixture.child.as_mut().unwrap().try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "broker ignored the second signal"
        );
        sleep(Duration::from_millis(10));
    };
    fixture.child = None;
    assert!(status.success(), "{status:?}");
    // The in-flight lookup needs 1 s; the second signal ends the wait earlier.
    assert!(
        started.elapsed() < Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(count(&fixture.log(), "logout"), 0, "logout must be skipped");
    let _ = request.join();
}
