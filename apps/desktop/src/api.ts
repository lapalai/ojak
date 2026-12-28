import { invoke, isTauri } from "@tauri-apps/api/core";
import type { ApiError, HostConnections, LaunchIntent } from "./types";
import { t } from "./i18n";
import { parseLoginStatus, startArgs } from "./login";
import { parseLocalUsageReport } from "./local-usage";
import type { LocalUsageReport, UsageRange } from "./local-usage";
import { parseHubUsageSummary } from "./hub-usage";
import type { HubUsageSummary } from "./hub-usage";
import type { LoginRequest, LoginStatus } from "./login";
import { parseResetWebStatus } from "./resets";
import { parseAllocation } from "./allocation";
import type { ToolAllocation } from "./allocation";
import type { BusyReport, RestartReport } from "./serviceRestart";

export function toApiError(value: unknown): ApiError {
  let candidate = value;
  if (typeof candidate === "string") {
    try { candidate = JSON.parse(candidate); } catch { candidate = null; }
  }
  if (candidate && typeof candidate === "object" && "code" in candidate && "message" in candidate
    && typeof candidate.code === "string" && typeof candidate.message === "string") {
    return {
      code: /^[A-Z0-9_]{1,64}$/.test(candidate.code) ? candidate.code : "REQUEST_FAILED",
      message: candidate.message
        .replace(/(?:Bearer\s+\S+|(?:sk-|ghp_|xox[baprs]-)[A-Za-z0-9_-]+)/gi, t("api.redacted"))
        .replace(/((?:access[_-]?token|refresh[_-]?token|api[_-]?key|cookie|authorization)\s*[=:]\s*)[^\s,;]+/gi, `$1${t("api.redacted")}`)
        .split(/\n\s*at\s/)[0].slice(0, 700),
      retryable: "retryable" in candidate && candidate.retryable === true,
    };
  }
  return { code: "REQUEST_FAILED", message: t("api.requestFailed"), retryable: true };
}

export async function native<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!isTauri()) {
    throw { code: "DESKTOP_REQUIRED", message: t("api.desktopRequired"), retryable: false } satisfies ApiError;
  }
  try { return await invoke<T>(command, args); } catch (error) { throw toApiError(error); }
}

export const rpc = <T,>(method: string, params: Record<string, unknown> = {}) => native<T>("rpc", { method, params });
/// `purpose: "profile"`이면 대화상자 제목이 공식 CLI 프로필 폴더 선택으로 바뀐다. 생략하면 AI 작업 폴더 선택이다.
export const chooseDirectory = (purpose?: "profile") => native<string | null>("choose_directory", { purpose });
export const hostConnections = () => native<HostConnections>("host_connections");
export const launchSession = (intent: LaunchIntent) => native<{ opened: boolean }>("launch_session", { intent });
export interface SettingsPreview {
  tool: string;
  source: string;
  digest: string;
  canImport: boolean;
  changes: { key: string; value: unknown }[];
  omitted: string[];
  warnings: string[];
}
export const settingsPreview = (tool: string) => native<SettingsPreview>("settings_preview", { tool });
/// 앱이 공식 로그인을 직접 연다. 응답은 작업 상태일 뿐이고, 성공은 `succeeded`(계정 확인 뒤)로만 알 수 있다.
const loginStatus = (raw: unknown): LoginStatus => {
  const status = parseLoginStatus(raw);
  if (!status) throw { code: "REQUEST_FAILED", message: t("api.requestFailed"), retryable: true } satisfies ApiError;
  return status;
};
export const startProviderLogin = async (request: LoginRequest) => loginStatus(await native<unknown>("start_provider_login", startArgs(request)));
export const providerLoginStatus = async (id: string) => loginStatus(await native<unknown>("provider_login_status", { id }));
export const cancelProviderLogin = async (id: string) => loginStatus(await native<unknown>("cancel_provider_login", { id }));
/// 아직 끝나지 않은 로그인 작업. 창을 다시 열었을 때 이어 붙인다.
export const listProviderLogins = async () => (await native<unknown[]>("list_provider_logins")).flatMap(raw => parseLoginStatus(raw) ?? []);
/// macOS는 입력줄에 `claude`/`codex`만 적힌 Terminal을 연다(실행은 사용자가 Enter를 칠 때). 채울 수 없는 환경은 `{ opened: false, prefilled: false }`이고 아무것도 열지 않는다.
export const openPrefilledTerminal = (tool: "claude" | "codex") => native<{ opened: boolean; prefilled: boolean }>("open_prefilled_terminal", { tool });
export const stopService = () => native<string>("stop_service");
export const exportDiagnostics = (range: { from?: number; to?: number } = {}) => native<{ saved: boolean; cancelled: boolean }>("export_diagnostics", range);
export interface OmpBrokerStatus {
  supported: boolean;
  connected: boolean;
  configPath: string;
  tokenPath: string;
  url: string;
  managedBlock: boolean;
  sourceDigest: string;
  supervised: boolean;
  accountCount?: number;
  providers: string[];
}
export const ompBrokerAction = (action: "status" | "connect" | "disconnect") => native<OmpBrokerStatus>("omp_broker_action", { action });
export interface BridgeGateway { provider: string; email: string; port: number; running: boolean }
export interface BridgeSession { session: string; provider: string; email: string; model: string; cwd: string | null; lastUsedAt: number; requests: number }
export interface OmpBridgeState {
  enabled: boolean;
  listening: boolean;
  port: number;
  error: string | null;
  gateways: BridgeGateway[];
  sessions: BridgeSession[];
  blocks: { provider: string; email: string; scope: string | null; until: number; reason: string; quota: boolean }[];
}
export interface OmpBridgeStatus {
  connected: boolean;
  extensionInstalled: boolean;
  extensionPath: string;
  url: string;
  bridge: OmpBridgeState | null;
}
export const ompBridgeAction = (action: "status" | "connect" | "disconnect") => native<OmpBridgeStatus>("omp_bridge_action", { action });
export interface OmpModelCheck { modelFallback: boolean; unknownSources: string[] }
export const ompModelCheck = () => native<OmpModelCheck>("omp_bridge_action", { action: "check-models" });
/// 기기 허브. 상태(`hub.status`)와 허브가 내주는 계정 목록(`hub.accounts`)은 서비스 RPC이고, 가입·탈퇴·페어링은 네이티브가 `aam`/`aam-hub`를 돌린다.
/// 초대 문자열은 서비스 토큰을 담고 있어 `hubJoin`에서만 네이티브로 보내며(명령 인자가 아니라 표준 입력으로 전달된다), 어디에도 저장하거나 기록하지 않는다.
export interface HubAccount { accountKey: string; provider: string; email: string; auth: "ok" | "unknown" | "failing"; enabled: boolean; local: boolean; running: boolean }
/// `failover`: 허브 우선·로컬 대체 상태. `ask`면 허브가 2분 넘게 닿지 않아 "로컬로 전환할까요?"를 물을 때다. 예전 서비스에는 없다.
export type HubFailover = "none" | "ask" | "declined" | "local";
/// `apiAccounts`: 허브가 이 기기에 중계해 주는 API 키 수. 예전 서비스에는 없다.
export interface HubStatus { role: "none" | "device"; host: boolean; url: string | null; deviceId: string | null; joinedAt: number | null; state: "ok" | "unreachable" | "access-denied" | "unauthorized" | "pending" | "inactive"; checkedAt: number | null; failingSince: number | null; accounts: HubAccount[]; apiAccounts?: number; failover?: HubFailover }
export const hubStatus = () => rpc<HubStatus>("hub.status");
/// 허브 장애 팝업의 답. `useLocal: true`면 이 기기 로그인으로 전환, `false`면 허브를 기다린다(로컬 사용 중이면 허브로 돌아간다).
export const answerHubFailover = (useLocal: boolean) => rpc<HubStatus>("hub.failover", { useLocal });
export const setHubAccountEnabled = (accountKey: string, enabled: boolean) => rpc<HubStatus>("hub.setAccountEnabled", { accountKey, enabled });
/// 이 기기가 허브일 때 다른 기기에 내주는 계정.
export interface HubSharedAccount { id: string; provider: string; identityKey: string; accountKey: string; email: string; auth: "ok" | "unknown" | "failing" }
/// `apiAccounts`: 허브가 요청을 대신 보내 줄 수 있는 API 키(키 값은 없다). 예전 서비스에는 없다.
export interface HubSharedApiAccount { id: string; provider: string; accountKey: string }
export interface HubShared { nativePort: number; accounts: HubSharedAccount[]; apiAccounts?: HubSharedApiAccount[] }
export const hubShared = () => rpc<HubShared>("hub.accounts");
export interface HubDevice { id: string; name: string; createdAt: number; lastSeenAt: number | null; revoked: boolean }
export interface HubHostInfo { url: string; devices: HubDevice[] }
export interface HubInvite { invite: string; expiresAt: number }
export const hubJoin = (invite: string, name?: string | null) => native<null>("hub_join", { invite, name: name ?? null });
export const hubLeave = () => native<null>("hub_leave");
export const hubHostInfo = () => native<HubHostInfo>("hub_host_info");
export const hubPair = () => native<HubInvite>("hub_pair");
export const hubRevoke = (deviceId: string) => native<null>("hub_revoke", { deviceId });
/// 승인 코드로 새 기기 붙이기. 요청하는 새 PC는 `hubRequestStart`(`aam hub request --json` 자식 프로세스)로 코드를 받고 `hubRequestStatus`를 조회한다.
/// 승인하는 쪽은 붙어 있는 기기면 서비스 RPC(`hubApprovals`·`hubApprove`), 허브 기기면 `aam-hub` CLI(`hubHostApprovals`·`hubHostApprove`)다. 목록에는 코드가 없다.
export interface HubRequestStart { requestId: string; code: string; expiresAt: number }
export interface HubRequestStatus { state: "pending" | "joined" | "failed"; deviceId?: string; error?: ApiError }
export interface HubClaim { name: string; createdAt: number; expiresAt: number }
export interface HubApproved { name: string }
export const hubRequestStart = (url: string, name?: string | null) => native<HubRequestStart>("hub_request_start", { url, name: name ?? null });
export const hubRequestStatus = (requestId: string) => native<HubRequestStatus>("hub_request_status", { requestId });
export const hubRequestCancel = (requestId: string) => native<null>("hub_request_cancel", { requestId });
export const hubApprovals = () => rpc<{ claims: HubClaim[] }>("hub.approvals");
export const hubApprove = (code: string) => rpc<HubApproved>("hub.approve", { code });
export const hubHostApprovals = () => native<{ claims: HubClaim[] }>("hub_host_approvals");
/// 이 기기가 허브일 때 "허브 + 모든 기기" 토큰 합계(`aam-hub usage --json`). 같은 응답은 기기 사이에서도 한 번만 센다.
export const hubUsage = async (range: UsageRange): Promise<HubUsageSummary> => parseHubUsageSummary(await native<unknown>("hub_usage", { sinceMs: range.sinceMs, untilMs: range.untilMs }));
export const hubHostApprove = (code: string) => native<HubApproved>("hub_host_approve", { code });
/// bridge.log에서 모은 (공급자, 모델, 계정)별 요청 시계열. `series`·`total`은 대화 요청, `auxiliary`는 judge 같은 보조 요청 수다. `series`는 오래된 구간부터 5분 단위다.
export interface UsageBucket { provider: string; model: string; account: string; series: number[]; total: number; auxiliary: number; sessions: string[] }
export interface BridgeUsage { binMinutes: number; from: number; to: number; buckets: UsageBucket[] }
export const bridgeUsage = (windowMinutes: number) => native<BridgeUsage>("bridge_usage", { windowMinutes });
export const contactAuthor = () => native<{ opened: boolean }>("contact_author", {});
export interface AppInfo { version: string; protocolVersion: number; integrationVersion: number; identifier: string; platform: string; home: string; contact: boolean }
export const appInfo = () => native<AppInfo>("app_info");
export const deactivatePlan = () => native<string>("deactivate_plan");
export const refreshIntegrations = () => native<string>("refresh_integrations");
export const getLanguage = () => native<{ choice: "system" | "en" | "ko" | "id"; resolved: "en" | "ko" | "id" }>("get_language");
export const setLanguage = (choice: "system" | "en" | "ko" | "id") => native<{ choice: string; resolved: "en" | "ko" | "id" }>("set_language", { choice });
export const getTrayThreshold = () => native<number>("get_tray_threshold");
export const setTrayThreshold = (value: number) => native<number>("set_tray_threshold", { value });
export const getExpiringNotify = () => native<boolean>("get_expiring_notify");
export const setExpiringNotify = (value: boolean) => native<boolean>("set_expiring_notify", { value });
/// 한도 회복 알림을 켜 둔 계정 ID. 같은 계정 묶음의 어느 구성원 ID든 올 수 있다.
export const getRecoveryWatches = () => native<string[]>("get_recovery_watches");
/// 켜기는 OS 알림 권한이 있어야 성공한다. 끄기는 같은 묶음 전체를 해제한다. 둘 다 갱신된 전체 ID 목록을 돌려준다.
export const setRecoveryWatch = (accountId: string, enabled: boolean) => native<string[]>("set_recovery_watch", { accountId, enabled });
export const setPrivacy = (masked: boolean) => native<void>("set_privacy", { masked });
export interface SetupNotice {
  step: string; tool: string | null; code: string; message: string; params?: Record<string, string>;
}
export interface SetupStatus {
  service: boolean; shell: boolean; configured: boolean; ready: boolean; ompDetected: boolean; ompSupported: boolean;
  /// 어느 도구든 지금 계정을 받을 수 있다. `ready`(명령 연결 확인)와 별개이며, 값은 서비스의 배정 판단에서 온다.
  allocatable: boolean;
  /// 첫 조회가 끝나지 않았거나 조회 중이라 배정 판단이 바뀔 수 있다.
  scanPending: boolean;
  tools: { tool: string; account: boolean; connected: boolean; verified: boolean | null; verificationError: string | null; allocation: ToolAllocation }[];
  notices?: SetupNotice[];
  /// 실행 중인 서비스가 앱과 버전이 다르거나 알 수 없다. 이 기능 이전 서비스는 필드가 없을 수 있다.
  serviceVersionMismatch?: boolean;
  omp?: { broker: boolean; bridge: boolean; observer: boolean; error: string | null; futureLaunchesOnly: boolean };
}
/// 이 기능 이전 CLI는 배정 필드가 없다. 없으면 '읽지 못함'이며 배정 가능으로 보지 않는다.
export function parseSetupStatus(raw: SetupStatus): SetupStatus {
  const tools = (raw.tools ?? []).map(tool => ({ ...tool, allocation: parseAllocation((tool as { allocation?: unknown }).allocation) }));
  return { ...raw, tools, allocatable: tools.some(tool => tool.allocation.state === "allocatable"), scanPending: raw.scanPending === true };
}
export const setupStatus = async () => parseSetupStatus(await native<SetupStatus>("setup_status"));
export const setupCheck = async () => parseSetupStatus(await native<SetupStatus>("setup_install", { check: true, withOmp: false }));
export const setupInstall = async (withOmp = false) => parseSetupStatus(await native<SetupStatus>("setup_install", { check: false, withOmp }));
export const openHomepage = () => native<{ opened: boolean }>("open_homepage");
/// 고정된 Claude 공식 사용량 페이지를 연다. 웹뷰가 주소를 정하지 않는다.
export const openClaudeUsage = () => native<{ opened: boolean }>("open_claude_usage");
/// 계정에 묶인 Claude 웹 연결. 앱이 격리된 웹 창을 열어 로그인하게 하고, 쿠키·토큰은 화면에 오지 않는다. 응답은 연결 상태일 뿐 성공한 조회가 아니다.
export const connectResetWeb = async (accountId: string) => parseResetWebStatus(await native<unknown>("connect_reset_web", { accountId }));
/// 이 계정에 묶인 격리 프로필로 Claude 공식 페이지를 연다(수동 사용용). 연결이 없으면 열리지 않는다.
export const openResetWeb = (accountId: string) => native<{ opened: boolean }>("open_reset_web", { accountId });
/// 이 계정의 웹 프로필만 지우고 연결을 끊는다. 이후에야 OAuth 조회로 돌아간다.
export const disconnectResetWeb = async (accountId: string) => parseResetWebStatus(await native<unknown>("disconnect_reset_web", { accountId }));
export const getAutostart = () => native<boolean>("get_autostart");
export const setAutostart = (enabled: boolean) => native<boolean>("set_autostart", { enabled });
export const quitApp = (mode: "keep" | "deactivate") => native<string>("quit_app", { mode });
export interface UpdateOffer { version: string; notes: string }
export interface UpdateStatus { enabled: boolean; available: UpdateOffer | null; error: string | null }
export const updatesStatus = (force = false) => native<UpdateStatus>("updates_status", { force });
export const installUpdate = () => native<void>("install_update");
export const restartAfterUpdate = () => native<void>("restart_after_update");
export interface ServiceVersionReport { appVersion: string; serviceVersion: string | null; state: "current" | "older" | "newer" | "unknown"; registrationStale: boolean; mismatch: boolean }
/// 앱과 실행 중인 서비스의 버전 비교(읽기 전용). 서비스가 응답하지 않으면 오류.
export const serviceVersionStatus = () => native<ServiceVersionReport>("service_version_status");
export type { BusyReport, OmpBusy, RestartReport, RestartStatus, ToolBusy } from "./serviceRestart";
/// 서비스를 다시 시작하면 끊길 작업의 개수(관리 CLI 대화·omp 응답). 읽기 전용이다. 계정·경로·프롬프트는 없다.
export const serviceBusyPreview = () => native<BusyReport>("service_busy_preview");
/// 사용자가 눌렀을 때만 부른다. `force`는 화면이 끊길 작업 목록을 보여 주고 사용자가 확인한 뒤에만 참이다.
/// `force`가 거짓이고 끊길 작업이 있으면 아무것도 바꾸지 않고 `status: "busy"`로 그 작업을 돌려준다.
export const serviceRestart = (force: boolean) => native<RestartReport>("service_restart", { force });
/// PC에 남은 omp·Claude CLI·Codex 사용 기록의 토큰·API 환산 비용. 네이티브가 색인한 기록을 기간으로 조회하며, 읽는 중이면 `scanning`이 true인 부분 결과를 준다.
export const localUsage = async (range: UsageRange): Promise<LocalUsageReport> => parseLocalUsageReport(await native<unknown>("local_usage", { sinceMs: range.sinceMs, untilMs: range.untilMs }));

export function assertOpened(result: { opened: boolean }): void {
  if (!result.opened) throw { code: "TERMINAL_NOT_OPENED", message: t("api.terminalNotOpened"), retryable: true } satisfies ApiError;
}
export function assertWebOpened(result: { opened: boolean }): void {
  if (!result.opened) throw { code: "RESET_WEB_NOT_OPENED", message: t("error.code.RESET_WEB_NOT_OPENED"), retryable: true } satisfies ApiError;
}
