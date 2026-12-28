//! 실제 `aam-service` 실행 파일로 무중단 교대를 시험한다. 임시 HOME·AAM_HOME과 빈 포트만 쓰므로 이 기기의 Ojak과 섞이지 않는다.
#![cfg(unix)]
use aam_protocol::{call, ApiError, Paths};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// omp 대역. `auth-gateway serve`는 응답을 흘려보내는 계정 중계, `broker <port>`는 로그인 목록이다.
const FAKE_OMP: &str = r#"#!/usr/bin/env python3
import http.server, json, os, sys, threading, time, urllib.error, urllib.request
broker = sys.argv[1] == "broker"
port = int(sys.argv[2]) if broker else int(next(a for a in sys.argv if a.startswith("--bind=")).rsplit(":", 1)[1])
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def reply(self, value):
        b = json.dumps(value).encode()
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.send_header("Connection", "close"); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        rows = [{"id": i, "provider": "anthropic", "identityKey": f"email:{n}@example.test|org:o", "credential": {"type": "oauth"}} for i, n in enumerate("ab")]
        self.reply({"credentials": rows} if broker else {"data": []})
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if broker: return self.reply({})
        long = b'"long' in body
        self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.send_header("Connection", "close"); self.end_headers()
        for i in range(60 if long else 1):
            self.wfile.write(b'data: {"type":"text_delta","delta":"%d-%d"}\n\n' % (os.getpid(), i)); self.wfile.flush()
            if long: time.sleep(0.05)
        self.wfile.write(b'data: {"type":"done","message":{"usage":{"input":1000,"output":100,"cacheRead":0,"cacheWrite":0}}}\n\n')
def follow(url, token):
    # 실제 gateway처럼 로그인 목록을 long-poll한다. 끊기면 바로 다시 묻고, 오류 답은 기록한다.
    tag = None
    while True:
        try:
            headers = {"Authorization": "Bearer " + token, **({"If-None-Match": tag} if tag else {})}
            with urllib.request.urlopen(urllib.request.Request(url + "/v1/snapshot?wait=5000", headers=headers), timeout=40) as reply:
                tag = reply.headers.get("ETag"); reply.read()
        except urllib.error.HTTPError as error:
            if error.code != 304:
                with open(os.path.join(os.path.dirname(os.path.abspath(sys.argv[0])), "poll-errors"), "a") as log: log.write(f"{time.time():.2f} {error.code} {error.read()[:200]!r}\n")
            time.sleep(0.1)
        except Exception: time.sleep(0.05)
url = os.environ.get("OMP_AUTH_BROKER_URL", "")
if "/native/" in url: threading.Thread(target=follow, args=(url, os.environ["OMP_AUTH_BROKER_TOKEN"]), daemon=True).start()
class S(http.server.ThreadingHTTPServer):
    request_queue_size = 256
S(("127.0.0.1", port), H).serve_forever()
"#;

struct Rig {
    root: PathBuf,
    program: PathBuf,
    paths: Paths,
    bridge: u16,
    supervisor: Child,
    broker: Child,
}
impl Drop for Rig {
    fn drop(&mut self) {
        let gateways = self.gateways();
        let _ = self.supervisor.kill();
        let _ = self.supervisor.wait();
        let _ = self.broker.kill();
        let _ = self.broker.wait();
        for pid in gateways {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn free_block() -> u16 {
    // 연달아 빈 12개: 브릿지, broker, gateway 10개.
    (20_000u16..60_000).step_by(37).skip(std::process::id() as usize % 500)
        .find(|first| (0..12).all(|offset| TcpListener::bind(("127.0.0.1", first + offset)).is_ok()))
        .unwrap()
}

fn wait(what: &str, limit: u64, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(limit);
    while !done() {
        assert!(Instant::now() < until, "기다리다 끝남: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Rig {
    fn start() -> Self {
        let root = std::env::temp_dir().join(format!("ojak-ho-{}", &aam_protocol::new_id()[..8]));
        let (user, home) = (root.join("u"), root.join("a"));
        fs::create_dir_all(user.join(".omp")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        let first = free_block();
        fs::write(home.join("ports.json"), json!({"version": 1, "bridge": first, "broker": first + 1, "gatewayFirst": first + 2, "gatewayLast": first + 11, "gateway_first": first + 2, "gateway_last": first + 11}).to_string()).unwrap();
        fs::write(home.join("bridge.json"), r#"{"enabled":true}"#).unwrap();
        for name in ["auth-broker.token", "auth-gateway.token"] {
            fs::write(user.join(".omp").join(name), "test-token").unwrap();
        }
        let omp = root.join("omp");
        fs::write(&omp, FAKE_OMP).unwrap();
        fs::set_permissions(&omp, fs::Permissions::from_mode(0o755)).unwrap();
        let program = root.join("aam-service");
        fs::copy(env!("CARGO_BIN_EXE_aam-service"), &program).unwrap();
        let broker = Command::new(&omp).args(["broker", &(first + 1).to_string()]).spawn().unwrap();
        wait("broker", 10, || TcpStream::connect(("127.0.0.1", first + 1)).is_ok());
        let log = fs::File::create(root.join("log")).unwrap();
        let supervisor = Command::new(&program)
            .env_clear()
            .envs([("HOME", user.as_os_str()), ("AAM_HOME", home.as_os_str()), ("OMP_NATIVE_BIN", omp.as_os_str())])
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("TMPDIR", std::env::temp_dir())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        // 소켓 경로는 AAM_HOME에서 정해진다.
        let paths = {
            static ENV: Mutex<()> = Mutex::new(());
            let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
            std::env::set_var("AAM_HOME", &home);
            Paths::discover().unwrap()
        };
        let rig = Self { root, program, paths, bridge: first, supervisor, broker };
        // 포트가 열리자마자 요청을 보낸다. 가짜 gateway가 뜨기 전까지의 답을 모은다.
        let (port, home) = (rig.bridge, rig.paths.clone());
        let cold = std::thread::spawn(move || {
            let mut replies = Vec::new();
            while !replies.last().is_some_and(|reply: &String| reply.contains(r#""type":"done""#)) && replies.len() < 2000 {
                match stream(port, &home, "cold") {
                    Ok(reply) => replies.push(reply),
                    Err(reply) if reply.starts_with("HTTP/") => replies.push(reply),
                    Err(_) => {}
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            replies
        });
        let until = Instant::now() + Duration::from_secs(30);
        while rig.gateways().len() != 2 {
            assert!(Instant::now() < until, "{:?}\n{:?}\n{}", rig.gateways(), rig.rpc("bridge.status").map(|status| (status["error"].clone(), status["gateways"].clone())), rig.log());
            std::thread::sleep(Duration::from_millis(50));
        }
        wait("stream", 30, || rig.stream("warm").is_ok());
        // 막 켜진 서비스는 요청을 끝내지 않고 기다리게 한다.
        let cold = cold.join().unwrap();
        assert!(cold.iter().all(|reply| reply.contains("admission_wait") || reply.contains(r#""type":"done""#)), "{cold:#?}");
        assert!(cold.iter().any(|reply| reply.contains("admission_wait")), "켜지는 순간을 보지 못했다");
        rig
    }
    fn log(&self) -> String {
        fs::read_to_string(self.root.join("log")).unwrap_or_default()
    }
    fn rpc(&self, method: &str) -> Result<Value, ApiError> {
        call(&self.paths, method, json!({}))
    }
    fn started_at(&self) -> i64 {
        self.rpc("status.read").ok().and_then(|status| status["serviceStartedAt"].as_i64()).unwrap_or(0)
    }
    fn children(&self, parent: u32) -> Vec<u32> {
        let out = Command::new("pgrep").args(["-P", &parent.to_string()]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().filter_map(|line| line.trim().parse().ok()).collect()
    }
    /// 떠 있는 계정 중계의 PID(포트로 찾는다).
    fn gateways(&self) -> Vec<u32> {
        let out = Command::new("pgrep").args(["-f", &format!("{} auth-gateway", self.root.join("omp").display())]).output().unwrap();
        let mut pids: Vec<u32> = String::from_utf8_lossy(&out.stdout).lines().filter_map(|line| line.trim().parse().ok()).collect();
        pids.sort_unstable();
        pids
    }
    /// 모델 요청 하나를 끝까지 받는다. 정상 종료 이벤트가 없으면 실패다.
    fn stream(&self, session: &str) -> Result<String, String> {
        stream(self.bridge, &self.paths, session)
    }
    fn handoff(&self) {
        let before = self.started_at();
        assert_eq!(self.rpc("service.handoff").unwrap()["accepted"], true);
        wait("handoff", 60, || self.started_at() > before);
    }
}

fn stream(port: u16, paths: &Paths, session: &str) -> Result<String, String> {
    let token = fs::read_to_string(paths.bridge_token()).map_err(|error| error.to_string())?;
    let body = json!({"modelId": "claude-test", "options": {"model": {"id": "claude-test", "provider": "anthropic"}, "sessionId": session}}).to_string();
    let mut client = TcpStream::connect(("127.0.0.1", port)).map_err(|error| format!("connect: {error}"))?;
    client.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
    write!(client, "POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nX-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
        .map_err(|error| format!("write: {error}"))?;
    let mut text = String::new();
    client.read_to_string(&mut text).map_err(|error| format!("read: {error} after {text:?}"))?;
    if text.starts_with("HTTP/1.") && text.contains(" 200 ") && text.contains(r#""type":"done""#) { Ok(text) } else { Err(text) }
}

/// 짧은 요청·긴 응답·RPC를 계속 보내며 `during`을 실행하고, 실패를 모두 모은다.
fn under_load(rig: &Rig, during: impl FnOnce()) -> (usize, usize) {
    let stop = Arc::new(AtomicBool::new(false));
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
    let (short, long) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let workers: Vec<_> = (0..14)
        .map(|index| {
            let (stop, failures, short, long, paths, port) = (Arc::clone(&stop), Arc::clone(&failures), Arc::clone(&short), Arc::clone(&long), rig.paths.clone(), rig.bridge);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let result = match index {
                        0 | 1 => call(&paths, "status.read", json!({"observe": false})).map(|_| ()).map_err(|error| format!("rpc {}", error.code)),
                        2..=5 => stream(port, &paths, &format!("short-{index}")).map(|_| { short.fetch_add(1, Ordering::SeqCst); }),
                        _ => stream(port, &paths, &format!("long-{index}")).map(|_| { long.fetch_add(1, Ordering::SeqCst); }),
                    };
                    if let Err(error) = result {
                        failures.lock().unwrap().push(format!("{index}: {error}"));
                    }
                    if index < 6 { std::thread::sleep(Duration::from_millis(5)) }
                }
            })
        })
        .collect();
    during();
    stop.store(true, Ordering::SeqCst);
    for worker in workers {
        worker.join().unwrap();
    }
    let failures = failures.lock().unwrap();
    assert!(failures.is_empty(), "끊긴 요청 {}건: {:#?}\n{}", failures.len(), &failures[..failures.len().min(5)], rig.log());
    (short.load(Ordering::SeqCst), long.load(Ordering::SeqCst))
}

/// 요청이 쉬지 않고 오가는 동안 여러 번 교대해도 하나도 끊기지 않고, 계정 중계는 같은 프로세스를 이어 쓴다.
#[test]
fn repeated_handoffs_drop_nothing_and_keep_the_same_gateways() {
    let rig = Rig::start();
    let gateways = rig.gateways();
    let supervisor = rig.supervisor.id();
    let (short, long) = under_load(&rig, || {
        for _ in 0..3 {
            rig.handoff();
            // 시험 기간이 끝나 예전 작업자가 물러나고 관리자도 새 실행 파일로 바뀔 때까지.
            std::thread::sleep(Duration::from_secs(12));
        }
    });
    eprintln!("교대 3회 · 짧은 요청 {short} · 긴 응답 {long} · 실패 0");
    assert!(short > 100 && long > 20, "{short} {long}");
    assert_eq!(rig.gateways(), gateways, "계정 중계를 다시 띄우지 않는다");
    wait("예전 작업자 퇴근", 20, || rig.children(supervisor).len() == 1);
    assert_eq!(rig.log().matches("handoff active").count(), 3, "{}", rig.log());
    assert!(!rig.log().contains("exec failed"), "{}", rig.log());
}

/// 실행되지 않는 새 버전은 투입되지 않는다. 예전 버전이 계속 일하고, 고친 뒤에는 교대된다.
#[test]
fn a_broken_new_version_never_takes_over() {
    let rig = Rig::start();
    let before = rig.started_at();
    let good = fs::read(&rig.program).unwrap();
    let replace = |bytes: &[u8]| {
        let next = rig.program.with_extension("next");
        fs::write(&next, bytes).unwrap();
        fs::set_permissions(&next, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(&next, &rig.program).unwrap();
    };
    under_load(&rig, || {
        replace(b"#!/bin/sh\nexit 3\n");
        rig.rpc("service.handoff").unwrap();
        wait("중단 기록", 20, || rig.log().contains("handoff aborted stage=Preparing"));
        assert_eq!(rig.started_at(), before, "예전 버전이 그대로 일한다");
        replace(&good);
        rig.handoff();
    });
}

/// 새 버전이 일을 맡은 직후 죽으면 예전 버전이 되찾는다. 그 순간 새 버전이 쥔 요청만 끊긴다.
#[test]
fn the_old_version_takes_back_when_the_new_one_dies_at_once() {
    let rig = Rig::start();
    let gateways = rig.gateways();
    let before = rig.started_at();
    let old = rig.children(rig.supervisor.id());
    rig.handoff();
    let new: Vec<u32> = rig.children(rig.supervisor.id()).into_iter().filter(|pid| !old.contains(pid)).collect();
    assert_eq!(new.len(), 1, "{new:?}");
    unsafe { libc::kill(new[0] as i32, libc::SIGKILL) };
    wait("되찾기", 10, || rig.started_at() == before);
    under_load(&rig, || std::thread::sleep(Duration::from_secs(1)));
    assert_eq!(rig.gateways(), gateways);
    // 되찾은 뒤에도 다시 교대할 수 있다.
    under_load(&rig, || rig.handoff());
}

/// 작업자가 갑자기 죽어도 연결 자리는 남아, 다시 뜬 작업자가 기다리던 요청을 받는다.
#[test]
fn requests_wait_for_a_crashed_worker_to_come_back() {
    let rig = Rig::start();
    let gateways = rig.gateways();
    let worker = rig.children(rig.supervisor.id());
    unsafe { libc::kill(worker[0] as i32, libc::SIGKILL) };
    rig.stream("short-after-crash").unwrap();
    assert_eq!(rig.gateways(), gateways, "계정 중계를 이어 쓴다");
    assert!(Path::new(&rig.paths.socket).exists());
}
