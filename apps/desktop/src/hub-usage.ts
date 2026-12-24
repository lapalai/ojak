/// 허브 기기가 보여 주는 "허브 + 모든 기기" 토큰 합계(네이티브 `hub_usage` ← `aam-hub usage --json`).
/// 화면·네이티브 호출과 무관한 순수 모듈이다(타입과 응답 검증). 호출은 api.ts의 `hubUsage`.
import { totals } from "./local-usage.ts";
import type { UsageTotals } from "./local-usage.ts";

export interface HubUsageDevice {
  /// 허브 자신은 "hub", 나머지는 허브가 준 기기 번호.
  id: string;
  name: string;
  /// 그 기기가 마지막으로 사용량을 올린 시각. 허브 자신이나 아직 올린 적 없는 기기는 null.
  lastSyncAt: number | null;
  records: number;
  /// 중복 제거 전, 그 기기 자기 기록의 합계.
  totals: UsageTotals;
}
export interface HubUsageSummary {
  /// 중복 제거 후 허브 + 모든 기기의 합계.
  totals: UsageTotals;
  devices: HubUsageDevice[];
  overlapRecords: number;
  coverageStart: number | null;
  coverageEnd: number | null;
  warnings: string[];
}

/// 화면 문구가 있는 경고 코드(`tokens.hub.warning.<코드>`). 여기 없는 코드는 일반 문구로 보인다. 순서가 화면 순서다.
export const HUB_KNOWN_WARNINGS = ["HUB_LOCAL_INDEX_MISSING", "DEVICE_STALE", "PARTIAL_DEDUPE"] as const;

function fail(path: string): never {
  throw { code: "HUB_OUTPUT_INVALID", message: `invalid hub usage: ${path}`, retryable: true };
}
function count(value: unknown, path: string): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) fail(path);
  return value;
}
function time(value: unknown, path: string): number | null {
  if (value === null) return null;
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) fail(path);
  return value;
}
function text(value: unknown, path: string): string {
  if (typeof value !== "string" || value.length === 0) fail(path);
  return value;
}
function grand(value: unknown, path: string): UsageTotals {
  if (typeof value !== "object" || value === null) fail(path);
  const source = value as UsageTotals;
  // 숫자 검증은 이 PC 사용량과 같은 규칙을 쓴다(어긋나면 `LOCAL_USAGE_INVALID`가 아니라 같은 모양의 허브 오류로 바꾼다).
  try { return totals(source, path); } catch { return fail(path); }
}

/// 네이티브 응답을 검증해 화면 타입으로 만든다. 숫자가 규칙에 어긋나면 던진다. 잘못된 숫자를 보여 주는 것보다 오류가 낫다.
export function parseHubUsageSummary(raw: unknown): HubUsageSummary {
  if (typeof raw !== "object" || raw === null) fail("summary");
  const summary = raw as HubUsageSummary;
  if (!Array.isArray(summary.devices)) fail("devices");
  if (!Array.isArray(summary.warnings)) fail("warnings");
  const seen = new Set<string>();
  return {
    totals: grand(summary.totals, "totals"),
    devices: summary.devices.map((item, index) => {
      const path = `devices[${index}]`;
      if (typeof item !== "object" || item === null) fail(path);
      const id = text(item.id, `${path}.id`);
      if (seen.has(id)) fail(`${path}.id`);
      seen.add(id);
      return { id, name: text(item.name, `${path}.name`), lastSyncAt: time(item.lastSyncAt, `${path}.lastSyncAt`), records: count(item.records, `${path}.records`), totals: grand(item.totals, `${path}.totals`) };
    }),
    overlapRecords: count(summary.overlapRecords, "overlapRecords"),
    coverageStart: time(summary.coverageStart, "coverageStart"),
    coverageEnd: time(summary.coverageEnd, "coverageEnd"),
    warnings: [...new Set(summary.warnings.filter((code): code is string => typeof code === "string" && /^[A-Z0-9_]{1,64}$/.test(code)))],
  };
}

/// 경고를 화면 순서로: 문구가 있는 코드는 고정 순서, 모르는 코드는 뒤에 붙인다.
export function orderedHubWarnings(warnings: string[]): { known: (typeof HUB_KNOWN_WARNINGS)[number][]; unknown: string[] } {
  const known = HUB_KNOWN_WARNINGS.filter(code => warnings.includes(code));
  return { known, unknown: warnings.filter(code => !(HUB_KNOWN_WARNINGS as readonly string[]).includes(code)) };
}

/// 표시 순서: 허브가 맨 위, 나머지는 토큰이 많은 순(같으면 이름순).
export function orderedHubDevices(devices: HubUsageDevice[]): HubUsageDevice[] {
  const rank = (device: HubUsageDevice) => (device.id === "hub" ? 0 : 1);
  return [...devices].sort((a, b) => rank(a) - rank(b) || b.totals.totalTokens - a.totals.totalTokens || a.name.localeCompare(b.name));
}
