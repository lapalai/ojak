//! 로컬 사용량 화면 명령. 기록 해석·색인·집계는 `aam-usage` crate가 한다(서비스의 허브 업로더와 같은 코어).

use aam_protocol::{ApiError, Paths};
use aam_usage::LocalUsageReport;

/// `sinceMs`는 포함, `untilMs`는 제외(Unix ms), `sinceMs`가 null이면 전체 기간.
/// 호출마다 읽는 양에 상한이 있고 남은 일은 `scanning`으로 알린다. 기간을 바꿔도 기록 파일을 다시 읽지 않는다.
#[tauri::command]
pub async fn local_usage(since_ms: Option<i64>, until_ms: i64) -> Result<LocalUsageReport, ApiError> {
    if until_ms < 0 {
        return Err(ApiError::new("INVALID_PARAMS", "조회 기간을 확인해 주세요."));
    }
    let paths = Paths::discover().map_err(|e| ApiError::new("PATH_ERROR", e.to_string()))?;
    tauri::async_runtime::spawn_blocking(move || aam_usage::report(&paths, since_ms, until_ms))
        .await
        .map_err(|_| ApiError::new("INTERNAL_ERROR", "로컬 사용량 조회 중 오류가 발생했습니다."))
}
