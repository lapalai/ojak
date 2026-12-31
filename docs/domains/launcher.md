# launcher (`crates/launcher`)

## 개요
`aam` 바이너리 하나가 clap CLI, argv0 기반 `claude`/`codex` shim, Claude process wrapper를 겸한다. 관리 실행의 lease 수명주기를 돌리고, LaunchAgent·shim·zsh PATH 설치를 맡는다.

## 실행 모드 (`crates/launcher/src/main.rs:789-856`)
1. `--claude-process-wrapper` / `--claude-native-exec` → Claude 자기 재실행 검증 (`crates/launcher/src/lib.rs:1145-1256`)
2. argv0이 `claude`/`codex`(Unix symlink) 또는 `--shim claude|codex`(Windows `.cmd` shim) → `inspect_cli` 우회 확인 후 `run_cli`
   - Windows shim은 launcher `.exe` 복사본이었으나, 원본과 이름이 같은 서명 없는 `claude.exe`를 Defender가 `Behavior:Win32/Execution.A!ml`로 격리해 배치 파일로 바꿨다. 설치·업데이트 때 남은 앱 소유 `.exe` 복사본을 지운다. `aam.cmd`는 launcher를 그대로 부르고, `claude.cmd`·`codex.cmd`만 `--shim`을 붙인다. 배치는 OEM 코드 페이지로 읽히므로 사용자 폴더는 `%LOCALAPPDATA%` 등으로 적고, 나머지 경로가 ASCII가 아니면 `SHIM_PATH_UNSUPPORTED`로 멈춘다.
3. 그 외 → `aam <command>`
- `main`이 `ApiError`를 받으면 stderr에 `aam: <메시지> (<코드>)`를 쓰고 exit 1로 끝낸다(`crates/launcher/src/main.rs:847-854`). `AAM_HOLD_ON_ERROR`가 설정돼 있으면 종료 전에 Enter 입력을 기다린다. 데스크톱이 Windows에서 새 콘솔 창으로 `aam`을 열 때 이 변수를 넣어(`apps/desktop/src-tauri/src/main.rs:604`) 창이 닫히기 전에 오류를 읽게 한다.

## 명령 (`crates/launcher/src/main.rs:30-133`)
`status`, `doctor`, `refresh`, `explain --tool`, `run <claude|codex> [-- native args]`, `continue [--tool] [--session] [--account] [-- native args]`, `account {add, login, remove [--omp-login], settings-preview, api-key {add, remove}}`, `session release <SESSION_ID>`, `service {install, uninstall, stop, restart, status}`, `integration {install, uninstall, refresh-extensions, extend --tool}`, `omp-broker|omp-bridge {status, connect, disconnect}`(+ `omp-bridge check-models`, `omp-bridge update-omp`), `omp-observer {status, install, uninstall}`, `takeover {list, adopt, release}`, `setup [--status|--check|--with-omp]`, `shell {install, uninstall}`, `deactivate [--dry-run]`. 숨은 명령은 앱이 쓰는 `provider-login`(아래 절)과 Windows 전용 `installer`·`omp-observer write`다.
`omp-bridge check-models`는 별도의 읽기 전용 JSON 명령이다. 현재 omp 카탈로그와 fallback 시작 키를 대조하고 `{modelFallback,unknownSources}`를 반환한다. 연결이나 서비스 재시작 없이 실행하며, 카탈로그 조회 실패는 오류로 알린다. 검사 범위는 [omp-bridge](omp-bridge.md#연결-흐름)를 따른다.
`omp-bridge update-omp`는 omp 전용 채널의 공개 릴리스(태그 `omp-vX.Y.Z-ojak.N`, `/releases?per_page=30` 한 페이지에서 가장 높은 유효 버전, manifest 버전=태그 버전, `/releases/latest`는 읽지 않음)의 `omp-compatible-v2.json`·`omp-v2-*`로 omp를 교체한다. 실행 중 서비스 버전이 manifest의 `minimumOjakService` 이상일 때만 설치하며(모르거나 낮으면 아무것도 받지 않고 거절), 크기·SHA-256 검증·백업·`--version` 확인·실패 시 rollback을 거친다. Windows에서 omp가 파일을 쥐고 있으면 닫지 않고 거절한다. 구현은 `crates/launcher/src/omp_update.rs`, 규칙은 [omp-bridge](omp-bridge.md#수정본-재현과-빌드-범위)를 따른다.
- `update-omp`는 **Ojak 수정본 omp 전용**이다(0.31.0). 설치된 omp가 원본이면 수정본이 더 새로워 보여도 바꾸지 않고 `upToDate`로 끝난다(원본은 `omp update`로 올린다). 원본을 수정본으로 바꾸려면 `--force`를 쓴다. omp 계정 연결과 확장 갱신은 omp 버전을 검사하지 않는다.
- 업데이트 결과의 `available`·`outcome`은 **Ojak 호환 채널 기준**이다. `upstreamVersion`과 `upstreamStatus(current|compatibility-pending|unknown)`·`upstreamNotice`는 원본 최신판을 별도로 알려 준다. 원본 최신 stable 기반이 호환판보다 높으면 검증·공개 대기를 명시하고, 원본 조회 실패는 `unknown`으로 표시한다. 이 조회는 최대 10초의 안내용이며 실패해도 검증된 호환판 설치를 실패시키거나 원본 바이너리로 우회하지 않는다.

## 관리 실행 흐름 (`crates/launcher/src/lib.rs`)
shim → `route.resolve` → `lease.acquire`(PREPARED) → 실행 계획·identity 재확인(`IDENTITY_MISMATCH`) → `lease.starting` → supervisor로 spawn → `lease.started` → 10초 heartbeat → release/abort.
- `lease.starting` 응답이 유실돼도 spawn을 재시도하거나 예약을 돌려주지 않는다 (`crates/launcher/src/lib.rs:889-905`).
- Claude 새 세션에는 `--session-id`를 항상 붙인다.
- 자기 재실행은 계정의 현재 해석 경로 또는 `AAM_CLAUDE_ROOT_PROGRAM`(세션을 시작한 실행 파일)과 같아야 한다. 세션 도중 `claude install`로 버전이 바뀌어도 기존 세션이 끊기지 않게 하기 위함.
- 격리 프로필은 실행 직전 `adapters::share_extensions`로 기본 폴더의 확장을 연결한다. Codex(`~/.codex`)는 `skills`·`agents`·`rules`·`plugins`·`prompts`·`AGENTS.md`·`hooks.json`을 연결하고 config.toml에 `plugins`·`marketplaces`·`mcp_servers`·`hooks`·`notify`·`features`만 옮긴다(`shell_environment_policy`·모델·프로젝트 신뢰·`auth.json`은 제외). Claude는 `~/.claude`의 `skills`·`agents`·`commands`·`plugins`·`hooks`·`output-styles`·`CLAUDE.md`를 symlink로 연결하고(이미 링크면 그대로, 내용 있는 폴더는 `backups/<이름>.before-shared-<ms>`로 옮김), settings.json에는 `enabledPlugins`·`extraKnownMarketplaces`·`hooks`·`statusLine`만 복사한다(기본에서 빠지면 프로필에서도 제거). `env`·인증 키·`.claude.json`(로그인·신뢰)은 복사하지 않는다. 합친 설정도 기존 `check_settings`를 거친다. 실패는 경고만 하고 실행은 계속한다. Windows는 symlink 권한 문제로 폴더 연결 없이 설정 키만 옮긴다.
- Claude MCP: 관리 실행마다 `adapters::prepare_shared_mcp`가 기본 `~/.claude.json`의 user·local MCP 서버만 담은 임시 파일(`AAM_HOME/mcp/`)을 만들고 `plan.args`에 `--mcp-config=<파일>`을 붙인다. `arguments::wants_shared_mcp`는 실제 `--strict-mcp-config`·`--safe-mode` 플래그를 제외하되 옵션 값이나 `--` 뒤 문장을 플래그로 오인하지 않는다. 파일은 `run_once` 동안 유지하고 정상 종료 때 지운다. 강제 종료 후 남은 비공개 파일은 살아 있는 native 프로세스가 쓸 수 있어 자동 삭제하지 않는다. 인수에만 있고 환경 변수에는 없으므로 Claude 자기 재실행(`CLAUDE_CODE_PROCESS_WRAPPER`)은 원래 인수를 유지하고 관리 실행 밖으로 새어 나가지 않는다. 자동 이어가기는 새 계정에 맞춰 다시 만든다. 사용자가 `--mcp-config`를 직접 주는 것은 계속 `AUTH_OVERRIDE_CONFLICT`다. 자세한 우선순위·제외 규칙은 [adapters](adapters.md#claude-mcp-공유-srcshared_mcprs-0240).
- 관리 실행은 자식에게 `AAM_PARENT_SESSION_ID`·`AAM_PARENT_CAPABILITY`를 넘긴다. 이 값을 물려받은 셸이 부모 native의 자손이 아니면(관리 세션 안에서 띄운 터미널 앱·tmux 서버가 퍼뜨린 경우), 서비스가 `PARENT_SESSION_UNKNOWN`(acquire) 또는 `PARENT_PROCESS_UNVERIFIED`(starting)를 명시적으로 돌려줄 때만 예약을 풀고, 두 변수를 지운 뒤 부모 없이 한 번 다시 배정한다. native spawn 전 단계라 spawn 재시도 금지와 충돌하지 않는다. 진짜 자손은 그대로 부모 계정을 쓴다.
- 터미널(stdout·stderr가 모두 TTY)에서 관리 실행이 시작되면 stderr에 고른 계정 이름을 한 줄 적는다. 고정·한도 전환·수동 계정 불가일 때만 이유를 붙인다. 이메일은 `ui-settings.json`의 `privacy`가 `visible`일 때만 넣고, 없으면 가린다. 스크립트에는 이 줄을 찍지 않는다.
- 자동 이어가기(`auto_continue.rs`, `handoff.rs`): stdin·stdout·stderr가 TTY인 최상위 Claude/Codex 대화형 실행만 감시한다. 공식 기록의 하드 한도 소진을 확인하면 1.5초 저장 대기 → 소유 프로세스 트리 종료 → `lease.release`의 `EXITED`와 같은 native ID 확인 → `continue_elsewhere`로 다른 계정 배정·기록 복사·재개를 반복문으로 수행한다. Unix는 SIGTERM 뒤 최대 6초 후 SIGKILL, Windows는 이 실행의 named Job만 종료한다. 사용자 중단·정상 종료·일반 오류·사용량 스냅샷의 100%만으로는 전환하지 않는다. 이미 방문한 identity는 제외하며 최대 8회다. 한도 때문에 옛 프로세스를 멈춘 뒤 다음 단계(배정·기록 복사·재개)가 실패하면 `handoff::failed_midway`가 오류 끝에 "이 대화는 지금 멈춰 있어요 … `aam continue`로 이어 갈 수 있어요"를 덧붙인다(`run_inner`가 첫 이동 뒤의 모든 오류에 적용, 이미 `aam continue` 안내가 있으면 그대로).
- 감지: Claude는 정확한 대화 파일의 synthetic assistant `isApiErrorMessage`, `error:rate_limit`, HTTP 429, `quotaLimits.status:rejected`와 추가 사용량으로 이어지지 않는 조건을 요구한다. Codex는 자기 프로세스 트리가 쓰기로 연 주 스레드 rollout의 `event_msg/task_complete/error.codex_error_info:usage_limit_exceeded`만 쓴다. 실행 전 파일 길이·identity 기준선, 기록 시각, 파일 교체·축소·부분 줄·모호한 writer를 검사한다. 프롬프트·화면 문자열은 감지 근거가 아니다.
- 비대화형·파이프·중첩·임시 실행과 안전하게 전달할 수 없는 옵션은 자동 재개하지 않는다. 권한·sandbox 등 안전한 옵션은 유지하되 처음 입력한 프롬프트·첨부·새 대화 생성 옵션은 반복하지 않는다. 감지 형식은 Claude Code 2.1.296 실기록, Codex 0.154.0 기록 구조 및 공식 `UsageLimitExceeded` 타입에 근거한다. Codex 실제 한도 소진 기록은 확보하지 못했으므로 공급자 실계정 소진 검증과 fixture 검증을 구분한다.
- 0.8.0 검증: Mac 실제 `aam-service`·`aam` + 모의 native CLI의 PTY 실행에서 두 도구 모두 입력 없이 한도 감지 → 이전 실행 종료 → 동일 대화 ID 복사·다른 계정 재개, 두 번째 계정도 소진되면 되돌아가지 않고 `HANDOFF_NO_ACCOUNT`로 종료함을 확인했다. Windows launcher/protocol 테스트와 실제 Job의 루트·자손 강제 종료/정상 종료 구분 회귀 테스트도 통과했다. Windows 전체 계정 전환과 실제 공급자 계정 소진은 종단 검증하지 않았다. 설치본 교체·공개 배포는 하지 않았다.
- Claude API 크레딧 실행(0.18.0, [스펙](../specs/2026-10-30-api-credit-fallback.md)): 서비스가 `LeaseGrant.api_credit_fallback`(계정 `tool:"api"`)을 주면 `prepare_api_credit`이 구독 프로필·native identity probe 대신 아래 순서로 준비한다. ① `aam_adapters::check_api_credit_env()`(부모 환경의 인증·엔드포인트 재정의가 있으면 키를 읽기 전에 `AUTH_OVERRIDE_CONFLICT`) ② `check_native_auth_context`(기본 `~/.claude` 설정 검사) ③ `api_credit::load_key`(없으면 `API_KEY_MISSING`) ④ `build_api_credit_plan`이 키의 `identity_key` 지문을 계정과 대조(`IDENTITY_MISMATCH`)하고 등록된 원본 CLI 경로만 쓴다. 자식 env는 `PATH`와 `ANTHROPIC_API_KEY`뿐이고 `CLAUDE_CONFIG_DIR`는 넣지 않는다. 키는 부모 환경·로그·오류에 남기지 않는다.
- 키 grant가 대화형 실행(`intent.non_interactive == false`)에 오면 `abort(..."api-credit-interactive-refused")`로 lease를 풀고 실행하지 않는다(`INVALID_PARAMS`). 실행이 끝나면 `apiCredit.record`를 `usage:null`로 보내 금액에 넣지 못한 요청으로 센다(stdout을 가로채지 않음). 기록 실패는 경고만 하고 다른 키·계정으로 재시도하지 않는다. 안내 줄은 `LaunchNotice::ApiCredit`("Claude 구독 한도를 모두 써서 등록한 API 키(월 API 크레딧)로 실행해요 …auto-reload…")이며 `grant.api_credit_fallback`이 크레딧·extra usage 안내보다 먼저다.
- CLI `aam account api-key add --label <이름> --confirm-no-auto-reload`: 키는 argv·환경이 아니라 표준 입력(터미널이면 입력 숨김, 파이프면 첫 줄, macOS `pbpaste | aam …`)으로만 받고 `account.apiKeyAdd`로 보낸다. 확인 플래그가 없으면 `API_CREDIT_CONFIRM_REQUIRED`. `aam account api-key remove <ID>`는 키 계정(`tool:"api"`)인지 확인한 뒤 `account.remove`를 부르고 OS 보안 저장소(macOS Keychain·Windows Credential Manager)의 키 삭제를 확인한다(Console의 키는 그대로). 출력에 키 값은 나오지 않는다.

## 연결 확장 (`extend_integration`)
- 설치 스크립트는 계정이 없을 때 `aam integration install`을 돌리므로 그때는 `aam` shim만 생긴다. 계정 등록이 끝나면(`aam account login`·`aam account add`·앱의 `account.register`) 연결 기록(integration.json)이 있을 때만 `aam integration extend --tool <도구>`로 새로 실행 가능해진 도구의 shim을 더한다. 서비스 시작 직후 도구 탐지가 끝나지 않았으면 최대 20초 기다린다. 연결을 설치한 적이 없으면 아무것도 바꾸지 않는다.

## 앱 로그인 작업 (`src/provider_login.rs`, `aam provider-login`)
- 앱(Tauri)이 시작하는 숨은 하위 명령. `--provider anthropic|openai-codex|xai-oauth|google-antigravity [--account <Ojak 계정 ID> | --label <이름> [--settings-digest <d>]]`. stdout은 한 줄에 JSON 하나이고 매번 전체 상태 `{state,accountId,identity,error,sync}`다. 끝나는 줄은 정확히 하나(succeeded|failed|canceled)이며 종료 코드는 0/1/130. 인증 주소·토큰·omp 원문 오류는 출력하지 않는다. `state`: starting → waiting → verifying → syncing → 끝.
- 취소: stdin 닫힘(앱 종료·충돌 포함), `{"type":"cancel"}` 한 줄, SIGTERM. 이 작업이 시작한 프로세스 그룹(Windows는 kill-on-close Job)만 SIGTERM→3초→SIGKILL로 끝내고, 아직 등록하지 않은 새 프로필만 지운다. 등록(`account.register`)이 끝난 뒤의 취소는 프로필과 로그인을 그대로 두고 취소만 알린다.
- Claude·Codex: 공식 `claude auth login`·`codex login`을 격리 프로필에서 연다(`enrollment_plan`/`relogin_plan` 재사용). 등록 전에 공식 CLI로 확인한 identity가 대상 계정과 다르면 `ACCOUNT_MISMATCH`로 끝내고 등록하지 않는다. 만료된 omp 전용 계정(`tool=omp`)을 고르면 omp 계정 ID를 native ID로 쓰지 않고 새 관리 프로필에 로그인한 뒤 `aam_adapters::same_login`(이메일 + 워크스페이스)으로만 대조한다.
- xAI·Gemini: `omp --mode rpc --no-ui`를 자식으로 띄워 `{"type":"login","providerId":…}`를 보낸다(문서화된 RPC 로그인). omp가 `open_url`로 준 주소는 https와 공급자 허용 호스트(xAI `x.ai`·`grok.com`, Google `accounts.google.com`, 포트·userinfo 없음)일 때만 기본 브라우저로 연다. 끝나면 broker 스냅샷에서 이번 로그인 이후(`authorizedAt`)의 비밀 없는 항목 하나를 `omp_credential_identity`로 identity로 바꿔 확인하고, 다시 로그인이면 대상 omp 관측 계정의 identity와 같을 때만 성공한다.
- Antigravity가 omp 로그인 목록에서 제외돼 RPC가 `Unknown OAuth provider`를 반환하면 `ANTIGRAVITY_LOGIN_UNAVAILABLE`, 직접 입력 요청이면 `ANTIGRAVITY_INTERACTIVE_LOGIN`으로 종료한다. 둘 다 재시도할 수 없으며 Ojak이 공급자 정지를 풀거나 사용자 대신 위험 고지에 동의하지 않는다.
- 성공은 반영 확인 뒤에만: `quota.refresh` 완료 시각이 로그인 뒤여야 한다. native는 `authenticated`·`canLaunch`·`preflight-verified`를 모두 요구하고, omp는 이번에 로그인한 identity와 일치하며 인증 오류 없이 로그인 뒤 관측된 `OMP usage` 한도가 있어야 한다. 브릿지가 켜져 있으면 해당 게이트웨이(`bridge.status`의 `gateways[].accountKey`)가 실행 중일 때 `sync: synced`. 브릿지를 꺼 둔 경우 `sync: disabled`. 150초 안에 못 맞추면 `LOGIN_SYNC_TIMEOUT`(로그인은 저장됨).
- 오류 코드: `ACCOUNT_MISMATCH`, `LOGIN_TIMEOUT`(10분), `LOGIN_FAILED`, `LOGIN_SYNC_TIMEOUT`, `OMP_LOGIN_UNVERIFIED`, `OMP_SYNC_UNAVAILABLE`, `BROWSER_OPEN_FAILED`, `ACCOUNT_NOT_FOUND`, `INVALID_PARAMS`, `PLATFORM_UNSUPPORTED` 및 어댑터 코드(`BINARY_MISSING`, `AUTH_OVERRIDE_CONFLICT`, `AUTH_REQUIRED`, `IDENTITY_UNVERIFIED`).
- macOS 실검증: 네 공급자의 공식 로그인 시작·취소, 미등록 Claude 프로필 정리, 설치된 앱의 대기 표시·창 닫기 후 재연결·취소 결과를 확인했다. Claude 공식 승인 화면까지 도달했으나 브라우저 계정이 대상과 다르고 승인 버튼이 비활성 상태여서, 새 OAuth 승인부터 성공·동기화까지의 종단 검증은 완료하지 못했다. 기존 native 프로필의 재로그인은 공식 CLI가 인증 파일을 먼저 갱신하므로, 다른 계정으로 로그인한 경우 등록을 거절해도 이전 인증 파일을 되돌리지는 않는다. 올바른 계정으로 다시 로그인해야 한다.

## 인수 검사 (`src/arguments.rs`)
- 관리 실행은 허용 목록에 있는 옵션만 받는다. 인증·프로필·공급자·엔드포인트 옵션은 `AUTH_OVERRIDE_CONFLICT`. 확인하지 않은 옵션과 세션 선택기는 `NATIVE_OPTION_UNSUPPORTED`. 오류는 옵션·하위 명령 이름만 말하고 값은 출력하지 않는다. 데스크톱은 이 코드를 따로 분기하지 않고 메시지와 코드 문자열만 보여 준다.
- 세션에 영향 없는 플래그(`--add-dir`, `--debug`, `--verbose`, `--search` 등)는 허용한다. `--bare`, `--mcp-config`, `--settings`(호스트 hook 제외), Codex `-c`/`--config`/`--oss`/`--profile`은 막는다. `--bg`처럼 계정 예약을 벗어날 수 있는 플래그도 막는다.
- 첫 위치 인수가 `auth`·`login`·`logout`·`setup-token`·`config`·`settings`·`profile`이면 `AUTH_OVERRIDE_CONFLICT`이고, 계정 추가는 앱의 연결 > 계정 추가 또는 `aam account login`을 안내한다. `resume`은 `aam continue`를 안내한다. `mcp`·`plugin`·`doctor` 등은 shim의 `inspect_cli`가 먼저 원본으로 넘긴다. `aam run`으로 오면 도구 명령으로 실행하라고 안내하고 세션을 시작하지 않는다.
- 모델은 `claude --model`, `codex --model`(또는 `-m`), `aam run --model`로 지정한다. shim이 빼서 배정에 쓴다.
- `arguments::non_interactive(tool, args)`(0.18.0): `claude`의 `-p`/`--print`만 비대화형으로 보고 `LaunchIntent.non_interactive`를 채운다. `is_interactive`가 참이거나 읽을 수 없는 인수, `--output-format`만 있는 경우는 거짓이다(키를 쓰지 않는 쪽이 안전). 이 값이 거짓이면 서비스가 API 키를 배정하지 않는다.

## 원본 통과 (`crates/launcher/src/lib.rs`)

`NO_ELIGIBLE_ACCOUNT`, `QUOTA_*`, `DAEMON_UNAVAILABLE` 등 "관리할 수 없음" 코드일 때만, shim 모드에서만 원본 CLI로 넘긴다. 사용자가 건 제한(`ROUTE_CONFLICT` 등)과 `AUTH_OVERRIDE_CONFLICT`·`NATIVE_OPTION_UNSUPPORTED`는 이 목록에 넣지 않는다. `aam run`은 통과하지 않는다.
- 통과 안내 문장(`fallback_notice`)은 이유만 고르고 오류 코드·통과 판단·재시도는 바꾸지 않는다. `CAPACITY_RESERVED`(코드이거나 메시지의 제외 사유 목록에 포함)면 "동시 대화 수가 가득 찼어요"와 `aam session release <대화 ID>`를 안내한다. 이어 여는 대화가 처음 계정에 묶여 있고(`resume_session_id`가 있고 `continue_elsewhere`가 아님) 그 계정이 `QUOTA_EXHAUSTED`면 "모든 계정 소진" 대신 그 계정의 한도 소진을 말하고 `aam continue`를 권한다.
- `lease.release` 저장 실패 안내는 대화 ID 끝 8자와 `aam session release <ID>`를 말하며, 서비스가 돌아오면 자동으로 정리된다고 약속하지 않는다(macOS는 정리하지 않는다). heartbeat 실패는 전송 실패(`DAEMON_UNAVAILABLE`)일 때만 "서비스 연결이 끊겼어요"라 하고, 서비스가 오류를 돌려주면 그 코드와 메시지를 보여 준다.
- `aam session release <ID>`는 `lease.reclaim`을 부른다(서비스가 모든 기록 프로세스의 종료를 확인했을 때만 `EXITED`로 해제, 아니면 `LEASE_PROCESS_ALIVE`/`LEASE_NOT_RECLAIMABLE`). 성공하면 `대화 <끝 8자>의 자리를 해제했어요.`를 한 줄 출력한다.
- `aam account remove`는 결과의 `lastSubscription`이 참이고 `apiKeysLeft > 0`이면 남은 API 키 수와 "API 전환을 켜 두었다면 이후 요청은 이 키로 결제돼요", 키를 지우는 명령을 안내한다. `--omp-login`을 줬는데 `ompLoginsRemoved`가 0이면 omp 로그인을 끄지 않았다고 알린다.
- Claude `-c`·`--continue`에 해당 폴더의 관리 대화가 하나도 없으면, 기본 경로(`automatic/global`, 계정·모델 지정 없음)에서만 `CONTINUE_UNMANAGED`로 원본 CLI에 재개를 맡긴다. 대화 파일·계정은 추측하거나 가져오지 않고 원본 인수를 그대로 넘기며, 추가 과금 확인도 기존 통과 경로를 따른다. 프로젝트 경로 규칙·명시 계정·부모 문맥·`aam run`은 이 예외를 쓰지 않는다. 확인된 관리 대화는 계속 원래 계정을 쓰고, 활성·모호·매핑·인증·미지원 옵션 오류는 이 예외로 넘기지 않는다.
- 원본 재개 예외도 인증 환경변수·설정·상속 프로필 충돌을 검사한다. 기본 프로필과 연결된 계정의 `projectAllowlist`는 비활성 계정에도 적용하며, 정책 snapshot을 읽지 못하면 원본을 실행하지 않는다. 프로젝트 허용 판단은 service와 launcher가 protocol의 `project_allowed`를 함께 사용한다.
- 재개 의미의 근거는 Claude 공식 [CLI reference](https://code.claude.com/docs/en/cli-reference)의 `--continue`·`-c`(현재 폴더의 최근 대화)다. Ojak 기록이 없다는 이유로 공식 CLI의 이 선택을 막거나 다른 계정의 파일을 대신 고르지 않는다. 관리 계정 배정 불가는 별개이며, 사용량이 남아도 유한 `maxConcurrency`의 슬롯이 차면 원본 fallback이 발생한다. 0.9.0부터 검증된 Claude 계정에 0(개수 제한 없음)을 설정할 수 있다.
계정이 모두 한도를 다 써 `NO_ELIGIBLE_ACCOUNT`·`QUOTA_EXHAUSTED`로 원본에 넘길 때는 '배정 설명' 화면을 가리키지 않는다. Ojak 계정이 모두 소진된 시각(가장 빠른 리셋), 원본 CLI가 쓸 기본 프로필 계정, `aam explain --tool`을 한 번에 적는다.
원본으로 그냥 넘기면 공급자가 구독 한도 뒤에 크레딧(Codex)·추가 사용량(Claude, API 요금)을 쓸 수 있다. Ojak의 해당 옵트인(`use_credits_after_limit`/`use_extra_usage_after_limit`)이 꺼져 있는데 원본 CLI가 쓸 기본 프로필 계정에 공급자가 명시한 과금 경로가 있고(크레딧 `available`·`ordinaryUsageAllowed!=true` / 추가 사용량 `enabled`이고 상한 미도달) 구독 한도가 지금도 남았다고 확실하지 않으면(소진·낡은 관측·미확인 포함, 더 묻는 쪽이 안전) `passthrough`가 조용히 넘기지 않는다. Ojak 설정이 꺼져 있고 원본 CLI가 과금될 수 있다는 한국어 안내를 먼저 보이고, 터미널이면 `[y/N]`(기본 N)로 확인, 터미널이 아니면 `SPEND_CONFIRMATION_REQUIRED`로 실행을 거절한다. 거절하면 `SPEND_CONFIRMATION_DECLINED`. 한도가 남았거나 과금 경로가 없거나 관측이 없으면 기존 통과 동작 그대로다. 이 확인은 Ojak이 크레딧으로 배정하지 않겠다는 설정과 안내일 뿐이다. 이미 실행 중인 원본 CLI의 공급자 쪽 과금 전환은 Ojak이 막을 수 없고, 쓴 금액도 볼 수 없다. 안내와 확인 문구에 그 한계를 적는다. Ojak이 크레딧·추가 사용량으로 배정하면 TTY 안내 줄(`announce_chosen_account`)이 "구독 한도를 다 써서 크레딧을 쓰고 있어요"(Claude는 추가 사용량)로 바뀐다.

## 설치 (`src/install.rs`)
- `integration.json`(`version: 2`)은 원본 CLI **진입 경로**를 저장한다(레코드 `install.rs:36-43`). 판이 없는 이전 기록의 `prior`/서비스 관측 경로는 다시 고정하지 않는다 (`install.rs:374-377`).
- 등록된 Claude·Codex 진입 경로가 사라졌을 때만 서비스와 실행기가 표준 설치 위치를 다시 찾는다(Windows `.local\bin\claude.exe`, `%APPDATA%\npm` 포함). 실행 시 프로젝트 PATH를 대체 경로로 신뢰하지 않는다. 기존 경로가 남아 있지만 실행 불가인 경우는 자동 교체하지 않는다. 다음 계정 조회 전에는 등록과 같은 옛 경로를 가진 실행 요청만 새 경로로 다시 검증한다. `aam integration install`은 새 진입 경로를 기록하고 계정 확인이 늦어져도 기존 관리 shim을 유지한다.
- shim은 Unix에서 `AAM_HOME/bin/{aam,claude,codex}` → 앱의 `aam` symlink, Windows에서 같은 이름의 `.cmd`다. `aam`은 계정이 없어도 만든다. 사용자 파일이 있으면 `SHIM_CONFLICT`로 멈춘다.
- LaunchAgent `ai.aam.service`(macOS). `ProcessType`은 `Standard`다. 0.44.1까지의 `Background`는 서비스와 자식(계정 확인 CLI·gateway)을 우선순위 4로 돌려 바쁜 Mac에서 계정 확인이 20초 제한을 넘겼다. `kickstart`는 plist를 다시 읽지 않으므로, 예전 등록이면 `service_kickstart`가 bootout → plist·기록 교체 → bootstrap으로 다시 등록한다(`service_reregister`). `VersionReport.registrationStale`이 이를 알리고 버전이 같아도 재시작 대상이다. 앱 기록과 다른 plist는 바꾸지 않는다. broker(`ai.aam.omp-broker`)도 `Standard`이며 `aam service restart`와 broker 연결 때 갱신한다. `aam-service`는 `aam`과 같은 폴더에 있어야 한다.
- Linux(0.38.0, `install_linux.rs`): `systemd --user` 유닛 `aam-service.service`(`~/.config/systemd/user/`, `ExecStart`는 `aam`과 같은 폴더의 `aam-service`, `Restart=always`, `Environment`로 `HOME`·`AAM_HOME`·고정 `PATH`). `service install|uninstall|stop|restart|status`가 `systemctl --user`로 동작하고 끄기·지우기·재시작은 macOS와 같은 `service.prepareUninstall` permit 안전 검사를 거친다. 기록(`service-install.json`)은 macOS와 같은 형식이며 `plistPath`·`plistContents`가 유닛 경로·내용을 뜻한다. 앱이 쓰지 않았거나 바뀐 유닛·symlink는 건드리지 않는다. 설치 폴더(`~/.local/lib/ojak/<버전>`)가 바뀐 뒤에는 `aam service restart`가 유닛을 새 실행 파일로 고쳐 쓰고 재시작한다. `systemctl`이 없으면 `SYSTEMD_UNAVAILABLE`, 사용자 버스에 닿지 못하면 `SYSTEMD_USER_UNAVAILABLE`로 `loginctl enable-linger` 안내를 한다. linger가 꺼져 있으면 install·status가 안내만 하고 **자동으로 켜지 않는다.**
- 셸 PATH 블록: `shell.rs` (`shell-integration.json`). macOS는 `.zshrc`. Linux는 로그인 셸이 zsh면 `.zshrc`, 아니면 bash가 읽는 로그인 파일(`.bash_profile` → `.bash_login` → `.profile` 중 있는 첫 파일, 없으면 `.profile`)이다. Ubuntu·Debian의 기본 `.profile`이 `.bashrc` 다음에 `~/.local/bin`을 PATH 앞에 붙이므로 `.bashrc`에 넣으면 공식 CLI가 shim을 가린다. 새 로그인 셸부터 적용된다.
- `aam integration refresh-extensions`는 현재 서비스 설치 기록(없으면 통합 기록)의 launcher와 같은 실행 파일일 때만 이미 설치한 omp 계정·관측 확장을 갱신한다. 소유권·기존 해시를 확인하고 수정된 파일은 거절한다. 누락된 확장을 새로 켜거나 계정·로그인·역할 모델 설정을 바꾸지 않는다.
- 자동 확장 교체는 비검색 임시 디렉터리에서 새 파일·권한·소유 기록을 먼저 완성하고 검증한다. 기존 파일을 격리한 뒤 소스 해시를 다시 확인하고 새 디렉터리를 공개한다. 공개 실패 시 기존 파일을 되돌리며, 다른 프로세스가 설치 경로를 차지했으면 덮어쓰지 않고 복구 위치를 안내한다.
- 통합 준비: `aam setup`은 누락된 서비스·shim·셸 설정을 설치하고 새 로그인 셸에서 명령을 확인한다. `--with-omp`는 동의한 사용자를 위해 기존 broker → bridge → observer 안전 설치 경로도 실행한다. 충돌은 중단하며 omp 단계 오류는 JSON `omp.error`에 남긴다. 설치 함수가 돌려준 성공 문장은 버리고, `주의:` 경고와 명령 확인 실패는 JSON `notices`에 단계·코드·다음 행동과 함께 남긴다.
- `aam setup --status`는 설정 조회만 하며 셸 시작 파일을 실행하지 않는다. `--check`는 설치 없이 명령을 재검증한다. `configured`는 설정 파일 기준, `tools[].verified`는 실제 검사(true/false/null), `ready`는 명시적 명령 검사 완료다. 기존 터미널·IDE·omp 세션 전환이나 실모델 요청 성공을 뜻하지 않는다. `notices`는 실패한 단계의 이유와 다음 행동이다.
- 실제 배정은 별도 `tools[].allocation{state,candidates,eligible,codes,errorCode?}`와 `allocatable`, `scanPending`으로 알린다. 서비스의 `route.explain`을 기본 모델·사용자 홈 디렉터리 기준으로 조회하며 정책을 복제하지 않는다. 상태는 `allocatable/pending/excluded/none/unavailable`이고 계정 정보 없이 제외 코드만 요약한다. 다른 프로젝트의 규칙과 이후 사용량·동시 슬롯 변화까지 보장하지 않는다. 설치 중 도구별 실행 계정이 모두 확인되면 다른 공급자의 scan 종료를 더 기다리지 않는다.
- Unix 명령 검사는 `$SHELL`의 `/bin/zsh`, `/bin/bash`, `/bin/sh`(Linux는 `/usr/bin/…`도) 로그인 셸에서 `command -v`가 관리 shim과 같은 파일인지(`-ef`, symlink 허용) 확인한다. 그 외 셸은 `unsupported-shell`로 지원 셸과 직접 넣을 PATH를 알린다. 상속 PATH의 Ojak 경로를 먼저 제거하며, 명령별 5초 제한 후 프로세스 그룹을 종료한다. 셸 출력은 버리고 구조화된 결과만 보고한다. 인수 없는 `aam`은 짧은 도움말을 출력한다. 사용법 오류는 빠진 인수·알 수 없는 명령처럼 종류와 사용법 틀만 알리고 입력 값은 출력하지 않는다. shim 경로는 바꾸지 않는다.
- Windows 명령 검사는 별도 프로세스를 띄우지 않는다. 레지스트리의 저장된 시스템 PATH → 사용자 PATH 순서와 PATHEXT로 첫 실행 파일을 찾아 관리 shim과 비교한다(`install_windows.rs` `effective_command`). 숨긴 PowerShell 실행은 서명 없는 바이너리에서 Defender 행위 탐지(`Behavior:Win32/Execution.A!ml`)를 불러 제거했다. 기존 터미널의 별칭·프로필·IDE 환경까지 확인한 것은 아니다.
- Windows `start_detached`는 spawn 전에 `aam_protocol::winutil::prevent_stdio_inheritance`로 부모의 기존 stdin/stdout/stderr 핸들 상속을 끈다. `Stdio::null()`만 지정하면 서비스가 관리 명령의 캡처 파이프를 계속 소유해 준비 창이 끝나지 않을 수 있다. 분리 실패는 `SERVICE_START_FAILED`로 중단하며 foreground 자식의 명시적 stdio 전달은 유지한다.
- 서비스 버전 맞춤 (`src/service_version.rs`): 앱을 DMG로 덮어쓰면 `service_install`은 같은 실행 파일 경로의 서비스를 그대로 두므로(재시작 없음) 화면은 새 버전인데 서비스는 예전 프로세스일 수 있다. 서비스는 `Snapshot.serviceVersion`(`CARGO_PKG_VERSION`)을 알리고, `aam`은 자기 버전과 비교한다(`compare`: `current`·`older`·`newer`·`unknown`). 이 필드가 없던 이전 서비스는 `unknown`이며 `older`와 함께 재시작 대상(`mismatch: true`), 더 새 서비스는 되돌리지 않는다. `aam setup --status|--check` JSON은 `serviceVersionMismatch`와 notice `service-version-mismatch`(step `service-version`)를, `aam service status`는 `서비스 버전` 줄과 다음 행동을 보여 준다. 조용히 재시작하지 않는다.
- `aam service restart [--force|--yes]` (`service_version::restart(paths, force)`, 반환 `RestartReport{status: restarted|unchanged|busy, message, busy}`): 같은 버전이면 아무것도 안 한다. 아니면 먼저 **끊길 작업 미리보기**(`busy_preview`/`busy_from`)를 읽는다. 관리 CLI lease는 `status.read {observe:false}`의 `sessions`를 도구별 `active`(ACTIVE)·`uncertain`(PREPARED·STARTING·SUSPECT·ORPHANED)로 세고, omp는 `bridge.status`의 `connections.public.longActive`(진행 중 모델 스트림)와 `connections.modelQueue.waiting`(몫 대기)만 쓴다(native long-poll·`active`는 응답이 아니라 제외). 둘 다 새 RPC가 아니라 예전 서비스(0.18.3 포함)에도 있는 읽기라 이 앱·CLI가 예전 서비스에도 통한다. 응답에 이 필드가 없거나 브릿지가 응답하지 않으면 omp는 `known:false`(0이 아니라 '알 수 없음')이고 동의를 요구한다. 계정·이메일·경로·프롬프트는 담지 않는다(개수만, 테스트로 확인).
  - `force` 없이 하나라도 있으면(omp 수 미확인 포함) 아무것도 바꾸지 않고 `status: busy`를 돌려준다(배정 차단도 재시작도 없음). CLI는 목록과 `--force` 안내를 담은 `SESSION_BUSY` 오류(종료 코드 1)로 끝낸다. 아무것도 안 쓰면 묻지 않고 바로 다시 시작한다.
  - 진행 순서: `service.prepareUninstall`로 새 배정을 닫는다 → 닫은 직후 한 번 더 읽어 그 사이 시작된 omp 스트림이 있으면(브릿지는 배정 차단과 무관) 동의 없이는 `reopen`하고 `busy`로 돌려준다 → macOS `launchctl kickstart -k`(`install::service_kickstart`: 앱이 설치한 기록·plist가 그대로일 때만) / Windows `service_restart(paths, interrupt)` → 시작 시각이 바뀐 새 프로세스가 응답하면 `service.resumeAdmission` → 버전이 앱과 같은지 확인한다. 시작 실패 시 배정을 다시 열고 기존 서비스를 둔다. 새 프로세스를 20초 안에 확인하지 못하면 `SERVICE_NOT_READY`, 재시작했는데 버전이 다르면 `SERVICE_VERSION_STALE`. 시간 초과만으로 lease를 풀지 않는다. sudo로 실행하지 않는다(사용자 LaunchAgent 대상).
  - 동의(`force`)한 경로는 `prepareUninstall {restart:true}`로 lease가 있어도 **배정만** 닫는다. 이 매개변수를 모르는 예전 서비스는 lease가 있으면 `SESSION_BUSY`로 거절하는데, 동의한 경우에 한해 배정을 닫지 못한 채 진행한다(`close_admission`이 `None` permit을 돌려주고 `reopen`은 할 일이 없다). 이 틈에 시작된 CLI 배정은 새 서비스의 `reconcile(true)`가 불확실로 유지하고 `PREPARED`는 취소한다. 어느 경로에서도 lease 기록을 지우거나 EXITED/ABORTED로 바꾸지 않는다(force여도).
  - **서비스를 다시 시작할 때 CLI 터미널 대화는?** 관리 CLI(claude·codex)는 서비스의 자식이 아니라 터미널의 `aam` 실행기(`supervisor::supervise_watched`)가 띄운다. 서비스가 SIGTERM/`TerminateProcess`로 내려가도 실행기와 native는 죽지 않는다(서비스 코드에 CLI를 kill하는 경로 없음; 서비스가 spawn하는 프로세스는 omp gateway·broker뿐). lease는 SQLite(`leases`, `synchronous=FULL`)에 남고, 실행기의 `Heartbeat`(`crates/launcher/src/lib.rs`, 10초 간격 `lease.heartbeat`)가 서비스 부재 동안 실패해도 stderr에 한 번 `서비스 연결이 끊겼어요…`만 알리고 계속 시도한다. 새 서비스는 시작할 때 `reconcile(true)`(`server.rs:166`)로 용량 보유 lease를 다시 검사한다: native·실행기가 살아 있고 마지막 heartbeat가 `AAM_SUSPECT_THRESHOLD_MS`(45초) 안이면 ACTIVE, 아니면 SUSPECT(시간 초과만으로 반환하지 않음)이며, 이후 2초마다 `reconcile(false)`가 heartbeat가 다시 오면 ACTIVE로 되돌린다. `PREPARED`(아직 spawn 전 예약)는 `ABORTED`가 되므로 그 순간 시작하던 터미널은 새로 열어야 한다. Windows는 새 서비스가 `lease.started` 때 연 Job 핸들이 없어 `job_finished`를 모르지만 위 생존 검사로 이어받는다.
  - **알려진 한계(안전한 쪽으로 둠):** 재시작 창(보통 수 초)에 터미널 대화가 끝나면 `lease.release`가 3초 안에 실패해 `종료를 저장하지 못했어요` 안내가 나오고, 새 서비스는 native·실행기가 모두 죽은 lease를 `ORPHANED`로 둔다(자손 기록 없음, 같은 부팅에서는 반환 근거 없음 → 재부팅 증명 전까지 슬롯 유지). 이것이 force가 lease를 건드리지 않기로 한 이유다: 틀린 `EXITED`로 슬롯을 풀면 계정 중복 사용이 생길 수 있다. 재시작 중 `lease.acquire`는 `ADMISSION_DISABLED`/연결 실패로 거절된다(실행기가 그때 어떻게 반응하는지는 이번에 실행해 확인하지 않았다 [INFERENCE: 기존 passthrough 규칙]).
  - omp는 반대다. 브릿지는 서비스 안(127.0.0.1:4020)에서 중계하므로 진행 중인 모델 스트림은 끊기고, 전송 전 대기(`queued`)는 omp가 저장해 둔 채 서비스가 돌아오면 이어지며 대기 한도에 닿은 `paused`는 `/ojak-resume`, 이미 보낸(`submitted`) 요청은 결과 불명이라 자동으로 다시 보내지 않는다([omp-bridge](omp-bridge.md#작업-보존과-실행-전-대기-0120)). 동의한 재시작 뒤 CLI·화면은 이 안내를 보여 준다(`BusyReport::guidance`, `serviceRestart.ts`의 `restartGuidance`).
- macOS와 Windows 모두 `ompSupported: true`이며 같은 준비 흐름을 사용한다. 지원 여부와 실제 broker·bridge·observer 연결 완료는 별도 값이다.
- Windows NSIS는 `installer prepare|prepare-interactive|finish|recover|remove`로 앱 소유 서비스의 활성·불확실 lease를 검사하고, 기존 실행 파일 백업 → 안전 종료 → 새 파일 hash 확인 → 서비스 재시작을 수행한다. 새 설치를 자동으로 서비스 등록하지 않으며, 실패하면 복구 기록을 보존하고 검증된 원본으로 복구한다. `remove`는 서비스를 끄기 전에 `aam deactivate`와 같은 순서로 omp bridge·broker·observer를 푼다. 앱이 만든 HKCU Run `Ojak`(로그인 자동 실행)만 지운다.
- NSIS 동작의 구현: `crates/launcher/src/main.rs::run_installer`(`:371`)가 잠금을 잡고 `install::installer`를 부르면 Windows에서는 `install_windows.rs::installer`가 `install_update_windows.rs::run`에 넘긴다. `run`의 처리 대상은 `prepare`·`prepare-interactive`·`finish`·`recover`·`remove`다(`install_update_windows.rs:320-486`). 점유 프로그램 동의·종료는 `install_update_blockers_windows.rs`가 맡는다.
- 0.9.2부터 `prepare`가 `UPDATE_RECOVERY_REQUIRED`를 반환하면 NSIS가 검증된 `recover`를 한 번 실행한 뒤 새 `prepare`로 진행한다. `.onGUIEnd`·`.onInstFailed`는 강제 종료나 무인 설치의 완료를 보장하지 않으므로 다음 설치의 시작 시점에도 복구한다. `committed` 영수증은 완료된 실행 파일의 해시를 확인해 정리만 재개한다. 영수증이 없는 백업은 알려진 파일·현재 파일의 해시가 모두 맞을 때만 지우며, 누락·변조·다른 설치·알 수 없는 파일은 보존한다. legacy 백업이 이미 없어졌어도 현재 원본 해시를 증명하지 못하면 삭제하지 않는다.
- 0.9.3 복구는 서비스 소유 기록을 daemon 시작 **전에** 확인한다. 영수증에는 서비스 등록 snapshot과 교체 payload 해시를 원본 복구 해시와 별도로 저장하며, 교체 증거는 서비스 시작 전 디스크에 반영한다. 구 영수증에서 등록 기록이 사라졌으면 검증된 원본·shim만 복원하고 임의로 서비스 등록을 만들지 않는다. 소유 snapshot은 있으나 종료 승인이 사라졌다면 확인한 동일 peer에서 새 lease 안전 승인을 받아야 배정을 재개하며, 활성·불확실 lease를 우회하지 않는다.
- 0.9.2가 잘못 시작한 무기록 daemon은 installer `recover`에서만 처리한다. 현재 SID·설치 경로·원본 두 파일의 복구 증거와 열린 서비스 파일의 hash(원본·기록된 교체 payload·공개 서명 검증된 0.9.2 서비스 중 하나)를 확인하고, 같은 프로세스에 보낸 새 `prepareUninstall`이 안전을 승인한 경우에만 고정 핸들로 종료한다. 원본 통과 실행이나 일반 `service stop`의 무기록 서비스 거절은 유지한다. 다른 설치·확인 불가·변조·활성/불확실 lease는 중지하지 않고 백업을 보존한다.
- 무기록 구 영수증을 복구한 뒤에는 새 daemon을 임의로 띄우지 않고 배정 차단만 안전하게 완료한다. 서비스의 실제 `service.lock`을 독점한 상태에서 pipe 부재·현재 사용자 소유 DB·지원 schema·활성/불확실 lease 부재를 확인하고 종료 승인만 취소한다. DB 취소 직후 설치 기록 저장이 중단돼도 같은 복구 재시도가 가능하며, 다른 승인과 점유 lease는 보존한다. rollback 완료 영수증은 새 payload가 아닌 복원한 원본 세대의 해시로 정리를 재개한다. 근거: [Windows 파일 잠금](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex).
- Windows 서비스 종료와 재개 RPC는 실제 pipe 연결의 서버 PID를 고정 프로세스 핸들과 대조한다. 실행 파일은 읽기 공유만 허용해 승인·종료 동안 교체를 막고, 해시도 같은 열린 파일 객체에서 계산한다. 0.9.2 migration의 서비스 digest는 공개 setup의 updater 서명·SHA-256을 검증한 뒤 추출한 값이며, 명령줄이나 현재 미검증 파일에서 가져오지 않는다. 근거: [QueryFullProcessImageNameW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-queryfullprocessimagenamew), [WaitForSingleObject](https://learn.microsoft.com/en-us/windows/win32/api/synchapi/nf-synchapi-waitforsingleobject).
- Windows 0.11.0의 기본 `aam-service.exe`는 감독 프로세스이며 실제 RPC 서비스는 `--worker` 자식이다. 중지·업데이트는 생성 관문 → 동일 peer의 lease 승인 → 작업자 종료 → 감독 종료 확정·프로세스 종료 확인 순서다. 승인 거절은 감독을 종료하지 않는다. `recover`는 등록된 감독만 남은 재시작 대기 상태도 처리하고, 등록 없는 감독은 파일 교체 전에 거절한다. 복원 동안 관문과 단일 인스턴스 잠금을 유지하고, 기존 image 핸들은 복원 전에 놓는다.
- 설치·제거는 PREINSTALL/PREUNINSTALL에서 사용자 APPDATA의 share=0/delete-on-close 파일 잠금을 유지하고, native helper의 `crates/launcher/src/main.rs::run_installer`는 AAM_HOME의 `installer-operation.lock`을 전체 동작 동안 독점한다. 부모만 종료돼도 살아 있는 helper의 잠금이 복구 경합을 막으며, 이 파일은 backup cleanup에서 지우지 않는다. 제거의 대상 확인·deactivate도 같은 경계 안이다. `.onInit`에서는 잠그지 않아 Tauri의 이전 uninstaller 실행과 교착하지 않는다. 근거: [NSIS 단일 설치 인스턴스](https://nsis.sourceforge.io/Allow_only_one_installer_instance), [NSIS 콜백](https://nsis.sourceforge.io/Docs/Chapter4.html#oninstfailed), [Windows CreateFileW 공유·삭제 계약](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew).
- NSIS 제거 도우미는 설치 폴더가 아닌 임시 복사본으로 실행한다. 설치 전과 제거 후 `aam.exe`의 쓰기 핸들 획득으로 실행 파일 잠금을 확인하며 파일 내용은 쓰지 않는다. 공유 잠금이 5초 후에도 남으면 `prepare`는 `INSTALLER_FILES_BUSY`로 멈춘다(비대화형·fail-closed). 화면이 있는 NSIS 설치는 이 코드일 때만 같은 소유·경로·lease 검사를 하는 `prepare-interactive`를 스테이징된 helper로 한 번 호출하고, 무인(`/S`) 설치는 호출하지 않아 프로그램을 닫지 않는다. 이 helper가 실제 점유 프로그램(앱 이름·PID만, 명령줄·창 제목 제외)을 목록으로 보여 주고 동의를 받아 정상 종료를 요청한다. 모든 해당 작업이 멈출 수 있고 자동 재시작·대화 복원은 없다고 알린다. 정상 종료가 실패하면 별도의 두 번째 데이터 손실 경고에서 동의한 경우에만 강제 종료하며, 설치 중 새로 나타난 점유 프로그램은 새 동의를 받는다. 취소는 `INSTALLER_CLOSE_CANCELLED`로 더 이상 닫지 않고 파일도 바꾸지 않으며 NSIS는 오류 대화상자 없이 종료 코드 1로 중단한다. 닫지 못했거나 알 수 없는 점유는 `INSTALLER_FILES_BUSY`를 유지한다. `prepare-interactive`는 기존 prepare 트랜잭션까지 끝낸 뒤에만 성공하므로 NSIS는 prepare를 다시 호출하지 않는다. 업데이트는 이 검사 전에 백업·종료 기록을 만들거나 서비스를 중지하지 않는다. 구버전 omp 프로세스를 임의로 죽이지 않는다.
- 종료 대상은 같은 사용자·로그인 세션의 해당 설치본 `aam.exe`로 제한한다(`install_update_blockers_windows.rs`). 실행 주체의 이름·PID는 표시만 하고 Orca·omp 자체는 닫지 않는다. PID와 생성 시각, 고정 프로세스 핸들로 동의 대상을 묶고, 매 창에 실제 표시한 최대 8개만 닫는다. 두 동의 창 모두 기본 버튼은 ‘아니요’다. 새 점유자는 새 동의를 받아 최대 3라운드만 시도한다. 서비스·critical·설치기 조상·다른 사용자/세션·확인 불가 대상은 거절하고 기존 lease 검사를 우회하지 않는다.
- 0.7.0 검증: Windows launcher 92개 테스트, Mac launcher 75개, desktop 87개·타입 검사 통과. Windows 대화형 격리 환경에서 실제 `aam.exe omp-observer write` 정상 종료→prepare/recover, 1차 취소, 종료를 거부하는 별도 실행 파일의 2차 취소·2차 동의 후 강제 종료, 새 프로세스 재동의·취소, 비대화형 실패 보존을 실제 실행했다. 실제 NSIS hooks를 사용한 격리 설치기에서도 동의→종료→새 파일 교체→finish 후 복구 기록 정리(종료값 0), `/S`의 파일·프로세스 보존(종료값 1)을 확인했다. 전체 NSIS 설치 파일 빌드 성공. 운영 설치본 교체·공개 배포 검증은 아님.
- 제거 시 omp 계정 확장·브릿지 설정·역할 복원 기록이 모두 없으면 선택 기능인 omp의 설정 명령을 실행하지 않는다. 연결 흔적이 있으면 설정 조회의 종료 코드와 JSON `value`를 확인하며, 복원에 실패하면 확장을 보존해 재시도할 수 있게 한다.
- NSIS의 `ExecToLog`는 창에만 출력하므로 `installer --error-file`로 오류 코드만 별도 전달한다. 성공·실패·복구 각 단계의 `stage`·`exit`·`code`를 `%TEMP%\Ojak-installer.log`에 기록하고, 원문 오류나 자격 증명은 파일에 복사하지 않는다. 기록은 ASCII(UTF-8 호환)이며 이전 CP949 줄은 그대로 남을 수 있다. 복구 실행 뒤에도 원래 실패 단계의 코드를 보존한다. 근거: [nsExec 실행·반환 계약](https://nsis.sourceforge.io/Docs/nsExec/nsExec.txt), [NSIS FileWrite의 ANSI 변환](https://nsis.sourceforge.io/Docs/Chapter4.html#filewrite).
- 0.16.5 Windows 설치 대상은 `install_path_windows.rs`에서 실제 경로로 해석한다. OS Known Folder의 현재 프로필과 `(volume, file ID)`가 같고 프로필의 형제 이름인 옛 프로필 junction만 LocalAppData 하위 설치에 허용한다. 설치 폴더 자체·하위 링크·다른 프로필·UNC/장치 경로는 거절하며, 백업·상태 폴더의 기존 엄격한 재분석 지점 검사는 유지한다.
- NSIS는 파일 작업 전에 `installer resolve --resolved-directory-file <file>`로 경로를 받는다. 결과는 길이를 제한한 UTF-16LE Win32 경로이고, NSIS `$INSTDIR`를 이 실제 경로로 바꿔 이후 교체·삭제가 옛 별칭을 다시 따라가지 않게 한다. 설치 전 없는 하위 폴더의 해석은 폴더를 만들지 않으며, 경로 확인 실패 시 payload를 변경하지 않는다. 서비스와 앱 Run 값의 소유 비교도 같은 실제 설치 위치를 사용한다.
- 서비스가 꺼진 경우 `prepare_stopped_uninstall`은 시작 잠금과 pipe 부재, 현재 사용자 소유 일반 DB, 지원 schema, 모든 점유 lease 부재를 확인한 뒤 종료 permit을 저장한다. 기록이 남아 있다는 이유만으로 막지 않지만 PREPARED/STARTING/ACTIVE/SUSPECT/ORPHANED는 그대로 보존한다. 저장 뒤 재시작해도 신규 배정이 닫혀 있으며, 복구의 permit 취소와 같은 검사 경로를 공유한다.
- 이미 설치된 구버전의 제거기는 새 수정 코드를 포함하지 않는다. Tauri 2.12.1의 `/UPDATE` 경로는 구 제거기 호출 대신 새 NSIS PREINSTALL의 안전 검사·백업·교체를 사용하므로 복구 업데이트 검증에 사용한다. 파일 잠금·점유 lease·소유권 검사를 생략하는 옵션이 아니다. 근거: [Tauri NSIS PageLeaveReinstall](https://github.com/tauri-apps/tauri/blob/tauri-cli-v2.12.1/crates/tauri-bundler/src/bundle/windows/nsis/installer.nsi), [NSIS UTF-16LE 파일 읽기](https://nsis.sourceforge.io/Docs/Chapter4.html#filereadutf16le).
- 0.16.6 복구는 백업 hash를 먼저 검증하고 원본과 같은 파일은 다시 쓰지 않는다. launcher가 실제로 달라 복원이 필요할 때만 점유 검사를 한다. `recover`가 `INSTALLER_FILES_BUSY`이면 화면이 있는 설치에서만 `recover-interactive`로 기존 동의 절차를 사용하며, 복구 성공 뒤에만 새 prepare를 실행한다. 복구 중 취소·실패는 백업과 영수증을 보존하고 일부 교체 가능성을 안내한다. prepare와 NSIS 파일 복사 사이에 새 점유자가 나타나는 경합 자체를 막는 변경은 아니다.
- Windows 서비스 연결 핸들은 조회·대기 권한만 요구한다. 실제 종료 순간에만 종료 핸들을 다시 열고 생성 시각·종료 여부·현재 사용자 SID를 확인한다. 관리자 서비스에 같은 사용자의 일반 앱이 연결할 수 있도록 서비스 자체가 조회 권한을 허용하지만, 강제 종료 권한은 추가하지 않는다. 따라서 일반 앱에서 관리자 서비스를 중지·업데이트할 수 있다는 보장은 아니며, 종료 권한이 없으면 기존 permit 취소·안전 중단 경로를 유지한다.
- Windows 업데이트·복구는 종료 permit에 대응하는 `service.cancelUninstall` RPC로 DB의 신규 배정 차단까지 해제한 뒤 설치 기록을 정리한다. 명시적인 `service install`과 앱의 서비스 재시작도 DB 배정을 재개하며, 앱의 재시작은 `service_stop`의 안전 검사를 거친다.
- 저장소 설치 진입점: macOS `install.sh`, Windows `install.ps1`. 공개 버전을 한 번 선택하고 체크섬 검증 후 기존 CLI/NSIS 안전 경로를 이용한다. 기본 `aam setup` → `aam setup --check`, 명시 `--with-omp`/`-WithOmp`만 omp를 연결하며 `ready`·서비스 버전·명령 검사·omp 상태를 각각 판단한다. Mac은 교체 잠금·staging·이전 앱 백업을 사용하고 기존 앱 교체에 `--skip-service`를 허용하지 않는다. Windows는 일반 사용자만 설치하며 NSIS prepare/finish/recover를 유지한다. 플래그·종료 결과는 [에이전트 안내](../install-for-agents.md), 회귀 검증은 `scripts/install-sh.test.mjs`와 `tests/install-ps1.tests.ps1`에 있다.

## 저장소 설치 진입점: Linux (`install.sh`)
- `ojak-<버전>-linux-<x86_64|aarch64>.tar.gz`(최상위 폴더 하나, `aam`·`aam-service`만)를 받아 SHA256SUMS로 확인하고 `~/.local/lib/ojak/<버전>/`에 푼다. `aam`·`aam-service` 실행 확인 뒤 `~/.local/bin/aam`·`aam-service` 링크를 원자적으로 바꾸고 `aam setup`·`aam setup --check`를 실행한다. 로컬 파일 모드는 `OJAK_LOCAL_TARBALL=<경로>`. root 실행·glibc 2.35 미만·musl·x86_64/aarch64 외는 거부한다. 기존 설치를 바꿀 때는 `service stop`의 안전 검사를 거치고 setup이 실패하면 이전 링크·서비스를 되돌린다. `--uninstall`은 `aam deactivate` 뒤 링크·`~/.local/lib/ojak`을 지운다(계정·로그는 보존).
- Linux 데스크톱 앱은 없으며 호스트 연결(`hosts.rs`)의 앱 탐지는 macOS·Windows 기준이다(Linux에서는 `~/.config` 아래 VS Code 계열 설정만 본다).
- 배포 바이너리는 Ubuntu 22.04(glibc 2.35) 러너에서 빌드하고, 22.04·Debian 12 컨테이너 실행 게이트(`scripts/linux-tarball.sh gate`)를 통과해야 한다([release-policy](../release-policy.md)).

## 호스트 연결 (`src/hosts.rs`)
`host_connections`가 Orca·VS Code·Cursor(모든 OS)와 Superset·cmux·Conductor(macOS만)의 shim 연결 상태와 설정 안내를 만든다. 데스크톱 연결 화면이 사용한다.
- 안내 문장은 보내지 않는다. `notes: [{ key, params }]`만 보내고, 화면이 `i18n.ts`의 `hosts.note.<key>`로 표시 언어 문장을 만든다. 첫 note가 상태 요약이고 나머지는 [자세히]로 접는다. key를 추가하면 세 언어 사전에 함께 넣는다(없는 key는 화면에서 빠진다).
- 앱 설치 위치·설정 폴더는 OS별이다. macOS `/Applications`·`~/Library/Application Support`, Windows `%LOCALAPPDATA%\Programs`·`%ProgramFiles%`·`%APPDATA%`. 복사용 명령은 macOS POSIX 따옴표, Windows 큰따옴표와 `.exe` 경로다.

## Screen Flow / Lifecycle
<!-- screen-flows-v3: 2026-09-27, type=cli-tool -->

| Stage | 상태 | 근거 |
|---|---|---|
| Command | ✅ | entry: crates/launcher/Cargo.toml:14-16 [[bin]] aam → src/main.rs. clap derive Parser `Cli`(main.rs:17-28) + Subcommand `Action` 최상위 17개(main.rs:30-133: status, doctor, refresh, explain, run, continue, account, service, integration, omp-broker, omp-bridge, omp-observer, takeover, provider-login(숨김), setup, shell, deactivate) + Windows 전용 숨은 `installer`. |
| Args | ✅ | clap 인자: run <tool> positional + --model(default NATIVE_DEFAULT_MODEL, main.rs:140) --cwd --account --resume-session, `--` 뒤 native_args(last=true, main.rs:148). |
| Output | ⚡ | stdout/stderr 분리는 올바름. 데이터는 stdout으로 print_json pretty(main.rs:276-285) 또는 print_snapshot 사람용 텍스트(main.rs:286-333)로 나가고, 진단은 stderr에 `aam:` 접두사(main.rs:847, lib.rs:809)로 나감. 출력 형식은 명령마다 달라 아래 이슈 참고. |
| Exit-Code | ⚡ | 성공과 --help/--version은 0(main.rs:832-841, 정상 반환). 모든 ApiError는 stderr `aam: msg (CODE)` 후 exit 1(main.rs:847-854). clap 사용법 오류도 INVALID_ARGUMENT로 바꿔 exit 1이 됨(main.rs:699, 703-734). run·shim으로 띄운 native가 끝나면 Unix `finish_with_status`(supervisor.rs:406-418)는 native 종료 코드로 끝내고, 시그널로 끝났으면 같은 시그널을 자신에게 다시 보낸다(실패하면 128+signal). |

```
aam                                    # clap derive (main.rs:17-133) · --help/--version → exit 0
├── status [--json]                    # 계정·할당·세션 스냅샷 (text | JSON)
├── doctor                             # 서비스 상태 + 도구 설치/격리 (text)
├── refresh                            # RPC quota.refresh (JSON)
├── explain --tool <T> [--model M] [--cwd P] [--account ID]
│                                      # RPC route.explain, 예약 없음 (JSON)
├── run <claude|codex> [--model M] [--cwd P] [--account ID] [--resume-session ID] [-- <native args>]
│                                      # 관리 실행(lease), passthrough 없음, exit = native 코드 / 128+sig
├── continue [--tool <T>] [--session ID] [--account ID] [-- <native args>]
│                                      # 한도 소진 대화를 다른 계정에서 이어 감 (lib.rs continue_elsewhere), exit = native 코드 / 128+sig
├── account
│   ├── add --tool <T> --label <L> --profile <DIR>          # account.register (JSON)
│   ├── login --tool <T> (--label <L> (--settings-digest D | --fresh-settings) | --account <ID>)
│   │                                  # 새 프로필 로그인, 또는 기존 프로필 다시 로그인 → 성공 시 등록
│   ├── remove --account <ID>          # account.remove (text). 공식 로그인·폴더는 그대로, 사용 중 대화가 있으면 거절
│   └── settings-preview --tool <T>    # (JSON)
├── service {install | uninstall | stop | restart | status} # LaunchAgent ai.aam.service (text). restart = 버전이 다른 서비스를 lease 검사 후 안전 재시작
├── integration {install | uninstall | refresh-extensions | extend --tool <T>}  # install/uninstall: Unix symlink / Windows .cmd shim aam·claude·codex (text). refresh-extensions: 설치된 omp 확장 갱신. extend: 연결이 있을 때 새로 실행 가능해진 도구의 shim만 추가
├── omp-broker {status [--json] | connect | disconnect}   # connect/disconnect → JSON
├── omp-bridge {status [--json] | check-models | update-omp [--check] [--force] | connect | disconnect}   # check-models·update-omp → JSON, connect는 broker 연결 필요
├── omp-observer {status | install | uninstall}           # 읽기 전용 관측 확장 (text). Windows 전용 숨은 `write`가 사용량 기록 서버
├── takeover
│   ├── list                           # 인계 목록 + 후보 (JSON)
│   ├── adopt <tool> <session>         # takeover.adopt (JSON)
│   └── release <tool> <session>       # takeover.release (JSON)
├── provider-login --provider P (--account ID | --label L [--settings-digest D])
│                                      # 숨김. 앱용 로그인 작업, 상태를 JSON 줄로 출력 (src/provider_login.rs)
├── setup [--status | --check | --with-omp]               # 누락 설치 + 준비 상태 (JSON, 세 옵션은 서로 배타)
├── shell {install | uninstall}        # zsh 앱 전용 PATH 블록 (text)
├── deactivate [--dry-run]             # 연결을 풀어 설치 전으로 복원 (text). 계정·프로필·로그는 유지
└── installer <action> --directory D [--error-file F]     # Windows 전용 숨김. NSIS가 호출 (install_update_windows.rs)

shim / 숨은 argv 모드 (main.rs:806-830, clap 이전 분기)
├── aam --claude-process-wrapper <claude-bin> [args…]
│                                      # CLAUDE_CODE_PROCESS_WRAPPER self-exec → lease.validate-child(1.2s) → exec
├── aam --claude-native-exec <program> [args…]
│                                      # cmux(CMUX_CLAUDE_PID) root spawn → 같은 검증 → exec
└── argv0 = claude | codex             # AAM_HOME/bin/<tool> → aam symlink
    ├── inspect_cli → 원본 CLI 바로 실행 (서비스 불필요)
    │   ├── --help | --version | -h (claude: -v, codex: -V)
    │   ├── claude auth status [--json]
    │   ├── self-update: claude install|update|upgrade · codex update
    │   └── 관리 명령: claude mcp|plugin|plugins|doctor|help · codex mcp|plugin|doctor|completion|features|help
    │       (mcp·plugin·features는 기본 설정 폴더 + stderr 한 줄. 인증 명령은 제외)
    └── run_cli → route.resolve
        ├── Managed   → lease.acquire → preflight verify → lease.starting → supervise → heartbeat 10s → lease.release
        ├── Unmanaged → exec 원본 (directory/repository 명시 승인만)
        └── management_unavailable(CODE) → stderr 경고 + exec 원본 (passthrough)
```

### 이슈
- [medium] Exit-Code: aam 자체 오류는 종류에 상관없이 exit 1(main.rs:854)임. clap 사용법 오류도 1(main.rs:699)이라 UNIX 관례의 2(usage)와 sysexits(예: DAEMON_UNAVAILABLE→69 EX_UNAVAILABLE)를 따르지 않음. 스크립트에서 사용법 오류, 데몬 부재, 정책 차단을 구분하려면 stderr 문자열을 파싱해야 함
- [medium] Exit-Code: run·shim 모드에서 aam이 spawn 전에 거부한 경우(IDENTITY_MISMATCH, AUTH_OVERRIDE_CONFLICT 등 → exit 1)와 native가 1로 끝난 경우의 exit code가 같음. 호스트(Orca/cmux 등)가 wrapper 거부와 native 실패를 구분할 수 없음(env/docker 관례는 125~127 예약)
- [low] Output: --json 지원이 status/omp-broker status/omp-bridge status에만 있음(main.rs:44,221,228). doctor/service status/integration/shell/omp-observer는 텍스트만, refresh/explain/takeover 등은 JSON만 출력해 형식이 명령마다 다름. --quiet/--verbose 없음
- [low] Output: hosts.rs:244 host_connections(호스트별 shim 연결 상태·설정 안내)는 데스크톱 Tauri 명령(apps/desktop/src-tauri/src/main.rs:1065-1070)에서만 호출되고 CLI 서브커맨드가 없음. 그런데 integration install 완료 메시지(install.rs:504)는 이 안내를 앱에서 확인하라고 함. CLI 사용자는 볼 수 없음
- [low] Args: ServiceAction Install/Uninstall/Stop/Status, IntegrationAction Install/Uninstall, OmpBrokerAction, ObserverAction, ShellAction variant에는 about/help 문구가 없어(main.rs:197-266) `aam service --help` 등에 이 액션 설명이 나오지 않음. Restart·RefreshExtensions·Extend·CheckModels·Takeover·AccountAction에는 있음
- [low] Args: --tool 값과 run <tool>이 clap value_parser 없이 자유 문자열임(value_parser 사용 0건). run은 intent_checked(lib.rs:95-101)에서 UNSUPPORTED_TOOL로 거부하지만 explain·account·takeover는 데몬/어댑터 호출 뒤에야 오류가 남 [INFERENCE: 서버 쪽 검증 여부는 확인 안 함]. help에 허용 값이 나오지 않음
- [low] Command: main.rs의 usage_tests(:859)는 인수 없는 aam·--help·사용법 오류 문구·installer 잠금만 다룸. 테스트 모듈은 arguments.rs:779, install.rs:924, descendants.rs:217, lib.rs:1597·2283, omp_*에 있으나, Cli::command().debug_assert() 호출은 없음(grep 0건). 명령 트리 전체를 검증하는 테스트는 찾지 못함

### 다음 할 일
- [ ] Exit-Code: INVALID_ARGUMENT는 exit 2로 바꾸고(메시지 비노출 정책은 유지), DAEMON_UNAVAILABLE/SERVICE_UNHEALTHY는 69, UNSUPPORTED_PLATFORM은 70 등으로 ApiError.code를 sysexits 값에 매핑
- [ ] Exit-Code: run·shim 모드에서 spawn 전 aam 거부는 별도 코드(예: 125)로 예약해 native 종료 코드와 구분하고, 표를 docs/domains/launcher.md에 기록
- [ ] Output: doctor/service status/integration/shell/omp-observer에 --json 추가(또는 전역 --json)해 모든 조회 명령이 text와 JSON을 모두 지원하게 함
- [ ] Output: `aam integration status`(또는 `aam hosts`) 서브커맨드로 hosts::host_connections를 CLI에 노출하고 install.rs:504 안내 문구를 CLI 기준으로 수정
- [ ] Args: 하위 액션 variant에 #[command(about=...)] 추가, --tool/<tool>에 value_parser = [claude, codex] 적용
- [ ] Command: Cli::command().debug_assert() 테스트를 추가하고 새 명령(continue·setup·deactivate 등)까지 포함하는 명령 트리 검증을 만듦

### 연결 해제 뒤 정리
- `aam omp-broker disconnect`는 설정 블록·소유 기록을 지운 뒤 macOS에서 LaunchAgent `ai.aam.omp-broker`를 내리고 plist와 `omp-broker-agent.json`을 지운다(`retire_agent`). `ensure_broker`와 같은 소유 판정(`agent_disposition`: 앱이 만드는 plist와 같거나 소유 기록 digest와 같을 때만 앱 소유)을 쓴다. 앱 소유가 아니거나 바뀐 plist, symlink는 그대로 두고 stderr로 알린다. 설정이 이미 풀려 있어도 앱이 만든 agent가 남았으면 정리한다. Windows는 서비스가 감독 기록을 따라가므로 바꾸지 않았다.
- `aam omp-bridge disconnect`는 브릿지를 끈 뒤 broker snapshot에서 `ojak-*`·이전 `aam-*` 공급자 로그인의 id만 골라 `POST /v1/credential/<id>/disable`(cause `disconnected from Ojak`)로 끈다(`ojak_login_ids`, `disable_ojak_logins`). 원래 공급자 로그인은 건드리지 않고, broker에 닿지 않거나 일부 실패하면 경고만 하고 해제는 계속한다. `aam deactivate`는 이 단계를 broker 해제보다 먼저 실행한다.
- `aam deactivate` 결과 보고는 등록한 API 키가 시스템 보안 저장소에 남는다는 것과 `aam account api-key remove <계정>`으로 지우는 방법을 마지막에 안내한다.

### 기기 허브

`crates/launcher/src/hub.rs`. 허브(항상 켜 둔 기기의 `aam-hub`)에 로그인된 구독 계정을 이 기기에서 받아 쓰도록 등록하는 기기 쪽 명령이다. 설계는 `docs/specs/2026-11-30-linux-and-device-hub.md`.

- `aam hub join [--name <이름>]`: 허브에서 `aam-hub pair`가 출력한 초대 문자열(`ojak-hub-1,<주소>,<코드>,<Client ID>,<Client Secret>`)을 **표준 입력으로** 받아 등록한다. 터미널이면 화면에 보이지 않게 읽는다(`aam_protocol::secure::read_secret_line`). 서비스 토큰이 들어 있어 명령 인자로는 받지 않는다. 주소는 `https://<호스트 이름>`만(평문 http는 이 기기 안 주소만) 받고, 코드는 대시 유무·대소문자 상관없이 정규화한다. 이름 기본값은 호스트 이름(60자까지). 이미 `hub-client.json`이 있으면 `aam hub leave` 먼저 안내하고 멈춘다. `GET /hub/v1/healthz`로 닿는지 먼저 보고 `POST /hub/v1/pair`로 등록한다. 형식 오류는 `HUB_INVITE_INVALID`(어디에도 접속하지 않음), `HUB_PAIR_REJECTED`·`HUB_PAIR_LOCKED`는 쉬운 말로 안내한다.
- `aam hub leave`: `hub-client.json`을 지운다(없어도 성공). 허브 계정은 서비스 동기화 주기(1분쯤) 안에 멈춘다. **허브에 등록된 기기 키는 그대로 유효**하므로 출력하는 기기 ID로 허브에서 `aam-hub revoke <ID>`를 해야 한다.
- `aam hub status [--json]`: 연결 여부, 허브 주소, 기기 ID, 등록 시각(UTC), `healthz` 도달 여부, `GET /hub/v1/accounts`의 공급자별 계정 수를 보여 준다. 허브가 낸 401이면 "폐기됐다"고 알린다.
- `aam hub request --url <주소> [--name <이름>] [--json]`: 초대 문자열 없이 **승인 코드로** 붙는다(`docs/specs/2026-12-01-hub-device-approval.md`). 주소는 `https://` 없이 넣어도 붙여서 `normalize_url`로 확인한다(`HUB_URL_INVALID`, 어디에도 접속하지 않음). 이미 `hub-client.json`이 있으면 `HUB_ALREADY_JOINED`. `POST /hub/v1/claims {name}`으로 6자리 코드를 받아 보여 주고, 만료 시각까지 3초마다 `GET /hub/v1/claims/<claimId>`(Bearer = 요청 비밀)를 조회한다. 닿지 않음·표시 없는 5xx 같은 일시 실패는 계속 시도한다(승인 응답이 끊겨도 다음 조회가 새 키를 받는다). 승인되면 응답의 기기 키·서비스 토큰으로 `join`과 같은 모양의 `hub-client.json`을 쓰고(이미 있으면 덮어쓰지 않는다), `DELETE`로 받았다고 알린다(실패해도 무시). 404(만료·거절·모름 구분 없음)는 `HUB_CLAIM_EXPIRED`, 429는 `HUB_CLAIM_LIMITED`, 표시 없는 응답은 `HUB_UNREACHABLE`/`HUB_RESPONSE_INVALID`다. SIGINT·SIGTERM·SIGHUP(Unix)이면 `DELETE`로 요청을 취소하고 `HUB_REQUEST_CANCELLED`로 끝난다.
  - `--json`이면 stdout에 한 줄씩 `{"event":"code","code","expiresAt"}` → `{"event":"joined","deviceId","url"}`. 실패는 종료 코드 1과 stderr `aam: <메시지> (<CODE>)`.
  - 공개 경로(`/hub/v1/claims…`)에는 서비스 토큰 헤더를 붙이지 않는다. 응답은 `x-ojak-hub` 표시가 있을 때만 믿는다(표시 없는 200·201은 `HUB_RESPONSE_INVALID`). 요청 비밀·기기 키·서비스 토큰은 화면·오류에 쓰지 않는다. `joined` 줄에는 기기 ID와 주소만 있다.
  - 데스크톱 앱은 이 명령을 `--json`으로 자식 프로세스로 띄운다(Tauri `hub_request_start`·`hub_request_status`·`hub_request_cancel`, [desktop](desktop.md)). 앱은 동시에 요청 하나만 두고, 첫 `code` 줄을 읽어 코드를 돌려주며, 이후 `joined` 줄과 종료 상태(stderr `(<CODE>)` 꼬리를 `management_error`로 되살림)로 상태를 만든다. 취소·앱 종료·재시작 때는 SIGTERM으로 허브에 취소를 알릴 시간(4초)을 준 뒤 강제 종료한다. 허브 기기용 `hub_host_approvals`·`hub_host_approve`는 `aam-hub approvals|approve --json`을 부른다. `rpc` 허용 목록에 `hub.approvals`·`hub.approve`가 있다.
- `request`의 공개 경로를 뺀 모든 요청에 서비스 토큰 헤더(`CF-Access-Client-Id`·`-Secret`)를 붙인다. 허브가 직접 만든 응답(`x-ojak-hub` 표시)만 허브의 답으로 읽는다. 표시 없는 401·403·3xx와 허브의 `HUB_ACCESS_REQUIRED`는 `HUB_ACCESS_DENIED`(서비스 토큰·Access 정책 확인 안내), 표시 없는 5xx는 `HUB_UNREACHABLE`(허브 기기의 `aam-hub serve`·cloudflared 확인 안내), 표시 없는 200은 `HUB_RESPONSE_INVALID`다.

쓰는 파일: `AAM_HOME/hub-client.json` = `{"version":1,"url","deviceId","token","accessClientId","accessClientSecret","joinedAt"}`. 이 파일이 있으면 서비스 브릿지가 허브 연결을 켠다.

보안:
- 파일은 임시 파일에 현재 사용자 전용(Unix 0600, Windows 소유자 전용 ACL)으로 쓴 뒤 이름을 바꿔 넣는다. Linux 서버(0.38.0)도 이 파일(0600)이 기기 키와 서비스 토큰의 유일한 저장소다. 키링 저장은 만들지 않기로 했다(허브 API 키 중계가 그 역할을 한다).
- 기기 키·서비스 토큰·초대 문자열은 출력·오류·`--json`에 넣지 않는다(기기 ID만 표시). HTTP는 프록시 환경 변수와 리다이렉트를 쓰지 않고, 연결 5초·전체 15초·응답 64 KiB로 제한한다. 전송 암호화는 Cloudflare까지의 TLS다.
- `leave`는 허브 쪽 폐기가 아니다. 이미 받은 access token은 만료까지 유효하다.
