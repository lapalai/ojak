import { useCallback, useEffect, useRef, useState } from "react";
import { ArrowUpRight, Cable, Download, RefreshCw, Server } from "lucide-react";
import { exportDiagnostics, hostConnections, hubShared, hubStatus, stopService, toApiError } from "./api";
import type { HubShared, HubStatus } from "./api";
import { Badge, Busy, ActionFeedback, ErrorMessage, Modal } from "./components";
import { absoluteTime, occupiedStates, privacyText, relativeTime, useAction, useWindowVisible } from "./state";
import type { ApiError, HostConnections, Snapshot } from "./types";
import { AccountsTab } from "./AccountsTab";
import { HubTab } from "./HubPanel";
import { ToolsTab, useOmpState } from "./ToolsTab";
import { accountTabCount, ompSummary, toolProblems, toolsNeedAttention } from "./connections";
import type { ConnectTab } from "./connections";
import { hubNeedsAttention, hubTabCount, remoteHubAccounts } from "./hub";
import { t } from "./i18n";

/// 선택한 탭은 화면을 벗어났다 돌아와도 유지한다(메뉴를 바꾸면 이 화면이 새로 그려진다).
let selectedTab: ConnectTab = "accounts";

/// 허브 상태·허브 기기 목록을 읽는 주기. 화면이 보이는 동안만 돈다.
const HUB_POLL_MS = 10_000;

const TABS: { id: ConnectTab; label: string }[] = [
  { id: "accounts", label: t("connect.tab.accounts") },
  { id: "hub", label: t("connect.tab.hub") },
  { id: "tools", label: t("connect.tab.tools") },
  { id: "service", label: t("connect.tab.service") },
];

export function ConnectionsView({ snapshot, masked, online, refreshing, onRefresh, onReload, onAdd, onService, onIntegration }: {
  snapshot: Snapshot; masked: boolean; online: boolean; refreshing: boolean; onRefresh: () => void; onReload: () => Promise<void>; onAdd: (tool?: string) => void; onService: () => void; onIntegration: (action: "install" | "uninstall") => void;
}) {
  const [tab, setTabState] = useState<ConnectTab>(selectedTab);
  const setTab = (next: ConnectTab) => { selectedTab = next; setTabState(next); };
  const [confirmStop, setConfirmStop] = useState(false);
  const [exportCancelled, setExportCancelled] = useState(false);
  const [connections, setConnections] = useState<HostConnections | null>(null);
  const [loadError, setLoadError] = useState<ApiError | null>(null);
  const [hub, setHub] = useState<HubStatus | null>(null);
  const [hubError, setHubError] = useState<ApiError | null>(null);
  const [shared, setShared] = useState<HubShared | null>(null);
  const [sharedError, setSharedError] = useState<ApiError | null>(null);
  const omp = useOmpState();
  const stop = useAction();
  const diagnostics = useAction();
  const visible = useWindowVisible();
  const occupied = snapshot.sessions.filter(session => occupiedStates[session.state]).length;
  const loadHosts = () => { void hostConnections().then(result => { setConnections(result); setLoadError(null); }).catch(error => setLoadError(toApiError(error))); };
  useEffect(loadHosts, []);

  // 허브 상태. 늦게 도착한 옛 응답이 새 응답을 덮지 않게 순번을 센다. 예전 서비스라 읽지 못하면 허브 탭만 안내를 보이고 다른 탭은 그대로다.
  const alive = useRef(true);
  const hubSeq = useRef(0);
  useEffect(() => { alive.current = true; return () => { alive.current = false; }; }, []);
  const refreshHub = useCallback(async (): Promise<void> => {
    const seq = ++hubSeq.current;
    try {
      const status = await hubStatus();
      if (!alive.current || seq !== hubSeq.current) return;
      setHub(status); setHubError(null);
      if (status.host) {
        try { const next = await hubShared(); if (alive.current && seq === hubSeq.current) { setShared(next); setSharedError(null); } }
        catch (error) { if (alive.current && seq === hubSeq.current) { setShared(null); setSharedError(toApiError(error)); } }
      } else { setShared(null); setSharedError(null); }
    } catch (error) {
      if (!alive.current || seq !== hubSeq.current) return;
      setHub(null); setHubError(toApiError(error)); setShared(null); setSharedError(null);
    }
  }, []);
  useEffect(() => {
    if (!visible || !online) return;
    void refreshHub();
    const timer = window.setInterval(() => { void refreshHub(); }, HUB_POLL_MS);
    return () => window.clearInterval(timer);
  }, [visible, online, refreshHub]);

  const shim = (tool: string) => connections ? connections.shims.some(item => item.tool === tool && item.installed) : null;
  const toolOf = (id: string) => snapshot.tools.find(item => item.id === id);
  const ompState = ompSummary(omp.broker, omp.bridge, snapshot.accounts);
  const shims = { claude: shim("claude"), codex: shim("codex") };
  const toolsById = { omp: toolOf("omp"), claude: toolOf("claude"), codex: toolOf("codex") };
  const problems = toolProblems({ tools: toolsById, ompConnected: ompState.known ? ompState.connected : null, shims });
  const toolsAlert = toolsNeedAttention(problems, connections);
  const sharedFailing = shared?.accounts.filter(account => account.auth === "failing").length ?? 0;
  const hubAlert = hubNeedsAttention(hub, sharedFailing);
  const counts: Partial<Record<ConnectTab, number | null>> = { accounts: accountTabCount(snapshot.accounts, remoteHubAccounts(hub)), hub: hubTabCount(hub) };
  const alerts: Partial<Record<ConnectTab, boolean>> = { hub: hubAlert, tools: toolsAlert };
  const stopConfirmed = async () => {
    if (await stop.run(stopService, result => result)) {
      setConfirmStop(false);
      await onReload();
    }
  };
  const saveDiagnostics = () => {
    setExportCancelled(false);
    void diagnostics.run(async () => {
      const result = await exportDiagnostics();
      if (result.cancelled && !result.saved) { setExportCancelled(true); return result; }
      if (!result.saved || result.cancelled) throw { code: "EXPORT_NOT_SAVED", message: t("diagnostics.notSaved"), retryable: true } satisfies ApiError;
      return result;
    }, result => result.saved ? t("diagnostics.saved") : undefined);
  };
  return <section className="view" aria-labelledby="connect-title">
    <div className="top"><div><h1 id="connect-title">{t("nav.connect")}</h1><div className="sub">{t("connect.subtitle")}</div></div>{tab === "accounts" && <button type="button" className="button primary" onClick={() => onAdd()}>{t("tool.addAccount")}</button>}</div>
    <div className="segmented conn-tabs" role="group" aria-label={t("connect.tabs.aria")}>
      {TABS.map(item => <button key={item.id} type="button" aria-pressed={tab === item.id} onClick={() => setTab(item.id)}>
        {item.label}{typeof counts[item.id] === "number" && <small>{counts[item.id]}</small>}{alerts[item.id] && <span className="conn-alert" role="img" aria-label={t("connect.tab.attention")} />}
      </button>)}
    </div>
    {tab === "accounts" && <AccountsTab snapshot={snapshot} masked={masked} online={online} hub={hub} onHubStatus={setHub} onReload={onReload} onAdd={onAdd} />}
    {tab === "hub" && <HubTab hub={hub} hubError={hubError} shared={shared} sharedError={sharedError} online={online} masked={masked} onRefresh={refreshHub} onShowAccounts={() => setTab("accounts")} onShowTools={() => setTab("tools")} />}
    {tab === "tools" && <ToolsTab tools={toolsById} problems={problems} shims={shims} omp={omp} accounts={snapshot.accounts} masked={masked} online={online} onReload={onReload} connections={connections} loadError={loadError} onIntegration={onIntegration} onRefreshHosts={loadHosts} />}
    {tab === "service" && <div className="panel">
      <header><Server size={15} className="muted" /><h2>{t("service.title")}</h2><Badge tone={online ? "good" : "warning"}>{online ? t("service.runningShort") : t("service.disconnected")}</Badge></header>
      <table><tbody>
        <tr><td>{t("service.startedAt")}</td><td className="muted">{absoluteTime(snapshot.serviceStartedAt)}</td></tr>
        <tr><td>{t("service.usageRefresh")}</td><td className="muted">{snapshot.lastRefreshAt ? `${relativeTime(snapshot.lastRefreshAt)} · ${absoluteTime(snapshot.lastRefreshAt)}` : t("service.notYet")}</td></tr>
        <tr><td>{t("service.protocol")}</td><td className="muted">{t("service.protocolValue", { version: snapshot.version })}</td></tr>
        <tr><td>{t("service.version")}</td><td className="muted">{snapshot.serviceVersion ?? t("service.versionUnknown")}</td></tr>
      </tbody></table>
      <div className="row-actions"><span className="hint">{t("service.hint")}</span><button type="button" className="button" onClick={onService} disabled={stop.pending}><Download size={13} />{t("service.installStart")}</button><button type="button" className="button" onClick={onRefresh} disabled={refreshing || stop.pending}>{refreshing ? <Busy /> : <><RefreshCw size={13} />{t("service.refreshUsage")}</>}</button><button type="button" className="button danger-button conn-stop" onClick={() => { stop.clear(); setConfirmStop(true); }} disabled={!online || stop.pending}>{t("service.stop")}</button></div>
      <div className="row-actions"><span className="hint">{t("diagnostics.hint")}</span><button type="button" className="button" onClick={saveDiagnostics} disabled={!online || diagnostics.pending || stop.pending}>{diagnostics.pending ? <Busy label={t("diagnostics.preparing")} /> : t("diagnostics.export")}</button></div>
      {exportCancelled && <p className="field-help" role="status">{t("diagnostics.cancelled")}</p>}
      {snapshot.notices.length > 0 && <ul className="diagnostic-notices">{snapshot.notices.map(notice => <li key={notice.id}><Badge tone={notice.level === "error" ? "bad" : notice.level === "warning" ? "warning" : "neutral"}>{notice.level === "error" ? t("notice.error") : notice.level === "warning" ? t("notice.warning") : t("notice.info")}</Badge><div><strong>{privacyText(notice.title, masked)}</strong><p>{masked && notice.id === "observed-session-discovery" ? t("notice.maskedDiscovery") : privacyText(notice.message, masked)}</p></div></li>)}</ul>}
      {!confirmStop && <ActionFeedback error={stop.error} message={stop.message} />}
      <ActionFeedback error={diagnostics.error} message={diagnostics.message} />
    </div>}
    {confirmStop && <Modal title={t("service.stopTitle")} subtitle={t("service.stopSubtitle")} onClose={() => setConfirmStop(false)} busy={stop.pending}>
      <div className="modal-body"><p className="body-copy">{t("service.stopBody")}</p><p className="field-help">{t("service.stopOccupied", { count: occupied })}</p><ActionFeedback error={stop.error} message={null} /></div>
      <div className="modal-footer"><button onClick={() => setConfirmStop(false)} disabled={stop.pending}>{t("common.cancel")}</button><button className="danger-button" onClick={() => { void stopConfirmed(); }} disabled={!online || stop.pending || occupied > 0}>{stop.pending ? <Busy label={t("service.stopping")} /> : t("service.stopConfirm")}</button></div>
    </Modal>}
  </section>;
}

export function ServiceUnavailable({ error, connecting, onRetry, onInstall }: { error: ApiError | null; connecting: boolean; onRetry: () => void; onInstall: () => void }) {
  const browserOnly = error?.code === "DESKTOP_REQUIRED";
  return <div className="service-unavailable"><div className="service-illustration"><Server size={42} strokeWidth={1.3} /><span><Cable size={17} /></span></div><h2>{connecting ? t("unavailable.connecting") : browserOnly ? t("unavailable.browser") : t("unavailable.title")}</h2><p>{connecting ? t("unavailable.connectingBody") : t("unavailable.body")}</p>{connecting ? <Busy label={t("unavailable.waiting")} /> : <><ErrorMessage error={error} /><div className="button-row">{!browserOnly && <button className="primary" onClick={onInstall}><Download size={15} />{t("unavailable.install")}</button>}<button onClick={onRetry}><RefreshCw size={15} />{t("offline.retry")}</button></div><details className="connection-help"><summary>{t("unavailable.help")}<ArrowUpRight size={13} /></summary><ul><li>{t("unavailable.help1")}</li><li>{t("unavailable.help2")}</li><li>{t("unavailable.help3")}</li><li>{t("unavailable.help4")}</li></ul></details></>}</div>;
}
