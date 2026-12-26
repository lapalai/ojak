import { useEffect, useState } from "react";
import { ChevronDown, ChevronUp } from "lucide-react";
import { chooseDirectory, rpc } from "./api";
import { ActionFeedback, Busy, Dot, Modal, Switch, Tip } from "./components";
import { canonicalProvider, groupAccounts, isCurrentGroup, privacyText, projectName, providerNames, toolNames, useAction, useBridge } from "./state";
import type { AccountGroup } from "./state";
import { PROVIDER_ORDER } from "./types";
import type { Account, Policy, ProjectRoute, Snapshot } from "./types";
import { DEFAULT_API_CREDIT_LIMIT_USD, DEFAULT_OPENAI_API_LIMIT_USD, MAX_API_CREDIT_LIMIT_USD, MAX_OPENAI_API_LIMIT_USD, MIN_OPENAI_API_LIMIT_USD, API_KEY_PROVIDERS, apiAccounts, apiCreditAmount, apiCreditSpend, apiCreditUsage, apiKeyCap, paidPolicyPatch } from "./api-credit";
import { balanceStatus } from "./credit-view";
import type { BalanceBlock } from "./credit-view";
import { proactiveBlockKey } from "./api-credit-grant";
import type { ApiKeyProvider } from "./types";
import { MAX_CONCURRENCY, concurrencyRows, concurrencyUpdateIds, concurrencyValue } from "./allocation";
import { t } from "./i18n";
import { usdLimit } from "./limits";
import { ALLOCATION_MODES, MODE_TEXT, allocationModeOf } from "./allocation-mode";

function groupTitle(group: AccountGroup, masked: boolean): string {
  const provider = providerNames[canonicalProvider(group.primary.provider)];
  const identity = group.email ? masked ? t("privacy.emailHidden") : group.email : privacyText(group.primary.label, masked);
  return `${provider}, ${identity}`;
}

function balanceReason(reason: BalanceBlock, provider: ApiKeyProvider): string {
  if (reason === "PROVIDER_OFF") return t(`balance.block.PROVIDER_OFF.${provider}`);
  const key = reason === "UNKNOWN" ? null : proactiveBlockKey(reason);
  return key ? t(key) : t("balance.block.unknown");
}

export function CreditSettings({ snapshot, online, masked, onReload, onClose }: { snapshot: Snapshot; online: boolean; masked: boolean; onReload: () => Promise<void>; onClose: () => void }) {
  const action = useAction();
  const { policy } = snapshot;
  const [base] = useState(policy);
  const [creditsEnabled, setCreditsEnabled] = useState(Boolean(policy.useCreditsAfterLimit));
  const [extraEnabled, setExtraEnabled] = useState(Boolean(policy.useExtraUsageAfterLimit));
  const [apiEnabled, setApiEnabled] = useState(Boolean(policy.useApiCreditAfterLimit));
  const baseLimit = base.apiCreditMonthlyLimitUsd ?? DEFAULT_API_CREDIT_LIMIT_USD;
  const [apiLimit, setApiLimit] = useState(String(baseLimit));
  const [openaiEnabled, setOpenaiEnabled] = useState(Boolean(policy.useOpenaiApiAfterLimit));
  const openaiBaseLimit = base.openaiApiMonthlyLimitUsd ?? DEFAULT_OPENAI_API_LIMIT_USD;
  const [openaiLimit, setOpenaiLimit] = useState(String(openaiBaseLimit));
  const [creditsParallel, setCreditsParallel] = useState(Boolean(policy.codexCreditsParallel));
  const [apiParallel, setApiParallel] = useState(Boolean(policy.codexApiParallel));
  const [autoReset, setAutoReset] = useState(Boolean(policy.codexAutoReset));
  const stale = base.revision !== policy.revision;
  const apiLimitValue = Number(apiLimit);
  const { apiLimitValid, openaiLimitValid, changed, patch } = paidPolicyPatch(base, { credits: creditsEnabled, extra: extraEnabled, apiEnabled, apiLimit, openaiEnabled, openaiLimit, creditsParallel, apiParallel, autoReset });
  const codex = groupAccounts(snapshot.accounts.filter(account => account.tool === "codex"));
  // 두 공급자의 키와 합계는 섞지 않는다. Claude 항목은 Claude 키만, OpenAI 항목은 OpenAI 키만 본다.
  const keys = apiAccounts(snapshot.accounts, "anthropic");
  const openaiKeys = apiAccounts(snapshot.accounts, "openai");
  const usage = apiCreditUsage(snapshot.accounts, snapshot.generatedAt, snapshot.apiCreditRemoved, "anthropic");
  const openaiUsage = apiCreditUsage(snapshot.accounts, snapshot.generatedAt, snapshot.openaiApiRemoved, "openai");
  const shownApiLimit = apiLimitValid ? apiLimitValue : baseLimit;
  const valid = apiLimitValid && openaiLimitValid;
  function save() {
    if (!online || stale || !changed || !valid) return;
    void (async () => {
      if (await action.run(async () => {
        try { return await rpc<Policy>("policy.update", { expectedRevision: base.revision, ...patch }); }
        finally { await onReload(); }
      })) onClose();
    })();
  }
  return <Modal title={t("paid.settings")} subtitle={t("usage.dashboard.paidHelp")} busy={action.pending} onClose={onClose} wide>
    <form onSubmit={event => { event.preventDefault(); save(); }}>
    <div className="modal-body">
    <div className="rules paid-rules">
      <div className="rule"><div className="t">{t("policy.autoReset")}</div><div className="d">{t("policy.autoResetDesc")}</div><div className="ctl"><Switch checked={autoReset} disabled={!online || action.pending} label={t("policy.autoReset")} onChange={setAutoReset} /></div></div>
      <div className="rule"><div className="t">{t("policy.credits")}</div><div className="d">{t("policy.creditsDesc")} <strong>{t("policy.creditsWarn")}</strong></div><div className="ctl"><Switch checked={creditsEnabled} disabled={!online || action.pending} label={t("policy.credits")} onChange={setCreditsEnabled} /></div></div>
      <div className="rule"><div className="t">{t("policy.creditsParallel")}</div><div className="d">{t("policy.creditsParallelDesc")}</div><div className="ctl"><Switch checked={creditsParallel} disabled={!online || action.pending || (!creditsEnabled && !creditsParallel)} label={t("policy.creditsParallel")} onChange={setCreditsParallel} /></div></div>
      <div className="rule"><div className="t">{t("policy.extraUsage")}</div><div className="d">{t("policy.extraUsageDesc")} <strong>{t("policy.extraUsageWarn")}</strong></div><div className="ctl"><Switch checked={extraEnabled} disabled={!online || action.pending} label={t("policy.extraUsage")} onChange={setExtraEnabled} /></div></div>
      <div className="rule"><div className="t">{t("policy.apiCredit")}</div><div className="d">{t("policy.apiCreditDesc")} <strong>{t("policy.apiCreditWarn")}</strong></div><div className="ctl"><Switch checked={apiEnabled} disabled={!online || action.pending || (keys.length === 0 && !apiEnabled)} label={t("policy.apiCredit")} onChange={setApiEnabled} /></div></div>
    </div>
    <div className="api-credit-settings">
      <label className="api-credit-limit">{t("policy.apiCreditLimit")} <input type="number" min={1} max={MAX_API_CREDIT_LIMIT_USD} step={1} value={apiLimit} aria-label={t("policy.apiCreditLimitAria")} aria-invalid={!apiLimitValid} disabled={!online || action.pending} onChange={event => setApiLimit(event.target.value)} />USD</label>
      {!apiLimitValid && <p className="gate-reason" role="alert">{t("policy.apiCreditLimitInvalid")}</p>}
      {keys.length === 0 ? <p className="field-help">{t("policy.apiCreditNoKey")}</p> : <>
        <p className="field-help">{t("policy.apiCreditPerKeyCap", { limit: usdLimit(shownApiLimit) })}</p>
        <ul className="field-help api-credit-guide api-credit-keys" aria-label={t("policy.apiCreditLimit")}>{keys.map(key => {
          const cap = apiKeyCap(key, shownApiLimit, snapshot.generatedAt);
          return <li key={key.id}>{t("policy.apiCreditKeyUsage", { name: privacyText(key.email ?? key.label, masked), amount: apiCreditAmount(cap.usedUsd, cap.limitUsd) })}{cap.reached && <> · <strong>{t("policy.apiCreditKeyCapped")}</strong></>}</li>;
        })}</ul>
        <p className="field-help">{t("policy.apiCreditUsage", { amount: apiCreditSpend(usage.usedUsd) })}</p>
      </>}
      {usage.unmeteredRequests > 0 && <p className="gate-reason" role="status">{t("policy.apiCreditUnmetered", { count: usage.unmeteredRequests })}</p>}
      <ul className="field-help api-credit-guide"><li>{t("policy.apiCreditGuideCredit")}</li><li>{t("policy.apiCreditGuideReload")}</li><li>{t("policy.apiCreditGuideCap")}</li></ul>
    </div>
    <div className="rules paid-rules">
      <div className="rule"><div className="t">{t("policy.openaiApi")}</div><div className="d">{t("policy.openaiApiDesc")} <strong>{t("policy.openaiApiWarn")}</strong></div><div className="ctl"><Switch checked={openaiEnabled} disabled={!online || action.pending || (openaiKeys.length === 0 && !openaiEnabled)} label={t("policy.openaiApi")} onChange={setOpenaiEnabled} /></div></div>
      <div className="rule"><div className="t">{t("policy.apiParallel")}</div><div className="d">{t("policy.apiParallelDesc")}</div><div className="ctl"><Switch checked={apiParallel} disabled={!online || action.pending || (!openaiEnabled && !apiParallel)} label={t("policy.apiParallel")} onChange={setApiParallel} /></div></div>
    </div>
    <div className="api-credit-settings">
      <label className="api-credit-limit">{t("policy.openaiApiLimit")} <input type="number" min={MIN_OPENAI_API_LIMIT_USD} max={MAX_OPENAI_API_LIMIT_USD} step={1} value={openaiLimit} aria-label={t("policy.openaiApiLimitAria")} aria-invalid={!openaiLimitValid} disabled={!online || action.pending} onChange={event => setOpenaiLimit(event.target.value)} />USD</label>
      {!openaiLimitValid && <p className="gate-reason" role="alert">{t("policy.openaiApiLimitInvalid")}</p>}
      {openaiKeys.length === 0 ? <p className="field-help">{t("policy.openaiApiNoKey")}</p> : <p className="field-help">{t("policy.openaiApiUsage", { amount: apiCreditAmount(openaiUsage.usedUsd, openaiLimitValid ? Number(openaiLimit) : openaiBaseLimit) })}</p>}
      {openaiUsage.unmeteredRequests > 0 && <p className="gate-reason" role="status">{t("policy.openaiApiUnmetered", { count: openaiUsage.unmeteredRequests })}</p>}
      <ul className="field-help api-credit-guide"><li>{t("policy.openaiApiGuideBilling")}</li><li>{t("policy.openaiApiGuideReload")}</li><li>{t("policy.openaiApiGuideCap")}</li></ul>
    </div>
    {codex.map(group => {
      const credits = group.members.map(account => account.credits).filter(credit => credit != null).sort((a, b) => b.observedAt - a.observedAt)[0];
      const fresh = credits && credits.observedAt <= snapshot.generatedAt && snapshot.generatedAt - credits.observedAt <= policy.staleAfterSeconds * 1000;
      const key = !fresh ? "paid.unknown" : !credits.available ? "paid.empty" : credits.ordinaryUsageAllowed == null ? "paid.unknown" : !credits.ordinaryUsageAllowed ? "paid.providerBlocked" : !policy.useCreditsAfterLimit ? "paid.off" : "paid.eligible";
      return <p className="sub" key={group.key}>{groupTitle(group, masked)} — {t(key)}</p>;
    })}
    {stale && <p className="gate-reason" role="status">{t("routes.form.stale")}</p>}
    <ActionFeedback error={action.error} message={action.message} />
    </div>
    <div className="modal-footer"><button type="button" disabled={action.pending} onClick={onClose}>{t("common.cancel")}</button><button type="submit" className="primary" disabled={!online || action.pending || stale || !changed || !valid}>{action.pending ? <Busy /> : t("usage.dashboard.apply")}</button></div>
    </form>
  </Modal>;
}

/// 배정 설정 대화상자의 공통 설정. 기존 즉시 적용·서비스 revision 검증을 유지한다.
/// 공급자별 계정 선택은 별도 선택 대화상자에서 명시적으로 적용한다.
export function AllocationSettings({ snapshot, online, masked, onReload }: { snapshot: Snapshot; online: boolean; masked: boolean; onReload: () => Promise<void> }) {
  const { policy } = snapshot;
  const action = useAction();
  const { status } = useBridge(null);
  const [reserve, setReserve] = useState(String(policy.safetyReservePercent));
  useEffect(() => { setReserve(String(policy.safetyReservePercent)); }, [policy.safetyReservePercent]);
  const [windowHours, setWindowHours] = useState(String(policy.expiringWindowHours ?? 48));
  const [minPercent, setMinPercent] = useState(String(policy.expiringMinPercent ?? 30));
  useEffect(() => { setWindowHours(String(policy.expiringWindowHours ?? 48)); }, [policy.expiringWindowHours]);
  useEffect(() => { setMinPercent(String(policy.expiringMinPercent ?? 30)); }, [policy.expiringMinPercent]);
  const gatewayKeys = (status?.bridge?.gateways ?? []).map(gateway => `${canonicalProvider(gateway.provider)}:${gateway.email.toLowerCase()}`);
  // 실제로 배정 대상이 되는 계정만 보여 준다: Claude Code·Codex 실행 계정이거나 omp 브릿지 gateway가 열린 계정.
  const groups = groupAccounts(snapshot.accounts).filter(isCurrentGroup).filter(group => group.members.some(member => member.canLaunch) || group.keys.some(key => gatewayKeys.includes(`${canonicalProvider(group.primary.provider)}:${key}`)));
  const priority = policy.accountPriority ?? [];
  const rank = (group: AccountGroup) => Math.min(...group.members.map(member => { const index = priority.indexOf(member.id); return index === -1 ? Infinity : index; }));
  const ordered = [...groups].sort((a, b) => rank(a) - rank(b) || PROVIDER_ORDER.indexOf(canonicalProvider(a.primary.provider)) - PROVIDER_ORDER.indexOf(canonicalProvider(b.primary.provider)) || (a.email ?? "").localeCompare(b.email ?? ""));
  const mode = allocationModeOf(policy.allocationMode);
  const apiKeys = apiAccounts(snapshot.accounts);
  const reserveValid = reserve.trim() !== "" && Number.isFinite(Number(reserve)) && Number(reserve) >= 0 && Number(reserve) <= 100;

  async function update(patch: Record<string, unknown>) {
    try { return await rpc<Policy>("policy.update", { expectedRevision: policy.revision, ...patch }); } finally { await onReload(); }
  }
  function move(index: number, direction: -1 | 1) {
    const target = index + direction;
    if (target < 0 || target >= ordered.length) return;
    const next = [...ordered];
    [next[index], next[target]] = [next[target], next[index]];
    void action.run(() => update({ accountPriority: next.flatMap(group => group.members.map(member => member.id)) }), () => t("policy.orderSaved") + t(MODE_TEXT[mode].saved));
  }
  function toggle(group: AccountGroup, enabled: boolean) {
    void action.run(async () => {
      try { for (const member of group.members) await rpc<Account>("account.update", { id: member.id, enabled }); } finally { await onReload(); }
    }, () => enabled ? t("policy.included") : t("policy.excluded"));
  }
  function saveReserve() {
    if (!reserveValid || Number(reserve) === policy.safetyReservePercent) return;
    void action.run(() => update({ safetyReservePercent: Number(reserve) }), saved => t("policy.reserveSaved", { percent: saved.safetyReservePercent }));
  }
  function saveExpiring() {
    const hours = Number(windowHours);
    const percent = Number(minPercent);
    const patch: Record<string, number> = {};
    if (Number.isInteger(hours) && hours >= 1 && hours <= 168 && hours !== (policy.expiringWindowHours ?? 48)) patch.expiringWindowHours = hours;
    if (Number.isFinite(percent) && percent >= 1 && percent <= 100 && percent !== (policy.expiringMinPercent ?? 30)) patch.expiringMinPercent = percent;
    if (!Object.keys(patch).length) return;
    void action.run(() => update(patch), saved => t("policy.expiringSaved", { hours: saved.expiringWindowHours ?? 48, percent: saved.expiringMinPercent ?? 30 }));
  }
  // 동시 세션 수는 실제 실행 identity마다 따로 바꾼다. 화면 묶음은 같은 워크스페이스·사용자만 같아도 합치므로 거기서 다시 나눈다.
  // 공식 확인을 마친 Claude Code 연결만 넣고 Codex·관측 전용 omp 행은 넣지 않는다.
  const parallel = ordered.flatMap(group => concurrencyRows(group.members).map(targets => ({ group, targets })));
  const rowName = (group: AccountGroup, targets: Account[]) => {
    const identity = targets.find(target => target.email)?.email ?? targets[0].label;
    const organization = targets.find(target => target.organization)?.organization;
    return `${providerNames[canonicalProvider(group.primary.provider)]}, ${privacyText(identity, masked)}${organization ? ` · ${privacyText(organization, masked)}` : ""}`;
  };
  const rowNames = parallel.map(({ group, targets }) => rowName(group, targets));
  function setConcurrency(targets: Account[], value: number) {
    const ids = concurrencyUpdateIds(targets, value);
    if (!ids.length) return;
    void action.run(async () => {
      try { for (const id of ids) await rpc<Account>("account.update", { id, maxConcurrency: value }); } finally { await onReload(); }
    }, () => value === 0 ? t("policy.concurrencySavedUnlimited") : t("policy.concurrencySaved", { count: value }));
  }
  return <div className="allocation-settings">
    <p className="sub">{t("policy.subtitle")}</p>
    <div className="panel">
      <header><h2>{t("policy.criteria")}</h2></header>
      <div className="rules">
        <div className="rule"><div className="t">{t("policy.mode")}</div><div className="d">{t(MODE_TEXT[mode].desc)}
          <ul className="mode-list" aria-label={t("policy.mode.listAria")}>{ALLOCATION_MODES.map(value => <li key={value} className={value === mode ? "current" : undefined}><Tip tip={t(MODE_TEXT[value].tip)} className="mode-tip">{t(MODE_TEXT[value].label)}</Tip>{value === mode && <span className="tag accent">{t("policy.mode.current")}</span>}</li>)}</ul></div>
          <div className="ctl"><select aria-label={t("policy.mode")} value={mode} disabled={!online || action.pending} onChange={event => { const allocationMode = allocationModeOf(event.target.value); if (allocationMode === mode) return; void action.run(() => update({ allocationMode }), () => t(MODE_TEXT[allocationMode].set)); }}>{ALLOCATION_MODES.map(value => <option key={value} value={value}>{t(MODE_TEXT[value].label)}</option>)}</select></div></div>
        <div className="rule"><div className="t">{t("policy.reserve")} <Tip tip={t("policy.reserveTip")} label={t("policy.tipLabel", { name: t("policy.reserve") })} /></div><div className="d">{t("policy.reserveDesc")}</div><form className="ctl" onSubmit={event => { event.preventDefault(); saveReserve(); }}><input type="number" min={0} max={100} step={0.5} value={reserve} aria-label={t("policy.reserveAria")} disabled={!online || action.pending} onChange={event => setReserve(event.target.value)} onBlur={saveReserve} />%</form></div>
        <div className="rule"><div className="t">{t("policy.expiring")} <Tip tip={t("policy.expiringTip")} label={t("policy.tipLabel", { name: t("policy.expiring") })} /></div><div className="d">{t("policy.expiringDesc")}</div><form className="ctl expiring-ctl" onSubmit={event => { event.preventDefault(); saveExpiring(); }}>
          <label>{t("policy.expiringWindow")} <input type="number" min={1} max={168} step={1} value={windowHours} aria-label={t("policy.expiringWindowAria")} disabled={!online || action.pending} onChange={event => setWindowHours(event.target.value)} onBlur={saveExpiring} />{t("policy.hoursUnit")}</label>
          <label>{t("policy.expiringMin")} <input type="number" min={1} max={100} step={5} value={minPercent} aria-label={t("policy.expiringMinAria")} disabled={!online || action.pending} onChange={event => setMinPercent(event.target.value)} onBlur={saveExpiring} />%</label>
        </form></div>
        <div className="rule"><div className="t">{t("policy.expiringBoost")}</div><div className="d">{t(MODE_TEXT[mode].boost)}</div><div className="ctl"><Switch checked={policy.expiringBoost ?? false} disabled={!online || action.pending} label={t("policy.expiringBoost")} onChange={expiringBoost => { void action.run(() => update({ expiringBoost }), () => expiringBoost ? t("policy.expiringBoostOn") : t("policy.expiringBoostOff")); }} /></div></div>
        <div className="rule"><div className="t">{t("policy.pinning")} <Tip tip={t("policy.pinningTip")} label={t("policy.tipLabel", { name: t("policy.pinning") })} /></div><div className="d">{t("policy.pinningDesc")}</div><div className="ctl"><span className="tag">{t("policy.fixed")}</span></div></div>
        <div className="rule"><div className="t">{t("policy.exhausted")} <Tip tip={t("policy.exhaustedTip")} label={t("policy.tipLabel", { name: t("policy.exhausted") })} /></div><div className="d">{t("policy.exhaustedDesc")}</div><div className="ctl"><span className="tag">{t("policy.fixed")}</span></div></div>
        <div className="rule"><div className="t">{t("policy.stale")} <Tip tip={t("policy.staleTip")} label={t("policy.tipLabel", { name: t("policy.stale") })} /></div><div className="d">{t("policy.staleDesc", { minutes: Math.round(policy.staleAfterSeconds / 60) })}</div><div className="ctl"><span className="tag">{t("policy.fixed")}</span></div></div>
      </div>
    </div>
    <div className="panel">
      <header>
        <h2>{t("balance.title")}</h2><Tip tip={t("balance.tip")} label={t("balance.tipLabel")} />
        <span className="aside"><Switch checked={Boolean(policy.balanceApiCredit)} disabled={!online || action.pending || (!policy.balanceApiCredit && apiKeys.length === 0)} label={t("balance.title")} onChange={balanceApiCredit => { void action.run(() => update({ balanceApiCredit }), () => balanceApiCredit ? t("balance.on") : t("balance.off")); }} /></span>
      </header>
      <p className="field-help">{t("balance.desc")}</p>
      <p className="field-help">{t("apiKey.credit.rulesLocation")}</p>
      {apiKeys.length === 0 ? <p className="field-help">{t("policy.apiCreditNoKey")}</p> : <ul className="balance-status" aria-label={t("balance.title")}>{API_KEY_PROVIDERS.map(provider => {
        const state = balanceStatus(snapshot, provider);
        if (!state) return null;
        const tone = state.allowed ? "good" : state.waiting ? "neutral" : "warn";
        return <li key={provider} className={tone}><b>{t(`apiKey.provider.${provider}`)}</b><span>{state.allowed ? t("balance.state.allowed") : t(state.waiting ? "balance.state.waiting" : "balance.state.blocked", { reason: balanceReason(state.reason, provider) })}</span></li>;
      })}</ul>}
    </div>
    <div className="panel">
      <header><h2>{t("policy.orderTitle")}</h2><span className="aside">{t("policy.orderAside")}</span></header>
      {ordered.length ? <ul className="order">{ordered.map((group, index) => {
        const enabled = group.members.every(member => member.enabled);
        return <li key={group.key}>
          <span className="grip"><button type="button" className="icon-button" aria-label={t("policy.moveUp", { name: groupTitle(group, masked) })} disabled={!online || action.pending || index === 0} onClick={() => move(index, -1)}><ChevronUp size={13} /></button><button type="button" className="icon-button" aria-label={t("policy.moveDown", { name: groupTitle(group, masked) })} disabled={!online || action.pending || index === ordered.length - 1} onClick={() => move(index, 1)}><ChevronDown size={13} /></button></span>
          <span><Dot provider={canonicalProvider(group.primary.provider)} className="lead" />{groupTitle(group, masked)}<small className="muted"> · {[...new Set(group.members.map(member => toolNames[member.tool] || member.tool))].join(", ")}{group.members.some(member => !member.canLaunch && member.tool !== "omp") ? ` · ${t("account.launchRestricted")}` : ""}</small></span>
          <span className="muted">{enabled ? t("allocation.included") : t("allocation.excluded")}</span>
          <Switch checked={enabled} disabled={!online || action.pending} label={t("policy.includeLabel", { name: groupTitle(group, masked) })} onChange={next => toggle(group, next)} />
        </li>;
      })}</ul> : <div className="empty">{t("policy.noAccounts")}</div>}
      <div className="row-actions"><span className="hint">{t(MODE_TEXT[mode].order)}</span></div>
    </div>
    {parallel.length > 0 && <div className="panel">
      <header><h2>{t("policy.concurrency")}</h2><span className="aside">{t("policy.concurrencyHint")}</span></header>
      <div className="rules">{parallel.map(({ targets }, index) => {
        const value = concurrencyValue(targets);
        // 이름이 같은 행이 또 있으면 번호로 구분한다(같은 화면 이름이라도 서로 다른 실행 identity다).
        const base = rowNames[index];
        const name = rowNames.filter(other => other === base).length > 1 ? `${base} (${rowNames.slice(0, index).filter(other => other === base).length + 1})` : base;
        return <div className="rule" key={targets[0].id} data-concurrency={String(value)}>
          <div className="t">{name}</div>
          <div className="d">{value === 0 ? t("policy.concurrencyUnlimited") : value === "mixed" ? "—" : String(value)}</div>
          <div className="ctl"><select aria-label={t("policy.concurrencyAria", { name })} value={String(value)} disabled={!online || action.pending} onChange={event => setConcurrency(targets, Number(event.target.value))}>
            {value === "mixed" && <option value="mixed" disabled>—</option>}
            <option value="0">{t("policy.concurrencyUnlimited")}</option>
            {Array.from({ length: MAX_CONCURRENCY }, (_, index) => index + 1).map(count => <option key={count} value={count}>{count}</option>)}
          </select></div>
        </div>;
      })}</div>
    </div>}
    <ActionFeedback error={action.error} message={action.message} />
    <ProjectRoutesEditor policy={policy} accounts={snapshot.accounts} online={online} masked={masked} onReload={onReload} />
  </div>;
}

function routeAccountName(account: Account | undefined, masked: boolean): string {
  if (!account) return t("account.disconnected");
  return account.email ? masked ? t("privacy.emailHidden") : account.email : privacyText(account.label, masked);
}

function ProjectRoutesEditor({ policy, accounts, online, masked, onReload }: { policy: Policy; accounts: Account[]; online: boolean; masked: boolean; onReload: () => Promise<void> }) {
  const action = useAction();
  const [base, setBase] = useState(policy);
  const [draft, setDraft] = useState<ProjectRoute | null>(null);
  const [editing, setEditing] = useState<number | null>(null);
  useEffect(() => { if (!draft) setBase(policy); }, [policy, draft]);
  const routes = base.projectRoutes ?? [];
  const stale = base.revision !== policy.revision;
  const toolAccounts = accounts.filter(account => account.tool === draft?.tool);
  const selectedAccount = toolAccounts.find(account => account.id === draft?.accountId);
  const duplicate = draft !== null && routes.some((route, index) => index !== editing && route.tool === draft.tool && route.scope === draft.scope && route.path.replace(/\/+$/, "") === draft.path.trim().replace(/\/+$/, ""));
  const valid = draft !== null && draft.path.trim().startsWith("/") && !duplicate && (draft.mode !== "pinned" || Boolean(selectedAccount?.canLaunch && selectedAccount.enabled));
  async function save(projectRoutes: ProjectRoute[]) {
    try {
      const saved = await rpc<Policy>("policy.update", { expectedRevision: base.revision, projectRoutes });
      setBase(saved);
      setDraft(null);
      setEditing(null);
    } finally { await onReload(); }
  }
  const ruleText = (route: ProjectRoute) => route.mode === "pinned" ? t("routes.rule.pinned", { tool: toolNames[route.tool] || route.tool, account: routeAccountName(accounts.find(account => account.id === route.accountId), masked) }) : route.mode === "automatic" ? t("routes.rule.automatic") : t("routes.rule.unmanaged");
  return <div className="panel">
    <header><h2>{t("routes.title")}</h2><span className="aside">{t("routes.aside")}</span></header>
    <table>
      <thead><tr><th>{t("sessions.col.project")}</th><th>{t("routes.col.tool")}</th><th>{t("routes.col.rule")}</th><th></th></tr></thead>
      <tbody>{routes.length ? routes.map((route, index) => <tr key={`${route.scope}:${route.tool}:${route.path}`}>
        <td title={masked ? undefined : route.path}>{projectName(route.path, masked)}<small className="muted"> · {route.scope === "directory" ? t("routes.scope.directory") : t("routes.scope.repository")}</small></td>
        <td><div className="tools"><span className="tag">{toolNames[route.tool] || route.tool}</span></div></td>
        <td>{ruleText(route)}{route.model && ` · ${route.model}`}</td>
        <td className="num"><div className="tools end"><button type="button" className="button" disabled={!online || action.pending || draft !== null} onClick={() => { action.clear(); setEditing(index); setDraft({ ...route }); }}>{t("common.edit")}</button><button type="button" className="button" disabled={!online || action.pending || draft !== null || stale} aria-label={t("routes.removeAria", { project: projectName(route.path, masked), tool: toolNames[route.tool] || route.tool })} onClick={() => { void action.run(() => save(routes.filter((_, current) => current !== index)), () => t("routes.removed")); }}>{t("common.remove")}</button></div></td>
      </tr>) : <tr><td colSpan={4} className="empty">{t("routes.empty")}</td></tr>}</tbody>
    </table>
    {draft && <form className="rule-form" onSubmit={event => {
      event.preventDefault();
      if (!valid || stale) return;
      const route: ProjectRoute = { ...draft, path: draft.path.trim(), accountId: draft.mode === "pinned" ? draft.accountId : null, model: draft.mode === "unmanaged" ? null : draft.model?.trim() || null };
      const next = editing === null ? [...routes, route] : routes.map((value, index) => index === editing ? route : value);
      void action.run(() => save(next), () => t("routes.saved"));
    }}>
      <fieldset className="form-fields" disabled={!online || action.pending}>
        <legend>{editing === null ? t("routes.form.new") : t("routes.form.edit")}</legend>
        <label>{t("routes.form.folder")}<div className="input-with-button"><input required value={draft.path} onChange={event => setDraft({ ...draft, path: event.target.value })} placeholder={t("form.absolutePath")} spellCheck={false} /><button type="button" onClick={() => { void action.run(async () => { const path = await chooseDirectory(); if (path) setDraft({ ...draft, path }); }); }}>{t("common.chooseFolder")}</button></div></label>
        <div className="form-columns"><label>{t("routes.form.scope")}<select value={draft.scope} onChange={event => setDraft({ ...draft, scope: event.target.value === "repository" ? "repository" : "directory" })}><option value="directory">{t("routes.form.scope.directory")}</option><option value="repository">{t("routes.form.scope.repository")}</option></select></label><label>{t("common.tool")}<select value={draft.tool} onChange={event => setDraft({ ...draft, tool: event.target.value, accountId: null, model: null })}><option value="claude">Claude Code</option><option value="codex">Codex</option>{!["claude", "codex"].includes(draft.tool) && <option value={draft.tool}>{toolNames[draft.tool] || draft.tool}</option>}</select></label></div>
        <p className="field-help">{draft.scope === "repository" ? t("routes.form.scopeHelp.repository") : t("routes.form.scopeHelp.directory")}</p>
        <label>{t("routes.form.mode")}<select value={draft.mode} onChange={event => { const mode = event.target.value === "unmanaged" ? "unmanaged" : event.target.value === "automatic" ? "automatic" : "pinned"; setDraft({ ...draft, mode, accountId: mode === "pinned" ? draft.accountId : null, model: mode === "unmanaged" ? null : draft.model }); }}><option value="pinned">{t("routes.form.mode.pinned")}</option><option value="automatic">{t("routes.form.mode.automatic")}</option><option value="unmanaged">{t("routes.rule.unmanaged")}</option></select></label>
        {draft.mode === "pinned" && <label>{t("routes.form.account")}<select required value={draft.accountId || ""} onChange={event => setDraft({ ...draft, accountId: event.target.value || null })}><option value="">{t("routes.form.chooseAccount")}</option>{draft.accountId && !selectedAccount && <option value={draft.accountId} disabled>{t("routes.form.disconnectedAccount")}</option>}{toolAccounts.map(account => <option key={account.id} value={account.id} disabled={!account.canLaunch || !account.enabled}>{routeAccountName(account, masked)} · {privacyText(account.label, masked)}{account.canLaunch && account.enabled ? "" : ` · ${t("account.launchRestricted")}`}</option>)}</select><span className="field-help">{t("routes.form.accountHelp")}</span></label>}
        {draft.mode !== "unmanaged" && <label>{t("routes.form.model")}<input value={draft.model || ""} onChange={event => setDraft({ ...draft, model: event.target.value || null })} placeholder={t("routes.form.modelPlaceholder")} spellCheck={false} /></label>}
      </fieldset>
      {draft.mode === "unmanaged" && <p className="gate-reason">{t("routes.form.unmanagedWarning")}</p>}
      {duplicate && <p className="gate-reason" role="alert">{t("routes.form.duplicate")}</p>}
      {stale && <p className="gate-reason" role="status">{t("routes.form.stale")}</p>}
      <div className="row-actions"><span className="hint" /><button type="button" className="button" disabled={action.pending} onClick={() => { setDraft(null); setEditing(null); setBase(policy); action.clear(); }}>{t("common.cancel")}</button><button className="button primary" type="submit" disabled={!online || action.pending || !valid || stale}>{action.pending ? <Busy /> : t("routes.form.save")}</button></div>
    </form>}
    {!draft && <div className="row-actions"><span className="hint">{t("routes.hint")}</span><button type="button" className="button" disabled={!online || action.pending} onClick={() => { action.clear(); setBase(policy); setEditing(null); setDraft({ path: "", scope: "directory", tool: "claude", mode: "pinned", accountId: null, model: null }); }}>{t("routes.add")}</button></div>}
    <ActionFeedback error={action.error} message={action.message} />
  </div>;
}
