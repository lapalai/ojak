//! Linux 서비스 상주: `systemd --user` 유닛(`aam-service.service`). macOS LaunchAgent(`install.rs`)와 같은 규칙을 따른다.
//! - 앱이 쓴 유닛만 바꾸고 지운다(`service-install.json`의 `plistPath`·`plistContents` 필드를 유닛 경로·내용으로 쓴다).
//! - 끄기·지우기·재시작은 서비스의 `service.prepareUninstall` 안전 검사(permit)를 거친다.
//! - 로그아웃 뒤에도 돌려면 `loginctl enable-linger`가 필요하다. 자동으로 켜지 않고 안내만 한다.
use super::{atomic_write, error, io_error, private_dir, read_owned, save, user_home, ServiceInstall, OWNER};
use aam_protocol::{call, ApiError, Paths};
use serde_json::json;
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const UNIT: &str = "aam-service.service";
/// `sockaddr_un.sun_path`(Linux 108바이트, 끝의 NUL 포함).
const SOCKET_LIMIT: usize = 108;

struct Outcome {
    code: Option<i32>,
    stderr: String,
}

fn runtime_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() }));
    dir.is_dir().then_some(dir)
}

/// `systemctl --user`. ssh 등으로 들어와 `XDG_RUNTIME_DIR`가 비어 있어도 사용자 버스를 찾도록 기본 경로를 채운다.
fn systemctl(args: &[&str]) -> Result<Outcome, ApiError> {
    let program = ["/usr/bin/systemctl", "/bin/systemctl"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .ok_or_else(|| error("SYSTEMD_UNAVAILABLE", "systemctl을 찾지 못했어요. 이 기기는 systemd를 쓰지 않아 Ojak 서비스를 자동 실행으로 등록할 수 없어요."))?;
    let mut command = Command::new(program);
    command.arg("--user").args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        if let Some(dir) = runtime_dir() {
            command.env("XDG_RUNTIME_DIR", &dir);
            if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
                command.env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/bus", dir.display()));
            }
        }
    }
    let mut child = command
        .spawn()
        .map_err(|_| error("SYSTEMCTL_FAILED", "systemctl을 시작하지 못했어요."))?;
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait().map_err(io_error)? {
            Some(status) => {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    use std::io::Read;
                    let mut bytes = Vec::new();
                    let _ = (&mut pipe).take(8192).read_to_end(&mut bytes);
                    stderr = String::from_utf8_lossy(&bytes).into_owned();
                }
                return Ok(Outcome { code: status.code(), stderr });
            }
            None if Instant::now() >= until => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error("SYSTEMCTL_TIMEOUT", "systemctl이 응답하지 않아요. 서비스 상태를 다시 확인해 주세요."));
            }
            None => thread::sleep(Duration::from_millis(40)),
        }
    }
}

fn bus_unavailable(outcome: &Outcome) -> bool {
    outcome.stderr.contains("Failed to connect to") || outcome.stderr.contains("No medium found") || outcome.stderr.contains("XDG_RUNTIME_DIR")
}

/// `systemctl --user <args>`가 성공했는지(broker 유닛 등 다른 모듈에서도 쓴다).
pub fn systemd_user(args: &[&str]) -> Result<bool, ApiError> {
    run(args)
}

/// systemctl이 성공으로 끝났는지. 사용자 버스에 닿지 못했으면 이유를 알리는 오류로 바꾼다.
fn run(args: &[&str]) -> Result<bool, ApiError> {
    let outcome = systemctl(args)?;
    if outcome.code != Some(0) && bus_unavailable(&outcome) {
        return Err(error(
            "SYSTEMD_USER_UNAVAILABLE",
            "systemd 사용자 서비스에 연결하지 못했어요. 로그인 세션 없이 들어왔다면 `loginctl enable-linger $USER`로 사용자 서비스를 켜고 다시 로그인해 주세요(자동으로 바꾸지 않아요).",
        ));
    }
    Ok(outcome.code == Some(0))
}

fn active() -> Result<bool, ApiError> {
    run(&["is-active", "--quiet", UNIT])
}

pub fn systemd_unit_dir() -> Result<PathBuf, ApiError> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or(user_home()?.join(".config"));
    Ok(config.join("systemd/user"))
}

fn unit_path() -> Result<PathBuf, ApiError> {
    Ok(systemd_unit_dir()?.join(UNIT))
}

/// systemd 유닛 값의 따옴표 안에서 의미가 있는 문자를 막는다. 명령줄(`ExecStart`)에서는 `$`도 확장된다.
fn quote(value: &str, command_line: bool) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' if command_line => out.push_str("$$"),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// 서비스가 CLI를 찾을 때 쓰는 고정 PATH. 설치 셸의 PATH는 넣지 않는다.
/// `adapters/src/process.rs` search_dirs의 사용자 bin·시스템 경로와 맞춘다. nvm 디렉터리는 서비스가 HOME에서 직접 더한다.
fn service_path(home: &Path) -> Result<String, ApiError> {
    let mut dirs = vec![home.join(".local/bin"), home.join(".bun/bin"), home.join(".cargo/bin")];
    dirs.extend(["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
    std::env::join_paths(dirs)
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|_| error("INVALID_PATH", "서비스 경로를 만들지 못했어요."))
}

fn unit_contents(service: &Path, home: &Path, paths: &Paths) -> Result<String, ApiError> {
    let logs = paths.home.join("logs");
    let spec = |text: &str| text.replace('%', "%%");
    Ok(format!(
        "[Unit]\nDescription=Ojak (AI Account Manager) service\n\n[Service]\nType=simple\nExecStart={exec}\nRestart=always\nRestartSec=2\nEnvironment={home_env}\nEnvironment={aam_home}\nEnvironment={path}\nStandardOutput=append:{stdout}\nStandardError=append:{stderr}\n\n[Install]\nWantedBy=default.target\n",
        exec = quote(&service.to_string_lossy(), true),
        home_env = quote(&format!("HOME={}", home.display()), false),
        aam_home = quote(&format!("AAM_HOME={}", paths.home.display()), false),
        path = quote(&format!("PATH={}", service_path(home)?), false),
        stdout = spec(&logs.join("service.stdout.log").to_string_lossy()),
        stderr = spec(&logs.join("service.stderr.log").to_string_lossy()),
    ))
}

fn prepare_logs(paths: &Paths) -> Result<(), ApiError> {
    let logs = paths.home.join("logs");
    private_dir(&logs)?;
    for name in ["service.stdout.log", "service.stderr.log"] {
        let log = logs.join(name);
        if fs::symlink_metadata(&log).is_ok_and(|m| !m.is_file() || m.file_type().is_symlink() || m.uid() != unsafe { libc::geteuid() }) {
            return Err(error("UNSAFE_LOG_PATH", "로그 경로가 이 앱의 일반 파일이 아니에요."));
        }
        OpenOptions::new().append(true).create(true).mode(0o600).open(log).map_err(io_error)?;
    }
    Ok(())
}

/// 로그아웃 뒤에도 서비스를 유지하려면 linger가 필요하다. 켜져 있지 않으면 안내 문장을 돌려준다(자동으로 바꾸지 않는다).
fn linger_note() -> Option<String> {
    let uid = unsafe { libc::geteuid() }.to_string();
    let output = Command::new("loginctl")
        .args(["show-user", &uid, "--property=Linger", "--value"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let value = String::from_utf8_lossy(&output.stdout);
    (output.status.success() && value.trim() == "no").then(|| {
        "주의: 이 사용자는 linger가 꺼져 있어 로그아웃하면 서비스가 멈춰요. 서버에서는 `loginctl enable-linger $USER`를 실행해 주세요(Ojak은 자동으로 바꾸지 않아요).".to_owned()
    })
}

fn with_linger(mut message: String) -> String {
    if let Some(note) = linger_note() {
        message.push('\n');
        message.push_str(&note);
    }
    message
}

fn wait_ready(paths: &Paths, seconds: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if call(paths, "status.read", json!({})).is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(200));
    }
    false
}

fn current_service() -> Result<PathBuf, ApiError> {
    let launcher = fs::canonicalize(std::env::current_exe().map_err(io_error)?).map_err(io_error)?;
    super::native_program(
        &launcher
            .parent()
            .ok_or_else(|| error("BINARY_MISSING", "설치 경로를 찾지 못했어요."))?
            .join("aam-service"),
    )
}

/// 앱이 쓴 유닛 파일이 기록 그대로인지 확인한다. 사용자가 바꿨거나 symlink면 거부한다.
fn owned_unit(record: &ServiceInstall, unit: &Path) -> Result<bool, ApiError> {
    if record.owner != OWNER || record.plist_path != unit {
        return Err(error("FOREIGN_INSTALL", "앱이 설치한 자동 실행 기록이 아니라서 건드리지 않아요."));
    }
    match fs::symlink_metadata(unit) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_error(e)),
        Ok(meta) => {
            if meta.file_type().is_symlink() || fs::read_to_string(unit).map_err(io_error)? != record.plist_contents {
                return Err(error("SYSTEMD_UNIT_MODIFIED", "사용자가 바꾼 자동 실행(systemd 유닛)은 건드리지 않아요."));
            }
            Ok(true)
        }
    }
}

pub fn service_install(paths: &Paths) -> Result<String, ApiError> {
    super::platform()?;
    private_dir(&paths.home)?;
    if paths.socket.as_os_str().len() >= SOCKET_LIMIT {
        return Err(error("SOCKET_PATH_TOO_LONG", "로컬 socket 경로가 운영체제 제한(108바이트)을 넘어요. AAM_HOME을 짧은 경로로 지정해 주세요."));
    }
    let service = current_service()?;
    let record_path = paths.home.join("service-install.json");
    let old: Option<ServiceInstall> = read_owned(&record_path)?;
    if old.as_ref().is_some_and(|r| r.owner != OWNER) {
        return Err(error("FOREIGN_INSTALL", "다른 프로그램의 설치 기록은 덮어쓰지 않아요."));
    }
    let home = user_home()?;
    let unit = unit_path()?;
    let contents = unit_contents(&service, &home, paths)?;
    if fs::symlink_metadata(&unit).is_ok() {
        let existing = fs::read_to_string(&unit).map_err(io_error)?;
        if old.as_ref().is_none_or(|r| r.plist_path != unit || r.plist_contents != existing)
            || fs::symlink_metadata(&unit).map_err(io_error)?.file_type().is_symlink()
        {
            return Err(error("SYSTEMD_UNIT_CONFLICT", "기존 자동 실행(systemd 유닛)이 앱 기록과 달라요. 덮어쓰지 않았어요."));
        }
    }
    if active()? {
        let Some(mut previous) = old else {
            return Err(error("SERVICE_ALREADY_LOADED", "이미 실행 중인 서비스가 있어요. 진행 중인 작업을 끝낸 뒤 기존 서비스를 지우고 다시 설치해 주세요."));
        };
        if previous.binary_path == service && previous.plist_contents == contents {
            call(paths, "service.resumeAdmission", json!({}))?;
            previous.uninstall_permit = None;
            save(&record_path, &previous)?;
            let mut message = String::from("같은 관리 서비스가 이미 실행 중이고, 새 배정을 다시 열었어요.");
            if crate::service_version::read_report(paths).is_ok_and(|report| report.mismatch) {
                message.push_str(" 실행 중인 서비스 버전이 앱과 달라요. `aam service restart`로 다시 시작해 주세요. 쓰는 작업이 있으면 끊길 목록을 보여 주고 먼저 확인해요.");
            }
            return Ok(with_linger(message));
        }
        // 새 버전 폴더로 옮긴 설치. 유닛만 새 실행 파일로 고치고 실행 중인 서비스는 건드리지 않는다.
        // 새 파일로의 전환은 안전 검사를 거치는 `aam service restart`가 한다.
        previous.binary_path = service;
        previous.plist_contents = contents.clone();
        save(&record_path, &previous)?;
        atomic_write(&unit, contents.as_bytes())?;
        run(&["daemon-reload"])?;
        return Ok(with_linger("자동 실행 유닛을 새 실행 파일로 갱신했어요. 실행 중인 서비스는 그대로예요. `aam service restart`로 새 버전으로 바꿔 주세요. 쓰는 작업이 있으면 끊길 목록을 보여 주고 먼저 확인해요.".into()));
    }
    match call(paths, "status.read", json!({})) {
        Err(failure) if failure.code == "DAEMON_UNAVAILABLE" => {}
        _ => {
            return Err(error(
                "UNMANAGED_SERVICE",
                "자동 실행이 아닌 서비스가 이미 실행 중이거나 응답을 확인하지 못했어요. 직접 켠 터미널에서 끈 뒤 설치해 주세요.",
            ));
        }
    }
    prepare_logs(paths)?;
    fs::create_dir_all(systemd_unit_dir()?).map_err(io_error)?;
    let record = ServiceInstall {
        owner: OWNER.into(),
        binary_path: service,
        plist_path: unit.clone(),
        plist_contents: contents.clone(),
        uninstall_permit: None,
    };
    save(&record_path, &record)?;
    atomic_write(&unit, contents.as_bytes())?;
    run(&["daemon-reload"])?;
    if !run(&["enable", UNIT])? || !run(&["start", UNIT])? {
        return Err(error("SERVICE_BOOTSTRAP_FAILED", "자동 실행 등록 또는 시작에 실패했어요. 설치 기록은 남겼으니 `systemctl --user status aam-service`나 aam service status로 확인하거나 다시 설치해 주세요."));
    }
    if wait_ready(paths, 15) {
        call(paths, "service.resumeAdmission", json!({}))?;
        return Ok(with_linger("자동 실행(systemd 사용자 유닛)을 설치하고, 서비스 연결과 새 배정 재개를 확인했어요.".into()));
    }
    Err(error("SERVICE_NOT_READY", "자동 실행은 등록했지만 서비스 연결을 확인하지 못했어요. aam service status와 `journalctl --user -u aam-service`를 확인해 주세요."))
}

pub fn service_status(paths: &Paths) -> Result<String, ApiError> {
    super::platform()?;
    let loaded = run(&["is-enabled", "--quiet", UNIT])? || active()?;
    let healthy = call(paths, "status.read", json!({})).is_ok();
    Ok(with_linger(format!(
        "로그인 시 자동 실행: {}\n서비스 연결: {}",
        if loaded { "등록됨" } else { "없음" },
        if healthy { "정상" } else { "연결 안 됨" }
    )))
}

/// 앱이 등록한 유닛만 다시 시작한다. 새 배정 차단·lease 검사는 호출한 쪽(`service_version::restart`)이 이미 했다.
/// 앱을 새 폴더로 옮겨 설치했다면(유닛의 실행 파일이 지금 실행 파일과 다르면) 유닛을 먼저 새 실행 파일로 고친다.
pub(crate) fn service_kickstart(paths: &Paths) -> Result<(), ApiError> {
    super::platform()?;
    let Some(mut record): Option<ServiceInstall> = read_owned(&paths.home.join("service-install.json"))? else {
        return Err(error("UNMANAGED_SERVICE", "앱이 설치한 자동 실행 기록이 없어 서비스를 다시 시작하지 않았어요. `aam service install`로 먼저 등록해 주세요."));
    };
    let unit = unit_path()?;
    if !owned_unit(&record, &unit)? {
        return Err(error("SERVICE_NOT_LOADED", "자동 실행이 등록돼 있지 않아요. `aam service install`로 먼저 등록해 주세요."));
    }
    let service = current_service().map_err(|_| error("BINARY_MISSING", "등록할 서비스 파일이 없어요. 서비스는 그대로 뒀어요."))?;
    let contents = unit_contents(&service, &user_home()?, paths)?;
    if record.plist_contents != contents {
        record.binary_path = service;
        record.plist_contents = contents.clone();
        save(&paths.home.join("service-install.json"), &record)?;
        atomic_write(&unit, contents.as_bytes())?;
        run(&["daemon-reload"])?;
    }
    if !run(&["restart", UNIT])? {
        return Err(error("SERVICE_RESTART_FAILED", "서비스를 다시 시작하지 못했어요. 잠시 뒤 다시 시도해 주세요."));
    }
    Ok(())
}

pub fn service_uninstall(paths: &Paths) -> Result<String, ApiError> {
    shutdown(paths, true)
}

pub fn service_stop(paths: &Paths) -> Result<String, ApiError> {
    shutdown(paths, false)
}

fn shutdown(paths: &Paths, remove_installation: bool) -> Result<String, ApiError> {
    super::platform()?;
    let record_path = paths.home.join("service-install.json");
    let Some(mut record): Option<ServiceInstall> = read_owned(&record_path)? else {
        if !remove_installation {
            return Err(error("UNMANAGED_SERVICE", "앱이 설치한 자동 실행 기록이 없어 서비스를 안전하게 끌 수 없어요. 직접 켠 서비스는 그 터미널에서 종료해 주세요."));
        }
        return Ok("앱 설치 기록이 없어요. 자동 실행과 사용자 파일은 바꾸지 않았어요.".into());
    };
    let unit = unit_path()?;
    let unit_exists = owned_unit(&record, &unit)?;
    if active()? {
        let prepared = call(paths, "service.prepareUninstall", json!({}))?;
        let permit = prepared.get("permit").and_then(|v| v.as_str()).filter(|v| !v.is_empty());
        if prepared.get("safe").and_then(|v| v.as_bool()) != Some(true) || permit.is_none() {
            return Err(error("INVALID_UNINSTALL_PERMIT", "새 배정 차단과 사용 중 안전 검사를 확인하지 못해 서비스를 끄지 않았어요."));
        }
        record.uninstall_permit = permit.map(str::to_owned);
        if let Err(failure) = save(&record_path, &record) {
            let _ = call(paths, "service.cancelUninstall", json!({"permit":record.uninstall_permit}));
            return Err(failure);
        }
        if !matches!(run(&["stop", UNIT]), Ok(true)) {
            let restored = call(paths, "service.cancelUninstall", json!({"permit":record.uninstall_permit}));
            if restored.is_ok() {
                record.uninstall_permit = None;
                save(&record_path, &record)?;
            }
            return Err(error("SERVICE_BOOTOUT_FAILED", "서비스가 멈췄는지 확인하지 못했어요. 설치 파일은 그대로 뒀어요. 배정이 멈춰 있으면 aam service install로 다시 열어 주세요."));
        }
        if active()? {
            return Err(error("SERVICE_STILL_LOADED", "서비스가 아직 실행 중이라 설치 파일은 그대로 뒀어요."));
        }
    } else if call(paths, "status.read", json!({})).is_ok() {
        return Err(error("UNMANAGED_SERVICE", "자동 실행이 아닌 방식으로 켜진 서비스는 이 명령으로 끄지 않아요."));
    } else if paths.database.exists() && record.uninstall_permit.is_none() {
        return Err(error("LEASE_STATE_UNKNOWN", "서비스는 꺼져 있지만 저장된 사용 중 상태를 확인하지 못해요. 서비스를 다시 켠 뒤 안전하게 지워 주세요."));
    }
    if !remove_installation {
        return Ok("새 배정과 사용 중·불확실 상태의 안전 조건을 확인한 뒤 서비스를 껐어요. 자동 실행 유닛과 계정·프로필·로그는 그대로 뒀어요. aam service install로 다시 연결할 수 있어요.".into());
    }
    if unit_exists {
        let _ = run(&["disable", UNIT]);
        fs::remove_file(&unit).map_err(io_error)?;
        let _ = run(&["daemon-reload"]);
    }
    fs::remove_file(record_path).map_err(io_error)?;
    Ok("새 배정과 사용 중·불확실 상태의 안전 조건을 확인한 뒤, 앱이 설치한 자동 실행만 지웠어요. 계정·프로필·로그는 그대로 뒀어요.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_quotes_spaces_specifiers_and_dollar_signs() {
        assert_eq!(quote("AAM_HOME=/home/a b/AI Account Manager", false), "\"AAM_HOME=/home/a b/AI Account Manager\"");
        assert_eq!(quote("/opt/100%/a$b\"c", true), "\"/opt/100%%/a$$b\\\"c\"");
        assert_eq!(quote("x\ny", false), "\"x y\"");
    }

    #[test]
    fn unit_runs_the_service_in_the_foreground_with_a_fixed_environment() {
        let dir = PathBuf::from("/home/a/.local/share/AI Account Manager");
        let paths = Paths { home: dir.clone(), socket: dir.join("run/x.sock"), database: dir.join("state.sqlite3"), profiles: dir.join("profiles") };
        let text = unit_contents(Path::new("/home/a/.local/lib/ojak/0.38.0/aam-service"), Path::new("/home/a"), &paths).unwrap();
        assert!(text.contains("ExecStart=\"/home/a/.local/lib/ojak/0.38.0/aam-service\"\n"));
        assert!(text.contains("Environment=\"AAM_HOME=/home/a/.local/share/AI Account Manager\"\n"));
        assert!(text.contains("Environment=\"PATH=/home/a/.local/bin:/home/a/.bun/bin:/home/a/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\"\n"));
        assert!(text.contains("StandardOutput=append:/home/a/.local/share/AI Account Manager/logs/service.stdout.log\n"));
        assert!(text.contains("Restart=always") && text.contains("WantedBy=default.target"));
    }
}
