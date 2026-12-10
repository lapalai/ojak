import { apiAccounts } from "./api-credit.ts";
import type { Account, Policy } from "./types.ts";

/// `account.remove` 결과에서 화면이 읽는 값.
export interface RemoveResult { id: string; removedRoutes: number; profileTrashed: boolean; ompLoginsRemoved: number; apiKeysLeft?: number; lastSubscription?: boolean }

/// 구독 계정을 연결 해제하기 전에 확인 창에 더 보여 줄 경고.
export interface RemoveWarnings {
  /// 마지막 켜진 구독 계정이면 남는 같은 공급자 API 키 수. 아니면 0.
  apiKeysLeft: number;
  /// 이 계정에 입력한 결제일이 함께 지워지는지.
  billingDate: boolean;
}

/// 마지막 켜진 구독 계정(같은 도구)을 지우는데 같은 공급자의 API 키가 남아 있으면 그 수를 돌려준다.
/// API 전환이 켜져 있으면 이후 요청이 그 키로 청구되므로 미리 알린다. Claude는 anthropic, Codex는 openai 키만 센다.
export function removeWarnings(account: Pick<Account, "id" | "tool">, accounts: readonly (Pick<Account, "id" | "tool" | "enabled"> & { provider?: string })[], policy: Pick<Policy, "apiCreditBillings">): RemoveWarnings {
  const billingDate = (policy.apiCreditBillings ?? []).some(billing => billing.accountId === account.id);
  if (account.tool !== "claude" && account.tool !== "codex") return { apiKeysLeft: 0, billingDate };
  const otherEnabled = accounts.some(other => other.id !== account.id && other.tool === account.tool && other.enabled);
  if (otherEnabled) return { apiKeysLeft: 0, billingDate };
  return { apiKeysLeft: apiAccounts(accounts, account.tool === "codex" ? "openai" : "anthropic").length, billingDate };
}

/// omp 로그인도 끄라고 했는데 하나도 끄지 못했는지. 성공으로 보여 주면 안 된다.
export function ompLoginNotRemoved(requested: boolean, result: Pick<RemoveResult, "ompLoginsRemoved">): boolean {
  return requested && result.ompLoginsRemoved === 0;
}
