/// 프로세스 종료를 확인하지 못해 자리가 잡힌 채 남은 세션 상태. 이때만 [자리 해제]를 보여 준다(서비스가 `lease.reclaim`에서 다시 검사한다).
export function canReclaim(state: string | null): boolean {
  return state === "SUSPECT" || state === "ORPHANED";
}
