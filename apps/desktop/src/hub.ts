import type { HubAccount, HubStatus } from "./api.ts";
import type { MessageKey } from "./i18n.ts";

/// 기기 허브 화면이 쓰는 순수 계산. 서비스가 알려 준 `hub.status`를 배지 톤·배너·탭 숫자로 바꾸고, 초대 문자열을 화면용으로 가린다.

export type HubTone = "good" | "warning" | "bad" | "neutral";
export type HubState = HubStatus["state"];
export type HubBannerKind = "unreachable" | "access-denied" | "unauthorized" | "inactive";

/// 허브 머리의 상태 배지. 받아 둔 연결을 유지하는 상태(닿지 않음·출입 토큰 거절)는 주황, 허브가 이 기기를 지운 상태만 빨강이다.
export function hubBadge(state: HubState): { key: MessageKey; tone: HubTone } {
  switch (state) {
    case "ok": return { key: "hub.state.ok", tone: "good" };
    case "unreachable": return { key: "hub.state.unreachable", tone: "warning" };
    case "access-denied": return { key: "hub.state.accessDenied", tone: "warning" };
    case "unauthorized": return { key: "hub.state.unauthorized", tone: "bad" };
    case "inactive": return { key: "hub.state.inactive", tone: "neutral" };
    case "pending": return { key: "hub.state.pending", tone: "neutral" };
  }
}

/// 상태 배너. 정상(`ok`)과 아직 조회 전(`pending`)에는 배너가 없다.
export function hubBanner(state: HubState): HubBannerKind | null {
  return state === "unreachable" || state === "access-denied" || state === "unauthorized" || state === "inactive" ? state : null;
}

/// 이 기기에 로그인이 없어 허브 것을 받아 쓰는 계정. 이 기기가 허브에 붙어 있을 때만 있다.
export function remoteHubAccounts(status: Pick<HubStatus, "role" | "accounts"> | null): HubAccount[] {
  return status?.role === "device" ? status.accounts.filter(account => !account.local) : [];
}

/// 허브 계정 한 줄의 상태 꼬리표. 허브가 이 기기를 지웠으면(받아 둔 계정을 내렸으므로) 로그인 상태와 상관없이 빨강이다.
export function hubAccountView(account: Pick<HubAccount, "auth" | "enabled">, state: HubState): { key: MessageKey; tone: HubTone } {
  if (state === "unauthorized") return { key: "accounts.hub.disconnected", tone: "bad" };
  if (account.auth === "failing") return { key: "usage.hub.loginRequired", tone: "warning" };
  if (!account.enabled) return { key: "allocation.excluded", tone: "neutral" };
  return { key: "account.ready", tone: "good" };
}

/// 탭 이름 옆 숫자. 허브에 붙어 있지 않으면 숫자를 붙이지 않는다.
export function hubTabCount(status: Pick<HubStatus, "role" | "accounts"> | null): number | null {
  return status?.role === "device" ? remoteHubAccounts(status).length : null;
}

/// 허브 탭의 주황 점. 붙어 있는 허브가 문제를 알렸거나, 허브가 내주는 계정에 로그인이 끊긴 것이 있을 때다.
/// `inactive`(omp 연결을 꺼 둠)는 사용자가 정한 상태라 점을 켜지 않는다.
export function hubNeedsAttention(status: Pick<HubStatus, "role" | "state" | "accounts"> | null, sharedFailing: number): boolean {
  if (!status) return false;
  if (sharedFailing > 0) return true;
  if (status.role !== "device") return false;
  return status.state === "unreachable" || status.state === "access-denied" || status.state === "unauthorized" || remoteHubAccounts(status).some(account => account.auth === "failing");
}

/// 허브 주소의 호스트 이름. 읽을 수 없으면 빈 문자열이다.
export function hubHost(url: string | null | undefined): string {
  if (!url) return "";
  try { return new URL(url).host; } catch { return ""; }
}

/// 서비스 공급자 값(`anthropic`·`openai-codex`)에 맞는 도구. 모르는 공급자는 null이다.
export function hubProviderTool(provider: string): "claude" | "codex" | null {
  return provider === "anthropic" ? "claude" : provider === "openai-codex" ? "codex" : null;
}

const MASK_CODE = "•••••-•••••";
const MASK_ID = "••••••••";
const MASK_SECRET = "••••••••••••••••";
const HOST_ONLY = /^https?:\/\/[A-Za-z0-9.-]+(?::\d{1,5})?$/;

/// 초대 문자열(`ojak-hub-1,<주소>,<코드>,<Client ID>,<Client Secret>`)을 화면용으로 가린다.
/// 주소만 보이고 코드·Client ID·Client Secret은 길이와 상관없이 같은 점으로 바꾼다. 가려진 길이로 값을 짐작할 수 없다.
/// 형식이 맞지 않거나 주소 칸이 주소 모양이 아니면 원문의 어떤 글자도 내보내지 않고 전부 점으로 덮는다.
export function maskInvite(invite: string): string {
  const parts = invite.trim().split(",");
  if (parts.length !== 5 || parts[0] !== "ojak-hub-1" || !HOST_ONLY.test(parts[1])) return `ojak-hub-1,${MASK_CODE},${MASK_ID},${MASK_SECRET}`;
  return `ojak-hub-1,${parts[1]},${MASK_CODE},${MASK_ID},${MASK_SECRET}`;
}

/// 초대 문자열의 남은 시간. 만료 시각이 지났으면 `expired`다.
export function inviteRemaining(expiresAt: number, now: number): { expired: boolean; minutes: number; seconds: number } {
  const left = Math.max(0, Math.ceil((expiresAt - now) / 1000));
  return { expired: left === 0, minutes: Math.floor(left / 60), seconds: left % 60 };
}

const APPROVAL_CODE_LENGTH = 6;
const HOSTNAME = /^(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)*$/;

/// 허브 주소 입력을 `https://호스트[:포트]`로 바꾼다. `https://`를 빼도 받고, 앞뒤 공백·끝 슬래시·경로는 버린다.
/// 평문 `http://`는 이 기기 자신(localhost·127.0.0.1)만 허용한다. 주소 모양이 아니면 null이다. 비밀이 아닌 주소만 다룬다.
export function normalizeHubUrl(input: string): string | null {
  const text = input.trim();
  if (!text || /\s/.test(text)) return null;
  const match = /^(?:(https?):\/\/)?([^/?#]*)(?:[/?#].*)?$/i.exec(text);
  if (!match) return null;
  const scheme = (match[1] ?? "https").toLowerCase();
  const authority = match[2];
  const hostPort = /^([^:]+)(?::(\d{1,5}))?$/.exec(authority);
  if (!hostPort || !HOSTNAME.test(hostPort[1])) return null;
  const host = hostPort[1].toLowerCase();
  const port = hostPort[2];
  if (port !== undefined && (Number(port) < 1 || Number(port) > 65535)) return null;
  if (scheme === "http" && host !== "localhost" && host !== "127.0.0.1") return null;
  return `${scheme}://${host}${port !== undefined ? `:${Number(port)}` : ""}`;
}

/// 승인 코드 입력을 숫자 6자리까지로 줄인다. 붙여 넣은 공백·하이픈·그 밖의 글자는 버린다.
export function normalizeApprovalCode(input: string): string {
  return input.replace(/\D/g, "").slice(0, APPROVAL_CODE_LENGTH);
}

/// 승인 코드를 3자리씩 띄워 보인다(`123456` → `123 456`). 입력 도중의 짧은 값은 있는 만큼만 띄운다.
export function formatApprovalCode(code: string): string {
  return code.length > 3 ? `${code.slice(0, 3)} ${code.slice(3)}` : code;
}

/// 승인 코드가 6자리를 모두 채웠는지.
export function isApprovalCodeComplete(code: string): boolean {
  return /^\d{6}$/.test(code);
}
