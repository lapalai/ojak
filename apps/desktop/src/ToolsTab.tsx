import { useEffect, useState } from "react";
import type { ReactNode } from "react";
import { ChevronDown, ChevronRight, RefreshCw } from "lucide-react";
import { ompBridgeAction, ompBrokerAction, ompModelCheck, toApiError } from "./api";
import type { OmpBridgeStatus, OmpBrokerStatus, OmpModelCheck } from "./api";
import { ActionFeedback, Badge, Busy } from "./components";
import { ProviderLoginDialog, loginProviderNames } from "./LoginDialog";
import type { LoginProvider, LoginRequest } from "./login";
import { absoluteTime, canonicalProvider, privacyText, providerNames, toolNames, useAction } from "./state";
import { bridgeProviderOrder, ompSummary } from "./connections";
import type { ToolId } from "./connections";
import type { Account, ApiError, HostConnections, ToolStatus } from "./types";
import { hostNote, t } from "./i18n";

/// `crates/service/src/bridge.rs` ALIASES와 같은 표. 하나를 바꾸면 같이 바꾼다.
const ojakLoginId: Record<string, string> = {
  anthropic: "ojak-claude",
  "openai-codex": "ojak-codex",
  "google-antigravity": "ojak-antigravity",
  "xai-oauth": "ojak-grok",
  zai: "ojak-zai",
};
function providerStatus(upstream: string, providers: string[], gateways: { provider: string; running: boolean }[]): string {
  const name = providerNames[canonicalProvider(upstream)];
  const running = gateways.some(gateway => gateway.provider === upstream && gateway.running);
  if (running && providers.includes(ojakLoginId[upstream])) return t("omp.provider.loggedIn", { name });
  const hasAccount = providers.includes(upstream) || running;
  return hasAccount ? t("omp.provider.syncing", { name }) : t("omp.provider.noAccount", { name, upstream });
}

/// 설치된 CLI가 확인된 최신 버전보다 낮을 때의 안내. 오래된 버전에는 공급자가 새 모델을 숨길 수 있다.
/// Ojak은 업데이트하지 않고 공식 명령만 알려 준다. 최신 버전을 확인하지 못했으면 아무것도 보이지 않는다.
function OutdatedNotice({ tool }: { tool: ToolStatus | undefined }) {
  if (!tool?.outdated || !tool.latestVersion) return null;
  const command = tool.id === "claude" ? "claude update" : tool.id === "codex" ? "npm install -g @openai/codex@latest" : "omp update";
  return <p className="gate-reason" role="status">{t("tool.outdated", { name: toolNames[tool.id] ?? tool.name, installed: tool.version ?? "", latest: tool.latestVersion })} <code>{command}</code></p>;
}

/// omp broker·bridge 상태. 탭의 주황 점과 omp 줄이 같은 값을 쓰도록 연결 화면이 한 번만 읽는다.
export function useOmpState() {
  const [broker, setBroker] = useState<OmpBrokerStatus | null>(null);
  const [bridge, setBridge] = useState<OmpBridgeStatus | null>(null);
  const [error, setError] = useState<ApiError | null>(null);
  const refresh = async () => {
    const [nextBroker, nextBridge] = await Promise.all([ompBrokerAction("status"), ompBridgeAction("status")]);
    setBroker(nextBroker); setBridge(nextBridge); setError(null);
  };
  useEffect(() => {
    let active = true;
    void refresh().catch(failure => { if (active) setError(toApiError(failure)); });
    return () => { active = false; };
  }, []);
  return { broker, bridge, error, refresh };
}
export type OmpState = ReturnType<typeof useOmpState>;

function OmpBody({ masked, accounts, online, onReload, tool, omp }: { masked: boolean; accounts: Account[]; online: boolean; onReload: () => Promise<void>; tool: ToolStatus | undefined; omp: OmpState }) {
  const [login, setLogin] = useState<LoginRequest | null>(null);
  const action = useAction();
  const modelAction = useAction();
  const [modelCheck, setModelCheck] = useState<OmpModelCheck | null>(null);
  const { broker, bridge, error: statusError, refresh } = omp;
  const checkModels = () => {
    setModelCheck(null);
    void modelAction.run(async () => { setModelCheck(await ompModelCheck()); });
  };
  const { availableProviders, storeReady, loginReady, gateways, running, ojakLogins, connected } = ompSummary(broker, bridge, accounts);
  const counts = bridgeProviderOrder.map(provider => [providerNames[canonicalProvider(provider)], gateways.filter(gateway => gateway.provider === provider).length] as const).filter(([, count]) => count > 0);
  const connect = () => {
    void action.run(async () => {
      if (!storeReady) await ompBrokerAction("connect");
      await ompBridgeAction("connect");
      await refresh();
    }, () => t("omp.connected"));
  };
  const resync = () => {
    void action.run(async () => {
      if (!storeReady) await ompBrokerAction("connect");
      await ompBridgeAction("connect");
      await refresh();
    }, () => t("omp.resynced"));
  };
  const disconnect = () => {
    void action.run(async () => { await ompBridgeAction("disconnect"); await refresh(); }, () => t("omp.disconnected"));
  };
  return <>
    <OutdatedNotice tool={tool} />
    <div className="steps">
      <div className="step"><div className="t"><Badge tone={storeReady ? "good" : "neutral"}>{storeReady ? t("step.done") : t("step.required")}</Badge>{t("omp.store")}</div><p>{storeReady ? t("omp.store.ready") : broker?.connected ? t("omp.store.noAccounts") : t("omp.store.notConnected")}</p></div>
      <div className="step"><div className="t"><Badge tone={loginReady ? "good" : "neutral"}>{loginReady ? t("step.done") : t("step.required")}</Badge>{t("omp.login")}</div><p>{loginReady ? <>{t("omp.login.readyBefore")}<code>/model</code>{t("omp.login.readyAfter")}{ojakLogins > 0 ? t("omp.login.count", { count: ojakLogins }) : t("omp.login.none")}</> : t("omp.login.notReady")}</p>{loginReady && broker && <ul className="field-help">{bridgeProviderOrder.map(upstream => <li key={upstream}>{providerStatus(upstream, availableProviders, gateways)}</li>)}</ul>}</div>
      <div className="step"><div className="t"><Badge tone={running > 0 ? "good" : "neutral"}>{running > 0 ? t("step.done") : t("step.waiting")}</Badge>{t("omp.gateways", { count: gateways.length })}</div><p>{gateways.length ? <>{counts.map(([name, count]) => `${name} ${count}`).join(", ")}. {running === gateways.length ? t("omp.gateways.allRunning") : t("omp.gateways.stopped", { count: gateways.length - running })}</> : t("omp.gateways.pending")}</p></div>
    </div>
    {bridge?.bridge?.error && <p className="gate-reason" role="alert">{privacyText(bridge.bridge.error, masked)}</p>}
    {bridge?.bridge?.blocks.length ? <p className="gate-reason">{t("omp.blocked", { list: bridge.bridge.blocks.map(block => t("omp.blockEntry", { who: masked ? t("privacy.accountHidden") : block.email, scope: block.scope ? ` ${block.scope}` : "", reason: block.reason, until: absoluteTime(block.until) })).join(", ") })}</p> : null}
    <div className="row-actions"><span className="hint">{t("omp.hint")}</span><button type="button" className="button" disabled={action.pending} onClick={() => { void action.run(refresh, () => t("omp.refreshed")); }}><RefreshCw size={13} />{t("omp.recheck")}</button>{connected || (storeReady && loginReady) ? <><button type="button" className="button" disabled={action.pending} onClick={resync}>{t("omp.resync")}</button><button type="button" className="button" disabled={action.pending} onClick={disconnect}>{t("common.disconnect")}</button></> : <button type="button" className="button primary" disabled={action.pending || broker === null} onClick={connect}>{action.pending ? <Busy label={t("common.connecting")} /> : t("common.connect")}</button>}</div>
    <div className="row-actions"><span className="hint">{t("omp.login.official")}</span>{(["xai-oauth", "google-antigravity"] as LoginProvider[]).map(provider => <button key={provider} type="button" className="button" disabled={!online || action.pending} onClick={() => setLogin({ provider })}>{t("omp.login.signIn", { provider: loginProviderNames[provider] })}</button>)}</div>
    <div className="row-actions"><span className="hint">{t("omp.models.hint")}</span><button type="button" className="button" disabled={modelAction.pending} onClick={checkModels}>{modelAction.pending ? <Busy /> : <RefreshCw size={13} />}{t("omp.models.check")}</button></div>
    {modelCheck && <div role="status" className="conn-pad">
      <p className={modelCheck.unknownSources.length ? "gate-reason" : "field-help"}>{t(modelCheck.unknownSources.length ? "omp.models.unknown" : "omp.models.valid")}</p>
      {modelCheck.unknownSources.length > 0 && <><ul className="field-help">{modelCheck.unknownSources.map(source => <li key={source}><code>{privacyText(source, masked)}</code></li>)}</ul><p className="field-help">{t(modelCheck.modelFallback ? "omp.models.enabled" : "omp.models.disabled")} {t("omp.models.fix")}</p></>}
    </div>}
    <ActionFeedback error={modelAction.error} message={null} />
    <ActionFeedback error={action.error || statusError} message={action.message} />
    {login && <ProviderLoginDialog request={login} accounts={accounts} online={online} onReload={onReload} onClose={() => setLogin(null)} />}
  </>;
}

function ToolLine({ id, name, summary, badge, problem, expanded, onToggle, children }: { id: string; name: string; summary: ReactNode; badge: ReactNode; problem: boolean; expanded: boolean; onToggle: () => void; children: ReactNode }) {
  return <section className="conn-tool">
    <button type="button" className="conn-tool-head" aria-expanded={expanded} aria-controls={`${id}-body`} onClick={onToggle}>
      <b>{name}</b><span className="grow">{summary}</span>{problem && <span className="conn-alert" aria-hidden="true" />}{badge}{expanded ? <ChevronDown size={14} aria-hidden="true" /> : <ChevronRight size={14} aria-hidden="true" />}
    </button>
    {expanded && <div id={`${id}-body`} className="conn-tool-body">{children}</div>}
  </section>;
}

function hostStatusLabel(host: HostConnections["hosts"][number]): string {
  return host.status === "configured" ? t("hosts.status.configured") : host.status === "setup-required" ? t("hosts.status.setupRequired") : host.status === "unsupported" ? t("hosts.status.unsupported") : host.installed ? t("hosts.status.unavailable") : t("tool.notInstalled");
}

/// 앱에서 쓰기. 설치된 앱만 줄로 보이고, 설치되지 않은 앱은 맨 아래 한 줄로 모은다. 명령 복사 줄은 설정이 필요한 앱 아래에만 있다.
function HostsPanel({ connections, loadError, masked, online, onIntegration, onRefresh }: { connections: HostConnections | null; loadError: ApiError | null; masked: boolean; online: boolean; onIntegration: (action: "install" | "uninstall") => void; onRefresh: () => void }) {
  const copy = useAction();
  const installed = connections?.shims.filter(shim => shim.installed).length ?? 0;
  const present = connections?.hosts.filter(host => host.installed) ?? [];
  const missing = connections?.hosts.filter(host => !host.installed) ?? [];
  return <div className="panel">
    {present.map(host => {
      const [summary, ...more] = host.notes.map(hostNote).filter(Boolean).map(text => privacyText(text, masked));
      return <div key={host.id} className="conn-host">
        <div className="conn-line"><b>{host.name}</b><span className="grow conn-wrap">{summary}</span><Badge tone={host.status === "configured" ? "good" : host.status === "setup-required" ? "warning" : "neutral"}>{hostStatusLabel(host)}</Badge></div>
        {more.length > 0 && <details className="host-more conn-pad"><summary>{t("hosts.more")}</summary><ul>{more.map((text, index) => <li key={index}>{text}</li>)}</ul></details>}
        {host.status === "setup-required" && host.commands.map((command, index) => <div className="command-reference" key={`${host.id}:${index}`}><span className="muted">{toolNames[command.tool] || command.tool}</span><code>{masked ? t("privacy.pathHidden") : command.command}</code><button type="button" className="button" disabled={copy.pending} onClick={() => { void copy.run(async () => {
          try { await navigator.clipboard.writeText(command.command); } catch { throw { code: "CLIPBOARD_FAILED", message: t("hosts.clipboardFailed"), retryable: true } satisfies ApiError; }
        }, () => t("hosts.copied", { host: host.name, tool: toolNames[command.tool] || command.tool })); }}>{t("common.copy")}</button></div>)}
      </div>;
    })}
    {connections && present.length === 0 && <div className="empty">{t("hosts.noneInstalled")}</div>}
    {missing.length > 0 && <div className="conn-note">{t("hosts.notInstalledList", { names: missing.map(host => host.name).join(" · ") })}</div>}
    <div className="row-actions"><span className="hint">{connections ? <>{t("hosts.hintBefore")}<code>{masked ? t("privacy.pathHidden") : connections.shimDirectory}</code>{t("hosts.hintAfter")}</> : t("hosts.hintLoading")}</span><button type="button" className="button" onClick={onRefresh}><RefreshCw size={13} />{t("common.recheck")}</button><button type="button" className="button" disabled={!online} onClick={() => onIntegration("install")}>{t("hosts.install")}</button><button type="button" className="button" disabled={!online || !installed} onClick={() => onIntegration("uninstall")}>{t("hosts.uninstall")}</button></div>
    <ActionFeedback error={copy.error || loadError} message={copy.message} />
  </div>;
}

/// 연결 → 도구와 앱. omp·Claude Code·Codex는 정상이면 접힌 한 줄이고 손볼 것이 있는 줄만 처음부터 펼쳐진다.
export function ToolsTab({ tools, problems, shims, omp, accounts, masked, online, onReload, connections, loadError, onIntegration, onRefreshHosts }: {
  tools: Record<ToolId, ToolStatus | undefined>; problems: Record<ToolId, boolean>; shims: Record<"claude" | "codex", boolean | null>;
  omp: OmpState; accounts: Account[]; masked: boolean; online: boolean; onReload: () => Promise<void>;
  connections: HostConnections | null; loadError: ApiError | null; onIntegration: (action: "install" | "uninstall") => void; onRefreshHosts: () => void;
}) {
  const [opened, setOpened] = useState<Partial<Record<ToolId, boolean>>>({});
  const expanded = (id: ToolId) => opened[id] ?? problems[id];
  const toggle = (id: ToolId) => setOpened(current => ({ ...current, [id]: !(current[id] ?? problems[id]) }));
  const summary = ompSummary(omp.broker, omp.bridge, accounts);
  const ompBadge = <Badge tone={summary.connected ? "good" : summary.partial ? "warning" : "neutral"}>{summary.connected ? t("status.connected") : summary.partial ? t("status.partial") : !summary.known && !omp.error ? t("common.checking") : t("status.disconnected")}</Badge>;
  const ompSummaryText = summary.connected ? <>{t("omp.gateways", { count: summary.gateways.length })} · {t("omp.login.readyBefore")}<code>/model</code></> : summary.loginReady || summary.storeReady ? t("omp.hint") : t("omp.login.notReady");
  const cliLine = (id: "claude" | "codex") => {
    const status = tools[id];
    const shim = shims[id];
    const installedTool = status?.installed;
    const badge = !installedTool ? <Badge>{t("tool.notInstalled")}</Badge>
      : shim === null ? <Badge>{t("common.checking")}</Badge>
      : shim ? <Badge tone="good">{t("status.connected")}</Badge> : <Badge tone="warning">{t("hosts.noShims")}</Badge>;
    const line = shim ? <>{t("tool.shimInstalledBefore")}<code>{id}</code>{t("tool.shimInstalledAfter")}</>
      : shim === false ? <>{t("tool.shimMissingBefore")}<code>{id}</code>{t("tool.shimMissingAfter")}</>
      : installedTool ? t("tool.version", { version: status?.version || t("common.unknown") }) : t("tool.installFirst");
    return <ToolLine key={id} id={`tool-${id}`} name={toolNames[id]} summary={line} badge={badge} problem={problems[id]} expanded={expanded(id)} onToggle={() => toggle(id)}>
      <OutdatedNotice tool={status} />
      <div className="row-actions"><span className="hint">{installedTool ? t("tool.version", { version: status?.version || t("common.unknown") }) : t("tool.installFirst")}</span></div>
      {status?.reason && <p className="gate-reason">{privacyText(status.reason, masked)}</p>}
    </ToolLine>;
  };
  return <>
    <div className="conn-section"><h2>{t("tools.terminal")}</h2></div>
    <div className="panel">
      <ToolLine id="tool-omp" name="omp" summary={ompSummaryText} badge={ompBadge} problem={problems.omp} expanded={expanded("omp")} onToggle={() => toggle("omp")}>
        <OmpBody masked={masked} accounts={accounts} online={online} onReload={onReload} tool={tools.omp} omp={omp} />
      </ToolLine>
      {cliLine("claude")}
      {cliLine("codex")}
    </div>
    <div className="conn-section"><h2>{t("tools.apps")}</h2><span className="aside">{connections ? t("hosts.installedApps", { count: connections.hosts.filter(host => host.installed).length }) : loadError ? t("hosts.checkFailed") : t("common.checking")}</span></div>
    <HostsPanel connections={connections} loadError={loadError} masked={masked} online={online} onIntegration={onIntegration} onRefresh={onRefreshHosts} />
  </>;
}
