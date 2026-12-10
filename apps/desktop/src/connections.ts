import type { HubAccount, OmpBridgeStatus, OmpBrokerStatus } from "./api.ts";
import { apiAccounts } from "./api-credit.ts";
import { hubProviderTool } from "./hub.ts";
import { intlLocale, t } from "./i18n.ts";
import type { Account, HostConnections, ToolStatus } from "./types.ts";

/// 연결 화면의 순수 계산. 탭 숫자·주황 점·계정 그룹·omp 요약처럼 여러 곳이 같은 값을 써야 하는 것만 모았다.

export type ConnectTab = "accounts" | "hub" | "tools" | "service";
export type ToolId = "omp" | "claude" | "codex";

/// 계정 탭의 한 그룹. Claude·Codex는 계정이 없어도 늘 있고, 허브가 내주는 그 밖의 공급자는 있을 때만 따로 생긴다.
export interface AccountGroup {
  id: string;
  /// 이 기기에 등록되는 도구면 도구 ID. 허브가 주는 그 밖의 공급자 그룹은 null.
  tool: "claude" | "codex" | null;
  provider: string;
  local: Account[];
  hub: HubAccount[];
}

export function accountGroups(accounts: readonly Account[], remote: readonly HubAccount[]): AccountGroup[] {
  const groups: AccountGroup[] = (["claude", "codex"] as const).map(tool => ({
    id: tool,
    tool,
    provider: tool === "claude" ? "anthropic" : "openai-codex",
    local: accounts.filter(account => account.tool === tool),
    hub: remote.filter(account => hubProviderTool(account.provider) === tool),
  }));
  for (const account of remote) {
    if (hubProviderTool(account.provider) !== null) continue;
    const group = groups.find(item => item.tool === null && item.provider === account.provider);
    if (group) group.hub.push(account);
    else groups.push({ id: account.provider, tool: null, provider: account.provider, local: [], hub: [account] });
  }
  return groups;
}

/// 허브 계정 한 줄의 이름. 가림 중이면 이메일 대신 순번을 쓴다.
export function hubAccountName(email: string, index: number, masked: boolean): string {
  return masked ? `${t("privacy.accountHidden")} #${index + 1}` : email;
}

const dateOnly = new Intl.DateTimeFormat(intlLocale, { year: "numeric", month: "short", day: "numeric" });

/// 기기 등록일처럼 날짜만 필요한 곳. 시각·시간대는 붙이지 않는다.
export function registeredDate(ms: number): string {
  return dateOnly.format(ms);
}

/// 계정 탭 이름 옆 숫자: 이 기기의 구독 계정 + 허브에서 받아 온 계정. API 키는 세지 않는다(키 관리 줄이 따로 센다).
export function accountTabCount(accounts: readonly Pick<Account, "tool">[], remote: readonly unknown[]): number {
  return accounts.filter(account => account.tool === "claude" || account.tool === "codex").length + remote.length;
}

/// "Claude 3 · Codex 1"처럼 0인 공급자를 뺀 한 줄. Claude·Codex 밖의 공급자는 `otherLabel`로 묶는다.
export function providerCountText(accounts: readonly { provider: string }[], otherLabel: (count: number) => string): string {
  const counts = { claude: 0, codex: 0, other: 0 };
  for (const account of accounts) {
    const tool = hubProviderTool(account.provider);
    if (tool === "claude") counts.claude += 1;
    else if (tool === "codex") counts.codex += 1;
    else counts.other += 1;
  }
  return [counts.claude > 0 ? `Claude ${counts.claude}` : "", counts.codex > 0 ? `Codex ${counts.codex}` : "", counts.other > 0 ? otherLabel(counts.other) : ""].filter(Boolean).join(" · ");
}

/// API 키 요약 줄의 공급자별 키 수. OpenAI 키는 Codex가 쓴다.
export function apiKeyCounts(accounts: readonly Account[]): { claude: number; codex: number } {
  return { claude: apiAccounts(accounts, "anthropic").length, codex: apiAccounts(accounts, "openai").length };
}

export const bridgeProviderOrder = ["anthropic", "openai-codex", "google-antigravity", "xai-oauth", "zai"];

/// omp 연결 상태를 한 번에 계산한다. 두 상태(broker·bridge)가 아직 없으면 `connected`는 null(모름)이다.
export function ompSummary(broker: OmpBrokerStatus | null, bridge: OmpBridgeStatus | null, accounts: readonly Account[]) {
  const nativeProviders = accounts.filter(account =>
    (account.tool === "claude" || account.tool === "codex") && account.enabled
    && account.authStatus === "authenticated" && account.identityKey && account.profilePath
  ).map(account => account.tool === "claude" ? "anthropic" : "openai-codex");
  const availableProviders = [...(broker?.providers ?? []), ...nativeProviders];
  const storeReady = Boolean(broker?.connected && bridgeProviderOrder.some(provider => availableProviders.includes(provider)));
  const loginReady = Boolean(bridge?.connected && bridge.extensionInstalled);
  const gateways = bridge?.bridge?.gateways ?? [];
  const running = gateways.filter(gateway => gateway.running).length;
  const ojakLogins = (broker?.providers ?? []).filter(provider => provider.startsWith("ojak-")).length;
  const connected = storeReady && loginReady && running > 0;
  const partial = Boolean(broker?.connected || bridge?.connected);
  return { availableProviders, storeReady, loginReady, gateways, running, ojakLogins, connected, partial, known: broker !== null && bridge !== null };
}

type ToolState = Pick<ToolStatus, "installed" | "outdated" | "latestVersion">;

/// 도구 하나에 손볼 것이 있다: 설치돼 있지 않거나, 확인된 최신 버전보다 낮다. 서비스가 도구를 알려 주지 않았으면(undefined) 판단하지 않는다.
function toolHasProblem(tool: ToolState | undefined): boolean {
  return tool !== undefined && (!tool.installed || Boolean(tool.outdated && tool.latestVersion));
}

/// 도구와 앱 탭의 줄마다 손볼 것이 있는지.
/// - omp: 연결이 안 됐거나(`ompConnected === false`, 아직 모르면 null), 설치돼 있지 않거나, 구버전이다.
/// - Claude Code·Codex: 설치돼 있지 않거나 구버전이거나, 터미널 연결 파일이 없다(`shims`가 false, 아직 모르면 null).
export function toolProblems(input: { tools: Record<ToolId, ToolState | undefined>; ompConnected: boolean | null; shims: Record<"claude" | "codex", boolean | null> }): Record<ToolId, boolean> {
  return {
    omp: input.ompConnected === false || toolHasProblem(input.tools.omp),
    claude: input.shims.claude === false || toolHasProblem(input.tools.claude),
    codex: input.shims.codex === false || toolHasProblem(input.tools.codex),
  };
}

/// 도구와 앱 탭의 주황 점: 도구 줄 중 하나에 손볼 것이 있거나, 설치된 앱 가운데 설정이 필요한 것이 있다.
export function toolsNeedAttention(problems: Record<ToolId, boolean>, connections: Pick<HostConnections, "hosts"> | null): boolean {
  return problems.omp || problems.claude || problems.codex || Boolean(connections?.hosts.some(host => host.installed && host.status === "setup-required"));
}
