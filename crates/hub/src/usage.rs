//! 기기별 토큰 사용량 저장소(`hub-usage.sqlite3`)와 "허브 + 모든 기기" 합산.
//!
//! 기기는 자기 색인(`local-usage.sqlite3`)의 응답 단위 행을 `POST /hub/v1/usage`로 올려요.
//! 허브 자신의 사용량은 같은 앱 폴더의 `local-usage.sqlite3`를 읽기 전용으로 붙여 기기 `"hub"`로 합쳐요(복사하지 않아요).
//! 같은 응답(rk)은 기기 사이에서도 한 번만 세요.

use aam_protocol::{secure, ApiError};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};

pub const USAGE_FILE: &str = "hub-usage.sqlite3";
const LOCAL_FILE: &str = "local-usage.sqlite3";
pub const HUB_DEVICE: &str = "hub";
/// 한 번에 올릴 수 있는 행 수.
pub const MAX_ROWS: usize = 4000;
const MAX_MODEL_CHARS: usize = 128;
/// 숫자를 JS에서도 정확히 읽을 수 있는 상한(2^53 - 1).
const MAX_SAFE: u64 = (1 << 53) - 1;
const STALE_MS: i64 = 24 * 60 * 60 * 1000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS usage(
  device TEXT NOT NULL, rk INTEGER NOT NULL, ts INTEGER NOT NULL, tool INTEGER NOT NULL, model TEXT NOT NULL,
  inp INTEGER NOT NULL, outp INTEGER NOT NULL, cr INTEGER NOT NULL, cw INTEGER NOT NULL, cost REAL, flags INTEGER NOT NULL,
  PRIMARY KEY(device, rk)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS sync(device TEXT PRIMARY KEY, last_at INTEGER NOT NULL);
";

fn store_failed() -> ApiError {
    ApiError::new("HUB_USAGE_STORE_FAILED", "사용량 저장소(hub-usage.sqlite3)를 쓰지 못했어요. 앱 폴더 권한과 디스크 공간을 확인해 주세요.")
}

/// 검증을 마친 한 행. 저장 직전 모양 그대로예요.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub rk: i64,
    pub ts: i64,
    pub tool: i64,
    pub model: String,
    pub inp: i64,
    pub outp: i64,
    pub cr: i64,
    pub cw: i64,
    pub cost: Option<f64>,
    pub flags: i64,
}

#[derive(Debug, PartialEq)]
pub struct Upload {
    pub reset: bool,
    pub rows: Vec<Row>,
}

fn token_count(value: &Value) -> Option<i64> {
    value.as_i64().filter(|n| (0..=MAX_SAFE as i64).contains(n))
}

fn parse_row(value: &Value) -> Option<Row> {
    let cells = value.as_array().filter(|cells| cells.len() == 10)?;
    let model = cells[3].as_str().filter(|name| !name.is_empty() && name.chars().count() <= MAX_MODEL_CHARS && !name.chars().any(char::is_control))?;
    let cost = match &cells[8] {
        Value::Null => None,
        other => Some(other.as_f64().filter(|cost| cost.is_finite() && *cost >= 0.0)?),
    };
    Some(Row {
        rk: cells[0].as_i64()?,
        ts: cells[1].as_i64()?,
        tool: cells[2].as_i64().filter(|tool| (0..=2).contains(tool))?,
        model: model.to_owned(),
        inp: token_count(&cells[4])?,
        outp: token_count(&cells[5])?,
        cr: token_count(&cells[6])?,
        cw: token_count(&cells[7])?,
        cost,
        flags: cells[9].as_i64()?,
    })
}

/// 요청 본문 전체를 먼저 검증해요. 하나라도 어긋나면 `None`이라 아무것도 저장하지 않아요.
pub fn parse_upload(body: &[u8]) -> Option<Upload> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object()?;
    if object.get("v")?.as_i64()? != 1 {
        return None;
    }
    let reset = match object.get("reset") {
        None => false,
        Some(flag) => flag.as_bool()?,
    };
    let list = object.get("rows")?.as_array().filter(|list| list.len() <= MAX_ROWS)?;
    let rows = list.iter().map(parse_row).collect::<Option<Vec<_>>>()?;
    Some(Upload { reset, rows })
}

fn open(home: &Path) -> Result<Connection, ApiError> {
    let path = home.join(USAGE_FILE);
    let fresh = !path.exists();
    let conn = Connection::open(&path).map_err(|_| store_failed())?;
    conn.busy_timeout(std::time::Duration::from_millis(3000)).map_err(|_| store_failed())?;
    conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)).map_err(|_| store_failed())?;
    conn.execute_batch(SCHEMA).map_err(|_| store_failed())?;
    if fresh {
        let _ = secure::restrict_file(&path);
    }
    Ok(conn)
}

/// 한 기기의 올린 행을 한 트랜잭션으로 저장해요(`reset`이면 그 기기의 기존 행을 먼저 지워요). 저장한 행 수를 돌려줘요.
pub fn store(home: &Path, device: &str, upload: &Upload, now: i64) -> Result<usize, ApiError> {
    let mut conn = open(home)?;
    let tx = conn.transaction().map_err(|_| store_failed())?;
    if upload.reset {
        tx.execute("DELETE FROM usage WHERE device = ?1", params![device]).map_err(|_| store_failed())?;
    }
    {
        let mut insert = tx
            .prepare(
                "INSERT INTO usage(device, rk, ts, tool, model, inp, outp, cr, cw, cost, flags) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
                 ON CONFLICT(device, rk) DO UPDATE SET ts=excluded.ts, tool=excluded.tool, model=excluded.model, inp=excluded.inp, outp=excluded.outp,
                   cr=excluded.cr, cw=excluded.cw, cost=excluded.cost, flags=excluded.flags",
            )
            .map_err(|_| store_failed())?;
        for row in &upload.rows {
            insert.execute(params![device, row.rk, row.ts, row.tool, row.model, row.inp, row.outp, row.cr, row.cw, row.cost, row.flags]).map_err(|_| store_failed())?;
        }
    }
    tx.execute("INSERT INTO sync(device, last_at) VALUES(?1, ?2) ON CONFLICT(device) DO UPDATE SET last_at = excluded.last_at", params![device, now]).map_err(|_| store_failed())?;
    tx.commit().map_err(|_| store_failed())?;
    Ok(upload.rows.len())
}

// ───────────────────────────── 합산 ─────────────────────────────

/// 화면에 보일 기기 이름표. 폐기된 기기도 올린 기록은 합계에 남지만, 오래 안 올렸다는 경고에서는 빠져요.
#[derive(Debug, Clone)]
pub struct DeviceLabel {
    pub id: String,
    pub name: String,
    pub revoked: bool,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: Option<f64>,
    pub unpriced_tokens: u64,
}

#[derive(Default, Clone)]
struct Acc {
    inp: u64,
    out: u64,
    cr: u64,
    cw: u64,
    cost: f64,
    priced: u64,
    unpriced: u64,
    records: u64,
}

impl Acc {
    fn add(&mut self, other: &Acc) {
        self.inp = self.inp.saturating_add(other.inp);
        self.out = self.out.saturating_add(other.out);
        self.cr = self.cr.saturating_add(other.cr);
        self.cw = self.cw.saturating_add(other.cw);
        self.cost += other.cost;
        self.priced += other.priced;
        self.unpriced = self.unpriced.saturating_add(other.unpriced);
        self.records += other.records;
    }

    fn totals(&self) -> Totals {
        let safe = |n: u64| n.min(MAX_SAFE);
        let total = self.inp.saturating_add(self.out).saturating_add(self.cr).saturating_add(self.cw);
        let cost = (self.priced > 0 && self.cost.is_finite()).then(|| (self.cost * 1e6).round() / 1e6);
        Totals {
            input_tokens: safe(self.inp),
            output_tokens: safe(self.out),
            cache_read_tokens: safe(self.cr),
            cache_write_tokens: safe(self.cw),
            total_tokens: safe(total),
            cost_usd: cost,
            unpriced_tokens: safe(self.unpriced),
        }
    }
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DeviceUsage {
    pub id: String,
    pub name: String,
    pub last_sync_at: Option<i64>,
    pub records: u64,
    pub totals: Totals,
}

#[derive(Serialize, Debug)]
pub struct ToolUsage {
    pub tool: &'static str,
    pub totals: Totals,
}

#[derive(Serialize, Debug)]
pub struct ModelUsage {
    pub tool: &'static str,
    pub model: String,
    pub totals: Totals,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub totals: Totals,
    pub devices: Vec<DeviceUsage>,
    pub tools: Vec<ToolUsage>,
    pub models: Vec<ModelUsage>,
    pub overlap_records: u64,
    pub coverage_start: Option<i64>,
    pub coverage_end: Option<i64>,
    pub warnings: Vec<&'static str>,
}

fn tool_name(tool: i64) -> &'static str {
    match tool {
        0 => "omp",
        1 => "claude",
        _ => "codex",
    }
}

/// 파일 경로를 SQLite `file:` URI의 경로 조각으로 바꿔요(예약 문자와 공백을 %XX로).
fn file_uri(path: &Path, query: &str) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let text = if text.starts_with('/') { text } else { format!("/{text}") };
    let mut out = String::from("file:");
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/:".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{out}?{query}")
}

/// 같은 앱 폴더의 `local-usage.sqlite3`를 읽기 전용으로 `loc`에 붙여요. 없거나 읽을 수 없으면 `false`.
fn attach_local(conn: &Connection, home: &Path) -> bool {
    let path = home.join(LOCAL_FILE);
    if !path.exists() {
        return false;
    }
    if conn.execute("ATTACH DATABASE ?1 AS loc", params![file_uri(&path, "mode=ro")]).is_err() {
        return false;
    }
    let readable = conn.prepare("SELECT 1 FROM loc.records r JOIN loc.models m ON m.id = r.model_id LIMIT 0").is_ok();
    if !readable {
        let _ = conn.execute("DETACH DATABASE loc", []);
    }
    readable
}

const HUB_ROWS: &str = "SELECT 'hub' AS device, r.rk AS rk, r.ts AS ts, r.tool AS tool, m.name AS model, r.inp AS inp, r.outp AS outp, r.cr AS cr, r.cw AS cw, r.cost AS cost, r.flags AS flags
 FROM loc.records r JOIN loc.models m ON m.id = r.model_id";
const DEVICE_ROWS: &str = "SELECT device, rk, ts, tool, model, inp, outp, cr, cw, cost, flags FROM main.usage";

fn acc_from(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Acc> {
    // 합계는 TOTAL()(실수)로 받아요. 정수 SUM은 비정상 값이 쌓이면 넘쳐 오류가 나요.
    let big = |i: usize| -> rusqlite::Result<u64> { Ok(row.get::<_, f64>(first + i)?.max(0.0) as u64) };
    Ok(Acc { inp: big(0)?, out: big(1)?, cr: big(2)?, cw: big(3)?, cost: row.get::<_, f64>(first + 4)?, priced: big(5)?, unpriced: big(6)?, records: big(7)? })
}

const AGG: &str = "TOTAL(inp), TOTAL(outp), TOTAL(cr), TOTAL(cw), TOTAL(cost), COUNT(cost),
 TOTAL(CASE WHEN cost IS NULL THEN inp + outp + cr + cw ELSE 0 END), COUNT(*)";

fn query_failed() -> ApiError {
    ApiError::new("HUB_USAGE_QUERY_FAILED", "사용량 저장소를 읽지 못했어요. 앱 폴더 권한과 hub-usage.sqlite3 파일을 확인해 주세요.")
}

/// 허브 + 모든 기기의 합계. `since`(포함) ~ `until`(제외) 기간, `flags = 0`인 행만 세요.
pub fn summary(home: &Path, labels: &[DeviceLabel], since: Option<i64>, until: i64, now: i64) -> Result<Summary, ApiError> {
    let conn = open(home)?;
    let has_local = attach_local(&conn, home);
    let source = if has_local { format!("{HUB_ROWS} UNION ALL {DEVICE_ROWS}") } else { DEVICE_ROWS.to_owned() };
    let lo = since.unwrap_or(i64::MIN);
    let src = format!("src AS (SELECT * FROM ({source}) WHERE flags = 0 AND ts >= ?1 AND ts < ?2)");
    let fail = |_| query_failed();

    // 기기별: 중복 제거 전 그 기기 자기 행.
    let mut per_device: BTreeMap<String, Acc> = BTreeMap::new();
    {
        let mut stmt = conn.prepare(&format!("WITH {src} SELECT device, {AGG} FROM src GROUP BY device")).map_err(fail)?;
        let mut rows = stmt.query(params![lo, until]).map_err(fail)?;
        while let Some(row) = rows.next().map_err(fail)? {
            per_device.insert(row.get::<_, String>(0).map_err(fail)?, acc_from(row, 1).map_err(fail)?);
        }
    }
    // 합계·도구·모델: 같은 rk는 outp가 가장 큰 행 하나(동률은 허브 먼저, 그다음 기기 번호 순).
    let mut models: Vec<(i64, String, Acc)> = Vec::new();
    {
        let mut stmt = conn
            .prepare(&format!(
                "WITH {src}, ranked AS (SELECT *, ROW_NUMBER() OVER (PARTITION BY rk ORDER BY outp DESC, device <> 'hub', device) AS rn FROM src)
                 SELECT tool, model, {AGG} FROM ranked WHERE rn = 1 GROUP BY tool, model ORDER BY tool, model"
            ))
            .map_err(fail)?;
        let mut rows = stmt.query(params![lo, until]).map_err(fail)?;
        while let Some(row) = rows.next().map_err(fail)? {
            models.push((row.get(0).map_err(fail)?, row.get(1).map_err(fail)?, acc_from(row, 2).map_err(fail)?));
        }
    }
    let mut tools: BTreeMap<i64, Acc> = BTreeMap::new();
    let mut all = Acc::default();
    for (tool, _, acc) in &models {
        tools.entry(*tool).or_default().add(acc);
        all.add(acc);
    }
    let raw_records: u64 = per_device.values().map(|acc| acc.records).sum();
    let overlap_records = raw_records.saturating_sub(all.records);

    let mut last_sync: BTreeMap<String, i64> = BTreeMap::new();
    {
        let mut stmt = conn.prepare("SELECT device, last_at FROM main.sync").map_err(fail)?;
        let mut rows = stmt.query([]).map_err(fail)?;
        while let Some(row) = rows.next().map_err(fail)? {
            last_sync.insert(row.get(0).map_err(fail)?, row.get(1).map_err(fail)?);
        }
    }
    let (coverage_start, coverage_end): (Option<i64>, Option<i64>) = conn
        .query_row(&format!("SELECT MIN(ts), MAX(ts) FROM ({source}) WHERE flags = 0 AND ts > 0"), [], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(fail)?;

    // 표시 순서: 허브, 이름표 순서, 그 밖에 기록만 있는 기기(번호 순).
    let mut devices = vec![DeviceUsage {
        id: HUB_DEVICE.into(),
        name: labels.iter().find(|label| label.id == HUB_DEVICE).map(|label| label.name.clone()).unwrap_or_else(|| "허브".into()),
        last_sync_at: None,
        records: 0,
        totals: Totals::default(),
    }];
    let mut seen = vec![HUB_DEVICE.to_owned()];
    // 폐기된 기기는 올린 기록이 있을 때만 남긴다(시험 등록 같은 빈 줄을 표에 늘어놓지 않는다).
    let mut ids: Vec<(String, String)> = labels
        .iter()
        .filter(|label| label.id != HUB_DEVICE && (!label.revoked || per_device.contains_key(&label.id) || last_sync.contains_key(&label.id)))
        .map(|label| (label.id.clone(), label.name.clone()))
        .collect();
    for id in per_device.keys().chain(last_sync.keys()) {
        if id != HUB_DEVICE && !ids.iter().any(|(known, _)| known == id) {
            ids.push((id.clone(), id.clone()));
        }
    }
    for (id, name) in &ids {
        devices.push(DeviceUsage { id: id.clone(), name: name.clone(), last_sync_at: None, records: 0, totals: Totals::default() });
        seen.push(id.clone());
    }
    for device in &mut devices {
        let acc = per_device.get(&device.id).cloned().unwrap_or_default();
        device.records = acc.records;
        device.totals = acc.totals();
        device.last_sync_at = last_sync.get(&device.id).copied();
    }

    let mut warnings: Vec<&'static str> = Vec::new();
    if !has_local {
        warnings.push("HUB_LOCAL_INDEX_MISSING");
    }
    let stale = last_sync.iter().any(|(id, at)| now - *at > STALE_MS && !labels.iter().any(|label| &label.id == id && label.revoked));
    if stale {
        warnings.push("DEVICE_STALE");
    }
    if raw_records > 0 {
        warnings.push("PARTIAL_DEDUPE");
    }
    Ok(Summary {
        totals: all.totals(),
        devices,
        tools: tools.iter().map(|(tool, acc)| ToolUsage { tool: tool_name(*tool), totals: acc.totals() }).collect(),
        models: models.iter().map(|(tool, model, acc)| ModelUsage { tool: tool_name(*tool), model: model.clone(), totals: acc.totals() }).collect(),
        overlap_records,
        coverage_start,
        coverage_end,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TempHome;
    use serde_json::json;

    fn row(rk: i64, ts: i64, outp: i64) -> Value {
        json!([rk, ts, 1, "claude-sonnet", 100, outp, 10, 5, 0.5, 0])
    }
    fn upload(reset: bool, rows: Vec<Value>) -> Upload {
        parse_upload(json!({"v": 1, "reset": reset, "rows": rows}).to_string().as_bytes()).expect("올바른 본문")
    }
    fn count(home: &Path, device: &str) -> i64 {
        open(home).unwrap().query_row("SELECT COUNT(*) FROM usage WHERE device = ?1", params![device], |r| r.get(0)).unwrap()
    }
    fn local_index(home: &Path, rows: &[(i64, i64, i64, i64, &str, i64, i64, i64, i64, Option<f64>, i64)]) {
        let conn = Connection::open(home.join(LOCAL_FILE)).unwrap();
        conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)).unwrap();
        conn.execute_batch(
            "CREATE TABLE models(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
             CREATE TABLE records(rk INTEGER PRIMARY KEY, file_id INTEGER NOT NULL DEFAULT 0, ts INTEGER NOT NULL, tool INTEGER NOT NULL, model_id INTEGER NOT NULL,
               session INTEGER NOT NULL DEFAULT 0, inp INTEGER NOT NULL, outp INTEGER NOT NULL, cr INTEGER NOT NULL, cw INTEGER NOT NULL, cost REAL, flags INTEGER NOT NULL DEFAULT 0, dups INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        for (rk, ts, tool, _, model, inp, outp, cr, cw, cost, flags) in rows {
            conn.execute("INSERT OR IGNORE INTO models(name) VALUES(?1)", params![model]).unwrap();
            let model_id: i64 = conn.query_row("SELECT id FROM models WHERE name = ?1", params![model], |r| r.get(0)).unwrap();
            conn.execute(
                "INSERT INTO records(rk, ts, tool, model_id, inp, outp, cr, cw, cost, flags) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![rk, ts, tool, model_id, inp, outp, cr, cw, cost, flags],
            )
            .unwrap();
        }
    }
    fn labels() -> Vec<DeviceLabel> {
        vec![
            DeviceLabel { id: "aaaa1111".into(), name: "맥북".into(), revoked: false },
            DeviceLabel { id: "bbbb2222".into(), name: "데스크톱".into(), revoked: false },
        ]
    }

    #[test]
    fn repeated_upload_keeps_row_count_and_reset_drops_the_devices_old_rows() {
        let home = TempHome::new();
        let first = upload(false, vec![row(1, 1000, 10), row(2, 2000, 20)]);
        assert_eq!(store(&home.0, "aaaa1111", &first, 5).unwrap(), 2);
        assert_eq!(store(&home.0, "aaaa1111", &first, 6).unwrap(), 2);
        assert_eq!(count(&home.0, "aaaa1111"), 2);
        // 같은 rk는 덮어써요.
        store(&home.0, "aaaa1111", &upload(false, vec![row(1, 1000, 99)]), 7).unwrap();
        let outp: i64 = open(&home.0).unwrap().query_row("SELECT outp FROM usage WHERE device='aaaa1111' AND rk=1", [], |r| r.get(0)).unwrap();
        assert_eq!((outp, count(&home.0, "aaaa1111")), (99, 2));
        store(&home.0, "bbbb2222", &upload(false, vec![row(1, 1000, 10)]), 7).unwrap();
        store(&home.0, "aaaa1111", &upload(true, vec![row(3, 3000, 30)]), 8).unwrap();
        assert_eq!((count(&home.0, "aaaa1111"), count(&home.0, "bbbb2222")), (1, 1), "reset은 그 기기 행만 지워요");
        let last: i64 = open(&home.0).unwrap().query_row("SELECT last_at FROM sync WHERE device='aaaa1111'", [], |r| r.get(0)).unwrap();
        assert_eq!(last, 8);
    }

    #[test]
    fn one_bad_row_rejects_the_whole_batch() {
        let good = row(1, 1000, 10);
        let bad_rows = [
            json!([2, 1000, 3, "m", 1, 1, 1, 1, null, 0]),
            json!([2, 1000, 1, "", 1, 1, 1, 1, null, 0]),
            json!([2, 1000, 1, "a\nb", 1, 1, 1, 1, null, 0]),
            json!([2, 1000, 1, "m", -1, 1, 1, 1, null, 0]),
            json!([2, 1000, 1, "m", 1.5, 1, 1, 1, null, 0]),
            json!([2, 1000, 1, "m", 9_007_199_254_740_992_i64, 1, 1, 1, null, 0]),
            json!([2, 1000, 1, "m", 1, 1, 1, 1, -0.1, 0]),
            json!([2, 1000, 1, "m", 1, 1, 1, 1, "0.1", 0]),
            json!([2, 1000, 1, "m", 1, 1, 1, 1, null]),
            json!([2, 1000, 1, "m", 1, 1, 1, 1, null, 0, 0]),
            json!("row"),
        ];
        for bad in bad_rows {
            let body = json!({"v": 1, "reset": false, "rows": [good.clone(), bad.clone()]}).to_string();
            assert!(parse_upload(body.as_bytes()).is_none(), "{bad}");
        }
        assert!(parse_upload(json!({"v": 2, "reset": false, "rows": []}).to_string().as_bytes()).is_none());
        assert!(parse_upload(json!({"v": 1, "reset": "yes", "rows": []}).to_string().as_bytes()).is_none());
        let many = vec![good; MAX_ROWS + 1];
        assert!(parse_upload(json!({"v": 1, "reset": false, "rows": many}).to_string().as_bytes()).is_none());
        assert!(parse_upload(b"not json").is_none());
    }

    #[test]
    fn same_response_is_counted_once_and_largest_output_wins() {
        let home = TempHome::new();
        // 허브 로컬: rk 1(outp 50), rk 2(outp 10, 이 기기에만), rk 9는 제외 플래그.
        local_index(
            &home.0,
            &[
                (1, 1000, 1, 0, "claude-sonnet", 100, 50, 10, 5, Some(1.0), 0),
                (2, 2000, 0, 0, "omp-model", 1, 10, 0, 0, None, 0),
                (9, 3000, 1, 0, "claude-sonnet", 7, 7, 7, 7, Some(9.0), 2),
            ],
        );
        // aaaa: rk 1을 outp 80으로, bbbb: rk 1을 outp 80으로(동률 → 기기 번호 먼저), rk 5는 기간 밖.
        store(&home.0, "aaaa1111", &upload(false, vec![json!([1, 1000, 1, "claude-sonnet", 200, 80, 20, 10, 2.0, 0]), row(5, 99_000, 1)]), 10).unwrap();
        store(&home.0, "bbbb2222", &upload(false, vec![json!([1, 1000, 1, "claude-sonnet", 300, 80, 30, 15, 3.0, 0]), json!([6, 4000, 2, "gpt", 4, 4, 4, 4, null, 1])]), 10).unwrap();
        let report = summary(&home.0, &labels(), None, 50_000, 20).unwrap();
        // 중복 제거 후: rk 1(aaaa 승), rk 2. flags≠0·기간 밖은 빠져요.
        assert_eq!(report.totals.input_tokens, 200 + 1);
        assert_eq!(report.totals.output_tokens, 80 + 10);
        assert_eq!(report.totals.total_tokens, (200 + 80 + 20 + 10) + 11);
        assert_eq!(report.totals.cost_usd, Some(2.0));
        assert_eq!(report.totals.unpriced_tokens, 11);
        assert_eq!(report.overlap_records, 2, "rk 1이 세 기기에 있어 두 건이 빠져요");
        // 기기별은 중복 제거 전.
        let by_id = |id: &str| report.devices.iter().find(|device| device.id == id).unwrap();
        assert_eq!((by_id("hub").records, by_id("hub").totals.output_tokens, by_id("hub").name.as_str()), (2, 60, "허브"));
        assert_eq!((by_id("aaaa1111").records, by_id("aaaa1111").totals.output_tokens), (1, 80));
        assert_eq!((by_id("bbbb2222").records, by_id("bbbb2222").name.as_str()), (1, "데스크톱"));
        assert_eq!(by_id("aaaa1111").last_sync_at, Some(10));
        assert_eq!(report.devices[0].id, "hub");
        assert_eq!(report.coverage_start, Some(1000));
        assert_eq!(report.coverage_end, Some(99_000));
        assert!(report.warnings.contains(&"PARTIAL_DEDUPE") && !report.warnings.contains(&"HUB_LOCAL_INDEX_MISSING"));
        assert_eq!(report.tools.iter().map(|t| t.tool).collect::<Vec<_>>(), vec!["omp", "claude"]);
        assert_eq!(report.models.len(), 2);
    }

    #[test]
    fn tie_goes_to_hub_then_device_id_and_period_filters_rows() {
        let home = TempHome::new();
        local_index(&home.0, &[(1, 1000, 1, 0, "claude-sonnet", 1, 50, 0, 0, Some(1.0), 0)]);
        store(&home.0, "aaaa1111", &upload(false, vec![json!([1, 1000, 1, "claude-sonnet", 2, 50, 0, 0, 2.0, 0])]), 1).unwrap();
        let all = summary(&home.0, &labels(), None, 2000, 2).unwrap();
        assert_eq!((all.totals.input_tokens, all.totals.cost_usd, all.overlap_records), (1, Some(1.0), 1), "동률이면 허브가 이겨요");
        // since 포함, until 제외.
        assert_eq!(summary(&home.0, &labels(), Some(1000), 1001, 2).unwrap().totals.output_tokens, 50);
        assert_eq!(summary(&home.0, &labels(), Some(1001), 2000, 2).unwrap().totals.total_tokens, 0);
        assert_eq!(summary(&home.0, &labels(), None, 1000, 2).unwrap().totals.total_tokens, 0);
    }

    #[test]
    fn missing_local_index_is_a_warning_and_stale_devices_are_flagged() {
        let home = TempHome::new();
        let empty = summary(&home.0, &labels(), None, 1000, 0).unwrap();
        assert_eq!(empty.warnings, vec!["HUB_LOCAL_INDEX_MISSING"]);
        assert_eq!((empty.totals.total_tokens, empty.totals.cost_usd, empty.coverage_start), (0, None, None));
        store(&home.0, "aaaa1111", &upload(false, vec![row(1, 1000, 10)]), 1_000).unwrap();
        let day = 24 * 60 * 60 * 1000;
        assert!(!summary(&home.0, &labels(), None, 5000, 1_000 + day).unwrap().warnings.contains(&"DEVICE_STALE"));
        assert!(summary(&home.0, &labels(), None, 5000, 1_001 + day).unwrap().warnings.contains(&"DEVICE_STALE"));
        let revoked = vec![DeviceLabel { id: "aaaa1111".into(), name: "맥북".into(), revoked: true }];
        assert!(!summary(&home.0, &revoked, None, 5000, 1_001 + day).unwrap().warnings.contains(&"DEVICE_STALE"));
        // 폐기됐어도 올린 기록이 있으면 남고, 기록이 없는 폐기 기기는 표에 나오지 않는다.
        let with_empty = vec![revoked[0].clone(), DeviceLabel { id: "cccc3333".into(), name: "시험".into(), revoked: true }];
        let names: Vec<String> = summary(&home.0, &with_empty, None, 5000, 1_001 + day).unwrap().devices.into_iter().map(|d| d.name).collect();
        assert!(names.contains(&"맥북".to_string()) && !names.contains(&"시험".to_string()), "{names:?}");
    }

    #[test]
    fn app_folder_with_spaces_attaches_the_local_index() {
        let home = TempHome::new();
        let spaced = home.0.join("AI Account Manager #1");
        std::fs::create_dir_all(&spaced).unwrap();
        local_index(&spaced, &[(1, 1000, 1, 0, "m", 1, 2, 3, 4, None, 0)]);
        let report = summary(&spaced, &[], None, 2000, 0).unwrap();
        assert_eq!(report.totals.total_tokens, 10);
        assert!(!report.warnings.contains(&"HUB_LOCAL_INDEX_MISSING"));
    }
}
