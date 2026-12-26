//! Serve the smoke client a fresh install with a broken (or working) web app.
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const INDEX: &str = r#"<!doctype html><script type="module" crossorigin src="/assets/index-test.js"></script><div id="root"></div>"#;

fn smoke(index: &str, js: (u16, &str, &str)) -> Result<(), String> {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_eex-release-smoke"))
        .args([
            "web",
            "--gateway",
            &format!("http://{}", server.local_addr().unwrap()),
        ])
        .args(["--expect-release", "v1.2.3", "--timeout", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("smoke client hung");
        }
        let Ok((mut conn, _)) = server.accept() else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        // Accepted sockets inherit the listener's nonblocking mode on macOS.
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut headers = BufReader::new(&conn).lines();
        let request = headers.next().unwrap().unwrap();
        for line in headers {
            if line.unwrap().is_empty() {
                break;
            }
        }
        let (status, mime, body) = match request.split_whitespace().nth(1).unwrap() {
            "/api/health" => (200, "application/json", r#"{"ok":true}"#),
            "/api/version" => (200, "application/json", r#"{"release":"v1.2.3"}"#),
            "/" => (200, "text/html", index),
            "/assets/index-test.js" => js,
            _ => panic!("unexpected request {request}"),
        };
        write!(conn, "HTTP/1.1 {status} Test\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    output
        .status
        .success()
        .then_some(())
        .ok_or_else(|| String::from_utf8(output.stderr).unwrap())
}

#[test]
fn requires_a_real_same_origin_module_before_claiming() {
    let ok = (200, "text/javascript; charset=utf-8", "window.app = true");
    smoke(INDEX, ok).unwrap();
    for page in [
        "<!doctype html>compiled without the web app",
        &INDEX.replace("/assets/", "https://example.invalid/assets/"),
        &INDEX.replace("id=\"root\"", "id=\"other\""),
    ] {
        assert!(smoke(page, ok).unwrap_err().contains("web app"));
    }
    for broken in [
        (404, "text/plain", "missing"),
        (200, "text/html", INDEX),
        (200, "application/javascript", INDEX),
        (200, "application/javascript", ""),
    ] {
        assert!(
            smoke(INDEX, broken)
                .unwrap_err()
                .contains("/assets/index-test.js")
        );
    }
}
