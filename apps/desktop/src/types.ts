/// 계정 저장소의 provider 값. 화면의 공급자 보드는 이 순서로 그린다.
export const PROVIDER_ORDER = ["anthropic", "openai", "google", "xai", "other"];

export interface QuotaBucket {
  id: string;
  label: string;
  model: string | null;
  usedPercent: number | null;
  resetsAt: number | null;
  observedAt: number;
  source: string;
  status: string;
}

/// API 키 계정이 속한 공급자. `account.provider`와 같은 값(anthropic = Claude Console, openai = OpenAI Platform)이다.
export type ApiKeyProvider = "anthropic" | "openai";

/// API 키의 이번 달(UTC 달력월) 추정 사용액 원장. 두 공급자가 같은 모양이다.
export interface ApiCreditState { periodStart: number; usedUsd: number; unmeteredRequests: number; updatedAt: number }

export interface Account {
  id: string;
  provider: string;
  tool: string;
  label: string;
  email: string | null;
  organization: string | null;
  plan: string | null;
  profilePath: string | null;
  binaryPath: string | null;
  identityKey: string | null;
  authStatus: string;
  verification: string;
  canLaunch: boolean;
  ompCredentialPins?: { provider: string; hash: string }[];
  reason: string | null;
  enabled: boolean;
  maxConcurrency: number;
  buckets: QuotaBucket[];
  lastCheckedAt: number;
  /// Codex 크레딧 관측. 있으면 공급자가 명시한 값이다.
  credits?: { available: boolean; unlimited: boolean; balance: string | null; ordinaryUsageAllowed?: boolean | null; observedAt: number } | null;
  /// Claude 추가 사용량 관측(USD). 켜져 있을 때만 있다.
  extraUsage?: { enabled: boolean; usedUsd: number; limitUsd: number | null; observedAt: number } | null;
  /// API 키 계정(`tool === "api"`)의 이번 달 추정 사용액(USD). 키 값은 담지 않는다. 구독 계정에는 없다.
  apiCredit?: ApiCreditState | null;
}

export interface ToolStatus {
  id: string;
  name: string;
  provider: string;
  binaryPath: string | null;
  version: string | null;
  installed: boolean;
  isolation: string;
  reason: string | null;
  /// 마지막으로 확인한 최신 버전. 확인하지 못했거나 이전 서비스면 없다.
  latestVersion?: string | null;
  /// 설치된 버전이 `latestVersion`보다 낮다. 모르면 false다.
  outdated?: boolean;
}

export interface ProjectRoute {
  path: string;
  scope: "directory" | "repository";
  tool: string;
  mode: "pinned" | "automatic" | "unmanaged";
  accountId: string | null;
  model: string | null;
}

export interface HostConnections {
  shimDirectory: string;
  shims: { tool: string; path: string; installed: boolean }[];
  hosts: {
    id: string;
    name: string;
    installed: boolean;
    status: "configured" | "setup-required" | "unsupported" | "unavailable";
    /// 첫 줄이 상태 요약, 나머지는 펼쳐 보는 안내. 문장은 화면 사전(`hosts.note.<key>`)이 표시 언어로 만든다.
    notes: { key: string; params?: Record<string, string> }[];
    commands: { tool: string; command: string; setting: string }[];
  }[];
}

export type AllocationMode = "smart" | "priority" | "expiry-balanced";

/// 사용자가 확인했다고 입력한 API 크레딧 풀. 풀 = 같은 Console 조직 잔액을 나눠 쓰는 API 키 묶음(`accountIds`)과 그 금액·기간이다. 키 하나는 풀 하나에만 속한다.
/// `budgetUsd`는 저장 시점에 남아 있다고 확인한 금액이고, 사용액은 `confirmedAt`부터 센다. 같은 `id`로 다시 저장하면 사용액이 이어진다.
/// `expirySource`가 없으면(이전 입력) 사용자가 정확한 만료일을 직접 입력한 것(`exact`)이다. `billing-estimate`는 구독 결제일에서 추정한 만료이고 `billingEstimate`가 그 근거다.
export interface ApiCreditGrantPolicy {
  id: string;
  accountIds: string[];
  budgetUsd: number;
  startsAt: number;
  expiresAt: number;
  confirmedAt: number;
  source: "manual";
  expirySource?: ExpirySource;
  billingEstimate?: { accountId: string; nextBillingAt: number } | null;
}

export type ExpirySource = "exact" | "billing-estimate";
export type BillingCycle = "monthly" | "annual";
/// 사용자가 직접 입력한 구독 결제 주기. Anthropic에서 읽은 값이 아니다. 저장해도 크레딧 입력의 만료·사용액은 바뀌지 않는다.
export interface ApiCreditBillingPolicy {
  accountId: string;
  cycle: BillingCycle;
  nextBillingAt: number;
  updatedAt: number;
}
/// 서비스가 계산한 결제일 기반 추정. 월 결제이고 결제일이 미래일 때만 `estimatedExpiresAt`이 있다.
export type EstimateBlock = "ANNUAL" | "DATE_PASSED" | "ACCOUNT_INVALID";
export interface ApiCreditBillingStatus {
  accountId: string;
  cycle: BillingCycle;
  nextBillingAt: number;
  estimatedExpiresAt: number | null;
  estimateBlockedBy: EstimateBlock | null;
}

export type ApiCreditGrantState = "upcoming" | "active" | "exhausted" | "expired";
export type ProactiveBlock = "OPT_IN_OFF" | "MODE" | "NO_KEY" | "GRANT_NONE" | "GRANT_PENDING" | "GRANT_EXPIRED" | "GRANT_EXHAUSTED" | "GRANT_UNMETERED" | "MONTHLY_LIMIT" | "AHEAD_OF_PACE";

/// API 크레딧 추정 잔액. 사람이 Console에서 확인해 넣은 금액에서 Ojak이 센 사용액만 뺀 값이며 실시간 확정 잔액이 아니다.
/// 서비스가 계산하고 앱·트레이가 같은 값을 보여 준다. `usd`가 null이면 금액을 말하지 않는다(사용량 미확인·입력 없음).
export interface CreditEstimate { usd: number | null; confirmedAt: number | null }
export interface ApiCreditProviderEstimate { provider: ApiKeyProvider; estimate: CreditEstimate }

/// 모델 경로가 가리키는 한도 하나. `window`는 서비스가 라벨에서 가른 종류다.
export interface RouteLimit { remainingPercent: number; model: string | null; window: "weekly" | "five-hour" | "other"; label: string; resetsAt: number | null }
/// 최근 쓴 모델 하나가 새 대화에서 갈 경로. 서비스가 브릿지 배정과 같은 규칙으로 계산했다.
/// `subscription`: 구독 계정이 받음 · `paid`: Codex 크레딧·Claude 추가 사용량 · `api-credit`: API 키 · `none`: 쓸 수 있는 경로 없음.
export interface ModelRoute {
  provider: string;
  model: string;
  path: "subscription" | "paid" | "api-credit" | "none";
  usable: number;
  total: number;
  roomiest: RouteLimit | null;
  tightest: RouteLimit | null;
  blockedBy: RouteLimit | null;
  nextResetAt: number | null;
  lastUsedAt: number;
}

/// 서비스가 매 스냅샷마다 계산한 API 크레딧 풀 상태(`policy.apiCreditGrants`와 같은 순서·같은 id). 사용액은 Ojak 추정치이며 Console 잔액이 아니다.
export interface ApiCreditGrantStatus {
  id: string;
  accountIds: string[];
  /// 이 풀의 추정 잔액. 이전 서비스는 없어 "잔액 확인 필요"로 본다.
  estimate?: CreditEstimate;
  source: "manual";
  state: ApiCreditGrantState;
  budgetUsd: number;
  usedUsd: number;
  remainingUsd: number;
  startsAt: number;
  expiresAt: number;
  unmeteredRequests: number;
  /// true면 일부 요청의 사용액을 읽지 못했다. 미리 쓰기는 막힌다.
  unmetered: boolean;
  perDayUsd: number | null;
  /// 풀에 쓸 수 있는 키가 있지만 모두 각자의 월 상한(키당)에 닿았다. 키 하나만 닿은 것으로는 켜지지 않는다.
  monthlyLimitReached: boolean;
  proactive: { allowed: boolean; blockedBy: ProactiveBlock | null };
  expirySource?: ExpirySource;
  billingEstimate?: { accountId: string; nextBillingAt: number } | null;
  /// 추정 만료의 근거가 된 결제일이 지금 저장된 결제 정보와 다르다. 입력값은 바뀌지 않았다.
  estimateDrift?: boolean;
}

export interface Policy {
  revision: number;
  automatic: boolean;
  allocationMode?: AllocationMode;
  autoTakeover?: boolean;
  accountPriority?: string[];
  /// 공급자별 수동 배정 계정 ID. 없는 공급자는 자동 배정이다.
  providerPins: Record<string, string>;
  projectAllowlist: Record<string, string[]>;
  projectRoutes: ProjectRoute[];
  safetyReservePercent: number;
  staleAfterSeconds: number;
  /// 곧 리셋될 남은 한도가 있는 계정을 스마트 배정에서 먼저 쓴다.
  expiringBoost?: boolean;
  /// 리셋까지 이 시간 이내인 주간 한도만 본다.
  expiringWindowHours?: number;
  /// 안전 여유량을 뺀 남은 한도가 이 % 이상일 때만 알린다.
  expiringMinPercent?: number;
  /// 구독 한도를 다 쓴 Codex 계정에서 크레딧(과금될 수 있음)을 쓰도록 배정한다. 기본 꺼짐.
  useCreditsAfterLimit?: boolean;
  /// 구독 한도를 다 쓴 Claude 계정에서 추가 사용량(API 요금)을 쓰도록 배정한다. 기본 꺼짐.
  useExtraUsageAfterLimit?: boolean;
  /// Claude API 전환 허용. omp는 요청 모델 한도 소진 또는 활성 구독 없음, `claude -p`는 기존 공용 한도 소진 조건이다. 기본 꺼짐.
  useApiCreditAfterLimit?: boolean;
  /// Claude API 키 **하나당** 월(UTC 달력월) 추정 사용액 상한(USD). 키마다 따로 적용하며 합계에 걸리지 않는다. Ojak의 보조 장치이며 실제 청구 상한이 아니다. 기본 200.
  apiCreditMonthlyLimitUsd?: number;
  /// 모든 Codex 구독 계정이 한도를 다 쓴 뒤 등록한 OpenAI API 키로 omp·비대화형 `codex exec`/`codex review` 요청을 보낸다. 실제 요금이 청구된다. Claude 설정과 별개이며 기본 꺼짐.
  useOpenaiApiAfterLimit?: boolean;
  /// OpenAI API 월(UTC 달력월) 추정 사용액 상한(USD). Ojak의 보조 장치이며 OpenAI가 강제하는 상한이 아니다. 기본 50, 1~100000.
  openaiApiMonthlyLimitUsd?: number;
  /// Codex 크레딧 병행: 한도를 다 썼지만 크레딧이 남은 Codex 계정을 한도가 남은 구독 계정과 함께 새 omp 대화에 쓴다. `useCreditsAfterLimit`도 켜져 있어야 한다. 기본 꺼짐.
  codexCreditsParallel?: boolean;
  /// OpenAI API 병행: OpenAI API 키를 Codex 구독 계정과 함께 새 omp 대화에 쓴다. `useOpenaiApiAfterLimit`도 켜져 있어야 하고 월 상한은 그대로다. 기본 꺼짐.
  codexApiParallel?: boolean;
  /// Codex 초기화권 자동 사용. 이 기기의 공식 Codex 로그인에만 적용하며 허브 한 곳에서만 켠다. 기본 꺼짐.
  codexAutoReset?: boolean;
  /// `expiry-balanced` 모드에서 곧 사라질 API 크레딧을 새 omp 세션에 미리 쓰도록 허용한다. 기본 꺼짐. `useApiCreditAfterLimit`도 켜져 있어야 한다.
  balanceApiCredit?: boolean;
  /// 사용자가 직접 확인해 입력한 API 크레딧 풀 목록(풀마다 같은 Console 조직 잔액을 쓰는 키 묶음 + 금액·기간). Console 잔액을 읽은 값이 아니다. 없으면 빈 목록이다.
  apiCreditGrants?: ApiCreditGrantPolicy[];
  /// 사용자가 직접 입력한 구독 계정별 결제 주기·다음 결제일(계정당 최대 하나). 월 결제일은 만료 추정에 미리 채울 수만 있고 그 자체가 만료는 아니다. 없으면 빈 목록이다.
  apiCreditBillings?: ApiCreditBillingPolicy[];
}

export interface ProcessIdentity {
  pid: number;
  startedAt: string;
  bootId: string;
}

export interface Session {
  id: string;
  requestId: string;
  accountId: string;
  tool: string;
  model: string;
  cwd: string;
  state: string;
  verification: string;
  startedAt: number;
  updatedAt: number;
  process: ProcessIdentity | null;
  supervisor: ProcessIdentity | null;
  spawnAttemptId: string | null;
  generation: string;
  exitCode: number | null;
  reason: string | null;
  nativeSessionId: string | null;
  parentSessionId?: string | null;
  backgroundProcesses?: ProcessIdentity[] | null;
}

export interface ObservedAttribution {
  sessionId: string;
  role: string;
  provider: string;
  model: string | null;
  accountId: string | null;
  verification: string;
  recordedAt: number;
  stopReason: string | null;
  source: string;
  route?: "bridge" | "direct" | "unknown" | null;
  reason: string | null;
}

export interface ObservedSession {
  id: string;
  tool: string;
  process: ProcessIdentity;
  parentProcess: ProcessIdentity | null;
  host: "orca" | "terminal" | "unknown";
  cwd: string | null;
  model: string | null;
  accountId: string | null;
  verification: string;
  reason: string | null;
  attributions?: ObservedAttribution[];
  nativeSessionId?: string | null;
}

export interface Notice {
  id: string;
  level: string;
  title: string;
  message: string;
}

export interface Takeover {
  tool: string;
  nativeSessionId: string;
  accountId: string;
  cwd: string | null;
  adoptedAt: number;
  source: "manual" | "automatic";
  evidence: string;
}

export interface Snapshot {
  version: number;
  generatedAt: number;
  serviceStartedAt: number;
  accounts: Account[];
  tools: ToolStatus[];
  sessions: Session[];
  observedSessions?: ObservedSession[];
  policy: Policy;
  notices: Notice[];
  refreshing: boolean;
  lastRefreshAt: number | null;
  takeovers?: Takeover[];
  quotaSummaries?: AccountQuotaSummary[];
  /// 연결을 해제한 Claude API 키가 이번 달(UTC 달력월)에 쓴 추정 사용액 원장. 월 상한 합계에 더해 보여 준다. 없으면 0.
  apiCreditRemoved?: ApiCreditState | null;
  /// 연결을 해제한 OpenAI API 키의 이번 달 추정 사용액 원장. OpenAI 월 상한 합계에만 더한다. 없으면 0.
  openaiApiRemoved?: ApiCreditState | null;
  /// 직접 입력한 API 크레딧 풀별 상태(`policy.apiCreditGrants`와 같은 순서). 서비스가 계산하며, 이 필드가 없는 이전 서비스는 모르는 것으로 본다.
  apiCreditGrants?: ApiCreditGrantStatus[];
  /// 구독 계정별 결제일 기반 만료 추정(`policy.apiCreditBillings`와 같은 순서).
  apiCreditBillings?: ApiCreditBillingStatus[];
  /// API 키가 등록된 공급자별 추정 잔액. 앱·트레이가 이 값만 보여 준다. 이전 서비스는 없다.
  apiCreditEstimates?: ApiCreditProviderEstimate[];
  /// 최근 15분에 쓴 모델별 경로. 이전 서비스는 없다.
  modelRoutes?: ModelRoute[];
  /// 서비스 실행 파일의 버전. 이 필드가 없는 이전 서비스는 알 수 없음으로 본다.
  serviceVersion?: string;
}

export interface AccountQuotaSummary {
  accountIds: string[];
  kind: "available" | "partial" | "reserve" | "resting" | "excluded" | "login" | "unknown" | "credits" | "extra" | "api-credit";
  until: number | null;
  models: string[];
  label: string | null;
  rate: boolean;
  /// 곧 리셋되는데 많이 남은 긴 주기 한도. 리셋 전에 쓰면 아낄 수 있다.
  expiring?: ExpiringQuota | null;
  /// Codex 크레딧(ChatGPT 크레딧 단위, 금액 아님). 신선한 관측이 명시한 경우에만 있다. `active`는 지금 구독 한도 대신 크레딧으로 배정되는 상태.
  credits?: { active: boolean; unlimited: boolean; balance: string | null } | null;
  /// Claude 추가 사용량(USD, API 요금). 신선한 관측에서 켜져 있을 때만 있다. `limitReached`면 쓸 수 없다.
  extraUsage?: { active: boolean; usedUsd: number; limitUsd: number | null; limitReached: boolean } | null;
  /// API 키(`tool === "api"`) 묶음. 금액은 Ojak 추정치(USD)다. `active`는 지금 새 요청이 이 키로 배정되는 상태. `provider`가 없으면 Claude(anthropic)다.
  /// Claude: `usedUsd`는 이 묶음 키의 사용액, `limitUsd`는 키당 상한, `limitReached`는 묶음의 쓸 수 있는 키가 모두 각자의 상한에 닿은 상태다. OpenAI: 같은 공급자 모든 키 합계 기준이다.
  apiCredit?: { active: boolean; usedUsd: number; limitUsd: number; limitReached: boolean; unmetered: boolean; provider?: ApiKeyProvider } | null;
}

export interface ExpiringQuota {
  label: string;
  resetsAt: number;
  usablePercent: number;
  perHour: number;
}

export interface LaunchIntent {
  tool: string;
  model: string;
  cwd: string;
  accountId: string | null;
  parentSessionId: string | null;
  resumeSessionId: string | null;
  nonInteractive?: boolean;
}

export interface Candidate {
  accountId: string;
  eligible: boolean;
  score: number | null;
  reasons: string[];
}

export interface Decision {
  selectedAccountId: string | null;
  candidates: Candidate[];
  policyRevision: number;
}

export interface ApiError {
  code: string;
  message: string;
  retryable: boolean;
}
