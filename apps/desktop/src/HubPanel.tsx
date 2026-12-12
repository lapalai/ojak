import { useCallback, useEffect, useRef, useState } from "react";
import { answerHubFailover, hubApprovals, hubApprove, hubHostApprovals, hubHostApprove, hubHostInfo, hubJoin, hubLeave, hubPair, hubRequestCancel, hubRequestStart, hubRequestStatus, hubRevoke, toApiError } from "./api";
import type { HubClaim, HubDevice, HubHostInfo, HubInvite, HubShared, HubStatus } from "./api";
import { ActionFeedback, Badge, Busy, Dot, ErrorMessage, Modal } from "./components";
import { canonicalProvider, relativeTime, useAction, useWindowVisible } from "./state";
import { formatApprovalCode, hubAccountView, hubBadge, hubBanner, hubHost, inviteRemaining, isApprovalCodeComplete, maskInvite, normalizeApprovalCode, normalizeHubUrl, remoteHubAccounts } from "./hub";
import { hubAccountName, providerCountText, registeredDate } from "./connections";
import { RowMenu } from "./RowMenu";
import type { ApiError } from "./types";
import { t } from "./i18n";

/// 화면이 보이는 동안 이 기기에 붙은 기기 목록을 10초마다 다시 읽는다. `aam-hub info`를 부르는 값싼 읽기다.
const HOST_POLL_MS = 10_000;
/// 연결을 요청해 둔 동안 승인됐는지 묻는 간격, 승인 대기 목록을 다시 읽는 간격.
const REQUEST_POLL_MS = 2_000;
const CLAIMS_POLL_MS = 5_000;
/// 마지막으로 연결에 성공한 허브 주소. 주소는 비밀이 아니라 그대로 기억한다.
const HUB_URL_KEY = "ojak.hubUrl";

function savedHubUrl(): string {
  try { return localStorage.getItem(HUB_URL_KEY) ?? ""; } catch { return ""; }
}

function rememberHubUrl(url: string) {
  try { localStorage.setItem(HUB_URL_KEY, url); } catch { /* 저장이 막혀도 이번 연결에는 영향이 없다. */ }
}

/// 1초마다 지금 시각을 갱신한다. `active`가 false면 멈춘다.
function useNow(active: boolean): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [active]);
  return now;
}

function otherAccounts(count: number): string {
  return t("hub.count.other", { count });
}

// ── 이 기기를 허브로 쓰는 방법 ──

function HubSetupDialog({ onClose }: { onClose: () => void }) {
  return <Modal title={t("hub.setup.title")} subtitle={t("hub.setup.subtitle")} onClose={onClose} wide>
    <div className="modal-body">
      <ol className="conn-steps">
        <li>{t("hub.setup.step1")}</li>
        <li>{t("hub.setup.step2")}<code className="conn-command">aam-hub setup --url https://&lt;{t("hub.setup.urlPlaceholder")}&gt; --access-client-id &lt;Client ID&gt;</code>{t("hub.setup.step2After")}</li>
        <li>{t("hub.setup.step3")}<code className="conn-command">aam-hub serve</code>{t("hub.setup.step3After")}</li>
        <li>{t("hub.setup.step4")}</li>
      </ol>
      <p className="field-help">{t("hub.setup.binary")}</p>
      <p className="field-help">{t("hub.setup.verify")}</p>
    </div>
    <div className="modal-footer"><button type="button" onClick={onClose}>{t("common.close")}</button></div>
  </Modal>;
}

// ── 연결 전: 승인 코드로 연결을 요청하거나, 초대 문자열로 다른 기기의 로그인 받아 쓰기 ──

type RequestView =
  | { phase: "idle" }
  | { phase: "waiting"; requestId: string; url: string; code: string; expiresAt: number }
  | { phase: "failed"; error: ApiError };

const expiredError = (): ApiError => ({ code: "HUB_CLAIM_EXPIRED", message: t("error.code.HUB_CLAIM_EXPIRED"), retryable: true });

/// 요청한 6자리 코드와 남은 시간. 시간이 다 되면 `onExpire`를 한 번 부른다.
function RequestWaiting({ code, expiresAt, onExpire, onCancel }: { code: string; expiresAt: number; onExpire: () => void; onCancel: () => void }) {
  const now = useNow(true);
  const left = inviteRemaining(expiresAt, now);
  useEffect(() => { if (left.expired) onExpire(); }, [left.expired, onExpire]);
  return <div className="conn-request" role="status">
    <span className="field-help">{t("hub.request.waiting")}</span>
    <div className="conn-code" aria-label={t("hub.request.codeLabel")}>{formatApprovalCode(code)}</div>
    <span className="field-help">{t("hub.request.remaining", { minutes: left.minutes, seconds: left.seconds })}</span>
    <p className="body-copy">{t("hub.request.instruction")}</p>
    <div className="row-actions"><button type="button" className="button" onClick={onCancel}>{t("common.cancel")}</button></div>
  </div>;
}

/// 허브 주소를 넣고 연결을 요청한다. 코드는 `aam hub request --json` 자식 프로세스가 만들고, 승인되면 그 프로세스가 연결을 저장한 뒤 끝난다.
function HubRequestForm({ onJoined }: { onJoined: (message?: string) => Promise<void> }) {
  const [url, setUrl] = useState(savedHubUrl);
  const [view, setView] = useState<RequestView>({ phase: "idle" });
  const start = useAction();
  const activeId = useRef<string | null>(null);
  const joinedRef = useRef(onJoined);
  joinedRef.current = onJoined;
  const normalized = normalizeHubUrl(url);
  const waitingId = view.phase === "waiting" ? view.requestId : null;
  const waitingUrl = view.phase === "waiting" ? view.url : "";
  const cancelActive = useCallback(() => {
    const id = activeId.current;
    activeId.current = null;
    if (id) void hubRequestCancel(id).catch(() => undefined);
  }, []);
  // 화면을 떠나면 진행 중인 요청을 취소한다.
  useEffect(() => cancelActive, [cancelActive]);
  useEffect(() => {
    if (waitingId === null) return;
    let stopped = false;
    let busy = false;
    const finish = (next: RequestView) => { stopped = true; activeId.current = null; setView(next); };
    const tick = async () => {
      if (busy || stopped) return;
      busy = true;
      try {
        const status = await hubRequestStatus(waitingId);
        if (stopped) return;
        if (status.state === "joined") {
          finish({ phase: "idle" });
          rememberHubUrl(waitingUrl);
          await joinedRef.current(t("hub.request.joined"));
        } else if (status.state === "failed") {
          finish({ phase: "failed", error: status.error ?? expiredError() });
        }
      } catch (error) {
        if (!stopped) finish({ phase: "failed", error: toApiError(error) });
      } finally { busy = false; }
    };
    const timer = window.setInterval(() => { void tick(); }, REQUEST_POLL_MS);
    return () => { stopped = true; window.clearInterval(timer); };
  }, [waitingId, waitingUrl]);
  const submit = () => {
    if (start.pending) return;
    if (!normalized) { setView({ phase: "failed", error: { code: "HUB_URL_INVALID", message: t("error.code.HUB_URL_INVALID"), retryable: false } }); return; }
    setView({ phase: "idle" });
    void start.run(async () => {
      const request = await hubRequestStart(normalized);
      activeId.current = request.requestId;
      setView({ phase: "waiting", requestId: request.requestId, url: normalized, code: request.code, expiresAt: request.expiresAt });
    });
  };
  const expire = useCallback(() => { cancelActive(); setView({ phase: "failed", error: expiredError() }); }, [cancelActive]);
  const cancel = useCallback(() => { cancelActive(); setView({ phase: "idle" }); }, [cancelActive]);
  if (view.phase === "waiting") return <RequestWaiting code={view.code} expiresAt={view.expiresAt} onExpire={expire} onCancel={cancel} />;
  return <>
    <p className="field-help conn-pad">{t("hub.request.intro")}</p>
    <form className="conn-invite" onSubmit={event => { event.preventDefault(); submit(); }}>
      <input type="text" value={url} onChange={event => { setUrl(event.target.value); if (view.phase === "failed") setView({ phase: "idle" }); }} aria-label={t("hub.request.urlLabel")} placeholder={t("hub.request.urlPlaceholder")}
        autoComplete="off" autoCorrect="off" autoCapitalize="off" spellCheck={false} disabled={start.pending} />
      <button type="submit" className="button primary" disabled={!url.trim() || start.pending}>{start.pending ? <Busy label={t("common.connecting")} /> : t(view.phase === "failed" ? "hub.request.retry" : "hub.request.submit")}</button>
    </form>
    <ActionFeedback error={view.phase === "failed" ? view.error : start.error} message={null} />
  </>;
}

function HubJoinPanel({ onJoined }: { onJoined: (message?: string) => Promise<void> }) {
  const [invite, setInvite] = useState("");
  const action = useAction();
  const value = invite.trim();
  const submit = () => {
    if (!value) return;
    void (async () => {
      // 초대 문자열(서비스 토큰 포함)은 성공 즉시 비운다. 실패하면 고쳐 다시 시도할 수 있게 둔다. 어디에도 저장·기록하지 않는다.
      if (await action.run(async () => { await hubJoin(value); setInvite(""); })) await onJoined();
    })();
  };
  return <div className="panel">
    <header><h2>{t("hub.join.title")}</h2><Badge>{t("hub.join.badge")}</Badge></header>
    <HubRequestForm onJoined={onJoined} />
    <details className="conn-fold">
      <summary>{t("hub.join.fold")}</summary>
      <ol className="conn-steps">
        <li>{t("hub.join.step1")}</li>
        <li>{t("hub.join.step2")}</li>
      </ol>
      <form className="conn-invite" onSubmit={event => { event.preventDefault(); submit(); }}>
        <input type="password" value={invite} onChange={event => setInvite(event.target.value)} aria-label={t("hub.join.label")} placeholder={t("hub.join.placeholder")}
          autoComplete="off" autoCorrect="off" autoCapitalize="off" spellCheck={false} disabled={action.pending} />
        <button type="submit" className="button" disabled={!value || action.pending}>{action.pending ? <Busy label={t("common.connecting")} /> : t("hub.join.submit")}</button>
      </form>
      <ActionFeedback error={action.error} message={null} />
    </details>
    <div className="conn-note">{t("hub.join.note")}</div>
  </div>;
}

// ── 새 기기 승인 (붙어 있는 기기 또는 허브 기기) ──

/// 새 PC 화면의 6자리 코드를 넣어 승인한다. 대기 목록에는 코드가 없고 이름·요청 시각·남은 시간만 있다. 허브 기기는 `aam-hub` CLI, 붙은 기기는 서비스 RPC로 부른다.
function HubApprovePanel({ host, onApproved }: { host: boolean; onApproved: () => void }) {
  const [code, setCode] = useState("");
  const [claims, setClaims] = useState<HubClaim[] | null>(null);
  const [claimsError, setClaimsError] = useState<ApiError | null>(null);
  const action = useAction();
  const visible = useWindowVisible();
  const now = useNow(visible && (claims?.length ?? 0) > 0);
  const load = useCallback(async () => {
    try { setClaims((await (host ? hubHostApprovals() : hubApprovals())).claims); setClaimsError(null); } catch (error) { setClaimsError(toApiError(error)); }
  }, [host]);
  useEffect(() => {
    if (!visible) return;
    void load();
    const timer = window.setInterval(() => { void load(); }, CLAIMS_POLL_MS);
    return () => window.clearInterval(timer);
  }, [visible, load]);
  const submit = () => {
    if (!isApprovalCodeComplete(code)) return;
    void (async () => {
      // 코드는 성공하면 비운다. 틀렸으면 고쳐 다시 넣을 수 있게 둔다. 어디에도 저장·기록하지 않는다.
      if (await action.run(async () => (host ? hubHostApprove(code) : hubApprove(code)), result => t("hub.approve.done", { name: result.name }))) {
        setCode("");
        await load();
        onApproved();
      }
    })();
  };
  const waiting = (claims ?? []).filter(claim => claim.expiresAt > now);
  return <div className="panel">
    <header><h2>{t("hub.approve.title")}</h2></header>
    <p className="field-help conn-pad">{t("hub.approve.help")}</p>
    <form className="conn-invite" onSubmit={event => { event.preventDefault(); submit(); }}>
      <input className="conn-code-input" type="text" inputMode="numeric" value={formatApprovalCode(code)} onChange={event => setCode(normalizeApprovalCode(event.target.value))} aria-label={t("hub.approve.label")} placeholder="000 000"
        autoComplete="off" autoCorrect="off" autoCapitalize="off" spellCheck={false} disabled={action.pending} />
      <button type="submit" className="button primary" disabled={!isApprovalCodeComplete(code) || action.pending}>{action.pending ? <Busy /> : t("hub.approve.submit")}</button>
    </form>
    <div className="conn-pad"><ActionFeedback error={action.error} message={action.message} /></div>
    <div className="conn-group"><b>{t("hub.approve.waiting")}</b></div>
    {claims && (waiting.length > 0 ? <ul className="conn-rows">{waiting.map(claim => {
      const left = inviteRemaining(claim.expiresAt, now);
      return <li key={`${claim.name}-${claim.createdAt}`} className="conn-row conn-row-plain">
        <span className="name">{claim.name}<small>{t("hub.approve.requested", { time: relativeTime(claim.createdAt) })}</small></span><span />
        <span className="muted">{t("hub.approve.remaining", { minutes: left.minutes, seconds: left.seconds })}</span>
      </li>;
    })}</ul> : <div className="empty">{t("hub.approve.none")}</div>)}
    {!claims && !claimsError && <div className="empty"><Busy /></div>}
    <div className="conn-pad"><ErrorMessage error={claimsError} /></div>
    <div className="conn-note">{t("hub.approve.note")}</div>
  </div>;
}

function HubSetupLine() {
  const [open, setOpen] = useState(false);
  return <div className="panel">
    <div className="conn-line"><b>{t("hub.host.useTitle")}</b><span className="grow">{t("hub.host.useBody")}</span><button type="button" className="button" onClick={() => setOpen(true)}>{t("hub.setup.open")}</button></div>
    {open && <HubSetupDialog onClose={() => setOpen(false)} />}
  </div>;
}

// ── 연결됨 ──

function HubJoinedPanel({ hub, masked, online, onRefresh, onShowTools }: { hub: HubStatus; masked: boolean; online: boolean; onRefresh: () => Promise<void>; onShowTools: () => void }) {
  const [leaving, setLeaving] = useState(false);
  const leave = useAction();
  const recheck = useAction();
  const failoverAction = useAction();
  const switchSource = (useLocal: boolean) => { void failoverAction.run(async () => { await answerHubFailover(useLocal); await onRefresh(); }); };
  const badge = hubBadge(hub.state);
  const banner = hubBanner(hub.state);
  const remote = remoteHubAccounts(hub);
  const host = hubHost(hub.url) || t("hub.joined.title");
  const unauthorized = hub.state === "unauthorized";
  const bannerView = banner === null ? null : banner === "unreachable"
    ? { tone: "warn", text: t("hub.banner.unreachable"), note: hub.failingSince ? `${t("hub.note.unreachable")} ${t("hub.note.since", { time: relativeTime(hub.failingSince) })}` : t("hub.note.unreachable") }
    : banner === "access-denied" ? { tone: "warn", text: t("hub.banner.accessDenied"), note: t("hub.note.accessDenied") }
    : banner === "unauthorized" ? { tone: "bad", text: t("hub.banner.unauthorized"), note: t("hub.note.unauthorized") }
    : { tone: "neutral", text: t("hub.banner.inactive"), note: null };
  const doLeave = () => {
    void (async () => {
      if (await leave.run(async () => { await hubLeave(); })) { setLeaving(false); await onRefresh(); }
    })();
  };
  const dot = hub.state === "ok" ? <span className="live" /> : <Dot className={hub.state === "unauthorized" ? "off" : hub.state === "unreachable" || hub.state === "access-denied" ? "waiting" : "idle"} />;
  return <>
    <div className="panel">
      <header>{dot}<h2>{host}</h2><Badge tone={badge.tone}>{t(badge.key)}</Badge></header>
      {bannerView && <div className={`conn-banner ${bannerView.tone}`} role={bannerView.tone === "neutral" ? "status" : "alert"}>
        <span>{bannerView.text}</span>
        {banner === "unauthorized" && <button type="button" className="button" disabled={leave.pending} onClick={() => { leave.clear(); setLeaving(true); }}>{t("hub.clear")}</button>}
        {banner === "inactive" && <button type="button" className="button" onClick={onShowTools}>{t("hub.goTools")}</button>}
      </div>}
      {bannerView?.note && <div className="conn-note">{bannerView.note}</div>}
      {hub.failover === "local" && <div className="conn-banner warn" role="status">
        <span>{t("hub.failover.usingLocal")}</span>
        <button type="button" className="button" disabled={failoverAction.pending} onClick={() => switchSource(false)}>{t("hub.failover.backToHub")}</button>
      </div>}
      {(hub.failover === "declined" || hub.failover === "ask") && <div className="conn-banner warn" role="status">
        <span>{t("hub.failover.available")}</span>
        <button type="button" className="button" disabled={failoverAction.pending} onClick={() => switchSource(true)}>{t("hub.failover.useLocal")}</button>
      </div>}
      <ActionFeedback error={failoverAction.error} message={null} />
      <dl className="conn-facts">
        <dt>{t("hub.fact.device")}</dt><dd>{hub.deviceId ?? "—"}{hub.joinedAt ? ` · ${t("hub.fact.joined", { date: registeredDate(hub.joinedAt) })}` : ""}</dd>
        <dt>{t("hub.fact.checked")}</dt><dd>{hub.checkedAt ? `${relativeTime(hub.checkedAt)} · ${t("hub.fact.interval")}` : t("hub.fact.notYet")}</dd>
        <dt>{t("hub.fact.accounts")}</dt><dd>{[providerCountText(remote, otherAccounts), hub.apiAccounts ? t("hub.fact.apiKeys", { count: hub.apiAccounts }) : ""].filter(Boolean).join(" · ") || t("hub.fact.none")}</dd>
      </dl>
      {remote.length > 0 && <ul className="conn-rows conn-rows-top">{remote.map((account, index) => {
        const view = hubAccountView(account, hub.state);
        const canonical = canonicalProvider(account.provider);
        return <li key={account.accountKey} className="conn-row conn-row-plain"><span className="name"><Dot className="lead" provider={canonical} />{hubAccountName(account.email, index, masked)}</span><span /><span className="state"><Badge tone={view.tone}>{t(view.key)}</Badge></span></li>;
      })}</ul>}
      <ActionFeedback error={recheck.error} message={null} />
      <div className="row-actions"><span className="hint">{t("hub.leave.hint")}</span>
        <button type="button" className="button" disabled={!online || recheck.pending} onClick={() => { void recheck.run(onRefresh); }}>{recheck.pending ? <Busy /> : t("hub.recheck")}</button>
        {!unauthorized && <button type="button" className="danger-button" disabled={leave.pending} onClick={() => { leave.clear(); setLeaving(true); }}>{t("hub.leave.open")}</button>}
      </div>
    </div>
    <div className="conn-note conn-note-bare">{t("hub.quotaUnknown")}</div>
    {leaving && <Modal title={t(unauthorized ? "hub.clear.title" : "hub.leave.title")} subtitle={t(unauthorized ? "hub.clear.subtitle" : "hub.leave.subtitle", { host })} onClose={() => setLeaving(false)} busy={leave.pending}>
      <div className="modal-body"><p className="body-copy">{t(unauthorized ? "hub.clear.body" : "hub.leave.body")}</p><ActionFeedback error={leave.error} message={null} /></div>
      <div className="modal-footer"><button type="button" onClick={() => setLeaving(false)} disabled={leave.pending}>{t("common.cancel")}</button><button type="button" className="danger-button" onClick={doLeave} disabled={leave.pending}>{leave.pending ? <Busy /> : t(unauthorized ? "hub.clear" : "hub.leave.confirm")}</button></div>
    </Modal>}
  </>;
}

// ── 이 기기가 허브 ──

/// 새 기기용 초대 문자열 대화상자. 원문은 이 컴포넌트의 props로만 오고 화면에는 `maskInvite`로 가린 값만 보인다. 닫으면 부모가 값을 버린다.
function AddDeviceDialog({ pair, pending, error, onRenew, onClose }: { pair: HubInvite; pending: boolean; error: ApiError | null; onRenew: () => void; onClose: () => void }) {
  const [now, setNow] = useState(() => Date.now());
  const copy = useAction();
  const left = inviteRemaining(pair.expiresAt, now);
  useEffect(() => {
    setNow(Date.now());
    if (left.expired) return;
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [pair.expiresAt, left.expired]);
  const doCopy = () => {
    void copy.run(async () => {
      try { await navigator.clipboard.writeText(pair.invite); } catch { throw { code: "CLIPBOARD_FAILED", message: t("hosts.clipboardFailed"), retryable: true } satisfies ApiError; }
    }, () => t("hub.add.copied"));
  };
  return <Modal title={t("hub.add.title")} subtitle={t("hub.add.subtitle")} onClose={onClose} busy={pending}>
    <div className="modal-body">
      <div className="conn-token" role="group" aria-label={t("hub.add.maskedAria")}>{maskInvite(pair.invite)}</div>
      <p className="field-help" role="status">{left.expired ? t("hub.add.expired") : t("hub.add.remaining", { minutes: left.minutes, seconds: left.seconds })}</p>
      <ActionFeedback error={error ?? copy.error} message={copy.message} />
    </div>
    <div className="modal-footer">
      <button type="button" onClick={onClose} disabled={pending}>{t("common.close")}</button>
      {left.expired
        ? <button type="button" className="primary" onClick={onRenew} disabled={pending}>{pending ? <Busy /> : t("hub.add.renew")}</button>
        : <button type="button" className="primary" onClick={doCopy} disabled={copy.pending}>{t("common.copy")}</button>}
    </div>
  </Modal>;
}

function deviceLine(device: HubDevice): string {
  return device.revoked ? t("hub.host.revoked") : device.lastSeenAt ? t("hub.host.lastUsed", { time: relativeTime(device.lastSeenAt) }) : t("hub.host.neverUsed");
}

function HubHostPanel({ hub, shared, sharedError, masked, onShowAccounts }: { hub: HubStatus; shared: HubShared | null; sharedError: ApiError | null; masked: boolean; onShowAccounts: () => void }) {
  const [info, setInfo] = useState<HubHostInfo | null>(null);
  const [infoError, setInfoError] = useState<ApiError | null>(null);
  const [pair, setPair] = useState<HubInvite | null>(null);
  const [revoking, setRevoking] = useState<HubDevice | null>(null);
  const pairAction = useAction();
  const revokeAction = useAction();
  const visible = useWindowVisible();
  const loadInfo = useCallback(async () => {
    try { setInfo(await hubHostInfo()); setInfoError(null); } catch (error) { setInfoError(toApiError(error)); }
  }, []);
  useEffect(() => {
    if (!visible) return;
    void loadInfo();
    const timer = window.setInterval(() => { void loadInfo(); }, HOST_POLL_MS);
    return () => window.clearInterval(timer);
  }, [visible, loadInfo]);
  const createPair = () => { void pairAction.run(async () => { setPair(await hubPair()); }); };
  const revoke = (device: HubDevice) => {
    void (async () => {
      if (await revokeAction.run(async () => { await hubRevoke(device.id); }, () => t("hub.revoke.done", { name: device.name }))) { setRevoking(null); await loadInfo(); }
    })();
  };
  const devices = info?.devices ?? [];
  const live = devices.filter(device => !device.revoked).length;
  const sharedAccounts = shared?.accounts ?? [];
  const failing = sharedAccounts.filter(account => account.auth === "failing").length;
  const host = hubHost(info?.url ?? hub.url);
  return <>
    <div className="panel">
      <header><span className="live" /><h2>{t("hub.host.title")}</h2>{host && <span className="aside">{host}</span>}<Badge>{t("hub.host.badge")}</Badge></header>
      {failing > 0 && <div className="conn-banner warn" role="alert"><span>{t("hub.host.failing", { count: failing })}</span><button type="button" className="button" onClick={onShowAccounts}>{t("hub.host.showAccounts")}</button></div>}
      <div className="conn-group"><b>{t("hub.host.devices")}</b><span>{info ? t("hub.host.deviceCount", { count: live }) : t("common.checking")}</span><button type="button" className="button" disabled={pairAction.pending} onClick={createPair}>{pairAction.pending && !pair ? <Busy /> : t("hub.host.add")}</button></div>
      {info && (devices.length > 0 ? <ul className="conn-rows">{devices.map(device => <li key={device.id} className={`conn-row conn-row-device${device.revoked ? " off" : ""}`}>
        <span className="name">{device.name}<small>{t("hub.fact.joined", { date: registeredDate(device.createdAt) })}</small></span>
        <span />
        <span className="muted">{deviceLine(device)}</span>
        <RowMenu label={t("connect.menu.aria", { name: device.name })} items={device.revoked ? [] : [{ key: "revoke", label: t("hub.revoke.open"), ariaLabel: t("hub.revoke.aria", { name: device.name }), danger: true, onSelect: () => { revokeAction.clear(); setRevoking(device); } }]} />
      </li>)}</ul> : <div className="empty">{t("hub.host.noDevices")}</div>)}
      <ActionFeedback error={infoError} message={null} />
      {!pair && <ActionFeedback error={pairAction.error} message={null} />}
      {!revoking && <ActionFeedback error={revokeAction.error} message={revokeAction.message} />}
      <div className="conn-group"><b>{t("hub.host.shared")}</b><span>{shared ? [providerCountText(sharedAccounts, otherAccounts), shared.apiAccounts?.length ? t("hub.fact.apiKeys", { count: shared.apiAccounts.length }) : "", t("hub.host.noApiKeys")].filter(Boolean).join(" · ") : t("common.checking")}</span></div>
      {shared && sharedAccounts.length > 0 && <ul className="conn-rows">{sharedAccounts.map((account, index) => <li key={account.id} className="conn-row conn-row-plain">
        <span className="name"><Dot className="lead" provider={canonicalProvider(account.provider)} />{hubAccountName(account.email, index, masked)}</span><span />
        <span className="state">{account.auth === "failing" ? <Badge tone="warning">{t("hub.host.loginRequired")}</Badge> : <Badge tone="good">{t("hub.host.sharing")}</Badge>}</span>
      </li>)}</ul>}
      {shared && sharedAccounts.length === 0 && <div className="empty">{t(shared.nativePort === 0 ? "hub.host.sharedOff" : "hub.host.sharedNone")}</div>}
      <ErrorMessage error={sharedError} />
      <div className="conn-note">{t("hub.host.revokeNote")}</div>
    </div>
    {pair && <AddDeviceDialog pair={pair} pending={pairAction.pending} error={pairAction.error} onRenew={createPair} onClose={() => { setPair(null); pairAction.clear(); void loadInfo(); }} />}
    {revoking && <Modal title={t("hub.revoke.title", { name: revoking.name })} subtitle={t("hub.revoke.subtitle")} onClose={() => setRevoking(null)} busy={revokeAction.pending}>
      <div className="modal-body"><p className="body-copy">{t("hub.revoke.body")}</p><ActionFeedback error={revokeAction.error} message={null} /></div>
      <div className="modal-footer"><button type="button" onClick={() => setRevoking(null)} disabled={revokeAction.pending}>{t("common.cancel")}</button><button type="button" className="danger-button" onClick={() => revoke(revoking)} disabled={revokeAction.pending}>{revokeAction.pending ? <Busy /> : t("hub.revoke.open")}</button></div>
    </Modal>}
  </>;
}

/// 연결 → 기기 허브. `hub`는 연결 화면이 10초마다 읽는 `hub.status`다(예전 서비스처럼 읽지 못하면 null).
export function HubTab({ hub, hubError, shared, sharedError, online, masked, onRefresh, onShowAccounts, onShowTools }: {
  hub: HubStatus | null; hubError: ApiError | null; shared: HubShared | null; sharedError: ApiError | null; online: boolean; masked: boolean;
  onRefresh: () => Promise<void>; onShowAccounts: () => void; onShowTools: () => void;
}) {
  const [notice, setNotice] = useState<string | null>(null);
  const role = hub?.role;
  // 허브를 떠나면 이전 연결 성공 알림은 지운다.
  useEffect(() => { if (role !== "device") setNotice(null); }, [role]);
  const joined = useCallback(async (message?: string) => { if (message) setNotice(message); await onRefresh(); }, [onRefresh]);
  if (hub === null) {
    return <div className="panel">
      <header><h2>{t("hub.unavailable.title")}</h2></header>
      {hubError ? <><p className="field-help conn-pad">{t("hub.unavailable.body")}</p><ErrorMessage error={hubError} /><div className="row-actions"><button type="button" className="button" onClick={() => { void onRefresh(); }}>{t("common.recheck")}</button></div></>
        : <div className="empty"><Busy /></div>}
    </div>;
  }
  return <>
    {hubError && <ErrorMessage error={hubError} />}
    {notice && hub.role === "device" && <ActionFeedback error={null} message={notice} />}
    {hub.role === "device" ? <HubJoinedPanel hub={hub} masked={masked} online={online} onRefresh={onRefresh} onShowTools={onShowTools} /> : <HubJoinPanel onJoined={joined} />}
    {(hub.host || hub.role === "device") && <HubApprovePanel host={hub.host} onApproved={() => { void onRefresh(); }} />}
    {hub.host ? <HubHostPanel hub={hub} shared={shared} sharedError={sharedError} masked={masked} onShowAccounts={onShowAccounts} /> : hub.role === "none" && <HubSetupLine />}
  </>;
}
