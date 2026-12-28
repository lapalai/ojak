//! 이 기기의 로컬 토큰 사용량을 허브로 올리는 백그라운드 작업.
//!
//! - 허브 클라이언트(`hub-client.json` 있음)이면 색인을 갱신한 뒤 `sync_dirty`의 행을 `POST /hub/v1/usage`로 올린다.
//! - 허브 기기(`hub.json` 있음)이면 색인 갱신만 한다. 허브 자기 사용량은 허브가 같은 색인을 읽어 합친다.
//! - 둘 다 아니면 아무것도 하지 않는다. 집계 코어와 색인 잠금은 `aam-usage` crate다.
//!
//! 성공한 묶음만 보낼 목록에서 뺀다. 실패하면 그 회차는 거기서 멈추고 행은 그대로 남아 다음 회차에 다시 간다.
//! 로그에는 오류 코드 한 줄만 남기고 본문·경로·키는 넣지 않는다.

use crate::bridge::hub::{hub_post_usage, is_hub_host, read_hub_client, HubClient};
use aam_protocol::{ApiError, Paths};
use parking_lot::Mutex;
use serde_json::json;
use std::time::Duration;

/// 서비스를 켠 뒤 첫 회차까지, 그리고 회차 사이의 간격.
const FIRST_DELAY: Duration = Duration::from_secs(60);
const INTERVAL: Duration = Duration::from_secs(300);
/// 한 회차에서 색인 갱신에 쓰는 최대 시간.
const REFRESH_MAX: Duration = Duration::from_secs(120);
/// 허브가 한 번에 받는 최대 행 수(계약).
const BATCH_ROWS: usize = 4000;
/// 한 회차가 올리는 최대 묶음 수. 남은 행은 다음 회차에 올린다.
const MAX_BATCHES: usize = 60;

pub(crate) fn start(service: std::sync::Arc<crate::Service>) {
    let spawned = std::thread::Builder::new().name("ojak-usage-sync".into()).spawn(move || {
        std::thread::sleep(FIRST_DELAY);
        loop {
            // 교대로 물러난 서비스는 새로 시작하지 않는다. 겹쳐 돌아도 색인은 자체 잠금이, 전송은 덮어쓰기가 지킨다.
            if !service.quiesce.stopped() { run_cycle(&service.paths); }
            std::thread::sleep(INTERVAL);
        }
    });
    // 부가 기능이다. 스레드를 만들지 못해도 서비스는 계속 돈다.
    drop(spawned);
}

fn run_cycle(paths: &Paths) {
    let hub = read_hub_client(paths);
    if hub.is_none() && !is_hub_host(paths) {
        return;
    }
    match aam_usage::refresh_until_idle(paths, REFRESH_MAX) {
        // 앱이 읽는 중이면 이번에는 갱신하지 않고 지금까지의 색인을 올린다.
        Ok(()) | Err(aam_usage::UsageError::Busy) => {}
        Err(error) => return log_once(&error.to_string()),
    }
    let Some(hub) = hub else { return };
    match upload(paths, &hub, BATCH_ROWS, MAX_BATCHES, hub_post_usage) {
        Ok(()) => log_clear(),
        Err(error) => log_once(&error.code),
    }
}

/// 보낼 행을 `batch_rows`개씩 최대 `max_batches` 묶음 올린다. 묶음 하나가 실패하면 즉시 멈춘다.
fn upload(
    paths: &Paths,
    hub: &HubClient,
    batch_rows: usize,
    max_batches: usize,
    send: impl Fn(&HubClient, &serde_json::Value) -> Result<(), ApiError>,
) -> Result<(), ApiError> {
    for _ in 0..max_batches {
        let Some(batch) = aam_usage::take_sync_batch(paths, batch_rows) else { return Ok(()) };
        let body = json!({"v": 1, "reset": batch.reset, "rows": batch.rows});
        send(hub, &body)?;
        aam_usage::ack_sync(paths, &batch).map_err(|error| ApiError::new(&error.to_string(), "사용량 색인을 갱신하지 못했어요."))?;
    }
    Ok(())
}

/// 같은 오류가 반복되면 처음 한 번만 남긴다. 성공하면 다시 남길 수 있게 지운다.
static LAST_LOGGED: Mutex<Option<String>> = Mutex::new(None);
fn log_once(code: &str) {
    let mut last = LAST_LOGGED.lock();
    if last.as_deref() != Some(code) {
        eprintln!("usage-sync: {code}");
        *last = Some(code.to_owned());
    }
}
fn log_clear() {
    *LAST_LOGGED.lock() = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::{
        fs,
        io::{Read, Write},
        net::TcpListener,
        sync::Arc,
    };

    /// 허브처럼 `x-ojak-hub` 표시를 단 응답을 순서대로 돌려주는 가짜 서버. 받은 요청 본문을 모은다.
    fn fake_hub(statuses: Vec<u16>) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        std::thread::spawn(move || {
            for status in statuses {
                let Ok((mut stream, _)) = listener.accept() else { return };
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0u8; 8192];
                let body = loop {
                    let n = stream.read(&mut chunk).unwrap();
                    bytes.extend_from_slice(&chunk[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                        let length = head.lines().find_map(|line| line.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break bytes[end + 4..end + 4 + length].to_vec();
                        }
                    }
                    if n == 0 {
                        break Vec::new();
                    }
                };
                sink.lock().push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                let payload = if status == 200 { r#"{"ok":true,"stored":0}"# } else { r#"{"error":{"code":"HUB_BAD_REQUEST"}}"# };
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nx-ojak-hub: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
            }
        });
        (url, seen)
    }

    fn row(rk: i64) -> aam_usage::SyncRow {
        aam_usage::SyncRow { rk, ts: 1_780_000_000_000 + rk, tool: 1, model: "claude-opus-5".into(), inp: 10, outp: 5, cr: 0, cw: 0, cost: Some(0.5), flags: 0 }
    }

    #[test]
    fn upload_sends_reset_first_acknowledges_sent_batches_and_keeps_rows_after_a_failure() {
        let home = std::env::temp_dir().join(format!("ojak-usage-sync-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        let paths = Paths { socket: home.join("service.sock"), database: home.join("state.db"), profiles: home.join("profiles"), home: home.clone() };
        aam_usage::seed_rows_for_tests(&paths, &(1..=5).map(row).collect::<Vec<_>>());
        // 두 번째 묶음에서 허브가 거절한다.
        let (url, seen) = fake_hub(vec![200, 400]);
        let hub = HubClient { url, device_id: "ab12cd34".into(), token: "device-key".into(), access_id: "0a1b.access".into(), access_secret: "cfast_Secret9".into(), joined_at: Some(1) };
        let failed = upload(&paths, &hub, 2, 10, hub_post_usage).unwrap_err();
        assert_eq!(failed.code, "HUB_BAD_REQUEST");
        {
            let bodies = seen.lock();
            assert_eq!(bodies.len(), 2, "실패한 묶음에서 회차를 멈춘다");
            assert_eq!((bodies[0]["v"].as_i64(), bodies[0]["reset"].as_bool()), (Some(1), Some(true)));
            assert_eq!(bodies[0]["rows"].as_array().unwrap().len(), 2);
            assert_eq!(bodies[0]["rows"][0], json!([1, 1_780_000_000_001i64, 1, "claude-opus-5", 10, 5, 0, 0, 0.5, 0]));
            // 거절된 묶음은 reset 표시를 아직 풀지 못했으므로 다음에도 reset이다.
            assert_eq!(bodies[1]["reset"].as_bool(), Some(false));
        }
        // 성공한 첫 묶음(rk 1,2)만 빠졌고 reset은 풀렸다.
        let remaining = aam_usage::take_sync_batch(&paths, 100).unwrap();
        assert!(!remaining.reset);
        assert_eq!(remaining.rows.iter().map(|r| r.rk).collect::<Vec<_>>(), vec![3, 4, 5]);
        // 다음 회차는 남은 행을 모두 올리고 끝낸다.
        let (url, seen) = fake_hub(vec![200]);
        let hub = HubClient { url, ..hub };
        upload(&paths, &hub, 4000, 10, hub_post_usage).unwrap();
        assert_eq!(seen.lock()[0]["rows"].as_array().unwrap().len(), 3);
        assert!(aam_usage::take_sync_batch(&paths, 100).is_none());
        fs::remove_dir_all(home).unwrap();
    }
}
