import { useState } from "react";
import { AlertCircle } from "lucide-react";
import { rpc, setHubAccountEnabled } from "./api";
import type { HubAccount, HubStatus } from "./api";
import { ActionFeedback, Badge, Busy, Dot, Modal, Switch } from "./components";
import { ProviderLoginDialog } from "./LoginDialog";
import { loginProviderOf } from "./login";
import type { LoginRequest } from "./login";
import { bucketState, canonicalProvider, nextReset, privacyText, providerNames, relativeTime, toolNames, useAction } from "./state";
import { ompLoginNotRemoved, removeWarnings } from "./account-remove";
import type { RemoveResult } from "./account-remove";
import type { Account, AccountQuotaSummary, Snapshot } from "./types";
import { canRelogin, choiceLabel } from "./overview";
import { ApiKeysDialog } from "./ApiKeys";
import { apiAccounts } from "./api-credit";
import { keyCreditView } from "./credit-view";
import { accountGroups, apiKeyCounts, hubAccountName } from "./connections";
import type { AccountGroup } from "./connections";
import { hubAccountView, remoteHubAccounts } from "./hub";
import { RowMenu } from "./RowMenu";
import type { RowMenuItem } from "./RowMenu";
import { t } from "./i18n";

export function accountState(account: Account, staleAfter: number, summary?: AccountQuotaSummary): { label: string; tone: string } {
  if (!account.canLaunch) return account.authStatus === "auth-required" ? { label: t("account.loginRequired"), tone: "warning" } : account.authStatus === "error" ? { label: t("account.authError"), tone: "warning" } : { label: t("account.launchRestricted"), tone: "neutral" };
  if (!account.enabled) return { label: t("allocation.excluded"), tone: "neutral" };
  // 서비스가 매 스냅샷마다 다시 계산한 값이라 한도가 리셋되면 이 배지는 바로 사라진다.
  if (summary?.kind === "credits" || summary?.kind === "extra") return { label: t(summary.kind === "credits" ? "usage.verdict.credits" : "usage.verdict.extra"), tone: "warning" };
  const exhausted = account.buckets.filter(bucket => bucketState(bucket, staleAfter) === "exhausted");
  if (exhausted.length) {
    const reset = nextReset(exhausted, staleAfter);
    const hint = summary?.extraUsage ? (summary.extraUsage.limitReached ? "" : ` · ${t("usage.extra.hint")}`) : summary?.credits ? ` · ${t("usage.credits.hint")}` : "";
    return { label: `${t("account.exhausted")}${reset ? ` · ${relativeTime(reset, true)}` : ""}${hint}`, tone: "bad" };
  }
  return { label: t("account.ready"), tone: "good" };
}

function groupName(group: AccountGroup): string {
  return group.tool ? toolNames[group.tool] : providerNames[canonicalProvider(group.provider)] ?? group.provider;
}

/// 연결 → 계정. Claude·Codex 구독 계정을 한 패널에 도구별로 모으고, 줄마다 로그인이 있는 곳(이 기기·허브)을 꼬리표로 보인다.
/// 이 기기 줄은 [다시 로그인]·[연결 해제]를 `⋯` 메뉴에 두고, 허브 줄의 로그인·해제는 허브 기기에서 한다. 마지막 줄은 API 키 관리 진입점이다.
export function AccountsTab({ snapshot, masked, online, hub, onHubStatus, onReload, onAdd }: {
  snapshot: Snapshot; masked: boolean; online: boolean; hub: HubStatus | null; onHubStatus: (status: HubStatus) => void; onReload: () => Promise<void>; onAdd: (tool: string) => void;
}) {
  const [login, setLogin] = useState<LoginRequest | null>(null);
  const [removing, setRemoving] = useState<Account | null>(null);
  const [removeOmpLogin, setRemoveOmpLogin] = useState(false);
  const [ompLoginFailed, setOmpLoginFailed] = useState(false);
  const [keysOpen, setKeysOpen] = useState(false);
  const rowAction = useAction();
  const removeAction = useAction();
  const remote = remoteHubAccounts(hub);
  const groups = accountGroups(snapshot.accounts, remote);
  const hubAware = hub?.role === "device";
  const keys = apiAccounts(snapshot.accounts);
  const keyCounts = apiKeyCounts(snapshot.accounts);
  const unsetKeys = keys.filter(key => keyCreditView(snapshot, key.id, snapshot.generatedAt).state === "unset").length;
  const keySummary = [keyCounts.claude > 0 ? `Claude ${keyCounts.claude}` : "", keyCounts.codex > 0 ? `Codex ${keyCounts.codex}` : "", unsetKeys > 0 ? t("connect.api.unset", { count: unsetKeys }) : ""].filter(Boolean).join(" · ") || t("apiKey.empty");
  const relogin = (account: Account) => {
    const provider = loginProviderOf(account);
    if (provider) setLogin({ provider, accountId: account.id, accountName: account.email ?? account.label, workspace: account.organization });
  };
  // 확인 창·결과 문구의 이름. 가림 중이면 이메일 대신 같은 이름끼리 번호로 구분한다.
  const accountName = (account: Account) => privacyText(choiceLabel(account, snapshot.accounts, masked), masked);
  const toggle = (account: Account, enabled: boolean) => {
    void rowAction.run(async () => { await rpc<Account>("account.update", { id: account.id, enabled }); await onReload(); }, () => enabled ? t("policy.included") : t("policy.excluded"));
  };
  const toggleHub = (account: HubAccount, enabled: boolean) => {
    void rowAction.run(async () => { onHubStatus(await setHubAccountEnabled(account.accountKey, enabled)); }, () => enabled ? t("policy.included") : t("policy.excluded"));
  };
  const remove = (account: Account) => {
    const requestedOmpLogin = removeOmpLogin;
    void removeAction.run(
      async () => {
        setOmpLoginFailed(false);
        const result = await rpc<RemoveResult>("account.remove", { id: account.id, ompLogin: requestedOmpLogin });
        setRemoving(null); setRemoveOmpLogin(false);
        setOmpLoginFailed(ompLoginNotRemoved(requestedOmpLogin, result));
        await onReload();
        return result;
      },
      result => ompLoginNotRemoved(requestedOmpLogin, result) ? undefined : t(result.removedRoutes > 0 ? "account.remove.doneRoutes" : "account.remove.done", { name: accountName(account), count: result.removedRoutes }),
    );
  };
  const removeWarning = removing ? removeWarnings(removing, snapshot.accounts, snapshot.policy) : null;
  const localRow = (account: Account) => {
    const status = snapshot.tools.find(item => item.id === account.tool);
    const state = accountState(account, snapshot.policy.staleAfterSeconds, snapshot.quotaSummaries?.find(summary => summary.accountIds.includes(account.id)));
    const name = privacyText(account.label, masked);
    const items: RowMenuItem[] = [];
    if (canRelogin(account)) items.push({ key: "relogin", label: t("account.relogin"), ariaLabel: t("account.reloginAria", { name }), disabled: !online || !status?.installed, onSelect: () => relogin(account) });
    items.push({ key: "remove", label: t("account.remove"), ariaLabel: t("account.remove.aria", { name }), danger: true, disabled: !online || removeAction.pending, onSelect: () => { removeAction.clear(); setOmpLoginFailed(false); setRemoving(account); } });
    return <li key={account.id} className="conn-row">
      <span className="name">{name}<small>{account.email ? masked ? t("privacy.emailHidden") : account.email : t("account.noEmail")}</small></span>
      <Badge>{t("connect.origin.local")}</Badge>
      <span className="state" title={privacyText(account.reason, masked)}><Badge tone={state.tone}>{state.label}</Badge></span>
      <Switch checked={account.enabled} disabled={!online || rowAction.pending} label={t("policy.includeLabel", { name })} onChange={enabled => toggle(account, enabled)} />
      <RowMenu label={t("connect.menu.aria", { name })} items={items} />
    </li>;
  };
  const hubRow = (account: HubAccount, index: number) => {
    const view = hubAccountView(account, hub?.state ?? "pending");
    const name = hubAccountName(account.email, index, masked);
    return <li key={`hub:${account.accountKey}`} className="conn-row">
      <span className="name">{name}</span>
      <Badge tone="accent">{t("hub.tag")}</Badge>
      <span className="state"><Badge tone={view.tone}>{t(view.key)}</Badge></span>
      <Switch checked={account.enabled} disabled={!online || rowAction.pending} label={t("policy.includeLabel", { name })} onChange={enabled => toggleHub(account, enabled)} />
      <RowMenu label={t("connect.menu.aria", { name })} items={[]} />
    </li>;
  };
  return <>
    <div className="panel conn-accounts">
      {groups.map(group => {
        const status = group.tool ? snapshot.tools.find(item => item.id === group.tool) : undefined;
        const total = group.local.length + group.hub.length;
        return <section key={group.id} aria-label={groupName(group)}>
          <div className="conn-group"><Dot provider={canonicalProvider(group.provider)} /><b>{groupName(group)}</b><span>{hubAware ? t("connect.group.countHub", { total, local: group.local.length, hub: group.hub.length }) : t("connect.group.count", { total })}</span>{group.tool && status && !status.installed && <Badge>{t("tool.notInstalled")}</Badge>}</div>
          {total > 0 ? <ul className="conn-rows">{group.local.map(localRow)}{group.hub.map(hubRow)}</ul> : <div className="empty">{t("connect.noAccounts")}{group.tool && status?.installed && <> <button type="button" className="text-button" disabled={!online} onClick={() => onAdd(group.tool!)}>{t("tool.addAccount")}</button></>}</div>}
        </section>;
      })}
      <div className="conn-group"><b>{t("apiKey.title")}</b><span>{keySummary}</span><button type="button" className="button" onClick={() => setKeysOpen(true)}>{t("connect.api.manage")}</button></div>
      <ActionFeedback error={rowAction.error} message={rowAction.message} />
      {!removing && <ActionFeedback error={removeAction.error} message={removeAction.message} />}
      {!removing && ompLoginFailed && !removeAction.error && <div className="feedback" style={{ color: "var(--warning)", background: "var(--warning-tint)", borderColor: "transparent" }} role="alert"><AlertCircle size={16} /><span>{t("account.remove.ompLoginFailed")}</span></div>}
      <div className="conn-note">{t("connect.note.switch")}</div>
    </div>
    {keysOpen && <ApiKeysDialog snapshot={snapshot} masked={masked} online={online} onReload={onReload} onClose={() => setKeysOpen(false)} />}
    {login && <ProviderLoginDialog request={login} accounts={snapshot.accounts} online={online} onReload={onReload} onClose={() => setLogin(null)} />}
    {removing && <Modal title={t("account.remove.title", { name: accountName(removing) })} subtitle={t("account.remove.subtitle")} onClose={() => setRemoving(null)} busy={removeAction.pending}>
      <div className="modal-body">
        <ul className="body-copy">
          <li>{t("account.remove.forget")}</li>
          <li>{t("account.remove.files")}</li>
          <li>{t("account.remove.routes")}</li>
          <li>{t("account.remove.noAutoAdd")}</li>
          {removeWarning && removeWarning.apiKeysLeft > 0 && <li><strong>{t("account.remove.apiKeysLeft", { count: removeWarning.apiKeysLeft })}</strong></li>}
          {removeWarning?.billingDate && <li><strong>{t("account.remove.billingDate")}</strong></li>}
        </ul>
        <label className="grant-confirm"><input type="checkbox" checked={removeOmpLogin} onChange={event => setRemoveOmpLogin(event.target.checked)} /><span>{t("account.remove.ompLogin")}</span></label>
        <p className="field-help">{t("account.remove.reconnect")}</p>
        <ActionFeedback error={removeAction.error} message={null} />
      </div>
      <div className="modal-footer"><button type="button" onClick={() => setRemoving(null)} disabled={removeAction.pending}>{t("common.cancel")}</button><button type="button" className="danger-button" onClick={() => remove(removing)} disabled={!online || removeAction.pending}>{removeAction.pending ? <Busy /> : t("account.remove.confirm")}</button></div>
    </Modal>}
  </>;
}
