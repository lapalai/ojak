import { t } from "./i18n.ts";
import { usdUsed } from "./limits.ts";
import type { CreditEstimate } from "./types.ts";

const two = (value: number) => String(value).padStart(2, "0");

/// 확인 시각 표기: 로컬 시간대의 `MM/DD HH:MM`. 트레이 메뉴(`tray_usage.rs`)와 같은 모양이다.
export function confirmedStamp(at: number): string {
  const date = new Date(at);
  return `${two(date.getMonth() + 1)}/${two(date.getDate())} ${two(date.getHours())}:${two(date.getMinutes())}`;
}

/// API 크레딧 잔액을 보이는 유일한 방법. 서비스가 계산한 추정치(`snapshot.apiCreditEstimates`·풀의 `estimate`)만 받고 여기서 다시 계산하지 않는다.
/// 사람이 Console에서 확인해 넣은 금액에서 Ojak이 센 사용액만 뺀 값이라 확정 잔액처럼 보이면 안 된다.
/// 금액이나 확인 시각을 모르면(사용량 미확인 요청·입력 없음·이전 서비스) 금액을 말하지 않고 `잔액 확인 필요`다.
export function creditEstimateText(estimate: CreditEstimate | null | undefined): string {
  if (!estimate || estimate.usd === null || !Number.isFinite(estimate.usd) || estimate.confirmedAt === null || !Number.isFinite(estimate.confirmedAt)) return t("credit.needsCheck");
  return t("credit.estimate", { amount: usdUsed(estimate.usd), time: confirmedStamp(estimate.confirmedAt) });
}
