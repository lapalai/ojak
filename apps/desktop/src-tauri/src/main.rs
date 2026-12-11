#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use aam_protocol::{ApiError, LaunchIntent, Paths, Snapshot};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::{
    io::{BufRead, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, LazyLock,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Emitter, Manager,
};

/// 앱 종료를 사용자가 확인했는지. 확인 전 종료 요청(⌘Q·Dock·트레이)은 화면의 확인 창으로 돌린다.
static QUIT_CONFIRMED: AtomicBool = AtomicBool::new(false);
const CONFIRM_QUIT_EVENT: &str = "ojak://confirm-quit";

/// 종료 확인 창을 띄운다. 창이 숨겨져 있으면 먼저 보여 준다.
fn request_quit(app: &tauri::AppHandle) {
    show_main(app);
    let _ = app.emit(CONFIRM_QUIT_EVENT, ());
}

/// 대시보드를 앞으로 가져온다. 창을 닫아 트레이로만 있던 동안 숨겼던 Dock 아이콘도 되살린다.
fn show_main(app: &tauri::AppHandle) {
    if let Some(popover) = app.get_webview_window(POPOVER) {
        set_shown(&popover, false);
    }
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    if let Some(window) = app.get_webview_window("main") {
        set_shown(&window, true);
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// 창을 보이거나 숨기고, 그 창의 화면에만 알린다. `emit`은 모든 창에 가므로 팝오버를 닫을 때 대시보드까지
/// 멈추지 않도록 `emit_to`로 이 창만 겨눈다. WebView2는 창을 숨겨도 웹뷰를 계속 그리므로 Windows에서만 웹뷰도
/// 함께 숨긴다. macOS에서 웹뷰를 숨기면 팝오버가 열리자마자 다시 닫혀(0.5.6~0.5.7) 창만 숨긴다(WebKit은 그리지 않는다).
fn set_shown(window: &tauri::WebviewWindow, shown: bool) {
    #[cfg(windows)]
    let webview: &tauri::Webview = window.as_ref();
    if shown {
        let _ = window.show();
        #[cfg(windows)]
        let _ = webview.show();
    } else {
        #[cfg(windows)]
        let _ = webview.hide();
        let _ = window.hide();
    }
    let _ = window.emit_to(tauri::EventTarget::webview_window(window.label()), VISIBILITY_EVENT, shown);
}

const POPOVER: &str = "popover";
/// 창이 실제로 보이는지(`true`) 숨겨졌는지(`false`)를 그 창의 화면에 알린다. 화면은 숨겨진 동안 주기 조회를 멈춘다.
/// WebKit·WebView2는 창을 숨겨도 `document.hidden`을 항상 바꾸지 않으므로 이 이벤트를 기준으로 삼는다.
const VISIBILITY_EVENT: &str = "ojak://window-visible";
use popover_layout::WIDTH as POPOVER_WIDTH;

struct PopoverLayout {
    tray: Option<tauri::Rect>,
    height: f64,
}

static POPOVER_LAYOUT: LazyLock<Mutex<PopoverLayout>> = LazyLock::new(|| {
    Mutex::new(PopoverLayout { tray: None, height: 460.0 })
});

/// Opening and content resizing use the same tray anchor and target-monitor geometry.
fn layout_popover(popover: &tauri::WebviewWindow, rect: tauri::Rect, height: f64) {
    // 아이콘 중심을 품은 모니터를 직접 찾는다. 모니터마다 배율이 다르므로 그 모니터 배율로 바꿔 비교한다.
    let contains = |m: &tauri::Monitor| {
        let p = rect.position.to_physical::<f64>(m.scale_factor());
        let s = rect.size.to_physical::<f64>(m.scale_factor());
        let (cx, cy) = (p.x + s.width / 2.0, p.y + s.height / 2.0);
        let (mx, my) = (m.position().x as f64, m.position().y as f64);
        cx >= mx && cx < mx + m.size().width as f64 && cy >= my && cy < my + m.size().height as f64
    };
    let monitor = popover.available_monitors().ok().and_then(|all| all.into_iter().find(|m| contains(m)))
        .or_else(|| popover.primary_monitor().ok().flatten());
    let Some(monitor) = monitor else { return };
    let scale = monitor.scale_factor();
    let position = rect.position.to_physical::<f64>(scale);
    let size = rect.size.to_physical::<f64>(scale);
    let area = monitor.work_area();
    let placement = popover_layout::place(
        popover_layout::Rect { left: position.x, top: position.y, width: size.width, height: size.height },
        popover_layout::Rect { left: area.position.x as f64, top: area.position.y as f64, width: area.size.width as f64, height: area.size.height as f64 },
        scale,
        height,
        cfg!(target_os = "macos"),
    );
    // Move to the target monitor before applying its physical size; the old monitor's DPI must not resize it.
    let _ = popover.set_position(tauri::PhysicalPosition::new(placement.x, placement.y));
    let _ = popover.set_size(tauri::PhysicalSize::new(placement.width as u32, placement.height as u32));
}

/// 트레이(메뉴바) 아이콘 옆에 팝오버를 연다. 열려 있으면 닫는다.
fn toggle_popover(app: &tauri::AppHandle, rect: tauri::Rect) {
    let Some(popover) = app.get_webview_window(POPOVER) else { return };
    if popover.is_visible().unwrap_or(false) {
        set_shown(&popover, false);
        return;
    }
    let mut layout = POPOVER_LAYOUT.lock();
    layout.tray = Some(rect);
    layout_popover(&popover, rect, layout.height);
    set_shown(&popover, true);
    let _ = popover.set_focus();
    let _ = popover.emit_to(tauri::EventTarget::webview_window(POPOVER), "ojak://popover-shown", ());
}

#[tauri::command]
fn resize_popover(app: tauri::AppHandle, height: f64) {
    if !height.is_finite() || height <= 0.0 {
        return;
    }
    let mut layout = POPOVER_LAYOUT.lock();
    layout.height = height.min(popover_layout::MAX_HEIGHT);
    if let (Some(popover), Some(rect)) = (app.get_webview_window(POPOVER), layout.tray) {
        layout_popover(&popover, rect, layout.height);
    }
}

#[tauri::command]
fn open_dashboard(app: tauri::AppHandle) {
    show_main(&app);
}

#[tauri::command]
fn hide_popover(app: tauri::AppHandle) {
    if let Some(popover) = app.get_webview_window(POPOVER) {
        set_shown(&popover, false);
    }
}

/// 브릿지 공급자 ID를 계정 저장소의 provider 값으로 맞춘다(`apps/desktop/src/state.ts` providerAliases와 같은 표).
fn account_provider(bridge: &str) -> &str {
    match bridge {
        "openai-codex" => "openai",
        "google-antigravity" => "google",
        "xai-oauth" => "xai",
        "zai" => "other",
        other => other,
    }
}

/// 계정의 남은 한도(%). 모든 모델에 걸리는 한도와, 지금 쓰는 모델에만 걸리는 한도(Fable 주간 등) 중 가장 적게 남은 값.
/// 신선한 관측이 하나도 없으면 `None`.
fn remaining_percent(account: &aam_protocol::Account, model: &str, stale_ms: i64, now: i64) -> Option<f64> {
    account
        .buckets
        .iter()
        .filter(|bucket| bucket.model.as_deref().is_none_or(|limited| model.to_ascii_lowercase().contains(&limited.to_ascii_lowercase())))
        .filter(|bucket| {
            matches!(bucket.status.as_str(), "known" | "exhausted")
                && now.saturating_sub(bucket.observed_at) <= stale_ms
                && bucket.resets_at.is_none_or(|reset| reset > now)
        })
        .filter_map(|bucket| if bucket.status == "exhausted" { Some(100.0) } else { bucket.used_percent.filter(|used| used.is_finite()) })
        .map(|used| (100.0 - used).clamp(0.0, 100.0))
        .reduce(f64::min)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AppInfo {
    version: String,
    protocol_version: u32,
    integration_version: u32,
    identifier: String,
    platform: String,
    home: String,
    contact: bool,
}

#[tauri::command]
fn app_info(app: tauri::AppHandle) -> Result<AppInfo, ApiError> {
    Ok(AppInfo {
        version: app.package_info().version.to_string(),
        protocol_version: aam_protocol::PROTOCOL_VERSION,
        integration_version: aam_protocol::INTEGRATION_VERSION,
        identifier: app.config().identifier.clone(),
        platform: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        home: paths()?.home.to_string_lossy().into_owned(),
        contact: CONTACT_URL.is_some(),
    })
}

/// `tauri.conf.json`의 `plugins.updater.pubkey`와 같은 자리표시자.
/// 이 값이면 업데이트 확인을 하지 않고 화면에서도 업데이트 UI를 숨긴다.
const UPDATER_PUBKEY_PLACEHOLDER: &str = "REPLACE_WITH_TAURI_UPDATER_PUBKEY";
const UPDATE_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
#[cfg(unix)]
const LAUNCHCTL: &str = "/bin/launchctl";
#[cfg(unix)]
const SERVICE_LABEL: &str = "ai.aam.service";

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateOffer {
    version: String,
    notes: String,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateStatus {
    enabled: bool,
    available: Option<UpdateOffer>,
    error: Option<String>,
}

struct UpdateCache {
    at: i64,
    available: Option<UpdateOffer>,
}

static UPDATE_CACHE: std::sync::Mutex<Option<UpdateCache>> = std::sync::Mutex::new(None);

fn updater_pubkey(app: &tauri::AppHandle) -> String {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|value| value.get("pubkey"))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn updater_configured(pubkey: &str) -> bool {
    let pubkey = pubkey.trim();
    !pubkey.is_empty() && pubkey != UPDATER_PUBKEY_PLACEHOLDER
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn clean_notes(notes: &str) -> String {
    let mut out = String::new();
    for ch in notes.chars() {
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
        if out.len() >= 8_000 {
            break;
        }
    }
    out
}

fn update_failed(error: impl std::fmt::Display) -> ApiError {
    let mut message = error.to_string().replace(['\n', '\r'], " ");
    // 업데이트 서버에 받을 수 있는 릴리스 정보(latest.json)가 없을 때 나오는 updater 문구다. 원문만으로는 다음 행동을 알 수 없다.
    if message == "Could not fetch a valid release JSON from the remote" {
        message = "업데이트 서버에서 공개된 릴리스 정보를 찾지 못했습니다. 아직 공개 배포된 버전이 없거나 다운로드 저장소에 접근할 수 없습니다. 새 설치 파일을 받아 직접 설치해 주세요.".into();
    }
    if message.len() > 400 {
        message.truncate(400);
    }
    ApiError::new("UPDATE_FAILED", message)
}

fn cached_update(now: i64) -> Option<UpdateStatus> {
    let guard = UPDATE_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let cached = guard.as_ref()?;
    if now.saturating_sub(cached.at) >= UPDATE_INTERVAL_MS {
        return None;
    }
    Some(UpdateStatus {
        enabled: true,
        available: cached.available.clone(),
        error: None,
    })
}

fn store_update(available: Option<UpdateOffer>) {
    let mut guard = UPDATE_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(UpdateCache { at: unix_ms(), available });
}

#[cfg(unix)]
fn service_kickstart_target(uid: u32) -> String {
    format!("gui/{uid}/{SERVICE_LABEL}")
}

#[cfg(unix)]
fn launch_agent_plist() -> Result<PathBuf, ApiError> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| ApiError::new("HOME_MISSING", "사용자 HOME 절대 경로가 필요합니다."))?;
    Ok(home.join("Library/LaunchAgents").join(format!("{SERVICE_LABEL}.plist")))
}

#[cfg(unix)]
/// 절대 경로의 launchctl만 호출한다. 셸을 거치지 않는다.
fn run_launchctl(args: &[&str]) -> Result<(), ApiError> {
    let mut child = Command::new(LAUNCHCTL)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ApiError::new("LAUNCHCTL_FAILED", "launchctl을 시작하지 못했습니다."))?;
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait().map_err(|_| ApiError::new("LAUNCHCTL_FAILED", "launchctl 상태를 확인하지 못했습니다."))? {
            Some(status) if status.success() => return Ok(()),
            Some(_) => {
                return Err(ApiError::new(
                    "SERVICE_RESTART_FAILED",
                    "관리 서비스를 다시 시작하지 못했습니다. 앱 파일은 이미 바뀌었을 수 있습니다. 서비스 재시작을 다시 시도하세요.",
                ));
            }
            None if Instant::now() >= until => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ApiError::new("LAUNCHCTL_TIMEOUT", "launchctl 응답 시간이 초과되었습니다."));
            }
            None => thread::sleep(Duration::from_millis(40)),
        }
    }
}

#[cfg(windows)]
fn kickstart_managed_service_sync() -> Result<(), ApiError> {
    aam_launcher::install::service_restart(&paths()?, false)
}

#[cfg(unix)]
fn kickstart_managed_service_sync() -> Result<(), ApiError> {
    let plist = launch_agent_plist()?;
    if plist.symlink_metadata().is_err() {
        return Ok(());
    }
    let target = service_kickstart_target(unsafe { libc::geteuid() });
    run_launchctl(&["kickstart", "-k", &target])
}

async fn kickstart_managed_service() -> Result<(), ApiError> {
    tauri::async_runtime::spawn_blocking(kickstart_managed_service_sync)
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "서비스 재시작 처리 중 오류가 발생했습니다"))?
}

fn relaunch(app: tauri::AppHandle) -> ! {
    stop_hub_request_on_exit();
    QUIT_CONFIRMED.store(true, Ordering::SeqCst);
    // `restart()`는 메인 스레드에서 종료 이벤트 없이 바로 새 프로세스를 띄운다. 단일 실행 잠금을 먼저 풀어야
    // 새 프로세스가 이 프로세스를 "이미 실행 중"으로 보고 스스로 끝나지 않는다.
    #[cfg(any(windows, target_os = "macos"))]
    tauri_plugin_single_instance::destroy(&app);
    app.restart();
}

async fn remote_update(app: &tauri::AppHandle) -> Result<Option<UpdateOffer>, ApiError> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(update_failed)?;
    let Some(update) = updater.check().await.map_err(update_failed)? else {
        return Ok(None);
    };
    Ok(Some(UpdateOffer {
        version: update.version,
        notes: clean_notes(update.body.as_deref().unwrap_or("")),
    }))
}

fn publish_update_status(app: &tauri::AppHandle, status: &UpdateStatus) {
    let _ = app.emit("ojak://update-status", status);
}

/// 서명 공개키가 자리표시자면 `enabled: false`만 돌려주고 네트워크 확인을 하지 않는다.
#[tauri::command]
async fn updates_status(app: tauri::AppHandle, force: bool) -> Result<UpdateStatus, ApiError> {
    if !updater_configured(&updater_pubkey(&app)) {
        let status = UpdateStatus { enabled: false, available: None, error: None };
        publish_update_status(&app, &status);
        return Ok(status);
    }
    if !force {
        if let Some(status) = cached_update(unix_ms()) {
            publish_update_status(&app, &status);
            return Ok(status);
        }
    }
    let status = match remote_update(&app).await {
        Ok(available) => {
            store_update(available.clone());
            UpdateStatus { enabled: true, available, error: None }
        }
        Err(error) => UpdateStatus { enabled: true, available: None, error: Some(error.message) },
    };
    publish_update_status(&app, &status);
    Ok(status)
}

/// 서명한 업데이트를 설치한 뒤 LaunchAgent를 다시 시작하고 앱을 재실행한다.
#[tauri::command]
async fn install_update(app: tauri::AppHandle) -> Result<(), ApiError> {
    if !updater_configured(&updater_pubkey(&app)) {
        return Err(ApiError::new("UPDATE_DISABLED", "업데이트 서명이 설정되지 않았습니다"));
    }
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(update_failed)?;
    let Some(update) = updater.check().await.map_err(update_failed)? else {
        return Err(ApiError::new("UPDATE_NONE", "설치할 업데이트가 없습니다"));
    };
    update.download_and_install(|_, _| {}, || {}).await.map_err(update_failed)?;
    kickstart_managed_service().await?;
    relaunch(app);
}

/// 설치는 끝났는데 서비스 재시작만 실패한 경우. launchctl 후 앱을 재실행한다.
#[tauri::command]
async fn restart_after_update(app: tauri::AppHandle) -> Result<(), ApiError> {
    kickstart_managed_service().await?;
    relaunch(app);
}

/// 앱과 실행 중인 서비스의 버전 비교. 앱만 DMG로 덮어쓴 뒤 예전 서비스가 남았는지 화면이 알리는 데 쓴다.
/// 비교만 하고 아무것도 바꾸지 않는다. 서비스가 응답하지 않으면 오류를 돌려준다.
#[tauri::command]
async fn service_version_status() -> Result<aam_launcher::service_version::VersionReport, ApiError> {
    let paths = paths()?;
    tauri::async_runtime::spawn_blocking(move || aam_launcher::service_version::read_report(&paths))
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "서비스 버전 확인 중 오류가 발생했습니다"))?
}

/// 서비스를 다시 시작하면 끊길 작업의 개수(관리 CLI 대화·omp 응답). 읽기 전용이며 계정·경로·프롬프트는 담지 않는다.
#[tauri::command]
async fn service_busy_preview() -> Result<aam_launcher::service_version::BusyReport, ApiError> {
    let paths = paths()?;
    tauri::async_runtime::spawn_blocking(move || aam_launcher::service_version::busy_preview(&paths))
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "서비스 상태 확인 중 오류가 발생했습니다"))?
}

/// 사용자가 [서비스 다시 시작]을 눌렀을 때만 부른다. `force`가 거짓이면 끊길 작업이 있을 때 아무것도 바꾸지 않고
/// `status: "busy"`와 그 작업을 돌려준다. `force`는 화면이 목록을 보여 주고 사용자가 확인한 뒤에만 참이다.
/// 끝나면 서비스 버전이 앱과 같은지 확인한다. 실패하면 오류 코드를 그대로 돌려주고 기존 서비스는 그대로 둔다.
#[tauri::command]
async fn service_restart(force: bool) -> Result<aam_launcher::service_version::RestartReport, ApiError> {
    let paths = paths()?;
    tauri::async_runtime::spawn_blocking(move || aam_launcher::service_version::restart(&paths, force))
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "서비스 재시작 처리 중 오류가 발생했습니다"))?
}


/// 종료 방식: `keep`은 앱만 닫고 관리 서비스를 유지, `deactivate`는 Ojak 연결을 모두 되돌린 뒤 닫는다.
#[tauri::command]
async fn quit_app(app: tauri::AppHandle, mode: String) -> Result<String, ApiError> {
    let report = match mode.as_str() {
        "keep" => String::new(),
        "deactivate" => {
            let report = run_management(vec!["deactivate"]).await?;
            // 연결을 모두 끄면 로그인 자동 실행도 끈다. 해제를 readback으로 확인한 뒤에만 종료한다.
            if get_autostart(app.clone())? {
                set_autostart(app.clone(), false)?;
                if get_autostart(app.clone())? {
                    return Err(ApiError::new("AUTOSTART_FAILED", "로그인 자동 실행을 끄지 못했습니다. 앱을 종료하지 않았습니다."));
                }
            }
            report
        }
        _ => return Err(ApiError::new("INVALID_ACTION", "지원하지 않는 종료 방식입니다.")),
    };
    QUIT_CONFIRMED.store(true, Ordering::SeqCst);
    app.exit(0);
    Ok(report)
}

#[tauri::command]
async fn refresh_integrations() -> Result<String, ApiError> {
    run_management(vec!["integration", "refresh-extensions"]).await
}

#[tauri::command]
async fn deactivate_plan(app: tauri::AppHandle) -> Result<String, ApiError> {
    let mut plan = run_management(vec!["deactivate", "--dry-run"]).await?;
    if get_autostart(app)? {
        plan.push_str(&format!("\n- {}", tr("Turn off opening Ojak at login", "로그인할 때 Ojak 자동 실행 끄기", "Matikan pembukaan Ojak saat login")));
    }
    Ok(plan)
}

/// 로그인 자동 실행으로 켜졌을 때 넘기는 인수. 이때는 대시보드를 띄우지 않고 메뉴바에만 둔다.
const AUTOSTART_ARG: &str = "--autostart";

#[tauri::command]
fn get_autostart(app: tauri::AppHandle) -> Result<bool, ApiError> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch()
        .is_enabled()
        .map_err(|_| ApiError::new("AUTOSTART_UNKNOWN", "로그인 자동 실행 상태를 확인하지 못했습니다."))
}

#[tauri::command]
fn set_autostart(app: tauri::AppHandle, enabled: bool) -> Result<bool, ApiError> {
    use tauri_plugin_autostart::ManagerExt;
    let manager = app.autolaunch();
    let result = if enabled { manager.enable() } else { manager.disable() };
    result.map_err(|_| ApiError::new("AUTOSTART_FAILED", "로그인 자동 실행 설정을 바꾸지 못했습니다."))?;
    // 사용자가 한 번 고른 값은 다음 실행의 첫 실행 기본값보다 우선한다.
    write_ui_setting("autostartChosen", json!(true))?;
    get_autostart(app)
}

/// 설치본을 처음 실행할 때 한 번만 로그인 자동 실행을 켠다. 사용자가 끈 뒤에는 다시 켜지 않는다.
/// 개발 빌드는 target 경로를 등록하지 않도록 건너뛴다.
fn default_autostart(app: &tauri::AppHandle) {
    if cfg!(debug_assertions) || read_ui_settings().get("autostartChosen").is_some() {
        return;
    }
    use tauri_plugin_autostart::ManagerExt;
    if app.autolaunch().enable().is_ok() {
        let _ = write_ui_setting("autostartChosen", json!(true));
    }
}

fn paths() -> Result<Paths, ApiError> {
    Paths::discover().map_err(|e| ApiError::new("PATH_ERROR", e.to_string()))
}
/// GUI 앱이 콘솔 프로그램(aam)을 부를 때 Windows에서 콘솔 창이 깜박이지 않게 한다.
fn hidden(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}
fn launcher() -> Result<PathBuf, ApiError> {
    let executable =
        std::env::current_exe().map_err(|e| ApiError::new("INSTALLATION_ERROR", e.to_string()))?;
    // Windows 실행 파일은 확장자가 붙는다(is_file은 PATHEXT를 보완하지 않는다).
    let sibling = executable.parent().unwrap().join(format!("aam{}", std::env::consts::EXE_SUFFIX));
    if sibling.is_file() {
        return Ok(sibling);
    }
    Err(ApiError::new(
        "INSTALLATION_ERROR",
        "앱에 포함된 aam 실행 파일을 찾을 수 없습니다. 앱을 다시 설치하세요.",
    ))
}
#[tauri::command]
async fn rpc(method: String, params: Value) -> Result<Value, ApiError> {
    // WebView에는 임의 RPC나 프로세스 실행 권한을 제공하지 않습니다.
    if ![
        "status.read",
        "quota.refresh",
        "route.explain",
        "policy.update",
        "account.register",
        "account.apiKeyAdd",
        "account.update",
        "account.remove",
        "lease.reclaim",
        "resetCredits.read",
        "resetCredits.redeem",
        "hub.status",
        "hub.accounts",
        "hub.setAccountEnabled",
        "hub.failover",
        "hub.approvals",
        "hub.approve",
    ]
    .contains(&method.as_str())
    {
        return Err(ApiError::new(
            "METHOD_DENIED",
            "화면에서 사용할 수 없는 관리 명령입니다",
        ));
    }
    let p = paths()?;
    let result = tauri::async_runtime::spawn_blocking(move || aam_protocol::call(&p, &method.clone(), params).map(|value| (method, value)))
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "관리 요청 처리 중 오류가 발생했습니다"))??;
    let (method, value) = result;
    // 연결을 이미 설치했다면 새로 실행 가능해진 도구의 `claude`·`codex` shim을 더한다. 실패해도 등록은 유지한다.
    if method == "account.register" && value.get("canLaunch").and_then(Value::as_bool) == Some(true) {
        let tool = match value.get("tool").and_then(Value::as_str) {
            Some("claude") => Some("claude"),
            Some("codex") => Some("codex"),
            _ => None,
        };
        if let Some(tool) = tool {
            let _ = run_management(vec!["integration", "extend", "--tool", tool]).await;
        }
    }
    Ok(value)
}
#[cfg(unix)]
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}
/// Windows: 새 콘솔 창에서 aam을 직접 실행한다. 인수는 argv로 넘기며 셸·스크립트 파일을 거치지 않는다.
/// 기본 터미널이 Windows Terminal이면 그 창으로 열린다.
#[cfg(windows)]
fn open_terminal(args: Vec<String>) -> Result<Value, ApiError> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    let p = paths()?;
    p.prepare()
        .map_err(|e| ApiError::new("PATH_ERROR", e.to_string()))?;
    Command::new(launcher()?)
        .args(args)
        .env("AAM_HOME", &p.home)
        .env("AAM_HOLD_ON_ERROR", "1")
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .map_err(|_| ApiError::new("LAUNCH_ERROR", "새 터미널 창을 열지 못했습니다. 연결 화면에서 aam 경로를 확인하세요."))?;
    // 창을 연 것과 계정 검증·native CLI 실행 성공은 다릅니다.
    Ok(json!({"opened":true}))
}

#[cfg(unix)]
fn open_terminal(args: Vec<String>) -> Result<Value, ApiError> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let p = paths()?;
    p.prepare()
        .map_err(|e| ApiError::new("PATH_ERROR", e.to_string()))?;
    let dir = p.home.join("launches");
    std::fs::create_dir_all(&dir).map_err(|e| ApiError::new("PATH_ERROR", e.to_string()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| ApiError::new("PATH_ERROR", e.to_string()))?;
    let script = dir.join(format!("{}.command", aam_protocol::new_id()));
    let exe = launcher()?;
    let command = std::iter::once(exe.to_string_lossy().to_string())
        .chain(args)
        .map(|s| shell_quote(&s))
        .collect::<Vec<_>>()
        .join(" ");
    let content = format!(
        "#!/bin/zsh\nexport AAM_HOME={}\n/bin/rm -- \"$0\"\nexec {}\n",
        shell_quote(&p.home.to_string_lossy()),
        command
    );
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&script)
        .map_err(|e| ApiError::new("LAUNCH_ERROR", e.to_string()))?;
    file.write_all(content.as_bytes())
        .map_err(|e| ApiError::new("LAUNCH_ERROR", e.to_string()))?;
    let status = Command::new("/usr/bin/open")
        .args(["-a", "Terminal"])
        .arg(&script)
        .status()
        .map_err(|e| ApiError::new("LAUNCH_ERROR", e.to_string()))?;
    if !status.success() {
        let _ = std::fs::remove_file(script);
        return Err(ApiError::new(
            "LAUNCH_ERROR",
            "Terminal을 열지 못했습니다. 연결 화면에서 aam 경로를 확인하세요.",
        ));
    }
    // 터미널을 연 것과 계정 검증·native CLI 실행 성공은 다릅니다.
    Ok(json!({"opened":true}))
}

/// 터미널에 명령을 "입력만" 해 두는 `.zshrc` 조각. 사용자 설정(PATH·별칭·프롬프트)을 먼저 읽은 뒤, 첫 프롬프트에서
/// 한 번만 입력줄에 채우고 지운다. 실행하지 않는다. 채울 문장은 환경변수 `OJAK_PREFILL`로만 받는다.
#[cfg(unix)]
const PREFILL_ZSHRC: &str = r#"_ojak_real="${OJAK_REAL_ZDOTDIR:-$HOME}"
export ZDOTDIR="$_ojak_real"
[[ -r "$_ojak_real/.zshenv" ]] && source "$_ojak_real/.zshenv" 2>/dev/null
[[ -r "$_ojak_real/.zshrc" ]] && source "$_ojak_real/.zshrc"
unset _ojak_real OJAK_REAL_ZDOTDIR
if [[ -n "$OJAK_PREFILL" ]]; then
  _ojak_fill() { print -z -- "$OJAK_PREFILL"; unset OJAK_PREFILL; add-zsh-hook -d precmd _ojak_fill; unfunction _ojak_fill; }
  autoload -Uz add-zsh-hook
  add-zsh-hook precmd _ojak_fill
fi
"#;

/// 입력해 둘 수 있는 명령. 임의 문자열은 받지 않는다. 사용자가 Enter를 쳐야 실행되는 공식 CLI 이름뿐이다.
fn prefill_word(tool: &str) -> Option<&'static str> {
    match tool {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        _ => None,
    }
}

/// 사용자의 원래 ZDOTDIR(없으면 홈)과 임시 폴더로 `.command` 본문을 만든다. 경로는 모두 따옴표로 감싼다.
#[cfg(unix)]
fn prefill_script(temp_dir: &std::path::Path, real_zdotdir: &str, word: &str) -> String {
    format!(
        "#!/bin/zsh\n/bin/rm -- \"$0\"\nexport OJAK_REAL_ZDOTDIR={real}\nexport OJAK_PREFILL={word}\nexport ZDOTDIR={temp}\nexec /bin/zsh -i\n",
        real = shell_quote(real_zdotdir),
        word = shell_quote(word),
        temp = shell_quote(&temp_dir.to_string_lossy()),
    )
}

/// macOS: Terminal.app을 사용자 zsh 환경 그대로 열고 `claude`/`codex`를 입력줄에 채워 둔다(실행하지 않는다).
/// 그 밖의 환경(Windows 등)은 열지 않고 `prefilled:false`를 돌려 화면이 복사 버튼을 보이게 한다.
#[cfg(unix)]
#[tauri::command]
async fn open_prefilled_terminal(tool: String) -> Result<Value, ApiError> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let word = prefill_word(&tool).ok_or_else(|| ApiError::new("INVALID_PARAMS", "Claude Code나 Codex만 열 수 있어요."))?;
    if !cfg!(target_os = "macos") {
        return Ok(json!({"opened": false, "prefilled": false}));
    }
    // 사용자의 zsh가 아니면(bash·fish) 채우는 방법이 달라서 열지 않는다. 화면이 복사 버튼으로 안내한다.
    let shell = std::env::var("SHELL").unwrap_or_default();
    if !shell.ends_with("/zsh") {
        return Ok(json!({"opened": false, "prefilled": false}));
    }
    let p = paths()?;
    p.prepare().map_err(|e| ApiError::new("PATH_ERROR", e.to_string()))?;
    let dir = p.home.join("launches");
    std::fs::create_dir_all(&dir).map_err(|e| ApiError::new("PATH_ERROR", e.to_string()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| ApiError::new("PATH_ERROR", e.to_string()))?;
    let id = aam_protocol::new_id();
    // 임시 ZDOTDIR: 이 폴더의 .zshrc가 사용자 설정을 읽은 뒤 입력만 채운다. 셸이 읽고 나면 스크립트가 지우지는 못하므로
    // 다음 실행 때 오래된 폴더를 함께 치운다(아래 cleanup).
    let zdot = dir.join(format!("zdot-{id}"));
    std::fs::create_dir(&zdot).map_err(|e| ApiError::new("LAUNCH_ERROR", e.to_string()))?;
    std::fs::set_permissions(&zdot, std::fs::Permissions::from_mode(0o700)).map_err(|e| ApiError::new("LAUNCH_ERROR", e.to_string()))?;
    std::fs::write(zdot.join(".zshrc"), PREFILL_ZSHRC).map_err(|e| ApiError::new("LAUNCH_ERROR", e.to_string()))?;
    let real = std::env::var("ZDOTDIR").ok().filter(|value| !value.is_empty()).or_else(|| std::env::var("HOME").ok()).unwrap_or_default();
    let script = dir.join(format!("{id}.command"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&script)
        .map_err(|e| ApiError::new("LAUNCH_ERROR", e.to_string()))?;
    file.write_all(prefill_script(&zdot, &real, word).as_bytes()).map_err(|e| ApiError::new("LAUNCH_ERROR", e.to_string()))?;
    drop(file);
    // 이전에 열었던 임시 폴더 중 10분 지난 것을 지운다. 방금 만든 것은 건드리지 않는다.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let old = entry.metadata().and_then(|meta| meta.modified()).ok().and_then(|time| time.elapsed().ok()).is_some_and(|age| age.as_secs() > 600);
            if name.starts_with("zdot-") && old {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    let status = Command::new("/usr/bin/open").args(["-a", "Terminal"]).arg(&script).status().map_err(|e| ApiError::new("LAUNCH_ERROR", e.to_string()))?;
    if !status.success() {
        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_dir_all(&zdot);
        return Err(ApiError::new("LAUNCH_ERROR", "Terminal을 열지 못했습니다. 연결 화면에서 aam 경로를 확인하세요."));
    }
    Ok(json!({"opened": true, "prefilled": true}))
}

/// Windows: 명령 미리 채우기는 셸(PowerShell/cmd)마다 달라 믿을 수 없다. 열지 않고 화면이 복사 버튼을 보이게 한다.
#[cfg(windows)]
#[tauri::command]
async fn open_prefilled_terminal(tool: String) -> Result<Value, ApiError> {
    prefill_word(&tool).ok_or_else(|| ApiError::new("INVALID_PARAMS", "Claude Code나 Codex만 열 수 있어요."))?;
    Ok(json!({"opened": false, "prefilled": false}))
}
#[tauri::command]
async fn launch_session(intent: LaunchIntent) -> Result<Value, ApiError> {
    if !["claude", "codex"].contains(&intent.tool.as_str())
        || intent.model.trim().is_empty()
        || !std::path::Path::new(&intent.cwd).is_dir()
    {
        return Err(ApiError::new(
            "INVALID_INTENT",
            "도구·모델·작업 폴더를 확인하세요",
        ));
    }
    let p = paths()?;
    let copied = intent.clone();
    let decision = tauri::async_runtime::spawn_blocking(move || {
        aam_protocol::call(&p, "route.explain", json!({"intent":copied}))
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "배정 확인에 실패했습니다"))??;
    if decision
        .get("selectedAccountId")
        .and_then(Value::as_str)
        .is_none()
    {
        return Err(ApiError::new("NO_ELIGIBLE_ACCOUNT","이 작업을 실행할 수 있는 계정이 없습니다. 계정 인증·사용량·동시 실행 상태를 확인하세요."));
    }
    let mut args = vec![
        "run".into(),
        intent.tool,
        "--model".into(),
        intent.model,
        "--cwd".into(),
        intent.cwd,
    ];
    if let Some(id) = intent.account_id {
        args.extend(["--account".into(), id]);
    }
    if let Some(id) = intent.resume_session_id {
        args.extend(["--resume-session".into(), id]);
    }
    open_terminal(args)
}
mod provider_login;
mod reset_web;
mod local_usage;
mod popover_layout;
#[cfg(target_os = "macos")]
mod duplicate_app;
#[tauri::command]
async fn choose_directory(purpose: Option<String>) -> Option<String> {
    // `purpose`가 "profile"이면 공식 CLI 프로필 폴더를 고르는 대화상자다. 그 밖의 값은 작업 폴더 선택이다.
    let title = if purpose.as_deref() == Some("profile") {
        tr("Choose official CLI profile folder", "공식 CLI 프로필 폴더 선택", "Pilih folder profil CLI resmi")
    } else {
        tr("Choose AI working folder", "AI 작업 폴더 선택", "Pilih folder kerja AI")
    };
    rfd::AsyncFileDialog::new()
        .set_title(title)
        .pick_folder()
        .await
        .map(|f| f.path().to_string_lossy().to_string())
}
/// `aam`은 실패를 `aam: <문장> (<CODE>)`로 stderr에 낸다. 코드를 되살려야 화면이 표시 언어 안내를 고른다.
/// 이 모양이 아니면 예전처럼 INSTALLATION_ERROR이고, 원문은 그대로 보존한다.
fn management_error(stderr: &str) -> ApiError {
    let text = stderr.trim();
    let body = text.strip_prefix("aam: ").unwrap_or(text);
    if let Some((message, tail)) = body.rsplit_once(" (") {
        if let Some(code) = tail.strip_suffix(')') {
            let valid = (3..=64).contains(&code.len())
                && code.starts_with(|c: char| c.is_ascii_uppercase())
                && code.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
            let message = message.trim_end();
            if valid && !message.is_empty() {
                return ApiError::new(code, message);
            }
        }
    }
    ApiError::new("INSTALLATION_ERROR", text)
}
async fn run_management(args: Vec<&'static str>) -> Result<String, ApiError> {
    let exe = launcher()?;
    let p = paths()?;
    tauri::async_runtime::spawn_blocking(move || {
        let result = hidden(&mut Command::new(exe))
            .args(args)
            .env("AAM_HOME", p.home)
            .output()
            .map_err(|e| ApiError::new("INSTALLATION_ERROR", e.to_string()))?;
        let text = String::from_utf8_lossy(if result.status.success() {
            &result.stdout
        } else {
            &result.stderr
        })
        .trim()
        .to_string();
        if result.status.success() {
            Ok(text)
        } else {
            Err(management_error(&text))
        }
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "설치 작업 처리 중 오류가 발생했습니다"))?
}

/// 허브 명령(`aam hub …`·`aam-hub …`) 한 번. 초대 문자열 같은 비밀은 `input`으로 stdin에만 넘긴다(argv·환경 변수 금지).
/// 실패하면 stderr에서 `(<CODE>)` 꼬리만 되살리고, 그 모양이 아니면 원문 대신 고정 문구를 낸다(stderr 원문을 되돌리거나 남기지 않는다).
fn run_hub_program(exe: PathBuf, args: Vec<String>, input: Option<String>) -> Result<String, ApiError> {
    let failed = |message: &str| ApiError::new("HUB_COMMAND_FAILED", message);
    let mut command = Command::new(exe);
    hidden(&mut command)
        .args(args)
        .env("AAM_HOME", paths()?.home)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|_| failed("허브 프로그램을 실행하지 못했어요."))?;
    if let Some(input) = input {
        if let Some(mut stdin) = child.stdin.take() {
            // 상대가 일찍 끝나 파이프가 닫혀도 여기서 멈추지 않는다. 결과는 종료 상태가 정한다. 쓰고 나면 닫아 한 줄이 끝났음을 알린다.
            let _ = stdin.write_all(input.as_bytes()).and_then(|_| stdin.write_all(b"\n"));
        }
    }
    let output = child.wait_with_output().map_err(|_| failed("허브 프로그램의 결과를 읽지 못했어요."))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    Err(hub_failure(&String::from_utf8_lossy(&output.stderr)))
}

fn hub_failure(stderr: &str) -> ApiError {
    let error = management_error(stderr);
    if error.code == "INSTALLATION_ERROR" {
        ApiError::new("HUB_COMMAND_FAILED", "허브 명령이 실패했어요. 허브 상태를 확인한 뒤 다시 시도해 주세요.")
    } else {
        error
    }
}

/// 앱에 포함된 `aam-hub`(sidecar)를 먼저, 없으면 `~/.local/bin/aam-hub`.
fn hub_binary() -> Result<PathBuf, ApiError> {
    let name = format!("aam-hub{}", std::env::consts::EXE_SUFFIX);
    let bundled = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join(&name)));
    let installed = aam_protocol::user_home().map(|home| home.join(".local/bin").join(&name));
    [bundled, installed].into_iter().flatten().find(|path| path.is_file()).ok_or_else(|| {
        ApiError::new("HUB_BINARY_MISSING", "허브 프로그램(aam-hub)을 찾지 못했어요. 앱을 다시 설치하거나 ~/.local/bin/aam-hub을 확인해 주세요.")
    })
}

/// 이 기기가 허브(`aam-hub setup`을 마침)일 때만 허브 프로그램을 부른다.
fn hub_host_binary() -> Result<PathBuf, ApiError> {
    if !paths()?.home.join("hub.json").is_file() {
        return Err(ApiError::new("HUB_NOT_CONFIGURED", "이 기기는 허브로 설정돼 있지 않아요. 허브로 쓰려면 먼저 aam-hub setup을 실행해 주세요."));
    }
    hub_binary()
}

fn valid_device_id(value: &str) -> bool {
    value.len() == 8 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `aam-hub … --json`의 한 줄 출력을 읽는다. 모양이 맞지 않으면 내용을 오류에 넣지 않고 고정 문구를 낸다.
fn hub_output(text: &str, valid: impl Fn(&Value) -> bool) -> Result<Value, ApiError> {
    serde_json::from_str::<Value>(text).ok().filter(valid).ok_or_else(|| {
        ApiError::new("HUB_OUTPUT_INVALID", "허브 프로그램의 응답 형식이 맞지 않아요. 앱과 허브의 Ojak 버전을 확인해 주세요.")
    })
}

/// 허브에 등록한다. 초대 문자열(서비스 토큰 포함)은 stdin으로만 넘기고 로그·오류에 남기지 않는다.
#[tauri::command]
async fn hub_join(invite: String, name: Option<String>) -> Result<(), ApiError> {
    let invite = invite.trim().to_owned();
    if invite.is_empty() || invite.chars().any(char::is_control) {
        return Err(ApiError::new("HUB_INVITE_INVALID", "초대 문자열 형식이 맞지 않아요. 허브에서 만든 한 줄을 그대로 붙여 넣어 주세요."));
    }
    let mut args = vec!["hub".to_owned(), "join".to_owned()];
    if let Some(name) = name.as_deref().map(str::trim).filter(|name| !name.is_empty()) {
        // `--name=<값>` 한 덩어리로 넘겨 이름이 `-`로 시작해도 옵션으로 읽히지 않는다.
        args.push(format!("--name={name}"));
    }
    let exe = launcher()?;
    tauri::async_runtime::spawn_blocking(move || run_hub_program(exe, args, Some(invite)).map(|_| ()))
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "허브 등록 처리 중 오류가 발생했어요."))?
}

#[tauri::command]
async fn hub_leave() -> Result<(), ApiError> {
    let exe = launcher()?;
    tauri::async_runtime::spawn_blocking(move || run_hub_program(exe, vec!["hub".into(), "leave".into()], None).map(|_| ()))
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "허브 연결 해제 처리 중 오류가 발생했어요."))?
}

/// 이 기기가 허브일 때 공개 주소와 등록된 기기 목록. 서비스 토큰과 키 해시는 `aam-hub info`가 내지 않는다.
#[tauri::command]
async fn hub_host_info() -> Result<Value, ApiError> {
    let exe = hub_host_binary()?;
    tauri::async_runtime::spawn_blocking(move || {
        let text = run_hub_program(exe, vec!["info".into(), "--json".into()], None)?;
        hub_output(&text, |value| value.get("url").is_some_and(Value::is_string) && value.get("devices").is_some_and(Value::is_array))
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "허브 정보 처리 중 오류가 발생했어요."))?
}

/// 새 기기용 초대 문자열(10분·1회용). 서비스 토큰이 들어 있어 화면이 복사용으로만 쓰고 남기지 않는다.
#[tauri::command]
async fn hub_pair() -> Result<Value, ApiError> {
    let exe = hub_host_binary()?;
    tauri::async_runtime::spawn_blocking(move || {
        let text = run_hub_program(exe, vec!["pair".into(), "--json".into()], None)?;
        hub_output(&text, |value| value.get("invite").is_some_and(Value::is_string) && value.get("expiresAt").is_some_and(Value::is_i64))
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "초대 문자열 처리 중 오류가 발생했어요."))?
}

#[tauri::command]
async fn hub_revoke(device_id: String) -> Result<(), ApiError> {
    let device_id = device_id.trim().to_ascii_lowercase();
    if !valid_device_id(&device_id) {
        return Err(ApiError::new("HUB_DEVICE_ID_INVALID", "기기 번호는 8자리 영문·숫자(16진수)예요."));
    }
    let exe = hub_host_binary()?;
    tauri::async_runtime::spawn_blocking(move || {
        let text = run_hub_program(exe, vec!["revoke".into(), device_id, "--json".into()], None)?;
        hub_output(&text, |value| value.get("revoked").is_some_and(Value::is_boolean)).map(|_| ())
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "기기 폐기 처리 중 오류가 발생했어요."))?
}

/// 승인 코드로 허브에 붙이는 요청(`aam hub request --json`) 하나. 동시에 하나만 두고, 자식 프로세스를 요청 ID로 들고 있는다.
struct HubRequestSlot {
    id: String,
    pid: u32,
    child: std::sync::Arc<Mutex<Child>>,
    state: std::sync::Arc<Mutex<HubRequestState>>,
}

enum HubRequestState {
    Pending,
    Joined(String),
    Failed(ApiError),
}

static HUB_REQUEST: Mutex<Option<HubRequestSlot>> = Mutex::new(None);
/// 코드가 뜰 때까지 기다리는 최대 시간(허브 요청의 연결·응답 제한보다 길다).
const HUB_REQUEST_START_WAIT: Duration = Duration::from_secs(25);
/// 종료 신호를 받은 `aam`이 허브에 취소를 알리고 끝나기를 기다리는 시간.
#[cfg(unix)]
const HUB_REQUEST_CANCEL_WAIT: Duration = Duration::from_secs(4);

enum RequestLine {
    Code { code: String, expires_at: u64 },
    Joined { device_id: String },
}

/// `aam hub request --json`의 stdout 한 줄. 모양이 맞지 않는 줄은 버린다.
fn parse_request_line(line: &str) -> Option<RequestLine> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    match value.get("event")?.as_str()? {
        "code" => {
            let code = value.get("code")?.as_str()?;
            let expires_at = value.get("expiresAt")?.as_u64()?;
            (code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit())).then(|| RequestLine::Code { code: code.to_owned(), expires_at })
        }
        "joined" => {
            let device_id = value.get("deviceId")?.as_str()?;
            valid_device_id(device_id).then(|| RequestLine::Joined { device_id: device_id.to_owned() })
        }
        _ => None,
    }
}

/// 자식이 끝난 뒤의 최종 상태. `joined` 줄을 받았으면 성공이고, 아니면 stderr의 `(<CODE>)` 꼬리로 오류를 만든다.
fn final_request_state(joined: Option<String>, success: bool, stderr: &str) -> HubRequestState {
    match joined {
        Some(device_id) => HubRequestState::Joined(device_id),
        None if success => HubRequestState::Failed(ApiError::new("HUB_COMMAND_FAILED", "연결 요청이 끝났지만 연결됐다는 결과를 받지 못했어요. 허브 연결 상태를 확인해 주세요.")),
        None => HubRequestState::Failed(hub_failure(stderr)),
    }
}

fn request_status_value(state: &HubRequestState) -> Value {
    match state {
        HubRequestState::Pending => json!({"state": "pending"}),
        HubRequestState::Joined(device_id) => json!({"state": "joined", "deviceId": device_id}),
        HubRequestState::Failed(error) => json!({"state": "failed", "error": error}),
    }
}

fn hub_request_args(url: &str, name: Option<&str>) -> Result<Vec<String>, ApiError> {
    let url = url.trim();
    if url.is_empty() || url.len() > 300 || url.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(ApiError::new("HUB_URL_INVALID", "허브 주소 형식이 맞지 않아요. ojak-hub.lapal.ai처럼 호스트 이름만 넣어 주세요."));
    }
    // `--url=<값>` 한 덩어리로 넘겨 값이 `-`로 시작해도 옵션으로 읽히지 않는다.
    let mut args = vec!["hub".to_owned(), "request".to_owned(), "--json".to_owned(), format!("--url={url}")];
    if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
        if name.chars().count() > 60 || name.chars().any(char::is_control) {
            return Err(ApiError::new("HUB_NAME_INVALID", "기기 이름은 제어 문자 없이 1자에서 60자 사이여야 해요."));
        }
        args.push(format!("--name={name}"));
    }
    Ok(args)
}

/// 자식을 띄우고 첫 `code` 줄이 올 때까지 기다린다. 요청 ID·코드·만료 시각을 돌려주고, 이후 상태는 monitor thread가 채운다.
fn begin_hub_request(mut command: Command) -> Result<Value, ApiError> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut slot = HUB_REQUEST.lock();
    if slot.as_ref().is_some_and(|existing| matches!(*existing.state.lock(), HubRequestState::Pending)) {
        return Err(ApiError::new("HUB_REQUEST_BUSY", "이미 진행 중인 연결 요청이 있어요. 끝나거나 취소한 뒤 다시 시도해 주세요."));
    }
    let mut child = command.spawn().map_err(|_| ApiError::new("HUB_COMMAND_FAILED", "연결 요청을 시작하지 못했어요."))?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let pid = child.id();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let child = std::sync::Arc::new(Mutex::new(child));
    let state = std::sync::Arc::new(Mutex::new(HubRequestState::Pending));
    *slot = Some(HubRequestSlot { id: id.clone(), pid, child: child.clone(), state: state.clone() });
    drop(slot);

    let (sender, receiver) = mpsc::channel::<Result<(String, u64), ApiError>>();
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(stderr) = stderr {
            let _ = stderr.take(8192).read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    thread::spawn(move || {
        let mut sender = Some(sender);
        let mut joined = None;
        if let Some(stdout) = stdout {
            for line in std::io::BufReader::new(stdout.take(1 << 20)).lines().map_while(Result::ok) {
                match parse_request_line(&line) {
                    Some(RequestLine::Code { code, expires_at }) => {
                        if let Some(sender) = sender.take() {
                            let _ = sender.send(Ok((code, expires_at)));
                        }
                    }
                    Some(RequestLine::Joined { device_id }) => {
                        *state.lock() = HubRequestState::Joined(device_id.clone());
                        joined = Some(device_id);
                    }
                    None => {}
                }
            }
        }
        let success = loop {
            match child.lock().try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) => {}
                Err(_) => break false,
            }
            thread::sleep(Duration::from_millis(50));
        };
        let stderr = stderr_reader.join().unwrap_or_default();
        let last = final_request_state(joined, success, &stderr);
        if let (Some(sender), HubRequestState::Failed(error)) = (sender.take(), &last) {
            let _ = sender.send(Err(error.clone()));
        }
        *state.lock() = last;
    });

    let outcome = match receiver.recv_timeout(HUB_REQUEST_START_WAIT) {
        Ok(outcome) => outcome,
        Err(_) => Err(ApiError::new("HUB_UNREACHABLE", "허브에서 승인 코드를 받지 못했어요. 허브 주소와 인터넷 연결을 확인해 주세요.")),
    };
    match outcome {
        Ok((code, expires_at)) => Ok(json!({"requestId": id, "code": code, "expiresAt": expires_at})),
        Err(error) => {
            stop_hub_request(&id);
            Err(error)
        }
    }
}

/// 요청을 정리한다. 돌고 있으면 종료 신호(Unix)로 허브에 취소를 알릴 시간을 준 뒤, 안 끝나면 강제로 끝낸다.
fn stop_hub_request(id: &str) {
    let Some(slot) = ({
        let mut slot = HUB_REQUEST.lock();
        if slot.as_ref().is_some_and(|existing| existing.id == id) { slot.take() } else { None }
    }) else {
        return;
    };
    let running = slot.child.lock().try_wait().is_ok_and(|status| status.is_none());
    if !running {
        return;
    }
    #[cfg(unix)]
    {
        // 실행 중(회수 전)임을 방금 확인했으므로 pid는 이 자식의 것이다.
        unsafe {
            libc::kill(slot.pid as libc::pid_t, libc::SIGTERM);
        }
        let end = Instant::now() + HUB_REQUEST_CANCEL_WAIT;
        while Instant::now() < end {
            if slot.child.lock().try_wait().is_ok_and(|status| status.is_some()) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    #[cfg(not(unix))]
    let _ = slot.pid;
    let _ = slot.child.lock().kill();
}

/// 앱을 끝낼 때 진행 중인 연결 요청을 멈춘다. 놔두면 승인이 와서 앱이 없는 사이에 연결 파일을 쓸 수 있다.
fn stop_hub_request_on_exit() {
    let id = HUB_REQUEST.lock().as_ref().map(|slot| slot.id.clone());
    if let Some(id) = id {
        stop_hub_request(&id);
    }
}

/// 새 기기에서 허브 주소로 승인 요청을 만든다. 6자리 코드를 돌려주고, 이미 연결된 기기가 승인하면 `hub-client.json`이 쓰인다.
#[tauri::command]
async fn hub_request_start(url: String, name: Option<String>) -> Result<Value, ApiError> {
    let args = hub_request_args(&url, name.as_deref())?;
    let exe = launcher()?;
    let home = paths()?.home;
    tauri::async_runtime::spawn_blocking(move || {
        let mut command = Command::new(exe);
        hidden(&mut command).args(args).env("AAM_HOME", home);
        begin_hub_request(command)
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "연결 요청 처리 중 오류가 발생했어요."))?
}

#[tauri::command]
fn hub_request_status(request_id: String) -> Value {
    match HUB_REQUEST.lock().as_ref().filter(|slot| slot.id == request_id) {
        Some(slot) => request_status_value(&slot.state.lock()),
        None => request_status_value(&HubRequestState::Failed(ApiError::new("HUB_REQUEST_UNKNOWN", "이 연결 요청을 찾지 못했어요. 새로 요청해 주세요."))),
    }
}

#[tauri::command]
async fn hub_request_cancel(request_id: String) -> Result<(), ApiError> {
    tauri::async_runtime::spawn_blocking(move || stop_hub_request(&request_id))
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "연결 요청 취소 중 오류가 발생했어요."))
}

/// 이 기기가 허브일 때 승인을 기다리는 새 기기(이름·시각만. 코드는 허브도 알려 주지 않는다).
#[tauri::command]
async fn hub_host_approvals() -> Result<Value, ApiError> {
    let exe = hub_host_binary()?;
    tauri::async_runtime::spawn_blocking(move || {
        let text = run_hub_program(exe, vec!["approvals".into(), "--json".into()], None)?;
        hub_output(&text, |value| value.get("claims").is_some_and(Value::is_array))
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "승인 대기 목록 처리 중 오류가 발생했어요."))?
}

/// 이 기기가 허브일 때 새 기기 화면의 6자리 코드로 승인한다. 승인된 기기 이름을 돌려준다.
#[tauri::command]
async fn hub_host_approve(code: String) -> Result<Value, ApiError> {
    let code = code.trim().to_owned();
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ApiError::new("HUB_CLAIM_NOT_FOUND", "이 코드의 승인 요청을 찾지 못했어요. 새 기기 화면의 6자리 코드를 확인해 주세요."));
    }
    let exe = hub_host_binary()?;
    tauri::async_runtime::spawn_blocking(move || {
        let text = run_hub_program(exe, vec!["approve".into(), code, "--json".into()], None)?;
        hub_output(&text, |value| value.get("name").is_some_and(Value::is_string))
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "기기 승인 처리 중 오류가 발생했어요."))?
}
#[tauri::command]
async fn settings_preview(tool: String) -> Result<Value, ApiError> {
    if !["claude", "codex"].contains(&tool.as_str()) {
        return Err(ApiError::new(
            "ADAPTER_UNVERIFIED",
            "설정 미리보기를 지원하는 도구를 선택해 주세요.",
        ));
    }
    let exe = launcher()?;
    let p = paths()?;
    tauri::async_runtime::spawn_blocking(move || {
        const LIMIT: u64 = 256 * 1024;
        let mut child = hidden(&mut Command::new(exe))
            .args(["account", "settings-preview", "--tool", &tool])
            .env("AAM_HOME", p.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| {
                ApiError::new(
                    "SETTINGS_PREVIEW_FAILED",
                    "설정 미리보기 명령을 시작하지 못했습니다.",
                )
            })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ApiError::new(
                "SETTINGS_PREVIEW_FAILED",
                "설정 미리보기 출력에 연결하지 못했습니다.",
            )
        })?;
        let reader = thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout
                .take(LIMIT + 1)
                .read_to_end(&mut bytes)
                .map(|_| bytes)
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(40)),
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(ApiError::new(
                        if result.is_err() {
                            "SETTINGS_PREVIEW_FAILED"
                        } else {
                            "SETTINGS_PREVIEW_TIMEOUT"
                        },
                        "설정 미리보기를 완료하지 못했습니다. 원본 설정은 변경하지 않았습니다.",
                    ));
                }
            }
        };
        let bytes = reader.join().ok().and_then(Result::ok).ok_or_else(|| {
            ApiError::new(
                "SETTINGS_PREVIEW_FAILED",
                "설정 미리보기 출력을 읽지 못했습니다.",
            )
        })?;
        if !status.success() || bytes.len() > LIMIT as usize {
            return Err(ApiError::new(
                "SETTINGS_PREVIEW_FAILED",
                "설정 미리보기 응답이 실패했거나 허용 크기를 초과했습니다.",
            ));
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            ApiError::new(
                "INVALID_SETTINGS_PREVIEW",
                "설정 미리보기 응답 형식이 올바르지 않습니다.",
            )
        })?;
        if value.get("tool").and_then(Value::as_str) != Some(tool.as_str())
            || value.get("source").and_then(Value::as_str).is_none()
            || value.get("digest").and_then(Value::as_str).is_none()
            || value.get("canImport").and_then(Value::as_bool).is_none()
            || ["changes", "omitted", "warnings"]
                .iter()
                .any(|key| !value.get(key).is_some_and(Value::is_array))
        {
            return Err(ApiError::new(
                "INVALID_SETTINGS_PREVIEW",
                "설정 미리보기 응답을 확인하지 못했습니다.",
            ));
        }
        Ok(value)
    })
    .await
    .map_err(|_| {
        ApiError::new(
            "INTERNAL_ERROR",
            "설정 미리보기 처리 중 오류가 발생했습니다.",
        )
    })?
}

#[tauri::command]
async fn export_diagnostics(from: Option<i64>, to: Option<i64>) -> Result<Value, ApiError> {
    if from.is_some_and(|v| v < 0)
        || to.is_some_and(|v| v < 0)
        || from.zip(to).is_some_and(|(a, b)| a > b)
    {
        return Err(ApiError::new(
            "INVALID_RANGE",
            "진단 내보내기 기간을 확인해 주세요.",
        ));
    }
    let p = paths()?;
    let data = tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({"redact":true});
        if let Some(from) = from {
            params["from"] = json!(from);
        }
        if let Some(to) = to {
            params["to"] = json!(to);
        }
        let safe = aam_protocol::call(&p, "diagnostics.export", params)?;
        serde_json::to_vec_pretty(&safe)
            .map_err(|_| ApiError::new("EXPORT_FAILED", "진단 응답을 파일로 변환하지 못했습니다."))
    })
    .await
    .map_err(|_| {
        ApiError::new(
            "INTERNAL_ERROR",
            "진단 내보내기 처리 중 오류가 발생했습니다.",
        )
    })??;
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_title(tr(
            "Save diagnostics file (private data excluded)",
            "개인정보를 제외한 진단 파일 저장", "Simpan file diagnostik (data pribadi dikecualikan)"))
        .set_file_name("aam-diagnostics.json")
        .add_filter("JSON", &["json"])
        .save_file()
        .await
    else {
        return Ok(json!({"saved":false,"cancelled":true}));
    };
    let destination = file.path().to_path_buf();
    tauri::async_runtime::spawn_blocking(move || {
        let fail = || {
            ApiError::new(
                "EXPORT_WRITE_FAILED",
                "진단 파일을 저장하지 못했습니다. 저장 위치와 권한을 확인해 주세요.",
            )
        };
        if std::fs::symlink_metadata(&destination)
            .is_ok_and(|m| !m.is_file() || m.file_type().is_symlink())
        {
            return Err(fail());
        }
        let parent = destination.parent().ok_or_else(fail)?;
        let temporary = parent.join(format!(".aam-export-{}.tmp", aam_protocol::new_id()));
        let mut output = aam_protocol::secure::private_options(std::fs::OpenOptions::new().write(true).create_new(true))
            .open(&temporary)
            .map_err(|_| fail())?;
        let result = output
            .write_all(&data)
            .and_then(|_| output.sync_all())
            .and_then(|_| std::fs::rename(&temporary, &destination));
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
            return Err(fail());
        }
        Ok(json!({"saved":true,"cancelled":false}))
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "진단 파일 저장 중 오류가 발생했습니다."))?
}

#[tauri::command]
async fn stop_service() -> Result<String, ApiError> {
    run_management(vec!["service", "stop"]).await
}
#[tauri::command]
async fn install_service() -> Result<String, ApiError> {
    run_management(vec!["service", "install"]).await
}
#[tauri::command]
async fn integration_action(action: String) -> Result<String, ApiError> {
    match action.as_str() {
        "install" => run_management(vec!["integration", "install"]).await,
        "uninstall" => run_management(vec!["integration", "uninstall"]).await,
        _ => Err(ApiError::new(
            "INVALID_ACTION",
            "지원하지 않는 연결 작업입니다",
        )),
    }
}

/// 첫 실행 준비 상태. 서비스가 꺼져 있어도 오류 없이 상태로 돌려준다.
#[tauri::command]
async fn setup_status() -> Result<Value, ApiError> {
    let output = run_management(vec!["setup", "--status"]).await?;
    serde_json::from_str(&output).map_err(|_| ApiError::new("PROTOCOL_MISMATCH", "준비 상태를 해석하지 못했습니다."))
}

/// 사용자가 준비 화면에서 [시작하기]를 눌렀을 때만 부른다. 빠진 단계만 설치한다.
#[tauri::command]
async fn setup_install(check: Option<bool>, with_omp: Option<bool>) -> Result<Value, ApiError> {
    // 연결 기록에는 실행한 프로그램이 launcher로 남으므로 앱이 아니라 번들의 aam으로 설치한다.
    let mut args = vec!["setup"];
    if check.unwrap_or(false) { args.push("--check"); }
    else if with_omp.unwrap_or(false) { args.push("--with-omp"); }
    let output = run_management(args).await?;
    serde_json::from_str(&output).map_err(|_| ApiError::new("INTERNAL_ERROR", "준비 결과를 해석하지 못했습니다."))
}

#[tauri::command]
async fn host_connections() -> Result<aam_launcher::hosts::HostConnections, ApiError> {
    let p = paths()?;
    tauri::async_runtime::spawn_blocking(move || aam_launcher::hosts::host_connections(&p))
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "호스트 연결 설정을 확인하지 못했습니다."))?
}

#[tauri::command]
async fn omp_observer_action(action: String) -> Result<Value, ApiError> {
    let action = match action.as_str() {
        "status" => "status",
        "install" => "install",
        "uninstall" => "uninstall",
        _ => {
            return Err(ApiError::new(
                "INVALID_ACTION",
                "지원하지 않는 OMP 관측 연결 작업입니다.",
            ))
        }
    };
    let result = run_management(vec!["omp-observer", action]).await?;
    serde_json::from_str(&result).map_err(|_| {
        ApiError::new(
            "OMP_OBSERVER_RESPONSE",
            "OMP 관측 연결 상태를 확인하지 못했습니다.",
        )
    })
}
#[tauri::command]
async fn omp_broker_action(action: String) -> Result<Value, ApiError> {
    let args: Vec<&'static str> = match action.as_str() {
        "status" => vec!["omp-broker", "status", "--json"],
        "connect" => vec!["omp-broker", "connect"],
        "disconnect" => vec!["omp-broker", "disconnect"],
        _ => return Err(ApiError::new("INVALID_ACTION", "지원하지 않는 OMP broker 작업입니다.")),
    };
    let result = run_management(args).await?;
    serde_json::from_str(&result).map_err(|_| ApiError::new("OMP_BROKER_RESPONSE", "OMP broker 상태 응답을 해석하지 못했습니다."))
}
#[tauri::command]
async fn omp_bridge_action(action: String) -> Result<Value, ApiError> {
    let args: Vec<&'static str> = match action.as_str() {
        "status" => vec!["omp-bridge", "status", "--json"],
        "connect" => vec!["omp-bridge", "connect"],
        "disconnect" => vec!["omp-bridge", "disconnect"],
        "check-models" => vec!["omp-bridge", "check-models"],
        _ => return Err(ApiError::new("INVALID_ACTION", "지원하지 않는 OMP 브릿지 작업입니다.")),
    };
    let result = run_management(args).await?;
    serde_json::from_str(&result).map_err(|_| ApiError::new("OMP_BRIDGE_RESPONSE", "OMP 브릿지 상태 응답을 해석하지 못했습니다."))
}

/// 사용 현황 시계열의 구간 폭. 화면은 5분 단위로 모아 보여 준다.
const USAGE_BIN_MS: i64 = 5 * 60_000;
/// bridge.log는 서비스가 4MB에서 순환시키므로 그보다 많이 읽을 일이 없다.
const USAGE_READ_LIMIT: u64 = 4 * 1024 * 1024;

/// bridge.log 한 줄(`<ms> <provider>/<model> session=<id> turn=<bool> tools=<n> -> <accountKey> [reserve-fallback] [api-credit]`).
/// 계정 칸은 identity sha256의 앞 12 hex다(API 크레딧 키 계정은 `apikey:<12hex>` identity의 해시). 계정 칸 뒤의 `reserve-fallback`·`api-credit` 표식은
/// 읽지 않고 건너뛴다(계정 칸에서 읽기를 멈추므로 표식이 늘어도 줄이 버려지지 않는다). 예전에 남은 `provider|email:…|org:…` 줄도 읽는다.
/// (시각, 공급자, 모델, 계정 토큰, 세션, 대화 요청 여부). 형식이 다른 줄은 건너뛴다.
/// 서비스의 `outcome=rejected|blocked`(JSON 파싱 거절 포함)는 요청으로 세지 않는다(`->` 줄만 사용량이다).
fn parse_usage_line(line: &str) -> Option<(i64, &str, &str, &str, &str, bool)> {
    let mut parts = line.split(' ').filter(|part| !part.is_empty());
    let at = parts.next()?.parse::<i64>().ok()?;
    let (provider, model) = parts.next()?.split_once('/')?;
    let mut session = "-";
    let mut turn = false;
    let mut key = None;
    let mut after_arrow = false;
    for part in parts {
        if after_arrow {
            key = Some(part);
            break;
        }
        if part.starts_with("outcome=") {
            return None;
        }
        if let Some(value) = part.strip_prefix("session=") {
            session = value;
        } else if let Some(value) = part.strip_prefix("turn=") {
            turn = value == "true";
        } else if part == "->" {
            after_arrow = true;
        }
    }
    let token = key?;
    // 이전 형식 `provider|email:<e>|org:<o>` 또는 `provider|account:<id>`는 화면이 맞추던 값으로 되돌린다.
    let account = token.split('|').nth(1).map(|part| part.strip_prefix("email:").unwrap_or(part)).unwrap_or(token);
    // 새 형식의 계정 칸은 정확히 12 hex다. 동시 쓰기로 두 줄이 붙은 예전 줄은 계정을 지어내지 않고 버린다.
    let legacy = token.contains('|');
    if provider.is_empty() || model.is_empty() || account.is_empty() || (!legacy && !(account.len() == 12 && account.bytes().all(|b| b.is_ascii_hexdigit()))) {
        return None;
    }
    Some((at, provider, model, account, session, turn))
}

/// (공급자, 모델, 계정)별 5분 구간 시계열. `series`·`total`은 대화 요청(turn=true)만 세고,
/// judge 같은 보조 요청(turn=false)은 `auxiliary`에 따로 센다. 세션 목록은 둘 다 포함한다. 구간은 `now`에서 끝나도록 정렬한다.
/// `aliases`는 `provider|accountKey` → 이메일/`account:<id>`. 로그의 별칭을 화면이 쓰던 계정 문자열로 바꾼다.
fn usage_from_text(text: &str, now: i64, window_minutes: u32, aliases: &std::collections::HashMap<String, String>) -> Value {
    use std::collections::BTreeMap;
    let bins = (i64::from(window_minutes) * 60_000 + USAGE_BIN_MS - 1) / USAGE_BIN_MS;
    let from = now - bins * USAGE_BIN_MS;
    let mut buckets: BTreeMap<(String, String, String), (Vec<u64>, u64, Vec<String>)> = BTreeMap::new();
    for line in text.lines() {
        let Some((at, provider, model, account, session, turn)) = parse_usage_line(line) else {
            continue;
        };
        if at < from || at > now {
            continue;
        }
        let account = aliases.get(&format!("{provider}|{account}")).map(String::as_str).unwrap_or(account);
        let entry = buckets
            .entry((provider.to_owned(), model.to_owned(), account.to_owned()))
            .or_insert_with(|| (vec![0; bins as usize], 0, Vec::new()));
        if turn {
            entry.0[((at - from) / USAGE_BIN_MS).clamp(0, bins - 1) as usize] += 1;
        } else {
            entry.1 += 1;
        }
        if session != "-" && !entry.2.iter().any(|known| known == session) {
            entry.2.push(session.to_owned());
        }
    }
    let buckets = buckets
        .into_iter()
        .map(|((provider, model, account), (series, auxiliary, sessions))| {
            json!({
                "provider": provider, "model": model, "account": account,
                "total": series.iter().sum::<u64>(), "auxiliary": auxiliary, "series": series, "sessions": sessions,
            })
        })
        .collect::<Vec<_>>();
    json!({ "binMinutes": USAGE_BIN_MS / 60_000, "from": from, "to": now, "buckets": buckets })
}

/// 제작자 문의 메일을 기본 메일 앱으로 연다. 주소는 고정이라 웹뷰가 임의 URL을 열 수 없다.
/// 빌드 시 지정한 문의 주소. 없으면 화면에서 문의 버튼을 숨긴다.
const CONTACT_URL: Option<&str> = option_env!("OJAK_CONTACT_URL");

/// 프로젝트 홈페이지(GitHub 저장소). 고정 주소라 웹뷰가 임의 URL을 열 수 없다.
const HOMEPAGE_URL: &str = "https://github.com/lapalai/ojak";

#[tauri::command]
fn open_homepage() -> Result<Value, ApiError> {
    open_url(HOMEPAGE_URL)
}

/// Claude 공식 사용량 페이지. 고정 주소라 웹뷰가 임의 URL을 열 수 없다.
const CLAUDE_USAGE_URL: &str = "https://claude.ai/settings/usage";

#[tauri::command]
fn open_claude_usage() -> Result<Value, ApiError> {
    open_url(CLAUDE_USAGE_URL)
}

#[tauri::command]
fn contact_author() -> Result<Value, ApiError> {
    // 연락처는 빌드할 때 `OJAK_CONTACT_URL`(예: 저장소 Issues 주소)로 넣는다. 소스에 개인 연락처를 두지 않는다.
    let Some(url) = CONTACT_URL.filter(|url| url.starts_with("https://") || url.starts_with("mailto:")) else {
        return Err(ApiError::new("CONTACT_UNSET", "이 빌드에는 연락처가 설정되지 않았습니다."));
    };
    open_url(url)
}

fn open_url(url: &str) -> Result<Value, ApiError> {
    // 셸을 거치지 않고 OS 기본 처리기로 연다. Windows explorer는 성공해도 종료 코드 1을 돌려줄 수 있어 시작 여부만 본다.
    #[cfg(windows)]
    {
        Command::new("explorer.exe")
            .arg(url)
            .spawn()
            .map_err(|e| ApiError::new("OPEN_ERROR", e.to_string()))?;
    }
    #[cfg(unix)]
    {
        let status = Command::new("/usr/bin/open")
            .arg(url)
            .status()
            .map_err(|e| ApiError::new("OPEN_ERROR", e.to_string()))?;
        if !status.success() {
            return Err(ApiError::new("OPEN_ERROR", "링크를 열지 못했습니다."));
        }
    }
    Ok(json!({ "opened": true }))
}

/// bridge.status의 gateway 목록에서 로그 별칭을 화면용 계정 문자열로 바꾼다.
fn account_aliases(status: &Value) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for gateway in status.get("gateways").and_then(Value::as_array).into_iter().flatten() {
        let (Some(provider), Some(key), Some(email)) = (
            gateway.get("provider").and_then(Value::as_str),
            gateway.get("accountKey").and_then(Value::as_str),
            gateway.get("email").and_then(Value::as_str),
        ) else {
            continue;
        };
        if provider.is_empty() || key.is_empty() || email.is_empty() {
            continue;
        }
        map.insert(format!("{provider}|{key}"), email.to_owned());
    }
    map
}

/// 브릿지 요청 로그를 읽어 최근 `window_minutes` 동안의 계정·모델별 대화 요청 수를 5분 단위로 돌려준다.
/// 로그의 계정 칸은 별칭이고, 이메일은 bridge.status에서만 맞춘다. 프롬프트나 토큰은 없다.
#[tauri::command]
async fn bridge_usage(window_minutes: u32) -> Result<Value, ApiError> {
    if !(5..=2880).contains(&window_minutes) {
        return Err(ApiError::new("INVALID_RANGE", "사용 현황 기간은 5분에서 48시간 사이여야 합니다."));
    }
    let p = paths()?;
    tauri::async_runtime::spawn_blocking(move || {
        use std::io::Seek;
        let aliases = aam_protocol::call(&p, "bridge.status", json!({}))
            .ok()
            .map(|status| account_aliases(&status))
            .unwrap_or_default();
        let path = p.home.join("logs/bridge.log");
        let now = aam_protocol::now_ms();
        let mut file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(usage_from_text("", now, window_minutes, &aliases));
            }
            Err(error) => return Err(ApiError::new("USAGE_LOG_UNREADABLE", error.to_string())),
        };
        let length = file.metadata().map_err(|e| ApiError::new("USAGE_LOG_UNREADABLE", e.to_string()))?.len();
        let truncated = length > USAGE_READ_LIMIT;
        if truncated {
            file.seek(std::io::SeekFrom::Start(length - USAGE_READ_LIMIT))
                .map_err(|e| ApiError::new("USAGE_LOG_UNREADABLE", e.to_string()))?;
        }
        let mut bytes = Vec::with_capacity(length.min(USAGE_READ_LIMIT) as usize);
        file.take(USAGE_READ_LIMIT)
            .read_to_end(&mut bytes)
            .map_err(|e| ApiError::new("USAGE_LOG_UNREADABLE", e.to_string()))?;
        let text = String::from_utf8_lossy(&bytes);
        // 중간에서 읽기 시작했으면 첫 줄은 잘린 줄이므로 버린다.
        let text = if truncated { text.split_once('\n').map_or("", |(_, rest)| rest) } else { &text };
        Ok(usage_from_text(text, now, window_minutes, &aliases))
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "사용 현황을 읽는 중 오류가 발생했습니다."))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_counts_turns_per_bin_and_account() {
        let now = 1_000_000_000;
        let log = format!(
            "{} anthropic/claude-fable-5-1 session=aaaaaaaa turn=true tools=10 -> anthropic|email:a@x.io|org:o1\n\
             {} anthropic/claude-fable-5-1 session=aaaaaaaa turn=false tools=10 -> anthropic|email:a@x.io|org:o1\n\
             {} anthropic/claude-fable-5-1 session=bbbbbbbb turn=true tools=4 -> anthropic|email:a@x.io|org:o1 reserve-fallback\n\
             {} xai-oauth/grok-4.6 session=cccccccc turn=true tools=1 -> xai-oauth|account:d18b\n\
             {} anthropic/claude-fable-5-1 session=dddddddd turn=true tools=1 -> anthropic|email:a@x.io|org:o1\n\
             garbage line\n",
            now - 14 * 60_000, now - 13 * 60_000, now - 2 * 60_000, now - 1_000, now - 16 * 60_000,
        );
        let value = usage_from_text(&log, now, 15, &std::collections::HashMap::new());
        assert_eq!(value["binMinutes"], 5);
        assert_eq!(value["from"], now - 15 * 60_000);
        let buckets = value["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 2);
        let claude = &buckets[0];
        assert_eq!(claude["account"], "a@x.io");
        assert_eq!(claude["series"], json!([1, 0, 1]));
        assert_eq!(claude["total"], 2);
        assert_eq!(claude["auxiliary"], 1);
        assert_eq!(claude["sessions"], json!(["aaaaaaaa", "bbbbbbbb"]));
        let grok = &buckets[1];
        assert_eq!(grok["account"], "account:d18b");
        assert_eq!(grok["series"], json!([0, 0, 1]));
    }

    #[test]
    fn usage_window_rounds_up_to_whole_bins() {
        let value = usage_from_text("", 0, 17, &std::collections::HashMap::new());
        assert_eq!(value["from"], -4 * USAGE_BIN_MS);
        assert!(value["buckets"].as_array().unwrap().is_empty());
    }

    #[test]
    fn usage_maps_account_key_without_email_in_the_log() {
        let now = 1_000_000_000;
        let key = "0123456789ab";
        let log = format!(
            "{now} anthropic/claude-opus-4.6 session=aaaaaaaa turn=true tools=2 -> {key} reserve-fallback\n\
             {now} xai-oauth/grok-4.6 session=bbbbbbbb turn=true tools=1 -> xai-oauth|account:d18b\n"
        );
        assert!(!log.contains('@'));
        assert!(!log.contains("email:"));
        let mut aliases = std::collections::HashMap::new();
        aliases.insert(format!("anthropic|{key}"), "person@example.com".into());
        let value = usage_from_text(&log, now, 15, &aliases);
        let buckets = value["buckets"].as_array().unwrap();
        assert_eq!(buckets[0]["account"], "person@example.com");
        assert_eq!(buckets[0]["provider"], "anthropic");
        assert_eq!(buckets[1]["account"], "account:d18b");
        let status = json!({ "gateways": [{ "provider": "anthropic", "accountKey": key, "email": "person@example.com", "port": 4101, "running": true }] });
        assert_eq!(account_aliases(&status).get(&format!("anthropic|{key}")).map(String::as_str), Some("person@example.com"));
    }
    #[test]
    fn glued_concurrent_lines_do_not_invent_an_account() {
        let now = 1_000_000_000;
        // 2026-10-05 실측: 동시 요청 두 줄이 줄바꿈 없이 붙어 계정 칸이 `<key><다음 줄 시각>`이 됐다.
        let log = format!("{now} openai-codex/gpt-6-astra session=a turn=true tools=1 -> 4e92316d5e86{now} openai-codex/gpt-6-astra session=b turn=true tools=1 -> 4e92316d5e86\n");
        let value = usage_from_text(&log, now, 15, &std::collections::HashMap::new());
        assert!(value["buckets"].as_array().unwrap().is_empty());
    }

    #[test]
    fn api_credit_marker_after_the_account_column_keeps_the_line_countable() {
        let now = 1_000_000_000;
        let key = "0123456789ab";
        let log = format!(
            "{} anthropic/claude-opus-5-5 session=aaaaaaaa turn=true tools=2 -> {key} api-credit\n\
             {} anthropic/claude-opus-5-5 session=bbbbbbbb turn=true tools=2 -> {key} reserve-fallback api-credit\n",
            now - 60_000, now - 30_000
        );
        for line in log.lines() {
            let (_, provider, model, account, _, turn) = parse_usage_line(line).unwrap();
            assert_eq!((provider, model, account, turn), ("anthropic", "claude-opus-5-5", key, true));
        }
        let value = usage_from_text(&log, now, 15, &std::collections::HashMap::new());
        let buckets = value["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["total"], 2);
    }

    #[test]
    fn rejection_and_block_lines_are_not_counted_as_requests() {
        let now = 1_000_000_000;
        let key = "0123456789ab";
        // 서비스가 한도로 거절·차단했을 때 남기는 줄. 요청으로 세지 않고, 옆의 정상 줄 집계는 그대로다.
        let log = format!(
            "{now} anthropic/claude-opus-5-5 session=aaaaaaaa outcome=rejected reset={}:estimate causes={key}:cooldown:{}\n\
             {now} anthropic/claude-opus-5-5 session=aaaaaaaa outcome=blocked account={key} kind=quota scope=- until={}:provider\n\
             {now} anthropic/claude-opus-5-5 session=aaaaaaaa turn=true tools=1 -> {key}\n\
             {now} bridge/json session=- outcome=rejected category=Eof line=1 column=2 declared=2 received=2\n",
            now + 1_618_000,
            now + 1_618_000,
            now + 60_000
        );
        assert!(parse_usage_line(log.lines().next().unwrap()).is_none());
        assert!(parse_usage_line(log.lines().nth(1).unwrap()).is_none());
        assert!(parse_usage_line(log.lines().nth(2).unwrap()).is_some());
        let value = usage_from_text(&log, now, 15, &std::collections::HashMap::new());
        let buckets = value["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["total"], 1);
        assert_eq!(buckets[0]["auxiliary"], 0);
    }


    #[test]
    fn first_apple_language_reads_plist_array_output() {
        assert_eq!(
            first_apple_language("(\n    \"ko-KR\",\n    \"en-KR\"\n)\n").as_deref(),
            Some("ko-KR")
        );
        assert_eq!(first_apple_language("(\n)\n"), None);
        assert_eq!(first_apple_language(""), None);
    }

    #[test]
    fn language_tag_maps_indonesian_and_legacy_in() {
        assert_eq!(lang_from_tag("id-ID"), Lang::Id);
        assert_eq!(lang_from_tag("id"), Lang::Id);
        assert_eq!(lang_from_tag("in"), Lang::Id);
        assert_eq!(lang_from_tag("IN-ID"), Lang::Id);
        assert_eq!(lang_from_tag("ko-KR"), Lang::Ko);
        assert_eq!(lang_from_tag("en-US"), Lang::En);
        assert_eq!(lang_from_tag("fr-FR"), Lang::En);
        assert_eq!(language_name(3), "id");
        assert_eq!(language_name(0), "system");
    }

    #[test]
    fn management_error_recovers_the_cli_code() {
        let error = management_error("aam: 연결을 먼저 설치해 주세요. (INTEGRATION_REQUIRED)\n");
        assert_eq!(error.code, "INTEGRATION_REQUIRED");
        assert_eq!(error.message, "연결을 먼저 설치해 주세요.");
        // 문장 안의 괄호와 여러 줄 본문은 그대로 두고 마지막 (CODE)만 뗀다.
        let error = management_error("aam: 실패했어요 (2단계까지 완료).\n- shell (ok)\n (SHELL_CONFLICT)");
        assert_eq!(error.code, "SHELL_CONFLICT");
        assert!(error.message.contains("2단계까지 완료") && error.message.contains("- shell (ok)"));
    }

    #[test]
    fn management_error_keeps_unknown_shapes_as_installation_error() {
        for text in ["", "panic", "aam: 끝 (소문자)", "aam: 끝 (AB)", "aam:  (SHELL_CONFLICT)", "Windows 오류 (os error 5)"] {
            let error = management_error(text);
            assert_eq!(error.code, "INSTALLATION_ERROR", "{text}");
            assert_eq!(error.message, text.trim());
        }
    }

    #[test]
    fn prefill_only_accepts_the_two_official_cli_names() {
        assert_eq!(prefill_word("claude"), Some("claude"));
        assert_eq!(prefill_word("codex"), Some("codex"));
        for bad in ["", "Claude", "claude --dangerously", "rm -rf ~", "claude; rm -rf ~", "$(id)", "omp", "../claude"] {
            assert_eq!(prefill_word(bad), None, "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn prefill_script_quotes_every_path_and_never_runs_the_word() {
        let script = prefill_script(std::path::Path::new("/tmp/with space/it's"), "/Users/a b/c'd", "claude");
        // 사용자 경로의 공백·작은따옴표가 명령으로 해석되지 않는다.
        assert!(script.contains("OJAK_REAL_ZDOTDIR='/Users/a b/c'\"'\"'d'"));
        assert!(script.contains("ZDOTDIR='/tmp/with space/it'\"'\"'s'"));
        assert!(script.contains("OJAK_PREFILL='claude'"));
        // 단어는 환경변수로만 건넨다. 셸이 실행하는 줄에는 들어가지 않는다.
        assert!(script.trim_end().ends_with("exec /bin/zsh -i"));
        assert!(!script.lines().any(|line| line.trim() == "claude"));
    }

    /// 앱이 쓰는 .zshrc와 .command를 그대로 만들어 실제 zsh(pty)에서 돌린다. 사용자 설정은 적용되고, 단어는 입력줄에만
    /// 채워지며, 실행되지 않아야 한다. 같은 조건으로 단어가 없으면(대조군) 채워지지 않아야 한다.
    #[cfg(target_os = "macos")]
    #[test]
    fn prefill_types_the_word_without_running_it_in_a_real_zsh() {
        let root = std::env::temp_dir().join(format!("ojak-prefill-test-{}", aam_protocol::new_id()));
        let user = root.join("user");
        let zdot = root.join("zdot");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&zdot).unwrap();
        std::fs::write(user.join(".zshrc"), "export OJAK_USER_MARK=loaded\nPROMPT='USERPROMPT> '\n").unwrap();
        std::fs::write(zdot.join(".zshrc"), PREFILL_ZSHRC).unwrap();
        let script = root.join("run.command");
        std::fs::write(&script, prefill_script(&zdot, &user.to_string_lossy(), "claude").replace("/bin/rm -- \"$0\"\n", "")).unwrap();
        let run = |with_word: bool| -> String {
            let program = format!(
                r#"import os,pty,select,time,signal,sys
pid,fd=pty.fork()
if pid==0:
    os.environ["TERM"]="xterm-256color"
    if not {with_word}: os.environ["OJAK_SKIP"]="1"
    os.execvp("/bin/zsh",["/bin/zsh",sys.argv[1]])
out=b""; end=time.time()+3
while time.time()<end:
    r,_,_=select.select([fd],[],[],0.2)
    if r:
        try: c=os.read(fd,4096)
        except OSError: break
        if not c: break
        out+=c
try: os.write(fd,b"\x15")
except OSError: pass
time.sleep(0.2)
try: os.kill(pid,signal.SIGKILL)
except ProcessLookupError: pass
os.waitpid(pid,0)
sys.stdout.write(out.decode("utf-8","replace"))
"#,
                with_word = if with_word { "True" } else { "False" }
            );
            let output = Command::new("python3")
                .args(["-c", &program])
                .arg(&script)
                .env_remove("OJAK_PREFILL")
                .output()
                .expect("python3 is required for this test");
            String::from_utf8_lossy(&output.stdout).to_string()
        };
        let with = run(true);
        assert!(with.contains("USERPROMPT>"), "사용자 프롬프트(.zshrc)가 적용돼야 한다: {with:?}");
        assert!(with.contains("claude"), "단어가 입력줄에 채워져야 한다: {with:?}");
        assert!(!with.contains("command not found"), "채워진 단어가 실행되면 안 된다: {with:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn updater_placeholder_disables_checks() {
        assert!(!updater_configured(UPDATER_PUBKEY_PLACEHOLDER));
        assert!(!updater_configured("  REPLACE_WITH_TAURI_UPDATER_PUBKEY  "));
        assert!(!updater_configured(""));
        assert!(!updater_configured("   "));
        assert!(updater_configured("RWTtExamplePublicKey"));
        assert_eq!(UPDATE_INTERVAL_MS, 24 * 60 * 60 * 1000);
    }

    #[cfg(unix)]
    #[test]
    fn service_restart_uses_absolute_launchctl_without_a_shell() {
        assert_eq!(LAUNCHCTL, "/bin/launchctl");
        assert!(!LAUNCHCTL.contains(' '));
        let target = service_kickstart_target(501);
        assert_eq!(target, "gui/501/ai.aam.service");
        let args = ["kickstart", "-k", target.as_str()];
        assert_eq!(args, ["kickstart", "-k", "gui/501/ai.aam.service"]);
        assert!(args.iter().all(|arg| !arg.contains([' ', ';', '|', '&', '$', '`'])));
    }

    #[test]
    fn hub_stderr_keeps_the_code_but_never_echoes_unknown_text() {
        let error = hub_failure("aam: 초대 문자열이 맞지 않아요. (HUB_PAIR_REJECTED)\n");
        assert_eq!((error.code.as_str(), error.message.as_str()), ("HUB_PAIR_REJECTED", "초대 문자열이 맞지 않아요."));
        // aam-hub --json 오류에는 `aam: ` 머리말이 없다.
        assert_eq!(hub_failure("허브 주소와 서비스 토큰이 없어요. (HUB_NOT_SET_UP)").code, "HUB_NOT_SET_UP");
        // 코드 꼬리가 없으면 원문(비밀이 섞였을 수 있다)을 돌려주지 않는다.
        let error = hub_failure("panic: ojak-hub-1,https://hub.example.com,CODE,id,cfast_Secret9");
        assert_eq!(error.code, "HUB_COMMAND_FAILED");
        assert!(!error.message.contains("cfast_Secret9") && !error.message.contains("ojak-hub-1"));
    }

    #[test]
    fn hub_revoke_accepts_only_eight_hex_digits_and_hub_output_needs_its_shape() {
        assert!(valid_device_id("ab12CD34") && valid_device_id("00000000"));
        for bad in ["", "ab12cd3", "ab12cd345", "ab12cd3g", "-rf12345", "ab12 d34", "ab12cd34;"] {
            assert!(!valid_device_id(bad), "{bad}");
        }
        assert!(hub_output(r#"{"revoked":true}"#, |value| value.get("revoked").is_some_and(Value::is_boolean)).is_ok());
        let error = hub_output("ojak-hub-1,secret", |_| true).unwrap_err();
        assert_eq!(error.code, "HUB_OUTPUT_INVALID");
        assert!(!error.message.contains("secret"));
    }

    #[test]
    fn hub_request_lines_are_parsed_strictly() {
        assert!(matches!(&parse_request_line(r#"{"event":"code","code":"123456","expiresAt":1700000000000}"#), Some(RequestLine::Code { code, expires_at }) if code == "123456" && *expires_at == 1_700_000_000_000));
        assert!(matches!(&parse_request_line("{\"event\":\"joined\",\"deviceId\":\"0a1b2c3d\",\"url\":\"https://h.example.com\"}\n"), Some(RequestLine::Joined { device_id }) if device_id == "0a1b2c3d"));
        for bad in [
            "",
            "not json",
            r#"{"event":"code","code":"12345","expiresAt":1}"#,
            r#"{"event":"code","code":"12345a","expiresAt":1}"#,
            r#"{"event":"code","code":"123456"}"#,
            r#"{"event":"joined","deviceId":"zz"}"#,
            r#"{"event":"other"}"#,
            "승인 코드: 123456",
        ] {
            assert!(parse_request_line(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn hub_request_final_state_comes_from_the_joined_line_or_the_stderr_tail() {
        assert!(matches!(&final_request_state(Some("0a1b2c3d".into()), true, ""), HubRequestState::Joined(id) if id == "0a1b2c3d"));
        match final_request_state(None, false, "aam: 승인 요청이 만료됐거나 거절됐어요. (HUB_CLAIM_EXPIRED)\n") {
            HubRequestState::Failed(error) => assert_eq!(error.code, "HUB_CLAIM_EXPIRED"),
            _ => panic!("실패여야 해요"),
        }
        // 코드 꼬리가 없는 stderr는 원문을 돌려주지 않는다.
        match final_request_state(None, false, "panic: cfast_Secret9") {
            HubRequestState::Failed(error) => assert!(error.code == "HUB_COMMAND_FAILED" && !error.message.contains("cfast_Secret9")),
            _ => panic!("실패여야 해요"),
        }
        // joined 줄 없이 성공으로 끝나면 연결됐다고 말하지 않는다.
        assert!(matches!(final_request_state(None, true, ""), HubRequestState::Failed(_)));
        assert_eq!(request_status_value(&HubRequestState::Pending), json!({"state": "pending"}));
        assert_eq!(request_status_value(&HubRequestState::Joined("0a1b2c3d".into())), json!({"state": "joined", "deviceId": "0a1b2c3d"}));
        let failed = request_status_value(&HubRequestState::Failed(ApiError::new("HUB_CLAIM_EXPIRED", "x")));
        assert_eq!((failed["state"].as_str(), failed["error"]["code"].as_str()), (Some("failed"), Some("HUB_CLAIM_EXPIRED")));
    }

    #[test]
    fn hub_request_arguments_are_validated_and_joined_into_one_token_each() {
        assert_eq!(hub_request_args(" ojak-hub.lapal.ai ", Some(" 새 맥북 ")).unwrap(), ["hub", "request", "--json", "--url=ojak-hub.lapal.ai", "--name=새 맥북"]);
        assert_eq!(hub_request_args("--help", None).unwrap(), ["hub", "request", "--json", "--url=--help"]);
        assert_eq!(hub_request_args("hub.example.com", Some("  ")).unwrap().len(), 4);
        for bad in ["", "a b.example.com", "hub\n.example.com"] {
            assert_eq!(hub_request_args(bad, None).unwrap_err().code, "HUB_URL_INVALID", "{bad:?}");
        }
        assert_eq!(hub_request_args("hub.example.com", Some(&"가".repeat(61))).unwrap_err().code, "HUB_NAME_INVALID");
        assert_eq!(hub_request_args("hub.example.com", Some("a\nb")).unwrap_err().code, "HUB_NAME_INVALID");
    }

    /// 가짜 자식 프로세스(`sh`)로 시작·상태·동시 요청 거절·취소를 확인한다. 전역 슬롯을 쓰므로 한 테스트에서 차례로 돌린다.
    #[cfg(unix)]
    #[test]
    fn hub_request_child_is_tracked_by_id_one_at_a_time_and_stopped_on_cancel() {
        let script = |body: &str| {
            let mut command = Command::new("sh");
            command.arg("-c").arg(body);
            command
        };
        // 코드 → 연결됨.
        let started = begin_hub_request(script(
            r#"echo '{"event":"code","code":"123456","expiresAt":1}'; sleep 0.3; echo '{"event":"joined","deviceId":"0a1b2c3d","url":"https://h.example.com"}'"#,
        ))
        .unwrap();
        assert_eq!(started["code"], "123456");
        let id = started["requestId"].as_str().unwrap().to_owned();
        assert_eq!(hub_request_status(id.clone())["state"], "pending");
        // 진행 중에는 두 번째 요청을 받지 않는다.
        assert_eq!(begin_hub_request(script("sleep 5")).unwrap_err().code, "HUB_REQUEST_BUSY");
        let end = Instant::now() + Duration::from_secs(10);
        while hub_request_status(id.clone())["state"] == "pending" && Instant::now() < end {
            thread::sleep(Duration::from_millis(50));
        }
        let done = hub_request_status(id.clone());
        assert_eq!((done["state"].as_str(), done["deviceId"].as_str()), (Some("joined"), Some("0a1b2c3d")));
        assert_eq!(hub_request_status("other".into())["error"]["code"], "HUB_REQUEST_UNKNOWN");

        // 코드를 받기 전에 실패하면 stderr의 코드가 그대로 나온다.
        let failed = begin_hub_request(script("echo 'aam: 허브에 닿지 못했어요. (HUB_UNREACHABLE)' >&2; exit 1")).unwrap_err();
        assert_eq!(failed.code, "HUB_UNREACHABLE");

        // 취소하면 자식이 끝나고 슬롯이 비며, 그 뒤 새 요청을 받는다.
        let started = begin_hub_request(script(r#"echo '{"event":"code","code":"654321","expiresAt":1}'; sleep 30"#)).unwrap();
        let id = started["requestId"].as_str().unwrap().to_owned();
        let pid = HUB_REQUEST.lock().as_ref().map(|slot| slot.pid).unwrap();
        stop_hub_request(&id);
        assert!(HUB_REQUEST.lock().is_none());
        assert_eq!(hub_request_status(id)["error"]["code"], "HUB_REQUEST_UNKNOWN");
        // 종료됐으면 pid로 신호를 보내도 대상이 없다.
        assert_ne!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);
        stop_hub_request_on_exit();
    }
}
fn tray_image() -> tauri::image::Image<'static> {
    // 오작교 글리프(까치+아치) 44×44 템플릿 PNG. macOS가 알파만 사용해 메뉴바 색에 맞춘다.
    tauri::image::Image::from_bytes(include_bytes!("../icons/tray-icon.png"))
        .expect("icons/tray-icon.png는 빌드 시 포함되는 유효한 PNG여야 합니다")
}

fn tray_status() -> Result<Snapshot, ApiError> {
    // 트레이·회복 감시는 관측 세션(프로세스 관측)을 쓰지 않는다. 5초마다 도는 조회라 서비스에 관측을 시키지 않는다.
    let value = aam_protocol::call(&paths()?, "status.read", json!({"observe": false}))?;
    let snapshot: Snapshot = serde_json::from_value(value)
        .map_err(|_| ApiError::new("INVALID_STATUS", "서비스 상태 응답을 확인하지 못했습니다."))?;
    if snapshot.version != aam_protocol::PROTOCOL_VERSION {
        return Err(ApiError::new(
            "PROTOCOL_MISMATCH",
            "앱과 서비스의 통신 버전이 다릅니다.",
        ));
    }
    Ok(snapshot)
}

fn tray_error_code(error: &ApiError) -> &str {
    if !error.code.is_empty()
        && error.code.len() <= 64
        && error
            .code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        &error.code
    } else {
        "REQUEST_FAILED"
    }
}

/// 트레이·앱 메뉴 표시 언어. 설정에서 고른 언어(`AAM_HOME/ui-settings.json`)가 있으면 그 값을, 없으면
/// macOS 선호 언어(AppleLanguages) 첫 항목을, 그것도 없으면 LC_ALL/LC_MESSAGES/LANG을 쓴다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lang {
    En,
    Ko,
    Id,
}

/// `defaults read -g AppleLanguages` 출력(`(\n    "ko-KR",\n    "en-KR"\n)`)에서 첫 언어 태그를 꺼낸다.
fn first_apple_language(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| line.starts_with('"'))
        .map(|line| line.trim_matches(|c| c == '"' || c == ',').to_string())
}

/// Windows 사용자 로캘 이름(예: `ko-KR`, `id-ID`).
#[cfg(windows)]
fn windows_locale() -> Option<String> {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
    let mut buffer = [0u16; 85];
    let len = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
    (len > 1).then(|| String::from_utf16_lossy(&buffer[..len as usize - 1]))
}
#[cfg(not(windows))]
fn windows_locale() -> Option<String> {
    None
}

static SYSTEM_LANG: LazyLock<Lang> = LazyLock::new(|| {
    let preferred = windows_locale().or_else(|| Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| first_apple_language(&text)))
        .or_else(|| {
            ["LC_ALL", "LC_MESSAGES", "LANG"]
                .iter()
                .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        });
    preferred.as_deref().map(lang_from_tag).unwrap_or(Lang::En)
});

/// AppleLanguages·로케일 태그에서 표시 언어를 고른다. 인도네시아어는 `id`와 예전 ISO 코드 `in`을 받는다.
/// 알 수 없는 태그는 영어다.
fn lang_from_tag(value: &str) -> Lang {
    let value = value.to_ascii_lowercase();
    if value.starts_with("ko") {
        Lang::Ko
    } else if value.starts_with("id") || value.starts_with("in") {
        Lang::Id
    } else {
        Lang::En
    }
}

/// 설정 언어: 0 = 시스템, 1 = English, 2 = 한국어, 3 = Bahasa Indonesia.
static LANG_CHOICE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(u8::MAX);

fn ui_settings_path() -> Option<PathBuf> {
    paths().ok().map(|p| p.home.join("ui-settings.json"))
}

fn read_ui_settings() -> serde_json::Map<String, Value> {
    ui_settings_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes).ok())
        .unwrap_or_default()
}

/// ui-settings.json을 읽고 고쳐 쓰는 동안 다른 스레드(트레이 폴링·명령)가 끼어들어 항목을 잃지 않게 한다.
static UI_SETTINGS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 화면 설정 한 항목만 바꾸고 나머지 항목은 보존한다. 임시 파일에 쓴 뒤 바꿔 치워 중간에 끊겨도 기존 설정이 남는다.
fn write_ui_setting(key: &str, value: Value) -> Result<(), ApiError> {
    let path = ui_settings_path().ok_or_else(|| ApiError::new("PATH_ERROR", "설정 폴더를 찾지 못했습니다."))?;
    let _guard = UI_SETTINGS_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut settings = read_ui_settings();
    settings.insert(key.to_owned(), value);
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, Value::Object(settings).to_string())
        .and_then(|()| std::fs::rename(&temporary, &path))
        .map_err(|_| {
            let _ = std::fs::remove_file(&temporary);
            ApiError::new("SETTINGS_WRITE_FAILED", "설정을 저장하지 못했습니다.")
        })
}

/// 메뉴바 숫자를 띄우는 기준(남은 %). 지금 쓰는 계정의 가장 적은 잔여가 이 값 이하일 때만 숫자를 보인다.
/// 0 = 숫자 끔, 100 = 항상 표시. 기본 30%.
const DEFAULT_TRAY_THRESHOLD: u8 = 30;
static TRAY_THRESHOLD: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(u8::MAX);

fn tray_threshold() -> u8 {
    let cached = TRAY_THRESHOLD.load(Ordering::Relaxed);
    if cached != u8::MAX {
        return cached;
    }
    let value = read_ui_settings()
        .get("trayThreshold")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_TRAY_THRESHOLD, |value| value.min(100) as u8);
    TRAY_THRESHOLD.store(value, Ordering::Relaxed);
    value
}

#[tauri::command]
fn get_tray_threshold() -> u8 {
    tray_threshold()
}

#[tauri::command]
fn set_tray_threshold(value: u8) -> Result<u8, ApiError> {
    let value = value.min(100);
    write_ui_setting("trayThreshold", json!(value))?;
    TRAY_THRESHOLD.store(value, Ordering::Relaxed);
    Ok(value)
}

/// 곧 리셋 알림을 보낼지. 기본은 켬이며, 실제 표시 여부는 OS 알림 허용을 따른다.
fn expiring_notify() -> bool {
    read_ui_settings().get("expiringNotify").and_then(Value::as_bool).unwrap_or(true)
}

#[tauri::command]
fn get_expiring_notify() -> bool {
    expiring_notify()
}

#[tauri::command]
fn set_expiring_notify(value: bool) -> Result<bool, ApiError> {
    write_ui_setting("expiringNotify", json!(value))?;
    Ok(value)
}

/// 한도 회복 알림이 걸린 계정 ID(같은 계정 묶음의 어느 구성원이든 될 수 있다). 앱을 다시 켜도 유지된다.
#[tauri::command]
fn get_recovery_watches() -> Vec<String> {
    recovery_watch::ids()
}

/// 한도 회복을 한 번 알려 주는 감시를 켜거나 끈다. 켤 때는 알림 권한과 지금 실제로 제한 중인 상태를 확인하고,
/// 조건을 만족하지 못하면 오류로 거절한다(가짜 구독 성공 없음). 성공하면 감시 중인 계정 ID 전체를 돌려준다.
#[tauri::command]
async fn set_recovery_watch(app: tauri::AppHandle, account_id: String, enabled: bool) -> Result<Vec<String>, ApiError> {
    recovery_watch::validate_id(&account_id)?;
    if !enabled {
        // 서비스에 닿지 않아도 해제는 항상 된다. 닿으면 같은 묶음의 다른 ID까지 함께 지운다.
        return tauri::async_runtime::spawn_blocking(move || {
            recovery_watch::update(&account_id, false, tray_status().ok().as_ref(), aam_protocol::now_ms())
        })
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "알림 설정 처리 중 오류가 발생했습니다"))?;
    }
    recovery_watch::ensure_notification_permission(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        let snapshot = tray_status()?;
        recovery_watch::update(&account_id, true, Some(&snapshot), aam_protocol::now_ms())
    })
    .await
    .map_err(|_| ApiError::new("INTERNAL_ERROR", "알림 설정 처리 중 오류가 발생했습니다"))?
}

/// 터미널 안내가 앱과 같이 이메일을 가릴지. 없으면 가림(앱 기본값).
#[tauri::command]
fn set_privacy(masked: bool) -> Result<(), ApiError> {
    write_ui_setting("privacy", json!(if masked { "masked" } else { "visible" }))
}

/// 이미 알린 (계정 묶음, 리셋 시각). 리셋 주기마다 한 번만 알리고, 앱을 다시 켜도 반복하지 않는다.
/// 계정 ID와 시각만 저장하며 이메일 같은 개인정보는 넣지 않는다.
fn notified_expiring() -> Vec<String> {
    read_ui_settings()
        .get("expiringNotified")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

fn provider_notice_name(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "Claude",
        "openai" => "Codex",
        "google" => "Gemini",
        "xai" => "Grok",
        _ => "Ojak",
    }
}

mod recovery_watch;

fn hours_text(ms: i64) -> String {
    let hours = (ms.max(0) as f64 / 3_600_000.0).round() as i64;
    let (days, rest) = (hours / 24, hours % 24);
    match (lang(), days) {
        (Lang::Ko, 0) => format!("{hours}시간 뒤"),
        (Lang::Ko, _) => format!("{days}일 {rest}시간 뒤"),
        (Lang::Id, 0) => format!("dalam {hours} jam"),
        (Lang::Id, _) => format!("dalam {days} hari {rest} jam"),
        (Lang::En, 0) => format!("in {hours}h"),
        (Lang::En, _) => format!("in {days}d {rest}h"),
    }
}

fn language_choice() -> u8 {
    let cached = LANG_CHOICE.load(Ordering::Relaxed);
    if cached != u8::MAX {
        return cached;
    }
    let stored = read_ui_settings().get("language").and_then(Value::as_str).map(str::to_owned);
    let choice = match stored.as_deref() {
        Some("en") => 1,
        Some("ko") => 2,
        Some("id") => 3,
        _ => 0,
    };
    LANG_CHOICE.store(choice, Ordering::Relaxed);
    choice
}

fn lang() -> Lang {
    match language_choice() {
        1 => Lang::En,
        2 => Lang::Ko,
        3 => Lang::Id,
        _ => *SYSTEM_LANG,
    }
}

fn language_name(choice: u8) -> &'static str {
    match choice {
        1 => "en",
        2 => "ko",
        3 => "id",
        _ => "system",
    }
}

/// 설정 화면과 트레이가 같은 언어를 쓰도록 네이티브가 기준을 가진다. `resolved`는 실제 표시 언어다.
#[tauri::command]
fn get_language() -> Value {
    json!({ "choice": language_name(language_choice()), "resolved": match lang() { Lang::Ko => "ko", Lang::Id => "id", Lang::En => "en" } })
}

#[tauri::command]
fn set_language(app: tauri::AppHandle, choice: String) -> Result<Value, ApiError> {
    let value = match choice.as_str() {
        "system" => 0,
        "en" => 1,
        "ko" => 2,
        "id" => 3,
        _ => return Err(ApiError::new("INVALID_ACTION", "지원하지 않는 언어입니다.")),
    };
    write_ui_setting("language", json!(choice))?;
    LANG_CHOICE.store(value, Ordering::Relaxed);
    if let Some(labels) = app.try_state::<MenuLabels>() {
        labels.apply();
    }
    Ok(get_language())
}

/// 언어를 바꿀 때 다시 써야 하는 고정 메뉴 항목과 (영어, 한국어, 인도네시아어) 문구.
struct MenuLabels(Vec<(MenuItem<tauri::Wry>, &'static str, &'static str, &'static str)>);
impl MenuLabels {
    fn apply(&self) {
        for (item, en, ko, id) in &self.0 {
            let _ = item.set_text(tr(*en, *ko, *id));
        }
    }
}

fn tr(en: &'static str, ko: &'static str, id: &'static str) -> &'static str {
    match lang() {
        Lang::Ko => ko,
        Lang::Id => id,
        Lang::En => en,
    }
}

struct TrayStatus {
    service: MenuItem<tauri::Wry>,
    urgent: MenuItem<tauri::Wry>,
    reset: MenuItem<tauri::Wry>,
    sessions: MenuItem<tauri::Wry>,
    assignment: MenuItem<tauri::Wry>,
    feedback: MenuItem<tauri::Wry>,
    now: [MenuItem<tauri::Wry>; 3],
    tray: tauri::tray::TrayIcon<tauri::Wry>,
    app: tauri::AppHandle,
    /// 이번 허브 장애에서 "로컬로 전환할까요?"를 이미 알렸는지. `ask`가 끝나면(답했거나 허브가 돌아옴) 지운다.
    failover_alerted: std::cell::Cell<bool>,
}

impl TrayStatus {
    fn update(&self, snapshot: &Snapshot) {
        let now = aam_protocol::now_ms();
        let stale_ms = snapshot
            .policy
            .stale_after_seconds
            .saturating_mul(1000)
            .min(i64::MAX as u64) as i64;
        let mut auth = 0;
        let mut low = 0;
        let mut unknown = 0;
        let mut elapsed = 0;
        let mut next_reset: Option<i64> = None;
        for account in &snapshot.accounts {
            if matches!(account.auth_status.as_str(), "auth-required" | "error") {
                auth += 1;
            }
            if account.buckets.is_empty() {
                unknown += 1;
            }
            for bucket in &account.buckets {
                let fresh = bucket.observed_at > 0
                    && now.saturating_sub(bucket.observed_at) <= stale_ms
                    && bucket.resets_at.is_none_or(|reset| reset > now);
                if bucket.resets_at.is_some_and(|reset| reset <= now) {
                    elapsed += 1;
                }
                if bucket.status == "exhausted"
                    || (fresh
                        && bucket.status == "known"
                        && bucket.used_percent.is_some_and(|used| {
                            used.is_finite()
                                && used >= 100.0 - snapshot.policy.safety_reserve_percent
                        }))
                {
                    low += 1;
                }
                if !fresh
                    || !matches!(bucket.status.as_str(), "known" | "exhausted")
                    || bucket.used_percent.is_none()
                {
                    unknown += 1;
                }
                if fresh && matches!(bucket.status.as_str(), "known" | "exhausted") {
                    if let Some(reset) = bucket.resets_at {
                        next_reset = Some(next_reset.map_or(reset, |current| current.min(reset)));
                    }
                }
            }
        }
        let mut active = 0;
        let mut preparing = 0;
        let mut uncertain = 0;
        let mut account_context = Vec::new();
        for session in &snapshot.sessions {
            match session.state.as_str() {
                "ACTIVE" => active += 1,
                "PREPARED" | "STARTING" => preparing += 1,
                "SUSPECT" | "ORPHANED" => uncertain += 1,
                _ => continue,
            }
            if let Some(index) = snapshot
                .accounts
                .iter()
                .position(|account| account.id == session.account_id)
            {
                if !account_context.contains(&(index + 1)) {
                    account_context.push(index + 1);
                }
            }
        }
        account_context.sort_unstable();
        let context = account_context
            .iter()
            .take(4)
            .map(|index| format!("{} {index}", tr("Account", "계정", "Akun")))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = self.service.set_text(tr(
            "Management service connected · checked every 5 s",
            "관리 서비스 연결됨 · 5초마다 확인합니다", "Layanan pengelolaan terhubung · dicek setiap 5 dtk"));
        let _ = self.urgent.set_text(match lang() {
            Lang::Ko => format!("인증 확인 {auth}개 · 사용량 주의 {low}개 · 미확인 {unknown}개"),
            Lang::Id => format!("Perlu autentikasi {auth} · Peringatan pemakaian {low} · Tidak diketahui {unknown}"),
            Lang::En => format!("Auth needed {auth} · Usage warnings {low} · Unknown {unknown}"),
        });
        let reset = next_reset.map_or_else(
            || tr("No known upcoming reset", "확인된 다음 리셋 없음", "Tidak ada reset berikutnya yang diketahui").to_string(),
            |time| {
                let minutes = (time.saturating_sub(now) + 59_999) / 60_000;
                match lang() {
                    Lang::Ko => format!("다음 관측 리셋 약 {minutes}분 후"),
                    Lang::Id => format!("Reset teramati berikutnya sekitar {minutes} mnt lagi"),
                    Lang::En => format!("Next observed reset in about {minutes} min"),
                }
            },
        );
        let _ = self.reset.set_text(match lang() {
            Lang::Ko => format!("{reset} · 리셋 경과 {elapsed}개는 재조회가 필요합니다"),
            Lang::Id => format!("{reset} · {elapsed} yang lewat reset perlu dicek ulang"),
            Lang::En => format!("{reset} · {elapsed} past reset need a re-check"),
        });
        let more = account_context.len().saturating_sub(4);
        let _ = self.sessions.set_text(format!(
            "{}{}{}",
            match lang() {
                Lang::Ko => format!("실행 {active} · 준비 {preparing} · 불확실 {uncertain}"),
                Lang::Id => format!("Berjalan {active} · Menyiapkan {preparing} · Tidak pasti {uncertain}"),
                Lang::En => format!("Running {active} · Preparing {preparing} · Uncertain {uncertain}"),
            },
            if context.is_empty() {
                String::new()
            } else {
                format!(" · {context}")
            },
            if more > 0 {
                match lang() {
                    Lang::Ko => format!(" 외 {more}개"),
                    Lang::Id => format!(" +{more} lagi"),
                    Lang::En => format!(" +{more} more"),
                }
            } else {
                String::new()
            },
        ));
        let _ = self.assignment.set_text(if snapshot.policy.automatic {
            tr(
                "Pause automatic allocation for new sessions",
                "새 세션 자동 배정 중지", "Jeda alokasi otomatis untuk sesi baru")
        } else {
            tr(
                "Resume automatic allocation for new sessions",
                "새 세션 자동 배정 재개", "Lanjutkan alokasi otomatis untuk sesi baru")
        });
        let _ = self.assignment.set_enabled(true);
    }

    /// 지금 쓰는 계정(최근 15분 omp 브릿지 요청 또는 실행 중인 관리 세션)의 남은 한도를 가장 적은 순으로 3줄 보여 주고,
    /// 메뉴바 아이콘 옆에는 그중 가장 먼저 바닥날 값 하나만 띄운다. 트레이는 누구나 보는 곳이라 이메일은 쓰지 않는다.
    fn update_now(&self, snapshot: &Snapshot) {
        let now = aam_protocol::now_ms();
        let stale_ms = snapshot.policy.stale_after_seconds.saturating_mul(1000).min(i64::MAX as u64) as i64;
        let bridge_sessions = paths()
            .and_then(|p| aam_protocol::call(&p, "bridge.status", json!({})))
            .ok()
            .and_then(|status| status.get("sessions").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        // (provider, email 소문자, model)
        let mut used: Vec<(String, String, String)> = Vec::new();
        for session in &bridge_sessions {
            if now.saturating_sub(session.get("lastUsedAt").and_then(Value::as_i64).unwrap_or(0)) > 15 * 60_000 {
                continue;
            }
            let text = |key: &str| session.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
            used.push((account_provider(&text("provider")).to_owned(), text("email").to_lowercase(), text("model")));
        }
        for session in snapshot.sessions.iter().filter(|session| session.state == "ACTIVE") {
            if let Some(account) = snapshot.accounts.iter().find(|account| account.id == session.account_id) {
                let email = account.email.clone().unwrap_or_else(|| account.id.clone()).to_lowercase();
                used.push((account.provider.clone(), email, session.model.clone()));
            }
        }
        // 같은 계정·모델은 한 줄로. 같은 계정을 여러 도구로 관측했으면 가장 적게 남은 값을 쓴다.
        let mut lines: Vec<(String, String, Option<f64>)> = Vec::new();
        for (provider, email, model) in used {
            let remaining = snapshot
                .accounts
                .iter()
                .filter(|account| account.provider == provider && account.email.as_deref().unwrap_or(&account.id).eq_ignore_ascii_case(&email))
                .filter_map(|account| remaining_percent(account, &model, stale_ms, now))
                .reduce(f64::min);
            let key = format!("{provider}\u{0}{email}\u{0}{model}");
            if !lines.iter().any(|(existing, _, _)| *existing == key) {
                lines.push((key, format!("{provider}\u{0}{model}"), remaining));
            }
        }
        lines.sort_by(|a, b| a.2.unwrap_or(f64::MAX).total_cmp(&b.2.unwrap_or(f64::MAX)));
        let provider_name = |id: &str| match id {
            "anthropic" => "Anthropic",
            "openai" => "Codex",
            "google" => "Gemini",
            "xai" => "xAI",
            "other" => "Z.AI",
            other => other,
        }
        .to_owned();
        let reserve = snapshot.policy.safety_reserve_percent;
        for (index, item) in self.now.iter().enumerate() {
            let text = match lines.get(index) {
                Some((_, label, remaining)) => {
                    let (provider, model) = label.split_once('\u{0}').unwrap_or((label, ""));
                    let value = remaining.map_or_else(
                        || tr("unknown", "확인 필요", "perlu dicek").to_owned(),
                        |value| match lang() {
                            Lang::Ko => format!("{value:.0}% 남음"),
                            Lang::Id => format!("{value:.0}% tersisa"),
                            Lang::En => format!("{value:.0}% left"),
                        },
                    );
                    let mark = if remaining.is_some_and(|value| value <= reserve) { "▲" } else { "●" };
                    format!("{mark} {} · {model} · {value}", provider_name(provider))
                }
                None if index == 0 => tr("Nothing in use in the last 15 min", "최근 15분 동안 쓰는 계정 없음", "Tidak ada akun yang dipakai dalam 15 menit terakhir").to_owned(),
                None => String::new(),
            };
            let _ = item.set_text(text);
        }
        // macOS 메뉴바만 아이콘 옆에 숫자를 띄운다. Windows 트레이 아이콘에는 제목이 없어 set_title이 아무 효과가 없다.
        let tightest = lines
            .iter()
            .filter_map(|(_, label, remaining)| remaining.map(|value| (label, value)))
            .min_by(|a, b| a.1.total_cmp(&b.1));
        #[cfg(target_os = "macos")]
        {
            let threshold = f64::from(tray_threshold());
            let title = tightest.filter(|(_, value)| *value <= threshold).map(|(_, value)| {
                if value <= reserve { format!("⚠︎{value:.0}%") } else { format!("{value:.0}%") }
            });
            // macOS tray-icon은 `None`을 무시하므로 숨길 때는 빈 문자열로 지운다.
            let _ = self.tray.set_title(Some(title.unwrap_or_default()));
        }
        let tooltip = tightest.map_or_else(
            || "Ojak".to_owned(),
            |(label, value)| {
                let (provider, model) = label.split_once('\u{0}').unwrap_or((label, ""));
                match lang() {
                    Lang::Ko => format!("Ojak · 가장 적게 남은 한도: {} {model} {value:.0}%", provider_name(provider)),
                    Lang::Id => format!("Ojak · Sisa terendah: {} {model} {value:.0}%", provider_name(provider)),
                    Lang::En => format!("Ojak · Lowest remaining: {} {model} {value:.0}%", provider_name(provider)),
                }
            },
        );
        let _ = self.tray.set_tooltip(Some(tooltip));
    }

    /// 곧 리셋되는데 많이 남은 계정을 리셋 주기마다 한 번 시스템 알림으로 알린다.
    /// 서비스가 계산한 `expiring`만 쓰며 화면과 같은 기준이다. OS가 알림을 막았으면 조용히 표시되지 않는다.
    fn notify_expiring(&self, snapshot: &Snapshot) {
        use tauri_plugin_notification::NotificationExt;
        if !expiring_notify() {
            return;
        }
        let now = aam_protocol::now_ms();
        let sent = notified_expiring();
        let mut kept: Vec<String> = sent
            .iter()
            .filter(|key| key.rsplit_once('@').and_then(|(_, at)| at.parse::<i64>().ok()).is_some_and(|at| at > now))
            .cloned()
            .collect();
        let mut changed = kept.len() != sent.len();
        for summary in &snapshot.quota_summaries {
            let Some(expiring) = &summary.expiring else { continue };
            let Some(id) = summary.account_ids.iter().min() else { continue };
            let key = format!("{id}@{}", expiring.resets_at);
            if kept.contains(&key) {
                continue;
            }
            // 계정은 공급자 이름으로만 밝힌다. 알림은 잠금 화면·화면 공유에도 보일 수 있다.
            let provider = snapshot
                .accounts
                .iter()
                .find(|account| summary.account_ids.contains(&account.id))
                .map(|account| aam_protocol::pin_provider(&account.provider))
                .unwrap_or("");
            let name = provider_notice_name(provider);
            let label = expiring.label.rsplit(" · ").next().unwrap_or(&expiring.label);
            let when = hours_text(expiring.resets_at - now);
            let percent = expiring.usable_percent.round();
            let body = match lang() {
                Lang::Ko => format!("{name} 계정의 {label} 한도 {percent:.0}%가 {when} 리셋됩니다. 리셋 전에 쓰면 한도를 아낄 수 있어요."),
                Lang::Id => format!("{percent:.0}% batas {label} akun {name} direset {when}. Pakai sebelum direset agar tidak terbuang."),
                Lang::En => format!("{percent:.0}% of a {name} account's {label} limit resets {when}. Use it before then so it isn't lost."),
            };
            let shown = self
                .app
                .notification()
                .builder()
                .title(tr("Use it before it resets", "리셋 전에 쓰는 게 좋아요", "Pakai sebelum direset"))
                .body(body)
                .show();
            // 보내지 못했으면 기록하지 않아 다음 확인 때 다시 시도한다.
            if shown.is_ok() {
                kept.push(key);
                changed = true;
            }
        }
        if changed {
            let _ = write_ui_setting("expiringNotified", json!(kept));
        }
    }

    /// 허브가 2분 넘게 닿지 않아 서비스가 `failover: ask`를 알리면, 장애마다 한 번 시스템 알림을 보내고 대시보드를 띄운다.
    /// 질문 자체는 대시보드의 대화상자가 묻는다(`HubFailoverDialog`). 새 타이머 없이 기존 5초 트레이 조회에 얹는다.
    /// 허브에 붙지 않은 기기(대부분)에는 RPC 하나 없이 끝난다: `hub-client.json`이 없으면 묻지 않는다.
    fn notify_hub_failover(&self) {
        use tauri_plugin_notification::NotificationExt;
        let Ok(paths) = paths() else { return };
        if !paths.home.join("hub-client.json").is_file() {
            self.failover_alerted.set(false);
            return;
        }
        let ask = aam_protocol::call(&paths, "hub.status", json!({})).is_ok_and(|status| status["failover"] == "ask");
        if !ask {
            self.failover_alerted.set(false);
            return;
        }
        if self.failover_alerted.replace(true) {
            return;
        }
        let _ = self
            .app
            .notification()
            .builder()
            .title(tr("Hub unreachable", "허브에 닿지 않아요", "Hub tidak terjangkau"))
            .body(tr(
                "The hub has been unreachable for over 2 minutes. Open Ojak to switch to this device's logins.",
                "2분 넘게 허브에 닿지 않아요. Ojak에서 이 기기 로그인으로 전환할지 골라 주세요.",
                "Hub tidak terjangkau lebih dari 2 menit. Buka Ojak untuk beralih ke login perangkat ini.",
            ))
            .show();
        show_main(&self.app);
    }

    /// 사용자가 켠 계정별 한도 회복 감시를 확인해 회복이 확인되면 한 번 알린다. 알림을 보냈을 때만 감시를 지운다.
    fn notify_recovery(&self, snapshot: &Snapshot) {
        use tauri_plugin_notification::NotificationExt;
        recovery_watch::run_check(snapshot, aam_protocol::now_ms(), &mut |provider| {
            let (title, body) = recovery_watch::message(provider);
            self.app.notification().builder().title(title).body(body).show().is_ok()
        });
    }

    fn poll(self, receiver: mpsc::Receiver<()>) {
        loop {
            let _ = self.service.set_text(tr(
                "Checking management service",
                "관리 서비스 상태 확인 중", "Memeriksa layanan pengelolaan"));
            let _ = self.assignment.set_enabled(false);
            let displayed_policy = match tray_status() {
                Ok(snapshot) => {
                    self.update(&snapshot);
                    self.update_now(&snapshot);
                    self.notify_expiring(&snapshot);
                    self.notify_recovery(&snapshot);
                    self.notify_hub_failover();
                    Some(snapshot.policy)
                }
                Err(error) => {
                    let _ = self.service.set_text(format!(
                        "{} · {}",
                        tr(
                            "Management service connection needs attention",
                            "관리 서비스 연결 확인 필요"
                        , "Koneksi layanan pengelolaan perlu dicek"),
                        tray_error_code(&error)
                    ));
                    let _ = self.urgent.set_text(tr(
                        "Auth and usage status unavailable",
                        "인증·사용량 상태를 확인할 수 없습니다", "Status autentikasi dan pemakaian tidak tersedia"));
                    let _ = self
                        .reset
                        .set_text(tr("Reset times unavailable", "리셋 시각을 확인할 수 없습니다", "Waktu reset tidak tersedia"));
                    let _ = self.sessions.set_text(tr(
                        "Active sessions and accounts unavailable",
                        "활성 세션과 계정을 확인할 수 없습니다", "Sesi aktif dan akun tidak tersedia"));
                    let _ = self.assignment.set_text(tr(
                        "Automatic allocation status unknown",
                        "자동 배정 상태 미확인", "Status alokasi otomatis belum diketahui"));
                    None
                }
            };
            match receiver.recv_timeout(Duration::from_secs(5)) {
                Ok(()) => {
                    let _ = self.assignment.set_enabled(false);
                    let _ = self.feedback.set_text(tr(
                        "Confirming automatic allocation change",
                        "자동 배정 변경을 확인하고 있습니다", "Mengonfirmasi perubahan alokasi otomatis"));
                    let result = (|| {
                        let desired = !displayed_policy
                            .as_ref()
                            .ok_or_else(|| {
                                ApiError::new("DAEMON_UNAVAILABLE", "서비스 연결을 확인해 주세요.")
                            })?
                            .automatic;
                        let current = tray_status()?;
                        let value = aam_protocol::call(
                            &paths()?,
                            "policy.update",
                            json!({
                                "expectedRevision":current.policy.revision, "automatic":desired,
                            }),
                        )?;
                        let policy: aam_protocol::Policy =
                            serde_json::from_value(value).map_err(|_| {
                                ApiError::new(
                                    "INVALID_POLICY",
                                    "변경된 정책 응답을 확인하지 못했습니다.",
                                )
                            })?;
                        if policy.automatic != desired {
                            return Err(ApiError::new(
                                "INVALID_POLICY",
                                "자동 배정 변경을 확인하지 못했습니다.",
                            ));
                        }
                        Ok(policy.automatic)
                    })();
                    match result {
                        Ok(automatic) => {
                            let _ = self.feedback.set_text(if automatic {
                                tr(
                                    "Automatic allocation resumed · existing sessions are kept",
                                    "자동 배정을 재개했습니다 · 기존 세션은 유지됩니다", "Alokasi otomatis dilanjutkan · sesi yang sedang berjalan tetap")
                            } else {
                                tr(
                                    "Automatic allocation paused · existing sessions are kept",
                                    "자동 배정을 중지했습니다 · 기존 세션은 유지됩니다", "Alokasi otomatis dijeda · sesi yang sedang berjalan tetap")
                            });
                        }
                        Err(error) => {
                            let _ = self.feedback.set_text(match lang() {
                                Lang::Ko => format!(
                                    "정책 변경 실패 · {} · 대시보드에서 확인해 주세요",
                                    tray_error_code(&error)
                                ),
                                Lang::Id => format!(
                                    "Gagal mengubah kebijakan · {} · periksa dasbor",
                                    tray_error_code(&error)
                                ),
                                Lang::En => format!(
                                    "Policy change failed · {} · check the dashboard",
                                    tray_error_code(&error)
                                ),
                            });
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
}
fn main() {
    // 단일 실행 잠금은 같은 잠금을 쓰는 판끼리만 통한다. 잠금이 없던 예전 사본(0.16.6 이하, 백업 번들 등)이 다른 경로에서
    // 떠 있으면 두 창이 같은 서비스를 다른 버전으로 보여 준다. Tauri가 창·트레이를 만들기 전에 확인하고, 있으면 그 창을
    // 앞으로 가져온 뒤 이쪽은 끝난다. 다른 사본을 대신 종료하지 않는다(사용자가 쓰던 창일 수 있다).
    // 개발 빌드는 설치본과 함께 띄워 비교할 수 있어야 해서 검사하지 않는다.
    #[cfg(target_os = "macos")]
    if let (false, Ok(current)) = (cfg!(debug_assertions), std::env::current_exe()) {
        if let Some(copy) = duplicate_app::find(&current).into_iter().next() {
            if !std::env::args().any(|arg| arg == AUTOSTART_ARG) {
                duplicate_app::activate(&copy);
            }
            return;
        }
    }
    let builder = tauri::Builder::default();
    // 앱 ID(`ai.aam.desktop`) 기준 잠금이라 설치 경로가 다른 사본이 이미 떠 있어도 새로 띄우지 않고 기존 창을 연다.
    // 앱 재시작·업데이트는 종료 이벤트에서 잠금을 먼저 푼 뒤 새 프로세스를 띄운다.
    #[cfg(any(windows, target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
        if !args.iter().any(|argument| argument == AUTOSTART_ARG) {
            // 창 조작은 메인 스레드에서 한다. macOS는 백그라운드 앱이 스스로 앞으로 나오는 것을 막으므로,
            // 자기 번들을 LaunchServices로 다시 열어(번들 ID가 아닌 경로로) 앞으로 가져온다.
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || show_main(&handle));
            #[cfg(target_os = "macos")]
            if let Some(bundle) = std::env::current_exe().ok().and_then(|exe| exe.ancestors().nth(3).map(std::path::Path::to_path_buf)) {
                let _ = std::process::Command::new("/usr/bin/open").arg(bundle).spawn();
            }
        }
    }));
    builder
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![AUTOSTART_ARG]),
        ))
        .invoke_handler(|invoke| {
            // Provider login pages are remote, untrusted content. They receive no native commands,
            // even if a future capability accidentally broadens default custom-command access.
            if !matches!(invoke.message.webview_ref().label(), "main" | "popover") {
                invoke.resolver.reject(ApiError::new("METHOD_DENIED", "공급자 웹 페이지에는 앱 관리 권한이 없어요."));
                return true;
            }
            let dispatch: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
            rpc,
            launch_session,
            open_prefilled_terminal,
            provider_login::start_provider_login,
            provider_login::provider_login_status,
            provider_login::cancel_provider_login,
            provider_login::list_provider_logins,
            local_usage::local_usage,
            choose_directory,
            settings_preview,
            export_diagnostics,
            stop_service,
            install_service,
            integration_action,
            host_connections,
            omp_observer_action,
            omp_broker_action,
            omp_bridge_action,
            bridge_usage,
            contact_author,
            open_homepage,
            open_claude_usage,
            reset_web::connect_reset_web,
            reset_web::open_reset_web,
            reset_web::disconnect_reset_web,
            setup_status,
            setup_install,
            get_language,
            set_language,
            app_info,
            quit_app,
            deactivate_plan,
            refresh_integrations,
            open_dashboard,
            hide_popover,
            resize_popover,
            get_tray_threshold,
            set_tray_threshold,
            get_expiring_notify,
            set_expiring_notify,
            get_recovery_watches,
            set_recovery_watch,
            set_privacy,
            get_autostart,
            set_autostart,
            updates_status,
            install_update,
            restart_after_update,
            service_version_status,
            service_busy_preview,
            service_restart,
            hub_join,
            hub_leave,
            hub_host_info,
            hub_pair,
            hub_revoke,
            hub_request_start,
            hub_request_status,
            hub_request_cancel,
            hub_host_approvals,
            hub_host_approve
            ];
            dispatch(invoke)
        })
        .setup(|app| {
            // 대시보드 창은 설정(`create: false`)을 따라 여기서 만든다. 로그인 자동 실행이면 숨긴 채 만들어
            // 메뉴바에만 두고, 직접 연 경우에만 보인다. 만든 뒤 show()로 바꾸면 Windows에서 반영되지 않는다.
            let autostart = std::env::args().any(|arg| arg == AUTOSTART_ARG);
            if let Some(config) = app.config().app.windows.iter().find(|w| w.label == "main").cloned() {
                let main = tauri::WebviewWindowBuilder::from_config(app.handle(), &config)?
                    .visible(!autostart)
                    .build()?;
                // 창을 숨긴 채 만들어도 웹뷰는 보이는 상태로 시작한다(WebView2는 계속 그린다). 창과 맞춘다.
                if autostart {
                    set_shown(&main, false);
                }
            }
            reset_web::start(app.handle());
            // 언어를 바꿀 때 다시 쓸 고정 메뉴 문구.
            let mut labels: Vec<(MenuItem<tauri::Wry>, &'static str, &'static str, &'static str)> = Vec::new();
            // 기본 앱 메뉴의 ⌘Q는 NSApp terminate로 바로 끝나 확인 창을 거치지 않는다.
            // 앱 메뉴를 직접 만들어 ⌘Q를 종료 확인 항목으로 보낸다. 편집 단축키는 기본 항목을 그대로 쓴다.
            #[cfg(target_os = "macos")]
            {
                use tauri::menu::{PredefinedMenuItem, Submenu};
                let about = MenuItem::with_id(app, "about", tr("About Ojak", "Ojak 정보", "Tentang Ojak"), true, None::<&str>)?;
                let settings = MenuItem::with_id(app, "settings", tr("Settings…", "설정…", "Pengaturan…"), true, Some("CmdOrCtrl+,"))?;
                let app_quit = MenuItem::with_id(app, "app-quit", tr("Quit Ojak…", "Ojak 종료…", "Keluar dari Ojak…"), true, Some("CmdOrCtrl+Q"))?;
                labels.push((about.clone(), "About Ojak", "Ojak 정보", "Tentang Ojak"));
                labels.push((settings.clone(), "Settings…", "설정…", "Pengaturan…"));
                labels.push((app_quit.clone(), "Quit Ojak…", "Ojak 종료…", "Keluar dari Ojak…"));
                let app_menu = Submenu::with_items(
                    app,
                    "Ojak",
                    true,
                    &[
                        &about,
                        &settings,
                        &PredefinedMenuItem::separator(app)?,
                        &PredefinedMenuItem::hide(app, None)?,
                        &PredefinedMenuItem::hide_others(app, None)?,
                        &PredefinedMenuItem::show_all(app, None)?,
                        &PredefinedMenuItem::separator(app)?,
                        &app_quit,
                    ],
                )?;
                let edit_menu = Submenu::with_items(
                    app,
                    tr("Edit", "편집", "Edit"),
                    true,
                    &[
                        &PredefinedMenuItem::undo(app, None)?,
                        &PredefinedMenuItem::redo(app, None)?,
                        &PredefinedMenuItem::separator(app)?,
                        &PredefinedMenuItem::cut(app, None)?,
                        &PredefinedMenuItem::copy(app, None)?,
                        &PredefinedMenuItem::paste(app, None)?,
                        &PredefinedMenuItem::select_all(app, None)?,
                    ],
                )?;
                let window_menu = Submenu::with_items(
                    app,
                    tr("Window", "윈도우", "Jendela"),
                    true,
                    &[&PredefinedMenuItem::minimize(app, None)?, &PredefinedMenuItem::close_window(app, None)?],
                )?;
                app.set_menu(Menu::with_items(app, &[&app_menu, &edit_menu, &window_menu])?)?;
                app.on_menu_event(|app, event| match event.id.as_ref() {
                    "app-quit" => request_quit(app),
                    "about" | "settings" => {
                        show_main(app);
                        let _ = app.emit("ojak://settings", ());
                    }
                    _ => {}
                });
            }
            let show = MenuItem::with_id(
                app,
                "show",
                tr("Open dashboard", "대시보드 열기", "Buka dasbor"),
                true,
                None::<&str>,
            )?;
            let now_title = MenuItem::with_id(app, "now-title", tr("Now in use", "지금 사용 중", "Sedang dipakai"), false, None::<&str>)?;
            let now = [
                MenuItem::with_id(app, "now-1", tr("Checking…", "확인 중…", "Memeriksa…"), false, None::<&str>)?,
                MenuItem::with_id(app, "now-2", "", false, None::<&str>)?,
                MenuItem::with_id(app, "now-3", "", false, None::<&str>)?,
            ];
            let separator = tauri::menu::PredefinedMenuItem::separator(app)?;
            let separator_2 = tauri::menu::PredefinedMenuItem::separator(app)?;
            let version = MenuItem::with_id(
                app,
                "version",
                format!("Ojak {}", app.package_info().version),
                false,
                None::<&str>,
            )?;
            let quit = MenuItem::with_id(
                app,
                "quit",
                tr("Quit Ojak…", "Ojak 종료…", "Keluar dari Ojak…"),
                true,
                None::<&str>,
            )?;
            labels.push((show.clone(), "Open dashboard", "대시보드 열기", "Buka dasbor"));
            labels.push((now_title.clone(), "Now in use", "지금 사용 중", "Sedang dipakai"));
            labels.push((quit.clone(), "Quit Ojak…", "Ojak 종료…", "Keluar dari Ojak…"));
            let service = MenuItem::with_id(
                app,
                "service-status",
                tr("Checking management service", "관리 서비스 상태 확인 중", "Memeriksa layanan pengelolaan"),
                false,
                None::<&str>,
            )?;
            let urgent = MenuItem::with_id(
                app,
                "urgent-status",
                tr("Checking auth and usage", "인증·사용량 확인 중", "Memeriksa autentikasi dan pemakaian"),
                false,
                None::<&str>,
            )?;
            let reset = MenuItem::with_id(
                app,
                "reset-status",
                tr("Checking reset times", "리셋 시각 확인 중", "Memeriksa waktu reset"),
                false,
                None::<&str>,
            )?;
            let sessions = MenuItem::with_id(
                app,
                "session-status",
                tr("Checking active sessions", "활성 세션 확인 중", "Memeriksa sesi aktif"),
                false,
                None::<&str>,
            )?;
            let assignment = MenuItem::with_id(
                app,
                "assignment",
                tr("Checking automatic allocation", "자동 배정 상태 확인 중", "Memeriksa alokasi otomatis"),
                false,
                None::<&str>,
            )?;
            let feedback = MenuItem::with_id(
                app,
                "action-status",
                tr(
                    "Private info hidden · existing sessions are never moved",
                    "개인정보를 숨깁니다 · 기존 세션은 이동하지 않습니다", "Info pribadi disembunyikan · sesi yang ada tidak pernah dipindah"),
                false,
                None::<&str>,
            )?;
            labels.push((
                feedback.clone(),
                "Private info hidden · existing sessions are never moved",
                "개인정보를 숨깁니다 · 기존 세션은 이동하지 않습니다",
                "Info pribadi disembunyikan · sesi yang ada tidak pernah dipindah",
            ));
            app.manage(MenuLabels(labels));
            let menu = Menu::with_items(
                app,
                &[
                    &now_title,
                    &now[0],
                    &now[1],
                    &now[2],
                    &separator,
                    &show,
                    &separator_2,
                    &service,
                    &urgent,
                    &reset,
                    &sessions,
                    &assignment,
                    &feedback,
                    &version,
                    &quit,
                ],
            )?;
            let (sender, receiver) = mpsc::sync_channel(1);
            let assignment_action = assignment.clone();
            // 왼쪽 클릭 = 잔여 한도 팝오버, 오른쪽 클릭 = 기존 메뉴(상태·종료). macOS 메뉴바 앱 관례다.
            let tray = TrayIconBuilder::with_id("ojak")
                .icon(tray_image())
                .icon_as_template(true)
                .tooltip("Ojak")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => show_main(app),
                    "assignment" => {
                        let _ = assignment_action.set_enabled(false);
                        let _ = sender.try_send(());
                    }
                    "quit" => request_quit(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::Click {
                        rect,
                        button: tauri::tray::MouseButton::Left,
                        button_state: tauri::tray::MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_popover(tray.app_handle(), rect);
                    }
                })
                .build(app)?;
            tauri::WebviewWindowBuilder::new(app, POPOVER, tauri::WebviewUrl::App("index.html".into()))
                .title("Ojak")
                .inner_size(POPOVER_WIDTH, 460.0)
                .decorations(false)
                .resizable(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .transparent(true)
                .shadow(true)
                .visible(false)
                .focused(false)
                .build()
                .map(|popover| set_shown(&popover, false))?;
            #[cfg(target_os = "macos")]
            if let Some(popover) = app.get_webview_window(POPOVER) {
                let _ = window_vibrancy::apply_vibrancy(&popover, window_vibrancy::NSVisualEffectMaterial::Popover, None, Some(12.0));
            }
            let app_handle = app.handle().clone();
            thread::spawn(move || {
                TrayStatus {
                    service,
                    urgent,
                    reset,
                    sessions,
                    assignment,
                    feedback,
                    now,
                    tray,
                    app: app_handle,
                    failover_alerted: std::cell::Cell::new(false),
                }
                .poll(receiver)
            });
            #[cfg(target_os = "macos")]
            if let Some(w) = app.get_webview_window("main") {
                let _ = window_vibrancy::apply_vibrancy(
                    &w,
                    window_vibrancy::NSVisualEffectMaterial::Sidebar,
                    None,
                    None,
                );
            }
            default_autostart(app.handle());
            #[cfg(target_os = "macos")]
            if autostart {
                let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            }
            eprintln!("AAM_DESKTOP_READY");
            Ok(())
        })
        .on_window_event(|window, event| match event {
            // 팝오버는 다른 곳을 누르면 닫힌다. 메뉴바 팝오버 관례다.
            tauri::WindowEvent::Focused(false) if window.label() == POPOVER => {
                if let Some(popover) = window.app_handle().get_webview_window(POPOVER) {
                    set_shown(&popover, false);
                }
            }
            // 창을 닫으면 앱은 트레이로만 남는다. Dock 아이콘도 숨겨 메뉴바 앱처럼 동작한다.
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                if let Some(webview_window) = window.app_handle().get_webview_window(window.label()) {
                    set_shown(&webview_window, false);
                } else {
                    let _ = window.hide();
                }
                #[cfg(target_os = "macos")]
                if window.label() == "main" {
                    let _ = window.app_handle().set_activation_policy(tauri::ActivationPolicy::Accessory);
                }
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("Ojak 앱을 실행하지 못했습니다")
        .run(|app, event| match event {
            // 사용자가 시작한 종료(⌘Q·Dock)는 code가 없다. 확인 전이면 막고 확인 창을 띄운다.
            tauri::RunEvent::ExitRequested { code: None, api, .. } if !QUIT_CONFIRMED.load(Ordering::SeqCst) => {
                api.prevent_exit();
                request_quit(app);
            }
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } => {
                show_main(app);
            }
            tauri::RunEvent::Exit => stop_hub_request_on_exit(),
            _ => {}
        });
}
