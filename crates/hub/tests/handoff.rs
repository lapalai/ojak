//! 실제 `aam-hub` 실행 파일이 요청을 받는 동안 버전을 바꿔도 연결이 끊기지 않는지 본다.
#![cfg(unix)]
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

fn worker(port: u16) -> Result<u64, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(|error| error.to_string())?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(b"GET /hub/v1/healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").map_err(|error| error.to_string())?;
    let mut text = String::new();
    stream.read_to_string(&mut text).map_err(|error| error.to_string())?;
    let body: serde_json::Value = serde_json::from_str(text.split_once("\r\n\r\n").ok_or("no body")?.1).map_err(|error| error.to_string())?;
    body["worker"].as_u64().ok_or(text)
}

#[test]
fn the_hub_changes_version_without_refusing_a_connection() {
    let home = std::env::temp_dir().join(format!("ojak-hub-ho-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let ports: Vec<u16> = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap()).iter().map(|l| l.local_addr().unwrap().port()).collect();
    let mut supervisor = Command::new(env!("CARGO_BIN_EXE_aam-hub"))
        .args(["serve", "--port", &ports[0].to_string(), "--claim-port", &ports[1].to_string()])
        .env("HOME", &home)
        .env("AAM_HOME", &home)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let port = ports[0];
    let until = Instant::now() + Duration::from_secs(20);
    while worker(port).is_err() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(50));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let clients: Vec<_> = (0..8)
        .map(|_| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut count = 0;
                while !stop.load(Ordering::SeqCst) {
                    worker(port).unwrap();
                    count += 1;
                }
                count
            })
        })
        .collect();
    for _ in 0..2 {
        let before = worker(port).unwrap();
        // SAFETY: 이 테스트가 띄운 관리자에게만 보낸다.
        unsafe { libc::kill(supervisor.id() as i32, libc::SIGHUP) };
        let until = Instant::now() + Duration::from_secs(20);
        while worker(port).unwrap() == before {
            assert!(Instant::now() < until, "교대되지 않았다");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_secs(11));
    }
    stop.store(true, Ordering::SeqCst);
    let served: usize = clients.into_iter().map(|client| client.join().unwrap()).sum();
    assert!(served > 100, "{served}");
    supervisor.kill().unwrap();
    supervisor.wait().unwrap();
    // 관리자가 죽으면 작업자도 따라 끝나 포트를 놓는다.
    let until = Instant::now() + Duration::from_secs(5);
    while TcpStream::connect(("127.0.0.1", port)).is_ok() {
        assert!(Instant::now() < until, "주인 없는 작업자가 남았다");
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_dir_all(home);
}
