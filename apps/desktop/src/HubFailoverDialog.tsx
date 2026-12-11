import { useEffect, useState } from "react";
import { answerHubFailover, hubStatus } from "./api";
import type { HubFailover } from "./api";
import { ActionFeedback, Busy, Modal } from "./components";
import { useAction, useWindowVisible } from "./state";
import { t } from "./i18n";

/// 허브가 2분 넘게 닿지 않을 때 "이 기기 로그인으로 전환할까요?"를 묻는 대화상자.
/// 판단은 서비스가 한다(`hub.status`의 `failover`). 화면은 `ask`일 때만 띄우고 답을 보낸다.
/// 창이 보일 때만 허브 상태를 읽는다. 창이 숨어 있으면 트레이가 시스템 알림을 보내고 창을 띄운다(그 뒤 여기서 묻는다).
/// 허브에 붙지 않은 기기에서는 첫 응답이 `role: none`이라 더 읽지 않는다.
const POLL_MS = 10_000;

export function hubFailoverPrompt(failover: HubFailover | undefined): boolean {
  return failover === "ask";
}

export function HubFailoverDialog({ online, onChanged }: { online: boolean; onChanged: () => void }) {
  const visible = useWindowVisible();
  const [failover, setFailover] = useState<HubFailover | undefined>();
  /// 이 창에서 사용자가 닫기(X·Esc)로 미뤄 둔 장애. 답을 보내지 않고 이 장애가 끝날 때까지만 숨긴다.
  const [dismissed, setDismissed] = useState(false);
  const action = useAction();

  useEffect(() => {
    if (!visible || !online) return;
    let active = true;
    const load = () => {
      if (document.hidden) return;
      hubStatus().then(status => {
        if (!active) return;
        // 허브에 붙지 않은 기기는 응답이 바로 오고(파일 하나 확인) 허브를 조회하지 않는다.
        const next = status.role === "device" ? status.failover : undefined;
        setFailover(next);
        if (next !== "ask") setDismissed(false);
      }).catch(() => { if (active) setFailover(undefined); });
    };
    load();
    const timer = window.setInterval(load, POLL_MS);
    return () => { active = false; window.clearInterval(timer); };
  }, [visible, online]);

  if ((!hubFailoverPrompt(failover) || dismissed) && !action.pending) return null;
  const answer = (useLocal: boolean) => {
    void action.run(async () => {
      try {
        const status = await answerHubFailover(useLocal);
        setFailover(status.failover);
      } finally {
        onChanged();
      }
    });
  };
  return <Modal title={t("hub.failover.title")} subtitle={t("hub.failover.subtitle")} onClose={() => setDismissed(true)} busy={action.pending}>
    <div className="modal-body">
      <p className="field-help">{t("hub.failover.local")}</p>
      <p className="field-help warning-text">{t("hub.failover.caution")}</p>
    </div>
    <ActionFeedback error={action.error} message={null} />
    <div className="modal-footer">
      <button type="button" disabled={action.pending} onClick={() => answer(false)}>{t("hub.failover.wait")}</button>
      <button type="button" className="primary" disabled={action.pending} onClick={() => answer(true)}>{action.pending ? <Busy /> : t("hub.failover.useLocal")}</button>
    </div>
  </Modal>;
}
