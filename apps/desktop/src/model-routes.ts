import type { ModelRoute } from "./types.ts";

/// 모델 전용 한도(`fable`·`opus`…)가 이 요청 모델에 걸리는지. 서비스(`aam_protocol::bucket_scope`)와 같은 규칙이다.
export function limitCoversModel(limited: string, model: string): boolean {
  const id = model.includes("/") ? model.slice(model.indexOf("/") + 1) : model;
  if (limited === id) return true;
  const bare = id.startsWith("claude-") ? id.slice("claude-".length) : id;
  return ["fable", "opus", "sonnet", "haiku"].includes(limited) && bare.startsWith(`${limited}-`);
}

/// 소진된 한도 아래에 적을 "지금 어떻게 동작하는지". 서비스가 계산한 `modelRoutes`에 그 모델이 있을 때만 말한다(최근 쓰지 않는 모델은 모른다).
export type RouteNote =
  | { kind: "apiCredit" | "paid" | "none"; model: string }
  | { kind: "others"; model: string; count: number };

/// `limited` 모델의 한도가 소진된 계정에 대한 안내. 그 모델을 최근 쓰지 않았거나 구독이 받을 수 있는 계정이 이 계정뿐인 경우(경로가 구독인데 받는 계정이 없음)는 null이다.
export function routeNote(limited: string, routes: readonly ModelRoute[] | undefined, provider: (upstream: string) => string, accountProvider: string): RouteNote | null {
  const route = (routes ?? []).find(item => provider(item.provider) === accountProvider && limitCoversModel(limited, item.model));
  if (!route) return null;
  if (route.path === "api-credit") return { kind: "apiCredit", model: limited };
  if (route.path === "paid" || route.path === "none") return { kind: route.path, model: limited };
  return route.usable > 0 ? { kind: "others", model: limited, count: route.usable } : null;
}

/// 모델 하나가 다른 경로(API 크레딧·크레딧·추가 사용량)로 계속 처리되고 있는지. 이때 구독 한도 0%는 막힘이 아니다.
export function divertedModel(limited: string, routes: readonly ModelRoute[] | undefined, provider: (upstream: string) => string, accountProvider: string): boolean {
  const note = routeNote(limited, routes, provider, accountProvider);
  return note?.kind === "apiCredit" || note?.kind === "paid";
}
