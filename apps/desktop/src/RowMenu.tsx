import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

export interface RowMenuItem {
  key: string;
  label: string;
  /// 항목 이름에 계정 이름까지 넣어야 할 때(스크린 리더용). 없으면 `label`을 읽는다.
  ariaLabel?: string;
  danger?: boolean;
  disabled?: boolean;
  onSelect: () => void;
}

/// 줄 끝의 `⋯` 메뉴. 키보드(Enter·Space·↓)로 열고, ↑↓로 항목을 옮기며, Esc·바깥 클릭·스크롤·창 크기 변경으로 닫힌다.
/// 패널의 `overflow: hidden`·컨테이너 쿼리 영역에 잘리거나 밀리지 않게, 메뉴는 가장 가까운 대화상자(없으면 body)에 `position: fixed`로 그린다.
/// 대화상자 밖에 그리면 최상위 레이어의 대화상자 뒤로 숨기 때문이다. 항목이 없으면 자리만 지킨다.
/// 항목을 고르면 먼저 `⋯` 버튼으로 초점을 돌려놓고 실행한다. 대화상자가 열릴 때 기억하는 "이전 초점"이 사라진 항목이 아니라 이 버튼이 되게 하려는 것이다.
export function RowMenu({ label, items }: { label: string; items: RowMenuItem[] }) {
  const [open, setOpen] = useState(false);
  const [place, setPlace] = useState<{ top: number; left: number } | null>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  const menuId = useId();
  const enabledItems = () => Array.from(menu.current?.querySelectorAll<HTMLButtonElement>("button[role=menuitem]:not(:disabled)") ?? []);
  const close = (restoreFocus: boolean) => { setOpen(false); if (restoreFocus) trigger.current?.focus(); };

  useLayoutEffect(() => {
    if (!open) { setPlace(null); return; }
    const anchor = trigger.current?.getBoundingClientRect();
    const size = menu.current?.getBoundingClientRect();
    if (!anchor || !size) return;
    const margin = 8;
    const left = Math.max(margin, Math.min(anchor.right - size.width, window.innerWidth - size.width - margin));
    const below = anchor.bottom + 4;
    const top = below + size.height + margin > window.innerHeight ? Math.max(margin, anchor.top - size.height - 4) : below;
    setPlace({ top, left });
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const dismiss = () => setOpen(false);
    const onPointer = (event: MouseEvent) => {
      const target = event.target instanceof Node ? event.target : null;
      if (target && (menu.current?.contains(target) || trigger.current?.contains(target))) return;
      setOpen(false);
    };
    document.addEventListener("mousedown", onPointer);
    document.addEventListener("scroll", dismiss, true);
    window.addEventListener("resize", dismiss);
    return () => { document.removeEventListener("mousedown", onPointer); document.removeEventListener("scroll", dismiss, true); window.removeEventListener("resize", dismiss); };
  }, [open]);

  // 자리가 정해진 뒤 첫 항목으로 초점을 옮긴다(자리 잡기 전에 옮기면 화면이 튄다).
  const placed = place !== null;
  useEffect(() => { if (open && placed) enabledItems()[0]?.focus(); }, [open, placed]);

  if (items.length === 0) return <span aria-hidden="true" />;
  const onMenuKey = (event: React.KeyboardEvent) => {
    if (event.key === "Escape") { event.preventDefault(); event.stopPropagation(); close(true); return; }
    if (event.key === "Tab") { setOpen(false); return; }
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp" && event.key !== "Home" && event.key !== "End") return;
    event.preventDefault();
    const list = enabledItems();
    if (list.length === 0) return;
    const index = list.indexOf(document.activeElement as HTMLButtonElement);
    const next = event.key === "Home" ? 0 : event.key === "End" ? list.length - 1 : event.key === "ArrowDown" ? (index + 1) % list.length : (index - 1 + list.length) % list.length;
    list[next].focus();
  };
  return <>
    <button type="button" ref={trigger} className="conn-more" aria-label={label} aria-haspopup="menu" aria-expanded={open} aria-controls={open ? menuId : undefined}
      onClick={() => setOpen(value => !value)}
      onKeyDown={event => { if (event.key === "ArrowDown" && !open) { event.preventDefault(); setOpen(true); } else if (event.key === "Escape" && open) { event.preventDefault(); event.stopPropagation(); setOpen(false); } }}>⋯</button>
    {open && createPortal(<div ref={menu} id={menuId} className="conn-menu" role="menu" aria-label={label} onKeyDown={onMenuKey} style={place ? { top: place.top, left: place.left } : { top: 0, left: 0, visibility: "hidden" }}>
      {items.map(item => <button key={item.key} type="button" role="menuitem" className={item.danger ? "danger-button" : undefined} disabled={item.disabled} aria-label={item.ariaLabel}
        onClick={() => { close(true); item.onSelect(); }}>{item.label}</button>)}
    </div>, trigger.current?.closest("dialog") ?? document.body)}
  </>;
}
